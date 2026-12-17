//! Chatting with the model, and restoring the transcript after a reload.

use playwright_rs::expect;

use crate::support::*;
use infinity_provider_protocol::mock::mock_model;

/// Happy path: create a session, exchange messages with the (mock) model,
/// watch a tool call set the session title, and snapshot the stable states.
#[tokio::test]
async fn chat_round_trip_with_tool_call() -> Result<(), BoxError> {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (model, mut ctrl) = mock_model();
            let daemon = start_daemon(model).await?;
            let harness = BrowserHarness::launch().await?;
            let page = harness.open(daemon.port).await?;

            // ── Session creation ──
            create_session_via_picker(&page, &daemon.cwd.path().to_string_lossy()).await?;

            // ── First exchange: plain streaming text ──
            send_chat_message(&page, "Hello from the e2e test!").await?;
            let req = next_request(&mut ctrl).await?;
            assert!(
                history_json(&req).contains("Hello from the e2e test!"),
                "model request should contain the user's message"
            );
            ctrl.send_text("Hello! I am the ");
            ctrl.send_text("**mock** model.");
            ctrl.finish();

            // The streamed markdown renders as assistant text.
            expect(page.get_by_text("Hello! I am the mock model.", false).await)
                .to_be_visible()
                .await?;
            // The user's message is echoed into the transcript.
            expect(page.get_by_text("Hello from the e2e test!", false).await)
                .to_be_visible()
                .await?;

            // The sidebar item shows the deterministic session id prefix
            // until a tool call sets the title.
            assert_screenshot(&page, "chat-response", &[]).await?;

            // ── Second exchange: tool call sets the session title ──
            send_chat_message(&page, "Please title this session").await?;
            let _req = next_request(&mut ctrl).await?;
            ctrl.send_tool_call(
                "call-1",
                "set_title",
                serde_json::json!({"title": "Mock chat"}),
            );
            ctrl.finish();

            // The tool result comes back as a new model round.
            let req = next_request(&mut ctrl).await?;
            assert!(
                history_json(&req).contains("call-1"),
                "follow-up request should contain the tool result"
            );
            ctrl.send_text("Done — I titled the session.");
            ctrl.finish();

            expect(
                page.get_by_text("Done — I titled the session.", false)
                    .await,
            )
            .to_be_visible()
            .await?;
            // The sidebar shows the new title (SessionsUpdated broadcast).
            expect(page.get_by_text("Mock chat", true).await)
                .to_be_visible()
                .await?;

            assert_screenshot(&page, "chat-title-set", &[]).await?;

            harness.close().await?;
            Ok(())
        })
        .await
}

/// Reloading the page and reconnecting to the session replays the history.
#[tokio::test]
async fn reload_replays_history() -> Result<(), BoxError> {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (model, mut ctrl) = mock_model();
            let daemon = start_daemon(model).await?;
            let harness = BrowserHarness::launch().await?;
            let page = harness.open(daemon.port).await?;

            create_session_via_picker(&page, &daemon.cwd.path().to_string_lossy()).await?;
            send_chat_message(&page, "Remember this message").await?;
            let _req = next_request(&mut ctrl).await?;
            ctrl.send_tool_call(
                "call-title",
                "set_title",
                serde_json::json!({"title": "Replay me"}),
            );
            ctrl.finish();
            let _req = next_request(&mut ctrl).await?;
            ctrl.send_text("A reply worth replaying.");
            ctrl.finish();
            expect(page.get_by_text("A reply worth replaying.", false).await)
                .to_be_visible()
                .await?;

            // Reload: the in-memory client state is gone; the session shows
            // up in the sidebar (by its title) and clicking it replays the
            // transcript.
            page.reload(None).await?;
            let session_item = page.get_by_text("Replay me", true).await;
            expect(session_item.clone()).to_be_visible().await?;
            session_item.click(None).await?;

            expect(page.get_by_text("Remember this message", false).await)
                .to_be_visible()
                .await?;
            expect(page.get_by_text("A reply worth replaying.", false).await)
                .to_be_visible()
                .await?;

            harness.close().await?;
            Ok(())
        })
        .await
}

/// Reloading mid-thinking must revive the thinking state. Streamed reasoning
/// is only committed to history once it completes, so the daemon buffers the
/// in-progress thinking, appends it to the replayed history, and marks the
/// replay `in_progress` — the UI keeps the "Thinking…" spinner alive instead
/// of showing an idle input, and the live stream then finishes on the
/// reconnected page.
#[tokio::test]
async fn reload_mid_thinking_keeps_spinner() -> Result<(), BoxError> {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (model, mut ctrl) = mock_model();
            let daemon = start_daemon(model).await?;
            let harness = BrowserHarness::launch().await?;
            let page = harness.open(daemon.port).await?;

            create_session_via_picker(&page, &daemon.cwd.path().to_string_lossy()).await?;

            // First exchange titles the session so it can be found in the
            // sidebar after the reload.
            send_chat_message(&page, "Please title this session").await?;
            let _req = next_request(&mut ctrl).await?;
            ctrl.send_tool_call(
                "call-title",
                "set_title",
                serde_json::json!({"title": "Deep thinker"}),
            );
            ctrl.finish();
            let _req = next_request(&mut ctrl).await?;
            ctrl.send_text("Titled.");
            ctrl.finish();
            expect(page.get_by_text("Titled.", false).await)
                .to_be_visible()
                .await?;

            // Second turn: the model starts thinking and stays mid-thought
            // (reasoning deltas stream, the completion never finishes).
            send_chat_message(&page, "Think hard about this").await?;
            let _req = next_request(&mut ctrl).await?;
            ctrl.send_chunk(infinity_provider_protocol::StreamChunk::ReasoningDelta {
                id: None,
                text: "Pondering the imponderable".into(),
            });
            expect(page.get_by_text("Pondering the imponderable", false).await)
                .to_be_visible()
                .await?;
            assert_screenshot(&page, "mid-thinking-live", &[]).await?;

            // Reload mid-thinking and reconnect: the replayed history must
            // restore the in-progress thinking text and the live spinner.
            page.reload(None).await?;
            let session_item = page.get_by_text("Deep thinker", true).await;
            expect(session_item.clone()).to_be_visible().await?;
            session_item.click(None).await?;

            expect(page.get_by_text("Pondering the imponderable", false).await)
                .to_be_visible()
                .await?;
            expect(page.get_by_text("Thinking…", true).await)
                .to_be_visible()
                .await?;
            assert_screenshot(&page, "mid-thinking-reconnect", &[]).await?;

            // The stream then completes live on the reconnected page: the
            // answer arrives and the spinner clears.
            ctrl.send_text("The answer.");
            ctrl.finish();
            expect(page.get_by_text("The answer.", false).await)
                .to_be_visible()
                .await?;
            expect(page.get_by_text("Thinking…", true).await)
                .to_be_hidden()
                .await?;
            assert_screenshot(&page, "mid-thinking-finished", &[]).await?;

            harness.close().await?;
            Ok(())
        })
        .await
}
