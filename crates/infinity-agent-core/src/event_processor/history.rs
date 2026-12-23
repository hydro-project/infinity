//! [`HistoryManager`]: a thread's in-memory history and the durability
//! pipeline every entry moves through — the turn buffer, the pending-input
//! stages (queued, folded, committed, gone), and persistence to the
//! [`ConversationStore`].

use std::{cell::RefCell, collections::HashSet};

use infinity_provider_protocol::{
    StreamChunk,
    message::{AssistantContent, Message, ToolResultContent, UserContent},
};
use rap_protocol::{ThreadId, ToolCallId};
use serde::Serialize;

use crate::message::{InfinityMessage, InputMessage};
use crate::traits::{ConversationStore, StateStore};

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Placeholder text substituted for image tool-result content when the
/// active model does not support image inputs.
pub const IMAGE_OMITTED_PLACEHOLDER: &str =
    "[image omitted: the current model does not support image inputs]";

/// A known-safe history entry awaiting persistence.
#[derive(Serialize, Clone)]
pub struct PendingItem {
    pub(super) message: InfinityMessage,
    /// The dedup id the entry arrived under, if it came in through
    /// [`HistoryManager::handle_input`] (every input from the input queue,
    /// including interrupt markers the driver injects). `None` for content
    /// the history manager creates itself (model output, the marker it
    /// appends when user text settles a tool call, the system prompt
    /// record), which can never be redelivered.
    pub(super) dedup_id: Option<String>,
}

/// Result of matching an incoming tool result against the history tail (see
/// [`HistoryManager::match_tool_result`]).
enum ToolResultMatch {
    /// A matching, still-unanswered tool call exists: the result is fresh.
    Unanswered,
    /// The matching call already has a result in history: duplicate delivery.
    AlreadyAnswered,
    /// No matching call in the live tail: the result is stale.
    NoPendingCall,
}

/// How the in-memory view relates to this thread's own store rows. The three
/// change together — a compaction replaces all of them — so they live in one
/// value.
struct ViewOrigin {
    /// The store order this thread's own compaction covers up to, if the
    /// view is headed by it: that many store rows are replaced by a single
    /// summary entry at view index 0.
    compacted_up_to: Option<i64>,
    /// Ancestor messages prepended to the view. They are not in this thread's
    /// own store, so they do not count towards store orders. Zero once a
    /// compaction has folded them into its summary.
    ancestor_prefix_len: usize,
    /// The compaction heading the view (this thread's or an ancestor's).
    /// Reasoning is recorded with it and only replayed while it is unchanged.
    watermark: crate::message::ContextWatermark,
}

impl ViewOrigin {
    /// The store order of a view index (for cutoffs handed to the store).
    fn store_order_of_index(&self, index: usize) -> usize {
        index.saturating_sub(self.ancestor_prefix_len) + self.compaction_offset()
    }

    /// The view index of a store order (for cutoffs received from the store).
    fn index_of_store_order(&self, order: usize) -> usize {
        (order - self.compaction_offset()) + self.ancestor_prefix_len
    }

    /// View index 0 is the summary standing in for the first
    /// `compacted_up_to` store rows, so it corresponds to store order
    /// `compacted_up_to - 1`.
    fn compaction_offset(&self) -> usize {
        self.compacted_up_to.map_or(0, |prev| prev as usize - 1)
    }
}

pub struct HistoryManager<C: ConversationStore, S: StateStore> {
    conversation_store: C,
    state_store: S,
    pub thread_id: ThreadId,
    pub root_thread_id: ThreadId,
    ancestor_chain: Vec<ThreadId>,
    pub history: RefCell<Vec<InfinityMessage>>,
    /// Dedup ids of inputs handled during this process lifetime (persisted
    /// or not). Ids persisted by an earlier incarnation are not preloaded;
    /// they are looked up in the conversation store on demand by
    /// [`Self::handle_input`] and cached here once seen. Written by
    /// `handle_input`; [`Self::drop_unvalidated_user_inputs`] forgets the
    /// ids it drops.
    processed_message_ids: RefCell<HashSet<String>>,
    metadata: RefCell<Option<serde_json::Value>>,
    // Un-persisted content moves through three phases:
    //
    //   1. `unvalidated_items` — inputs (user text, tool results, events)
    //      that the model has not produced output for yet, each with the
    //      dedup id it arrived under (only inputs are ever unvalidated;
    //      runtime-minted content is known-safe). They are part of the
    //      in-memory `history` (so completions include them) but are
    //      **not** persisted by [`Self::sync`]: one of them could be the
    //      oversized input that blows up the model's context window, and
    //      persisting it would permanently wedge the thread on a poison
    //      message.
    //   2. `pending_items` — known-safe content awaiting persistence.
    //      Inputs are promoted here by
    //      [`Self::mark_inputs_model_validated`] as soon as the model
    //      streams any output for them (proof the context did not
    //      overflow); model-produced content is appended here directly.
    //   3. Synced — persisted to the conversation store by [`Self::sync`].
    //
    // Sequentiality invariant: known-safe content is never appended while
    // unvalidated items exist (enforced by an assert), so `pending_items`
    // always precedes `unvalidated_items` in history order.
    pub(super) pending_items: RefCell<Vec<PendingItem>>,
    unvalidated_items: RefCell<Vec<(InfinityMessage, String)>>,
    /// Inputs received but not yet folded — the *queued* pending stage, in
    /// arrival order. The only way in is [`Self::enqueue_inputs`], which
    /// also journals them; the only ways out are [`Self::take_queued`]
    /// (to be folded) and [`Self::discard_input`]. Holding an input here
    /// across a step is what "deferring" it means: there is no separate
    /// defer queue to drift from this one.
    queued: RefCell<Vec<(InputMessage, String)>>,
    /// The assistant turn currently streaming. Content lives here until the
    /// turn completes: on an error it is discarded ([`Self::discard_turn`]);
    /// on completion it is flushed to _both_ `pending_items` and `history`
    /// ([`Self::flush_turn`]). Model output, so it never has a dedup id.
    pub(super) turn_buffer: RefCell<Vec<InfinityMessage>>,
    /// Tool call IDs that were interrupted by an input folded by
    /// [`Self::handle_input`]. Callers drain this via
    /// [`Self::take_interrupted_tool_calls`] to send best-effort cancellation
    /// notifications to RAP tool servers.
    interrupted_tool_calls: RefCell<Vec<ToolCallId>>,
    /// Where the view begins (set at load, replaced as a whole by
    /// [`Self::compact`]).
    origin: RefCell<ViewOrigin>,
    /// The view's frozen top-level system prompt: the heading compaction's,
    /// else the first [`InfinityMessage::SystemPrompt`] record. `None` only
    /// until [`Self::ensure_system_prompt`] runs — the configured prompt is
    /// only known once the thread's config (which tool servers contribute
    /// to) is resolved. Compaction does not change it.
    system_prompt: RefCell<Option<String>>,
}

impl<C: ConversationStore, S: StateStore> HistoryManager<C, S> {
    pub async fn new_with_history(
        conversation_store: C,
        state_store: S,
        thread_id: ThreadId,
    ) -> Result<Self, BoxError> {
        let _ = conversation_store.ensure_root_thread(&thread_id).await;

        let ancestor_chain: Vec<ThreadId> = conversation_store
            .get_ancestor_chain(&thread_id)
            .await
            .map(|links| links.iter().map(|(tid, _)| tid.clone()).collect())
            .unwrap_or_default();
        let root_thread_id = ancestor_chain
            .first()
            .cloned()
            .unwrap_or_else(|| thread_id.clone());

        let crate::traits::HistoryView {
            history,
            compacted_up_to,
            ancestor_prefix_len,
            watermark,
            system_prompt,
        } = conversation_store
            .load_history_view(&thread_id)
            .await
            .map_err(|e| Box::new(e) as BoxError)?;

        let metadata = state_store
            .get_metadata(&root_thread_id)
            .await
            .unwrap_or(None);

        // Restore the pending-input stages the previous incarnation of this
        // thread journaled (see the pending-inputs notes on
        // [`ConversationStore`]). The journal mirrors the in-memory stages,
        // so this *restores* them rather than re-deriving anything: folded
        // entries go back to the unvalidated history tail exactly as they
        // were folded (a tool result answering the committed tail's call,
        // user text, an interrupt marker that rode along), and queued
        // inputs go back to the queue, ahead of anything that arrives from
        // now on. Nothing resumes by itself — the thread continues when its
        // next input arrives, which then sees everything restored.
        let crate::traits::PendingInputs { queued, folded } = conversation_store
            .pending_inputs(&thread_id)
            .await
            .map_err(|e| Box::new(e) as BoxError)?;
        let mut history = history;
        let mut unvalidated_items = Vec::with_capacity(folded.len());
        let mut processed_message_ids = HashSet::new();
        for (message, id) in folded {
            // Folded, so its id was handled: a redelivery is a duplicate.
            processed_message_ids.insert(id.clone());
            history.push(message.clone());
            unvalidated_items.push((message, id));
        }
        if !queued.is_empty() || !unvalidated_items.is_empty() {
            tracing::info!(
                %thread_id,
                "restored {} queued and {} folded pending input(s) from the journal",
                queued.len(),
                unvalidated_items.len()
            );
        }

        Ok(Self {
            conversation_store,
            state_store,
            thread_id,
            root_thread_id,
            ancestor_chain,
            processed_message_ids: RefCell::new(processed_message_ids),
            metadata: RefCell::new(metadata),
            pending_items: RefCell::new(Vec::new()),
            unvalidated_items: RefCell::new(unvalidated_items),
            queued: RefCell::new(queued),
            turn_buffer: RefCell::new(Vec::new()),
            interrupted_tool_calls: RefCell::new(Vec::new()),
            origin: RefCell::new(ViewOrigin {
                compacted_up_to,
                ancestor_prefix_len,
                watermark,
            }),
            system_prompt: RefCell::new(system_prompt),
            history: RefCell::new(history),
        })
    }

    /// Fold an incoming input into history unless its dedup id has already
    /// been processed — either during this process lifetime (tracked in
    /// memory) or durably, by a previous incarnation of the thread (looked up
    /// in the conversation store). Returns `false` for duplicates and for
    /// inputs [`Self::fold`] ignores. This is the only place dedup ids are
    /// checked and recorded, and the only way content enters history other
    /// than as model output: everything the runtime mints for a thread
    /// (tool results, errors, reports) arrives through the input queue.
    ///
    /// Anything this commits as known-safe (an interrupt marker settling a
    /// tool call) is made durable by the step's commit barrier right after
    /// the prepare phase, before the model is invoked.
    pub async fn handle_input(
        &self,
        message: InfinityMessage,
        message_id: String,
    ) -> Result<bool, BoxError> {
        if self.processed_message_ids.borrow().contains(&message_id) {
            tracing::info!("Message {} already processed, skipping", message_id);
            return Ok(false);
        }
        if self
            .conversation_store
            .is_message_processed(&self.thread_id, &message_id)
            .await
            .map_err(|e| Box::new(e) as BoxError)?
        {
            tracing::info!("Message {} already persisted, skipping", message_id);
            self.processed_message_ids.borrow_mut().insert(message_id);
            return Ok(false);
        }
        let is_new = self.fold(message, message_id.clone());
        if !is_new {
            // Ignored (a stale or duplicate tool result): it will never be
            // committed, so it must not stay pending in the journal.
            self.discard_input(&message_id).await;
        }
        self.processed_message_ids.borrow_mut().insert(message_id);
        Ok(is_new)
    }

    /// Fold an input into history, settling or interrupting a pending tool
    /// call as appropriate. Returns `false` if the input was ignored (a tool
    /// result for an already-answered or non-existent call).
    fn fold(&self, message: InfinityMessage, dedup_id: String) -> bool {
        // A tool result answers a call. A subscription event with an
        // embedded invocation is self-contained — it carries a result but
        // answers nothing, and interrupts a pending call like any other
        // non-result input.
        let answers_call = match &message {
            InfinityMessage::SubscriptionEvent {
                invocation: Some(_),
                ..
            } => None,
            _ => message.tool_result(),
        };
        match answers_call {
            None => self.interrupt_pending_tool_call(&message),
            Some(tool_result) => match self.match_tool_result(&tool_result.id) {
                ToolResultMatch::Unanswered => {}
                ToolResultMatch::AlreadyAnswered => {
                    tracing::info!(
                        "Tool call {} already processed, ignoring duplicate",
                        tool_result.id
                    );
                    return false;
                }
                ToolResultMatch::NoPendingCall => {
                    tracing::info!(
                        "Got tool call result for wrong call, ignoring {:?}",
                        tool_result
                    );
                    return false;
                }
            },
        }

        if matches!(message, InfinityMessage::Interrupt)
            && self.unvalidated_items.borrow().is_empty()
        {
            // The marker is the user's doing and can never be the overflow
            // cause, and the tail it extends is committed (a settled tool
            // call, or a cancelled round whose inputs the model's output
            // validated), so commit it known-safe: a stop stays durable even
            // if nothing ever follows it. When unvalidated inputs precede it
            // (the cancelled round produced no output) it rides along with
            // them instead; see `interrupt_pending_tool_call`.
            self.append_known_safe(message, Some(dedup_id));
        } else {
            self.append_unvalidated(message, dedup_id);
        }
        true
    }

    /// Match an incoming tool result against the tail of history, walking
    /// backwards just in time instead of maintaining a separate index of
    /// answered tool calls. The walk only crosses tool calls and tool
    /// results (future-proofing for concurrent calls, e.g. `tc tc tr tr`);
    /// anything else — user text, assistant content, subscription events —
    /// is a turn boundary: every call before it is settled, so the result
    /// must be stale.
    fn match_tool_result(&self, result_id: &str) -> ToolResultMatch {
        for msg in self.history.borrow().iter().rev() {
            match msg {
                InfinityMessage::ToolCall { call, .. } => {
                    if call.id == result_id {
                        // Its result would have been seen before the call in
                        // a backwards walk, so this call is unanswered.
                        return ToolResultMatch::Unanswered;
                    }
                }
                InfinityMessage::ToolResult { result, .. } => {
                    if result.id == result_id {
                        return ToolResultMatch::AlreadyAnswered;
                    }
                }
                _ => return ToolResultMatch::NoPendingCall,
            }
        }
        ToolResultMatch::NoPendingCall
    }

    /// If the last history entry is an unanswered tool call, the incoming
    /// item interrupts it: record the call for cancellation. (A tool call at
    /// the tail is unanswered by construction: its result would have been
    /// appended after it.)
    ///
    /// How the interruption is *recorded* depends on who caused it:
    ///
    /// * **User text** gets an explicit [`InfinityMessage::Interrupt`]
    ///   appended here, committed as **known-safe** so the step's commit
    ///   barrier persists it before the model is invoked or the tool is
    ///   cancelled. The user stopping the agent must be durable
    ///   even if the text itself is later dropped as oversized (a stopped
    ///   agent is idle; it must not look like it was cut off mid-flight), and
    ///   the marker renders to a fixed short token so it can never be the
    ///   overflow cause. Committing it known-safe is sound because a tool
    ///   call at the tail is committed model output, which implies every
    ///   earlier input was already validated (asserted by
    ///   [`Self::append_known_safe`]).
    /// * **Events** (subscription events, child reports) get no marker: the
    ///   event itself is the record, and `render_history` infers the
    ///   interruption from it. Events are never dropped (overflow recovery
    ///   placeholder-replaces them), so nothing is lost — and if the process
    ///   dies before the event is validated, the persisted history ends on
    ///   the bare tool call, which correctly reads as "in flight" to a
    ///   future resume rather than as a deliberate stop.
    /// * An incoming **interrupt marker** (a runtime-injected interrupt, or
    ///   the user's stop) is appended by the caller: known-safe whenever no
    ///   unvalidated inputs precede it — which is always the case when it
    ///   settles a call — otherwise unvalidated, riding along with those
    ///   inputs (see [`Self::drop_unvalidated_user_inputs`] for how it
    ///   survives an overflow either way).
    fn interrupt_pending_tool_call(&self, incoming: &InfinityMessage) {
        let last_call = self.history.borrow().last().and_then(|m| {
            if let InfinityMessage::ToolCall { call, .. } = m {
                Some(call.clone())
            } else {
                None
            }
        });
        let Some(tool_call) = last_call else {
            return;
        };
        tracing::info!("Tool call {} interrupted by incoming message", tool_call.id);
        self.interrupted_tool_calls
            .borrow_mut()
            .push(ToolCallId::from(tool_call.id));
        if matches!(incoming, InfinityMessage::User { .. }) {
            self.append_known_safe(InfinityMessage::Interrupt, None);
        }
    }

    /// Buffer a streamed assistant chunk for the current turn. The chunk is
    /// **not** committed to `history` yet — it accumulates in `turn_buffer`
    /// until the turn reaches a flush point ([`Self::flush_turn`]) or is
    /// discarded on failure ([`Self::discard_turn`]). This keeps partial,
    /// possibly-abandoned turns out of committed history.
    ///
    /// Reasoning is recorded with `watermark`, the one the producing request
    /// was built under (see [`Self::model_history`]).
    pub fn handle_completion(
        &self,
        completion: &StreamChunk,
        display_as: Option<String>,
        watermark: &crate::message::ContextWatermark,
    ) {
        // Coalesce consecutive streamed text chunks into a single buffer entry
        // so that a multi-chunk assistant response is persisted as one message
        // rather than one row per chunk (which blows up disk usage).
        if let StreamChunk::Text(text) = completion
            && self.try_merge_buffer_text(text)
        {
            return;
        }
        let infinity_message = match completion {
            StreamChunk::Text(text) => InfinityMessage::assistant_text(text.clone()),
            StreamChunk::Reasoning(r) => InfinityMessage::Assistant {
                content: AssistantContent::Reasoning(r.clone()),
                context_watermark: Some(watermark.clone()),
            },
            StreamChunk::ToolCall(call) => InfinityMessage::ToolCall {
                call: call.clone(),
                display_as,
            },
            StreamChunk::ToolCallDelta { .. }
            | StreamChunk::ReasoningDelta { .. }
            | StreamChunk::Final(_) => {
                return;
            }
        };
        self.turn_buffer.borrow_mut().push(infinity_message);
    }

    /// Commit the buffered current-turn content into `history` and
    /// `pending_items`. Called at a flush point: a completed turn (`Final`) or
    /// a turn-ending tool call. After this, the buffered messages are part of
    /// committed history and will be persisted by the next [`Self::sync`].
    ///
    /// Callers must have promoted any unvalidated inputs first (see
    /// [`Self::mark_inputs_model_validated`]): the buffered content is model
    /// output, and model output for a request that included unvalidated
    /// inputs is exactly the proof required to validate them.
    pub fn flush_turn(&self) {
        let drained = std::mem::take(&mut *self.turn_buffer.borrow_mut());
        for message in drained {
            self.append_known_safe(message, None);
        }
    }

    /// Like [`Self::flush_turn`], but first drops any trailing assistant
    /// reasoning (and empty text) from the buffer so the committed turn does not
    /// end on a reasoning block.
    pub fn flush_turn_trimming_reasoning(&self) {
        {
            let mut buffer = self.turn_buffer.borrow_mut();
            // Pop trailing reasoning and empty text together (an empty text
            // entry between two reasoning blocks must not strand the earlier
            // one), stopping at the first non-empty text or any other content.
            while let Some(InfinityMessage::Assistant { content, .. }) = buffer.last() {
                match content {
                    AssistantContent::Reasoning(_) => {}
                    AssistantContent::Text(text) if text.text.trim().is_empty() => {}
                    _ => break,
                }
                buffer.pop();
            }
        }
        self.flush_turn();
    }

    /// Drop the buffered current-turn content without committing it. Called
    /// when a turn fails mid-stream (timeout, disconnect) and will be retried:
    /// the retry rebuilds the request from clean committed `history`, so the
    /// abandoned partial turn must not linger.
    pub fn discard_turn(&self) {
        self.turn_buffer.borrow_mut().clear();
    }

    pub fn turn_buffer_is_empty(&self) -> bool {
        self.turn_buffer.borrow().is_empty()
    }

    /// Committed history followed by the in-flight buffered turn. Used for
    /// mid-turn subscriber replay so a client connecting while the model is
    /// streaming still sees the partial assistant message.
    pub fn current_turn_view(&self) -> Vec<InfinityMessage> {
        let history = self.history.borrow();
        let buffer = self.turn_buffer.borrow();
        history.iter().chain(buffer.iter()).cloned().collect()
    }

    /// Append an *input* (user text, tool result, event) to the in-memory
    /// history. The item is not persistable yet: it stays in
    /// `unvalidated_items` until the model produces output for it (see
    /// [`Self::mark_inputs_model_validated`]).
    fn append_unvalidated(&self, message: InfinityMessage, dedup_id: String) {
        assert!(
            self.turn_buffer.borrow().is_empty(),
            "bug: append_unvalidated called with un-flushed turn_buffer content"
        );

        self.history.borrow_mut().push(message.clone());
        self.unvalidated_items
            .borrow_mut()
            .push((message, dedup_id));
    }

    /// Append *known-safe* content — model output, or an input the model
    /// has validated — to the in-memory history and the persistence queue.
    fn append_known_safe(&self, message: InfinityMessage, dedup_id: Option<String>) {
        assert!(
            self.turn_buffer.borrow().is_empty(),
            "bug: append_known_safe called with un-flushed turn_buffer content"
        );
        // Sequentiality safeguard: known-safe content must never be
        // committed while unvalidated inputs exist, otherwise sync() would
        // persist the model's output without the inputs it answers.
        assert!(
            self.unvalidated_items.borrow().is_empty(),
            "bug: committing model output while unvalidated inputs exist \
             (mark_inputs_model_validated must run first)"
        );

        self.history.borrow_mut().push(message.clone());
        self.pending_items
            .borrow_mut()
            .push(PendingItem { message, dedup_id });
    }

    /// Promote all unvalidated inputs to the known-safe persistence queue.
    ///
    /// Called as soon as the model streams any output for a request that
    /// included them: output means the request was accepted, i.e. the
    /// context window did not overflow, so the inputs are safe to persist.
    pub fn mark_inputs_model_validated(&self) {
        let drained = std::mem::take(&mut *self.unvalidated_items.borrow_mut());
        self.pending_items
            .borrow_mut()
            .extend(drained.into_iter().map(|(message, dedup_id)| PendingItem {
                message,
                dedup_id: Some(dedup_id),
            }));
    }

    /// Number of inputs still awaiting model validation.
    pub fn unvalidated_len(&self) -> usize {
        self.unvalidated_items.borrow().len()
    }

    /// Drop all unvalidated *user* inputs: items that are neither tool
    /// results nor subscription events (those are placeholder-replaceable,
    /// see [`Self::replace_unvalidated_tool_results`], and answering a tool
    /// call is always better than stranding it) nor interrupt markers (an
    /// interruption happened regardless of what becomes of the input that
    /// caused it, and the marker cannot be the overflow cause). Dropped
    /// items are removed from the in-memory history, their dedup IDs
    /// forgotten so a redelivery is not silently ignored, and discarded
    /// from the store's pending-input journal. Returns how many items were
    /// dropped.
    ///
    /// Used when the model reports a context overflow: an oversized user
    /// input has no safe substitute, and it must not be persisted (or kept
    /// in memory) or the thread would be permanently wedged on it.
    pub async fn drop_unvalidated_user_inputs(&self) -> usize {
        let dropped_ids = {
            let mut unvalidated = self.unvalidated_items.borrow_mut();
            if unvalidated.is_empty() {
                return 0;
            }
            let mut history = self.history.borrow_mut();
            // By the sequentiality invariant the unvalidated items are exactly
            // the in-memory history tail.
            let tail_start = history.len() - unvalidated.len();
            let mut processed = self.processed_message_ids.borrow_mut();

            let (kept, dropped): (Vec<_>, Vec<_>) =
                unvalidated.drain(..).partition(|(message, _)| {
                    matches!(
                        message,
                        InfinityMessage::ToolResult { .. }
                            | InfinityMessage::SubscriptionEvent { .. }
                            | InfinityMessage::Interrupt
                    )
                });
            history.truncate(tail_start);
            history.extend(kept.iter().map(|(message, _)| message.clone()));
            *unvalidated = kept;
            let dropped_ids: Vec<String> = dropped.into_iter().map(|(_, id)| id).collect();
            for id in &dropped_ids {
                processed.remove(id);
            }
            dropped_ids
        };
        for id in &dropped_ids {
            self.discard_input(id).await;
        }
        dropped_ids.len()
    }

    // ── Pending-input stage transitions ──
    //
    // Every input the thread holds is in one stage — queued, folded
    // (unvalidated), committed, or gone — and each transition below moves
    // it in memory *and* records the move durably in the same call (see the
    // pending-inputs notes on [`ConversationStore`]). Callers never write to
    // the journal directly, so the journal cannot drift from the stages:
    //
    // * received → queued: [`Self::enqueue_inputs`]
    // * queued → folded: [`Self::handle_input`], recorded at the next
    //   commit barrier by [`Self::journal_unvalidated`] (from [`Self::sync`])
    // * folded → committed: [`Self::mark_inputs_model_validated`] when the
    //   model produces output, made durable by [`Self::sync`]
    // * any → gone: [`Self::discard_input`]

    /// Move inputs into the *queued* stage: in memory and in the journal, in
    /// one call. A dedup id already queued is not queued twice. The journal
    /// write is best-effort: a failure is logged — the inputs are still
    /// processed, they are just not recoverable.
    pub async fn enqueue_inputs(&self, inputs: Vec<(InputMessage, String)>) {
        let fresh: Vec<(InputMessage, String)> = {
            let queued = self.queued.borrow();
            inputs
                .into_iter()
                .filter(|(_, id)| !queued.iter().any(|(_, q)| q == id))
                .collect()
        };
        if fresh.is_empty() {
            return;
        }
        if let Err(e) = self
            .conversation_store
            .journal_inputs(&self.thread_id, &fresh)
            .await
        {
            tracing::error!(
                thread_id = %self.thread_id,
                "failed to journal {} queued input(s): {e}",
                fresh.len()
            );
        }
        self.queued.borrow_mut().extend(fresh);
    }

    /// The queued inputs, in arrival order (a snapshot).
    pub fn queued(&self) -> Vec<(InputMessage, String)> {
        self.queued.borrow().clone()
    }

    /// Whether any input is queued.
    pub fn has_queued(&self) -> bool {
        !self.queued.borrow().is_empty()
    }

    /// Take the queued inputs with the given dedup ids out of the queue, to
    /// be folded in the order of `ids` (the caller decides the fold order,
    /// see `Thread::take_batch`). Ids that are not queued are ignored.
    pub fn take_queued(&self, ids: &[String]) -> Vec<(InputMessage, String)> {
        let mut queued = self.queued.borrow_mut();
        let (mut taken, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut *queued)
            .into_iter()
            .partition(|(_, id)| ids.contains(id));
        *queued = kept;
        taken.sort_by_key(|(_, id)| ids.iter().position(|wanted| wanted == id));
        taken
    }

    /// Move a pending input to *gone*: it will never be committed (dropped
    /// on overflow, discarded by a stop, consumed without a history entry,
    /// or stale). Best-effort: a failure leaves a stale pending entry, which
    /// is logged, not fatal.
    pub async fn discard_input(&self, dedup_id: &str) {
        self.queued.borrow_mut().retain(|(_, id)| id != dedup_id);
        if let Err(e) = self
            .conversation_store
            .discard_input(&self.thread_id, dedup_id)
            .await
        {
            tracing::error!(
                thread_id = %self.thread_id,
                dedup_id,
                "failed to discard a pending input from the journal: {e}"
            );
        }
    }

    /// Replace the content of every unvalidated tool result — including the
    /// bodies of subscription events, which carry a tool result — with
    /// `placeholder`, in the in-memory history and in the journal (the
    /// replacement is what a recovery must restore, not the oversized
    /// original). Returns `true` if at least one was replaced.
    ///
    /// Used on context overflow: unlike user text, a tool result cannot
    /// simply be dropped without stranding its tool call (and a
    /// subscription event should still record that an event arrived), but
    /// both *can* be answered with a fixed placeholder. Bodies already
    /// equal to the placeholder are not counted, so a second overflow
    /// reports `false` and the caller falls back to dropping the inputs.
    pub async fn replace_unvalidated_tool_results(&self, placeholder: &str) -> bool {
        let replaced = {
            let mut unvalidated = self.unvalidated_items.borrow_mut();
            let mut history = self.history.borrow_mut();
            // By the sequentiality invariant the unvalidated items are
            // exactly the in-memory history tail.
            let tail_start = history.len() - unvalidated.len();
            let mut replaced = false;
            for (i, (message, _)) in unvalidated.iter_mut().enumerate() {
                let result = match message {
                    InfinityMessage::ToolResult {
                        result,
                        display_segments,
                    } => {
                        *display_segments = None;
                        result
                    }
                    InfinityMessage::SubscriptionEvent { result, .. } => result.as_mut(),
                    _ => continue,
                };
                if matches!(
                    result.content.first(),
                    Some(ToolResultContent::Text(t)) if t.text == placeholder
                ) {
                    continue;
                }
                result.content = vec![ToolResultContent::Text(
                    infinity_provider_protocol::message::Text {
                        text: placeholder.to_owned(),
                    },
                )];
                history[tail_start + i] = message.clone();
                replaced = true;
            }
            replaced
        };
        if replaced {
            self.journal_unvalidated().await;
        }
        replaced
    }

    /// If the last buffered turn entry is an assistant text message, append
    /// `text` to it and return `true`. Otherwise return `false` so the caller
    /// pushes a new buffer entry. This coalesces consecutive text chunks within
    /// a turn into one message.
    fn try_merge_buffer_text(&self, text: &str) -> bool {
        let mut buffer = self.turn_buffer.borrow_mut();
        let Some(InfinityMessage::Assistant {
            content: AssistantContent::Text(existing),
            ..
        }) = buffer.last_mut()
        else {
            return false;
        };
        existing.text.push_str(text);
        true
    }

    pub async fn sync(&self) -> Result<(), BoxError> {
        // `sync` persists known-safe (`pending_items`) content as history.
        // Unvalidated inputs deliberately stay out of history (see the field
        // docs) — they are journaled as the *folded* pending stage instead,
        // below. Any in-flight turn must have been flushed or discarded
        // before this point.
        assert!(
            self.turn_buffer.borrow().is_empty(),
            "bug: sync() called with un-flushed turn_buffer content"
        );

        let pending_items = std::mem::take(&mut *self.pending_items.borrow_mut());
        if !pending_items.is_empty() {
            let msgs: Vec<(InfinityMessage, Option<String>)> = pending_items
                .iter()
                .map(|item| (item.message.clone(), item.dedup_id.clone()))
                .collect();
            // The dedup ids travel with the messages: the store answers later
            // `is_message_processed` lookups from them, so there is no second
            // write that could be lost separately.
            if let Err(e) = self
                .conversation_store
                .append_messages(&self.thread_id, msgs)
                .await
            {
                // Requeue the batch ahead of anything committed since, so the
                // next sync retries it in order instead of persisting later
                // entries after a gap. The retry is safe because
                // `append_messages` is all-or-nothing.
                let mut pending = self.pending_items.borrow_mut();
                let newer = std::mem::replace(&mut *pending, pending_items);
                pending.extend(newer);
                return Err(Box::new(e));
            }
        }

        self.journal_unvalidated().await;
        Ok(())
    }

    /// Record the unvalidated tail as the *folded* pending stage (see the
    /// pending-inputs notes on [`ConversationStore`]), so a later process
    /// can restore it instead of re-folding the inputs. Called at every
    /// commit barrier ([`Self::sync`]) and after an overflow placeholder
    /// replacement. Best-effort: a failure is logged — the tail is still in
    /// memory, it is just not recoverable.
    async fn journal_unvalidated(&self) {
        let folded = self.unvalidated_items.borrow().clone();
        if folded.is_empty() {
            return;
        }
        if let Err(e) = self
            .conversation_store
            .journal_folded(&self.thread_id, &folded)
            .await
        {
            tracing::error!(
                thread_id = %self.thread_id,
                "failed to journal {} folded input(s): {e}",
                folded.len()
            );
        }
    }

    pub async fn update_metadata(&self, metadata: serde_json::Value) -> Result<(), BoxError> {
        *self.metadata.borrow_mut() = Some(metadata.clone());
        self.state_store
            .set_metadata(&self.root_thread_id, metadata)
            .await
            .map_err(|e| Box::new(e) as BoxError)
    }

    pub fn get_metadata(&self) -> Option<serde_json::Value> {
        self.metadata.borrow().clone()
    }

    /// Make sure the view has a frozen top-level system prompt, recording
    /// `configured` if it has none. Must run before a step folds its inputs
    /// into history ([`Thread::step`](crate::system::Thread::step)
    /// does), so that the record is a plain known-safe append: persisted no
    /// later than any output generated under it.
    ///
    /// A view without a prompt is either a new root thread (empty history;
    /// children inherit the record through their view, fresh-context
    /// children are seeded with one at spawn) or a view headed by a
    /// compaction recorded without a prompt snapshot. The latter is not
    /// recorded into — its tail may end on a tool call awaiting its result,
    /// which must stay `history.last()` — and just runs under `configured`.
    pub fn ensure_system_prompt(&self, configured: String) {
        if self.system_prompt.borrow().is_some() {
            return;
        }
        if self.history.borrow().is_empty() {
            self.append_known_safe(
                InfinityMessage::SystemPrompt {
                    text: configured.clone(),
                },
                None,
            );
        } else {
            tracing::warn!(
                "thread {} has no recorded system prompt (compaction without a prompt \
                 snapshot); using the configured prompt without recording it",
                self.thread_id
            );
        }
        *self.system_prompt.borrow_mut() = Some(configured);
    }

    /// Set the frozen prompt without recording it: as if a step had ensured
    /// it, while leaving the store and history exactly as a test set them up.
    #[cfg(test)]
    pub(super) fn set_system_prompt_for_test(&self, prompt: String) {
        *self.system_prompt.borrow_mut() = Some(prompt);
    }

    /// The view's frozen top-level system prompt.
    pub fn system_prompt(&self) -> String {
        self.system_prompt
            .borrow()
            .clone()
            .expect("bug: ensure_system_prompt must run before the system prompt is used")
    }

    /// The [`crate::message::ContextWatermark`] of the current view.
    pub fn context_watermark(&self) -> crate::message::ContextWatermark {
        self.origin.borrow().watermark.clone()
    }

    /// Build the chat history actually sent to the model: the thread info
    /// message, then the rendered history without reasoning generated under a
    /// different watermark (see [`crate::message::retain_bound_reasoning`]).
    /// Also returns that watermark: reasoning the request produces must be
    /// recorded with it (see [`Self::handle_completion`]), even if the view
    /// were to change while the response streams.
    pub fn model_history(
        &self,
        supports_image_input: bool,
    ) -> (Vec<Message>, crate::message::ContextWatermark) {
        let origin = self.origin.borrow();
        let watermark = &origin.watermark;
        let history = self.history.borrow();
        let rendered = crate::message::render_history(crate::message::retain_bound_reasoning(
            history.iter(),
            watermark,
        ));
        let messages = std::iter::once(crate::message::thread_info_message(&self.root_thread_id))
            .chain(rendered)
            .map(|mut msg| {
                if !supports_image_input {
                    strip_image_tool_results(&mut msg);
                }
                msg
            })
            .collect();
        (messages, watermark.clone())
    }

    /// Returns the full thread stack: `[root, ..ancestors, current_thread]`.
    /// For the root thread this is just the root thread ID.
    pub fn get_thread_stack(&self) -> Vec<ThreadId> {
        let mut stack = self.ancestor_chain.clone();
        stack.push(self.thread_id.clone());
        stack
    }

    pub fn conversation_store(&self) -> &C {
        &self.conversation_store
    }

    /// Compact this thread: record `summary` as covering its first
    /// `up_to_order` rows, together with the system prompt the thread runs
    /// under (so a view loaded from that cutoff needs no earlier rows to know
    /// its prompt), then apply it to the in-memory view. This thread is the
    /// only writer of its compactions, and the summary and prompt are one
    /// write, so there is no state where a compaction is in effect without
    /// its prompt.
    pub async fn compact(&self, summary: &str, up_to_order: i64) -> Result<bool, BoxError> {
        // A cutoff at or before the compaction already applied is stale (a
        // compaction thread outlived by a newer one) or a redelivery;
        // applying it would put its older summary in front of the newer one.
        // Rejected before writing, so recorded compactions only advance.
        if let Some(applied) = self.origin.borrow().compacted_up_to
            && up_to_order <= applied
        {
            tracing::info!(
                "thread {}: ignoring compaction up to {up_to_order}, already compacted up to {applied}",
                self.thread_id
            );
            return Ok(false);
        }

        let up_to = self
            .origin
            .borrow()
            .index_of_store_order(up_to_order as usize);
        // The cutoff is the compaction thread's spawn point, which never
        // extends past persisted rows (see `safe_spawn_point`), and those
        // only grow.
        assert!(
            up_to <= self.history.borrow().len(),
            "bug: compaction cutoff {up_to_order} is past the end of thread {}'s history",
            self.thread_id
        );

        // The prompt snapshot is only for loading a view from this cutoff:
        // compaction does not change the prompt this thread runs under.
        let system_prompt = self.system_prompt.borrow().clone();
        self.conversation_store
            .save_compaction_summary(
                &self.thread_id,
                summary,
                up_to_order,
                system_prompt.as_deref(),
            )
            .await
            .map_err(|e| Box::new(e) as BoxError)?;

        // Apply it to the in-memory view exactly as loading the view from
        // the store would.
        let mut history = self.history.borrow_mut();
        let remaining = history.split_off(up_to);
        *history = vec![InfinityMessage::assistant_text(format!(
            "[Compacted conversation summary]\n{summary}"
        ))];
        history.extend(remaining);
        *self.origin.borrow_mut() = ViewOrigin {
            compacted_up_to: Some(up_to_order),
            // Consumed into the summary.
            ancestor_prefix_len: 0,
            watermark: crate::message::ContextWatermark::Compacted {
                thread_id: self.thread_id.clone(),
                up_to: up_to_order,
            },
        };
        Ok(true)
    }

    /// Drain and return the tool call IDs that folded inputs interrupted.
    /// Callers use this to send best-effort cancellation notifications to RAP
    /// tool servers so they can abort in-flight operations.
    pub fn take_interrupted_tool_calls(&self) -> Vec<ToolCallId> {
        std::mem::take(&mut *self.interrupted_tool_calls.borrow_mut())
    }

    /// Find a tool call by ID, unwinding past this thread's compaction
    /// boundary.
    ///
    /// Compaction folds old messages into a summary in the loaded *view*
    /// only — the store still holds every row. A synthetic event that
    /// references a summarized-away call (e.g. a child's close report whose
    /// `spawn_thread` call was compacted while the parent slept) must still
    /// resolve it, so on an in-memory miss the thread's own persisted rows
    /// are searched as well.
    ///
    /// Own rows suffice because every synthetic event resolves against a
    /// call the receiving thread owns: reports name the parent's own
    /// `spawn_thread` call, subscription events the subscribing thread's own
    /// call, and parent messages the copy of the spawn call seeded into the
    /// child's store at spawn time. (Threads spawned before spawn-call
    /// seeding saw the call only through their inherited slice; for those,
    /// an event referencing a compacted-away inherited call is still
    /// dropped.)
    pub async fn find_tool_call(
        &self,
        tool_call_id: &str,
    ) -> Option<infinity_provider_protocol::message::ToolCall> {
        if let Some(call) = self.tool_call_in_view(tool_call_id) {
            return Some(call);
        }

        // This thread's own rows, including any compacted-away prefix.
        match self
            .conversation_store
            .load_history_up_to(&self.thread_id, None, None)
            .await
        {
            Ok(messages) => find_tool_call_in(&messages, tool_call_id),
            Err(e) => {
                tracing::warn!(
                    "failed to load own history while resolving tool call {tool_call_id}: {e}"
                );
                None
            }
        }
    }

    /// A tool call by ID in the in-memory view (the loaded history plus
    /// whatever was folded since); see [`Self::find_tool_call`] for one that
    /// may have been compacted away.
    pub fn tool_call_in_view(
        &self,
        tool_call_id: &str,
    ) -> Option<infinity_provider_protocol::message::ToolCall> {
        find_tool_call_in(&self.history.borrow(), tool_call_id)
    }

    /// Compute a safe spawn point that excludes trailing unanswered tool calls
    /// and any unvalidated (not yet persistable) inputs. Returns a store order
    /// suitable for `SpawnContext::InheritUpTo`.
    pub fn safe_spawn_point(&self) -> usize {
        let history = self.history.borrow();
        // Walk the trailing run of tool calls / tool results (future-proofing
        // for concurrent calls, e.g. `tc tc tr tr`), tracking which calls
        // have their result. The safe point cuts before the deepest
        // unanswered call — excluding it and everything after it. Anything
        // else (user text, assistant content, subscription events) ends the
        // run: every call before it is settled.
        let mut answered: HashSet<&str> = HashSet::new();
        let mut safe = history.len();
        for (i, msg) in history.iter().enumerate().rev() {
            match msg {
                InfinityMessage::ToolCall { call, .. } => {
                    if !answered.contains(call.id.as_str()) {
                        safe = i;
                    }
                }
                InfinityMessage::ToolResult { result, .. } => {
                    answered.insert(result.id.as_str());
                }
                _ => break,
            }
        }
        // Child threads inherit history *from the store*, so the spawn
        // point must also stay before any unvalidated inputs: they occupy
        // the in-memory history tail but have not been persisted yet.
        let validated_len = history.len() - self.unvalidated_items.borrow().len();
        self.origin
            .borrow()
            .store_order_of_index(safe.min(validated_len))
    }

    /// Record a subscription in the current thread's metadata. The
    /// `tool_call_id` is the ID of the tool call whose result had
    /// `subscription: true`. Ownership is implicit — a subscription is
    /// stored in the thread that created it.
    pub async fn track_subscription(&self, tool_call_id: &ToolCallId<str>) -> Result<(), BoxError> {
        self.state_store
            .add_active_subscription(&self.thread_id, tool_call_id)
            .await
            .map_err(|e| Box::new(e) as BoxError)
    }

    /// Remove a subscription from the current thread's active tracking.
    pub async fn remove_subscription(
        &self,
        tool_call_id: &ToolCallId<str>,
    ) -> Result<(), BoxError> {
        self.state_store
            .remove_active_subscription(&self.thread_id, tool_call_id)
            .await
            .map_err(|e| Box::new(e) as BoxError)
    }
}

/// A tool call by ID in `messages`, searched backwards: the referenced call
/// is almost always recent (e.g. the spawn call of a still-open child).
fn find_tool_call_in(
    messages: &[InfinityMessage],
    tool_call_id: &str,
) -> Option<infinity_provider_protocol::message::ToolCall> {
    messages.iter().rev().find_map(|msg| match msg {
        InfinityMessage::ToolCall { call, .. } if call.id == tool_call_id => Some(call.clone()),
        _ => None,
    })
}

/// Replace image tool-result content with a text placeholder, in place. Used
/// to sanitize the chat history before invoking a model that does not declare
/// image input support (see `ModelEntry::supports_image_input`).
fn strip_image_tool_results(msg: &mut Message) {
    if let Message::User { content } = msg {
        for c in content.iter_mut() {
            if let UserContent::ToolResult(result) = c {
                for item in result.content.iter_mut() {
                    if matches!(item, ToolResultContent::Image(_)) {
                        *item =
                            ToolResultContent::Text(infinity_provider_protocol::message::Text {
                                text: IMAGE_OMITTED_PLACEHOLDER.to_owned(),
                            });
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{add_user_input, make_history, persisted};
    use super::*;
    use crate::message::{ContextWatermark, InputMessage, InputMessageContent};
    use crate::stores::{InMemoryConversationStore, InMemoryStateStore};
    use crate::traits::ThreadSpawn;
    use async_trait::async_trait;
    use infinity_provider_protocol::StreamChunk;
    use infinity_provider_protocol::message::{
        AssistantContent, Message, ToolCall, ToolFunction, UserContent,
    };

    #[tokio::test]
    async fn consecutive_text_chunks_are_coalesced() {
        let store = InMemoryConversationStore::new();
        let hm = make_history(&store, vec![]).await;

        let text_chunk = |s: &str| StreamChunk::Text(s.to_owned());

        hm.handle_completion(&text_chunk("Hello"), None, &ContextWatermark::Uncompacted);
        hm.handle_completion(&text_chunk(", "), None, &ContextWatermark::Uncompacted);
        hm.handle_completion(&text_chunk("world"), None, &ContextWatermark::Uncompacted);

        // While streaming, the chunks accumulate in the buffer (not yet
        // committed) and coalesce into a single entry.
        assert_eq!(hm.turn_buffer.borrow().len(), 1);
        assert!(hm.history.borrow().is_empty());

        // Committing the turn moves the single coalesced message into both the
        // pending items (to be persisted) and the in-memory history.
        hm.flush_turn();
        insta::assert_json_snapshot!(hm.pending_items.borrow().clone());
        insta::assert_json_snapshot!(hm.history.borrow().clone());
    }

    #[tokio::test]
    async fn text_chunks_not_coalesced_across_non_text_item() {
        let store = InMemoryConversationStore::new();
        let hm = make_history(&store, vec![]).await;

        let text_chunk = |s: &str| StreamChunk::Text(s.to_owned());
        let tool_call = StreamChunk::ToolCall(ToolCall {
            id: "tc-1".to_owned(),
            call_id: None,
            function: ToolFunction {
                name: "some_tool".to_owned(),
                arguments: serde_json::json!({}),
            },
        });

        hm.handle_completion(&text_chunk("before"), None, &ContextWatermark::Uncompacted);
        // A non-text item in between breaks the run of text chunks.
        hm.handle_completion(&tool_call, None, &ContextWatermark::Uncompacted);
        hm.handle_completion(&text_chunk("after"), None, &ContextWatermark::Uncompacted);

        // The tool call between the two text chunks should prevent them from
        // being coalesced, leaving three distinct buffered items which commit
        // in order on flush.
        hm.flush_turn();
        insta::assert_json_snapshot!(hm.pending_items.borrow().clone());
        insta::assert_json_snapshot!(hm.history.borrow().clone());
    }

    #[tokio::test]
    async fn buffered_turn_is_not_committed_until_flush() {
        let store = InMemoryConversationStore::new();
        let hm = make_history(
            &store,
            vec![Message::User {
                content: vec![UserContent::text("do the thing")],
            }],
        )
        .await;

        let reasoning = StreamChunk::Reasoning(
            infinity_provider_protocol::message::Reasoning::new_with_signature(
                "thinking",
                Some("sig".to_owned()),
            ),
        );
        let text = StreamChunk::Text("partial answer".to_owned());
        hm.handle_completion(&reasoning, None, &ContextWatermark::Uncompacted);
        hm.handle_completion(&text, None, &ContextWatermark::Uncompacted);

        // Mid-turn: committed history still ends on the user message; the
        // streamed content lives only in the buffer, so nothing is persisted or
        // sent on a rebuild.
        assert_eq!(hm.history.borrow().len(), 1);
        assert!(hm.pending_items.borrow().is_empty());
        assert_eq!(hm.turn_buffer.borrow().len(), 2);

        hm.flush_turn();

        // After flush the buffered content is committed to history + pending
        // items and the buffer is empty.
        assert_eq!(hm.history.borrow().len(), 3);
        assert_eq!(hm.pending_items.borrow().len(), 2);
        assert!(hm.turn_buffer.borrow().is_empty());
    }

    #[tokio::test]
    async fn system_prompt_is_frozen_once_recorded() {
        let store = InMemoryConversationStore::new();
        let load = || async {
            HistoryManager::new_with_history(
                store.clone(),
                InMemoryStateStore::new(),
                "thread-1".into(),
            )
            .await
            .expect("load history manager")
        };
        let records = |hm: &HistoryManager<_, _>| {
            hm.history
                .borrow()
                .iter()
                .filter(|m| matches!(m, InfinityMessage::SystemPrompt { .. }))
                .count()
        };

        // A new root records the configured prompt, as a plain append before
        // its first input; a later configuration change does not affect it.
        let hm = load().await;
        hm.ensure_system_prompt("prompt v1".to_owned());
        hm.ensure_system_prompt("prompt v2".to_owned());
        assert_eq!(hm.system_prompt(), "prompt v1");
        assert_eq!(records(&hm), 1);
        hm.handle_input(
            InfinityMessage::User {
                content: UserContent::text("hi"),
            },
            "m1".to_owned(),
        )
        .await
        .expect("handle input");
        // The record is not rendered to the model.
        assert_eq!(
            hm.model_history(true).0.len(),
            2,
            "thread info + user message"
        );
        hm.mark_inputs_model_validated();
        hm.sync().await.expect("sync");

        // Persisted, so a reloaded thread (or a child inheriting this
        // history) keeps it.
        let reloaded = load().await;
        reloaded.ensure_system_prompt("prompt v2".to_owned());
        assert_eq!(reloaded.system_prompt(), "prompt v1");

        // Compacting past the record keeps the prompt, and the compaction
        // snapshots it: a view loaded from that cutoff (no record left in
        // it) still runs under the recorded prompt, without recording again.
        assert!(reloaded.compact("summary", 2).await.expect("compact"));
        assert_eq!(reloaded.system_prompt(), "prompt v1");
        let after_compaction = load().await;
        assert_eq!(
            records(&after_compaction),
            0,
            "the record was compacted away"
        );
        after_compaction.ensure_system_prompt("prompt v2".to_owned());
        assert_eq!(after_compaction.system_prompt(), "prompt v1");
        assert_eq!(records(&after_compaction), 0);
    }

    /// A compaction whose cutoff is at or before the one already applied
    /// (a stale compaction thread finishing late, or a redelivered report)
    /// is ignored: applying it would put an older summary in front of the
    /// newer one and record it as the latest compaction.
    #[tokio::test]
    async fn stale_compaction_is_ignored() {
        let store = InMemoryConversationStore::new();
        let hm = make_history(&store, vec![]).await;
        for i in 0..4 {
            hm.handle_input(
                InfinityMessage::User {
                    content: UserContent::text(format!("msg {i}")),
                },
                format!("m{i}"),
            )
            .await
            .expect("handle input");
        }
        hm.mark_inputs_model_validated();
        hm.sync().await.expect("sync");

        assert!(hm.compact("newer summary", 3).await.expect("compact"));
        assert!(!hm.compact("older summary", 2).await.expect("compact stale"));
        assert!(
            !hm.compact("newer summary", 3)
                .await
                .expect("compact duplicate")
        );

        let head = format!("{:?}", hm.history.borrow().first());
        assert!(head.contains("newer summary"), "{head}");
        assert!(
            !format!("{:?}", hm.history.borrow()).contains("older summary"),
            "the stale summary must not be applied"
        );
        let latest = store
            .load_latest_compaction_summary_up_to(ThreadId::from_ref("thread-1"), None)
            .await
            .expect("load")
            .expect("a compaction");
        assert_eq!(
            (latest.summary.as_str(), latest.up_to_order),
            ("newer summary", 3)
        );
    }

    #[tokio::test]
    async fn reasoning_is_dropped_from_model_history_after_compaction() {
        let store = InMemoryConversationStore::new();
        let hm = make_history(
            &store,
            vec![Message::User {
                content: vec![UserContent::text("do the thing")],
            }],
        )
        .await;
        let reasoning = |sig: &str| {
            StreamChunk::Reasoning(
                infinity_provider_protocol::message::Reasoning::new_with_signature(
                    "thinking",
                    Some(sig.to_owned()),
                ),
            )
        };
        let replayed = |hm: &HistoryManager<_, _>| -> Vec<String> {
            hm.model_history(true)
                .0
                .iter()
                .filter_map(|m| match m {
                    Message::Assistant { content } => match content.first() {
                        Some(AssistantContent::Reasoning(r)) => {
                            r.first_signature().map(str::to_owned)
                        }
                        _ => None,
                    },
                    _ => None,
                })
                .collect()
        };
        let commit = |hm: &HistoryManager<_, _>| {
            hm.mark_inputs_model_validated();
            hm.flush_turn();
        };

        // A completed round: replayed under the same view, after the thread
        // info message.
        let (messages, watermark) = hm.model_history(true);
        assert!(matches!(
            &messages[0],
            Message::User { content } if matches!(&content[0], UserContent::Text(t) if t.text.contains("[Thread info]"))
        ));
        hm.handle_completion(&reasoning("before"), None, &watermark);
        commit(&hm);
        assert_eq!(replayed(&hm), ["before"]);

        // A request is built, then compaction is applied while its response
        // streams. The reasoning it produces is bound to the *old* prefix,
        // so it must be recorded under the request's watermark and dropped
        // along with the earlier reasoning.
        let (_, in_flight) = hm.model_history(true);
        hm.sync().await.expect("sync");
        assert!(hm.compact("summary", 1).await.expect("compact"));
        hm.handle_completion(&reasoning("during"), None, &in_flight);
        commit(&hm);
        assert!(replayed(&hm).is_empty(), "got {:?}", replayed(&hm));

        // Reasoning from requests built after compaction is replayed again.
        let (_, after) = hm.model_history(true);
        hm.handle_completion(&reasoning("after"), None, &after);
        commit(&hm);
        assert_eq!(replayed(&hm), ["after"]);
    }

    #[tokio::test]
    async fn discard_turn_drops_buffer_leaving_history_clean() {
        let store = InMemoryConversationStore::new();
        let hm = make_history(
            &store,
            vec![Message::User {
                content: vec![UserContent::text("do the thing")],
            }],
        )
        .await;

        let text = StreamChunk::Text("partial answer".to_owned());
        hm.handle_completion(&text, None, &ContextWatermark::Uncompacted);
        assert_eq!(hm.turn_buffer.borrow().len(), 1);

        hm.discard_turn();

        // The abandoned partial turn is gone; committed history is untouched, so
        // a rebuilt request ends on the user message.
        assert!(hm.turn_buffer.borrow().is_empty());
        assert_eq!(hm.history.borrow().len(), 1);
        assert!(matches!(
            hm.history.borrow().last(),
            Some(InfinityMessage::User { .. })
        ));
    }

    #[tokio::test]
    async fn flush_turn_trimming_reasoning_keeps_text_drops_trailing_reasoning() {
        let store = InMemoryConversationStore::new();
        let hm = make_history(
            &store,
            vec![Message::User {
                content: vec![UserContent::text("do the thing")],
            }],
        )
        .await;

        // A turn that streamed visible text and then a (complete) reasoning
        // block before being abandoned — e.g. the user interrupted it.
        let text = StreamChunk::Text("here is the answer".to_owned());
        let reasoning = StreamChunk::Reasoning(
            infinity_provider_protocol::message::Reasoning::new_with_signature(
                "still thinking",
                Some("sig".to_owned()),
            ),
        );
        hm.handle_completion(&text, None, &ContextWatermark::Uncompacted);
        hm.handle_completion(&reasoning, None, &ContextWatermark::Uncompacted);
        assert_eq!(hm.turn_buffer.borrow().len(), 2);

        hm.flush_turn_trimming_reasoning();

        // The visible text is preserved, but the trailing reasoning is dropped
        // so committed history does not end on a reasoning block (which the next
        // user turn would then illegally follow).
        assert!(hm.turn_buffer.borrow().is_empty());
        let history = hm.history.borrow();
        assert_eq!(history.len(), 2);
        assert!(matches!(
            history.last(),
            Some(InfinityMessage::Assistant {
                content: AssistantContent::Text(t),
                ..
            }) if t.text == "here is the answer"
        ));
    }

    #[tokio::test]
    async fn flush_turn_trimming_reasoning_trims_interleaved_empty_text() {
        let store = InMemoryConversationStore::new();
        let hm = make_history(
            &store,
            vec![Message::User {
                content: vec![UserContent::text("do the thing")],
            }],
        )
        .await;

        // reasoning, then an empty-text entry, then more reasoning at the tail:
        // trimming must remove all three (the empty text must not strand the
        // earlier reasoning block), leaving history ending on the user message.
        let reasoning = |s: &str| {
            StreamChunk::Reasoning(
                infinity_provider_protocol::message::Reasoning::new_with_signature(
                    s,
                    Some("sig".to_owned()),
                ),
            )
        };
        let empty_text = StreamChunk::Text("  ".to_owned());
        hm.handle_completion(&reasoning("first"), None, &ContextWatermark::Uncompacted);
        hm.handle_completion(&empty_text, None, &ContextWatermark::Uncompacted);
        hm.handle_completion(&reasoning("second"), None, &ContextWatermark::Uncompacted);

        hm.flush_turn_trimming_reasoning();

        assert!(hm.turn_buffer.borrow().is_empty());
        let history = hm.history.borrow();
        assert_eq!(history.len(), 1);
        assert!(matches!(history.last(), Some(InfinityMessage::User { .. })));
    }

    #[tokio::test]
    async fn current_turn_view_appends_buffer_to_history() {
        let store = InMemoryConversationStore::new();
        let hm = make_history(
            &store,
            vec![Message::User {
                content: vec![UserContent::text("hi")],
            }],
        )
        .await;

        // With an empty buffer the view equals committed history.
        assert_eq!(hm.current_turn_view().len(), 1);

        let text = StreamChunk::Text("streaming...".to_owned());
        hm.handle_completion(&text, None, &ContextWatermark::Uncompacted);

        // Mid-turn the view includes the buffered partial message even though
        // it is not yet in committed history (for subscriber replay).
        let view = hm.current_turn_view();
        assert_eq!(view.len(), 2);
        assert_eq!(hm.history.borrow().len(), 1);
        assert!(matches!(
            view.last(),
            Some(InfinityMessage::Assistant { .. })
        ));
    }

    /// An interrupt marker that does not settle a tool call (user text
    /// interrupting a streaming completion whose inputs were not yet
    /// validated) cannot be committed known-safe without breaking the
    /// safe-after-unvalidated ordering, so it stays unvalidated — but an
    /// overflow drop still preserves it.
    #[tokio::test]
    async fn interrupt_after_unvalidated_input_survives_overflow_drop() {
        let store = InMemoryConversationStore::new();
        let hm = make_history(&store, vec![]).await;
        let user = |text: &str| InfinityMessage::User {
            content: UserContent::text(text),
        };
        // Inputs with dedup ids, exactly as the driver would deliver them.
        hm.handle_input(user("first"), "a".to_owned())
            .await
            .expect("first");
        hm.handle_input(InfinityMessage::Interrupt, "b-interrupt".to_owned())
            .await
            .expect("interrupt");
        hm.handle_input(user("second, oversized"), "b".to_owned())
            .await
            .expect("second");
        assert_eq!(hm.unvalidated_len(), 3, "nothing was committed known-safe");
        assert!(hm.pending_items.borrow().is_empty());

        assert_eq!(hm.drop_unvalidated_user_inputs().await, 2);
        assert!(matches!(
            hm.history.borrow().as_slice(),
            [InfinityMessage::Interrupt]
        ));
        assert_eq!(hm.unvalidated_len(), 1);
    }

    /// An in-memory store whose next `append_messages` fails when armed.
    #[derive(Clone, Default)]
    struct FailingAppendStore {
        inner: InMemoryConversationStore,
        fail_next_append: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait]
    impl ConversationStore for FailingAppendStore {
        type Error = crate::stores::InMemoryStoreError;

        async fn append_messages(
            &self,
            thread_id: &ThreadId<str>,
            messages: Vec<(InfinityMessage, Option<String>)>,
        ) -> Result<(), Self::Error> {
            if self
                .fail_next_append
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                return Err(crate::stores::InMemoryStoreError("injected".to_owned()));
            }
            self.inner.append_messages(thread_id, messages).await
        }

        async fn ensure_root_thread(&self, t: &ThreadId<str>) -> Result<(), Self::Error> {
            self.inner.ensure_root_thread(t).await
        }
        async fn thread_exists(&self, t: &ThreadId<str>) -> Result<bool, Self::Error> {
            self.inner.thread_exists(t).await
        }
        async fn load_history_up_to(
            &self,
            t: &ThreadId<str>,
            start_from: Option<i64>,
            up_to: Option<i64>,
        ) -> Result<Vec<InfinityMessage>, Self::Error> {
            self.inner.load_history_up_to(t, start_from, up_to).await
        }
        async fn is_message_processed(
            &self,
            t: &ThreadId<str>,
            id: &str,
        ) -> Result<bool, Self::Error> {
            self.inner.is_message_processed(t, id).await
        }
        async fn spawn_thread(&self, spawn: ThreadSpawn) -> Result<ThreadId, Self::Error> {
            self.inner.spawn_thread(spawn).await
        }
        async fn is_thread_closed(&self, t: &ThreadId<str>) -> Result<bool, Self::Error> {
            self.inner.is_thread_closed(t).await
        }
        async fn close_thread(&self, t: &ThreadId<str>) -> Result<(), Self::Error> {
            self.inner.close_thread(t).await
        }
        async fn is_subscription_event_thread(
            &self,
            t: &ThreadId<str>,
        ) -> Result<bool, Self::Error> {
            self.inner.is_subscription_event_thread(t).await
        }
        async fn is_fresh_context_thread(&self, t: &ThreadId<str>) -> Result<bool, Self::Error> {
            self.inner.is_fresh_context_thread(t).await
        }
        async fn get_thread_parent_info(
            &self,
            t: &ThreadId<str>,
        ) -> Result<Option<(ThreadId, ToolCallId)>, Self::Error> {
            self.inner.get_thread_parent_info(t).await
        }
        async fn get_open_child_threads(
            &self,
            t: &ThreadId<str>,
        ) -> Result<Vec<ThreadId>, Self::Error> {
            self.inner.get_open_child_threads(t).await
        }
        async fn get_ancestor_chain(
            &self,
            t: &ThreadId<str>,
        ) -> Result<Vec<(ThreadId, i64)>, Self::Error> {
            self.inner.get_ancestor_chain(t).await
        }
        async fn is_compaction_thread(&self, t: &ThreadId<str>) -> Result<bool, Self::Error> {
            self.inner.is_compaction_thread(t).await
        }
        async fn get_thread_spawn_order(
            &self,
            t: &ThreadId<str>,
        ) -> Result<Option<i64>, Self::Error> {
            self.inner.get_thread_spawn_order(t).await
        }
        async fn save_compaction_summary(
            &self,
            t: &ThreadId<str>,
            summary: &str,
            up_to_order: i64,
            system_prompt: Option<&str>,
        ) -> Result<(), Self::Error> {
            self.inner
                .save_compaction_summary(t, summary, up_to_order, system_prompt)
                .await
        }
        async fn load_latest_compaction_summary_up_to(
            &self,
            t: &ThreadId<str>,
            up_to_order: Option<i64>,
        ) -> Result<Option<crate::stores::CompactionSummary>, Self::Error> {
            self.inner
                .load_latest_compaction_summary_up_to(t, up_to_order)
                .await
        }
    }

    /// A failed sync loses nothing: the batch is retried by the next sync,
    /// ahead of anything committed since, so the log has no gap and the
    /// failed batch's dedup ids still reach the store.
    #[tokio::test]
    async fn failed_sync_is_retried_in_order() {
        let store = FailingAppendStore::default();
        let hm = HistoryManager::new_with_history(
            store.clone(),
            InMemoryStateStore::new(),
            "thread-1".into(),
        )
        .await
        .expect("create history manager");
        let user = |text: &str| InfinityMessage::User {
            content: UserContent::text(text),
        };

        hm.handle_input(user("first"), "m1".to_owned())
            .await
            .expect("first");
        hm.mark_inputs_model_validated();
        store
            .fail_next_append
            .store(true, std::sync::atomic::Ordering::SeqCst);
        hm.sync().await.expect_err("injected append failure");

        hm.handle_input(user("second"), "m2".to_owned())
            .await
            .expect("second");
        hm.mark_inputs_model_validated();
        hm.sync().await.expect("retry succeeds");

        let stored = store
            .inner
            .thread_messages(ThreadId::from_ref("thread-1"))
            .expect("thread has messages");
        let ids: Vec<Option<&str>> = stored.iter().map(|(_, id)| id.as_deref()).collect();
        assert_eq!(ids, vec![Some("m1"), Some("m2")]);
    }

    /// The queued stage and the store's journal move together: enqueueing
    /// journals (once per dedup id), taking hands inputs out in the order
    /// the caller asks for, folding moves the journal entry to the folded
    /// stage at the next commit barrier, and discarding settles it.
    #[tokio::test]
    async fn queued_inputs_are_journaled_taken_in_requested_order_and_settled() {
        let store = InMemoryConversationStore::new();
        let hm = make_history(&store, vec![]).await;
        let input =
            |text: &str, id: &str| (InputMessage::user_text("thread-1", text), id.to_owned());
        let pending = || store.thread_pending_inputs(&ThreadId::from("thread-1"));
        let ids = |inputs: &[(InputMessage, String)]| -> Vec<String> {
            inputs.iter().map(|(_, id)| id.clone()).collect()
        };

        hm.enqueue_inputs(vec![input("first", "a"), input("second", "b")])
            .await;
        // A redelivery is queued (and journaled) once.
        hm.enqueue_inputs(vec![input("first", "a"), input("third", "c")])
            .await;
        assert_eq!(ids(&hm.queued()), ["a", "b", "c"]);
        assert_eq!(ids(&pending().queued), ["a", "b", "c"]);

        // Taken in the requested order, not queue order; `b` stays queued.
        let taken = hm.take_queued(&["c".to_owned(), "a".to_owned()]);
        assert_eq!(ids(&taken), ["c", "a"]);
        assert_eq!(ids(&hm.queued()), ["b"]);
        assert!(hm.has_queued());

        // Folding moves `c` and `a` to the folded stage at the commit barrier.
        for (msg, id) in taken {
            let InputMessageContent::User(content) = msg.content else {
                unreachable!("bug: user text input")
            };
            hm.handle_input(InfinityMessage::User { content }, id)
                .await
                .expect("fold");
        }
        hm.sync().await.expect("sync");
        let after_fold = pending();
        assert_eq!(ids(&after_fold.queued), ["b"]);
        assert_eq!(
            after_fold
                .folded
                .iter()
                .map(|(_, id)| id.as_str())
                .collect::<Vec<_>>(),
            ["c", "a"]
        );

        // Discarding `b` settles it from memory and the journal; validating
        // and committing the folded inputs settles them.
        hm.discard_input("b").await;
        assert!(!hm.has_queued());
        hm.mark_inputs_model_validated();
        hm.sync().await.expect("sync");
        assert!(pending().is_empty(), "{:?}", pending());
        assert!(persisted(&store).contains("third"));
    }

    /// Loading a thread restores what the previous incarnation held: folded
    /// inputs as the unvalidated tail (their ids already handled, so a
    /// redelivery is a duplicate) and queued inputs as the queue. Nothing
    /// is re-folded, and validating the restored tail commits it and settles
    /// the journal like any other round.
    #[tokio::test]
    async fn loading_restores_folded_and_queued_inputs_from_the_journal() {
        let store = InMemoryConversationStore::new();
        let input =
            |text: &str, id: &str| (InputMessage::user_text("thread-1", text), id.to_owned());
        let pending = || store.thread_pending_inputs(&ThreadId::from("thread-1"));

        // A previous incarnation: `a` folded (request in flight), `b` queued
        // behind it. Then it is gone.
        {
            let hm = make_history(&store, vec![]).await;
            hm.enqueue_inputs(vec![input("first", "a"), input("second", "b")])
                .await;
            for (msg, id) in hm.take_queued(&["a".to_owned()]) {
                let InputMessageContent::User(content) = msg.content else {
                    unreachable!("bug: user text input")
                };
                hm.handle_input(InfinityMessage::User { content }, id)
                    .await
                    .expect("fold");
            }
            hm.sync().await.expect("sync");
        }
        assert_eq!(pending().folded.len(), 1);
        assert_eq!(pending().queued.len(), 1);

        let hm = HistoryManager::new_with_history(
            store.clone(),
            InMemoryStateStore::new(),
            "thread-1".into(),
        )
        .await
        .expect("reload");
        assert!(
            matches!(
                hm.history.borrow().as_slice(),
                [InfinityMessage::User { content: UserContent::Text(t) }] if t.text == "first"
            ),
            "the folded input is back at the tail: {:?}",
            hm.history.borrow()
        );
        assert_eq!(hm.unvalidated_len(), 1, "and still unvalidated");
        assert!(hm.pending_items.borrow().is_empty());
        assert_eq!(
            hm.queued()
                .iter()
                .map(|(_, id)| id.as_str())
                .collect::<Vec<_>>(),
            ["b"]
        );
        assert!(
            !persisted(&store).contains("first"),
            "restoring does not commit anything"
        );

        // A redelivery of the folded input is a duplicate.
        assert!(
            !hm.handle_input(
                InfinityMessage::User {
                    content: UserContent::text("first"),
                },
                "a".to_owned(),
            )
            .await
            .expect("handle redelivery")
        );
        assert_eq!(hm.unvalidated_len(), 1);

        // Validating the restored tail commits it and settles the journal.
        hm.mark_inputs_model_validated();
        hm.sync().await.expect("sync");
        assert!(persisted(&store).contains("first"));
        assert!(pending().folded.is_empty(), "{:?}", pending());
        assert_eq!(pending().queued.len(), 1, "`b` is still queued");
    }

    /// Inputs folded into history are not persisted by `sync()` until the
    /// model validates them.
    #[tokio::test]
    async fn sync_does_not_persist_inputs_before_model_output() {
        let store = InMemoryConversationStore::new();
        let hm = make_history(&store, vec![]).await;
        add_user_input(&hm, "not yet validated", "msg-1").await;
        hm.sync().await.expect("sync");
        assert!(
            !persisted(&store).contains("not yet validated"),
            "unvalidated inputs must not be persisted by sync()"
        );
    }

    /// Sequentiality safeguard: committing model output while unvalidated
    /// inputs exist would let `sync()` persist the output *without* the
    /// input it answers. That is a bug and must panic.
    #[tokio::test]
    #[should_panic(expected = "unvalidated")]
    async fn flushing_model_output_with_unvalidated_inputs_panics() {
        let store = InMemoryConversationStore::new();
        let hm = make_history(&store, vec![]).await;
        add_user_input(&hm, "pending input", "msg-1").await;
        hm.handle_completion(
            &StreamChunk::Text("model output".to_owned()),
            None,
            &ContextWatermark::Uncompacted,
        );
        // Flushing without validating the pending input first violates
        // sequentiality.
        hm.flush_turn();
    }

    /// Child threads inherit history *from the store*, so a spawn point
    /// must not extend past inputs that have not been persisted yet.
    #[tokio::test]
    async fn safe_spawn_point_excludes_unvalidated_inputs() {
        let store = InMemoryConversationStore::new();
        let hm = make_history(&store, vec![]).await;
        add_user_input(&hm, "not persisted yet", "msg-1").await;
        assert_eq!(
            hm.safe_spawn_point(),
            0,
            "spawn point must not cover unvalidated (unpersisted) inputs"
        );
    }
}
