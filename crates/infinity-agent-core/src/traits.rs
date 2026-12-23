use async_trait::async_trait;

use rap_protocol::{ChoiceId, ThreadId, ToolCallId};

use crate::message::{ContextWatermark, InfinityMessage, InputMessage};
use crate::stores::CompactionSummary;
use crate::system::UserChoice;

/// How much of the parent's conversation history a newly spawned child
/// thread inherits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpawnContext {
    /// Inherit the parent's history up to the given message order
    /// (exclusive). Callers pass the safe spawn point — the cutoff right
    /// before the spawn tool call itself and any trailing unanswered tool
    /// calls — and seed the child's own store with whatever the child needs
    /// past the cutoff (e.g. a copy of the spawn call).
    InheritUpTo(usize),
    /// Start with an empty history: the child sees none of the parent's (or
    /// any ancestor's) messages. Instructions sent to the child must be
    /// fully self-contained.
    Fresh,
}

/// A thread's history as the model sees it, with its bookkeeping (see
/// [`ConversationStore::load_history_view`]).
#[derive(Debug, Clone)]
pub struct HistoryView {
    pub history: Vec<InfinityMessage>,
    /// The absolute store index the leaf thread's own compaction covers, if
    /// the view is headed by the leaf's compaction.
    pub compacted_up_to: Option<i64>,
    /// How many messages at the front of `history` come from ancestors.
    pub ancestor_prefix_len: usize,
    /// Which compaction heads the view.
    pub watermark: ContextWatermark,
    /// The frozen top-level system prompt of the view: the heading
    /// compaction's, else the first [`InfinityMessage::SystemPrompt`]
    /// record. `None` if neither exists yet (a new tree or fresh fork, or a
    /// summary written before prompts were recorded with it).
    pub system_prompt: Option<String>,
}

/// The view's system prompt: `compaction_prompt`, else the first record.
fn view_system_prompt(
    compaction_prompt: Option<String>,
    history: &[InfinityMessage],
) -> Option<String> {
    compaction_prompt.or_else(|| {
        history.iter().find_map(|msg| match msg {
            InfinityMessage::SystemPrompt { text } => Some(text.clone()),
            _ => None,
        })
    })
}

/// Persistent conversation history storage (DSQL in Lambda, in-memory for CLI).
#[async_trait]
pub trait ConversationStore: Send + Sync + Clone {
    type Error: std::error::Error + Send + Sync + 'static;

    async fn ensure_root_thread(&self, thread_id: &ThreadId<str>) -> Result<(), Self::Error>;

    /// Return whether an exact root or child thread record exists without
    /// creating it.
    async fn thread_exists(&self, thread_id: &ThreadId<str>) -> Result<bool, Self::Error>;

    /// Load history for a session. Both bounds are counted in messages from
    /// the start of the thread: `start_from` skips that many leading
    /// messages, `up_to` truncates to that many leading messages (so
    /// `start_from: Some(a), up_to: Some(b)` yields the a-th through b-1-th
    /// messages, zero-based). `None` means unbounded.
    ///
    /// Implementations may number rows internally however they like (the
    /// in-memory store uses zero-based indexes with an inclusive-start/
    /// exclusive-end slice; the DSQL store uses one-based orders with an
    /// exclusive-start/inclusive-end predicate) as long as the parameters
    /// are interpreted as leading-row counts. All persisted "order" values
    /// (spawn cutoffs, compaction `up_to_order`s) follow this same
    /// count-based convention.
    async fn load_history_up_to(
        &self,
        session_id: &ThreadId<str>,
        start_from: Option<i64>,
        up_to: Option<i64>,
    ) -> Result<Vec<InfinityMessage>, Self::Error>;

    /// Load full history for a thread including ancestor context and compaction.
    /// Walks backwards through ancestors to find the most recent compaction
    /// summary, skipping all earlier ancestors (their content is in the summary).
    /// Returns `(history, leaf_compacted_up_to, ancestor_prefix_len)` where the
    /// second element is the absolute store index the leaf thread's compaction
    /// covers (if any), and the third is how many messages at the front of the
    /// history come from ancestors (not this thread's own store).
    async fn load_history_with_ancestors(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<(Vec<InfinityMessage>, Option<i64>, usize), Self::Error> {
        let view = self.load_history_view(thread_id).await?;
        Ok((view.history, view.compacted_up_to, view.ancestor_prefix_len))
    }

    /// Like [`load_history_with_ancestors`](Self::load_history_with_ancestors),
    /// additionally reporting the [`ContextWatermark`] of the loaded view.
    async fn load_history_view(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<HistoryView, Self::Error> {
        // Check the thread itself first
        if let Ok(Some(CompactionSummary {
            summary,
            up_to_order: compacted_up_to,
            system_prompt,
        })) = self
            .load_latest_compaction_summary_up_to(thread_id, None)
            .await
        {
            let mut combined = vec![InfinityMessage::assistant_text(format!(
                "[Compacted conversation summary]\n{}",
                summary
            ))];
            combined.extend(
                self.load_history_up_to(thread_id, Some(compacted_up_to), None)
                    .await?,
            );
            return Ok(HistoryView {
                system_prompt: view_system_prompt(system_prompt, &combined),
                history: combined,
                compacted_up_to: Some(compacted_up_to),
                ancestor_prefix_len: 0,
                watermark: ContextWatermark::Compacted {
                    thread_id: thread_id.to_owned(),
                    up_to: compacted_up_to,
                },
            });
        }

        let mut ancestors = self.get_ancestor_chain(thread_id).await?;

        // Fresh-context threads sever history inheritance: nothing from
        // before the fresh spawn is visible. Find the deepest fresh boundary
        // in the chain (the leaf itself, or an ancestor) and drop every
        // ancestor slice above it. Entry `i` holds ancestor `i`'s own slice,
        // so when ancestor `i` is the fresh thread its slice is kept.
        if self.is_fresh_context_thread(thread_id).await? {
            ancestors.clear();
        } else {
            for i in (0..ancestors.len()).rev() {
                if self.is_fresh_context_thread(&ancestors[i].0).await? {
                    ancestors.drain(..i);
                    break;
                }
            }
        }

        // Walk backwards to find the first ancestor with a compaction summary
        let mut compaction_idx = None;
        let mut compaction_summary = None;
        for i in (0..ancestors.len()).rev() {
            let (ref tid, cutoff) = ancestors[i];
            if let Ok(Some(summary)) = self
                .load_latest_compaction_summary_up_to(tid, Some(cutoff))
                .await
            {
                compaction_idx = Some(i);
                compaction_summary = Some(summary);
                break;
            }
        }

        let mut combined = Vec::new();
        let mut watermark = ContextWatermark::Uncompacted;
        let mut compaction_prompt = None;

        if let (
            Some(idx),
            Some(CompactionSummary {
                summary,
                up_to_order: compacted_up_to,
                system_prompt,
            }),
        ) = (compaction_idx, compaction_summary)
        {
            compaction_prompt = system_prompt;
            watermark = ContextWatermark::Compacted {
                thread_id: ancestors[idx].0.clone(),
                up_to: compacted_up_to,
            };
            // Prepend the compaction summary (covers all ancestors before idx + ancestor idx's messages up to compacted_up_to)
            combined.push(InfinityMessage::assistant_text(format!(
                "[Compacted conversation summary]\n{}",
                summary
            )));
            // Load remaining messages from the compacted ancestor (after summary, up to cutoff)
            let (_, cutoff) = &ancestors[idx];
            combined.extend(
                self.load_history_up_to(&ancestors[idx].0, Some(compacted_up_to), Some(*cutoff))
                    .await?,
            );
            // Load subsequent ancestors normally
            for (tid, cutoff) in &ancestors[idx + 1..] {
                combined.extend(self.load_history_up_to(tid, None, Some(*cutoff)).await?);
            }
        } else {
            // No compaction anywhere — load all ancestors
            for (tid, cutoff) in &ancestors {
                combined.extend(self.load_history_up_to(tid, None, Some(*cutoff)).await?);
            }
        }

        let ancestor_prefix_len = combined.len();
        combined.extend(self.load_history_up_to(thread_id, None, None).await?);
        Ok(HistoryView {
            system_prompt: view_system_prompt(compaction_prompt, &combined),
            history: combined,
            compacted_up_to: None,
            ancestor_prefix_len,
            watermark,
        })
    }

    /// Append entries to a thread's own history. Each input from the input
    /// queue (including interrupt markers the runtime injects into it)
    /// carries the dedup id it arrived under; content the runtime creates
    /// while processing (model output, synthetic tool results, the interrupt
    /// marker that settles a tool call) carries `None`. Only the ids are
    /// ever consulted by [`is_message_processed`](Self::is_message_processed).
    async fn append_messages(
        &self,
        session_id: &ThreadId<str>,
        messages: Vec<(InfinityMessage, Option<String>)>,
    ) -> Result<(), Self::Error>;

    /// Whether a message with dedup id `message_id` has already been
    /// persisted to `thread_id`'s own history.
    ///
    /// The runtime consults this for each incoming input it has not seen in
    /// its own lifetime, so a redelivered input (after a crash, or a retried
    /// delivery) is not appended twice. The answer is a point lookup against
    /// the persisted history rather than a separately recorded set, so a
    /// crash between two writes can never leave a message persisted without
    /// its dedup id (or vice versa).
    async fn is_message_processed(
        &self,
        thread_id: &ThreadId<str>,
        message_id: &str,
    ) -> Result<bool, Self::Error>;

    async fn spawn_thread(
        &self,
        parent_thread_id: &ThreadId<str>,
        spawn_tool_call_id: &ToolCallId<str>,
        is_for_subscription_event: bool,
        context: SpawnContext,
    ) -> Result<ThreadId, Self::Error>;

    async fn is_thread_closed(&self, thread_id: &ThreadId<str>) -> Result<bool, Self::Error>;

    async fn close_thread(&self, thread_id: &ThreadId<str>) -> Result<(), Self::Error>;

    async fn is_subscription_event_thread(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<bool, Self::Error>;

    /// Whether `thread_id` was spawned with [`SpawnContext::Fresh`] (no
    /// inherited history). Fresh threads act as a boundary in
    /// [`load_history_with_ancestors`](Self::load_history_with_ancestors):
    /// neither they nor their descendants see any context from before the
    /// fresh spawn.
    async fn is_fresh_context_thread(&self, thread_id: &ThreadId<str>)
    -> Result<bool, Self::Error>;

    async fn get_thread_parent_info(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<Option<(ThreadId, ToolCallId)>, Self::Error>;

    async fn get_ancestor_chain(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<Vec<(ThreadId, i64)>, Self::Error>;

    // ── Compaction support ──

    async fn mark_thread_as_compaction(&self, thread_id: &ThreadId<str>)
    -> Result<(), Self::Error>;

    async fn is_compaction_thread(&self, thread_id: &ThreadId<str>) -> Result<bool, Self::Error>;

    async fn get_thread_spawn_order(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<Option<i64>, Self::Error>;

    async fn save_compaction_summary(
        &self,
        thread_id: &ThreadId<str>,
        summary: &str,
        up_to_order: i64,
        system_prompt: Option<&str>,
    ) -> Result<(), Self::Error>;

    /// Load the latest compaction summary. When `up_to_order` is `Some(n)`,
    /// only return summaries whose `up_to_order` is <= n.
    async fn load_latest_compaction_summary_up_to(
        &self,
        thread_id: &ThreadId<str>,
        up_to_order: Option<i64>,
    ) -> Result<Option<CompactionSummary>, Self::Error>;
}

/// Key-value state store for session metadata, active subscriptions and
/// pending user choices (DynamoDB in Lambda, in-memory HashMap for CLI).
///
/// Processed message ids are deliberately *not* part of this store: they are
/// looked up in the conversation history itself (see
/// [`ConversationStore::is_message_processed`]).
#[async_trait]
pub trait StateStore: Send + Sync + Clone {
    type Error: std::error::Error + Send + Sync + 'static;

    async fn get_metadata(
        &self,
        root_thread_id: &ThreadId<str>,
    ) -> Result<Option<serde_json::Value>, Self::Error>;

    async fn set_metadata(
        &self,
        root_thread_id: &ThreadId<str>,
        metadata: serde_json::Value,
    ) -> Result<(), Self::Error>;

    /// Return the list of active subscription tool_call_ids for a specific thread.
    async fn get_active_subscriptions(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<Vec<ToolCallId>, Self::Error>;

    /// Record a new active subscription (tool_call_id) for a specific thread.
    async fn add_active_subscription(
        &self,
        thread_id: &ThreadId<str>,
        tool_call_id: &ToolCallId<str>,
    ) -> Result<(), Self::Error>;

    /// Remove an active subscription (tool_call_id) from a specific thread.
    async fn remove_active_subscription(
        &self,
        thread_id: &ThreadId<str>,
        tool_call_id: &ToolCallId<str>,
    ) -> Result<(), Self::Error>;

    /// Add or replace a pending user choice for one thread.
    async fn add_pending_user_choice(
        &self,
        thread_id: &ThreadId<str>,
        choice: UserChoice,
    ) -> Result<(), Self::Error>;

    /// Remove a pending user choice after it is answered or interrupted.
    async fn remove_pending_user_choice(
        &self,
        thread_id: &ThreadId<str>,
        choice_id: &ChoiceId<str>,
    ) -> Result<(), Self::Error>;

    /// List choices awaiting a response for one thread.
    async fn get_pending_user_choices(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<Vec<UserChoice>, Self::Error>;

    /// Whether an existing thread has been explicitly stopped.
    ///
    /// The local router consults this before spawning a driver for input that
    /// cannot legitimately resume a stopped thread: synthetic subscription
    /// events and thread reports, tool results, OAuth completions, and user
    /// choices. Returning `true` drops such input before a driver is spawned.
    /// Plain user text is never gated by this method because sending new text
    /// is how a user resumes a stopped thread.
    ///
    /// `thread_id` is the target thread itself, not necessarily its root.
    /// Implementations that track stopped state per conversation may resolve
    /// the root themselves. Stores without stopped-thread policy inherit the
    /// default `false` response.
    async fn is_thread_stopped(&self, _thread_id: &ThreadId<str>) -> Result<bool, Self::Error> {
        Ok(false)
    }
}

/// Abstraction over input message delivery (SQS in Lambda, channel/direct in CLI).
#[async_trait]
pub trait InputSender: Send + Sync + Clone {
    type Error: std::error::Error + Send + Sync + 'static;

    /// Send a message to the input queue for processing.
    async fn send_to_input_queue(
        &self,
        message: InputMessage,
        dedup_id: &str,
    ) -> Result<(), Self::Error>;
}
