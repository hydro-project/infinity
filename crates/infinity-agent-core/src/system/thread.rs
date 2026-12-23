//! [`Thread`]: a handle to one conversation thread, with a step-oriented
//! execution API.

use rap_protocol::ThreadId;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use futures_util::StreamExt;
use infinity_provider_protocol::message::UserContent;
use infinity_provider_protocol::{ToolDefinition, Usage};
use tokio::sync::oneshot;

use crate::event_processor::{self, CompletionAction, CompletionEvent, HistoryManager};
use crate::message::{InputMessage, InputMessageContent, SyntheticKind, TaggedSyntheticKind};
use crate::tools::{Tool, ToolContext};
use crate::traits::{ConversationStore, InputSender, StateStore};
use rap_client::http::HttpClient;

use super::builder::SystemInner;
use super::events::{AgentEvent, ReplaySnapshot, UserChoice};
use super::observer::ThreadObserver;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// The name of the built-in thread-closing tool. An unanswered call to it
/// never receives a result (the thread is closed), so it does not count as
/// "waiting for a tool result".
const CLOSE_THREAD_TOOL: &str = "close_thread";

/// The result of one step (see [`AgentSystem::step`](super::AgentSystem::step)).
#[derive(Debug)]
pub enum StepOutcome {
    /// No input was actionable — no completion ran. (Deferred, duplicate, or
    /// out-of-band inputs such as OAuth challenges land here.)
    Skipped,
    /// A completion round ran (it may have dispatched a tool call, which will
    /// deliver its result as a later input).
    Completed {
        /// Token usage reported by the provider, if any.
        usage: Option<Usage>,
        /// The context window of the model that ran the round (`0` when
        /// unknown). Useful for compaction thresholds.
        context_window: usize,
    },
}

/// What a thread's unanswered tool call allows to happen while its result is
/// on its way (see `Thread::pending_call`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingCallKind {
    /// Waiting, not working (the sleep tools): any input may be processed
    /// and interrupts the call freely.
    Passive,
    /// In-flight work (a RAP tool): deferrable synthetic events are held back
    /// so they do not settle the call as interrupted; user text interrupts
    /// it deliberately.
    Active,
    /// Work whose result is produced locally and promptly and must reach
    /// history (`spawn_thread`): every other input is held back until the
    /// result arrives. See [`Tool::is_uninterruptible`].
    Uninterruptible,
}

/// Whether this input is a plain user text message (as opposed to a tool
/// result or synthetic event). User text deliberately interrupts pending
/// work.
pub fn is_user_text_input(msg: &InputMessage) -> bool {
    msg.synthetic.is_none()
        && matches!(
            &msg.content,
            InputMessageContent::User(UserContent::Text(_))
        )
}

/// Whether `msg` is the (non-synthetic) tool result answering `call_id`.
pub fn is_tool_result_for(msg: &InputMessage, call_id: &str) -> bool {
    msg.synthetic.is_none()
        && matches!(
            &msg.content,
            InputMessageContent::User(UserContent::ToolResult(r)) if r.id == call_id
        )
}

/// Whether this input is a synthetic event that can be deferred while the
/// thread waits on a pending tool call (subscription events, thread reports,
/// parent messages).
pub fn is_deferrable_synthetic_event(msg: &InputMessage) -> bool {
    msg.synthetic.as_ref().is_some_and(|s| {
        matches!(
            s,
            SyntheticKind::Tagged(
                TaggedSyntheticKind::SubscriptionEvent { .. }
                    | TaggedSyntheticKind::ThreadReport { .. }
                    | TaggedSyntheticKind::ParentMessage { .. }
            ) | SyntheticKind::SubscriptionEvent(_)
        )
    })
}

/// A thread's resolved configuration: [`ThreadConfig`] tools plus the
/// built-in thread/subscription tools.
struct ResolvedConfig<M: InputSender, H: HttpClient> {
    tools: Vec<Rc<dyn Tool<M>>>,
    extra_system_prompt: Option<String>,
    rap_notifier: Option<rap_client::notifier::RapNotifier<H>>,
}

/// A handle to one conversation thread of an [`AgentSystem`](super::AgentSystem).
///
/// A `Thread` owns the thread's in-memory [`HistoryManager`] and executes
/// **steps**: one step prepares a batch of input messages, runs at most one
/// completion round, commits the results durably, and dispatches at most one
/// asynchronous tool call. Between steps the thread holds no in-flight work,
/// which is what lets serverless embeddings drop it entirely (a later slice
/// reloads it from the stores) and resident embeddings park it on a channel.
///
/// The thread's configuration (tools, prompt, notifier) is resolved lazily
/// on the first step rather than at load, so loading a thread for replay or
/// subscription does not touch (or boot) its tool servers.
pub struct Thread<C: ConversationStore, S: StateStore, M: InputSender, H: HttpClient> {
    inner: Rc<SystemInner<C, S, M, H>>,
    history: HistoryManager<C, S>,
    /// Lazily resolved per-thread configuration (see
    /// [`resolved_config`](Self::resolved_config)).
    config: RefCell<Option<Rc<ResolvedConfig<M, H>>>>,
    /// In-progress (uncommitted) reasoning text, for replay snapshots.
    current_thinking: RefCell<Option<String>>,
    /// Whether a completion round is currently streaming.
    in_flight: Cell<bool>,
    /// The id of the uninterruptible tool call this `Thread` dispatched and
    /// is still waiting on, if any. The uninterruptible guarantee holds only
    /// for a call whose dispatch is live in this process: a call found
    /// pending when the thread is loaded may have lost its result with the
    /// previous process (nothing replays inputs yet), so it is treated as an
    /// ordinary active call — user text settles it — rather than holding
    /// every input forever. A recovery that replays the pending-input
    /// journal must set this at load when the journal holds the call's
    /// result (see the pending-inputs notes on
    /// [`ConversationStore`](crate::traits::ConversationStore)).
    live_uninterruptible_call: RefCell<Option<String>>,
    /// Pending choices loaded from and kept in sync with this thread's state entry.
    pending_choices: RefCell<Vec<UserChoice>>,
}

impl<C, S, M, H> Thread<C, S, M, H>
where
    C: ConversationStore + 'static,
    S: StateStore + 'static,
    M: InputSender + 'static,
    H: HttpClient + 'static,
{
    pub(crate) async fn load(
        inner: Rc<SystemInner<C, S, M, H>>,
        thread_id: ThreadId,
    ) -> Result<Self, BoxError> {
        let history = HistoryManager::new_with_history(
            inner.conversation_store.clone(),
            inner.state_store.clone(),
            thread_id,
        )
        .await?;
        let pending_choices = inner
            .state_store
            .get_pending_user_choices(&history.thread_id)
            .await?;
        Ok(Self {
            inner,
            history,
            config: RefCell::new(None),
            current_thinking: RefCell::new(None),
            in_flight: Cell::new(false),
            live_uninterruptible_call: RefCell::new(None),
            pending_choices: RefCell::new(pending_choices),
        })
    }

    /// Resolve (once) this thread's configuration and append the built-in
    /// tools to it.
    async fn resolved_config(&self) -> Result<Rc<ResolvedConfig<M, H>>, BoxError> {
        if let Some(config) = self.config.borrow().clone() {
            return Ok(config);
        }
        let config = self.inner.config.resolve(&self.history.thread_id).await?;
        let mut tools = config.tools;
        if self.inner.builtin_tools {
            tools.push(Rc::new(crate::tools::thread::SpawnThreadTool {
                conversation_store: self.inner.conversation_store.clone(),
            }));
            tools.push(Rc::new(crate::tools::thread::ReportToParentTool {
                conversation_store: self.inner.conversation_store.clone(),
            }));
            tools.push(Rc::new(crate::tools::thread::CloseThreadTool {
                conversation_store: self.inner.conversation_store.clone(),
                rap_notifier: config.rap_notifier.clone(),
            }));
            tools.push(Rc::new(crate::tools::thread::SendMessageToChildTool {
                conversation_store: self.inner.conversation_store.clone(),
            }));
            tools.push(Rc::new(
                crate::tools::cancel_subscription::CancelSubscriptionTool {
                    state_store: self.inner.state_store.clone(),
                    rap_notifier: config.rap_notifier.clone(),
                },
            ));
            tools.push(Rc::new(crate::tools::sleep::SleepUntilEventOrInputTool));
        }
        if self.inner.tokio_sleep_tools {
            tools.push(Rc::new(crate::tools::sleep::TokioSleepTool));
            tools.push(Rc::new(crate::tools::sleep::TokioSleepUntilTool));
        }
        let resolved = Rc::new(ResolvedConfig {
            tools,
            extra_system_prompt: config.extra_system_prompt,
            rap_notifier: config.rap_notifier,
        });
        *self.config.borrow_mut() = Some(resolved.clone());
        Ok(resolved)
    }

    /// Queue inputs the thread has received (see
    /// [`HistoryManager::enqueue_inputs`]). They are folded by a later
    /// [`take_batch`](Self::take_batch) + [`step`](Self::step).
    pub async fn enqueue_inputs(&self, inputs: Vec<(InputMessage, String)>) {
        self.history.enqueue_inputs(inputs).await;
    }

    /// Whether the thread has queued inputs it has not folded yet (whether
    /// or not they are processable right now).
    pub fn has_queued_inputs(&self) -> bool {
        self.history.has_queued()
    }

    /// Drop everything queued (and its journal entries). Used when the
    /// queue cannot be processed at all, e.g. the thread's configuration
    /// cannot be resolved, so the inputs are not retried forever.
    pub async fn discard_queued_inputs(&self) {
        for (_, id) in self.history.queued() {
            self.history.discard_input(&id).await;
        }
    }

    /// A live view of the thread for bringing a new subscriber up to date:
    /// committed history plus the in-flight turn, the in-progress reasoning
    /// text, and whether a completion is currently streaming.
    pub fn replay_snapshot(&self) -> ReplaySnapshot {
        ReplaySnapshot {
            history: self.history.current_turn_view(),
            current_thinking: self.current_thinking.borrow().clone(),
            in_progress: self.in_flight.get(),
            pending_choices: self.pending_choices.borrow().clone(),
        }
    }

    /// If the last history entry is an unanswered tool call, its
    /// `(tool_call_id, tool_name)`.
    pub fn pending_tool_call(&self) -> Option<(String, String)> {
        self.history.history.borrow().last().and_then(|msg| {
            if let crate::message::InfinityMessage::ToolCall { call, .. } = msg {
                Some((call.id.clone(), call.function.name.clone()))
            } else {
                None
            }
        })
    }

    /// The unanswered tool call at the history tail, if any, classified by
    /// what its tool allows to happen while the result is on its way (see
    /// [`PendingCallKind`]). A call to a tool not in the thread's resolved
    /// configuration — or any call before the configuration is resolved — is
    /// conservatively [`Active`](PendingCallKind::Active); so is an
    /// uninterruptible call this `Thread` did not dispatch itself (see
    /// `live_uninterruptible_call`).
    pub fn pending_call(&self) -> Option<(String, PendingCallKind)> {
        let (id, name) = self.pending_tool_call()?;
        let kind = self
            .config
            .borrow()
            .as_ref()
            .and_then(|config| config.tools.iter().find(|t| t.name() == name))
            .map_or(PendingCallKind::Active, |tool| {
                if tool.is_uninterruptible()
                    && self.live_uninterruptible_call.borrow().as_deref() == Some(id.as_str())
                {
                    PendingCallKind::Uninterruptible
                } else if tool.is_passive() {
                    PendingCallKind::Passive
                } else {
                    PendingCallKind::Active
                }
            });
        Some((id, kind))
    }

    /// Whether the thread must stay resident: the result of an unanswered
    /// tool call (other than `close_thread`, whose result never arrives) is
    /// still on its way. Active subscriptions do not keep a thread resident;
    /// their events wake it through the router when they arrive.
    ///
    /// Synchronous so a driver can make its exit decision atomically with
    /// respect to the router on the shared `LocalSet`.
    pub fn awaiting_tool_result(&self) -> bool {
        self.pending_tool_call()
            .is_some_and(|(_, name)| name != CLOSE_THREAD_TOOL)
    }

    /// Whether `msg` is a compaction thread's close report. It is applied as
    /// a compaction rather than shown to the model (see `prepare_input`), so
    /// it is never deferred behind a pending tool call — later inputs must
    /// see the compacted view.
    pub(crate) async fn is_compaction_report(&self, msg: &InputMessage) -> Result<bool, BoxError> {
        let Some(SyntheticKind::Tagged(TaggedSyntheticKind::ThreadReport {
            child_thread_id,
            closed: true,
            ..
        })) = &msg.synthetic
        else {
            return Ok(false);
        };
        self.inner
            .conversation_store
            .is_compaction_thread(child_thread_id)
            .await
            .map_err(|e| Box::new(e) as BoxError)
    }

    /// Take the queued inputs that can be processed now, leaving the rest
    /// queued (that is what "deferring" an input means —
    /// the queue is the one holding place). Which inputs are processable
    /// depends on the pending tool call (see [`PendingCallKind`]):
    ///
    /// * **None or passive:** everything.
    /// * **Active:** everything except deferrable synthetic events, which
    ///   wait so they do not settle the running call as interrupted — unless
    ///   the queue settles the call (via its actual result or an
    ///   interrupting user message), in which case they follow the rest.
    /// * **Uninterruptible:** nothing until the call's own result is
    ///   queued; then the result first and everything else after it, so
    ///   user text typed while the call was in flight becomes the next turn
    ///   rather than an interruption.
    ///
    /// A compaction report is always processable: it changes the view and
    /// never interrupts anything. A store that does not journal pending
    /// inputs ([`ConversationStore::journals_pending_inputs`]) has nowhere
    /// to hold a deferred input, so everything is processable and the
    /// interruption is accepted — the step-mode behaviour until events are
    /// journaled durably on that platform.
    ///
    /// A **stop** (an [`InterruptRecursively`](TaggedSyntheticKind::InterruptRecursively))
    /// in the processable set discards everything else queued — before or
    /// after it, processable or not — except the pending call's own result
    /// (it arrived before the stop and answers the call) and user text
    /// queued *after* the stop (the user resuming the thread). The
    /// discarded inputs leave the journal too.
    pub async fn take_batch(&self) -> Result<Vec<(InputMessage, String)>, BoxError> {
        let queued = self.history.queued();
        if queued.is_empty() {
            return Ok(Vec::new());
        }
        // Processability depends on the pending tool's kind, so resolve the
        // thread's configuration if it hasn't been yet (only now that there
        // is something to process: resolving it has side effects, such as
        // booting the thread's tool servers).
        self.resolved_config().await?;

        let mut processable: Vec<(InputMessage, String)> = Vec::new();
        let pending = if self.inner.conversation_store.journals_pending_inputs() {
            self.pending_call()
        } else {
            None
        };
        match pending {
            Some((_, PendingCallKind::Passive)) | None => processable = queued,
            Some((pending_call_id, PendingCallKind::Active)) => {
                let settles_pending = queued.iter().any(|(msg, _)| {
                    is_user_text_input(msg) || is_tool_result_for(msg, &pending_call_id)
                });
                let mut deferrable = Vec::new();
                for (msg, id) in queued {
                    if is_deferrable_synthetic_event(&msg)
                        && !self.is_compaction_report(&msg).await?
                    {
                        deferrable.push((msg, id));
                    } else {
                        processable.push((msg, id));
                    }
                }
                if settles_pending {
                    // The deferred events follow whatever settles the call,
                    // so they do not settle it as interrupted themselves.
                    processable.extend(deferrable);
                }
            }
            Some((pending_call_id, PendingCallKind::Uninterruptible)) => {
                let has_result = queued
                    .iter()
                    .any(|(msg, _)| is_tool_result_for(msg, &pending_call_id));
                if has_result {
                    // The result first, so nothing else is folded ahead of
                    // it (user text before it would settle the call as
                    // interrupted and make the result stale).
                    let (result, rest): (Vec<_>, Vec<_>) = queued
                        .into_iter()
                        .partition(|(msg, _)| is_tool_result_for(msg, &pending_call_id));
                    processable = result;
                    processable.extend(rest);
                } else {
                    for (msg, id) in queued {
                        if !self.is_compaction_report(&msg).await? {
                            continue;
                        }
                        processable.push((msg, id));
                    }
                }
            }
        }

        // A stop decides what else survives (see the doc comment).
        if let Some(stop) = processable
            .iter()
            .rposition(|(msg, _)| msg.is_interrupt_recursively())
        {
            tracing::info!(thread_id = %self.history.thread_id, "stopping thread and its open children");
            let pending_call_id = self.pending_tool_call().map(|(id, _)| id);
            let (kept, dropped): (Vec<_>, Vec<_>) =
                processable
                    .into_iter()
                    .enumerate()
                    .partition(|(i, (msg, _))| {
                        *i == stop
                            || (*i > stop && is_user_text_input(msg))
                            || (*i < stop
                                && pending_call_id
                                    .as_deref()
                                    .is_some_and(|id| is_tool_result_for(msg, id)))
                    });
            processable = kept.into_iter().map(|(_, input)| input).collect();
            // Everything else still queued (unprocessable inputs included)
            // goes too.
            let kept_ids: Vec<&str> = processable.iter().map(|(_, id)| id.as_str()).collect();
            let mut dropped: Vec<(InputMessage, String)> =
                dropped.into_iter().map(|(_, input)| input).collect();
            let dropped_ids: Vec<String> = dropped.iter().map(|(_, id)| id.clone()).collect();
            dropped.extend(
                self.history.queued().into_iter().filter(|(_, id)| {
                    !kept_ids.contains(&id.as_str()) && !dropped_ids.contains(id)
                }),
            );
            if !dropped.is_empty() {
                tracing::info!(
                    thread_id = %self.history.thread_id,
                    "dropping {} queued input(s) on stop",
                    dropped.len()
                );
            }
            for (_, id) in &dropped {
                self.history.discard_input(id).await;
            }
        }

        let ids: Vec<String> = processable.iter().map(|(_, id)| id.clone()).collect();
        Ok(self.history.take_queued(&ids))
    }

    /// Prepare a single input message into history, emitting the
    /// corresponding events. Returns `true` when the input is actionable
    /// (a completion should run). Errors from the observer's durability
    /// hooks fail the step; errors from input preparation itself are
    /// surfaced as [`AgentEvent::Info`].
    async fn prepare_one<O: ThreadObserver>(
        &self,
        input_msg: InputMessage,
        message_id: String,
        observer: &O,
    ) -> Result<bool, BoxError> {
        let thread_id = self.history.thread_id.clone();
        let prepare_result = event_processor::prepare_input(
            input_msg.clone(),
            message_id.clone(),
            &self.history,
            &self.inner.conversation_store,
            &self.inner.sender,
        )
        .await;

        // Only a `Ready` input becomes a history entry (committed, with its
        // dedup id, once the model validates it). Anything else was consumed
        // here — applied as a compaction, surfaced as a challenge, ignored —
        // and will never be committed, so it leaves the journal now. (An
        // interrupt marker is folded *and* reported `Handled`; discarding
        // its journal entry is harmless, the marker is committed on its own
        // when it settles a call, and otherwise lives only in memory.)
        if !matches!(prepare_result, Ok(event_processor::PrepareResult::Ready)) {
            self.history.discard_input(&message_id).await;
        }

        match prepare_result {
            Ok(event_processor::PrepareResult::Handled) => Ok(false),
            Ok(event_processor::PrepareResult::CompactionApplied) => {
                observer.on_event(&thread_id, &AgentEvent::CompactionApplied);
                Ok(false)
            }
            Ok(event_processor::PrepareResult::OAuthRequired { auth_url }) => {
                observer.on_event(&thread_id, &AgentEvent::OAuthRequired { auth_url });
                Ok(false)
            }
            Ok(event_processor::PrepareResult::UserChoiceRequired {
                id,
                prompt,
                choices,
                default,
                response_url,
            }) => {
                let choice = UserChoice {
                    id,
                    prompt,
                    choices,
                    default,
                    response_url,
                };
                self.inner
                    .state_store
                    .add_pending_user_choice(&thread_id, choice.clone())
                    .await?;
                {
                    let mut pending = self.pending_choices.borrow_mut();
                    if let Some(existing) = pending.iter_mut().find(|c| c.id == choice.id) {
                        *existing = choice.clone();
                    } else {
                        pending.push(choice.clone());
                    }
                }
                observer.on_event(&thread_id, &AgentEvent::UserChoiceRequired { choice });
                Ok(false)
            }
            Err(e) => {
                observer.on_event(
                    &thread_id,
                    &AgentEvent::Info {
                        text: format!("Error: {}", e),
                    },
                );
                Ok(false)
            }
            Ok(event_processor::PrepareResult::Ready) => {
                self.emit_input_echo(&input_msg, observer, &thread_id);
                if let InputMessageContent::User(UserContent::ToolResult(result)) =
                    &input_msg.content
                    && self
                        .pending_choices
                        .borrow()
                        .iter()
                        .any(|choice| choice.id.as_str() == result.id)
                {
                    self.inner
                        .state_store
                        .remove_pending_user_choice(
                            &thread_id,
                            rap_protocol::ChoiceId::from_ref(&result.id),
                        )
                        .await?;
                    self.pending_choices
                        .borrow_mut()
                        .retain(|choice| choice.id.as_str() != result.id);
                    observer.on_event(
                        &thread_id,
                        &AgentEvent::UserChoiceDismissed {
                            choice_id: rap_protocol::ChoiceId::from(result.id.clone()),
                        },
                    );
                }
                Ok(true)
            }
        }
    }

    /// Emit the event describing an accepted input: a subscription event or
    /// thread report, an incoming tool result, or user text. The event itself
    /// is computed by the shared [`event_processor::input_event`].
    fn emit_input_echo<O: ThreadObserver>(
        &self,
        input_msg: &InputMessage,
        observer: &O,
        thread_id: &ThreadId<str>,
    ) {
        if let Some(event) = event_processor::input_event(&self.history, input_msg) {
            observer.on_event(thread_id, &event);
        }
    }

    /// Execute one step over a batch taken from the queue with
    /// [`take_batch`](Self::take_batch): prepare `inputs` into history, run
    /// at most one completion round, commit durably, and dispatch at most
    /// one tool call.
    ///
    /// Events are delivered to `observer` synchronously as they occur; the
    /// turn is synced to the conversation store before the tool call (if
    /// any) is dispatched.
    ///
    /// `cancel` aborts the completion stream early (user interruption). The
    /// cancelled step still flushes and commits whatever streamed before the
    /// cancellation. **Note:** dropping the paired sender counts as
    /// cancellation, so callers that don't intend to cancel must keep the
    /// sender alive for the duration of the step.
    pub async fn step<O: ThreadObserver>(
        &self,
        inputs: Vec<(InputMessage, String)>,
        observer: &O,
        cancel: oneshot::Receiver<()>,
    ) -> Result<StepOutcome, BoxError> {
        let thread_id = self.history.thread_id.clone();
        // Resolve the thread's configuration before anything observable
        // happens (interruption notifications below already need the
        // notifier; a completion needs the tools).
        let config = self.resolved_config().await?;
        // Before any input is folded, so a first record is a plain
        // known-safe append (see `ensure_system_prompt`).
        self.history
            .ensure_system_prompt(event_processor::configured_system_prompt(
                config.extra_system_prompt.as_deref(),
            ));

        // A stop that no user text follows ends the step after the prepare
        // phase: whatever was folded ahead of it (an uninterruptible call's
        // result, say) is in history, but no completion runs on it.
        let resumes = match inputs
            .iter()
            .rposition(|(msg, _)| msg.is_interrupt_recursively())
        {
            Some(stop) => inputs[stop + 1..]
                .iter()
                .any(|(msg, _)| is_user_text_input(msg)),
            None => true,
        };

        // ── Prepare phase: fold each input into history ──
        let mut any_ready = false;
        for (input_msg, message_id) in inputs {
            if self.prepare_one(input_msg, message_id, observer).await? {
                any_ready = true;
            }
        }

        // ── Commit barrier: everything known-safe after folding the inputs
        // (an interrupt marker settling a tool call, a partial turn flushed
        // by a cancelled step) becomes durable before anything external
        // reacts to it — before tools are cancelled below and before the
        // model is invoked. Unvalidated inputs are untouched by `sync`, so
        // this is always safe to do unconditionally. ──
        self.history.sync().await?;

        // Best-effort: notify RAP tool servers about interrupted tool calls.
        // Dismissing the associated pending user choices is a durable state
        // transition: it is awaited before the step continues, so the agent
        // cannot proceed past an interruption whose dismissal has not been
        // persisted.
        let interrupted = self.history.take_interrupted_tool_calls();
        if !interrupted.is_empty() {
            if let Some(notifier) = config.rap_notifier.as_ref() {
                for call_id in &interrupted {
                    notifier.notify_tool_cancelled(&thread_id, call_id).await;
                }
            }
            for call_id in interrupted {
                self.inner
                    .state_store
                    .remove_pending_user_choice(&thread_id, &call_id)
                    .await?;
                self.pending_choices
                    .borrow_mut()
                    .retain(|choice| choice.id != call_id);
                observer.on_event(
                    &thread_id,
                    &AgentEvent::UserChoiceDismissed { choice_id: call_id },
                );
            }
        }

        if !any_ready || !resumes {
            // Fresh inputs stay unvalidated — and unpersisted — until a
            // completion produces model output for them. After a stop that
            // is where they stay: a resident driver idles out and they are
            // gone with it, so a stopped thread resumes from its committed
            // history. (Journaling inputs durably at enqueue will let a
            // resume replay them instead.)
            return Ok(StepOutcome::Skipped);
        }

        // ── Completion phase ──
        let model = self.inner.model.resolve(&thread_id).await?;

        let tool_defs: Vec<ToolDefinition> = config
            .tools
            .iter()
            .map(|t| ToolDefinition {
                name: t.name().to_owned(),
                description: t.description().to_owned(),
                parameters: t.parameters(),
            })
            .collect();
        let tool_registry: HashMap<String, &dyn Tool<M>> = config
            .tools
            .iter()
            .map(|t| (t.name().to_owned(), t.as_ref()))
            .collect();

        let user_id = self
            .history
            .get_metadata()
            .and_then(|m| m.get("user_id").and_then(|v| v.as_str()).map(String::from));

        observer.on_event(&thread_id, &AgentEvent::CompletionStarted);
        self.in_flight.set(true);

        let mut action = None;
        let mut usage: Option<Usage> = None;
        {
            let mut stream = std::pin::pin!(event_processor::run_completion(
                model.provider.as_ref(),
                &model.model_id,
                model.supports_image_input,
                &self.history,
                &tool_defs,
                &tool_registry,
                cancel,
            ));

            while let Some(ev) = stream.next().await {
                match ev {
                    Ok(event) => self.handle_completion_event(
                        event,
                        observer,
                        &thread_id,
                        &mut action,
                        &mut usage,
                    ),
                    Err(e) => {
                        observer.on_event(
                            &thread_id,
                            &AgentEvent::Info {
                                text: format!("Error: {}", e),
                            },
                        );
                        break;
                    }
                }
            }
        }
        self.in_flight.set(false);
        *self.current_thinking.borrow_mut() = None;

        // ── Commit phase: the turn becomes durable before anything external
        // can react to it. ──
        self.history.sync().await?;
        observer.on_event(&thread_id, &AgentEvent::CompletionFinished { usage });

        // ── Dispatch phase: fire the tool call (if any) after the commit
        // barrier, so the call is durable in history before its result can
        // possibly arrive. A failed dispatch enqueues an error tool result
        // so the agent recovers instead of waiting forever. ──
        if let Some(action) = action {
            // Remember an uninterruptible dispatch for as long as this
            // `Thread` lives (see `live_uninterruptible_call`).
            *self.live_uninterruptible_call.borrow_mut() = match &action {
                CompletionAction::ExecuteToolCall {
                    tool_name,
                    tool_call_id,
                    ..
                } if tool_registry
                    .get(tool_name)
                    .is_some_and(|t| t.is_uninterruptible()) =>
                {
                    Some(tool_call_id.as_str().to_owned())
                }
                _ => None,
            };
            let tool_context = ToolContext {
                message_sender: self.inner.sender.clone(),
                group_id: thread_id.clone(),
                callback_url: self.inner.callback_url.clone(),
                user_id,
                thread_stack: self.history.get_thread_stack(),
                // The call being dispatched is the (unanswered, committed)
                // history tail, so the safe spawn point cuts right before
                // it: `spawn_thread` spawns the child there and seeds the
                // child's own store with a copy of the call.
                safe_spawn_point: Some(self.history.safe_spawn_point()),
                system_prompt: self.history.system_prompt(),
            };
            if let Err(e) = event_processor::execute_action_with_error_result(
                action,
                &tool_registry,
                &tool_context,
            )
            .await
            {
                observer.on_event(
                    &thread_id,
                    &AgentEvent::Info {
                        text: format!("Error: {}", e),
                    },
                );
            }
        }

        Ok(StepOutcome::Completed {
            usage,
            context_window: model.context_window,
        })
    }

    fn handle_completion_event(
        &self,
        event: CompletionEvent,
        observer: &impl ThreadObserver,
        thread_id: &ThreadId<str>,
        action: &mut Option<CompletionAction>,
        usage: &mut Option<Usage>,
    ) {
        match event {
            CompletionEvent::Info(text) => {
                observer.on_event(thread_id, &AgentEvent::Info { text });
            }
            CompletionEvent::TextChunk(text) => {
                *self.current_thinking.borrow_mut() = None;
                observer.on_event(thread_id, &AgentEvent::TextChunk { text });
            }
            CompletionEvent::ThinkingStart => {
                *self.current_thinking.borrow_mut() = None;
                observer.on_event(thread_id, &AgentEvent::ThinkingStarted);
            }
            CompletionEvent::ThinkingEnd => {
                *self.current_thinking.borrow_mut() = None;
                observer.on_event(thread_id, &AgentEvent::ThinkingEnded);
            }
            CompletionEvent::ThinkingChunk(text) => {
                self.current_thinking
                    .borrow_mut()
                    .get_or_insert_default()
                    .push_str(&text);
                observer.on_event(thread_id, &AgentEvent::ThinkingChunk { text });
            }
            CompletionEvent::Action(CompletionAction::Done(r)) => {
                *self.current_thinking.borrow_mut() = None;
                if let Some(u) = r.usage {
                    *usage = Some(u);
                }
            }
            CompletionEvent::Action(a) => {
                if let CompletionAction::ExecuteToolCall {
                    ref tool_name,
                    ref tool_args,
                    ref display_as,
                    ..
                } = a
                {
                    *self.current_thinking.borrow_mut() = None;
                    observer.on_event(
                        thread_id,
                        &AgentEvent::ToolCall {
                            name: tool_name.clone(),
                            args: tool_args.clone(),
                            display_as: display_as.clone(),
                        },
                    );
                }
                assert!(action.is_none(), "bug: multiple terminal actions");
                *action = Some(a);
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use crate::system::test_support::*;

    /// A tool call whose dispatch fails must feed an error result back to the
    /// agent (as a new input through the loopback queue) instead of leaving the
    /// thread waiting forever on a result that will never come.
    #[tokio::test(flavor = "current_thread")]
    async fn failed_tool_dispatch_returns_error_result_to_agent() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (mut running, mut rx, mut ctrl, _conv) =
                    start_system(vec![Box::new(FailingTool)], None);
                running
                    .send_user_text(rap_protocol::ThreadId::from_ref("t1"), "use tool")
                    .await;
                let _req = ctrl.next_request().await;
                ctrl.send_tool_call("call-1", "failing_tool", serde_json::json!({}));
                ctrl.finish();

                // The dispatch failure enqueues a fallback error result, which
                // wakes the thread for a second completion round.
                let req2 = ctrl.next_request().await;
                assert!(
                    tool_result_texts(&req2)
                        .iter()
                        .any(|t| t.contains("Error: Tool call failed")),
                    "second round should see the fallback error tool result"
                );
                ctrl.send_text("recovered");
                ctrl.finish();

                collect_until_finished(&mut rx).await; // round 1
                let texts = collect_until_finished(&mut rx).await; // round 2
                assert_eq!(texts, vec!["recovered"]);
                wait_idle(&mut running).await;
            })
            .await;
    }
}
