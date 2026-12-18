//! The daemon session machinery running in-process.

use std::sync::Arc;

use infinity_daemon::ids::SequentialIdSource;
use infinity_daemon::rap_callback;
use infinity_daemon::session::{SessionManager, SessionManagerConfig, SharedSessionManager};
use infinity_daemon::ws_handler;
use infinity_provider_protocol::mock::MockCompletionModel;
use infinity_provider_protocol::{ModelEntry, ModelProvider, SingleModelProvider};

use super::BoxError;

/// The daemon session machinery running in-process, serving the web UI and
/// WebSocket protocol on `port`.
pub(crate) struct TestDaemon {
    #[expect(dead_code, reason = "held so the manager outlives the test")]
    manager: SharedSessionManager,
    pub(crate) port: u16,
    /// Working directory for sessions created through the UI.
    pub(crate) cwd: tempfile::TempDir,
    _state_dir: tempfile::TempDir,
}

/// Boot the daemon parts (session manager with a mock provider, RAP callback
/// server, HTTP/WS listener) on temp state. Must run inside a `LocalSet`.
pub(crate) async fn start_daemon(model: MockCompletionModel) -> Result<TestDaemon, BoxError> {
    let entry = ModelEntry {
        model_id: "mock-model".to_owned(),
        display_name: "Mock Model".to_owned(),
        context_window: 100_000,
        max_output_tokens: None,
        supports_image_input: true,
    };
    start_daemon_with_providers(vec![(
        "mock".to_owned(),
        Arc::new(SingleModelProvider::new(entry, model)) as Arc<dyn ModelProvider>,
    )])
    .await
}

/// Like [`start_daemon`] but with an explicit provider list (in registration
/// order — the first model of the first provider is the default).
pub(crate) async fn start_daemon_with_providers(
    providers: Vec<(String, Arc<dyn ModelProvider>)>,
) -> Result<TestDaemon, BoxError> {
    start_daemon_with_provider_failures(providers, vec![]).await
}

/// Like [`start_daemon_with_providers`], additionally recording providers
/// that "failed to start" before reaching the catalog.
pub(crate) async fn start_daemon_with_provider_failures(
    providers: Vec<(String, Arc<dyn ModelProvider>)>,
    provider_failures: Vec<infinity_protocol::ProviderFailure>,
) -> Result<TestDaemon, BoxError> {
    start_daemon_with_remotes(providers, provider_failures, vec![]).await
}

/// Like [`start_daemon_with_provider_failures`], additionally connecting to
/// the given remote daemons.
pub(crate) async fn start_daemon_with_remotes(
    providers: Vec<(String, Arc<dyn ModelProvider>)>,
    provider_failures: Vec<infinity_protocol::ProviderFailure>,
    remotes: Vec<infinity_daemon::remote::RemoteConfig>,
) -> Result<TestDaemon, BoxError> {
    let state_dir = tempfile::tempdir()?;
    let cwd = tempfile::tempdir()?;
    let manager = build_manager(state_dir.path(), providers, provider_failures).await?;
    manager.lock().await.init_remotes(remotes);

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    tokio::task::spawn_local(ws_handler::serve(listener, manager.clone()));

    Ok(TestDaemon {
        manager,
        port,
        cwd,
        _state_dir: state_dir,
    })
}

/// The fixed wall-clock time of every test daemon (2026-01-01T00:00:00Z), in
/// milliseconds since the Unix epoch.
pub(crate) const DAEMON_TIME_MS: i64 = 1_767_225_600_000;

fn daemon_time() -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::from_timestamp_millis(DAEMON_TIME_MS).expect("bug: valid timestamp")
}

/// Build a session manager (with its RAP callback server) on `state_dir`.
pub(crate) async fn build_manager(
    state_dir: &std::path::Path,
    providers: Vec<(String, Arc<dyn ModelProvider>)>,
    provider_failures: Vec<infinity_protocol::ProviderFailure>,
) -> Result<SharedSessionManager, BoxError> {
    let bridge = infinity_rap_bridge::RapCallbackBridge::bind().await?;
    let callback_url = bridge.callback_url().to_owned();
    let manager = SessionManager::with_provider_failures(
        SessionManagerConfig {
            state_dir: state_dir.to_path_buf(),
            callback_url,
            user_rap_config: None,
            // Deterministic session/thread ids keep rendered ids (sidebar,
            // thread badges) byte-identical across runs for screenshots.
            id_source: Arc::new(SequentialIdSource::new()),
            // A frozen clock keeps rendered timestamps deterministic; the
            // browser's clock is pinned relative to it (see `BrowserHarness`).
            clock: Arc::new(infinity_daemon::clock::FixedClock(daemon_time())),
        },
        providers,
        vec![],
        provider_failures,
    )
    .await?;
    Ok(rap_callback::serve_callbacks(bridge, manager))
}

/// A provider list with a single mock model (the default).
pub(crate) fn mock_providers(model: MockCompletionModel) -> Vec<(String, Arc<dyn ModelProvider>)> {
    let entry = ModelEntry {
        model_id: "mock-model".to_owned(),
        display_name: "Mock Model".to_owned(),
        context_window: 100_000,
        max_output_tokens: None,
        supports_image_input: true,
    };
    vec![(
        "mock".to_owned(),
        Arc::new(SingleModelProvider::new(entry, model)) as Arc<dyn ModelProvider>,
    )]
}
