//! Daemon client mode — connects to the infinity daemon over a unix socket
//! (or in-memory channels) and bridges the protocol messages to the terminal.

use std::collections::HashMap;

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use infinity_protocol::{
    ClientMessage, DaemonMessage, ModelRef, SessionInfo, ThreadRef, TokenUsage,
    length_delimited_codec,
};
use std::path::PathBuf;
use tokio::io::AsyncBufReadExt;
use tokio::net::UnixStream;
use tokio::sync::mpsc;
use tokio_util::codec::{Framed, LengthDelimitedCodec};

use crate::display::DisplayEvent;
use crate::term_io::{EventSource, TermOut};
use crate::terminal::{DetachResult, SessionChanged};

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Convert the daemon's token-usage report into the usage shape the
/// terminal's context indicator consumes.
fn convert_token_usage(u: &TokenUsage) -> infinity_provider_protocol::Usage {
    let input = u.input_tokens.unwrap_or(0);
    let output = u.output_tokens.unwrap_or(0);
    infinity_provider_protocol::Usage {
        input_tokens: input,
        output_tokens: output,
        total_tokens: u.total_tokens.unwrap_or(input + output),
        cached_input_tokens: 0,
    }
}

/// Convert a DaemonMessage into a (thread_id, DisplayEvent) tuple.
/// Returns None for messages that are handled separately (Connected, Welcome, etc.).
fn daemon_msg_to_display(msg: DaemonMessage) -> Option<(Option<ThreadRef>, DisplayEvent)> {
    Some(match msg {
        DaemonMessage::StartOutput { thread_id } => (thread_id, DisplayEvent::StartOutput),
        DaemonMessage::TextChunk { thread_id, chunk } => {
            (thread_id, DisplayEvent::TextChunk { chunk })
        }
        DaemonMessage::ToolCall {
            name,
            args,
            thread_id,
            display_as,
        } => (
            thread_id,
            DisplayEvent::ToolCall {
                name,
                args: serde_json::from_str(&args)
                    .expect("bug: tool call args should be valid JSON"),
                display_as,
            },
        ),
        DaemonMessage::ToolResult {
            segments,
            thread_id,
        } => (thread_id, DisplayEvent::ToolResult { segments }),
        DaemonMessage::Info { thread_id, text } => (thread_id, DisplayEvent::Info(text)),
        DaemonMessage::ResponseDone {
            thread_id,
            token_usage,
        } => (
            thread_id,
            DisplayEvent::ResponseDone(token_usage.as_ref().map(convert_token_usage)),
        ),
        DaemonMessage::UserInputEcho { thread_id, text } => {
            (thread_id, DisplayEvent::UserInput(text))
        }
        DaemonMessage::SubscriptionEvent {
            name,
            text,
            thread_id,
        } => (thread_id, DisplayEvent::SubscriptionEvent { name, text }),
        DaemonMessage::OAuthRequired {
            thread_id,
            auth_url,
        } => (thread_id, DisplayEvent::OAuthRequired { auth_url }),
        DaemonMessage::UserChoiceRequired {
            thread_id,
            id,
            prompt,
            choices,
            default,
        } => (
            thread_id,
            DisplayEvent::UserChoiceRequired {
                id,
                prompt,
                choices,
                default,
                response_url: String::new(),
            },
        ),
        DaemonMessage::UserChoiceComplete { choice_id } => {
            (None, DisplayEvent::UserChoiceComplete { choice_id })
        }
        DaemonMessage::ThinkingStart { thread_id } => (thread_id, DisplayEvent::ThinkingStart),
        DaemonMessage::ThinkingEnd { thread_id } => (thread_id, DisplayEvent::ThinkingEnd),
        DaemonMessage::ThinkingChunk { thread_id, chunk } => {
            (thread_id, DisplayEvent::ThinkingChunk { chunk })
        }
        DaemonMessage::CompactionApplied { thread_id } => {
            (thread_id, DisplayEvent::CompactionApplied)
        }
        DaemonMessage::Error { thread_id, text } => {
            (thread_id, DisplayEvent::Info(format!("Error: {text}")))
        }
        DaemonMessage::Connected { .. }
        | DaemonMessage::Welcome { .. }
        | DaemonMessage::Replay { .. }
        | DaemonMessage::SessionsUpdated { .. }
        | DaemonMessage::FavoriteModelsUpdated { .. }
        | DaemonMessage::ModelSwitched { .. }
        | DaemonMessage::DisconnectNotIdle
        | DaemonMessage::DetachedIdle
        | DaemonMessage::EmigrateResult { .. }
        | DaemonMessage::MigrateStarted { .. }
        | DaemonMessage::MigrateComplete { .. }
        | DaemonMessage::MigrateError { .. }
        | DaemonMessage::ImportComplete { .. }
        | DaemonMessage::RapServersBooted { .. }
        | DaemonMessage::RemotesUpdated { .. }
        | DaemonMessage::ViewUpdate { .. }
        | DaemonMessage::DirectoryListing { .. } => return None,
    })
}

pub async fn ensure_daemon_running() -> Result<UnixStream, BoxError> {
    if let Ok(stream) = UnixStream::connect(&infinity_protocol::socket_path()).await {
        return Ok(stream);
    }
    launch_daemon().await?;
    // The daemon binds its socket before announcing readiness, so a single
    // connect attempt suffices.
    UnixStream::connect(&infinity_protocol::socket_path())
        .await
        .map_err(|e| {
            format!("daemon reported ready but connecting to its socket failed: {e}").into()
        })
}

/// Returns the pid of the running daemon, or `None` if it is not running.
/// Probes the pid recorded in the pid file with signal 0: only `ESRCH` (no
/// such process) is treated as not running, so a stale pid file (e.g. left
/// behind by a crash) is detected while an unsignalable-but-alive process
/// (`EPERM`) is not misreported as stopped. Pid reuse is an accepted risk:
/// the daemon removes its pid file on clean shutdown, and both the file and
/// the daemon are per-user.
pub fn running_daemon_pid() -> Option<i32> {
    let pid_str = std::fs::read_to_string(infinity_protocol::pid_path()).ok()?;
    let pid: i32 = pid_str.trim().parse().ok()?;
    match nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None) {
        Err(nix::errno::Errno::ESRCH) => None,
        _ => Some(pid),
    }
}

/// Stop the running daemon: send SIGTERM and wait for the process to fully
/// exit (so its shutdown cleanup of the socket and pid files completes).
/// Returns `Ok(Some(pid))` if a daemon was stopped, `Ok(None)` if no daemon
/// is running.
pub async fn stop_daemon() -> Result<Option<i32>, BoxError> {
    let Some(pid) = running_daemon_pid() else {
        return Ok(None);
    };
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(pid),
        nix::sys::signal::Signal::SIGTERM,
    )
    .map_err(|e| format!("failed to send SIGTERM to daemon (pid {pid}): {e}"))?;
    println!("stopping daemon (pid {pid})...");
    wait_for_daemon_exit(pid).await?;
    Ok(Some(pid))
}

/// How long to wait for the daemon to exit after SIGTERM. Generous because
/// shutdown cleans up all active sessions.
const DAEMON_SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Restart the daemon: stop the running instance (if any), then launch a
/// fresh one.
pub async fn restart_daemon() -> Result<(), BoxError> {
    if stop_daemon().await?.is_none() {
        println!("daemon is not running — starting a fresh one");
    }
    launch_daemon().await?;
    println!("daemon started");
    Ok(())
}

/// Wait until the given pid no longer exists, or error out after
/// [`DAEMON_SHUTDOWN_TIMEOUT`].
async fn wait_for_daemon_exit(pid: i32) -> Result<(), BoxError> {
    let deadline = tokio::time::Instant::now() + DAEMON_SHUTDOWN_TIMEOUT;
    // Signal 0 probes liveness without delivering a signal; only ESRCH means
    // the process is gone (see `running_daemon_pid`).
    while !matches!(
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None),
        Err(nix::errno::Errno::ESRCH)
    ) {
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "daemon (pid {pid}) did not exit within {}s after SIGTERM",
                DAEMON_SHUTDOWN_TIMEOUT.as_secs()
            )
            .into());
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    Ok(())
}

/// How long to wait for a launched daemon to either report readiness or
/// exit. Generous because daemon startup spawns model provider processes.
const DAEMON_STARTUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Path to the CLI binary to spawn as the daemon. Usually the current
/// executable, but after a self-update `/proc/self/exe` on Linux points at
/// the replaced (deleted) inode and its path ends with " (deleted)" — strip
/// that marker so we spawn the freshly installed binary at the original path.
fn daemon_exe_path() -> Result<PathBuf, BoxError> {
    let exe = std::env::current_exe()?;
    if let Some(s) = exe.to_str()
        && let Some(stripped) = s.strip_suffix(" (deleted)")
    {
        return Ok(PathBuf::from(stripped));
    }
    Ok(exe)
}

/// Launch the daemon as a background process and wait until it prints its
/// ready line on stdout. If the daemon exits first (e.g. a configuration
/// error), the error includes everything it printed to stdout/stderr, which
/// would otherwise be invisible for a detached process.
pub async fn launch_daemon() -> Result<(), BoxError> {
    let current_exe = daemon_exe_path()?;
    let mut child = tokio::process::Command::new(&current_exe)
        .arg("daemon")
        .env(
            "RUST_LOG",
            std::env::var_os("RUST_LOG").unwrap_or("debug".into()),
        )
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;

    let stdout = child
        .stdout
        .take()
        .expect("bug: piped child stdout missing");
    let stderr = child
        .stderr
        .take()
        .expect("bug: piped child stderr missing");
    let mut stdout_lines = tokio::io::BufReader::new(stdout).lines();

    // Accumulate stderr in the background for the failure report.
    let stderr_task = tokio::task::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut out = String::new();
        let mut reader = tokio::io::BufReader::new(stderr);
        let _ = reader.read_to_string(&mut out).await;
        out
    });

    let timeout = tokio::time::sleep(DAEMON_STARTUP_TIMEOUT);
    tokio::pin!(timeout);

    // Race the ready line against the daemon exiting.
    let mut stdout_so_far = String::new();
    let exit_status = loop {
        tokio::select! {
            line = stdout_lines.next_line() => match line {
                Ok(Some(line)) if line == infinity_daemon::DAEMON_READY_LINE => {
                    // Leave the daemon running detached; dropping the child
                    // handle and pipes does not kill it.
                    stderr_task.abort();
                    return Ok(());
                }
                Ok(Some(line)) => {
                    stdout_so_far.push_str(&line);
                    stdout_so_far.push('\n');
                }
                // stdout closed without the ready line: the daemon is
                // exiting; reap it below (with a timeout in case it
                // lingers with closed pipes).
                Ok(None) | Err(_) => {
                    match tokio::time::timeout(std::time::Duration::from_secs(5), child.wait())
                        .await
                    {
                        Ok(status) => break status?,
                        Err(_) => {
                            let _ = child.start_kill();
                            break child.wait().await?;
                        }
                    }
                }
            },
            status = child.wait() => break status?,
            _ = &mut timeout => {
                // Still booting: leave it running (it may just be slow) but
                // stop waiting.
                return Err(format!(
                    "daemon did not report ready within {}s; check ~/.infinity/daemon.log",
                    DAEMON_STARTUP_TIMEOUT.as_secs()
                ).into());
            }
        }
    };

    // Drain anything still buffered on stdout, then collect stderr.
    while let Ok(Some(line)) = stdout_lines.next_line().await {
        stdout_so_far.push_str(&line);
        stdout_so_far.push('\n');
    }
    let stderr_so_far = stderr_task.await.unwrap_or_default();

    let mut report = format!("daemon exited during startup ({exit_status})");
    if !stdout_so_far.trim().is_empty() {
        report.push_str(&format!(
            "\n--- daemon stdout ---\n{}",
            stdout_so_far.trim_end()
        ));
    }
    if !stderr_so_far.trim().is_empty() {
        report.push_str(&format!(
            "\n--- daemon stderr ---\n{}",
            stderr_so_far.trim_end()
        ));
    }
    Err(report.into())
}

/// Send a task to the daemon and exit without opening the TUI.
pub async fn run_headless(message: String) -> Result<(), BoxError> {
    let stream = ensure_daemon_running().await?;
    let mut framed = Framed::new(stream, length_delimited_codec());

    /// Receive the next DaemonMessage from the framed socket.
    async fn recv(
        framed: &mut Framed<UnixStream, LengthDelimitedCodec>,
    ) -> Result<DaemonMessage, BoxError> {
        match framed.next().await {
            Some(Ok(bytes)) => Ok(serde_json::from_slice::<DaemonMessage>(&bytes)
                .expect("bug: failed to deserialize daemon message")),
            _ => Err("daemon disconnected".into()),
        }
    }

    // Read Welcome (must be first message).
    match recv(&mut framed).await? {
        DaemonMessage::Welcome { .. } => {}
        DaemonMessage::Error { text, .. } => return Err(text.into()),
        _ => return Err("expected Welcome from daemon".into()),
    }

    let cwd = std::env::current_dir()?;

    // Create a new session.
    let msg = ClientMessage::CreateSession {
        cwd,
        location: None,
        model: None,
        keeps_session_alive: true,
    };
    framed.send(Bytes::from(serde_json::to_vec(&msg)?)).await?;

    // Wait for Connected to get the session ID.
    let session_id = loop {
        match recv(&mut framed).await? {
            DaemonMessage::Connected { root_thread_id, .. } => break root_thread_id,
            DaemonMessage::Error { text, .. } => return Err(text.into()),
            _ => continue, // skip SessionsUpdated, etc.
        }
    };

    // Send the user's message.
    let msg = ClientMessage::UserInput {
        thread_id: session_id.clone(),
        text: message,
    };
    framed.send(Bytes::from(serde_json::to_vec(&msg)?)).await?;

    // Wait for the agent to start processing before disconnecting,
    // so the session isn't killed by the idle check. Also surface any
    // initialization errors.
    loop {
        match recv(&mut framed).await? {
            DaemonMessage::StartOutput { .. } => break,
            DaemonMessage::Error { text, .. } => return Err(text.into()),
            _ => continue,
        }
    }

    // Disconnect (agent keeps running in the background).
    let msg = ClientMessage::Disconnect;
    framed.send(Bytes::from(serde_json::to_vec(&msg)?)).await?;

    println!("Session {session_id} created — agent is running in the background.");
    println!("To connect: infinity --session '{session_id}'");

    Ok(())
}

/// Paces reconnecting after the daemon closes an established connection: the
/// first reconnect is immediate, but if the daemon keeps closing connections
/// before a session reaches `Connected` (e.g. a remote session whose channel
/// closes right after Connect), back off exponentially instead of spinning.
#[derive(Default)]
pub struct ReconnectBackoff {
    closes_without_connected: u32,
}

impl ReconnectBackoff {
    const MIN: std::time::Duration = std::time::Duration::from_millis(250);
    const MAX: std::time::Duration = std::time::Duration::from_secs(5);

    /// Note a message from the daemon; `Connected` resets the backoff.
    pub fn observe(&mut self, msg: &DaemonMessage) {
        if matches!(msg, DaemonMessage::Connected { .. }) {
            self.closes_without_connected = 0;
        }
    }

    /// The delay before reconnecting after the connection was closed.
    pub fn next_delay(&mut self) -> std::time::Duration {
        let delay = match self.closes_without_connected {
            0 => std::time::Duration::ZERO,
            n => Self::MIN
                .saturating_mul(1 << (n - 1).min(16))
                .min(Self::MAX),
        };
        self.closes_without_connected = self.closes_without_connected.saturating_add(1);
        delay
    }
}

/// Re-establish the daemon connection after it was closed, (re)launching the
/// daemon if needed. Returns `None` (after logging) if that fails, so the
/// caller can shut the client down.
async fn reconnect_to_daemon(
    delay: std::time::Duration,
) -> Option<Framed<UnixStream, LengthDelimitedCodec>> {
    tokio::time::sleep(delay).await;
    match ensure_daemon_running().await {
        Ok(stream) => Some(Framed::new(stream, length_delimited_codec())),
        Err(e) => {
            tracing::error!("failed to reconnect to daemon: {e}");
            None
        }
    }
}

/// Connect to the daemon over a unix socket (serialized framing).
pub async fn run_with_daemon(
    initial_message: Option<String>,
    session: Option<String>,
) -> Result<(), BoxError> {
    let stream = ensure_daemon_running().await?;
    let mut framed = Framed::new(stream, length_delimited_codec());
    let mut backoff = ReconnectBackoff::default();

    let (to_daemon_tx, mut to_daemon_rx) = mpsc::unbounded_channel::<ClientMessage>();
    let (from_daemon_tx, from_daemon_rx) = mpsc::unbounded_channel::<DaemonMessage>();

    tokio::pin! {
        let client_fut = run_client(
            crate::term_io::CrosstermTerm::new(),
            crate::term_io::CrosstermEvents,
            std::env::current_dir().unwrap_or_default(),
            from_daemon_rx,
            to_daemon_tx,
            initial_message,
            session,
            None,
        );
    }

    loop {
        tokio::select! {
            msg = to_daemon_rx.recv() => {
                let Some(msg) = msg else { // intentional shut down, terminal disconnecting from daemon
                    drop(from_daemon_tx);
                    return client_fut.await;
                };
                let bytes = Bytes::from(serde_json::to_vec(&msg).expect("bug: failed to serialize daemon message"));
                if framed.send(bytes).await.is_err() {
                    tracing::error!("failed to send message to daemon, it may have disconnected");
                    drop(from_daemon_tx);
                    return client_fut.await;
                }
            }
            client_res = &mut client_fut => {
                #[expect(clippy::let_underscore_future, reason = "dropping completed future")]
                let _ = client_fut;
                // TODO(shadaj): maybe use join to simplify the state management?
                // Drain any remaining messages (e.g. Disconnect) before closing the socket.
                while let Some(msg) = to_daemon_rx.recv().await {
                    let bytes = Bytes::from(serde_json::to_vec(&msg).expect("bug: failed to serialize daemon message"));
                    let _ = framed.send(bytes).await;
                }
                return client_res;
            }
            frame = framed.next() => {
                match frame {
                    Some(Ok(bytes)) => {
                        let msg = serde_json::from_slice::<DaemonMessage>(&bytes).expect("bug: failed to deserialize daemon message");
                        backoff.observe(&msg);
                        let _ = from_daemon_tx.send(msg);
                    }
                    closed => {
                        // The daemon closes the connection when it loses (or
                        // can't reach) a remote session; reconnect (right away
                        // unless it keeps happening). run_client re-attaches
                        // when it sees the new Welcome.
                        match closed {
                            Some(Err(e)) => tracing::error!("error reading from daemon socket: {e}"),
                            _ => tracing::warn!("Daemon closed the connection, reconnecting"),
                        }
                        // Keep the UI running while waiting to reconnect.
                        let reconnect = reconnect_to_daemon(backoff.next_delay());
                        let new_framed = tokio::select! {
                            new_framed = reconnect => new_framed,
                            client_res = &mut client_fut => return client_res,
                        };
                        let Some(new_framed) = new_framed else {
                            drop(from_daemon_tx);
                            return client_fut.await;
                        };
                        framed = new_framed;
                    }
                }
            }
        }
    }
}

/// Tracks the session the client wants to be attached to, so it can re-attach
/// after the daemon connection is re-established. The daemon closes the
/// connection when it loses (or can't reach) a remote session; re-attaching is
/// deferred until that remote is reported connected again.
struct Reconnect {
    /// The session to (re-)attach to; `None` after an explicit detach.
    target: Option<ThreadRef>,
    /// A Connect to `target` is deferred until its remote is connected.
    awaiting_remote: bool,
    /// Latest remote statuses from the daemon.
    remotes: Vec<infinity_protocol::RemoteInfo>,
}

impl Reconnect {
    /// Whether the session's host (local, or its remote) can accept a Connect.
    fn host_ready(&self, session: &ThreadRef) -> bool {
        let Some(remote) = &session.remote else {
            return true;
        };
        self.remotes.iter().any(|r| {
            &r.name == remote
                && matches!(r.status, infinity_protocol::RemoteStatus::Connected { .. })
        })
    }

    /// Connect to `target`, or defer until its remote is connected.
    fn connect(&mut self, target: ThreadRef, to_daemon: &mpsc::UnboundedSender<ClientMessage>) {
        self.awaiting_remote = !self.host_ready(&target);
        if !self.awaiting_remote {
            let _ = to_daemon.send(ClientMessage::Connect {
                root_thread_id: target.clone(),
                thread_id: None,
                keeps_session_alive: true,
            });
        }
        self.target = Some(target);
    }

    /// Forget the target (explicit detach / shutdown / archive).
    fn clear(&mut self) {
        self.target = None;
        self.awaiting_remote = false;
    }
}

/// Run in-memory mode — no serialization, direct channel passing.
pub async fn run_in_memory(
    from_daemon_rx: mpsc::UnboundedReceiver<DaemonMessage>,
    to_daemon_tx: mpsc::UnboundedSender<ClientMessage>,
    initial_message: Option<String>,
    session: Option<String>,
    startup_info: Option<String>,
) -> Result<(), BoxError> {
    run_client(
        crate::term_io::CrosstermTerm::new(),
        crate::term_io::CrosstermEvents,
        std::env::current_dir().unwrap_or_default(),
        from_daemon_rx,
        to_daemon_tx,
        initial_message,
        session,
        startup_info,
    )
    .await
}

/// Core client logic — works with channels regardless of transport, and any
/// terminal implementation. Production wrappers pass the crossterm-backed
/// terminal and the process cwd; tests substitute a virtual terminal,
/// scripted events, and a temp cwd.
#[expect(clippy::too_many_arguments, reason = "explicit client wiring")]
pub async fn run_client<T, E>(
    term: T,
    events: E,
    cwd: PathBuf,
    mut from_daemon: mpsc::UnboundedReceiver<DaemonMessage>,
    to_daemon: mpsc::UnboundedSender<ClientMessage>,
    initial_message: Option<String>,
    session: Option<String>,
    startup_info: Option<String>,
) -> Result<(), BoxError>
where
    T: TermOut + 'static,
    E: EventSource + 'static,
{
    // Read Welcome
    let welcome = from_daemon.recv().await.ok_or("daemon disconnected")?;
    let (
        model_name,
        context_window,
        sessions,
        available_models,
        provider_name,
        remotes,
        failed_providers,
        favorite_models,
    ) = match welcome {
        DaemonMessage::Welcome {
            default_model_name,
            default_context_window,
            sessions,
            available_models,
            provider_name,
            remotes,
            failed_providers,
            favorite_models,
        } => (
            default_model_name,
            default_context_window,
            sessions,
            available_models,
            provider_name,
            remotes,
            failed_providers,
            favorite_models,
        ),
        DaemonMessage::Error { text, .. } => return Err(text.into()),
        _ => return Err("expected Welcome from daemon".into()),
    };

    let (display_tx, display_rx) = mpsc::unbounded_channel::<(Option<ThreadRef>, DisplayEvent)>();
    let (input_tx, input_rx) = mpsc::unbounded_channel::<String>();
    let (load_session_tx, load_session_rx) = mpsc::unbounded_channel::<(Option<ThreadRef>, bool)>();
    let (model_switch_tx, model_switch_rx) = mpsc::unbounded_channel::<ModelRef>();
    let (session_tx, session_rx) = mpsc::unbounded_channel::<SessionChanged>();
    let (model_switched_tx, model_switched_rx) =
        mpsc::unbounded_channel::<crate::terminal::ModelSwitched>();
    let (sessions_updated_tx, sessions_updated_rx) =
        mpsc::unbounded_channel::<HashMap<ThreadRef, SessionInfo>>();
    let (remotes_updated_tx, remotes_updated_rx) =
        mpsc::unbounded_channel::<Vec<infinity_protocol::RemoteInfo>>();
    let (soft_detach_tx, soft_detach_rx) = mpsc::unbounded_channel::<()>();
    let (detach_result_tx, detach_result_rx) = mpsc::unbounded_channel::<DetachResult>();
    let (choice_answered_tx, choice_answered_rx) =
        mpsc::unbounded_channel::<(infinity_protocol::ChoiceId, usize)>();
    let (favorites_tx, favorites_rx) = mpsc::unbounded_channel::<Vec<ModelRef>>();
    let (favorites_updated_tx, favorites_updated_rx) =
        mpsc::unbounded_channel::<crate::terminal::FavoritesUpdated>();

    if let Some(info) = startup_info {
        let _ = display_tx.send((None, DisplayEvent::Info(info)));
    }
    // Let the user know why some configured providers' models are missing.
    for failure in &failed_providers {
        let _ = display_tx.send((
            None,
            DisplayEvent::Info(format!(
                "✦ Provider '{}' is unavailable: {}",
                failure.provider_id, failure.error
            )),
        ));
    }

    let mut reconnect = Reconnect {
        target: None,
        awaiting_remote: false,
        remotes: remotes.clone(),
    };

    // If --session was provided, connect to it immediately (supports prefix matching).
    if let Some(ref session_id) = session {
        let matches: Vec<(&ThreadRef, String)> = sessions
            .keys()
            .map(|k| (k, k.to_string()))
            .filter(|(_, rendered)| rendered.starts_with(session_id.as_str()))
            .collect();
        let resolved = match matches.len() {
            0 => return Err(format!("no session found matching prefix '{session_id}'").into()),
            1 => matches[0].0.clone(),
            _ => {
                return Err(format!(
                    "ambiguous session prefix '{session_id}' — matches: {}",
                    matches
                        .iter()
                        .map(|(_, rendered)| rendered.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
                .into());
            }
        };
        reconnect.connect(resolved, &to_daemon);
    }

    let mut terminal_handle = tokio::task::spawn_local(crate::terminal::run(
        term,
        events,
        input_tx,
        display_rx,
        model_name,
        provider_name,
        context_window,
        sessions,
        load_session_tx,
        model_switch_tx,
        available_models,
        favorite_models,
        favorites_tx,
        favorites_updated_rx,
        remotes,
        initial_message,
        session_rx,
        model_switched_rx,
        sessions_updated_rx,
        remotes_updated_rx,
        soft_detach_tx,
        detach_result_rx,
        choice_answered_tx,
    ));

    let mut active_session: Option<ThreadRef> = None;
    let mut pending_input: Vec<String> = Vec::new();
    // The model most recently selected via the model picker. Stored locally so
    // it can be passed when creating new sessions, even if no session is active.
    let mut selected_model: Option<ModelRef> = None;
    let mut terminal_result: Option<Result<Result<bool, BoxError>, tokio::task::JoinError>> = None;
    let mut pending_soft_detach = false;

    {
        // move into a local scope so they drop when the loop exits
        let mut input_rx = input_rx;
        let display_tx = display_tx;
        let mut load_session_rx = load_session_rx;
        let mut model_switch_rx = model_switch_rx;
        let session_tx = session_tx;
        let sessions_updated_tx = sessions_updated_tx;
        let remotes_updated_tx = remotes_updated_tx;
        let mut soft_detach_rx = soft_detach_rx;
        let detach_result_tx = detach_result_tx;
        let mut choice_answered_rx = choice_answered_rx;
        let mut favorites_rx = favorites_rx;
        let favorites_updated_tx = favorites_updated_tx;

        loop {
            tokio::select! {
                biased;

                msg = from_daemon.recv() => {
                    let Some(msg) = msg else {
                        break;
                    };
                    match msg {
                        DaemonMessage::Welcome {
                            sessions,
                            remotes,
                            favorite_models,
                            default_model_name,
                            default_context_window,
                            provider_name,
                            ..
                        } => {
                            // The connection to the daemon was re-established
                            // (e.g. the daemon closed it after losing a remote
                            // session): refresh state and re-attach.
                            let _ = sessions_updated_tx.send(sessions);
                            let _ = favorites_updated_tx.send(crate::terminal::FavoritesUpdated {
                                favorite_models,
                                default_model_name,
                                default_provider_id: provider_name,
                                default_context_window,
                            });
                            let _ = remotes_updated_tx.send(remotes.clone());
                            reconnect.remotes = remotes;
                            if let Some(target) = reconnect.target.clone() {
                                reconnect.connect(target, &to_daemon);
                            }
                        }
                        DaemonMessage::Connected { root_thread_id, title, total_tokens_used, model_name, context_window, provider_id, .. } => {
                            active_session = Some(root_thread_id.clone());
                            reconnect.target = Some(root_thread_id.clone());
                            reconnect.awaiting_remote = false;
                            let _ = session_tx.send(SessionChanged { session_id: root_thread_id, title, total_tokens_used, model_name, context_window, provider_id });
                            for text in pending_input.drain(..) {
                                let sid = active_session.as_ref().expect("bug: active_session should be set after Connected").clone();
                                let _ = to_daemon.send(ClientMessage::UserInput { thread_id: sid, text });
                            }
                        }
                        DaemonMessage::ModelSwitched { thread_id, model_name, context_window, provider_id } => {
                            let _ = model_switched_tx.send(crate::terminal::ModelSwitched {
                                thread_id, model_name, provider_id, context_window,
                            });
                        }
                        DaemonMessage::Replay { history, pending_choices, in_progress, .. } => {
                            for m in history {
                                if let Some(evt) = daemon_msg_to_display(m) {
                                    let _ = display_tx.send(evt);
                                }
                            }
                            // End-of-replay marker: closes any open stream/spinner
                            // state. Deliberately carries no usage info so it does
                            // not clobber the total from the Connected message.
                            // Skipped when the response is still in progress — the
                            // spinner state implied by the end of the history (e.g.
                            // mid-thinking) is live, and more events will follow.
                            if !in_progress {
                                let _ = display_tx.send((None, DisplayEvent::ResponseDone(None)));
                            }
                            for m in pending_choices {
                                if let Some(evt) = daemon_msg_to_display(m) {
                                    let _ = display_tx.send(evt);
                                }
                            }
                        }
                        DaemonMessage::SessionsUpdated { sessions } => {
                            let _ = sessions_updated_tx.send(sessions);
                        }
                        DaemonMessage::FavoriteModelsUpdated {
                            favorite_models,
                            default_model_name,
                            default_context_window,
                            provider_name,
                        } => {
                            let _ = favorites_updated_tx.send(crate::terminal::FavoritesUpdated {
                                favorite_models,
                                default_model_name,
                                default_provider_id: provider_name,
                                default_context_window,
                            });
                        }
                        DaemonMessage::RemotesUpdated { remotes } => {
                            let _ = remotes_updated_tx.send(remotes.clone());
                            reconnect.remotes = remotes;
                            if reconnect.awaiting_remote
                                && let Some(target) = reconnect.target.clone()
                                && reconnect.host_ready(&target)
                            {
                                reconnect.connect(target, &to_daemon);
                            }
                        }
                        DaemonMessage::DisconnectNotIdle => {
                            if pending_soft_detach {
                                pending_soft_detach = false;
                                let _ = detach_result_tx.send(DetachResult::NotIdle);
                            }
                        }
                        DaemonMessage::DetachedIdle => {
                            if pending_soft_detach {
                                pending_soft_detach = false;
                                active_session = None;
                                reconnect.clear();
                                let _ = detach_result_tx.send(DetachResult::Idle);
                            }
                        }
                        msg => {
                            if let Some(evt) = daemon_msg_to_display(msg) {
                                let _ = display_tx.send(evt);
                            }
                        }
                    }
                }

                msg = soft_detach_rx.recv() => {
                    let Some(()) = msg else { break };
                    if let Some(ref sid) = active_session {
                        pending_soft_detach = true;
                        let _ = to_daemon.send(ClientMessage::SoftDetach { root_thread_id: sid.clone() });
                    }
                }

                maybe_target = load_session_rx.recv() => {
                    let Some((maybe_target, shut_down_old)) = maybe_target else { break };
                    if let Some(ref sid) = active_session {
                        if shut_down_old {
                            let _ = to_daemon.send(ClientMessage::ShutdownSession { root_thread_id: sid.clone() });
                        } else {
                            let _ = to_daemon.send(ClientMessage::Disconnect);
                        }
                    }
                    reconnect.clear();

                    if shut_down_old && maybe_target.is_none() {
                        // When stopping (shut_down_old=true) with no target, keep active_session
                        // so the next user input resumes the same session.
                    } else {
                        active_session = None;
                    }

                    if let Some(target) = maybe_target {
                        reconnect.connect(target, &to_daemon);
                    } // if none, will be created on next user input
                }

                model = model_switch_rx.recv() => {
                    let Some(model) = model else { break };
                    // Remember the selection locally so new sessions use it.
                    selected_model = Some(model.clone());
                    if let Some(sid) = &active_session {
                        let _ = to_daemon.send(ClientMessage::SwitchModel {
                            thread_id: sid.clone(), model,
                        });
                    }
                }

                favorites = favorites_rx.recv() => {
                    let Some(favorite_models) = favorites else { break };
                    let _ = to_daemon.send(ClientMessage::SetFavoriteModels { favorite_models });
                }

                answered = choice_answered_rx.recv() => {
                    let Some((choice_id, selected)) = answered else { break; };
                    let _ = to_daemon.send(ClientMessage::UserChoiceAnswered { choice_id, selected });
                }

                res = &mut terminal_handle => {
                    terminal_result = Some(res);
                    break;
                }

                text = input_rx.recv() => {
                    let Some(text) = text else { break };
                    if let Some(ref sid) = active_session {
                        if text == "__compact__" {
                            let _ = to_daemon.send(ClientMessage::TriggerCompaction { root_thread_id: sid.clone() });
                        } else if text == "__archive__" {
                            let _ = to_daemon.send(ClientMessage::ArchiveSession { root_thread_id: sid.clone() });
                            active_session = None;
                            reconnect.clear();
                        } else {
                            let _ = to_daemon.send(ClientMessage::UserInput { thread_id: sid.clone(), text });
                        }
                    } else {
                        pending_input.push(text);
                        let _ = to_daemon.send(ClientMessage::CreateSession { cwd: cwd.clone(), location: None, model: selected_model.clone(), keeps_session_alive: true });
                    }
                }
            }
        }
    }

    let result = match terminal_result {
        Some(r) => r,
        None => terminal_handle.await,
    };
    if let Err(ref e) = result {
        if e.is_panic() {
            tracing::error!("terminal task panicked: {e}");
        } else {
            tracing::warn!("terminal task cancelled: {e}");
        }
    }
    let keep_running = matches!(result, Ok(Ok(true)));

    if let Some(sid) = active_session {
        if keep_running {
            let _ = to_daemon.send(ClientMessage::Disconnect);
        } else {
            let _ = to_daemon.send(ClientMessage::ShutdownSession {
                root_thread_id: sid,
            });
        }
    }

    Ok(())
}
