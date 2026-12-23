//! Mock model helpers.

use std::time::Duration;

use infinity_provider_protocol::mock::MockModelController;

use super::BoxError;

/// Wait for the next completion request with a timeout, so a wedged flow
/// fails the test instead of hanging it.
pub(crate) async fn next_request(
    ctrl: &mut MockModelController,
) -> Result<infinity_provider_protocol::CompletionRequest, BoxError> {
    tokio::time::timeout(Duration::from_secs(30), ctrl.next_request())
        .await
        .map_err(|_| "timed out waiting for the UI to trigger a model request".into())
}

pub(crate) fn history_json(req: &infinity_provider_protocol::CompletionRequest) -> String {
    serde_json::to_string(&req.chat_history).expect("bug: chat history should serialize")
}
