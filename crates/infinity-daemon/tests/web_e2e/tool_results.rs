//! Rich tool results (images, diffs) in the transcript.

use infinity_provider_protocol::mock::mock_model;
use playwright_rs::expect;

use crate::support::*;

use rap_test_servers::{
    STUB_PNG_BASE64, start_stub_diff_server, start_stub_image_server, write_rap_config,
};

/// A RAP tool returns an image: the transcript renders the image display
/// segment as an inline `<img>` (instead of the text fallback), and the
/// image content reaches the (image-capable) mock model.
#[tokio::test]
async fn image_tool_result_renders_inline() -> Result<(), BoxError> {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (model, mut ctrl) = mock_model();
            let daemon = start_daemon(model).await?;
            let stub_port = start_stub_image_server().await?;

            // Point sessions created in this cwd at the stub RAP server.
            write_rap_config(daemon.cwd.path(), stub_port)?;

            let harness = BrowserHarness::launch().await?;
            let page = harness.open(daemon.port).await?;

            create_session_via_picker(&page, &daemon.cwd.path().to_string_lossy()).await?;

            // The model answers with a call to the stub's image tool.
            send_chat_message(&page, "Show me the logo").await?;
            let _req = next_request(&mut ctrl).await?;
            ctrl.send_tool_call(
                "call-img",
                "read_image",
                serde_json::json!({"path": "logo.png"}),
            );
            ctrl.finish();

            // The stub's tool result comes back as a new model round with the
            // image content intact (the mock model declares image support).
            let req = next_request(&mut ctrl).await?;
            assert!(
                history_json(&req).contains(STUB_PNG_BASE64),
                "follow-up request should contain the base64 image tool-result content"
            );
            ctrl.send_text("A lovely indigo rectangle.");
            ctrl.finish();

            expect(page.get_by_text("A lovely indigo rectangle.", false).await)
                .to_be_visible()
                .await?;

            // The tool result renders as an inline image (the image display
            // segment wins over the text fallback).
            let img = page.get_by_test_id("tool-result-image").await;
            expect(img.clone()).to_be_visible().await?;
            let src = img
                .get_attribute("src")
                .await?
                .ok_or("tool result image should have a src")?;
            assert_eq!(src, format!("data:image/png;base64,{STUB_PNG_BASE64}"));

            assert_screenshot(&page, "chat-image-result", &[]).await?;

            harness.close().await?;
            Ok(())
        })
        .await
}

/// A RAP tool returns a unified diff: the transcript renders the diff
/// display segment through the Pierre diff viewer (instead of the text
/// fallback), with the patch's added/removed lines visible. This also
/// exercises the chat view's diff virtualization end to end — the diff
/// mounts inside the `Virtualizer`-provided message list.
#[tokio::test]
async fn diff_tool_result_renders_diff_view() -> Result<(), BoxError> {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (model, mut ctrl) = mock_model();
            let daemon = start_daemon(model).await?;
            let stub_port = start_stub_diff_server().await?;

            // Point sessions created in this cwd at the stub RAP server.
            write_rap_config(daemon.cwd.path(), stub_port)?;

            let harness = BrowserHarness::launch().await?;
            let page = harness.open(daemon.port).await?;

            create_session_via_picker(&page, &daemon.cwd.path().to_string_lossy()).await?;

            // The model answers with a call to the stub's edit tool.
            send_chat_message(&page, "Please greet by name").await?;
            let _req = next_request(&mut ctrl).await?;
            ctrl.send_tool_call(
                "call-diff",
                "edit_file",
                serde_json::json!({"path": "src/greet.rs"}),
            );
            ctrl.finish();

            // The stub's tool result comes back as a new model round with the
            // plain-text result (the diff is display-only).
            let req = next_request(&mut ctrl).await?;
            assert!(
                history_json(&req).contains("Replaced text in src/greet.rs."),
                "follow-up request should contain the tool-result text"
            );
            ctrl.send_text("Greeting now takes a name.");
            ctrl.finish();

            expect(page.get_by_text("Greeting now takes a name.", false).await)
                .to_be_visible()
                .await?;

            // The tool call renders with its displayScript-derived label.
            expect(page.get_by_text("Edit src/greet.rs", false).await)
                .to_be_visible()
                .await?;

            // The diff display segment wins over the text fallback: the
            // patch's added and removed lines render in the diff viewer
            // (Playwright pierces the diff component's shadow DOM).
            expect(
                page.get_by_text(r#"println!("Hello, {name}!");"#, false)
                    .await,
            )
            .to_be_visible()
            .await?;
            expect(
                page.get_by_text(r#"println!("Hello, world!");"#, false)
                    .await,
            )
            .to_be_visible()
            .await?;
            // The raw text fallback must not render alongside the diff.
            expect(
                page.get_by_text("Replaced text in src/greet.rs.", false)
                    .await,
            )
            .to_be_hidden()
            .await?;

            // Pierre's Shadow DOM text has small FreeType anti-aliasing
            // differences between local Chromium and Ubuntu CI. Ignore minor
            // per-pixel color drift (threshold 0.30) only when it affects at
            // most 0.25% of the image; the DOM assertions above still verify
            // the exact added and removed lines.
            assert_screenshot_with_tolerance(&page, "chat-diff-result", &[], Some((0.30, 0.0025)))
                .await?;

            harness.close().await?;
            Ok(())
        })
        .await
}
