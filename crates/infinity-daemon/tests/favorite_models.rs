//! Integration tests for favorite models: `SetFavoriteModels` is persisted,
//! broadcast to every client, and makes the first available favorite the
//! default model for new sessions (also across daemon restarts).

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use infinity_daemon::client_handler::handle_client_channels;
use infinity_daemon::ids::SequentialIdSource;
use infinity_daemon::session::{SessionManager, SessionManagerConfig, SharedSessionManager};
use infinity_protocol::{ClientMessage, DaemonMessage, ModelRef};
use infinity_provider_protocol::mock::mock_model;
use infinity_provider_protocol::{ModelEntry, ModelProvider, SingleModelProvider};
use tokio::sync::{Mutex, mpsc};

type BoxError = Box<dyn std::error::Error + Send + Sync>;

fn entry(id: &str, display_name: &str) -> ModelEntry {
    ModelEntry {
        model_id: id.to_owned(),
        display_name: display_name.to_owned(),
        context_window: 100_000,
        max_output_tokens: None,
        supports_image_input: false,
    }
}

fn second_model() -> ModelRef {
    ModelRef {
        provider_id: "mock2".to_owned(),
        model_id: "second-model".to_owned(),
    }
}

/// Boot an in-process session manager with two mock providers ("mock" first,
/// so it is the default without favorites). Must run inside a LocalSet.
async fn start_manager(state_dir: &Path) -> Result<SharedSessionManager, BoxError> {
    let (model1, _ctrl1) = mock_model();
    let (model2, _ctrl2) = mock_model();
    let manager = SessionManager::with_providers(
        SessionManagerConfig {
            state_dir: state_dir.to_path_buf(),
            callback_url: "http://127.0.0.1:0".to_owned(),
            user_rap_config: None,
            id_source: Arc::new(SequentialIdSource::new()),
        },
        vec![
            (
                "mock".to_owned(),
                Arc::new(SingleModelProvider::new(
                    entry("mock-model", "Mock Model"),
                    model1,
                )) as Arc<dyn ModelProvider>,
            ),
            (
                "mock2".to_owned(),
                Arc::new(SingleModelProvider::new(
                    entry("second-model", "Second Model"),
                    model2,
                )) as Arc<dyn ModelProvider>,
            ),
        ],
        vec![],
    )
    .await?;
    Ok(SharedSessionManager::new(Mutex::new(manager)))
}

struct Client {
    tx: mpsc::UnboundedSender<ClientMessage>,
    rx: mpsc::UnboundedReceiver<DaemonMessage>,
}

fn connect(manager: &SharedSessionManager) -> Client {
    let (tx, client_rx) = mpsc::unbounded_channel::<ClientMessage>();
    let (daemon_tx, rx) = mpsc::unbounded_channel::<DaemonMessage>();
    tokio::task::spawn_local(handle_client_channels(
        client_rx,
        daemon_tx,
        manager.clone(),
    ));
    Client { tx, rx }
}

/// Receive daemon messages until the predicate matches, with a timeout.
async fn wait_for_message(
    rx: &mut mpsc::UnboundedReceiver<DaemonMessage>,
    mut pred: impl FnMut(&DaemonMessage) -> bool,
) -> DaemonMessage {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let msg = rx
                .recv()
                .await
                .expect("daemon channel closed while waiting");
            if pred(&msg) {
                return msg;
            }
        }
    })
    .await
    .expect("timed out waiting for daemon message")
}

async fn welcome(client: &mut Client) -> (Vec<ModelRef>, String, String) {
    match wait_for_message(&mut client.rx, |m| {
        matches!(m, DaemonMessage::Welcome { .. })
    })
    .await
    {
        DaemonMessage::Welcome {
            favorite_models,
            default_model_name,
            provider_name,
            ..
        } => (favorite_models, default_model_name, provider_name),
        _ => unreachable!(),
    }
}

async fn favorites_updated(client: &mut Client) -> (Vec<ModelRef>, String, String) {
    match wait_for_message(&mut client.rx, |m| {
        matches!(m, DaemonMessage::FavoriteModelsUpdated { .. })
    })
    .await
    {
        DaemonMessage::FavoriteModelsUpdated {
            favorite_models,
            default_model_name,
            provider_name,
            ..
        } => (favorite_models, default_model_name, provider_name),
        _ => unreachable!(),
    }
}

#[tokio::test]
async fn favorites_set_default_broadcast_and_persist() -> Result<(), BoxError> {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let state_dir = tempfile::tempdir()?;
            let cwd = tempfile::tempdir()?;
            let unavailable = ModelRef {
                provider_id: "gone".to_owned(),
                model_id: "gone-model".to_owned(),
            };

            {
                let manager = start_manager(state_dir.path()).await?;
                let mut a = connect(&manager);
                let mut b = connect(&manager);

                // Without favorites, the first provider's model is the default.
                let (favorites, name, provider) = welcome(&mut a).await;
                assert!(favorites.is_empty());
                assert_eq!((name.as_str(), provider.as_str()), ("Mock Model", "mock"));
                welcome(&mut b).await;

                // An unavailable favorite is kept but skipped for the default.
                a.tx.send(ClientMessage::SetFavoriteModels {
                    favorite_models: vec![unavailable.clone(), second_model()],
                })?;
                for client in [&mut a, &mut b] {
                    let (favorites, name, provider) = favorites_updated(client).await;
                    assert_eq!(favorites, [unavailable.clone(), second_model()]);
                    assert_eq!(
                        (name.as_str(), provider.as_str()),
                        ("Second Model", "mock2"),
                        "every client learns the new default"
                    );
                }

                // A new session without an explicit model uses the favorite.
                a.tx.send(ClientMessage::CreateSession {
                    cwd: cwd.path().to_path_buf(),
                    location: None,
                    model: None,
                    keeps_session_alive: true,
                })?;
                let connected =
                    wait_for_message(&mut a.rx, |m| matches!(m, DaemonMessage::Connected { .. }))
                        .await;
                let DaemonMessage::Connected {
                    model_name,
                    provider_id,
                    ..
                } = connected
                else {
                    unreachable!()
                };
                assert_eq!(
                    (model_name.as_str(), provider_id.as_str()),
                    ("Second Model", "mock2")
                );
            }

            // ── Restart on the same state dir: favorites are restored ──
            let manager = start_manager(state_dir.path()).await?;
            let mut c = connect(&manager);
            let (favorites, name, provider) = welcome(&mut c).await;
            assert_eq!(favorites, [unavailable, second_model()]);
            assert_eq!(
                (name.as_str(), provider.as_str()),
                ("Second Model", "mock2")
            );
            Ok(())
        })
        .await
}
