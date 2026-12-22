//! Test helpers shared by the `event_processor` test modules.

use infinity_provider_protocol::message::{Message, UserContent};
use rap_protocol::ThreadId;

use super::HistoryManager;
use crate::message::InfinityMessage;
use crate::stores::{InMemoryConversationStore, InMemoryStateStore};

pub(super) async fn make_history(
    store: &InMemoryConversationStore,
    initial_history: Vec<Message>,
) -> HistoryManager<InMemoryConversationStore, InMemoryStateStore> {
    let hm = HistoryManager::new_with_history(
        store.clone(),
        InMemoryStateStore::new(),
        "thread-1".into(),
    )
    .await
    .expect("create history manager");
    *hm.history.borrow_mut() = initial_history
        .into_iter()
        .map(InfinityMessage::from_message)
        .collect();
    // As if a step had ensured it (without a record, to keep the store
    // and history exactly as the test set them up).
    hm.set_system_prompt_for_test("test system prompt".to_owned());
    hm
}

/// Feed a user text input through the same path a step uses
/// (`handle_input`), as opposed to `make_history` which fabricates
/// already-committed history.
pub(super) async fn add_user_input(
    hm: &HistoryManager<InMemoryConversationStore, InMemoryStateStore>,
    text: &str,
    message_id: &str,
) {
    let accepted = hm
        .handle_input(
            InfinityMessage::User {
                content: UserContent::text(text),
            },
            message_id.to_owned(),
        )
        .await
        .expect("handle user input");
    assert!(accepted, "input should be accepted");
}

/// The messages persisted for `thread-1`, debug-formatted for asserts.
pub(super) fn persisted(store: &InMemoryConversationStore) -> String {
    format!(
        "{:?}",
        store
            .thread_messages(&ThreadId::from("thread-1"))
            .unwrap_or_default()
    )
}
