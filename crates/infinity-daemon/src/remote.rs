use std::collections::HashMap;
use std::sync::Arc;

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use infinity_protocol::{ClientMessage, DaemonMessage, SessionInfo, length_delimited_codec};
use serde::Deserialize;
use tokio::net::UnixStream;
use tokio::process::Child;
use tokio::sync::mpsc;
use tokio_util::codec::{Framed, LengthDelimitedCodec};

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Minimum time between the starts of consecutive control-connection
/// attempts after a failure or disconnect. A connection that drops after
/// being up for longer than this reconnects immediately; one that keeps
/// failing quickly is retried at most this often.
const RECONNECT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
pub type BroadcastClients = Arc<std::sync::Mutex<Vec<mpsc::UnboundedSender<DaemonMessage>>>>;

#[derive(serde::Serialize, Deserialize, Clone, Debug)]
pub struct RemoteConfig {
    pub name: infinity_protocol::RemoteName,
    pub ssh_args: Vec<String>,
    /// Connect to the remote daemon's unix socket at this local path instead
    /// of tunneling over SSH (e.g. a daemon in a container with a mounted
    /// socket, or an in-process daemon in tests). Migration still uses
    /// `ssh_args`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket: Option<std::path::PathBuf>,
}

pub fn load_remotes_config() -> Vec<RemoteConfig> {
    let path = infinity_protocol::remotes_config_path();
    match std::fs::read_to_string(&path) {
        Ok(contents) => serde_json::from_str(&contents).unwrap_or_default(),
        Err(_) => Vec::new(),
    }
}

pub use infinity_protocol::RemoteStatus;

pub struct RemoteState {
    /// Connection status; the `Connected` variant carries the remote's model
    /// catalog from its `Welcome`. Set via [`RemoteState::set_status`] so
    /// `status_since` stays in sync.
    status: RemoteStatus,
    /// When `status` was last set (RFC 3339, UTC).
    status_since: String,
    /// Source of `status_since` timestamps.
    clock: Arc<dyn crate::clock::Clock>,
    pub sessions: HashMap<infinity_protocol::ThreadRef, SessionInfo>,
    /// Local socket path for the SSH tunnel (set when connected).
    pub local_sock: Option<std::path::PathBuf>,
    /// Signals the control worker to tear down the current tunnel (`local_sock`)
    /// and reconnect immediately. Set and cleared together with `local_sock`.
    reset: Option<Arc<tokio::sync::Notify>>,
    /// SSH args for this remote.
    pub ssh_args: Vec<String>,
}

impl RemoteState {
    /// Update the connection status, recording when it was set.
    fn set_status(&mut self, status: RemoteStatus) {
        self.status = status;
        self.status_since = self.clock.now().to_rfc3339();
    }
}

type RemoteMap = Arc<std::sync::Mutex<HashMap<infinity_protocol::RemoteName, RemoteState>>>;

#[derive(Clone)]
pub struct RemoteDaemons {
    remotes: RemoteMap,
    broadcast_clients: BroadcastClients,
}

impl RemoteDaemons {
    pub fn new(
        configs: Vec<RemoteConfig>,
        broadcast_clients: BroadcastClients,
        clock: Arc<dyn crate::clock::Clock>,
    ) -> Self {
        let remotes: RemoteMap = Arc::new(std::sync::Mutex::new(HashMap::new()));
        for cfg in &configs {
            remotes.lock().expect("bug: mutex poisoned").insert(
                cfg.name.clone(),
                RemoteState {
                    status: RemoteStatus::Connecting { last_error: None },
                    status_since: clock.now().to_rfc3339(),
                    clock: clock.clone(),
                    sessions: HashMap::new(),
                    local_sock: None,
                    reset: None,
                    ssh_args: cfg.ssh_args.clone(),
                },
            );
            let map = remotes.clone();
            let bc = broadcast_clients.clone();
            tokio::task::spawn_local(rap_protocol::log_panic(
                "remote_control_worker",
                control_worker(cfg.clone(), map, bc),
            ));
        }
        Self {
            remotes,
            broadcast_clients,
        }
    }

    /// Collect all remote sessions with prefixed IDs (used for initial Welcome).
    pub fn all_remote_sessions(&self) -> HashMap<infinity_protocol::ThreadRef, SessionInfo> {
        let map = self.remotes.lock().expect("bug: mutex poisoned");
        let mut result = HashMap::new();
        for (remote_name, state) in map.iter() {
            if !matches!(state.status, RemoteStatus::Connected { .. }) {
                continue;
            }
            for (sid, info) in &state.sessions {
                let mut info = info.clone();
                info.remote = Some(remote_name.clone());
                for t in &mut info.threads {
                    t.thread_id = t.thread_id.clone().prefixed(remote_name);
                    t.parent_thread_id = t.parent_thread_id.clone().prefixed(remote_name);
                }
                result.insert(sid.clone().prefixed(remote_name), info);
            }
        }
        result
    }

    /// Open a new proxied connection to a remote session.
    /// Reuses the existing SSH tunnel socket when available.
    pub async fn connect_remote_session(
        &self,
        remote_name: &infinity_protocol::RemoteName,
        session_id: &infinity_agent_core::ThreadId<str>,
        thread_id: Option<&infinity_agent_core::ThreadId<str>>,
    ) -> Result<
        (
            mpsc::UnboundedSender<ClientMessage>,
            mpsc::UnboundedReceiver<DaemonMessage>,
        ),
        BoxError,
    > {
        let res = self.open_raw_connection(remote_name).await?;

        res.0
            .send(ClientMessage::Connect {
                root_thread_id: infinity_protocol::ThreadRef::local(session_id.to_owned()),
                thread_id: thread_id.map(|t| infinity_protocol::ThreadRef::local(t.to_owned())),
                keeps_session_alive: true,
            })
            .map_err(|e| format!("send Connect failed: {e}"))?;

        Ok(res)
    }

    /// Open a raw connection to a remote daemon (Welcome consumed, no Connect sent).
    /// Used for migration flows where we send custom messages.
    pub async fn open_raw_connection(
        &self,
        remote_name: &infinity_protocol::RemoteName,
    ) -> Result<
        (
            mpsc::UnboundedSender<ClientMessage>,
            mpsc::UnboundedReceiver<DaemonMessage>,
        ),
        BoxError,
    > {
        tracing::info!("Opening remote connection to {}", remote_name);

        let local_sock = {
            let map = self.remotes.lock().expect("bug: mutex poisoned");
            map.get(remote_name)
                .and_then(|s| s.local_sock.clone())
                .ok_or_else(|| format!("remote '{remote_name}' is not connected"))?
        };

        // A failure here means the tunnel the control worker reported as
        // connected is broken (e.g. the remote daemon went away, or SSH can no
        // longer open channels). Mark the remote as down so clients stop
        // targeting it, and have the control worker reconnect right away; its
        // `RemotesUpdated` broadcast tells clients when to try again.
        let framed = match open_tunnel_channel(&local_sock).await {
            Ok(framed) => framed,
            Err(e) => {
                self.mark_tunnel_broken(remote_name, &local_sock, &e);
                return Err(e);
            }
        };

        let (client_tx, mut client_rx) = mpsc::unbounded_channel::<ClientMessage>();
        let (daemon_tx, daemon_rx) = mpsc::unbounded_channel::<DaemonMessage>();

        tokio::task::spawn_local(async move {
            let (mut sink, mut stream) = framed.split();
            loop {
                tokio::select! {
                    msg = stream.next() => {
                        let bytes = match msg {
                            Some(Ok(bytes)) => bytes,
                            Some(Err(e)) => {
                                tracing::error!("Error reading from remote connection: {e}");
                                break;
                            }
                            None => {
                                tracing::error!("Remote connection closed unexpectedly");
                                break;
                            }
                        };
                        let Ok(dm) = serde_json::from_slice::<DaemonMessage>(&bytes) else {
                            tracing::error!("Failed to parse DaemonMessage from remote: {}", String::from_utf8_lossy(&bytes));
                            break;
                        };
                        if matches!(dm, DaemonMessage::Welcome { .. } | DaemonMessage::SessionsUpdated { .. } | DaemonMessage::RemotesUpdated { .. }) {
                            continue;
                        }
                        if daemon_tx.send(dm).is_err() {
                            tracing::info!("Remote receiver disconnected, so closing connection");
                            break;
                        }
                    }
                    msg = client_rx.recv() => {
                        let Some(msg) = msg else {
                            tracing::info!("Client sender disconnected, so closing connection");
                            break
                        };
                        let bytes = Bytes::from(serde_json::to_vec(&msg).expect("bug: serialization failed"));
                        if sink.send(bytes).await.is_err() {
                            tracing::error!("Error sending to remote connection");
                            break;
                        }
                    }
                }
            }
        });

        Ok((client_tx, daemon_rx))
    }

    /// Mark the remote's tunnel at `local_sock` as broken: report the remote as
    /// disconnected and wake its control worker to reconnect. No-op if the
    /// control worker has already replaced that tunnel.
    fn mark_tunnel_broken(
        &self,
        remote_name: &infinity_protocol::RemoteName,
        local_sock: &std::path::Path,
        error: &BoxError,
    ) {
        tracing::warn!("Remote '{remote_name}' tunnel is broken: {error}");
        {
            let mut map = self.remotes.lock().expect("bug: mutex poisoned");
            let Some(state) = map.get_mut(remote_name) else {
                return;
            };
            if state.local_sock.as_deref() != Some(local_sock) {
                return;
            }
            state.set_status(RemoteStatus::Disconnected {
                reason: error.to_string(),
            });
            state.sessions.clear();
            state.local_sock = None;
            if let Some(reset) = state.reset.take() {
                reset.notify_one();
            }
        }
        broadcast(
            &self.broadcast_clients,
            DaemonMessage::RemotesUpdated {
                remotes: build_remote_info_list(&self.remotes),
            },
        );
    }

    /// Get the SSH args for a remote by name.
    pub fn get_ssh_args(&self, remote_name: &infinity_protocol::RemoteName) -> Option<Vec<String>> {
        let map = self.remotes.lock().expect("bug: mutex poisoned");
        map.get(remote_name).map(|s| s.ssh_args.clone())
    }

    /// Return the current status of all configured remotes.
    pub fn remote_info_list(&self) -> Vec<infinity_protocol::RemoteInfo> {
        build_remote_info_list(&self.remotes)
    }
}

/// Open a new channel through an established SSH tunnel and consume the
/// remote daemon's `Welcome`.
async fn open_tunnel_channel(
    local_sock: &std::path::Path,
) -> Result<Framed<UnixStream, LengthDelimitedCodec>, BoxError> {
    let stream = UnixStream::connect(local_sock)
        .await
        .map_err(|e| format!("connect to tunnel failed: {e}"))?;
    let mut framed = Framed::new(stream, length_delimited_codec());

    let first = framed
        .next()
        .await
        .ok_or("remote closed before Welcome")?
        .map_err(|e| format!("read error: {e}"))?;
    let _welcome: DaemonMessage =
        serde_json::from_slice(&first).map_err(|e| format!("invalid Welcome: {e}"))?;
    Ok(framed)
}

/// SSH-forward a remote port to a local port.
/// Returns the local port and a guard that kills the SSH process on drop.
pub async fn ssh_forward_port(
    ssh_args: &[String],
    remote_port: u16,
) -> Result<(u16, SshPortForward), BoxError> {
    use std::process::Stdio;

    // Use -L 0:127.0.0.1:<remote_port> to get a dynamic local port
    let mut child = tokio::process::Command::new("ssh")
        .args(ssh_args)
        .arg("-L")
        .arg(format!("0:127.0.0.1:{remote_port}"))
        .arg("-N")
        .arg("-o")
        .arg("ExitOnForwardFailure=yes")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("ssh forward spawn failed: {e}"))?;

    // SSH with -L 0:... doesn't easily report the allocated port.
    // Instead, use a known local port by binding a listener first to find a free one.
    drop(child.stderr.take());

    // Simpler approach: use a temp unix socket like the control worker does.
    // Actually simplest: pick a free port ourselves.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("bind failed: {e}"))?;
    let local_port = listener.local_addr()?.port();
    drop(listener);

    // Kill the dynamic one and re-spawn with the known port
    let _ = child.kill().await;

    let child = tokio::process::Command::new("ssh")
        .args(ssh_args)
        .arg("-L")
        .arg(format!("{local_port}:127.0.0.1:{remote_port}"))
        .arg("-N")
        .arg("-o")
        .arg("ExitOnForwardFailure=yes")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("ssh forward spawn failed: {e}"))?;

    // Wait briefly for the tunnel to establish
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    Ok((local_port, SshPortForward { _child: child }))
}

/// SSH-reverse-forward a local port so it's reachable on the remote host.
/// Returns the allocated port on the remote and a guard.
pub async fn ssh_reverse_forward_port(
    ssh_args: &[String],
    local_port: u16,
) -> Result<(u16, SshPortForward), BoxError> {
    use std::process::Stdio;

    tracing::info!("Reverse forwarding port from remote to localhost:{local_port}");

    // -R 0:127.0.0.1:<local_port> asks the remote to allocate a port.
    // We capture stderr to read the allocated port from OpenSSH's output.
    // However, OpenSSH only prints this with -v and it's unreliable.
    // Instead: pick a port on the remote by probing, or just use the same port number
    // and hope it's free. Safest: use a known free port by asking the remote.
    let remote_port = resolve_free_remote_port(ssh_args).await?;

    let child = tokio::process::Command::new("ssh")
        .args(ssh_args)
        .arg("-R")
        .arg(format!("{remote_port}:127.0.0.1:{local_port}"))
        .arg("-N")
        .arg("-o")
        .arg("ExitOnForwardFailure=yes")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("ssh reverse forward spawn failed: {e}"))?;

    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    tracing::info!(
        "Successfully allocated remote port from remote:{remote_port} to localhost:{local_port}"
    );

    Ok((remote_port, SshPortForward { _child: child }))
}

/// Find a free port on the remote host.
async fn resolve_free_remote_port(ssh_args: &[String]) -> Result<u16, BoxError> {
    let output = tokio::process::Command::new("ssh")
        .args(ssh_args)
        .arg("--")
        .arg("python3 -c 'import socket; s=socket.socket(); s.bind((\"\",0)); print(s.getsockname()[1]); s.close()'")
        .output()
        .await
        .map_err(|e| format!("ssh failed: {e}"))?;
    if !output.status.success() {
        return Err("failed to find free remote port".into());
    }
    let port: u16 = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .map_err(|e| format!("invalid port: {e}"))?;
    Ok(port)
}

/// Guard that keeps an SSH port-forward process alive.
pub struct SshPortForward {
    _child: Child,
}

/// Prefix session IDs in a sessions map with the remote name.
fn prefix_sessions(
    name: &infinity_protocol::RemoteName,
    sessions: HashMap<infinity_protocol::ThreadRef, SessionInfo>,
) -> HashMap<infinity_protocol::ThreadRef, SessionInfo> {
    sessions
        .into_iter()
        .map(|(id, mut info)| {
            info.remote = Some(name.clone());
            for t in &mut info.threads {
                t.thread_id = t.thread_id.clone().prefixed(name);
                t.parent_thread_id = t.parent_thread_id.clone().prefixed(name);
            }
            (id.prefixed(name), info)
        })
        .collect()
}

/// An open SSH-forwarded connection: holds the SSH child process and temp
/// socket path so the tunnel stays alive and cleans up on drop.
struct SshTunnel {
    _child: Child,
    local_sock: std::path::PathBuf,
}

/// How the control worker reaches a remote daemon; per-session connections
/// reuse its local socket.
enum Tunnel {
    /// An SSH `-L` tunnel, torn down on drop.
    Ssh(SshTunnel),
    /// The remote daemon's socket, reachable directly.
    Direct(std::path::PathBuf),
}

impl Tunnel {
    fn local_sock(&self) -> &std::path::Path {
        match self {
            Tunnel::Ssh(tunnel) => &tunnel.local_sock,
            Tunnel::Direct(sock) => sock,
        }
    }
}

impl Drop for SshTunnel {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.local_sock);
    }
}

/// Resolve the remote daemon socket path by running `echo $HOME` over SSH.
async fn resolve_remote_sock(ssh_args: &[String]) -> Result<String, BoxError> {
    let output = tokio::process::Command::new("ssh")
        .args(ssh_args)
        .arg("--")
        .arg("echo $HOME/.infinity/daemon.sock")
        .output()
        .await
        .map_err(|e| format!("ssh spawn failed: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "ssh echo failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Open an SSH `-L` tunnel to the remote daemon's unix socket and connect.
async fn open_remote_connection(
    ssh_args: &[String],
) -> Result<(Framed<UnixStream, LengthDelimitedCodec>, SshTunnel), BoxError> {
    use std::process::Stdio;

    let remote_sock = resolve_remote_sock(ssh_args).await?;

    let local_sock =
        infinity_protocol::state_dir().join(format!("remote-{}.sock", uuid::Uuid::new_v4()));
    // Ensure no stale socket
    let _ = std::fs::remove_file(&local_sock);

    let mut child = tokio::process::Command::new("ssh")
        .args(ssh_args)
        .arg("-L")
        .arg(format!("{}:{}", local_sock.display(), remote_sock))
        .arg("-N")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("ssh tunnel spawn failed: {e}"))?;

    // Wait for the local socket to appear (SSH needs a moment to bind it)
    'outer: for _ in 0..10 {
        for _ in 0..50 {
            if local_sock.exists() {
                break 'outer;
            } else if let Ok(Some(e)) = child.try_wait() {
                return Err(format!("SSH child exited while waiting for connection, {e}").into());
            }

            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }

        tracing::warn!("SSH tunnel not ready, waiting for 5 seconds");
        tokio::time::sleep(std::time::Duration::from_millis(5000)).await;
    }

    let stream = UnixStream::connect(&local_sock)
        .await
        .map_err(|e| format!("connect to SSH tunnel socket failed: {e}"))?;

    let tunnel = SshTunnel {
        _child: child,
        local_sock,
    };

    Ok((Framed::new(stream, length_delimited_codec()), tunnel))
}

/// Long-running control worker for a single remote daemon.
/// Maintains the connection and directly broadcasts prefixed SessionsUpdated.
async fn control_worker(
    cfg: RemoteConfig,
    remotes: RemoteMap,
    broadcast_clients: BroadcastClients,
) {
    let name = cfg.name.clone();
    loop {
        tracing::info!("Remote '{}' connecting", name);
        let attempt_started = tokio::time::Instant::now();
        {
            let mut map = remotes.lock().expect("bug: mutex poisoned");
            if let Some(state) = map.get_mut(&name) {
                // Carry the previous failure over, so clients can still show
                // it while this attempt is in progress.
                let last_error = match &state.status {
                    RemoteStatus::Disconnected { reason } => Some(reason.clone()),
                    RemoteStatus::Connecting { last_error } => last_error.clone(),
                    RemoteStatus::Connected { .. } => None,
                };
                state.set_status(RemoteStatus::Connecting { last_error });
            }
            drop(map);
            broadcast(
                &broadcast_clients,
                DaemonMessage::RemotesUpdated {
                    remotes: build_remote_info_list(&remotes),
                },
            );
        }

        let reason = match control_worker_inner(&cfg, &remotes, &broadcast_clients).await {
            Ok(ControlExit::Reset) => {
                // A client found the tunnel broken and already reported the
                // remote as disconnected; reconnect promptly. The short floor
                // keeps a remote whose control connection works but whose
                // session channels keep failing from cycling in a hot loop
                // (each reconnect reports it connected, prompting clients to
                // Connect and fail again).
                tracing::info!("Remote '{}' tunnel reset, reconnecting", name);
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                continue;
            }
            Ok(ControlExit::Closed) => {
                tracing::info!("Remote '{}' control connection closed cleanly", name);
                "connection closed".to_owned()
            }
            Err(e) => {
                tracing::warn!("Remote '{}' control connection failed: {e}", name);
                e.to_string()
            }
        };

        // The tunnel is gone either way: stop advertising it so clients don't
        // try (and fail) to connect through a dead socket.
        {
            let mut map = remotes.lock().expect("bug: mutex poisoned");
            if let Some(state) = map.get_mut(&name) {
                state.set_status(RemoteStatus::Disconnected { reason });
                state.sessions.clear();
                state.local_sock = None;
                state.reset = None;
            }
        }
        broadcast(
            &broadcast_clients,
            DaemonMessage::RemotesUpdated {
                remotes: build_remote_info_list(&remotes),
            },
        );

        tokio::time::sleep_until(attempt_started + RECONNECT_INTERVAL).await;
    }
}

/// Why a control connection ended without an error.
enum ControlExit {
    /// The remote closed the connection.
    Closed,
    /// A client found the tunnel broken and requested a reconnect.
    Reset,
}

async fn control_worker_inner(
    cfg: &RemoteConfig,
    remotes: &RemoteMap,
    broadcast_clients: &BroadcastClients,
) -> Result<ControlExit, BoxError> {
    let name = &cfg.name;
    let (mut framed, tunnel) = match &cfg.socket {
        Some(sock) => {
            let stream = UnixStream::connect(sock)
                .await
                .map_err(|e| format!("connect to {} failed: {e}", sock.display()))?;
            (
                Framed::new(stream, length_delimited_codec()),
                Tunnel::Direct(sock.clone()),
            )
        }
        None => {
            let (framed, tunnel) = open_remote_connection(&cfg.ssh_args).await?;
            (framed, Tunnel::Ssh(tunnel))
        }
    };

    tracing::info!("Established remote connection to {name}");

    // Read Welcome
    let first = framed
        .next()
        .await
        .ok_or("remote closed before Welcome")?
        .map_err(|e| format!("read error: {e}"))?;
    let welcome: DaemonMessage =
        serde_json::from_slice(&first).map_err(|e| format!("invalid Welcome: {e}"))?;

    let DaemonMessage::Welcome {
        sessions,
        available_models,
        failed_providers,
        ..
    } = welcome
    else {
        return Err("expected Welcome as first message".into());
    };

    tracing::debug!("Received remote sessions {:?}", &sessions);

    // Update state and broadcast prefixed sessions. Storing the tunnel's local
    // socket path lets connect_remote_session reuse it.
    let prefixed = prefix_sessions(name, sessions.clone());
    let reset = Arc::new(tokio::sync::Notify::new());
    {
        let mut map = remotes.lock().expect("bug: mutex poisoned");
        if let Some(state) = map.get_mut(name) {
            state.local_sock = Some(tunnel.local_sock().to_owned());
            state.reset = Some(reset.clone());
            state.set_status(RemoteStatus::Connected {
                available_models,
                failed_providers,
            });
            state.sessions = sessions;
        }
    }
    broadcast(
        broadcast_clients,
        DaemonMessage::SessionsUpdated { sessions: prefixed },
    );
    broadcast(
        broadcast_clients,
        DaemonMessage::RemotesUpdated {
            remotes: build_remote_info_list(remotes),
        },
    );
    tracing::info!("Remote '{}' connected", name);

    // Listen for SessionsUpdated
    loop {
        let frame = tokio::select! {
            frame = framed.next() => frame,
            () = reset.notified() => return Ok(ControlExit::Reset),
        };
        let Some(frame) = frame else {
            return Ok(ControlExit::Closed);
        };
        let bytes = frame.map_err(|e| format!("read error: {e}"))?;
        let msg: DaemonMessage =
            serde_json::from_slice(&bytes).map_err(|e| format!("parse error: {e}"))?;

        if let DaemonMessage::SessionsUpdated { sessions } = msg {
            let prefixed = prefix_sessions(name, sessions.clone());
            let mut map = remotes.lock().expect("bug: mutex poisoned");
            if let Some(state) = map.get_mut(name) {
                for (id, info) in sessions {
                    state.sessions.insert(id, info);
                }
            }
            drop(map);
            broadcast(
                broadcast_clients,
                DaemonMessage::SessionsUpdated { sessions: prefixed },
            );
        }
    }
}

fn build_remote_info_list(remotes: &RemoteMap) -> Vec<infinity_protocol::RemoteInfo> {
    let map = remotes.lock().expect("bug: mutex poisoned");
    map.iter()
        .map(|(name, state)| infinity_protocol::RemoteInfo {
            name: name.clone(),
            status: state.status.clone(),
            status_since: Some(state.status_since.clone()),
        })
        .collect()
}

fn broadcast(bc: &BroadcastClients, msg: DaemonMessage) {
    bc.lock()
        .expect("bug: mutex poisoned")
        .retain(|tx| tx.send(msg.clone()).is_ok());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn welcome() -> Bytes {
        Bytes::from(
            serde_json::to_vec(&DaemonMessage::Welcome {
                sessions: HashMap::new(),
                available_models: Vec::new(),
                default_model_name: String::new(),
                default_context_window: 0,
                provider_name: String::new(),
                remotes: Vec::new(),
                failed_providers: Vec::new(),
            })
            .expect("bug: serialization failed"),
        )
    }

    /// The reconnect delay is measured from the start of the previous attempt:
    /// a connection that drops after being up for a while reconnects
    /// immediately, while one that fails right away waits out the rest of
    /// [`RECONNECT_INTERVAL`].
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn reconnect_delay_counts_from_previous_attempt() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let sock = dir.path().join("remote.sock");
        let listener = tokio::net::UnixListener::bind(&sock).expect("bind test socket");

        tokio::task::LocalSet::new()
            .run_until(async move {
                let broadcast_clients: BroadcastClients = Arc::default();
                let _remotes = RemoteDaemons::new(
                    vec![RemoteConfig {
                        name: "box".into(),
                        ssh_args: Vec::new(),
                        socket: Some(sock),
                    }],
                    broadcast_clients,
                    Arc::new(crate::clock::SystemClock),
                );

                let accept = async || {
                    let (stream, _) = listener.accept().await.expect("accept control connection");
                    let mut framed = Framed::new(stream, length_delimited_codec());
                    framed.send(welcome()).await.expect("send Welcome");
                    (tokio::time::Instant::now(), framed)
                };

                // Stays connected well past the interval, then drops: the
                // worker reconnects right away.
                let (_, first) = accept().await;
                tokio::time::sleep(RECONNECT_INTERVAL * 6).await;
                drop(first);
                let dropped = tokio::time::Instant::now();
                let (second_at, second) = accept().await;
                assert!(
                    second_at - dropped < RECONNECT_INTERVAL,
                    "reconnect after a long-lived connection should be immediate, took {:?}",
                    second_at - dropped
                );

                // Drops immediately: the next attempt waits for the interval
                // since this attempt started.
                drop(second);
                let (third_at, _third) = accept().await;
                assert!(
                    third_at - second_at >= RECONNECT_INTERVAL - std::time::Duration::from_millis(100),
                    "a quickly failing connection should be retried at most every {RECONNECT_INTERVAL:?}, took {:?}",
                    third_at - second_at
                );
            })
            .await;
    }
}
