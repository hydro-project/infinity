//! Simple in-memory implementations of the platform traits.
//!
//! These are fully functional [`ConversationStore`] / [`StateStore`]
//! implementations backed by `HashMap`s, suitable for tests, examples, and
//! embedded runtimes that do not need their own persistence. Production
//! embeddings usually bring their own stores (the Lambda binding uses Aurora
//! DSQL + DynamoDB; the Infinity Code daemon adds file persistence, titles,
//! and per-thread model tracking on top of an in-memory core).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use rap_protocol::{ChoiceId, ThreadId, ToolCallId};
use serde::{Deserialize, Serialize};

use crate::message::{InfinityMessage, InputMessage};
use crate::system::UserChoice;
use crate::traits::{
    ConversationStore, PendingInputs, SpawnContext, SpawnKind, StateStore, ThreadSpawn,
};

/// Error type for the in-memory stores. The operations themselves are
/// infallible; this exists to satisfy the trait signatures.
#[derive(Debug)]
pub struct InMemoryStoreError(pub String);

impl std::fmt::Display for InMemoryStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for InMemoryStoreError {}

/// One thread's bookkeeping in an [`InMemoryConversationStore`].
///
/// Public and serializable so embeddings that layer persistence on top (like
/// the Infinity Code daemon) can snapshot and restore threads through
/// [`InMemoryConversationStore::thread_info`] /
/// [`set_thread_info`](InMemoryConversationStore::set_thread_info) without
/// re-implementing the store semantics.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ThreadInfo {
    pub parent_thread_id: Option<ThreadId>,
    pub root_thread_id: ThreadId,
    /// Number of parent messages the child inherits (history cutoff).
    pub spawn_message_order: Option<i64>,
    pub spawn_tool_call_id: Option<ToolCallId>,
    pub closed: bool,
    pub is_subscription_event: bool,
    #[serde(default)]
    pub is_compaction: bool,
    /// Spawned with [`SpawnContext::Fresh`]: inherits no ancestor history.
    #[serde(default)]
    pub fresh_context: bool,
    /// The spawn's identity (see [`ThreadSpawn::spawn_key`]); a repeated
    /// spawn with the same key under the same parent resolves to this
    /// thread. `None` for roots and for threads recorded before keys were.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_key: Option<String>,
}

/// One compaction summary entry (public and serializable for the same
/// snapshot/restore purposes as [`ThreadInfo`]).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CompactionSummary {
    pub summary: String,
    pub up_to_order: i64,
    /// The system prompt in effect at the cutoff, persisted with the summary
    /// so a view headed by it keeps that prompt (see
    /// [`InfinityMessage::SystemPrompt`]). `None` for summaries written
    /// before this was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
}

/// One thread's message history plus an index of its dedup ids, kept
/// together so [`ConversationStore::is_message_processed`] is O(1) and the
/// index can never drift from the entries.
#[derive(Default)]
struct ThreadMessages {
    entries: Vec<(InfinityMessage, Option<String>)>,
    ids: HashSet<String>,
}

impl ThreadMessages {
    fn from_entries(entries: Vec<(InfinityMessage, Option<String>)>) -> Self {
        let ids = entries.iter().filter_map(|(_, id)| id.clone()).collect();
        Self { entries, ids }
    }

    fn extend(&mut self, messages: Vec<(InfinityMessage, Option<String>)>) {
        self.ids
            .extend(messages.iter().filter_map(|(_, id)| id.clone()));
        self.entries.extend(messages);
    }
}

/// An in-memory [`ConversationStore`]: threads, message history, the thread
/// tree, and compaction summaries, all in process memory.
#[derive(Clone, Default)]
pub struct InMemoryConversationStore {
    messages: Arc<Mutex<HashMap<ThreadId, ThreadMessages>>>,
    threads: Arc<Mutex<HashMap<ThreadId, ThreadInfo>>>,
    compaction_summaries: Arc<Mutex<HashMap<ThreadId, Vec<CompactionSummary>>>>,
    /// Received-but-uncommitted inputs per thread, by stage (see the
    /// pending-inputs notes on [`ConversationStore`]).
    pending_inputs: Arc<Mutex<HashMap<ThreadId, PendingInputs>>>,
}

impl InMemoryConversationStore {
    pub fn new() -> Self {
        Self::default()
    }

    // ── Snapshot/restore accessors ──
    //
    // Synchronous inherent methods for embeddings that layer persistence (or
    // other bookkeeping) on top of this store: they can export a thread's
    // state piece by piece, persist it however they like, and restore it
    // later — while every trait-level semantic (spawn orders, ancestor
    // chains, compaction cutoffs) stays implemented here, once.

    /// Snapshot one thread's bookkeeping, if the thread exists.
    pub fn thread_info(&self, thread_id: &ThreadId<str>) -> Option<ThreadInfo> {
        self.threads
            .lock()
            .expect("bug: mutex poisoned")
            .get(thread_id)
            .cloned()
    }

    /// Restore (or overwrite) one thread's bookkeeping.
    pub fn set_thread_info(&self, thread_id: &ThreadId<str>, info: ThreadInfo) {
        self.threads
            .lock()
            .expect("bug: mutex poisoned")
            .insert(thread_id.to_owned(), info);
    }

    /// Restore one thread's pending inputs (see the pending-inputs notes on
    /// [`ConversationStore`]). Returns `true` if the thread already had
    /// pending inputs, which are replaced.
    pub fn set_thread_pending_inputs(
        &self,
        thread_id: &ThreadId<str>,
        inputs: PendingInputs,
    ) -> bool {
        self.pending_inputs
            .lock()
            .expect("bug: mutex poisoned")
            .insert(thread_id.to_owned(), inputs)
            .is_some()
    }

    /// Snapshot one thread's pending inputs.
    pub fn thread_pending_inputs(&self, thread_id: &ThreadId<str>) -> PendingInputs {
        self.pending_inputs
            .lock()
            .expect("bug: mutex poisoned")
            .get(thread_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Snapshot one thread's messages (with the dedup IDs of those that
    /// arrived as inputs), if any were ever appended.
    pub fn thread_messages(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Option<Vec<(InfinityMessage, Option<String>)>> {
        self.messages
            .lock()
            .expect("bug: mutex poisoned")
            .get(thread_id)
            .map(|t| t.entries.clone())
    }

    /// Restore one thread's messages. Returns `true` if messages for the
    /// thread were already present (and have been overwritten).
    pub fn set_thread_messages(
        &self,
        thread_id: &ThreadId<str>,
        messages: Vec<(InfinityMessage, Option<String>)>,
    ) -> bool {
        self.messages
            .lock()
            .expect("bug: mutex poisoned")
            .insert(thread_id.to_owned(), ThreadMessages::from_entries(messages))
            .is_some()
    }

    /// Snapshot one thread's compaction summaries.
    pub fn thread_compaction_summaries(&self, thread_id: &ThreadId<str>) -> Vec<CompactionSummary> {
        self.compaction_summaries
            .lock()
            .expect("bug: mutex poisoned")
            .get(thread_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Restore one thread's compaction summaries. Returns `true` if
    /// summaries for the thread were already present (and overwritten).
    pub fn set_thread_compaction_summaries(
        &self,
        thread_id: &ThreadId<str>,
        summaries: Vec<CompactionSummary>,
    ) -> bool {
        self.compaction_summaries
            .lock()
            .expect("bug: mutex poisoned")
            .insert(thread_id.to_owned(), summaries)
            .is_some()
    }

    /// The child of `parent_thread_id` with the given spawn key, if any: the
    /// thread a repeated spawn resolves to (see [`ThreadSpawn::spawn_key`]).
    pub fn find_spawned_child(
        &self,
        parent_thread_id: &ThreadId<str>,
        spawn_key: &str,
    ) -> Option<ThreadId> {
        self.threads
            .lock()
            .expect("bug: mutex poisoned")
            .iter()
            .find(|(_, info)| {
                info.parent_thread_id.as_deref() == Some(parent_thread_id)
                    && info.spawn_key.as_deref() == Some(spawn_key)
            })
            .map(|(id, _)| id.clone())
    }

    /// The [`ThreadInfo`] a child spawned by `spawn` under this store's view
    /// of its parent would have (the trait-level
    /// [`spawn_thread`](ConversationStore::spawn_thread) and embeddings that
    /// layer persistence on top build the child from it). The spawn order —
    /// how much of the parent's history the child inherits — is derived from
    /// the context: the given cutoff for [`SpawnContext::InheritUpTo`], and
    /// zero for [`SpawnContext::Fresh`] (which additionally marks the thread
    /// as a fresh-context boundary).
    pub fn spawned_thread_info(&self, spawn: &ThreadSpawn) -> ThreadInfo {
        let (spawn_message_order, fresh_context) = match spawn.context {
            SpawnContext::InheritUpTo(order) => (order as i64, false),
            SpawnContext::Fresh => (0, true),
        };
        let root = self
            .threads
            .lock()
            .expect("bug: mutex poisoned")
            .get(&spawn.parent_thread_id)
            .map(|t| t.root_thread_id.clone())
            .unwrap_or_else(|| spawn.parent_thread_id.clone());
        ThreadInfo {
            parent_thread_id: Some(spawn.parent_thread_id.clone()),
            root_thread_id: root,
            spawn_message_order: Some(spawn_message_order),
            spawn_tool_call_id: Some(spawn.spawn_tool_call_id.clone()),
            closed: false,
            is_subscription_event: spawn.kind == SpawnKind::SubscriptionEvent,
            is_compaction: spawn.kind == SpawnKind::Compaction,
            fresh_context,
            spawn_key: Some(spawn.spawn_key.clone()),
        }
    }

    /// Spawn a child thread with a caller-chosen ID (the trait-level
    /// [`spawn_thread`](ConversationStore::spawn_thread) generates a UUID
    /// and delegates here). The seed is written together with the child's
    /// bookkeeping; in memory the two are one critical section, so the child
    /// is never observable without its seed.
    pub fn spawn_thread_with_id(&self, new_thread_id: &ThreadId<str>, spawn: ThreadSpawn) {
        let info = self.spawned_thread_info(&spawn);
        let seed = (spawn.seed)(new_thread_id);
        let mut messages = self.messages.lock().expect("bug: mutex poisoned");
        let mut threads = self.threads.lock().expect("bug: mutex poisoned");
        messages.insert(new_thread_id.to_owned(), ThreadMessages::from_entries(seed));
        threads.insert(new_thread_id.to_owned(), info);
    }
}

#[async_trait]
impl ConversationStore for InMemoryConversationStore {
    type Error = InMemoryStoreError;

    async fn ensure_root_thread(&self, thread_id: &ThreadId<str>) -> Result<(), Self::Error> {
        let mut threads = self.threads.lock().expect("bug: mutex poisoned");
        threads
            .entry(thread_id.to_owned())
            .or_insert_with(|| ThreadInfo {
                parent_thread_id: None,
                root_thread_id: thread_id.to_owned(),
                spawn_message_order: None,
                spawn_tool_call_id: None,
                closed: false,
                is_subscription_event: false,
                is_compaction: false,
                fresh_context: false,
                spawn_key: None,
            });
        Ok(())
    }

    async fn thread_exists(&self, thread_id: &ThreadId<str>) -> Result<bool, Self::Error> {
        Ok(self
            .threads
            .lock()
            .expect("bug: mutex poisoned")
            .contains_key(thread_id))
    }

    async fn load_history_up_to(
        &self,
        session_id: &ThreadId<str>,
        start_from: Option<i64>,
        up_to: Option<i64>,
    ) -> Result<Vec<InfinityMessage>, Self::Error> {
        let msgs = self.messages.lock().expect("bug: mutex poisoned");
        Ok(msgs
            .get(session_id)
            .map(|t| {
                let v = &t.entries;
                let start = start_from.unwrap_or(0) as usize;
                let end = up_to.map(|u| u as usize).unwrap_or(v.len()).min(v.len());
                let start = start.min(end);
                v[start..end].iter().map(|(m, _)| m.clone()).collect()
            })
            .unwrap_or_default())
    }

    async fn append_messages(
        &self,
        session_id: &ThreadId<str>,
        messages: Vec<(InfinityMessage, Option<String>)>,
    ) -> Result<(), Self::Error> {
        // Committing an input (its dedup id travels with the message) takes
        // it out of whichever pending stage it was in.
        if let Some(pending) = self
            .pending_inputs
            .lock()
            .expect("bug: mutex poisoned")
            .get_mut(session_id)
        {
            let committed = |id: &str| messages.iter().any(|(_, mid)| mid.as_deref() == Some(id));
            pending.queued.retain(|(_, id)| !committed(id));
            pending.folded.retain(|(_, id)| !committed(id));
        }
        let mut store = self.messages.lock().expect("bug: mutex poisoned");
        store
            .entry(session_id.to_owned())
            .or_default()
            .extend(messages);
        Ok(())
    }

    fn journals_pending_inputs(&self) -> bool {
        true
    }

    async fn journal_inputs(
        &self,
        thread_id: &ThreadId<str>,
        inputs: &[(InputMessage, String)],
    ) -> Result<(), Self::Error> {
        let mut all = self.pending_inputs.lock().expect("bug: mutex poisoned");
        let pending = all.entry(thread_id.to_owned()).or_default();
        for (message, id) in inputs {
            let known = pending.queued.iter().any(|(_, q)| q == id)
                || pending.folded.iter().any(|(_, f)| f == id);
            if !known {
                pending.queued.push((message.clone(), id.clone()));
            }
        }
        Ok(())
    }

    async fn journal_folded(
        &self,
        thread_id: &ThreadId<str>,
        entries: &[(InfinityMessage, String)],
    ) -> Result<(), Self::Error> {
        let mut all = self.pending_inputs.lock().expect("bug: mutex poisoned");
        let pending = all.entry(thread_id.to_owned()).or_default();
        // Folding moves an input out of the queue; the whole unvalidated
        // tail is recorded, latest record winning.
        for (_, id) in entries {
            pending.queued.retain(|(_, q)| q != id);
        }
        pending.folded = entries.to_vec();
        Ok(())
    }

    async fn discard_input(
        &self,
        thread_id: &ThreadId<str>,
        dedup_id: &str,
    ) -> Result<(), Self::Error> {
        if let Some(pending) = self
            .pending_inputs
            .lock()
            .expect("bug: mutex poisoned")
            .get_mut(thread_id)
        {
            pending.queued.retain(|(_, id)| id != dedup_id);
            pending.folded.retain(|(_, id)| id != dedup_id);
        }
        Ok(())
    }

    async fn pending_inputs(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<PendingInputs, Self::Error> {
        Ok(self.thread_pending_inputs(thread_id))
    }

    async fn is_message_processed(
        &self,
        thread_id: &ThreadId<str>,
        message_id: &str,
    ) -> Result<bool, Self::Error> {
        let msgs = self.messages.lock().expect("bug: mutex poisoned");
        Ok(msgs
            .get(thread_id)
            .is_some_and(|t| t.ids.contains(message_id)))
    }

    async fn spawn_thread(&self, spawn: ThreadSpawn) -> Result<ThreadId, Self::Error> {
        if let Some(existing) = self.find_spawned_child(&spawn.parent_thread_id, &spawn.spawn_key) {
            return Ok(existing);
        }
        let new_id = ThreadId::from(uuid::Uuid::new_v4().to_string());
        self.spawn_thread_with_id(&new_id, spawn);
        Ok(new_id)
    }

    async fn is_thread_closed(&self, thread_id: &ThreadId<str>) -> Result<bool, Self::Error> {
        let threads = self.threads.lock().expect("bug: mutex poisoned");
        Ok(threads.get(thread_id).map(|t| t.closed).unwrap_or(false))
    }

    async fn close_thread(&self, thread_id: &ThreadId<str>) -> Result<(), Self::Error> {
        let mut threads = self.threads.lock().expect("bug: mutex poisoned");
        if let Some(t) = threads.get_mut(thread_id) {
            t.closed = true;
        }
        Ok(())
    }

    async fn is_subscription_event_thread(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<bool, Self::Error> {
        let threads = self.threads.lock().expect("bug: mutex poisoned");
        Ok(threads
            .get(thread_id)
            .map(|t| t.is_subscription_event)
            .unwrap_or(false))
    }

    async fn is_fresh_context_thread(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<bool, Self::Error> {
        let threads = self.threads.lock().expect("bug: mutex poisoned");
        Ok(threads
            .get(thread_id)
            .map(|t| t.fresh_context)
            .unwrap_or(false))
    }

    async fn get_thread_parent_info(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<Option<(ThreadId, ToolCallId)>, Self::Error> {
        let threads = self.threads.lock().expect("bug: mutex poisoned");
        Ok(threads.get(thread_id).and_then(|t| {
            match (&t.parent_thread_id, &t.spawn_tool_call_id) {
                (Some(p), Some(tc)) => Some((p.clone(), tc.clone())),
                _ => None,
            }
        }))
    }

    async fn get_open_child_threads(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<Vec<ThreadId>, Self::Error> {
        let threads = self.threads.lock().expect("bug: mutex poisoned");
        Ok(threads
            .iter()
            .filter(|(_, info)| !info.closed && info.parent_thread_id.as_deref() == Some(thread_id))
            .map(|(id, _)| id.clone())
            .collect())
    }

    async fn get_ancestor_chain(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<Vec<(ThreadId, i64)>, Self::Error> {
        let threads = self.threads.lock().expect("bug: mutex poisoned");
        let mut result = Vec::new();
        let mut current = thread_id.to_owned();
        while let Some(info) = threads.get(&current) {
            let Some(parent) = info.parent_thread_id.clone() else {
                break;
            };
            let order = info.spawn_message_order.unwrap_or(0);
            result.push((parent.clone(), order));
            current = parent;
        }
        result.reverse();
        Ok(result)
    }

    async fn is_compaction_thread(&self, thread_id: &ThreadId<str>) -> Result<bool, Self::Error> {
        let threads = self.threads.lock().expect("bug: mutex poisoned");
        Ok(threads
            .get(thread_id)
            .map(|t| t.is_compaction)
            .unwrap_or(false))
    }

    async fn get_thread_spawn_order(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<Option<i64>, Self::Error> {
        let threads = self.threads.lock().expect("bug: mutex poisoned");
        Ok(threads.get(thread_id).and_then(|t| t.spawn_message_order))
    }

    async fn save_compaction_summary(
        &self,
        thread_id: &ThreadId<str>,
        summary: &str,
        up_to_order: i64,
        system_prompt: Option<&str>,
    ) -> Result<(), Self::Error> {
        let mut cs = self
            .compaction_summaries
            .lock()
            .expect("bug: mutex poisoned");
        cs.entry(thread_id.to_owned())
            .or_default()
            .push(CompactionSummary {
                summary: summary.to_owned(),
                up_to_order,
                system_prompt: system_prompt.map(str::to_owned),
            });
        Ok(())
    }

    async fn load_latest_compaction_summary_up_to(
        &self,
        thread_id: &ThreadId<str>,
        up_to_order: Option<i64>,
    ) -> Result<Option<CompactionSummary>, Self::Error> {
        let cs = self
            .compaction_summaries
            .lock()
            .expect("bug: mutex poisoned");
        Ok(cs.get(thread_id).and_then(|v| {
            v.iter()
                .rev()
                .find(|s| up_to_order.is_none_or(|n| s.up_to_order <= n))
                .cloned()
        }))
    }
}

/// Serializable snapshot of one thread's [`InMemoryStateStore`] entry, for
/// embeddings that layer persistence on top (export/restore).
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ThreadState {
    #[serde(default)]
    pub metadata: Option<serde_json::Value>,
    #[serde(default)]
    pub subscriptions: HashSet<ToolCallId>,
    #[serde(default)]
    pub pending_user_choices: Vec<UserChoice>,
}

/// An in-memory [`StateStore`]: metadata, active subscriptions and pending
/// user choices in process memory.
#[derive(Clone, Default)]
pub struct InMemoryStateStore {
    metadata: Arc<Mutex<HashMap<ThreadId, serde_json::Value>>>,
    subscriptions: Arc<Mutex<HashMap<ThreadId, HashSet<ToolCallId>>>>,
    pending_user_choices: Arc<Mutex<HashMap<ThreadId, Vec<UserChoice>>>>,
}

impl InMemoryStateStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Snapshot one thread's state (see [`ThreadState`]).
    pub fn thread_state(&self, thread_id: &ThreadId<str>) -> ThreadState {
        let metadata = self.metadata.lock().expect("bug: mutex poisoned");
        let subscriptions = self.subscriptions.lock().expect("bug: mutex poisoned");
        let pending_user_choices = self
            .pending_user_choices
            .lock()
            .expect("bug: mutex poisoned");
        ThreadState {
            metadata: metadata.get(thread_id).cloned(),
            subscriptions: subscriptions.get(thread_id).cloned().unwrap_or_default(),
            pending_user_choices: pending_user_choices
                .get(thread_id)
                .cloned()
                .unwrap_or_default(),
        }
    }

    /// Restore one thread's state (see [`ThreadState`]).
    pub fn set_thread_state(&self, thread_id: &ThreadId<str>, state: ThreadState) {
        if let Some(meta) = state.metadata {
            self.metadata
                .lock()
                .expect("bug: mutex poisoned")
                .insert(thread_id.to_owned(), meta);
        }
        if !state.subscriptions.is_empty() {
            self.subscriptions
                .lock()
                .expect("bug: mutex poisoned")
                .insert(thread_id.to_owned(), state.subscriptions);
        }
        if !state.pending_user_choices.is_empty() {
            self.pending_user_choices
                .lock()
                .expect("bug: mutex poisoned")
                .insert(thread_id.to_owned(), state.pending_user_choices);
        }
    }
}

#[async_trait]
impl StateStore for InMemoryStateStore {
    type Error = InMemoryStoreError;

    async fn get_metadata(
        &self,
        root_thread_id: &ThreadId<str>,
    ) -> Result<Option<serde_json::Value>, Self::Error> {
        let store = self.metadata.lock().expect("bug: mutex poisoned");
        Ok(store.get(root_thread_id).cloned())
    }

    async fn set_metadata(
        &self,
        root_thread_id: &ThreadId<str>,
        metadata: serde_json::Value,
    ) -> Result<(), Self::Error> {
        let mut store = self.metadata.lock().expect("bug: mutex poisoned");
        store.insert(root_thread_id.to_owned(), metadata);
        Ok(())
    }

    async fn get_active_subscriptions(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<Vec<ToolCallId>, Self::Error> {
        let store = self.subscriptions.lock().expect("bug: mutex poisoned");
        Ok(store
            .get(thread_id)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default())
    }

    async fn add_active_subscription(
        &self,
        thread_id: &ThreadId<str>,
        tool_call_id: &ToolCallId<str>,
    ) -> Result<(), Self::Error> {
        let mut store = self.subscriptions.lock().expect("bug: mutex poisoned");
        store
            .entry(thread_id.to_owned())
            .or_default()
            .insert(tool_call_id.to_owned());
        Ok(())
    }

    async fn remove_active_subscription(
        &self,
        thread_id: &ThreadId<str>,
        tool_call_id: &ToolCallId<str>,
    ) -> Result<(), Self::Error> {
        let mut store = self.subscriptions.lock().expect("bug: mutex poisoned");
        if let Some(s) = store.get_mut(thread_id) {
            s.remove(tool_call_id);
        }
        Ok(())
    }

    async fn add_pending_user_choice(
        &self,
        thread_id: &ThreadId<str>,
        choice: UserChoice,
    ) -> Result<(), Self::Error> {
        let mut store = self
            .pending_user_choices
            .lock()
            .expect("bug: mutex poisoned");
        let choices = store.entry(thread_id.to_owned()).or_default();
        if let Some(existing) = choices.iter_mut().find(|existing| existing.id == choice.id) {
            *existing = choice;
        } else {
            choices.push(choice);
        }
        Ok(())
    }

    async fn remove_pending_user_choice(
        &self,
        thread_id: &ThreadId<str>,
        choice_id: &ChoiceId<str>,
    ) -> Result<(), Self::Error> {
        if let Some(choices) = self
            .pending_user_choices
            .lock()
            .expect("bug: mutex poisoned")
            .get_mut(thread_id)
        {
            choices.retain(|choice| choice.id != *choice_id);
        }
        Ok(())
    }

    async fn get_pending_user_choices(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<Vec<UserChoice>, Self::Error> {
        Ok(self
            .pending_user_choices
            .lock()
            .expect("bug: mutex poisoned")
            .get(thread_id)
            .cloned()
            .unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traits::{ConversationStore, SpawnKind, ThreadSpawn};

    fn user_msg(text: &str) -> InfinityMessage {
        InfinityMessage::User {
            content: infinity_provider_protocol::message::UserContent::Text(
                infinity_provider_protocol::message::Text {
                    text: text.to_owned(),
                },
            ),
        }
    }

    fn texts(history: &[InfinityMessage]) -> Vec<String> {
        history
            .iter()
            .filter_map(|m| match m {
                InfinityMessage::User {
                    content: infinity_provider_protocol::message::UserContent::Text(t),
                } => Some(t.text.clone()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn fresh_spawn_inherits_no_history() {
        let store = InMemoryConversationStore::new();
        store
            .ensure_root_thread(ThreadId::from_ref("root"))
            .await
            .expect("root");
        store
            .append_messages(
                ThreadId::from_ref("root"),
                vec![
                    (user_msg("root one"), Some("m1".to_owned())),
                    (user_msg("root two"), Some("m2".to_owned())),
                ],
            )
            .await
            .expect("append");

        let child = store
            .spawn_thread(ThreadSpawn::new(
                ThreadId::from_ref("root"),
                ToolCallId::from_ref("tc-fresh"),
                SpawnKind::Child,
                SpawnContext::Fresh,
            ))
            .await
            .expect("spawn fresh child");
        store
            .append_messages(&child, vec![(user_msg("child own"), Some("c1".to_owned()))])
            .await
            .expect("append child");

        let (history, _, ancestor_prefix_len) = store
            .load_history_with_ancestors(&child)
            .await
            .expect("load history");
        assert_eq!(ancestor_prefix_len, 0, "fresh child has no ancestor prefix");
        assert_eq!(texts(&history), vec!["child own"]);
    }

    #[tokio::test]
    async fn fresh_boundary_blocks_grandparent_context_for_descendants() {
        let store = InMemoryConversationStore::new();
        store
            .ensure_root_thread(ThreadId::from_ref("root"))
            .await
            .expect("root");
        store
            .append_messages(
                ThreadId::from_ref("root"),
                vec![(user_msg("root secret"), Some("m1".to_owned()))],
            )
            .await
            .expect("append");

        // root → fresh child → normal grandchild
        let fresh = store
            .spawn_thread(ThreadSpawn::new(
                ThreadId::from_ref("root"),
                ToolCallId::from_ref("tc-fresh"),
                SpawnKind::Child,
                SpawnContext::Fresh,
            ))
            .await
            .expect("spawn fresh child");
        store
            .append_messages(
                &fresh,
                vec![(user_msg("fresh work"), Some("f1".to_owned()))],
            )
            .await
            .expect("append fresh");

        let grandchild = store
            .spawn_thread(ThreadSpawn::new(
                &fresh,
                ToolCallId::from_ref("tc-inherit"),
                SpawnKind::Child,
                SpawnContext::InheritUpTo(1),
            ))
            .await
            .expect("spawn grandchild");
        store
            .append_messages(
                &grandchild,
                vec![(user_msg("gc work"), Some("g1".to_owned()))],
            )
            .await
            .expect("append grandchild");

        let (history, _, ancestor_prefix_len) = store
            .load_history_with_ancestors(&grandchild)
            .await
            .expect("load history");
        assert_eq!(
            texts(&history),
            vec!["fresh work", "gc work"],
            "grandchild sees the fresh thread's context but nothing above the fresh boundary"
        );
        assert_eq!(ancestor_prefix_len, 1);
    }

    #[tokio::test]
    async fn inherit_spawn_still_sees_full_ancestor_history() {
        let store = InMemoryConversationStore::new();
        store
            .ensure_root_thread(ThreadId::from_ref("root"))
            .await
            .expect("root");
        store
            .append_messages(
                ThreadId::from_ref("root"),
                vec![(user_msg("root one"), Some("m1".to_owned()))],
            )
            .await
            .expect("append");

        let child = store
            .spawn_thread(ThreadSpawn::new(
                ThreadId::from_ref("root"),
                ToolCallId::from_ref("tc-1"),
                SpawnKind::Child,
                SpawnContext::InheritUpTo(1),
            ))
            .await
            .expect("spawn child");
        store
            .append_messages(&child, vec![(user_msg("child own"), Some("c1".to_owned()))])
            .await
            .expect("append child");

        let (history, _, ancestor_prefix_len) = store
            .load_history_with_ancestors(&child)
            .await
            .expect("load history");
        assert_eq!(texts(&history), vec!["root one", "child own"]);
        assert_eq!(ancestor_prefix_len, 1);
    }
}
