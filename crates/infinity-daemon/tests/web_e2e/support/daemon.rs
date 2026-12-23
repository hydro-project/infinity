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
    state_dir: tempfile::TempDir,
    /// The HTTP/WS listener task; aborted by [`TestDaemon::restart`].
    server: tokio::task::JoinHandle<()>,
}

impl TestDaemon {
    /// Stop serving and boot a fresh daemon on the same state directory (and
    /// session cwd) with `providers`, as if the daemon process restarted.
    /// The new daemon listens on a new port. Must run inside a `LocalSet`.
    pub(crate) async fn restart(
        self,
        providers: Vec<(String, Arc<dyn ModelProvider>)>,
    ) -> Result<TestDaemon, BoxError> {
        self.server.abort();
        serve_on(self.state_dir, self.cwd, providers, vec![], vec![]).await
    }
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
    serve_on(
        tempfile::tempdir()?,
        tempfile::tempdir()?,
        providers,
        provider_failures,
        remotes,
    )
    .await
}

/// Boot the daemon parts on the given state directory and session cwd.
async fn serve_on(
    state_dir: tempfile::TempDir,
    cwd: tempfile::TempDir,
    providers: Vec<(String, Arc<dyn ModelProvider>)>,
    provider_failures: Vec<infinity_protocol::ProviderFailure>,
    remotes: Vec<infinity_daemon::remote::RemoteConfig>,
) -> Result<TestDaemon, BoxError> {
    let manager = build_manager(state_dir.path(), providers, provider_failures).await?;
    manager.lock().await.init_remotes(remotes);

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    let server = tokio::task::spawn_local(ws_handler::serve(listener, manager.clone()));

    Ok(TestDaemon {
        manager,
        port,
        cwd,
        state_dir,
        server,
    })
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
