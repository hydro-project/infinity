//! Common UI flows.

use playwright_rs::{Page, expect};

use super::BoxError;

/// Create a new local session through the sidebar picker, rooted at `cwd`.
pub(crate) async fn create_session_via_picker(page: &Page, cwd: &str) -> Result<(), BoxError> {
    expect(page.get_by_text("No sessions yet", false).await)
        .to_be_visible()
        .await?;
    page.get_by_text("+ New", true).await.click(None).await?;
    expect(page.get_by_text("New session on", true).await)
        .to_be_visible()
        .await?;
    page.get_by_text("local", true).await.click(None).await?;

    let cwd_input = page
        .get_by_placeholder("Working directory on local (Tab to complete)", true)
        .await;
    cwd_input.fill(cwd, None).await?;
    cwd_input.press("Enter", None).await?;
    Ok(())
}

/// The chat textarea (enabled once the session is connected).
pub(crate) async fn chat_input(page: &Page) -> playwright_rs::protocol::Locator {
    page.get_by_placeholder("Send a message…", true).await
}

pub(crate) async fn send_chat_message(page: &Page, text: &str) -> Result<(), BoxError> {
    let input = chat_input(page).await;
    expect(input.clone()).to_be_enabled().await?;
    input.fill(text, None).await?;
    input.press("Enter", None).await?;
    Ok(())
}
