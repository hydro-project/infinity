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
