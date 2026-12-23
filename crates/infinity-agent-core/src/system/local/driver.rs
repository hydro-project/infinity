//! The per-thread driver loop used by local (resident) agent systems.
//!
//! One driver owns one thread: it batches inputs from the thread's
//! channel, runs [`Thread::step`]s, interrupts an in-flight completion when
//! user text arrives, stops the thread (and, through it, its subtree) on a
//! recursive interrupt, defers synthetic events while a tool call is pending,
//! triggers auto-compaction, and idles out when there is nothing left to
//! wait for. The [router](super::router) respawns a driver when new input
//! arrives for an idle thread.

use rap_protocol::ThreadId;
use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use tokio::sync::{mpsc, oneshot};

use crate::message::{InputMessage, InputMessageContent, SyntheticKind, TaggedSyntheticKind};
use crate::traits::{ConversationStore, StateStore};
use infinity_provider_protocol::message::UserContent;
use rap_client::http::HttpClient;

use super::sender::ChannelSender;
use crate::system::builder::SystemInner;
use crate::system::events::AgentEvent;
use crate::system::observer::ThreadObserver;
use crate::system::thread::{StepOutcome, Thread, is_user_text_input};

type BoxError = Box<dyn std::error::Error + Send + Sync>;

type StepFuture<'a> = Pin<Box<dyn Future<Output = Result<StepOutcome, BoxError>> + 'a>>;

/// An in-flight step paired with its cancellation handle. Keeping the two in
/// one value makes it impossible for them to desynchronize: interrupting the
/// step consumes both, and dropping the pair (e.g. on driver teardown) drops
/// the sender, which the step observes as a cancellation.
struct InFlightStep<'a> {
    fut: StepFuture<'a>,
    cancel_tx: oneshot::Sender<()>,
}

impl InFlightStep<'_> {
    /// Interrupt the step and wait for it to wind down. The cancellation
    /// path flushes whatever streamed so far to the store before returning,
    /// so no partial turn is lost. Inputs the model produced no output for
    /// stay in memory (unpersisted) and are re-sent on the next round.
    async fn cancel(self) -> Result<StepOutcome, BoxError> {
        let _ = self.cancel_tx.send(());
        self.fut.await
    }
}

/// Set of thread IDs with a live driver.
pub type ActiveThreads = Arc<Mutex<HashSet<ThreadId>>>;

/// A transition in one thread driver's liveness.
///
/// For one driver, [`ThreadLifecycleState::Live`] is always reported before
/// its matching [`ThreadLifecycleState::Idle`]. Because drivers respawn on
/// demand, one thread can report many live/idle pairs over its lifetime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadLifecycleEvent {
    /// The thread whose driver changed state.
    pub thread_id: ThreadId,
    /// The driver's new lifecycle state.
    pub state: ThreadLifecycleState,
}

/// One thread driver's current liveness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadLifecycleState {
    /// The driver spawned and is processing input or waiting on in-flight work.
    Live,
    /// The driver exited because no work is queued or expected. Active
    /// subscriptions may still respawn it when an event arrives.
    Idle,
}

pub(crate) async fn drive_thread<C, S, H, O>(
    inner: Rc<SystemInner<C, S, ChannelSender, H>>,
    thread_id: ThreadId,
    mut rx: mpsc::UnboundedReceiver<(InputMessage, String)>,
    mut subscribe_rx: mpsc::UnboundedReceiver<(O::SubscribeRequest, oneshot::Sender<()>)>,
    observer: O,
    active_threads: ActiveThreads,
    lifecycle_tx: mpsc::UnboundedSender<ThreadLifecycleEvent>,
) where
    C: ConversationStore + 'static,
    S: StateStore + 'static,
    H: HttpClient + 'static,
    O: ThreadObserver + 'static,
{
    active_threads
        .lock()
        .expect("bug: mutex poisoned")
        .insert(thread_id.to_owned());
    // Report liveness transitions at the same two points where
    // `active_threads` changes, so the channel and the set can never
    // disagree about a driver's state.
    let _ = lifecycle_tx.send(ThreadLifecycleEvent {
        thread_id: thread_id.clone(),
        state: ThreadLifecycleState::Live,
    });
    let _guard = DriverGuard {
        thread_id: thread_id.clone(),
        active_threads,
        lifecycle_tx,
    };

    let thread = match Thread::load(inner, thread_id.clone()).await {
        Ok(t) => t,
        Err(e) => {
            observer.on_event(
                &thread_id,
                &AgentEvent::Info {
                    text: format!("Error: {e}"),
                },
            );
            return;
        }
    };

    let mut compaction_triggered = false;
    let mut total_tokens: u64 = 0;
    // Set when subscribe_rx is closed, so selects stop polling it (a closed
    // channel is always ready and would otherwise spin).
    let mut subscribe_closed = false;

    let mut in_flight: Option<InFlightStep<'_>> = None;

    // The thread owns every input it holds (see `Thread::enqueue_inputs`
    // and `Thread::take_batch`); this loop only moves inputs from the
    // channel into the thread's queue and asks for the next processable
    // batch, so there is no driver-side copy of the queue to drift.
    loop {
        if let Some(flight) = in_flight.as_mut() {
            tokio::select! {
                biased;

                // Inputs are polled before the step so that an interrupt
                // (user text, or a stop) takes effect before any further
                // model output is consumed — in particular before a tool
                // call the stream may carry next (such as spawning a child)
                // is dispatched. A step that has already completed is simply
                // observed one iteration later.
                first = rx.recv() => {
                    let Some(first) = first else {
                        // Input channel closed — the system is shutting down.
                        // Interrupt the in-flight step and wait for it to wind
                        // down so pending history items are synced to the
                        // store.
                        let _ = in_flight
                            .take()
                            .expect("bug: in-flight step missing during shutdown")
                            .cancel()
                            .await;
                        return;
                    };
                    let mut batch = vec![first];
                    while let Ok(item) = rx.try_recv() {
                        batch.push(item);
                    }

                    let has_user_text = batch.iter().any(|(msg, _)| is_user_text_input(msg));
                    let has_stop = batch.iter().any(|(msg, _)| msg.is_interrupt_recursively());
                    if has_user_text && !has_stop {
                        // The marker records the interruption and settles a
                        // trailing tool call (see `render_history`); it goes
                        // ahead of the text that caused it. (A stop folds its
                        // own marker.)
                        let marker_id = format!(
                            "{}-interrupt",
                            batch
                                .iter()
                                .find(|(msg, _)| is_user_text_input(msg))
                                .expect("bug: user text just found")
                                .1
                        );
                        batch.insert(0, (InputMessage::interrupt(thread_id.to_owned()), marker_id));
                    }
                    // Taken off the channel while a completion may run for a
                    // long time: into the thread's queue (and the journal)
                    // before anything else.
                    thread.enqueue_inputs(batch).await;

                    if has_user_text || has_stop {
                        // User text and stops interrupt the in-flight completion.
                        let res = in_flight
                            .take()
                            .expect("bug: in-flight step missing during interrupt")
                            .cancel()
                            .await;
                        handle_step_result(
                            res,
                            &observer,
                            &thread,
                            &thread_id,
                            &mut total_tokens,
                            &mut compaction_triggered,
                        )
                        .await;
                        // Fall through: take the next batch below.
                    } else {
                        continue;
                    }
                },
                res = &mut flight.fut => {
                    in_flight = None;
                    handle_step_result(
                        res,
                        &observer,
                        &thread,
                        &thread_id,
                        &mut total_tokens,
                        &mut compaction_triggered,
                    )
                    .await;
                    continue;
                },
                req = subscribe_rx.recv(), if !subscribe_closed => {
                    match req {
                        Some((req, ack)) => {
                            observer.on_subscribe(&thread_id, req, thread.replay_snapshot());
                            let _ = ack.send(());
                        }
                        None => subscribe_closed = true,
                    }
                    continue;
                }
            }
        } else {
            let mut batch: Vec<(InputMessage, String)> = Vec::new();
            while let Ok(item) = rx.try_recv() {
                batch.push(item);
            }
            thread.enqueue_inputs(batch).await;
        }

        // Reset the compaction trigger (and the stale token count) once a
        // compaction round-trips — its thread's close report, which this
        // step applies: the next completion reports fresh usage.
        let batch = match thread.take_batch().await {
            Ok(batch) => batch,
            Err(e) => {
                observer.on_event(
                    &thread_id,
                    &AgentEvent::Info {
                        text: format!("Error: {e}"),
                    },
                );
                // The queue cannot be processed (the thread's configuration
                // did not resolve); dropping it rather than retrying it on
                // every pass.
                thread.discard_queued_inputs().await;
                continue;
            }
        };
        for (msg, _) in &batch {
            match thread.is_compaction_report(msg).await {
                Ok(true) => {
                    compaction_triggered = false;
                    total_tokens = 0;
                }
                Ok(false) => {}
                Err(e) => tracing::warn!(
                    %thread_id,
                    "could not check for a compaction report: {e}"
                ),
            }
        }
        if batch.is_empty() {
            // Nothing processable right now: the queue is empty, or
            // everything in it waits on a pending tool call. Wait for more
            // input, or go idle.
            let mut batch: Vec<(InputMessage, String)> = Vec::new();
            match check_before_idle(
                &mut batch,
                &mut rx,
                &mut subscribe_rx,
                &observer,
                &thread,
                &thread_id,
            ) {
                IdleDecision::Continue => {
                    // Input arrived after the drain but before the
                    // synchronous idle check. Keep this driver alive and
                    // process it instead of publishing a transient idle.
                }
                IdleDecision::Exit => {
                    tracing::info!("Thread {} going idle", thread_id);
                    return;
                }
                IdleDecision::AwaitInput => {
                    // Park until something arrives.
                    loop {
                        tokio::select! {
                            biased;
                            msg = rx.recv() => {
                                match msg {
                                    Some(m) => {
                                        batch.push(m);
                                        break;
                                    }
                                    None => return,
                                }
                            }
                            req = subscribe_rx.recv(), if !subscribe_closed => {
                                match req {
                                    Some((req, ack)) => {
                                        observer.on_subscribe(&thread_id, req, thread.replay_snapshot());
                                        let _ = ack.send(());
                                    }
                                    None => subscribe_closed = true,
                                }
                            }
                        }
                    }
                    while let Ok(item) = rx.try_recv() {
                        batch.push(item);
                    }
                }
            }
            thread.enqueue_inputs(batch).await;
            continue;
        }

        let (cancel_tx, cancel_rx) = oneshot::channel::<()>();
        in_flight = Some(InFlightStep {
            fut: Box::pin(thread.step(batch, &observer, cancel_rx)),
            cancel_tx,
        });
    }
}

enum IdleDecision {
    Continue,
    Exit,
    AwaitInput,
}

/// Perform the final idle check without yielding to the router task. Since the
/// router shares this `LocalSet`, an input either appears in `rx` here or is
/// sent after the receivers are dropped, causing the router to spawn a new
/// driver.
fn check_before_idle<C, S, H, O>(
    batch: &mut Vec<(InputMessage, String)>,
    rx: &mut mpsc::UnboundedReceiver<(InputMessage, String)>,
    subscribe_rx: &mut mpsc::UnboundedReceiver<(O::SubscribeRequest, oneshot::Sender<()>)>,
    observer: &O,
    thread: &Thread<C, S, ChannelSender, H>,
    thread_id: &ThreadId<str>,
) -> IdleDecision
where
    C: ConversationStore + 'static,
    S: StateStore + 'static,
    H: HttpClient + 'static,
    O: ThreadObserver,
{
    while let Ok((request, ack)) = subscribe_rx.try_recv() {
        observer.on_subscribe(thread_id, request, thread.replay_snapshot());
        let _ = ack.send(());
    }

    if let Ok(item) = rx.try_recv() {
        batch.push(item);
        while let Ok(item) = rx.try_recv() {
            batch.push(item);
        }
        IdleDecision::Continue
    } else if thread.awaiting_tool_result() || thread.has_queued_inputs() {
        // Inputs still queued are waiting on the pending call's result (see
        // `Thread::take_batch`); the driver stays resident for it.
        IdleDecision::AwaitInput
    } else {
        // Active subscriptions do not keep the driver resident. Their events
        // respawn it; embeddings can keep associated resources alive based on
        // subscription state when they observe this idle transition.
        IdleDecision::Exit
    }
}

async fn handle_step_result<C, S, H>(
    res: Result<StepOutcome, BoxError>,
    observer: &impl ThreadObserver,
    thread: &Thread<C, S, ChannelSender, H>,
    thread_id: &ThreadId<str>,
    total_tokens: &mut u64,
    compaction_triggered: &mut bool,
) where
    C: ConversationStore + 'static,
    S: StateStore + 'static,
    H: HttpClient + 'static,
{
    match res {
        Ok(StepOutcome::Completed {
            usage,
            context_window,
        }) => {
            if let Some(u) = usage {
                // Use total_tokens which includes cached input. When prompt
                // caching is active, `input_tokens` alone undercounts usage.
                *total_tokens = u.total_tokens;
            }
            // Background compaction: trigger when the context is > 75% full.
            if !*compaction_triggered
                && context_window > 0
                && *total_tokens as usize > context_window * 3 / 4
            {
                *compaction_triggered = true;
                tracing::info!(
                    "Auto-compaction for thread {}: {} total tokens > 75% of {} context window",
                    thread_id,
                    total_tokens,
                    context_window
                );
                observer.on_event(
                    thread_id,
                    &AgentEvent::Info {
                        text: "✦ Auto-compaction triggered (context > 75%)".to_owned(),
                    },
                );
                thread
                    .enqueue_inputs(vec![(
                        InputMessage {
                            content: InputMessageContent::User(UserContent::text("")),
                            group_id: thread_id.to_owned(),
                            metadata: None,
                            synthetic: Some(SyntheticKind::Tagged(TaggedSyntheticKind::Compaction)),
                            display_as: None,
                            subscription: false,
                        },
                        uuid::Uuid::new_v4().to_string(),
                    )])
                    .await;
            }
        }
        Ok(StepOutcome::Skipped) => {}
        Err(e) => {
            observer.on_event(
                thread_id,
                &AgentEvent::Info {
                    text: format!("Error: {e}"),
                },
            );
        }
    }
}

struct DriverGuard {
    thread_id: ThreadId,
    active_threads: ActiveThreads,
    lifecycle_tx: mpsc::UnboundedSender<ThreadLifecycleEvent>,
}

impl Drop for DriverGuard {
    fn drop(&mut self) {
        self.active_threads
            .lock()
            .expect("bug: mutex poisoned")
            .remove(&self.thread_id);
        // Notify the embedding that this thread's driver exited, so it can
        // release per-conversation resources once nothing else is live.
        let _ = self.lifecycle_tx.send(ThreadLifecycleEvent {
            thread_id: self.thread_id.clone(),
            state: ThreadLifecycleState::Idle,
        });
    }
}
#[cfg(test)]
mod tests {
    use crate::system::events::AgentEvent;
    use crate::system::test_support::*;

    /// An active subscription does not keep a driver resident: once the
    /// subscription tool's result settles the call, the driver idles out, and a
    /// later subscription event respawns it.
    #[tokio::test(flavor = "current_thread")]
    async fn subscribed_thread_idles_and_event_respawns_it() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (mut running, mut rx, mut ctrl, _conv) =
                    start_system(vec![Box::new(SubscribeTool)], None);
                running
                    .send_user_text(rap_protocol::ThreadId::from_ref("t1"), "subscribe")
                    .await;
                let _req = ctrl.next_request().await;
                ctrl.send_tool_call("tc-sub", "subscribe_tool", serde_json::json!({}));
                ctrl.finish();
                collect_until_finished(&mut rx).await;

                // The subscription result triggers one more round; after it the
                // thread holds an active subscription and nothing else.
                let _req2 = ctrl.next_request().await;
                ctrl.send_text("subscribed");
                ctrl.finish();
                collect_until_finished(&mut rx).await;

                wait_idle(&mut running).await;
                assert!(
                    running.is_idle(),
                    "an active subscription must not keep the driver resident"
                );

                // A subscription event arrives later: the router respawns a
                // driver and the event is processed in a child thread, which
                // reports a request to the model.
                running
                    .send(
                        subscription_event_input("t1", "tc-sub", "late event").0,
                        "ev-late",
                    )
                    .await;
                let child_req = ctrl.next_request().await;
                assert!(
                    tool_result_texts(&child_req)
                        .iter()
                        .any(|t| t.contains("late event")),
                    "the event must reach a respawned driver"
                );
                ctrl.send_text("handled");
                ctrl.finish();
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn auto_compaction_triggers_and_applies() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                // Tiny context window so the usage report crosses the threshold.
                let (mut running, mut rx, mut ctrl, _conv) =
                    start_system(vec![], Some(small_context_entry()));
                running
                    .send_user_text(rap_protocol::ThreadId::from_ref("t1"), "hello")
                    .await;
                let _req = ctrl.next_request().await;
                ctrl.send_text("hi there");
                ctrl.finish_with_usage(high_usage());
                collect_until_finished(&mut rx).await;

                // The driver spawns a compaction child; close it with a summary.
                let creq = ctrl.next_request().await;
                assert!(is_compaction_req(&creq));
                handle_compaction_child(&mut ctrl, &creq, "summary of everything");

                // The parent eventually applies the compaction.
                loop {
                    if let Evt::E(AgentEvent::CompactionApplied) = next_evt(&mut rx).await {
                        break;
                    }
                }
                wait_idle(&mut running).await;
            })
            .await;
    }
}
