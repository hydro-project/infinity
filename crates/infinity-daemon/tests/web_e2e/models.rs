//! Model selection and switching.

use std::sync::Arc;

use infinity_provider_protocol::mock::{MockModelController, mock_model};
use infinity_provider_protocol::{ModelEntry, ModelProvider, SingleModelProvider};
use playwright_rs::expect;

use crate::support::*;

/// Named provider list as accepted by [`start_daemon_with_providers`].
type ProviderList = Vec<(String, Arc<dyn ModelProvider>)>;

/// Two mock providers ("mock"/Mock Model and "mock2"/Second Model) plus their
/// controllers, for tests that exercise model switching. The first provider's
/// model is the daemon default.
fn two_mock_providers() -> (ProviderList, MockModelController, MockModelController) {
    let (model1, ctrl1) = mock_model();
    let (model2, ctrl2) = mock_model();
    let providers = vec![
        (
            "mock".to_owned(),
            Arc::new(SingleModelProvider::new(
                ModelEntry {
                    model_id: "mock-model".to_owned(),
                    display_name: "Mock Model".to_owned(),
                    context_window: 100_000,
                    max_output_tokens: None,
                    supports_image_input: true,
                },
                model1,
            )) as Arc<dyn ModelProvider>,
        ),
        (
            "mock2".to_owned(),
            Arc::new(SingleModelProvider::new(
                ModelEntry {
                    model_id: "second-model".to_owned(),
                    display_name: "Second Model".to_owned(),
                    context_window: 200_000,
                    max_output_tokens: None,
                    supports_image_input: true,
                },
                model2,
            )) as Arc<dyn ModelProvider>,
        ),
    ];
    (providers, ctrl1, ctrl2)
}

/// Hovering the model pill drops down the list of available models; clicking
/// one switches the session's model mid-session: the pill and transcript
/// confirm the switch, and the next request goes to the new model's provider.
#[tokio::test]
async fn switch_model_mid_session() -> Result<(), BoxError> {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (providers, mut ctrl1, mut ctrl2) = two_mock_providers();
            let daemon = start_daemon_with_providers(providers).await?;
            let harness = BrowserHarness::launch().await?;
            let page = harness.open(daemon.port).await?;

            // ── First exchange runs on the default model (provider "mock") ──
            create_session_via_picker(&page, &daemon.cwd.path().to_string_lossy()).await?;
            send_chat_message(&page, "hello").await?;
            let req = next_request(&mut ctrl1).await?;
            assert!(
                history_json(&req).contains("hello"),
                "first request should reach the default model"
            );
            ctrl1.send_text("from model one");
            ctrl1.finish();
            expect(page.get_by_text("from model one", false).await)
                .to_be_visible()
                .await?;

            // ── Hover the pill: the dropdown lists both models ──
            let pill = page.get_by_test_id("model-pill").await;
            expect(pill.clone())
                .to_contain_text("mock: Mock Model")
                .await?;
            pill.hover(None).await?;
            expect(page.locator("[data-testid='model-option']").await)
                .to_have_count(2)
                .await?;
            expect(page.get_by_text("Second Model", true).await)
                .to_be_visible()
                .await?;
            expect(page.get_by_text("100k ctx", true).await)
                .to_be_visible()
                .await?;
            expect(page.get_by_text("200k ctx", true).await)
                .to_be_visible()
                .await?;
            // The active model is marked as selected.
            expect(
                page.locator("[data-testid='model-option'][data-selected]")
                    .await,
            )
            .to_contain_text("Mock Model")
            .await?;

            assert_screenshot(&page, "model-dropdown-open", &[]).await?;

            // ── Click the second model: the daemon confirms the switch ──
            page.get_by_text("Second Model", true)
                .await
                .click(None)
                .await?;
            expect(pill.clone())
                .to_contain_text("mock2: Second Model")
                .await?;
            expect(
                page.get_by_text("Switched model to mock2: Second Model", false)
                    .await,
            )
            .to_be_visible()
            .await?;

            // ── The next exchange runs on the new model (provider "mock2") ──
            send_chat_message(&page, "again").await?;
            let req = next_request(&mut ctrl2).await?;
            assert!(
                history_json(&req).contains("again"),
                "post-switch request should reach the second model"
            );
            assert!(
                ctrl1.try_next_request().is_none(),
                "the old model must not receive requests after the switch"
            );
            ctrl2.send_text("from model two");
            ctrl2.finish();
            expect(page.get_by_text("from model two", false).await)
                .to_be_visible()
                .await?;

            // Park the mouse so no hover styling leaks into the screenshot.
            page.mouse().move_to(0, 0, None).await?;
            assert_screenshot(&page, "model-switched", &[]).await?;

            harness.close().await?;
            Ok(())
        })
        .await
}

/// The model dropdown also works on a freshly loaded client with no session
/// selected: hovering the pill lists the models, and selecting one applies to
/// the next session created — the pill updates immediately and the new
/// session's first request goes to the chosen model's provider.
#[tokio::test]
async fn select_model_before_first_session() -> Result<(), BoxError> {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (providers, mut ctrl1, mut ctrl2) = two_mock_providers();
            let daemon = start_daemon_with_providers(providers).await?;
            let harness = BrowserHarness::launch().await?;
            let page = harness.open(daemon.port).await?;

            // ── Fresh client, no session: the pill shows the default model ──
            expect(page.get_by_text("No sessions yet", false).await)
                .to_be_visible()
                .await?;
            let pill = page.get_by_test_id("model-pill").await;
            expect(pill.clone())
                .to_contain_text("mock: Mock Model")
                .await?;

            // ── Hover the pill: the dropdown opens with both models, the
            // default marked as selected ──
            pill.hover(None).await?;
            expect(page.locator("[data-testid='model-option']").await)
                .to_have_count(2)
                .await?;
            expect(
                page.locator("[data-testid='model-option'][data-selected]")
                    .await,
            )
            .to_contain_text("Mock Model")
            .await?;

            assert_screenshot(&page, "model-dropdown-no-session", &[]).await?;

            // ── Select the second model: the pill reflects the choice
            // immediately (there is no session to confirm through) ──
            page.get_by_text("Second Model", true)
                .await
                .click(None)
                .await?;
            expect(pill.clone())
                .to_contain_text("mock2: Second Model")
                .await?;

            // ── Create a session: it boots on the selected model — the first
            // request reaches the second provider, never the default ──
            create_session_via_picker(&page, &daemon.cwd.path().to_string_lossy()).await?;
            send_chat_message(&page, "hello new session").await?;
            let req = next_request(&mut ctrl2).await?;
            assert!(
                history_json(&req).contains("hello new session"),
                "the new session's first request should reach the selected model"
            );
            assert!(
                ctrl1.try_next_request().is_none(),
                "the default model must not receive requests for the new session"
            );
            ctrl2.send_text("hello from model two");
            ctrl2.finish();
            expect(page.get_by_text("hello from model two", false).await)
                .to_be_visible()
                .await?;
            // After Connected, the pill still shows the selected model.
            expect(pill).to_contain_text("mock2: Second Model").await?;

            harness.close().await?;
            Ok(())
        })
        .await
}

/// A provider whose `list_models` always fails, as if its backend were
/// misconfigured.
struct BrokenProvider;

#[async_trait::async_trait]
impl ModelProvider for BrokenProvider {
    async fn list_models(&self) -> Result<Vec<ModelEntry>, BoxError> {
        Err("credentials expired".into())
    }

    async fn invoke_model(
        &self,
        _model_id: &str,
        _request: infinity_provider_protocol::CompletionRequest,
    ) -> Result<infinity_provider_protocol::ModelStream, infinity_provider_protocol::CompletionError>
    {
        Err(infinity_provider_protocol::CompletionError::ResponseError(
            "bug: broken provider has no models to invoke".to_owned(),
        ))
    }
}

/// Providers that fail to start (spawn failure or `list_models` error) don't
/// stop the daemon: the working provider's models are listed, and the model
/// dropdown shows each failed provider as an unselectable row with its error.
#[tokio::test]
async fn model_dropdown_shows_failed_providers() -> Result<(), BoxError> {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (model, _ctrl) = mock_model();
            let entry = ModelEntry {
                model_id: "mock-model".to_owned(),
                display_name: "Mock Model".to_owned(),
                context_window: 100_000,
                max_output_tokens: None,
                supports_image_input: true,
            };
            let daemon = start_daemon_with_provider_failures(
                vec![
                    ("broken".to_owned(), Arc::new(BrokenProvider) as _),
                    (
                        "mock".to_owned(),
                        Arc::new(SingleModelProvider::new(entry, model)) as _,
                    ),
                ],
                vec![infinity_protocol::ProviderFailure {
                    provider_id: "unspawned".to_owned(),
                    error: "failed to spawn provider unspawned (missing-bin): not found".to_owned(),
                }],
            )
            .await?;
            let harness = BrowserHarness::launch().await?;
            let page = harness.open(daemon.port).await?;

            // The working provider's model becomes the default.
            let pill = page.get_by_test_id("model-pill").await;
            expect(pill.clone())
                .to_contain_text("mock: Mock Model")
                .await?;

            pill.hover(None).await?;
            expect(page.locator("[data-testid='model-option']").await)
                .to_have_count(1)
                .await?;
            let failures = page.locator("[data-testid='model-provider-failure']").await;
            expect(failures.clone()).to_have_count(2).await?;
            expect(failures.first())
                .to_contain_text("unspawned")
                .await?;
            expect(failures.last())
                .to_contain_text("failed to list models: credentials expired")
                .await?;

            assert_screenshot(&page, "model-dropdown-failed-providers", &[]).await?;

            harness.close().await?;
            Ok(())
        })
        .await
}

/// The rows of the model dropdown, in display order.
async fn model_options(page: &playwright_rs::Page) -> playwright_rs::protocol::Locator {
    page.locator("[data-testid='model-option']").await
}

/// The center of `locator`'s bounding box, in page coordinates.
async fn center(locator: &playwright_rs::protocol::Locator) -> Result<(i32, i32), BoxError> {
    let b = locator
        .bounding_box()
        .await?
        .ok_or("element to drag has no bounding box")?;
    Ok(((b.x + b.width / 2.0) as i32, (b.y + b.height / 2.0) as i32))
}

/// Press the mouse on the drag handle of model row `from` and move it to
/// `to_y` (page coordinates) in small steps, leaving the button held so
/// callers can inspect the drag preview before releasing it.
async fn start_favorite_drag(
    page: &playwright_rs::Page,
    from: &playwright_rs::protocol::Locator,
    to_y: i32,
) -> Result<(), BoxError> {
    let (x, y) = center(&from.get_by_test_id("model-drag-handle")).await?;
    let mouse = page.mouse();
    mouse.move_to(x, y, None).await?;
    mouse.down(None).await?;
    mouse
        .move_to(
            x,
            to_y,
            Some(
                playwright_rs::protocol::MouseOptions::builder()
                    .steps(8)
                    .build(),
            ),
        )
        .await?;
    Ok(())
}

/// The y coordinate a quarter of the way into `row` (`above`) or three
/// quarters (`!above`): dropping there places the dragged favorite before or
/// after `row`.
async fn drop_y(row: &playwright_rs::protocol::Locator, above: bool) -> Result<i32, BoxError> {
    let b = row
        .bounding_box()
        .await?
        .ok_or("drop target has no bounding box")?;
    let frac = if above { 0.25 } else { 0.75 };
    Ok((b.y + b.height * frac) as i32)
}

/// Favoriting a model moves it to the top of the dropdown and makes it the
/// default for new sessions: before any session exists the pill switches to
/// it, a new session's first request goes to its provider, and the choice
/// survives a daemon restart (it is persisted by the daemon, not the page).
#[tokio::test]
async fn favorite_model_becomes_default_and_persists() -> Result<(), BoxError> {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (providers, _ctrl1, _ctrl2) = two_mock_providers();
            let daemon = start_daemon_with_providers(providers).await?;
            let harness = BrowserHarness::launch().await?;
            let page = harness.open(daemon.port).await?;

            let pill = page.get_by_test_id("model-pill").await;
            expect(pill.clone())
                .to_contain_text("mock: Mock Model")
                .await?;

            // ── Favorite the second model: it moves to the top ──
            pill.hover(None).await?;
            let options = model_options(&page).await;
            expect(options.clone()).to_have_count(2).await?;
            expect(options.nth(1))
                .to_contain_text("Second Model")
                .await?;
            options
                .nth(1)
                .get_by_test_id("model-favorite-toggle")
                .click(None)
                .await?;
            expect(options.first())
                .to_contain_text("Second Model")
                .await?;
            expect(options.first())
                .to_have_attribute("data-favorite", "true")
                .await?;
            expect(options.first().get_by_test_id("model-favorite-toggle"))
                .to_have_attribute("aria-pressed", "true")
                .await?;
            expect(options.nth(1)).to_contain_text("Mock Model").await?;
            expect(
                page.locator("[data-testid='model-option'][data-favorite]")
                    .await,
            )
            .to_have_count(1)
            .await?;

            // ── No session yet: the pill shows the new default ──
            expect(pill.clone())
                .to_contain_text("mock2: Second Model")
                .await?;
            expect(
                page.locator("[data-testid='model-option'][data-selected]")
                    .await,
            )
            .to_contain_text("Second Model")
            .await?;

            assert_screenshot(&page, "model-dropdown-favorite", &[]).await?;

            // ── Restart the daemon on the same state: the favorite (and so
            // the default) is restored for a freshly loaded client ──
            page.mouse().move_to(0, 0, None).await?;
            let (providers, _ctrl1, mut ctrl2) = two_mock_providers();
            let daemon = daemon.restart(providers).await?;
            let page = harness.open(daemon.port).await?;
            let pill = page.get_by_test_id("model-pill").await;
            expect(pill.clone())
                .to_contain_text("mock2: Second Model")
                .await?;
            pill.hover(None).await?;
            let options = model_options(&page).await;
            expect(options.first())
                .to_contain_text("Second Model")
                .await?;
            expect(options.first())
                .to_have_attribute("data-favorite", "true")
                .await?;
            page.mouse().move_to(0, 0, None).await?;

            // ── A new session (no explicit pick) runs on the favorite ──
            create_session_via_picker(&page, &daemon.cwd.path().to_string_lossy()).await?;
            send_chat_message(&page, "hello favorite").await?;
            let req = next_request(&mut ctrl2).await?;
            assert!(
                history_json(&req).contains("hello favorite"),
                "a new session's first request should reach the favorite model"
            );
            ctrl2.send_text("from the favorite");
            ctrl2.finish();
            expect(page.get_by_text("from the favorite", false).await)
                .to_be_visible()
                .await?;
            expect(pill).to_contain_text("mock2: Second Model").await?;

            harness.close().await?;
            Ok(())
        })
        .await
}

/// Favorites can be reordered by dragging their handles: the rows reorder
/// live while dragging, the drop commits the order, the first favorite is
/// the default, and unfavoriting returns a model to its catalog position.
/// Changes are broadcast, so a second client sees them too.
#[tokio::test]
async fn reorder_favorites() -> Result<(), BoxError> {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (providers, _ctrl1, _ctrl2) = two_mock_providers();
            let daemon = start_daemon_with_providers(providers).await?;
            let harness = BrowserHarness::launch().await?;
            let page = harness.open(daemon.port).await?;
            let other = harness.open(daemon.port).await?;

            let pill = page.get_by_test_id("model-pill").await;
            pill.hover(None).await?;
            let options = model_options(&page).await;
            expect(options.clone()).to_have_count(2).await?;

            // ── Favorite both models, in catalog order ──
            options
                .first()
                .get_by_test_id("model-favorite-toggle")
                .click(None)
                .await?;
            options
                .nth(1)
                .get_by_test_id("model-favorite-toggle")
                .click(None)
                .await?;
            expect(
                page.locator("[data-testid='model-option'][data-favorite]")
                    .await,
            )
            .to_have_count(2)
            .await?;
            expect(options.first())
                .to_contain_text("Mock Model")
                .await?;
            // Only favorites get a drag handle.
            expect(page.get_by_test_id("model-drag-handle").await)
                .to_have_count(2)
                .await?;
            expect(pill.clone())
                .to_contain_text("mock: Mock Model")
                .await?;

            // ── Drag the second favorite above the first ──
            let target_y = drop_y(&options.first(), true).await?;
            start_favorite_drag(&page, &options.nth(1), target_y).await?;
            // Mid-drag: the rows already show the new order (with the
            // dragged row highlighted), but nothing is committed yet.
            expect(options.first())
                .to_have_attribute("data-dragging", "true")
                .await?;
            expect(options.first())
                .to_contain_text("Second Model")
                .await?;
            expect(pill.clone())
                .to_contain_text("mock: Mock Model")
                .await?;
            assert_screenshot(&page, "model-dropdown-favorite-dragging", &[]).await?;
            // Dropping commits the order: the moved favorite is the default.
            page.mouse().up(None).await?;
            expect(options.first())
                .to_contain_text("Second Model")
                .await?;
            expect(options.nth(1)).to_contain_text("Mock Model").await?;
            expect(pill.clone())
                .to_contain_text("mock2: Second Model")
                .await?;

            assert_screenshot(&page, "model-dropdown-favorites-reordered", &[]).await?;

            // ── The other client got the broadcast ──
            let other_pill = other.get_by_test_id("model-pill").await;
            expect(other_pill.clone())
                .to_contain_text("mock2: Second Model")
                .await?;
            other_pill.hover(None).await?;
            let other_options = model_options(&other).await;
            expect(other_options.first())
                .to_contain_text("Second Model")
                .await?;
            expect(other_options.nth(1))
                .to_have_attribute("data-favorite", "true")
                .await?;
            other.mouse().move_to(0, 0, None).await?;

            // ── Drag it back below the other, then unfavorite the first ──
            // Re-hover: interacting with the other page may have closed this
            // page's hover dropdown.
            pill.hover(None).await?;
            let target_y = drop_y(&options.nth(1), false).await?;
            start_favorite_drag(&page, &options.first(), target_y).await?;
            page.mouse().up(None).await?;
            expect(options.first())
                .to_contain_text("Mock Model")
                .await?;
            expect(pill.clone())
                .to_contain_text("mock: Mock Model")
                .await?;
            options
                .first()
                .get_by_test_id("model-favorite-toggle")
                .click(None)
                .await?;
            expect(options.first())
                .to_contain_text("Second Model")
                .await?;
            expect(options.nth(1)).to_contain_text("Mock Model").await?;
            expect(options.nth(1))
                .not()
                .to_have_attribute("data-favorite", "true")
                .await?;
            expect(pill).to_contain_text("mock2: Second Model").await?;

            harness.close().await?;
            Ok(())
        })
        .await
}

/// A provider offering many models (more than fit in the viewport). Only
/// listed, never invoked.
struct ManyModelsProvider(usize);

#[async_trait::async_trait]
impl ModelProvider for ManyModelsProvider {
    async fn list_models(&self) -> Result<Vec<ModelEntry>, BoxError> {
        Ok((1..=self.0)
            .map(|i| ModelEntry {
                model_id: format!("model-{i:02}"),
                display_name: format!("Model {i:02}"),
                context_window: 100_000 + i * 1_000,
                max_output_tokens: None,
                supports_image_input: false,
            })
            .collect())
    }

    async fn invoke_model(
        &self,
        _model_id: &str,
        _request: infinity_provider_protocol::CompletionRequest,
    ) -> Result<infinity_provider_protocol::ModelStream, infinity_provider_protocol::CompletionError>
    {
        Err(infinity_provider_protocol::CompletionError::ResponseError(
            "bug: the many-models provider is never invoked".to_owned(),
        ))
    }
}

/// A model list taller than the page is constrained to the viewport and
/// scrolls inside the dropdown, so every model stays reachable: the last one
/// can be scrolled to, favorited (jumping to the top), and selected.
#[tokio::test]
async fn tall_model_list_scrolls_within_viewport() -> Result<(), BoxError> {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let daemon = start_daemon_with_providers(vec![(
                "many".to_owned(),
                Arc::new(ManyModelsProvider(40)) as Arc<dyn ModelProvider>,
            )])
            .await?;
            let harness = BrowserHarness::launch().await?;
            let page = harness.open(daemon.port).await?;

            let pill = page.get_by_test_id("model-pill").await;
            expect(pill.clone())
                .to_contain_text("many: Model 01")
                .await?;
            pill.hover(None).await?;
            let options = model_options(&page).await;
            expect(options.clone()).to_have_count(40).await?;

            // The dropdown ends inside the viewport (800px high)...
            let dropdown = page.get_by_test_id("model-dropdown").await;
            let bbox = dropdown
                .bounding_box()
                .await?
                .ok_or("model dropdown should have a bounding box")?;
            assert!(
                bbox.y + bbox.height <= 800.0,
                "dropdown should fit in the viewport, but ends at {}",
                bbox.y + bbox.height
            );
            // ...and the list overflows it, so it scrolls.
            let scrollable: bool = dropdown
                .evaluate::<bool, ()>("(el) => el.scrollHeight > el.clientHeight", None)
                .await?;
            assert!(
                scrollable,
                "the long model list should scroll in the dropdown"
            );

            assert_screenshot(&page, "model-dropdown-tall-list", &[]).await?;

            // ── Scroll to the last model and favorite it: it moves to the
            // top and becomes the default ──
            let last = options.last();
            expect(last.clone()).to_contain_text("Model 40").await?;
            last.scroll_into_view_if_needed().await?;
            expect(last.clone()).to_be_visible().await?;
            last.get_by_test_id("model-favorite-toggle")
                .click(None)
                .await?;
            expect(options.first()).to_contain_text("Model 40").await?;
            expect(pill.clone())
                .to_contain_text("many: Model 40")
                .await?;

            // ── The (new) last model is reachable and selectable too ──
            let last = options.last();
            expect(last.clone()).to_contain_text("Model 39").await?;
            last.get_by_test_id("model-option-select")
                .click(None)
                .await?;
            expect(pill).to_contain_text("many: Model 39").await?;

            harness.close().await?;
            Ok(())
        })
        .await
}
