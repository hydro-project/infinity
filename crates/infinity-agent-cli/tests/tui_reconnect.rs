//! The TUI client loop (`daemon_client::run_client`) re-attaches to its
//! session after the daemon connection is re-established (a fresh `Welcome`),
//! and defers attaching to a remote session until that remote is connected.
//! Driven against a scripted fake daemon over in-memory channels.

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{ScriptedEvents, SharedEmulator, VirtualTerm, Vt100Emulator};
use infinity_agent_cli::daemon_client;
use infinity_protocol::{
    ClientMessage, DaemonMessage, RemoteInfo, RemoteStatus, SessionInfo, SessionStatus, ThreadRef,
};
use tokio::sync::mpsc;

fn remote_session() -> ThreadRef {
    "box/s1".parse().expect("bug: valid thread ref")
}

fn remotes(status: RemoteStatus) -> Vec<RemoteInfo> {
    vec![RemoteInfo {
        name: "box".into(),
        status,
        status_since: None,
    }]
}

fn connected() -> RemoteStatus {
    RemoteStatus::Connected {
        available_models: Vec::new(),
        failed_providers: Vec::new(),
    }
}

fn welcome(status: RemoteStatus) -> DaemonMessage {
    let mut sessions = HashMap::new();
    sessions.insert(
        remote_session(),
        SessionInfo {
            title: Some("Remote session".to_owned()),
            last_updated: "2026-01-01T00:00:00Z".to_owned(),
            total_tokens_used: 0,
            status: SessionStatus::Idle,
            threads: Vec::new(),
            remote: Some("box".into()),
        },
    );
    DaemonMessage::Welcome {
        sessions,
        available_models: Vec::new(),
        default_model_name: "mock-model".to_owned(),
        default_context_window: 100_000,
        provider_name: "mock".to_owned(),
        remotes: remotes(status),
        failed_providers: Vec::new(),
    }
}

/// Let all tasks process everything queued so far.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(1)).await;
}

/// The Connect messages the client has sent since the last call.
fn drain_connects(rx: &mut mpsc::UnboundedReceiver<ClientMessage>) -> Vec<ThreadRef> {
    let mut connects = Vec::new();
    while let Ok(msg) = rx.try_recv() {
        if let ClientMessage::Connect { root_thread_id, .. } = msg {
            connects.push(root_thread_id);
        }
    }
    connects
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn reattaches_to_remote_session_when_remote_connects() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (to_daemon_tx, mut to_daemon_rx) = mpsc::unbounded_channel::<ClientMessage>();
            let (from_daemon_tx, from_daemon_rx) = mpsc::unbounded_channel::<DaemonMessage>();
            let emu: SharedEmulator = Arc::new(Mutex::new(Box::new(Vt100Emulator::new(80, 20))));
            let (_event_tx, event_rx) = mpsc::unbounded_channel();
            let cwd = tempfile::tempdir().expect("create cwd temp dir");

            // Startup: the remote is still connecting, so `--session` must not
            // send a Connect that would fail.
            from_daemon_tx
                .send(welcome(RemoteStatus::Connecting { last_error: None }))
                .expect("bug: client dropped");
            let _client = tokio::task::spawn_local(daemon_client::run_client(
                VirtualTerm::new(Arc::clone(&emu)),
                ScriptedEvents::new(event_rx),
                cwd.path().to_path_buf(),
                from_daemon_rx,
                to_daemon_tx,
                None,
                Some("box/s1".to_owned()),
                None,
            ));
            settle().await;
            assert_eq!(drain_connects(&mut to_daemon_rx), Vec::<ThreadRef>::new());

            // The remote comes up: connect immediately.
            from_daemon_tx
                .send(DaemonMessage::RemotesUpdated {
                    remotes: remotes(connected()),
                })
                .expect("bug: client dropped");
            settle().await;
            assert_eq!(drain_connects(&mut to_daemon_rx), vec![remote_session()]);

            from_daemon_tx
                .send(DaemonMessage::Connected {
                    root_thread_id: remote_session(),
                    thread_id: remote_session(),
                    model_name: "mock-model".to_owned(),
                    context_window: 100_000,
                    title: None,
                    total_tokens_used: 0,
                    provider_id: "mock".to_owned(),
                })
                .expect("bug: client dropped");
            settle().await;

            // The daemon lost the remote session and closed the connection;
            // the transport reconnected and the new Welcome reports the remote
            // as disconnected: wait rather than retrying a doomed Connect.
            from_daemon_tx
                .send(welcome(RemoteStatus::Disconnected {
                    reason: "connection closed".to_owned(),
                }))
                .expect("bug: client dropped");
            settle().await;
            assert_eq!(drain_connects(&mut to_daemon_rx), Vec::<ThreadRef>::new());

            // A status change that isn't "connected" doesn't trigger a retry.
            from_daemon_tx
                .send(DaemonMessage::RemotesUpdated {
                    remotes: remotes(RemoteStatus::Connecting { last_error: None }),
                })
                .expect("bug: client dropped");
            settle().await;
            assert_eq!(drain_connects(&mut to_daemon_rx), Vec::<ThreadRef>::new());

            // The remote reconnects: re-attach right away, exactly once.
            from_daemon_tx
                .send(DaemonMessage::RemotesUpdated {
                    remotes: remotes(connected()),
                })
                .expect("bug: client dropped");
            settle().await;
            assert_eq!(drain_connects(&mut to_daemon_rx), vec![remote_session()]);
            from_daemon_tx
                .send(DaemonMessage::RemotesUpdated {
                    remotes: remotes(connected()),
                })
                .expect("bug: client dropped");
            settle().await;
            assert_eq!(drain_connects(&mut to_daemon_rx), Vec::<ThreadRef>::new());

            // A reconnect while the remote is up re-attaches immediately.
            from_daemon_tx
                .send(welcome(connected()))
                .expect("bug: client dropped");
            settle().await;
            assert_eq!(drain_connects(&mut to_daemon_rx), vec![remote_session()]);
        })
        .await;
}
