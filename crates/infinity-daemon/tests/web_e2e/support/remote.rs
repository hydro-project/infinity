//! An in-process remote daemon behind a breakable link.

use std::path::PathBuf;
use std::time::Duration;

use infinity_daemon::session::SharedSessionManager;
use infinity_provider_protocol::mock::MockCompletionModel;
use playwright_rs::{Page, expect};

use super::{BoxError, build_manager, mock_providers};

/// How [`FlakyRemote`] treats incoming connections.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum RemoteLink {
    /// Forward connections to the remote daemon.
    Up,
    /// Accept connections and close them immediately, before the remote's
    /// `Welcome` — what a dead remote behind a still-listening tunnel looks
    /// like ("remote closed before Welcome").
    RejectNew,
    /// Accept connections and hold them open without ever sending the
    /// remote's `Welcome` — an attempt that hangs, leaving the remote
    /// "connecting".
    Silent,
}

/// A second in-process daemon acting as the remote "box", reachable through a
/// unix-socket proxy whose link the test can break and restore (standing in
/// for the SSH tunnel to a real remote).
pub(crate) struct FlakyRemote {
    /// The proxy socket the local daemon connects to.
    sock: PathBuf,
    link: std::rc::Rc<std::cell::Cell<RemoteLink>>,
    /// Bumped to sever every connection currently forwarded by the proxy.
    sever: tokio::sync::watch::Sender<u64>,
    /// Working directory for sessions created on the remote.
    pub(crate) cwd: tempfile::TempDir,
    _dir: tempfile::TempDir,
    #[expect(dead_code, reason = "held so the remote manager outlives the test")]
    manager: SharedSessionManager,
}

impl FlakyRemote {
    /// Boot the remote daemon (serving its socket protocol) and the proxy in
    /// front of it. Must run inside a `LocalSet`.
    pub(crate) async fn start(model: MockCompletionModel) -> Result<Self, BoxError> {
        let dir = tempfile::tempdir()?;
        let cwd = tempfile::tempdir()?;
        let state_dir = dir.path().join("state");
        std::fs::create_dir_all(&state_dir)?;
        let manager = build_manager(&state_dir, mock_providers(model), vec![]).await?;

        let daemon_sock = dir.path().join("daemon.sock");
        let daemon_listener = tokio::net::UnixListener::bind(&daemon_sock)?;
        let mgr = manager.clone();
        tokio::task::spawn_local(async move {
            loop {
                match daemon_listener.accept().await {
                    Ok((stream, _)) => {
                        tokio::task::spawn_local(infinity_daemon::client_handler::handle_client(
                            stream,
                            mgr.clone(),
                        ));
                    }
                    Err(e) => panic!("remote daemon accept failed: {e}"),
                }
            }
        });

        let sock = dir.path().join("proxy.sock");
        let proxy_listener = tokio::net::UnixListener::bind(&sock)?;
        let link = std::rc::Rc::new(std::cell::Cell::new(RemoteLink::Up));
        let (sever, _) = tokio::sync::watch::channel(0u64);
        {
            let link = link.clone();
            let sever = sever.clone();
            tokio::task::spawn_local(async move {
                loop {
                    let (mut client, _) = match proxy_listener.accept().await {
                        Ok(conn) => conn,
                        Err(e) => panic!("remote proxy accept failed: {e}"),
                    };
                    let mut severed = sever.subscribe();
                    match link.get() {
                        RemoteLink::Up => {}
                        RemoteLink::RejectNew => {
                            drop(client);
                            continue;
                        }
                        RemoteLink::Silent => {
                            tokio::task::spawn_local(async move {
                                let _client = client;
                                // Errs once the remote is dropped; either way,
                                // stop holding the connection.
                                let _ = severed.changed().await;
                            });
                            continue;
                        }
                    }
                    let daemon_sock = daemon_sock.clone();
                    tokio::task::spawn_local(async move {
                        let mut upstream = tokio::net::UnixStream::connect(&daemon_sock)
                            .await
                            .expect("connect to remote daemon socket");
                        tokio::select! {
                            _ = tokio::io::copy_bidirectional(&mut client, &mut upstream) => {}
                            _ = severed.changed() => {}
                        }
                    });
                }
            });
        }

        Ok(Self {
            sock,
            link,
            sever,
            cwd,
            _dir: dir,
            manager,
        })
    }

    /// The config pointing the local daemon at this remote as "box".
    pub(crate) fn config(&self) -> infinity_daemon::remote::RemoteConfig {
        infinity_daemon::remote::RemoteConfig {
            name: "box".into(),
            ssh_args: vec![],
            socket: Some(self.sock.clone()),
        }
    }

    pub(crate) fn set_link(&self, link: RemoteLink) {
        self.link.set(link);
    }

    /// Drop every established connection (the control connection and any
    /// session proxies), as when the remote daemon dies.
    pub(crate) fn sever_connections(&self) {
        self.sever.send_modify(|epoch| *epoch += 1);
    }
}

/// How long to wait for the UI to recover after the remote comes back: the
/// local daemon retries a failed remote every 5s.
pub(crate) const REMOTE_RECOVERY_TIMEOUT: Duration = Duration::from_secs(20);

/// Create a session on the remote "box" through the sidebar picker, once the
/// remote is reported connected.
pub(crate) async fn create_remote_session_via_picker(
    page: &Page,
    cwd: &str,
) -> Result<(), BoxError> {
    page.get_by_text("+ New", true).await.click(None).await?;
    expect(page.get_by_text("New session on", true).await)
        .to_be_visible()
        .await?;
    let remote_item = page
        .locator("li[data-disabled='false']:has-text('box')")
        .await;
    expect(remote_item.clone())
        .with_timeout(REMOTE_RECOVERY_TIMEOUT)
        .to_be_visible()
        .await?;
    remote_item.click(None).await?;

    let cwd_input = page
        .get_by_placeholder("Working directory on box (Tab to complete)", true)
        .await;
    cwd_input.fill(cwd, None).await?;
    cwd_input.press("Enter", None).await?;
    Ok(())
}
