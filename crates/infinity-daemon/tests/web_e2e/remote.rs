//! Sessions on a remote daemon: re-attaching after the remote fails.

use infinity_provider_protocol::mock::{MockModelController, mock_model};
use playwright_rs::{Page, expect};

use crate::support::*;

/// One exchange on the remote session: the message reaches the remote's
/// model (along with `expect_in_history`, proving it is the same session) and
/// the reply renders.
async fn remote_round_trip(
    page: &Page,
    ctrl: &mut MockModelController,
    text: &str,
    expect_in_history: &str,
    reply: &str,
) -> Result<(), BoxError> {
    send_chat_message(page, text).await?;
    let req = next_request(ctrl).await?;
    let history = history_json(&req);
    assert!(
        history.contains(text),
        "remote model should receive {text:?}"
    );
    assert!(
        history.contains(expect_in_history),
        "remote model should see {expect_in_history:?} from earlier in the session"
    );
    ctrl.send_text(reply);
    ctrl.finish();
    expect(page.get_by_text(reply, false).await)
        .to_be_visible()
        .await?;
    Ok(())
}

/// When the remote drops while a remote session is open, the daemon closes
/// the client connection; the web UI reconnects, waits for the remote to be
/// reported connected again, and re-attaches to the session on its own (no
/// timer-based Connect retries, no user action).
#[tokio::test]
async fn remote_session_reattaches_after_remote_drops() -> Result<(), BoxError> {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (local_model, _local_ctrl) = mock_model();
            let (remote_model, mut ctrl) = mock_model();
            let remote = FlakyRemote::start(remote_model).await?;
            let daemon = start_daemon_with_remotes(
                mock_providers(local_model),
                vec![],
                vec![remote.config()],
            )
            .await?;
            let harness = BrowserHarness::launch().await?;
            let page = harness.open(daemon.port).await?;

            create_remote_session_via_picker(&page, &remote.cwd.path().to_string_lossy()).await?;
            remote_round_trip(
                &page,
                &mut ctrl,
                "Before the drop",
                "Before the drop",
                "First reply.",
            )
            .await?;

            // The remote goes away: established connections drop and new
            // ones are closed before the remote's Welcome.
            remote.set_link(RemoteLink::RejectNew);
            remote.sever_connections();
            expect(page.get_by_placeholder("Connecting…", true).await)
                .to_be_disabled()
                .await?;
            // The sidebar banner shows how long the remote has been in its
            // current (non-connected) state.
            expect(page.locator("[data-testid='remote-status-elapsed']").await)
                .to_be_visible()
                .await?;

            // The remote comes back: the UI re-attaches by itself.
            remote.set_link(RemoteLink::Up);
            expect(chat_input(&page).await)
                .with_timeout(REMOTE_RECOVERY_TIMEOUT)
                .to_be_enabled()
                .await?;
            remote_round_trip(
                &page,
                &mut ctrl,
                "After the drop",
                "Before the drop",
                "Second reply.",
            )
            .await?;

            harness.close().await?;
            Ok(())
        })
        .await
}

/// While a remote is not connected, the sidebar banner shows how long it has
/// been in its current state and, while retrying, the previous attempt's
/// error. The daemon's clock is frozen at [`DAEMON_TIME_MS`] and the page's at
/// 3m12s later, so the timer renders deterministically.
#[tokio::test]
async fn remote_banner_shows_time_in_state() -> Result<(), BoxError> {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (local_model, _local_ctrl) = mock_model();
            let (remote_model, _ctrl) = mock_model();
            let remote = FlakyRemote::start(remote_model).await?;
            // The first control connection attempt fails.
            remote.set_link(RemoteLink::RejectNew);
            let daemon = start_daemon_with_remotes(
                mock_providers(local_model),
                vec![],
                vec![remote.config()],
            )
            .await?;
            let harness = BrowserHarness::launch().await?;
            let page = harness
                .open_at(daemon.port, DAEMON_TIME_MS + (3 * 60 + 12) * 1000)
                .await?;
            let status = page.locator("[data-testid='remote-status']").await;
            expect(status.clone())
                .to_have_attribute("data-status", "disconnected")
                .await?;
            expect(page.locator("[data-testid='remote-status-error']").await)
                .to_have_text("remote closed before Welcome")
                .await?;

            // The retry hangs, so the remote stays "connecting", still
            // showing why the previous attempt failed.
            remote.set_link(RemoteLink::Silent);
            expect(status)
                .with_timeout(REMOTE_RECOVERY_TIMEOUT)
                .to_have_attribute("data-status", "connecting")
                .await?;
            expect(page.locator("[data-testid='remote-status-error']").await)
                .to_have_text("remote closed before Welcome")
                .await?;
            expect(page.locator("[data-testid='remote-status-elapsed']").await)
                .to_have_text("3m 12s")
                .await?;
            assert_screenshot(&page, "remote-banner-connecting", &[]).await?;

            harness.close().await?;
            Ok(())
        })
        .await
}

/// Connecting to a remote session through a tunnel that can no longer reach
/// the remote daemon fails with "remote closed before Welcome". The daemon
/// marks the remote disconnected and closes the client connection; once the
/// remote is reachable again the UI connects without user action.
#[tokio::test]
async fn remote_connect_failure_retries_when_remote_recovers() -> Result<(), BoxError> {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (local_model, _local_ctrl) = mock_model();
            let (remote_model, mut ctrl) = mock_model();
            let remote = FlakyRemote::start(remote_model).await?;
            let daemon = start_daemon_with_remotes(
                mock_providers(local_model),
                vec![],
                vec![remote.config()],
            )
            .await?;
            let harness = BrowserHarness::launch().await?;
            let page = harness.open(daemon.port).await?;

            // A titled remote session, so it can be picked from the sidebar.
            create_remote_session_via_picker(&page, &remote.cwd.path().to_string_lossy()).await?;
            send_chat_message(&page, "Please title this session").await?;
            let _req = next_request(&mut ctrl).await?;
            ctrl.send_tool_call(
                "call-title",
                "set_title",
                serde_json::json!({"title": "Remote chat"}),
            );
            ctrl.finish();
            let _req = next_request(&mut ctrl).await?;
            ctrl.send_text("Titled.");
            ctrl.finish();
            expect(page.get_by_text("Titled.", false).await)
                .to_be_visible()
                .await?;

            // The control connection stays up (the remote still looks
            // connected), but new connections through the tunnel fail.
            remote.set_link(RemoteLink::RejectNew);
            page.reload(None).await?;
            let session_item = page.get_by_text("Remote chat", true).await;
            expect(session_item.clone()).to_be_visible().await?;
            session_item.click(None).await?;
            expect(
                page.get_by_text(
                    "failed to connect to remote: remote closed before Welcome",
                    false,
                )
                .await,
            )
            .to_be_visible()
            .await?;
            expect(page.get_by_placeholder("Connecting…", true).await)
                .to_be_disabled()
                .await?;

            // The remote recovers: the UI connects to the session by itself.
            remote.set_link(RemoteLink::Up);
            expect(chat_input(&page).await)
                .with_timeout(REMOTE_RECOVERY_TIMEOUT)
                .to_be_enabled()
                .await?;
            expect(page.get_by_text("Titled.", false).await)
                .to_be_visible()
                .await?;
            remote_round_trip(
                &page,
                &mut ctrl,
                "After recovering",
                "Please title this session",
                "Recovered reply.",
            )
            .await?;

            harness.close().await?;
            Ok(())
        })
        .await
}
