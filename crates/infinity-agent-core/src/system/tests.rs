//! Driver and router behavioral tests for interruption, deferral, idling,
//! routing, replay, and auto-compaction.

use async_trait::async_trait;
use infinity_provider_protocol::StreamChunk;
use infinity_provider_protocol::message::UserContent;
use rap_protocol::ThreadId;
use tokio::sync::mpsc;

use super::events::AgentEvent;
use super::local::{ChannelSender, ThreadLifecycleEvent, ThreadLifecycleState};
use super::test_support::*;
use crate::message::{
    InputMessage, InputMessageContent, SyntheticKind, TaggedSyntheticKind, UserChoiceRequired,
};
use crate::tools::{Tool, ToolContext};

#[tokio::test(flavor = "current_thread")]
async fn pending_choices_are_thread_local_and_replayed() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            use super::{AgentSystemBuilder, EventCollector};
            use crate::stores::{InMemoryConversationStore, InMemoryStateStore};
            use crate::traits::{ConversationStore, StateStore};

            let (model, _ctrl) = model_source(None);
            let conv = InMemoryConversationStore::new();
            conv.ensure_root_thread(ThreadId::from_ref("t1"))
                .await
                .expect("ensure root");
            conv.ensure_root_thread(ThreadId::from_ref("t2"))
                .await
                .expect("ensure root");
            let state = InMemoryStateStore::new();
            let sender = ChannelSender::new_pair().0;
            let mut system = AgentSystemBuilder::new(conv, state.clone(), model, sender).build();
            let choice_input = |thread_id: &str, choice_id: &str| {
                (
                    InputMessage {
                        content: InputMessageContent::UserChoice(UserChoiceRequired {
                            content_type: "user_choice_required".to_owned(),
                            id: choice_id.into(),
                            call_id: None,
                            prompt: "Pick one".to_owned(),
                            choices: vec!["A".to_owned(), "B".to_owned()],
                            default: 0,
                            response_url: "http://example.test/choice".to_owned(),
                        }),
                        group_id: thread_id.into(),
                        metadata: None,
                        synthetic: None,
                        display_as: None,
                        subscription: false,
                    },
                    format!("message-{choice_id}"),
                )
            };
            let collector = EventCollector::new();
            system
                .step(
                    vec![
                        choice_input("t1", "choice-1"),
                        choice_input("t2", "choice-2"),
                    ],
                    &collector,
                )
                .await
                .expect("persist choices");

            assert_eq!(
                state
                    .get_pending_user_choices(ThreadId::from_ref("t1"))
                    .await
                    .expect("load first thread choices")[0]
                    .id
                    .as_str(),
                "choice-1"
            );
            assert_eq!(
                state
                    .get_pending_user_choices(ThreadId::from_ref("t2"))
                    .await
                    .expect("load second thread choices")[0]
                    .id
                    .as_str(),
                "choice-2"
            );

            let (sub_tx, mut sub_rx) = mpsc::unbounded_channel();
            let replay_conv = InMemoryConversationStore::new();
            replay_conv
                .ensure_root_thread(ThreadId::from_ref("t1"))
                .await
                .expect("ensure replay root");
            let running = AgentSystemBuilder::new_local(replay_conv, state, model_source(None).0)
                .start_with_observer(|_| TestObserver {
                    tx: mpsc::unbounded_channel().0,
                });
            running.subscribe(ThreadId::from_ref("t1"), sub_tx).await;
            let Evt::Replay(snapshot) = next_evt(&mut sub_rx).await else {
                panic!("expected replay");
            };
            assert_eq!(snapshot.pending_choices.len(), 1);
            assert_eq!(snapshot.pending_choices[0].id.as_str(), "choice-1");
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn driver_idles_after_text_response() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (mut running, mut rx, mut ctrl, _conv) = start_system(vec![], None);
            running
                .send_user_text(ThreadId::from_ref("t1"), "hello")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_text("hi there");
            ctrl.finish();
            let texts = collect_until_finished(&mut rx).await;
            assert_eq!(texts, vec!["hi there"]);
            wait_idle(&mut running).await;
            assert!(running.is_idle());
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn driver_stays_alive_waiting_for_tool_result() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (mut running, mut rx, mut ctrl, _conv) =
                start_system(vec![Box::new(AsyncTool)], None);
            running
                .send_user_text(ThreadId::from_ref("t1"), "use tool")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_tool_call("tc-1", "async_tool", serde_json::json!({}));
            ctrl.finish();
            collect_until_finished(&mut rx).await;

            assert!(
                !matches!(
                    running.try_next_lifecycle_event(),
                    Ok(ThreadLifecycleEvent {
                        state: ThreadLifecycleState::Idle,
                        ..
                    })
                ),
                "should not idle while a tool call is pending"
            );
            assert!(!running.is_idle());

            // A client attaching while waiting gets a replay whose history
            // ends with the unresolved tool call and no completion in flight.
            let (sub_tx, mut sub_rx) = mpsc::unbounded_channel();
            running.subscribe(ThreadId::from_ref("t1"), sub_tx).await;
            match next_evt(&mut sub_rx).await {
                Evt::Replay(snapshot) => {
                    assert!(!snapshot.in_progress);
                    assert!(matches!(
                        snapshot.history.last(),
                        Some(crate::message::InfinityMessage::ToolCall { call, .. })
                            if call.function.name == "async_tool"
                    ));
                }
                other => panic!("expected replay, got {other:?}"),
            }

            // Deliver the result; the driver wakes and finishes.
            running
                .send(tool_result_input("t1", "tc-1", "tool done").0, "res-1")
                .await;
            let _req2 = ctrl.next_request().await;
            ctrl.send_text("ok");
            ctrl.finish();
            collect_until_finished(&mut rx).await;
            wait_idle(&mut running).await;
        })
        .await;
}

// ── Uninterruptible tool calls ──

/// User text arriving while an uninterruptible call is pending does not
/// settle the call as interrupted: it waits for the result and becomes the
/// next turn after it, in the same round.
#[tokio::test(flavor = "current_thread")]
async fn user_text_waits_for_uninterruptible_call_result() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (mut running, mut rx, mut ctrl, conv) =
                start_system(vec![Box::new(UninterruptibleTool)], None);
            running
                .send_user_text(ThreadId::from_ref("t1"), "use tool")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_tool_call("tc-u", "uninterruptible_tool", serde_json::json!({}));
            ctrl.finish();
            collect_until_finished(&mut rx).await;

            // User text while the call is pending: held back, no round runs.
            running
                .send_user_text(ThreadId::from_ref("t1"), "by the way")
                .await;
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            assert!(
                ctrl.try_next_request().is_none(),
                "user text must not interrupt an uninterruptible call"
            );
            assert!(!running.is_idle());

            // The result arrives: one round sees the result, then the text.
            running
                .send(tool_result_input("t1", "tc-u", "tool done").0, "res-u")
                .await;
            let req2 = ctrl.next_request().await;
            let tail: Vec<_> = req2
                .chat_history
                .iter()
                .rev()
                .take(2)
                .map(|m| format!("{m:?}"))
                .collect();
            assert!(
                tail[0].contains("by the way") && tail[1].contains("tool done"),
                "expected [result, user text] at the tail, got {tail:?}"
            );
            assert!(
                !tail[0].contains("<interrupt>"),
                "the text is a new turn, not an interruption: {tail:?}"
            );
            ctrl.send_text("ok");
            ctrl.finish();
            collect_until_finished(&mut rx).await;
            wait_idle(&mut running).await;

            let stored = conv
                .thread_messages(ThreadId::from_ref("t1"))
                .unwrap_or_default();
            assert!(
                !stored
                    .iter()
                    .any(|(m, _)| matches!(m, crate::message::InfinityMessage::Interrupt)),
                "no interrupt may be recorded: {stored:?}"
            );
        })
        .await;
}

/// User text that arrives *in the same batch* as the uninterruptible call's
/// result, but ahead of it, is still processed after the result.
#[tokio::test(flavor = "current_thread")]
async fn uninterruptible_call_result_is_folded_before_user_text_in_batch() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (mut running, mut rx, mut ctrl, _conv) =
                start_system(vec![Box::new(UninterruptibleTool)], None);
            running
                .send_user_text(ThreadId::from_ref("t1"), "use tool")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_tool_call("tc-u", "uninterruptible_tool", serde_json::json!({}));
            ctrl.finish();
            collect_until_finished(&mut rx).await;

            // Both land in the driver's next batch, text first.
            running
                .send_user_text(ThreadId::from_ref("t1"), "quick question")
                .await;
            running
                .send(tool_result_input("t1", "tc-u", "tool done").0, "res-u")
                .await;
            let req2 = ctrl.next_request().await;
            let texts = tool_result_texts(&req2);
            assert!(
                texts.iter().any(|t| t == "tool done"),
                "the result must answer the call, not be dropped as stale: {texts:?}"
            );
            assert_eq!(
                req2.chat_history.last(),
                Some(&infinity_provider_protocol::message::Message::User {
                    content: vec![UserContent::text("quick question")]
                })
            );
            ctrl.send_text("ok");
            ctrl.finish();
            collect_until_finished(&mut rx).await;
            wait_idle(&mut running).await;
        })
        .await;
}

/// The uninterruptible guarantee holds only while the dispatch is live: a
/// thread reloaded (here, by a new system over the same store) with an
/// unanswered uninterruptible call treats it as an ordinary active call, so
/// user text settles it and the thread is not wedged waiting for a result
/// that was lost with the previous process.
#[tokio::test(flavor = "current_thread")]
async fn uninterruptible_call_found_pending_at_load_is_interruptible() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (running, mut rx, mut ctrl, conv) =
                start_system(vec![Box::new(UninterruptibleTool)], None);
            running
                .send_user_text(ThreadId::from_ref("t1"), "use tool")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_tool_call("tc-u", "uninterruptible_tool", serde_json::json!({}));
            ctrl.finish();
            collect_until_finished(&mut rx).await;
            // "Crash" with the call pending: its result never arrives.
            running.shutdown().await;

            let (mut running, mut rx, mut ctrl) =
                start_system_on(conv, vec![Box::new(UninterruptibleTool)], None, true);
            running
                .send_user_text(ThreadId::from_ref("t1"), "hello again")
                .await;
            let req = ctrl.next_request().await;
            assert!(
                tool_result_texts(&req)
                    .iter()
                    .any(|t| t == crate::message::TOOL_CALL_INTERRUPTED_TEXT),
                "the stale call must be settled as interrupted, not waited on: {:?}",
                req.chat_history
            );
            ctrl.send_text("ok");
            ctrl.finish();
            collect_until_finished(&mut rx).await;
            wait_idle(&mut running).await;
        })
        .await;
}

/// `spawn_thread` is dispatched like any other tool: the parent learns the
/// child's id through a tool result on the input queue (before the child
/// runs), and a user message sent in the meantime cannot make the spawn look
/// interrupted.
#[tokio::test(flavor = "current_thread")]
async fn spawn_thread_result_arrives_through_the_queue_and_is_uninterruptible() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (mut running, mut rx, mut ctrl, conv) = start_system(vec![], None);
            running
                .send_user_text(ThreadId::from_ref("t1"), "spawn")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_tool_call(
                "tc-spawn",
                "spawn_thread",
                serde_json::json!({"instructions": "work", "child_of": ["t1"]}),
            );
            ctrl.finish();
            collect_until_finished(&mut rx).await;
            // Text sent while the spawn call is pending. Whether it lands in
            // the same batch as the result or interrupts the round the
            // result started, it must never settle the spawn call: the
            // result is folded, and the text follows it.
            running
                .send_user_text(ThreadId::from_ref("t1"), "also this")
                .await;

            // Drive the parent (and the child) until the parent has seen the
            // text; answer every round briefly.
            let mut parent_saw_text = false;
            let mut child_seen = false;
            while !(parent_saw_text && child_seen) {
                let req = ctrl.next_request().await;
                let is_child = tool_result_texts(&req)
                    .iter()
                    .any(|t| t.contains("You are now INSIDE"));
                if is_child {
                    child_seen = true;
                    ctrl.send_text("child done");
                } else {
                    assert!(
                        tool_result_texts(&req)
                            .iter()
                            .any(|t| t.contains("successfully spawned")),
                        "the parent must see the spawn result in every round after it"
                    );
                    if format!("{:?}", req.chat_history).contains("also this") {
                        parent_saw_text = true;
                    }
                    ctrl.send_text("noted");
                }
                ctrl.finish();
            }
            wait_idle(&mut running).await;

            let stored = conv
                .thread_messages(ThreadId::from_ref("t1"))
                .unwrap_or_default();
            assert!(
                stored.windows(2).any(|w| matches!(
                    w,
                    [
                        (crate::message::InfinityMessage::ToolCall { call, .. }, _),
                        (crate::message::InfinityMessage::ToolResult { result, .. }, _)
                    ] if call.function.name == "spawn_thread" && result.id == call.id
                )),
                "the spawn call must be answered in the parent's history: {stored:?}"
            );
        })
        .await;
}

/// Re-executing a `spawn_thread` call (what a future crash recovery will do
/// for an unanswered uninterruptible call) is a no-op: the store resolves the
/// spawn to the existing child, the re-sent messages dedup against the
/// originals, and no second child appears.
#[tokio::test(flavor = "current_thread")]
async fn re_executing_spawn_thread_does_not_duplicate_the_child() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            use crate::tools::{Tool, ToolContext};

            let (mut running, mut rx, mut ctrl, conv) = start_system(vec![], None);
            running
                .send_user_text(ThreadId::from_ref("t1"), "spawn")
                .await;
            let _req = ctrl.next_request().await;
            let args = serde_json::json!({"instructions": "work", "child_of": ["t1"]});
            ctrl.send_tool_call("tc-spawn", "spawn_thread", args.clone());
            ctrl.finish();
            // Parent follow-up, then the child's first round; finish both.
            let followup = ctrl.next_request().await;
            assert!(
                tool_result_texts(&followup)
                    .iter()
                    .any(|t| t.contains("successfully spawned"))
            );
            ctrl.send_text("noted");
            ctrl.finish();
            let _child_req = ctrl.next_request().await;
            ctrl.send_text("child done");
            ctrl.finish();
            collect_until_finished(&mut rx).await;
            collect_until_finished(&mut rx).await;
            wait_idle(&mut running).await;
            let child = conv
                .find_spawned_child(ThreadId::from_ref("t1"), "tc-spawn")
                .expect("the spawn created a child");
            let child_history_before = conv.thread_messages(&child).unwrap_or_default();

            // Execute the very same call again, as a recovery would.
            let tool = crate::tools::thread::SpawnThreadTool {
                conversation_store: conv.clone(),
            };
            let context = ToolContext {
                message_sender: running.sender(),
                group_id: "t1".into(),
                callback_url: String::new(),
                user_id: None,
                thread_stack: vec!["t1".into()],
                safe_spawn_point: Some(1),
                system_prompt: String::new(),
            };
            Tool::<ChannelSender>::execute(&tool, args, "tc-spawn".into(), None, &context)
                .await
                .expect("re-execute spawn");
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            wait_idle(&mut running).await;

            assert_eq!(
                conv.find_spawned_child(ThreadId::from_ref("t1"), "tc-spawn")
                    .as_deref(),
                Some(&*child),
                "the repeated spawn must resolve to the same child"
            );
            assert_eq!(
                conv.thread_messages(&child).unwrap_or_default().len(),
                child_history_before.len(),
                "the child's history must be untouched by the re-execution"
            );
            assert!(
                ctrl.try_next_request().is_none(),
                "the re-sent result and seed are duplicates: no round may run"
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn user_text_interrupts_active_completion() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (running, mut rx, mut ctrl, conv) = start_system(vec![], None);
            running
                .send_user_text(ThreadId::from_ref("t1"), "first")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_text("partial...");
            // Wait until the chunk is observed so the completion is in flight.
            loop {
                if let Evt::E(AgentEvent::TextChunk { .. }) = next_evt(&mut rx).await {
                    break;
                }
            }
            running
                .send_user_text(ThreadId::from_ref("t1"), "stop that")
                .await;
            let req2 = ctrl.next_request().await;
            assert_eq!(
                req2.chat_history.last(),
                Some(&infinity_provider_protocol::message::Message::User {
                    content: vec![UserContent::text("<interrupt>stop that")]
                })
            );
            ctrl.send_text("ok stopped");
            ctrl.finish();
            // The cancelled first round reports its own completion first.
            collect_until_finished(&mut rx).await;
            collect_until_finished(&mut rx).await;

            // The interrupt is its own history entry; the text is stored as typed.
            let stored = conv
                .thread_messages(ThreadId::from_ref("t1"))
                .unwrap_or_default();
            assert!(
                stored.windows(2).any(|w| matches!(
                    w,
                    [(crate::message::InfinityMessage::Interrupt, _), (crate::message::InfinityMessage::User { content: UserContent::Text(t) }, _)]
                        if t.text == "stop that"
                )),
                "{stored:?}"
            );
        })
        .await;
}

// ── Recursive interrupts (stopping the agent) ──

/// A stop while a completion is streaming cancels it, keeps the partial
/// turn, and idles the thread without another round — even though the model
/// stream goes on to produce a tool call. User text later resumes the thread
/// with the interruption recorded.
#[tokio::test(flavor = "current_thread")]
async fn stop_cancels_streaming_completion_and_idles() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (mut running, mut rx, mut ctrl, conv) = start_system(vec![], None);
            running
                .send_user_text(ThreadId::from_ref("t1"), "first")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_text("partial...");
            loop {
                if let Evt::E(AgentEvent::TextChunk { .. }) = next_evt(&mut rx).await {
                    break;
                }
            }

            running
                .interrupt_recursively(ThreadId::from_ref("t1"))
                .await;
            // The stream carries on: a spawn that must never be executed.
            ctrl.send_tool_call(
                "tc-spawn",
                "spawn_thread",
                serde_json::json!({"instructions": "go", "child_of": ["t1"]}),
            );
            ctrl.finish();

            collect_until_finished(&mut rx).await; // the cancelled round
            wait_idle(&mut running).await;
            assert!(
                ctrl.try_next_request().is_none(),
                "a stopped thread must not start another round"
            );
            let stored = conv
                .thread_messages(ThreadId::from_ref("t1"))
                .unwrap_or_default();
            assert!(
                stored.iter().any(|(m, _)| matches!(
                    m,
                    crate::message::InfinityMessage::Assistant { content, .. }
                        if format!("{content:?}").contains("partial...")
                )),
                "the partial turn must be persisted: {stored:?}"
            );
            assert!(
                !stored
                    .iter()
                    .any(|(m, _)| matches!(m, crate::message::InfinityMessage::ToolCall { .. })),
                "no tool call may be executed after the stop: {stored:?}"
            );

            // User text resumes the thread; the model sees the interruption.
            running
                .send_user_text(ThreadId::from_ref("t1"), "resume")
                .await;
            let req2 = ctrl.next_request().await;
            assert_eq!(
                req2.chat_history.last(),
                Some(&infinity_provider_protocol::message::Message::User {
                    content: vec![UserContent::text("<interrupt>resume")]
                })
            );
            ctrl.send_text("back");
            ctrl.finish();
            collect_until_finished(&mut rx).await;
        })
        .await;
}

/// A stop while the thread waits for an async tool result settles the call
/// as interrupted (durably, before the driver exits) and idles the thread.
/// The late result is then stale and wakes nothing worth a model round.
#[tokio::test(flavor = "current_thread")]
async fn stop_while_waiting_for_tool_result_settles_call_and_idles() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (mut running, mut rx, mut ctrl, conv) =
                start_system(vec![Box::new(AsyncTool)], None);
            running
                .send_user_text(ThreadId::from_ref("t1"), "use tool")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_tool_call("tc-1", "async_tool", serde_json::json!({}));
            ctrl.finish();
            collect_until_finished(&mut rx).await;
            assert!(!running.is_idle(), "waiting for the tool result");

            running
                .interrupt_recursively(ThreadId::from_ref("t1"))
                .await;
            wait_idle(&mut running).await;
            let stored = conv
                .thread_messages(ThreadId::from_ref("t1"))
                .unwrap_or_default();
            assert!(
                matches!(
                    &stored[stored.len() - 2..],
                    [
                        (crate::message::InfinityMessage::ToolCall { .. }, _),
                        (crate::message::InfinityMessage::Interrupt, _)
                    ]
                ),
                "the pending call must be settled by a persisted interrupt: {stored:?}"
            );

            // The tool's late result is stale: no round runs for it.
            running
                .send(tool_result_input("t1", "tc-1", "late").0, "res-late")
                .await;
            wait_idle(&mut running).await;
            assert!(ctrl.try_next_request().is_none());

            // Resuming renders the call as interrupted by the user.
            running
                .send_user_text(ThreadId::from_ref("t1"), "resume")
                .await;
            let req2 = ctrl.next_request().await;
            assert!(
                tool_result_texts(&req2)
                    .iter()
                    .any(|t| t == crate::message::TOOL_CALL_INTERRUPTED_TEXT),
                "{:?}",
                req2.chat_history
            );
            ctrl.send_text("back");
            ctrl.finish();
            collect_until_finished(&mut rx).await;
        })
        .await;
}

/// User text queued right behind a stop is the user resuming the thread: it
/// is processed in the same round, with the interruption recorded ahead of
/// it, while anything queued before the stop is dropped.
#[tokio::test(flavor = "current_thread")]
async fn user_text_after_stop_resumes_in_same_round() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (running, mut rx, mut ctrl, _conv) = start_system(vec![], None);
            running
                .send_user_text(ThreadId::from_ref("t1"), "first")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_text("partial...");
            loop {
                if let Evt::E(AgentEvent::TextChunk { .. }) = next_evt(&mut rx).await {
                    break;
                }
            }

            running
                .send_user_text(ThreadId::from_ref("t1"), "dropped")
                .await;
            running
                .interrupt_recursively(ThreadId::from_ref("t1"))
                .await;
            running
                .send_user_text(ThreadId::from_ref("t1"), "resume")
                .await;

            let req2 = ctrl.next_request().await;
            assert_eq!(
                req2.chat_history.last(),
                Some(&infinity_provider_protocol::message::Message::User {
                    content: vec![UserContent::text("<interrupt>resume")]
                })
            );
            assert!(
                !req2
                    .chat_history
                    .iter()
                    .any(|m| format!("{m:?}").contains("dropped")),
                "text queued before the stop must be dropped: {:?}",
                req2.chat_history
            );
            ctrl.send_text("back");
            ctrl.finish();
            collect_until_finished(&mut rx).await; // cancelled round
            collect_until_finished(&mut rx).await;
        })
        .await;
}

/// A stop addressed to an idle parent is relayed to its live child without
/// waking the parent: the child's completion is cancelled and the whole tree
/// idles out.
#[tokio::test(flavor = "current_thread")]
async fn stop_relays_through_idle_parent_to_live_child() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (mut running, mut rx, mut ctrl, conv) = start_system(vec![], None);
            running
                .send_user_text(ThreadId::from_ref("t1"), "spawn")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_tool_call(
                "tc-spawn",
                "spawn_thread",
                serde_json::json!({"instructions": "work", "child_of": ["t1"]}),
            );
            ctrl.finish();
            // The parent loops back after the synchronous spawn, then idles.
            let followup = ctrl.next_request().await;
            assert!(
                tool_result_texts(&followup)
                    .iter()
                    .any(|t| t.contains("successfully spawned"))
            );
            ctrl.send_text("waiting");
            ctrl.finish();
            collect_until_finished(&mut rx).await;

            // The child starts working and is left mid-stream.
            let child_req = ctrl.next_request().await;
            assert!(
                tool_result_texts(&child_req)
                    .iter()
                    .any(|t| t.contains("You are now INSIDE"))
            );
            ctrl.send_text("child partial...");
            loop {
                if let Evt::E(AgentEvent::TextChunk { .. }) = next_evt(&mut rx).await {
                    break;
                }
            }
            // Drain lifecycle events so far, so the assertion below only sees
            // transitions caused by the stop.
            while running.try_next_lifecycle_event().is_ok() {}

            running
                .interrupt_recursively(ThreadId::from_ref("t1"))
                .await;
            ctrl.send_tool_call(
                "tc-grandchild",
                "spawn_thread",
                serde_json::json!({"instructions": "more", "child_of": ["t1", "?"]}),
            );
            ctrl.finish();
            wait_idle(&mut running).await;
            assert!(
                ctrl.try_next_request().is_none(),
                "no thread may start another round after the stop"
            );

            // Only the child's driver transitioned: the idle parent was not
            // woken to relay the stop.
            while let Ok(event) = running.try_next_lifecycle_event() {
                assert_ne!(
                    event.thread_id.as_str(),
                    "t1",
                    "the idle parent must not be woken by a stop"
                );
            }
            let child_id = {
                use crate::traits::ConversationStore;
                conv.get_open_child_threads(ThreadId::from_ref("t1"))
                    .await
                    .expect("list children")
                    .pop()
                    .expect("one open child")
            };
            let child_history = conv.thread_messages(&child_id).unwrap_or_default();
            assert!(
                child_history.iter().any(|(m, _)| matches!(
                    m,
                    crate::message::InfinityMessage::Assistant { content, .. }
                        if format!("{content:?}").contains("child partial...")
                )),
                "the child's partial turn must be persisted: {child_history:?}"
            );
        })
        .await;
}

/// Inputs the driver holds are journaled as pending when received; a stop
/// discards what it drops from the journal too, so a recovery never replays
/// what the user stopped, while an input the stop keeps (the pending call's
/// own result) stays pending until it is committed.
#[tokio::test(flavor = "current_thread")]
async fn stop_discards_dropped_inputs_from_the_journal() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            use crate::traits::ConversationStore;

            let (mut running, mut rx, mut ctrl, conv) =
                start_system(vec![Box::new(AsyncTool)], None);
            running
                .send_user_text(ThreadId::from_ref("t1"), "use tool")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_tool_call("tc-1", "async_tool", serde_json::json!({}));
            ctrl.finish();
            collect_until_finished(&mut rx).await;
            // The text that started the round was validated and committed.
            assert!(
                conv.pending_inputs(ThreadId::from_ref("t1"))
                    .await
                    .expect("pending")
                    .is_empty()
            );

            // A stale event queued while the call is pending is journaled.
            running
                .send(tool_result_input("t1", "tc-other", "stale").0, "res-stale")
                .await;
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }

            running
                .interrupt_recursively(ThreadId::from_ref("t1"))
                .await;
            wait_idle(&mut running).await;
            let pending = conv
                .pending_inputs(ThreadId::from_ref("t1"))
                .await
                .expect("pending");
            assert!(
                pending.is_empty(),
                "the stop must discard what it drops (and its own entry): {pending:?}"
            );
        })
        .await;
}

/// An input a thread holds queued (here: an event deferred behind an active
/// tool call) survives the process: a system restarted on the same store
/// restores it from the journal, and the next input — the call's result —
/// is processed together with it, in the same round, nothing lost and
/// nothing duplicated. Nothing runs until that next input arrives.
#[tokio::test(flavor = "current_thread")]
async fn queued_input_survives_a_restart_and_is_processed_with_the_next_input() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (running, mut rx, mut ctrl, conv) = start_system(vec![Box::new(AsyncTool)], None);
            running
                .send_user_text(ThreadId::from_ref("t1"), "do async")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_tool_call("tc-async", "async_tool", serde_json::json!({}));
            ctrl.finish();
            collect_until_finished(&mut rx).await;

            // Deferred behind the pending call, then the process goes away.
            running
                .send(
                    subscription_event_input("t1", "tc-async", "sub event data").0,
                    "sub-1",
                )
                .await;
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            running.shutdown().await;

            let (mut running, mut rx, mut ctrl) =
                start_system_on(conv, vec![Box::new(AsyncTool)], None, true);
            // Nothing resumes on its own.
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            assert!(ctrl.try_next_request().is_none());

            running
                .send(tool_result_input("t1", "tc-async", "tool done").0, "res-1")
                .await;
            let req = ctrl.next_request().await;
            let texts = tool_result_texts(&req);
            assert!(
                texts.iter().any(|t| t.contains("tool done")),
                "the call's result answers it: {texts:?}"
            );
            assert_eq!(
                texts
                    .iter()
                    .filter(|t| t.contains("sub event data"))
                    .count(),
                1,
                "the restored event is processed once, after the result: {texts:?}"
            );
            assert!(
                !texts.iter().any(|t| t.contains("interrupted")),
                "{texts:?}"
            );
            ctrl.send_text("ok");
            ctrl.finish();
            collect_until_finished(&mut rx).await;
            wait_idle(&mut running).await;
        })
        .await;
}

/// An input folded into history but never validated (the completion it
/// started failed fatally, so the driver idled out with it unvalidated)
/// is restored when the thread is loaded again: the next user input runs
/// a round that still sees it, and that round's output commits both.
#[tokio::test(flavor = "current_thread")]
async fn folded_input_left_by_a_failed_completion_is_restored_on_the_next_load() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            use crate::traits::ConversationStore;

            let (mut running, mut rx, mut ctrl, conv) = start_system(vec![], None);
            running
                .send_user_text(ThreadId::from_ref("t1"), "first question")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_error(infinity_provider_protocol::CompletionError::provider(
                infinity_provider_protocol::ErrorClass::Fatal,
                "auth expired",
            ));
            ctrl.drop_stream();
            collect_until_finished(&mut rx).await;
            wait_idle(&mut running).await;

            // Not committed (never validated), but not lost either.
            let stored = conv
                .thread_messages(ThreadId::from_ref("t1"))
                .unwrap_or_default();
            assert!(
                !format!("{stored:?}").contains("first question"),
                "an unvalidated input is not committed: {stored:?}"
            );

            // The driver is gone; the next input loads the thread afresh.
            running
                .send_user_text(ThreadId::from_ref("t1"), "second question")
                .await;
            let req = ctrl.next_request().await;
            let history = format!("{:?}", req.chat_history);
            let first = history
                .find("first question")
                .expect("the restored input is in the request");
            let second = history
                .find("second question")
                .expect("the new input is in the request");
            assert!(first < second, "restored input comes first: {history}");
            assert_eq!(
                history.matches("first question").count(),
                1,
                "restored once: {history}"
            );
            ctrl.send_text("both answered");
            ctrl.finish();
            collect_until_finished(&mut rx).await;
            wait_idle(&mut running).await;

            let stored = format!(
                "{:?}",
                conv.thread_messages(ThreadId::from_ref("t1"))
                    .unwrap_or_default()
            );
            assert!(stored.contains("first question") && stored.contains("second question"));
            assert!(
                conv.pending_inputs(ThreadId::from_ref("t1"))
                    .await
                    .expect("pending")
                    .is_empty()
            );
        })
        .await;
}

/// A stop arriving while an uninterruptible call is pending waits for the
/// call's result instead of settling the call as interrupted; once the
/// result lands the thread stops without running another round. Anything
/// else that arrives in the meantime is dropped, except user text, which
/// resumes the thread after the stop.
#[tokio::test(flavor = "current_thread")]
async fn stop_waits_for_uninterruptible_call_result_then_stops() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (mut running, mut rx, mut ctrl, conv) =
                start_system(vec![Box::new(UninterruptibleTool)], None);
            running
                .send_user_text(ThreadId::from_ref("t1"), "use the tool")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_tool_call("tc-u", "uninterruptible_tool", serde_json::json!({}));
            ctrl.finish();
            collect_until_finished(&mut rx).await;

            // The stop (and a stale event behind it) arrive while the call
            // is pending: both wait, nothing is settled, the driver stays.
            running
                .interrupt_recursively(ThreadId::from_ref("t1"))
                .await;
            running
                .send(tool_result_input("t1", "tc-other", "stale").0, "res-other")
                .await;
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            assert!(!running.is_idle(), "the stop must wait for the result");
            assert!(
                !conv
                    .thread_messages(ThreadId::from_ref("t1"))
                    .unwrap_or_default()
                    .iter()
                    .any(|(m, _)| matches!(m, crate::message::InfinityMessage::Interrupt)),
                "an uninterruptible call must not be settled as interrupted"
            );

            // The result lands: the call is answered, then the thread stops
            // without another round.
            running
                .send(tool_result_input("t1", "tc-u", "done").0, "res-u")
                .await;
            wait_idle(&mut running).await;
            assert!(
                ctrl.try_next_request().is_none(),
                "no round may run after the stop"
            );

            // Resuming: the stale event dropped by the stop is nowhere to be
            // seen. (The call's result, folded but never validated by a
            // completion, was lost with the driver, so the resumed thread
            // renders the call as interrupted; a durable input journal will
            // let a resume replay it instead.)
            running
                .send_user_text(ThreadId::from_ref("t1"), "resume")
                .await;
            let req2 = ctrl.next_request().await;
            assert!(
                !format!("{:?}", req2.chat_history).contains("stale"),
                "events queued behind a stop must be dropped"
            );
            assert!(
                matches!(
                    req2.chat_history.last(),
                    Some(infinity_provider_protocol::message::Message::User { content })
                        if format!("{content:?}").contains("resume")
                ),
                "{:?}",
                req2.chat_history.last()
            );
            ctrl.send_text("back");
            ctrl.finish();
            collect_until_finished(&mut rx).await;
        })
        .await;
}

/// A non-user-text input (e.g. a stale tool result) arriving while a
/// completion is streaming must not interrupt it.
#[tokio::test(flavor = "current_thread")]
async fn non_user_text_during_completion_does_not_interrupt() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (running, mut rx, mut ctrl, _conv) = start_system(vec![Box::new(AsyncTool)], None);
            running
                .send_user_text(ThreadId::from_ref("t1"), "do stuff")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_tool_call("tc-1", "async_tool", serde_json::json!({}));
            ctrl.finish();
            collect_until_finished(&mut rx).await;

            running
                .send(tool_result_input("t1", "tc-1", "tool output").0, "res-1")
                .await;
            let _req2 = ctrl.next_request().await;
            ctrl.send_text("processing...");
            loop {
                if let Evt::E(AgentEvent::TextChunk { .. }) = next_evt(&mut rx).await {
                    break;
                }
            }
            // A stale tool result arrives mid-stream — must not interrupt.
            running
                .send(
                    tool_result_input("t1", "tc-other", "stale event").0,
                    "res-stale",
                )
                .await;
            ctrl.send_text(" done");
            ctrl.finish();
            let texts = collect_until_finished(&mut rx).await;
            assert!(
                texts.join("").contains("done"),
                "should not have been interrupted"
            );
        })
        .await;
}

/// An associative subscription event arriving while a completion is streaming
/// is queued and processed in the next round rather than interrupting it.
#[tokio::test(flavor = "current_thread")]
async fn subscription_event_queued_during_completion_processed_after() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (running, mut rx, mut ctrl, _conv) =
                start_system(vec![Box::new(SubscribeTool)], None);
            running
                .send_user_text(ThreadId::from_ref("t1"), "subscribe")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_tool_call("tc-sub", "subscribe_tool", serde_json::json!({}));
            ctrl.finish();
            collect_until_finished(&mut rx).await;

            // The subscription result triggers the next round; leave the model
            // mid-stream while the event arrives.
            let _req2 = ctrl.next_request().await;
            ctrl.send_text("got subscription...");
            loop {
                if let Evt::E(AgentEvent::TextChunk { .. }) = next_evt(&mut rx).await {
                    break;
                }
            }
            running
                .send(
                    subscription_event_input("t1", "tc-sub", "event payload xyz").0,
                    "ev-1",
                )
                .await;
            ctrl.send_text(" all good");
            ctrl.finish();
            let texts = collect_until_finished(&mut rx).await;
            assert!(
                texts.join("").contains("all good"),
                "should not have been interrupted"
            );

            // The queued event appears in the next round.
            let req3 = ctrl.next_request().await;
            assert!(
                tool_result_texts(&req3)
                    .iter()
                    .any(|t| t.contains("event payload xyz")),
                "queued event should appear in next round"
            );
            ctrl.send_text("processed");
            ctrl.finish();
            collect_until_finished(&mut rx).await;
        })
        .await;
}
/// An unanswered `close_thread` call never receives a result, so it must not
/// keep the driver resident.
#[tokio::test(flavor = "current_thread")]
async fn driver_idles_after_close_thread_tool_call() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            /// Stub close_thread (the built-in one refuses to close a root
            /// thread); registered with built-ins disabled so it is the only
            /// tool by that name.
            struct CloseThreadStub;
            #[async_trait]
            impl Tool<ChannelSender> for CloseThreadStub {
                fn name(&self) -> &str {
                    "close_thread"
                }
                fn description(&self) -> &str {
                    "close"
                }
                fn parameters(&self) -> serde_json::Value {
                    serde_json::json!({"type":"object","properties":{}})
                }
                async fn execute(
                    &self,
                    _: serde_json::Value,
                    _: rap_protocol::ToolCallId,
                    _: Option<rap_protocol::ProviderCallId>,
                    _: &ToolContext<ChannelSender>,
                ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
                    Ok(())
                }
            }
            let (mut running, mut rx, mut ctrl, _conv) =
                start_system_with(vec![Box::new(CloseThreadStub)], None, false);
            running
                .send_user_text(ThreadId::from_ref("t1"), "close")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_tool_call(
                "tc-1",
                "close_thread",
                serde_json::json!({"thread_id": "t1"}),
            );
            ctrl.finish();
            collect_until_finished(&mut rx).await;
            wait_idle(&mut running).await;
            assert!(running.is_idle());
        })
        .await;
}

/// Thread reports arriving while waiting for a non-passive async tool result
/// are deferred until the tool result is processed.
#[tokio::test(flavor = "current_thread")]
async fn thread_report_deferred_during_async_tool_wait() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (running, mut rx, mut ctrl, _conv) = start_system(vec![Box::new(AsyncTool)], None);

            // 1. User sends input, model calls async_tool.
            running
                .send_user_text(ThreadId::from_ref("t1"), "do async")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_tool_call("tc-async", "async_tool", serde_json::json!({}));
            ctrl.finish();
            collect_until_finished(&mut rx).await;

            // 2. While waiting for the tool result, a thread report arrives.
            running
                .send(
                    InputMessage {
                        content: InputMessageContent::User(UserContent::ToolResult(
                            infinity_provider_protocol::message::ToolResult {
                                id: String::new(),
                                call_id: None,
                                content: vec![
                                    infinity_provider_protocol::message::ToolResultContent::Text(
                                        infinity_provider_protocol::message::Text {
                                            text: "Report from child thread: progress update"
                                                .into(),
                                        },
                                    ),
                                ],
                            },
                        )),
                        group_id: "t1".into(),
                        metadata: None,
                        synthetic: Some(SyntheticKind::Tagged(TaggedSyntheticKind::ThreadReport {
                            tool_call_id: "tc-async".into(),
                            child_thread_id: "child-1".into(),
                            closed: false,
                        })),
                        display_as: None,
                        subscription: false,
                    },
                    "report-1",
                )
                .await;
            for _ in 0..4 {
                tokio::task::yield_now().await;
            }

            // 3. The thread report must not have triggered a completion.
            assert!(
                ctrl.try_next_request().is_none(),
                "thread report should not trigger completion while waiting for async tool"
            );

            // 4. The real result arrives; the deferred report is included.
            running
                .send(tool_result_input("t1", "tc-async", "tool done").0, "res-1")
                .await;
            let req2 = ctrl.next_request().await;
            ctrl.send_text("all processed");
            ctrl.finish();
            collect_until_finished(&mut rx).await;

            let texts = tool_result_texts(&req2);
            assert!(texts.iter().any(|t| t.contains("tool done")));
            assert!(texts.iter().any(|t| t.contains("progress update")));
        })
        .await;
}

/// Shutting the system down while a completion is in flight interrupts the
/// completion (stripping trailing reasoning) and waits for every thread
/// driver to flush pending history items before the router task returns.
/// A tool result the model has already produced output for is validated and
/// must be persisted together with the partial output.
#[tokio::test(flavor = "current_thread")]
async fn shutdown_persists_model_validated_tool_result() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (running, mut rx, mut ctrl, conv) = start_system(vec![Box::new(AsyncTool)], None);

            // 1. User input → model issues an async tool call.
            running
                .send_user_text(ThreadId::from_ref("t1"), "do something")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_tool_call("tc-1", "async_tool", serde_json::json!({}));
            ctrl.finish();
            collect_until_finished(&mut rx).await;

            // 2. The tool result arrives → the driver starts a new
            //    completion, and the model streams some output for it
            //    (validating the result for persistence).
            running
                .send(
                    tool_result_input("t1", "tc-1", "tool execution result").0,
                    "res-1",
                )
                .await;
            let _req2 = ctrl.next_request().await;
            ctrl.send_text("partial reply");
            loop {
                if let Evt::E(AgentEvent::TextChunk { .. }) = next_evt(&mut rx).await {
                    break;
                }
            }

            // 3. Shut down while the model is mid-response.
            let active_threads = running.active_threads();
            running.shutdown().await;
            assert!(
                active_threads
                    .lock()
                    .expect("bug: active_threads mutex poisoned")
                    .is_empty(),
                "no thread drivers should remain after shutdown"
            );

            // 4. The tool result and the partial output must have been
            //    synced to the store.
            let stored = persisted(&conv, "t1");
            assert!(
                stored.contains("tool execution result"),
                "validated in-flight tool result should be persisted on shutdown; history: {stored}"
            );
            assert!(
                stored.contains("partial reply"),
                "partial model output should be persisted on shutdown; history: {stored}"
            );
        })
        .await;
}

/// Shutting down while the model has produced *no* output for a freshly
/// arrived tool result must not persist that result: the model never
/// validated it, and it could be the oversized input that permanently
/// wedges the thread. The durable state keeps the tool call unanswered
/// (a later user input settles it as interrupted).
#[tokio::test(flavor = "current_thread")]
async fn shutdown_does_not_persist_unvalidated_tool_result() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (running, mut rx, mut ctrl, conv) = start_system(vec![Box::new(AsyncTool)], None);

            running
                .send_user_text(ThreadId::from_ref("t1"), "do something")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_tool_call("tc-1", "async_tool", serde_json::json!({}));
            ctrl.finish();
            collect_until_finished(&mut rx).await;

            // The tool result arrives; the completion is in flight but the
            // model has not produced any output yet.
            running
                .send(
                    tool_result_input("t1", "tc-1", "tool execution result").0,
                    "res-1",
                )
                .await;
            let _req2 = ctrl.next_request().await;

            running.shutdown().await;

            let stored = persisted(&conv, "t1");
            assert!(
                stored.contains("tc-1"),
                "the tool call itself is model output and must be persisted; history: {stored}"
            );
            assert!(
                !stored.contains("tool execution result"),
                "an unvalidated tool result must not be persisted on shutdown; history: {stored}"
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn subscription_event_deferred_during_async_tool_wait() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (running, mut rx, mut ctrl, _conv) = start_system(vec![Box::new(AsyncTool)], None);
            running
                .send_user_text(ThreadId::from_ref("t1"), "do async")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_tool_call("tc-async", "async_tool", serde_json::json!({}));
            ctrl.finish();
            collect_until_finished(&mut rx).await;

            // A subscription event arrives while the tool result is pending.
            running
                .send(
                    subscription_event_input("t1", "tc-async", "sub event data").0,
                    "sub-1",
                )
                .await;
            for _ in 0..4 {
                tokio::task::yield_now().await;
            }
            assert!(
                ctrl.try_next_request().is_none(),
                "deferred event must not trigger a completion"
            );

            // The real result arrives; the deferred event is included after it.
            running
                .send(tool_result_input("t1", "tc-async", "tool done").0, "res-1")
                .await;
            let req2 = ctrl.next_request().await;
            ctrl.send_text("all processed");
            ctrl.finish();
            collect_until_finished(&mut rx).await;

            let texts = tool_result_texts(&req2);
            assert!(texts.iter().any(|t| t.contains("tool done")));
            assert!(texts.iter().any(|t| t.contains("sub event data")));
            assert!(
                !texts.iter().any(|t| t.contains("interrupted")),
                "in-flight tool call must not have been interrupted: {texts:?}"
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn stale_result_does_not_flush_deferred_events_during_async_tool_wait() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (running, mut rx, mut ctrl, _conv) = start_system(vec![Box::new(AsyncTool)], None);
            running
                .send_user_text(ThreadId::from_ref("t1"), "do async")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_tool_call("tc-async", "async_tool", serde_json::json!({}));
            ctrl.finish();
            collect_until_finished(&mut rx).await;

            // A deferrable event and a stale tool result arrive together.
            running
                .send(
                    subscription_event_input("t1", "tc-async", "sub event data").0,
                    "sub-1",
                )
                .await;
            running
                .send(
                    tool_result_input("t1", "tc-stale", "stale result").0,
                    "res-stale",
                )
                .await;
            for _ in 0..6 {
                tokio::task::yield_now().await;
            }
            assert!(
                ctrl.try_next_request().is_none(),
                "stale result must not flush the deferred event"
            );

            running
                .send(tool_result_input("t1", "tc-async", "tool done").0, "res-1")
                .await;
            let req2 = ctrl.next_request().await;
            ctrl.send_text("all processed");
            ctrl.finish();
            collect_until_finished(&mut rx).await;

            let texts = tool_result_texts(&req2);
            assert!(texts.iter().any(|t| t.contains("tool done")));
            assert!(texts.iter().any(|t| t.contains("sub event data")));
            assert!(
                !texts.iter().any(|t| t.contains("interrupted")),
                "in-flight tool call must not have been interrupted: {texts:?}"
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn subscribe_mid_thinking_replays_current_thinking() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (running, mut rx, mut ctrl, _conv) = start_system(vec![], None);
            running
                .send_user_text(ThreadId::from_ref("t1"), "think hard")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_chunk(StreamChunk::ReasoningDelta {
                id: None,
                text: "deep ".into(),
            });
            ctrl.send_chunk(StreamChunk::ReasoningDelta {
                id: None,
                text: "thought".into(),
            });
            // Wait until both chunks have been observed.
            let mut seen = String::new();
            while seen != "deep thought" {
                if let Evt::E(AgentEvent::ThinkingChunk { text }) = next_evt(&mut rx).await {
                    seen.push_str(&text);
                }
            }

            let (sub_tx, mut sub_rx) = mpsc::unbounded_channel();
            running.subscribe(ThreadId::from_ref("t1"), sub_tx).await;
            match next_evt(&mut sub_rx).await {
                Evt::Replay(snapshot) => {
                    assert!(snapshot.in_progress, "completion is in flight");
                    assert_eq!(snapshot.current_thinking.as_deref(), Some("deep thought"));
                }
                other => panic!("expected replay, got {other:?}"),
            }

            // Past the thinking chain, a new subscriber sees no stale thinking.
            ctrl.send_text("the answer");
            loop {
                if let Evt::E(AgentEvent::TextChunk { .. }) = next_evt(&mut rx).await {
                    break;
                }
            }
            let (sub_tx2, mut sub_rx2) = mpsc::unbounded_channel();
            running.subscribe(ThreadId::from_ref("t1"), sub_tx2).await;
            match next_evt(&mut sub_rx2).await {
                Evt::Replay(snapshot) => {
                    assert!(snapshot.in_progress);
                    assert!(snapshot.current_thinking.is_none());
                    // The partial text is visible via the in-flight turn.
                    assert!(matches!(
                        snapshot.history.last(),
                        Some(crate::message::InfinityMessage::Assistant { .. })
                    ));
                }
                other => panic!("expected replay, got {other:?}"),
            }

            ctrl.finish();
            collect_until_finished(&mut rx).await;
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn routes_to_separate_threads() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (mut running, mut rx, mut ctrl, _conv) = start_system(vec![], None);
            running
                .send_user_text(ThreadId::from_ref("t1"), "one")
                .await;
            let _r1 = ctrl.next_request().await;
            ctrl.send_text("first");
            ctrl.finish();
            collect_until_finished(&mut rx).await;

            running
                .send_user_text(ThreadId::from_ref("t2"), "two")
                .await;
            let _r2 = ctrl.next_request().await;
            ctrl.send_text("second");
            ctrl.finish();
            collect_until_finished(&mut rx).await;

            wait_idle(&mut running).await;
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn respawns_driver_after_idle() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (mut running, mut rx, mut ctrl, _conv) = start_system(vec![], None);
            running
                .send_user_text(ThreadId::from_ref("t1"), "hello")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_text("hi");
            ctrl.finish();
            collect_until_finished(&mut rx).await;
            wait_idle(&mut running).await;
            assert!(running.is_idle());

            // A new message respawns the driver; the history is intact.
            running
                .send_user_text(ThreadId::from_ref("t1"), "again")
                .await;
            let req2 = ctrl.next_request().await;
            assert!(req2.chat_history.into_iter().any(|m| {
                if let infinity_provider_protocol::message::Message::User { content } = &m
                    && let Some(UserContent::Text(t)) = content.first()
                {
                    return t.text.contains("hello");
                }
                false
            }));
            ctrl.send_text("welcome back");
            ctrl.finish();
            collect_until_finished(&mut rx).await;
        })
        .await;
}
/// Regression test: a tool result arriving while a compaction child is
/// summarizing must not leave the history with an orphaned tool result whose
/// matching tool call was compacted away. The safe spawn point excludes the
/// trailing unanswered call from the compaction range.
#[tokio::test(flavor = "current_thread")]
async fn compaction_during_tool_call_corrupts_history() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (running, mut _rx, mut ctrl, _conv) =
                start_system(vec![Box::new(AsyncTool)], Some(small_context_entry()));

            // 1. User sends input, model responds with an async tool call and
            //    usage above the compaction threshold.
            running
                .send_user_text(ThreadId::from_ref("t1"), "do something")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_tool_call("tc-1", "async_tool", serde_json::json!({}));
            ctrl.finish_with_usage(high_usage());

            // 2. Compaction triggers. Send the tool result BEFORE the
            //    compaction child finishes (simulating a fast tool execution).
            running
                .send(
                    tool_result_input("t1", "tc-1", "tool execution result").0,
                    "res-1",
                )
                .await;

            // Two model requests arrive (compaction child + parent processing
            // the tool result) in scheduling-dependent order.
            let req2 = ctrl.next_request().await;
            if is_compaction_req(&req2) {
                handle_compaction_child(&mut ctrl, &req2, "Summary of conversation so far");
                let _req3 = ctrl.next_request().await;
                ctrl.send_text("processed tool result");
                ctrl.finish();
            } else {
                ctrl.send_text("processed tool result");
                ctrl.finish();
                let compaction_req = ctrl.next_request().await;
                handle_compaction_child(&mut ctrl, &compaction_req, "Summary of conversation so far");
            }

            // 3. After the compaction is applied, trigger a model call so
            //    we can inspect the history.
            running
                .send_user_text(ThreadId::from_ref("t1"), "what happened?")
                .await;
            let req_final =
                tokio::time::timeout(std::time::Duration::from_secs(5), ctrl.next_request())
                    .await
                    .expect("timed out waiting for final model request");

            let history: Vec<_> = req_final.chat_history.into_iter().collect();
            let has_orphaned_tool_result = history.iter().enumerate().any(|(i, m)| {
                if let infinity_provider_protocol::message::Message::User { content } = m
                    && let Some(UserContent::ToolResult(r)) = content.first()
                    && let Some(infinity_provider_protocol::message::ToolResultContent::Text(t)) = r.content.first()
                    && t.text.contains("tool execution result")
                {
                    !history[..i].iter().any(|prev| {
                        if let infinity_provider_protocol::message::Message::Assistant { content, .. } = prev {
                            content.iter().any(|c| {
                                matches!(c, infinity_provider_protocol::message::AssistantContent::ToolCall(tc) if tc.id == "tc-1")
                            })
                        } else {
                            false
                        }
                    })
                } else {
                    false
                }
            });
            assert!(
                !has_orphaned_tool_result,
                "History is corrupted: tool result has no matching tool_call after compaction. History: {history:#?}"
            );

            ctrl.send_text("all good");
            ctrl.finish();
        })
        .await;
}

/// Regression test for issue #64: after compaction is applied, the tracked
/// context usage must be reset so auto-compaction does not immediately
/// re-trigger on the stale pre-compaction token count.
#[tokio::test(flavor = "current_thread")]
async fn compaction_does_not_retrigger_after_applied() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (mut running, mut _rx, mut ctrl, _conv) =
                start_system(vec![Box::new(AsyncTool)], Some(small_context_entry()));

            // 1. User input → async tool call + high usage → compaction triggers.
            running
                .send_user_text(ThreadId::from_ref("t1"), "do something")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_tool_call("tc-1", "async_tool", serde_json::json!({}));
            ctrl.finish_with_usage(high_usage());

            // 2. The compaction child asks for a summary; close it. This sends
            //    its close report to the parent driver, which is still alive
            //    waiting on the tc-1 tool result.
            let compaction_req = ctrl.next_request().await;
            assert!(is_compaction_req(&compaction_req));
            handle_compaction_child(&mut ctrl, &compaction_req, "Summary of conversation so far");

            // 3. The tool result arrives. The parent applies the compaction
            //    and then processes the tool result. With the bug, the stale
            //    86-token count immediately re-triggers compaction, spawning a
            //    second compaction child whose model request would show up
            //    here.
            running
                .send(
                    tool_result_input("t1", "tc-1", "tool execution result").0,
                    "res-1",
                )
                .await;
            let req = ctrl.next_request().await;
            assert!(
                !is_compaction_req(&req),
                "compaction must not re-trigger after being applied"
            );
            // Finish without usage so the tracked context usage stays at its
            // post-compaction value.
            ctrl.send_text("processed tool result");
            ctrl.finish();

            // 4. With the fix, all drivers wind down. With the bug, a second
            //    compaction child sits waiting on the mock model forever and
            //    the system never idles.
            wait_idle(&mut running).await;
            for _ in 0..100 {
                tokio::task::yield_now().await;
            }
            assert!(
                ctrl.try_next_request().is_none(),
                "no further model requests should be made after compaction is applied"
            );
        })
        .await;
}

/// Reasoning generated while a compaction is in flight — after the
/// compaction thread was spawned, before its summary is applied — lands past
/// the cutoff, so it survives compaction, but it was produced under the old
/// prefix: once the compaction is applied, it must not be sent to the model
/// again (the provider would reject its signature).
#[tokio::test(flavor = "current_thread")]
async fn reasoning_from_while_compaction_was_in_flight_is_not_replayed() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (running, mut rx, mut ctrl, _conv) =
                start_system(vec![Box::new(AsyncTool)], Some(small_context_entry()));
            let signatures = |req: &infinity_provider_protocol::CompletionRequest| -> Vec<String> {
                req.chat_history
                    .iter()
                    .flat_map(|m| match m {
                        infinity_provider_protocol::message::Message::Assistant { content } => {
                            content.clone()
                        }
                        _ => vec![],
                    })
                    .filter_map(|c| match c {
                        infinity_provider_protocol::message::AssistantContent::Reasoning(r) => {
                            r.first_signature().map(str::to_owned)
                        }
                        _ => None,
                    })
                    .collect()
            };

            // 1. High usage with a pending async call triggers compaction;
            //    the compaction thread is spawned at a cutoff before tc-1.
            running
                .send_user_text(ThreadId::from_ref("t1"), "do something")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_tool_call("tc-1", "async_tool", serde_json::json!({}));
            ctrl.finish_with_usage(high_usage());

            // 2. While the compaction thread runs (its first round ends
            //    without closing), the parent processes tc-1's result and
            //    reasons under the still-uncompacted view.
            running
                .send(
                    tool_result_input("t1", "tc-1", "tool execution result").0,
                    "res-1",
                )
                .await;
            let mut compaction_child = None;
            let mut parent_round_done = false;
            while compaction_child.is_none() || !parent_round_done {
                let req = ctrl.next_request().await;
                if is_compaction_req(&req) {
                    compaction_child = Some(find_compaction_child_id(&req));
                    ctrl.send_text("still summarizing");
                    ctrl.finish();
                } else {
                    ctrl.send_chunk(StreamChunk::Reasoning(
                        infinity_provider_protocol::message::Reasoning::new_with_signature(
                            "thinking while compaction is in flight",
                            Some("sig-in-flight".to_owned()),
                        ),
                    ));
                    ctrl.send_tool_call("tc-2", "async_tool", serde_json::json!({}));
                    ctrl.finish();
                    parent_round_done = true;
                }
            }

            // 3. The compaction thread closes; the parent applies it.
            let child_id = compaction_child.expect("compaction thread spawned");
            running
                .send_user_text(ThreadId::from_ref(&child_id), "finish up")
                .await;
            let req = ctrl.next_request().await;
            handle_compaction_child(&mut ctrl, &req, "summary of the work so far");
            loop {
                if let Evt::E(AgentEvent::CompactionApplied) = next_evt(&mut rx).await {
                    break;
                }
            }

            // 4. The next request is headed by the summary and still has the
            //    tail (tc-2), but not the reasoning bound to the old prefix.
            running
                .send(
                    tool_result_input("t1", "tc-2", "second tool result").0,
                    "res-2",
                )
                .await;
            let req = ctrl.next_request().await;
            let history = serde_json::to_string(&req.chat_history).expect("serialize history");
            assert!(history.contains("summary of the work so far"), "{history}");
            assert!(history.contains("tc-2"), "the tail is kept: {history}");
            assert!(
                signatures(&req).is_empty(),
                "stale reasoning replayed: {:?}",
                signatures(&req)
            );
            ctrl.send_text("done");
            ctrl.finish();
        })
        .await;
}

/// Snapshot of what a compacted thread persists — the formats that must stay
/// stable across upgrades: the recorded system prompt, reasoning stamped
/// with the watermark it was generated under (uncompacted before the
/// compaction, compacted after), and the compaction entry carrying its
/// summary and system prompt snapshot.
#[tokio::test(flavor = "current_thread")]
async fn persisted_log_after_compaction() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (mut running, mut rx, mut ctrl, conv) =
                start_system(vec![Box::new(AsyncTool)], Some(small_context_entry()));
            let reasoning = |text: &str, sig: &str| {
                StreamChunk::Reasoning(
                    infinity_provider_protocol::message::Reasoning::new_with_signature(
                        text,
                        Some(sig.to_owned()),
                    ),
                )
            };

            // Reasoning under the uncompacted view, then high usage with a
            // pending async call: auto-compaction triggers and is applied.
            running
                .send_user_text(ThreadId::from_ref("t1"), "do something")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_chunk(reasoning("thinking before compaction", "sig-before"));
            ctrl.send_tool_call("tc-1", "async_tool", serde_json::json!({}));
            ctrl.finish_with_usage(high_usage());
            let compaction_req = ctrl.next_request().await;
            assert!(is_compaction_req(&compaction_req));
            handle_compaction_child(&mut ctrl, &compaction_req, "summary of the work so far");
            loop {
                if let Evt::E(AgentEvent::CompactionApplied) = next_evt(&mut rx).await {
                    break;
                }
            }

            // Reasoning under the compacted view.
            running
                .send(
                    tool_result_input("t1", "tc-1", "tool execution result").0,
                    "res-1",
                )
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_chunk(reasoning("thinking after compaction", "sig-after"));
            ctrl.send_text("done");
            ctrl.finish();
            wait_idle(&mut running).await;

            let messages: Vec<_> = conv
                .thread_messages(ThreadId::from_ref("t1"))
                .unwrap_or_default()
                .into_iter()
                .map(|(message, _)| message)
                .collect();
            let compactions = conv.thread_compaction_summaries(ThreadId::from_ref("t1"));
            insta::assert_json_snapshot!(
                "persisted_log_after_compaction",
                serde_json::json!({ "messages": messages, "compactions": compactions }),
                {
                    ".messages[].text" => "[system prompt]",
                    ".compactions[].system_prompt" => "[system prompt]",
                }
            );
        })
        .await;
}

/// Regression test for two bugs from moving compaction onto the compaction
/// thread's close report (formerly a separate `CompactionComplete` input):
///
/// * the report must not be deferred behind the thread's pending tool call —
///   it is bookkeeping, not an event for the model, and later inputs must see
///   the compacted view;
/// * once applied, auto-compaction must be re-armed for the same (still
///   running) driver — it was only reset by `CompactionComplete`, so the
///   thread never auto-compacted again.
#[tokio::test(flavor = "current_thread")]
async fn auto_compaction_rearms_after_compaction_is_applied() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (running, mut rx, mut ctrl, _conv) =
                start_system(vec![Box::new(AsyncTool)], Some(small_context_entry()));

            // 1. High usage with a pending async call (keeps the driver alive)
            //    triggers a first compaction, which is applied.
            running
                .send_user_text(ThreadId::from_ref("t1"), "do something")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_tool_call("tc-1", "async_tool", serde_json::json!({}));
            ctrl.finish_with_usage(high_usage());
            let compaction_req = ctrl.next_request().await;
            assert!(is_compaction_req(&compaction_req));
            handle_compaction_child(&mut ctrl, &compaction_req, "first summary");
            loop {
                if let Evt::E(AgentEvent::CompactionApplied) = next_evt(&mut rx).await {
                    break;
                }
            }

            // 2. The next round reports fresh high usage (again with a pending
            //    call, so it is the same driver): a second compaction must
            //    trigger.
            running
                .send(
                    tool_result_input("t1", "tc-1", "tool execution result").0,
                    "res-1",
                )
                .await;
            let req = ctrl.next_request().await;
            assert!(!is_compaction_req(&req));
            ctrl.send_tool_call("tc-2", "async_tool", serde_json::json!({}));
            ctrl.finish_with_usage(high_usage());
            let second =
                tokio::time::timeout(std::time::Duration::from_secs(5), ctrl.next_request())
                    .await
                    .expect("a second compaction should be triggered");
            assert!(is_compaction_req(&second), "expected a compaction request");
            handle_compaction_child(&mut ctrl, &second, "second summary");
        })
        .await;
}

/// Regression test: a second compaction on the same (still-loaded) thread
/// after a prior compaction must compute the safe spawn point against
/// absolute store orders, not in-memory indices. The compaction child's
/// inherited history must include everything before the pending tool call and
/// exclude the call itself.
#[tokio::test(flavor = "current_thread")]
async fn second_compaction_during_tool_call_after_prior_compaction() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (running, mut rx, mut ctrl, _conv) =
                start_system(vec![Box::new(AsyncTool)], Some(small_context_entry()));

            // ── FIRST ROUND: text response + compaction (no tool call) ──
            running
                .send_user_text(ThreadId::from_ref("t1"), "first message")
                .await;
            let _req1 = ctrl.next_request().await;
            ctrl.send_text("first response");
            ctrl.finish_with_usage(high_usage());

            let compaction_req1 = ctrl.next_request().await;
            assert!(is_compaction_req(&compaction_req1));
            handle_compaction_child(&mut ctrl, &compaction_req1, "Summary of first round");

            // Build more history after the first compaction.
            running
                .send_user_text(ThreadId::from_ref("t1"), "second message")
                .await;
            let _req2 = ctrl.next_request().await;
            ctrl.send_text("second response");
            ctrl.finish();
            wait_for_round_containing(&mut rx, "second response").await;

            running
                .send_user_text(ThreadId::from_ref("t1"), "third message")
                .await;
            let _req3 = ctrl.next_request().await;
            ctrl.send_text("third response");
            ctrl.finish();
            wait_for_round_containing(&mut rx, "third response").await;

            // ── SECOND ROUND: tool call + compaction after prior compaction ──
            running
                .send_user_text(ThreadId::from_ref("t1"), "fourth message")
                .await;
            let _req4 = ctrl.next_request().await;
            ctrl.send_tool_call("tc-2", "async_tool", serde_json::json!({}));
            ctrl.finish_with_usage(high_usage());
            // Let the round complete (and queue the compaction trigger) so the
            // tool result below arrives while the call is still pending.
            collect_until_finished(&mut rx).await;

            // Send tool result before the compaction child finishes.
            running
                .send(
                    tool_result_input("t1", "tc-2", "second tool result").0,
                    "res-2",
                )
                .await;

            let req_c = ctrl.next_request().await;
            let compaction_child_req = if is_compaction_req(&req_c) {
                let r = req_c;
                handle_compaction_child(&mut ctrl, &r, "Summary of second round");
                let _req_d = ctrl.next_request().await;
                ctrl.send_text("processed second tool");
                ctrl.finish();
                r
            } else {
                ctrl.send_text("processed second tool");
                ctrl.finish();
                let req_d = ctrl.next_request().await;
                handle_compaction_child(&mut ctrl, &req_d, "Summary of second round");
                req_d
            };

            // The compaction child inherits everything before the pending
            // tool call ("fourth message" included, tc-2 excluded).
            insta::assert_json_snapshot!(
                "second_compaction_child_history",
                compaction_child_req.chat_history,
                {
                    "[].content[].id" => "[id]",
                    "[].content[].content[].text" => insta::dynamic_redaction(|value, _| {
                        let s = value.as_str().unwrap_or("");
                        if s.contains("compaction thread") {
                            insta::internals::Content::String("[compaction_instructions]".into())
                        } else {
                            value
                        }
                    })
                }
            );
        })
        .await;
}

/// Regression test for issue #31: compaction spawned inside a child thread
/// must account for ancestor messages when computing the safe spawn point;
/// otherwise the grandchild panics loading history.
#[tokio::test(flavor = "current_thread")]
async fn compaction_inside_child_thread_does_not_panic() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (running, mut rx, mut ctrl, _conv) =
                start_system(vec![Box::new(AsyncTool)], Some(small_context_entry()));

            // ── Build root history ──
            running
                .send_user_text(ThreadId::from_ref("root"), "root message one")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_text("root response one");
            ctrl.finish();
            wait_for_round_containing(&mut rx, "root response one").await;

            running
                .send_user_text(ThreadId::from_ref("root"), "root message two")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_text("root response two");
            ctrl.finish();
            wait_for_round_containing(&mut rx, "root response two").await;

            // ── Spawn a child thread from root ──
            running
                .send_user_text(ThreadId::from_ref("root"), "spawn a child")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_tool_call(
                "tc-spawn",
                "spawn_thread",
                serde_json::json!({
                    "instructions": "do child work",
                    "child_of": ["root"]
                }),
            );
            ctrl.finish();

            // Parent loops back after the sync spawn — extract the child id.
            let parent_followup = ctrl.next_request().await;
            let child_thread_id = tool_result_texts(&parent_followup)
                .iter()
                .find_map(|t| {
                    let after =
                        t.strip_prefix("Child thread is successfully spawned and has ID: ")?;
                    Some(after.split('.').next()?.to_owned())
                })
                .expect("should find child thread ID in spawn result");
            ctrl.send_text("ok, child spawned");
            ctrl.finish();

            // ── Child thread gets its first model call ──
            let _child_req = ctrl.next_request().await;
            ctrl.send_text("child first response");
            ctrl.finish();
            wait_for_round_containing(&mut rx, "child first response").await;

            // ── Another round in the child: tool call + high usage triggers
            //    compaction inside the child thread. ──
            running
                .send_user_text(ThreadId::from_ref(&child_thread_id), "child follow-up")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_tool_call("tc-child", "async_tool", serde_json::json!({}));
            ctrl.finish_with_usage(high_usage());
            // Let the round complete (and queue the compaction trigger) so the
            // tool result below arrives while the call is still pending.
            collect_until_finished(&mut rx).await;

            // Send tool result before compaction completes.
            running
                .send(
                    tool_result_input(&child_thread_id, "tc-child", "async tool result").0,
                    "res-child",
                )
                .await;

            // Two model requests arrive (compaction grandchild + child
            // processing the tool result) in scheduling-dependent order.
            let req_a = ctrl.next_request().await;
            let compaction_req = if is_compaction_req(&req_a) {
                handle_compaction_child(&mut ctrl, &req_a, "Summary of child work");
                let _req_b = ctrl.next_request().await;
                ctrl.send_text("processed tool result");
                ctrl.finish();
                req_a
            } else {
                ctrl.send_text("processed tool result");
                ctrl.finish();
                let req_b = ctrl.next_request().await;
                handle_compaction_child(&mut ctrl, &req_b, "Summary of child work");
                req_b
            };

            insta::assert_json_snapshot!(
                "issue31_compaction_child_history",
                compaction_req.chat_history,
                {
                    "[].content[].id" => "[id]",
                    "[].content[].content[].text" => insta::dynamic_redaction(|value, _| {
                        let s = value.as_str().unwrap_or("");
                        if s.contains("compaction thread") {
                            insta::internals::Content::String("[compaction_instructions]".into())
                        } else if s.contains("INSIDE the thread") {
                            insta::internals::Content::String("[spawn_instructions]".into())
                        } else {
                            value
                        }
                    })
                }
            );

            // ── After compaction applies, inspect the child's history ──
            // The compaction thread's close report reaches the child
            // asynchronously; wait until the child has applied it, and until
            // its "processed tool result" round is consumed (sending more
            // text earlier would interrupt that round).
            let (mut applied, mut saw_text, mut processed) = (false, false, false);
            while !(applied && processed) {
                match next_evt(&mut rx).await {
                    Evt::E(AgentEvent::CompactionApplied) => applied = true,
                    Evt::E(AgentEvent::TextChunk { text }) if text == "processed tool result" => {
                        saw_text = true;
                    }
                    Evt::E(AgentEvent::CompletionFinished { .. }) if saw_text => processed = true,
                    _ => {}
                }
            }

            running
                .send_user_text(
                    ThreadId::from_ref(&child_thread_id),
                    "message after compaction",
                )
                .await;
            let post_compaction_req =
                tokio::time::timeout(std::time::Duration::from_secs(5), ctrl.next_request())
                    .await
                    .expect("child should respond after compaction");

            insta::assert_json_snapshot!(
                "issue31_post_compaction_history",
                post_compaction_req.chat_history,
                {
                    "[].content[].id" => "[id]",
                }
            );

            ctrl.send_text("done");
            ctrl.finish();
        })
        .await;
}

// ═══════════════════════════════════════════════════════════════════════
// Oversized-input / persistence-safety driver tests
// ═══════════════════════════════════════════════════════════════════════

/// The messages persisted for a thread, debug-formatted for asserts.
fn persisted(conv: &crate::stores::InMemoryConversationStore, thread_id: &str) -> String {
    format!(
        "{:?}",
        conv.thread_messages(ThreadId::from_ref(thread_id))
            .unwrap_or_default()
    )
}

/// Interrupting a request that produced no model output yet must not
/// persist the interrupted input — but the input stays in memory and is
/// re-sent (together with the interrupting message) on the next round.
/// Everything persists once the model produces output for it.
#[tokio::test(flavor = "current_thread")]
async fn interrupt_before_output_persists_nothing_until_model_output() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (mut running, mut rx, mut ctrl, conv) = start_system(vec![], None);

            // Message A: request goes out, model never answers.
            running
                .send_user_text(ThreadId::from_ref("t1"), "first message")
                .await;
            let _req1 = ctrl.next_request().await;

            // Message B interrupts before any output.
            running
                .send_user_text(ThreadId::from_ref("t1"), "second message")
                .await;
            let req2 = ctrl.next_request().await;

            // Nothing persisted yet: the model never validated A (it could
            // be the poison input blowing up the context window).
            let stored = persisted(&conv, "t1");
            assert!(
                !stored.contains("first message"),
                "interrupted input must not be persisted before model output; store: {stored}"
            );

            // But A is still in memory: the retry request carries A and B.
            let history = format!("{:?}", req2.chat_history);
            assert!(
                history.contains("first message") && history.contains("second message"),
                "the retry must include both inputs; history: {history}"
            );

            ctrl.send_text("model reply");
            ctrl.finish();
            collect_until_finished(&mut rx).await; // interrupted round 1
            collect_until_finished(&mut rx).await; // round 2
            wait_idle(&mut running).await;

            // Model output validated everything: now it all persists.
            let stored = persisted(&conv, "t1");
            assert!(
                stored.contains("first message")
                    && stored.contains("second message")
                    && stored.contains("model reply"),
                "validated inputs and output must be persisted; store: {stored}"
            );
        })
        .await;
}

/// End-to-end oversized tool result recovery: the result is replaced with a
/// placeholder and retried; if the placeholder still overflows, the step
/// errors out *without* persisting the poison result, keeping the call
/// answered in memory as "interrupted by user" — so a later user input just
/// works and the thread never hangs.
#[tokio::test(flavor = "current_thread")]
async fn oversized_tool_result_never_wedges_the_thread() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            use infinity_provider_protocol::{CompletionError, ErrorClass};

            let (mut running, mut rx, mut ctrl, conv) =
                start_system(vec![Box::new(AsyncTool)], None);

            // Round 1: the model calls an async tool.
            running
                .send_user_text(ThreadId::from_ref("t1"), "use the tool")
                .await;
            let _req1 = ctrl.next_request().await;
            ctrl.send_tool_call("tc-1", "async_tool", serde_json::json!({}));
            ctrl.finish();
            collect_until_finished(&mut rx).await;

            // The tool result is enormous: the model reports an overflow.
            running
                .send(
                    tool_result_input("t1", "tc-1", "HUGE TOOL RESULT").0,
                    "res-1",
                )
                .await;
            let _req2 = ctrl.next_request().await;
            ctrl.send_error(CompletionError::provider(
                ErrorClass::ContextOverflow,
                "input is too long for the model",
            ));
            ctrl.drop_stream();

            // Core retries with the placeholder result...
            let req3 = tokio::time::timeout(std::time::Duration::from_secs(5), ctrl.next_request())
                .await
                .expect("core should retry with a placeholder tool result");
            let history = format!("{:?}", req3.chat_history);
            assert!(
                !history.contains("HUGE TOOL RESULT"),
                "retry must not resend the oversized result; history: {history}"
            );
            assert!(
                history.contains(crate::event_processor::TOOL_RESULT_TOO_LARGE_PLACEHOLDER),
                "retry must answer the call with the placeholder; history: {history}"
            );

            // ...which still overflows: the step gives up.
            ctrl.send_error(CompletionError::provider(
                ErrorClass::ContextOverflow,
                "input is too long for the model",
            ));
            ctrl.drop_stream();
            collect_until_finished(&mut rx).await;

            // The poison result must not have been persisted.
            let stored = persisted(&conv, "t1");
            assert!(
                !stored.contains("HUGE TOOL RESULT"),
                "the oversized result must not be persisted; store: {stored}"
            );

            // A later user input settles the stranded call and the thread
            // keeps working.
            running
                .send_user_text(ThreadId::from_ref("t1"), "are you alive?")
                .await;
            let req4 = tokio::time::timeout(std::time::Duration::from_secs(5), ctrl.next_request())
                .await
                .expect("a later user input must reach the model (no permanent hang)");
            let history = format!("{:?}", req4.chat_history);
            assert!(
                history.contains(crate::message::TOOL_CALL_INTERRUPTED_TEXT),
                "the call must stay answered (settled as interrupted); history: {history}"
            );
            assert!(
                !history.contains(crate::event_processor::TOOL_RESULT_TOO_LARGE_PLACEHOLDER),
                "a 'too large' note would mislead the model; history: {history}"
            );
            assert!(
                !history.contains("HUGE TOOL RESULT"),
                "the poison result must be gone from the model-facing history"
            );
            ctrl.send_text("alive and well");
            ctrl.finish();
            let texts = collect_until_finished(&mut rx).await;
            assert_eq!(texts, vec!["alive and well"]);
            wait_idle(&mut running).await;
        })
        .await;
}

/// Reboot recovery: a session dies while a tool call is still waiting for
/// its result, so the durable store ends on the unanswered tool *call* and
/// nothing is journaled for it. When a fresh session boots from that store
/// and user input arrives, the stranded call must be settled with an
/// interrupt (rendered to the model as an "interrupted" result) and the
/// thread must keep working.
#[tokio::test(flavor = "current_thread")]
async fn rebooted_session_settles_persisted_unanswered_tool_call() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            use super::AgentSystemBuilder;
            use crate::stores::{InMemoryConversationStore, InMemoryStateStore};

            let conv = InMemoryConversationStore::new();
            let state = InMemoryStateStore::new();

            // ── Session 1: the model calls a tool; the session shuts down
            // before the result ever arrives. ──
            let (model1, mut ctrl1) = model_source(None);
            let (tx1, mut rx1) = mpsc::unbounded_channel();
            let running1 = AgentSystemBuilder::new_local(conv.clone(), state.clone(), model1)
                .tools(vec![Box::new(AsyncTool) as Box<dyn Tool<ChannelSender>>])
                .start_with_observer(move |_thread_id| TestObserver { tx: tx1.clone() });
            running1
                .send_user_text(ThreadId::from_ref("t1"), "do something")
                .await;
            let _req1 = ctrl1.next_request().await;
            ctrl1.send_tool_call("tc-1", "async_tool", serde_json::json!({}));
            ctrl1.finish();
            collect_until_finished(&mut rx1).await;
            running1.shutdown().await;

            // Durable state ends on the unanswered tool call.
            let stored = persisted(&conv, "t1");
            assert!(
                stored.contains("tc-1") && !stored.contains("ToolResult"),
                "store must end on the unanswered call; store: {stored}"
            );

            // ── Session 2: boots from the same stores. ──
            let (model2, mut ctrl2) = model_source(None);
            let (tx2, mut rx2) = mpsc::unbounded_channel();
            let mut running2 = AgentSystemBuilder::new_local(conv.clone(), state.clone(), model2)
                .tools(vec![Box::new(AsyncTool) as Box<dyn Tool<ChannelSender>>])
                .start_with_observer(move |_thread_id| TestObserver { tx: tx2.clone() });
            running2
                .send_user_text(ThreadId::from_ref("t1"), "hello again")
                .await;

            // The stranded call is settled before the new input reaches the
            // model.
            let req = ctrl2.next_request().await;
            let history = format!("{:?}", req.chat_history);
            assert!(
                history.contains("Tool call interrupted by user"),
                "reboot + user input must settle the stranded call; history: {history}"
            );
            assert!(history.contains("hello again"), "history: {history}");

            ctrl2.send_text("back online");
            ctrl2.finish();
            let texts = collect_until_finished(&mut rx2).await;
            assert_eq!(texts, vec!["back online"]);
            wait_idle(&mut running2).await;

            // Everything from the recovered round is validated + persisted;
            // the call is settled by an interrupt entry, not a fake result.
            let stored = persisted(&conv, "t1");
            assert!(
                stored.contains("(Interrupt, None)")
                    && !stored.contains("Tool call interrupted by user")
                    && stored.contains("hello again")
                    && stored.contains("back online"),
                "recovered round must persist; store: {stored}"
            );
        })
        .await;
}

/// Reboot recovery when the tool result *had* arrived: the session dies
/// with the result folded into history but not yet validated by model
/// output, so the durable history ends on the call while the journal holds
/// the folded result. A fresh session restores it as the unvalidated tail,
/// so the call is answered by its real result — not settled as interrupted
/// — and the next round validates and commits both.
#[tokio::test(flavor = "current_thread")]
async fn rebooted_session_restores_folded_tool_result() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            use super::AgentSystemBuilder;
            use crate::stores::{InMemoryConversationStore, InMemoryStateStore};
            use crate::traits::ConversationStore;

            let conv = InMemoryConversationStore::new();
            let state = InMemoryStateStore::new();

            // ── Session 1: the tool's result arrives, the model is invoked
            // with it, and the session shuts down before any output. ──
            let (model1, mut ctrl1) = model_source(None);
            let (tx1, mut rx1) = mpsc::unbounded_channel();
            let running1 = AgentSystemBuilder::new_local(conv.clone(), state.clone(), model1)
                .tools(vec![Box::new(AsyncTool) as Box<dyn Tool<ChannelSender>>])
                .start_with_observer(move |_thread_id| TestObserver { tx: tx1.clone() });
            running1
                .send_user_text(ThreadId::from_ref("t1"), "do something")
                .await;
            let _req1 = ctrl1.next_request().await;
            ctrl1.send_tool_call("tc-1", "async_tool", serde_json::json!({}));
            ctrl1.finish();
            collect_until_finished(&mut rx1).await;
            running1
                .send(
                    tool_result_input("t1", "tc-1", "the real result").0,
                    "res-1",
                )
                .await;
            let _req2 = ctrl1.next_request().await;
            running1.shutdown().await;

            // Committed history ends on the call; the result is journaled as
            // folded, not committed.
            let stored = persisted(&conv, "t1");
            assert!(
                stored.contains("tc-1") && !stored.contains("the real result"),
                "store: {stored}"
            );
            let pending = conv
                .pending_inputs(ThreadId::from_ref("t1"))
                .await
                .expect("pending");
            assert_eq!(pending.folded.len(), 1, "{pending:?}");

            // ── Session 2 ──
            let (model2, mut ctrl2) = model_source(None);
            let (tx2, mut rx2) = mpsc::unbounded_channel();
            let mut running2 = AgentSystemBuilder::new_local(conv.clone(), state.clone(), model2)
                .tools(vec![Box::new(AsyncTool) as Box<dyn Tool<ChannelSender>>])
                .start_with_observer(move |_thread_id| TestObserver { tx: tx2.clone() });
            running2
                .send_user_text(ThreadId::from_ref("t1"), "hello again")
                .await;

            let req = ctrl2.next_request().await;
            let texts = tool_result_texts(&req);
            assert_eq!(
                texts,
                vec!["the real result".to_owned()],
                "the restored result answers the call: {:?}",
                req.chat_history
            );
            assert!(format!("{:?}", req.chat_history).contains("hello again"));

            ctrl2.send_text("back online");
            ctrl2.finish();
            collect_until_finished(&mut rx2).await;
            wait_idle(&mut running2).await;

            let stored = persisted(&conv, "t1");
            assert!(
                stored.contains("the real result")
                    && stored.contains("hello again")
                    && stored.contains("back online")
                    && !stored.contains("Interrupt"),
                "the recovered round persists the result, not an interrupt: {stored}"
            );
            assert!(
                conv.pending_inputs(ThreadId::from_ref("t1"))
                    .await
                    .expect("pending")
                    .is_empty()
            );
        })
        .await;
}

/// Variant of the interrupt test where the retry round overflows the
/// context. User text has no safe placeholder substitute, so the only
/// possible reaction is to drop the pending inputs — and when inputs are
/// dropped the step must *stop* (no blind retry: the user clearly wants to
/// say something, and silently re-running without their words would be
/// worse). The thread stays usable for the next input.
#[tokio::test(flavor = "current_thread")]
async fn overflow_after_interrupt_drops_user_inputs_and_stops() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            use infinity_provider_protocol::{CompletionError, ErrorClass};

            let (mut running, mut rx, mut ctrl, conv) = start_system(vec![], None);

            // Message A: request goes out, model never answers.
            running
                .send_user_text(ThreadId::from_ref("t1"), "first message")
                .await;
            let _req1 = ctrl.next_request().await;

            // Message B interrupts; the retry carries A and B...
            running
                .send_user_text(ThreadId::from_ref("t1"), "second message")
                .await;
            let req2 = ctrl.next_request().await;
            let history = format!("{:?}", req2.chat_history);
            assert!(history.contains("first message") && history.contains("second message"));

            // ...and overflows the context.
            ctrl.send_error(CompletionError::provider(
                ErrorClass::ContextOverflow,
                "input is too long for the model",
            ));
            ctrl.drop_stream();

            // The step surfaces the drop and stops — dropping inputs must
            // never be followed by a silent retry. (The first
            // CompletionFinished belongs to the interrupted round; the
            // overflow happens in the second.)
            let mut saw_drop_info = false;
            let mut finished_rounds = 0;
            while finished_rounds < 2 {
                match next_evt(&mut rx).await {
                    Evt::E(AgentEvent::Info { text }) if text.contains("too large") => {
                        saw_drop_info = true;
                    }
                    Evt::E(AgentEvent::CompletionFinished { .. }) => finished_rounds += 1,
                    _ => {}
                }
            }
            assert!(
                saw_drop_info,
                "the dropped input must be surfaced to the user"
            );
            wait_idle(&mut running).await;
            assert!(
                ctrl.try_next_request().is_none(),
                "dropping user input must stop the round, not retry it"
            );

            // Nothing was persisted.
            let stored = persisted(&conv, "t1");
            assert!(
                !stored.contains("first message") && !stored.contains("second message"),
                "dropped inputs must not be persisted; store: {stored}"
            );

            // The thread is not wedged: a fresh (smaller) message works, and
            // the dropped inputs are gone from the model-facing history too.
            running
                .send_user_text(ThreadId::from_ref("t1"), "third message")
                .await;
            let req3 = ctrl.next_request().await;
            let history = format!("{:?}", req3.chat_history);
            assert!(
                history.contains("third message")
                    && !history.contains("first message")
                    && !history.contains("second message"),
                "dropped inputs must not be resent; history: {history}"
            );
            ctrl.send_text("hello!");
            ctrl.finish();
            let texts = collect_until_finished(&mut rx).await;
            assert_eq!(texts, vec!["hello!"]);
            wait_idle(&mut running).await;

            let stored = persisted(&conv, "t1");
            assert!(
                stored.contains("third message") && stored.contains("hello!"),
                "the recovered round must persist; store: {stored}"
            );
        })
        .await;
}

/// A `fresh_context: true` spawn creates a child that inherits no parent
/// history: its first model request contains only the synthetic spawn call
/// and the self-contained instructions, none of the parent's messages.
#[tokio::test(flavor = "current_thread")]
async fn fresh_context_spawn_has_no_parent_history() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (running, mut _rx, mut ctrl, _conv) = start_system(vec![], None);

            // Build root history the child must NOT see.
            running
                .send_user_text(ThreadId::from_ref("root"), "root secret message")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_text("root response");
            ctrl.finish();

            // Spawn a fresh-context child.
            running
                .send_user_text(ThreadId::from_ref("root"), "spawn a fresh child")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_tool_call(
                "tc-spawn-fresh",
                "spawn_thread",
                serde_json::json!({
                    "instructions": "summarize the file docs/overview.md",
                    "child_of": ["root"],
                    "fresh_context": true
                }),
            );
            ctrl.finish();

            // Parent loops back after the sync spawn.
            let parent_followup = ctrl.next_request().await;
            assert!(
                tool_result_texts(&parent_followup)
                    .iter()
                    .any(|t| t.contains("Child thread is successfully spawned")),
                "spawn result present in parent follow-up"
            );
            ctrl.send_text("ok, spawned");
            ctrl.finish();

            // The child's first model request: no parent content, only the
            // synthetic spawn call and the fresh instructions.
            let child_req = ctrl.next_request().await;
            let history_json =
                serde_json::to_string(&child_req.chat_history).expect("serialize history");
            assert!(
                !history_json.contains("root secret message"),
                "fresh child must not inherit parent history: {history_json}"
            );
            assert!(
                history_json.contains("summarize the file docs/overview.md"),
                "fresh child sees its instructions: {history_json}"
            );
            assert!(
                history_json.contains("FRESH context"),
                "fresh child gets the fresh-context preamble: {history_json}"
            );
            ctrl.send_text("child done");
            ctrl.finish();
        })
        .await;
}

/// A fresh-context child runs under its tree's frozen system prompt, not the
/// currently configured one: its view excludes the parent's record of the
/// prompt, so `spawn_thread` seeds it — ahead of the seeded spawn call, which
/// must stay the child's `history.last()` for the spawn result to attach.
#[tokio::test(flavor = "current_thread")]
async fn fresh_context_child_keeps_the_trees_frozen_system_prompt() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (running, mut _rx, mut ctrl, conv) = start_system(vec![], None);
            // The tree was started under an older prompt than the one now
            // configured.
            crate::traits::ConversationStore::append_messages(
                &conv,
                ThreadId::from_ref("root"),
                vec![(
                    crate::message::InfinityMessage::SystemPrompt {
                        text: "frozen root prompt".to_owned(),
                    },
                    None,
                )],
            )
            .await
            .expect("record root prompt");

            running
                .send_user_text(ThreadId::from_ref("root"), "spawn a fresh child")
                .await;
            let root_req = ctrl.next_request().await;
            assert_eq!(root_req.preamble.as_deref(), Some("frozen root prompt"));
            ctrl.send_tool_call(
                "tc-spawn-fresh",
                "spawn_thread",
                serde_json::json!({
                    "instructions": "do fresh work",
                    "child_of": ["root"],
                    "fresh_context": true
                }),
            );
            ctrl.finish();
            let _parent_followup = ctrl.next_request().await;
            ctrl.send_text("ok, spawned");
            ctrl.finish();

            // The child's first request: the tree's prompt, and the spawn
            // result attached to the spawn call (its instructions are there).
            let child_req = ctrl.next_request().await;
            assert_eq!(child_req.preamble.as_deref(), Some("frozen root prompt"));
            let history_json =
                serde_json::to_string(&child_req.chat_history).expect("serialize history");
            assert!(history_json.contains("do fresh work"), "{history_json}");
            ctrl.send_text("child done");
            ctrl.finish();
        })
        .await;
}

/// An inheriting grandchild sees its fresh parent's context, but nothing
/// from before the fresh-context boundary: t1 → fresh t2 → inheriting t3.
#[tokio::test(flavor = "current_thread")]
async fn nested_spawn_inherits_only_fresh_parent_context() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (mut running, mut _rx, mut ctrl, _conv) = start_system(vec![], None);

            running
                .send_user_text(ThreadId::from_ref("t1"), "t1 private user message")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_text("t1 private assistant response");
            ctrl.finish();
            wait_idle(&mut running).await;

            running
                .send_user_text(ThreadId::from_ref("t1"), "spawn a fresh child")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_tool_call(
                "tc-spawn-t2",
                "spawn_thread",
                serde_json::json!({
                    "instructions": "t2 independent task",
                    "child_of": ["t1"],
                    "fresh_context": true
                }),
            );
            ctrl.finish();

            let root_followup = ctrl.next_request().await;
            let t2 = tool_result_texts(&root_followup)
                .iter()
                .find_map(|text| {
                    let after =
                        text.strip_prefix("Child thread is successfully spawned and has ID: ")?;
                    Some(after.split('.').next()?.to_owned())
                })
                .expect("should find t2 ID in spawn result");
            ctrl.send_text("t1 spawned t2");
            ctrl.finish();

            let _child_req = ctrl.next_request().await;
            ctrl.send_text("t2 findings to share with descendants");
            ctrl.finish();
            wait_idle(&mut running).await;

            running
                .send_user_text(
                    ThreadId::from_ref(&t2),
                    "t2 follow-up: delegate the next step",
                )
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_tool_call(
                "tc-spawn-t3",
                "spawn_thread",
                serde_json::json!({
                    "instructions": "t3 continue using t2 findings",
                    "child_of": ["t1", t2],
                    "fresh_context": false
                }),
            );
            ctrl.finish();

            let _child_followup = ctrl.next_request().await;
            ctrl.send_text("t2 spawned t3");
            ctrl.finish();

            let grandchild_req = ctrl.next_request().await;
            let history =
                serde_json::to_string(&grandchild_req.chat_history).expect("serialize t3 history");
            assert!(
                !history.contains("t1 private user message")
                    && !history.contains("t1 private assistant response"),
                "t3 must not inherit t1 context across the fresh boundary: {history}"
            );
            assert!(
                history.contains("t2 independent task")
                    && history.contains("t2 findings to share with descendants")
                    && history.contains("t2 follow-up: delegate the next step"),
                "t3 must inherit t2 instructions and conversation: {history}"
            );
            assert!(
                tool_result_texts(&grandchild_req)
                    .iter()
                    .any(|text| text.contains("t3 continue using t2 findings")),
                "t3 must receive its own spawn instructions: {history}"
            );
            ctrl.send_text("t3 done");
            ctrl.finish();
            wait_idle(&mut running).await;
        })
        .await;
}

/// Reproduction: a child thread parked on `sleep_until_event_or_input`
/// receives a parent message, but the provider fails the completion with a
/// fatal error (e.g. expired auth). Once the provider recovers, a later
/// parent message must still reach the child.
#[tokio::test(flavor = "current_thread")]
async fn parent_message_after_fatal_error_still_reaches_sleeping_child() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (mut running, mut _rx, mut ctrl, _conv) = start_system(vec![], None);

            // ── Spawn a child thread from the root ──
            running
                .send_user_text(ThreadId::from_ref("root"), "spawn a child")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_tool_call(
                "tc-spawn",
                "spawn_thread",
                serde_json::json!({
                    "instructions": "wait for my messages",
                    "child_of": ["root"]
                }),
            );
            ctrl.finish();

            // Parent loops back after the sync spawn — extract the child id.
            let parent_followup = ctrl.next_request().await;
            let child_thread_id = tool_result_texts(&parent_followup)
                .iter()
                .find_map(|t| {
                    let after =
                        t.strip_prefix("Child thread is successfully spawned and has ID: ")?;
                    Some(after.split('.').next()?.to_owned())
                })
                .expect("should find child thread ID in spawn result");
            ctrl.send_text("ok, child spawned");
            ctrl.finish();

            // ── Child's first round: it goes to sleep ──
            let child_req = ctrl.next_request().await;
            assert!(
                format!("{:?}", child_req.chat_history).contains("INSIDE the thread"),
                "expected the child's seed round"
            );
            ctrl.send_tool_call(
                "tc-sleep",
                "sleep_until_event_or_input",
                serde_json::json!({}),
            );
            ctrl.finish();

            // ── Parent sends a message to the sleeping child ──
            running
                .send_user_text(ThreadId::from_ref("root"), "message the child")
                .await;
            let _parent_req = ctrl.next_request().await;
            ctrl.send_tool_call(
                "tc-msg1",
                "send_message_to_child",
                serde_json::json!({
                    "thread_id": child_thread_id,
                    "message": "hello child"
                }),
            );
            ctrl.finish();

            // Two rounds follow in scheduling-dependent order: the parent's
            // follow-up (send_message_to_child tool result) and the child's
            // wake-up with the parent message. The child's round fails with a
            // FATAL provider error (auth).
            for _ in 0..2 {
                let req = ctrl.next_request().await;
                let history = format!("{:?}", req.chat_history);
                if history.contains("Message from parent thread: hello child") {
                    ctrl.send_error(infinity_provider_protocol::CompletionError::provider(
                        infinity_provider_protocol::ErrorClass::Fatal,
                        "auth expired",
                    ));
                    ctrl.drop_stream();
                } else {
                    ctrl.send_text("message sent");
                    ctrl.finish();
                }
            }
            // The child driver idles out after the failed round; the message
            // consumed by the fatal round is lost (it was never validated by
            // model output, so it was never persisted).
            wait_idle(&mut running).await;

            // ── Provider "recovers"; parent sends another message ──
            running
                .send_user_text(ThreadId::from_ref("root"), "message the child again")
                .await;
            let _parent_req = ctrl.next_request().await;
            ctrl.send_tool_call(
                "tc-msg2",
                "send_message_to_child",
                serde_json::json!({
                    "thread_id": child_thread_id,
                    "message": "hello again"
                }),
            );
            ctrl.finish();

            // Again two rounds: the parent's follow-up and (hopefully) the
            // child's wake-up containing "hello again". Match on the
            // child-side text — the parent's own history also contains
            // "hello again" inside the send_message_to_child call args.
            let mut child_got_message = false;
            for _ in 0..2 {
                let req =
                    tokio::time::timeout(std::time::Duration::from_secs(5), ctrl.next_request())
                        .await
                        .expect("timed out waiting for a model round after provider recovery");
                let history = format!("{:?}", req.chat_history);
                if history.contains("Message from parent thread: hello again") {
                    child_got_message = true;
                    ctrl.send_text("got it");
                    ctrl.finish();
                } else {
                    ctrl.send_text("message sent");
                    ctrl.finish();
                }
            }
            assert!(
                child_got_message,
                "the child must receive parent messages after the provider recovers"
            );
        })
        .await;
}

/// The child is waiting on an *active* tool call when the parent message
/// arrives (so the message is deferred). The tool result then lands together
/// with the drained parent message, but the completion fails with a fatal
/// provider error: both inputs were folded into history yet never validated,
/// so neither is committed, and the driver idles out. The committed store
/// still ends with the tool call — which used to wedge the thread: every
/// later parent message deferred forever against a result that could never
/// arrive again.
///
/// The pending-input journal is what un-wedges it: the folded result and
/// message are restored as the unvalidated tail when the thread is loaded
/// again, so the call is answered and the next parent message is processed.
#[tokio::test(flavor = "current_thread")]
async fn parent_message_after_fatal_error_during_active_tool_call() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (mut running, mut _rx, mut ctrl, _conv) =
                start_system(vec![Box::new(AsyncTool)], None);

            // ── Spawn a child thread from the root ──
            running
                .send_user_text(ThreadId::from_ref("root"), "spawn a child")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_tool_call(
                "tc-spawn",
                "spawn_thread",
                serde_json::json!({
                    "instructions": "work then wait",
                    "child_of": ["root"]
                }),
            );
            ctrl.finish();

            let parent_followup = ctrl.next_request().await;
            let child_thread_id = tool_result_texts(&parent_followup)
                .iter()
                .find_map(|t| {
                    let after =
                        t.strip_prefix("Child thread is successfully spawned and has ID: ")?;
                    Some(after.split('.').next()?.to_owned())
                })
                .expect("should find child thread ID in spawn result");
            ctrl.send_text("ok, child spawned");
            ctrl.finish();

            // ── Child's first round: it starts an async (active) tool call ──
            let _child_req = ctrl.next_request().await;
            ctrl.send_tool_call("tc-work", "async_tool", serde_json::json!({}));
            ctrl.finish();

            // ── Parent messages the child while tc-work is pending: deferred ──
            running
                .send_user_text(ThreadId::from_ref("root"), "message the child")
                .await;
            let _parent_req = ctrl.next_request().await;
            ctrl.send_tool_call(
                "tc-msg1",
                "send_message_to_child",
                serde_json::json!({
                    "thread_id": child_thread_id,
                    "message": "hello child"
                }),
            );
            ctrl.finish();
            // Parent's follow-up round after the tool result.
            let parent_req = ctrl.next_request().await;
            assert!(
                format!("{:?}", parent_req.chat_history).contains("Message sent to child thread"),
                "expected the parent's follow-up round"
            );
            ctrl.send_text("message sent");
            ctrl.finish();

            // ── The async tool result arrives; the batch settles the pending
            //    call and drains the deferred parent message. This completion
            //    fails with a FATAL provider error (auth). ──
            running
                .send(
                    tool_result_input(&child_thread_id, "tc-work", "work finished").0,
                    "res-work",
                )
                .await;
            let child_req = ctrl.next_request().await;
            let history = format!("{:?}", child_req.chat_history);
            assert!(
                history.contains("work finished")
                    && history.contains("Message from parent thread: hello child"),
                "the child round must include the tool result and the drained parent message; got {history}"
            );
            ctrl.send_error(infinity_provider_protocol::CompletionError::provider(
                infinity_provider_protocol::ErrorClass::Fatal,
                "auth expired",
            ));
            ctrl.drop_stream();
            // The child driver idles out after the failed round, dropping the
            // consumed tool result and parent message; the store keeps the
            // dangling tc-work call.
            wait_idle(&mut running).await;

            // ── Provider "recovers"; parent sends another message ──
            running
                .send_user_text(ThreadId::from_ref("root"), "message the child again")
                .await;
            let _parent_req = ctrl.next_request().await;
            ctrl.send_tool_call(
                "tc-msg2",
                "send_message_to_child",
                serde_json::json!({
                    "thread_id": child_thread_id,
                    "message": "hello again"
                }),
            );
            ctrl.finish();

            // The parent's follow-up and (hopefully) the child's wake-up.
            // Match on the child-side text — the parent's own history also
            // contains "hello again" inside the send_message_to_child args.
            let mut child_got_message = false;
            for _ in 0..2 {
                let Ok(req) = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    ctrl.next_request(),
                )
                .await
                else {
                    break;
                };
                let history = format!("{:?}", req.chat_history);
                if history.contains("Message from parent thread: hello again") {
                    // The tool result and the deferred first message were
                    // consumed during the fatal round; they must have been
                    // retained and retried rather than silently lost (a lost
                    // tool result would leave tc-work dangling forever).
                    assert!(
                        history.contains("work finished")
                            && history.contains("Message from parent thread: hello child"),
                        "inputs consumed during the fatal error must be retried, not lost; got {history}"
                    );
                    child_got_message = true;
                    ctrl.send_text("got it");
                    ctrl.finish();
                } else {
                    ctrl.send_text("message sent");
                    ctrl.finish();
                }
            }
            assert!(
                child_got_message,
                "the child must receive parent messages after the provider recovers"
            );
        })
        .await;
}

/// Regression: a sleeping parent must be woken by its child's close report
/// even after a compaction folded the child's `spawn_thread` tool call into
/// the summary. Compaction never deletes store rows, so the original call
/// must be found by unwinding past the compaction boundary instead of
/// dropping the report.
#[tokio::test(flavor = "current_thread")]
async fn child_close_report_wakes_sleeping_parent_after_compaction() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (running, mut rx, mut ctrl, _conv) = start_system(vec![], None);

            // ── Parent spawns a child, then goes to sleep ──
            running
                .send_user_text(ThreadId::from_ref("root"), "spawn a child")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_tool_call(
                "tc-spawn",
                "spawn_thread",
                serde_json::json!({
                    "instructions": "work, then close when asked",
                    "child_of": ["root"]
                }),
            );
            ctrl.finish();

            let parent_followup = ctrl.next_request().await;
            let child_thread_id = tool_result_texts(&parent_followup)
                .iter()
                .find_map(|t| {
                    let after =
                        t.strip_prefix("Child thread is successfully spawned and has ID: ")?;
                    Some(after.split('.').next()?.to_owned())
                })
                .expect("should find child thread ID in spawn result");
            ctrl.send_tool_call(
                "tc-sleep",
                "sleep_until_event_or_input",
                serde_json::json!({}),
            );
            ctrl.finish();

            // ── Child's seed round: it acknowledges and idles ──
            let child_req = ctrl.next_request().await;
            assert!(
                format!("{:?}", child_req.chat_history).contains("INSIDE the thread"),
                "expected the child's seed round"
            );
            ctrl.send_text("child ready");
            ctrl.finish();

            // ── Manually trigger compaction on the sleeping parent ──
            running
                .send(
                    InputMessage {
                        content: InputMessageContent::User(UserContent::text("")),
                        group_id: "root".into(),
                        metadata: None,
                        synthetic: Some(SyntheticKind::Tagged(TaggedSyntheticKind::Compaction)),
                        display_as: None,
                        subscription: false,
                    },
                    "compact-1",
                )
                .await;
            let creq = ctrl.next_request().await;
            assert!(is_compaction_req(&creq), "expected the compaction child");
            handle_compaction_child(&mut ctrl, &creq, "parent spawned a child and went to sleep");

            // Wait until the parent has actually applied the compaction, so
            // the child's report arrives strictly after the spawn call was
            // folded into the summary.
            loop {
                if let Evt::E(AgentEvent::CompactionApplied) = next_evt(&mut rx).await {
                    break;
                }
            }

            // ── The child closes with a report ──
            running
                .send_user_text(ThreadId::from_ref(&child_thread_id), "close now")
                .await;
            let _child_req = ctrl.next_request().await;
            ctrl.send_tool_call(
                "tc-close",
                "close_thread",
                serde_json::json!({
                    "thread_id": child_thread_id,
                    "report_to_parent": "child finished its work",
                }),
            );
            ctrl.finish();

            // ── The sleeping parent must be woken by the close report ──
            let parent_req =
                tokio::time::timeout(std::time::Duration::from_secs(5), ctrl.next_request())
                    .await
                    .expect("the sleeping parent must be woken by the child's close report");
            let history = format!("{:?}", parent_req.chat_history);
            assert!(
                history.contains("child finished its work"),
                "the parent's wake-up round must include the child's report; got {history}"
            );
            assert!(
                history.contains("[Compacted conversation summary]"),
                "the parent's history must be the compacted view; got {history}"
            );
            ctrl.send_text("resumed");
            ctrl.finish();
        })
        .await;
}

/// Mirror case: a parent message must reach a child whose *own* compaction
/// folded the inherited `spawn_thread` call into its summary. The spawn call
/// lives in the parent's store (the child only ever saw it through its
/// inherited ancestor slice), so resolving it requires scanning ancestor
/// slices, not just this thread's own rows.
#[tokio::test(flavor = "current_thread")]
async fn parent_message_reaches_child_after_child_compaction() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (running, mut rx, mut ctrl, _conv) = start_system(vec![], None);

            // ── Parent spawns a child ──
            running
                .send_user_text(ThreadId::from_ref("root"), "spawn a child")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_tool_call(
                "tc-spawn",
                "spawn_thread",
                serde_json::json!({
                    "instructions": "wait for my messages",
                    "child_of": ["root"]
                }),
            );
            ctrl.finish();

            let parent_followup = ctrl.next_request().await;
            let child_thread_id = tool_result_texts(&parent_followup)
                .iter()
                .find_map(|t| {
                    let after =
                        t.strip_prefix("Child thread is successfully spawned and has ID: ")?;
                    Some(after.split('.').next()?.to_owned())
                })
                .expect("should find child thread ID in spawn result");
            ctrl.send_text("ok, child spawned");
            ctrl.finish();

            // ── Child's seed round ──
            let _child_req = ctrl.next_request().await;
            ctrl.send_text("child ready");
            ctrl.finish();

            // ── Compact the CHILD: its inherited ancestor prefix (including
            //    the spawn call) is folded into the summary ──
            running
                .send(
                    InputMessage {
                        content: InputMessageContent::User(UserContent::text("")),
                        group_id: child_thread_id.as_str().into(),
                        metadata: None,
                        synthetic: Some(SyntheticKind::Tagged(TaggedSyntheticKind::Compaction)),
                        display_as: None,
                        subscription: false,
                    },
                    "compact-child-1",
                )
                .await;
            let creq = ctrl.next_request().await;
            assert!(is_compaction_req(&creq), "expected the compaction child");
            handle_compaction_child(&mut ctrl, &creq, "child was spawned and is waiting");
            loop {
                if let Evt::E(AgentEvent::CompactionApplied) = next_evt(&mut rx).await {
                    break;
                }
            }

            // ── Parent messages the compacted child ──
            running
                .send_user_text(ThreadId::from_ref("root"), "message the child")
                .await;
            let _parent_req = ctrl.next_request().await;
            ctrl.send_tool_call(
                "tc-msg",
                "send_message_to_child",
                serde_json::json!({
                    "thread_id": child_thread_id,
                    "message": "hello child"
                }),
            );
            ctrl.finish();

            // Two rounds in scheduling-dependent order: the parent's
            // follow-up and the child's wake-up. Match on the child-side
            // text — the parent's history also contains "hello child" in the
            // send_message_to_child call args.
            let mut child_got_message = false;
            for _ in 0..2 {
                let req =
                    tokio::time::timeout(std::time::Duration::from_secs(5), ctrl.next_request())
                        .await
                        .expect("the compacted child must receive the parent's message");
                let history = format!("{:?}", req.chat_history);
                if history.contains("Message from parent thread: hello child") {
                    assert!(
                        history.contains("[Compacted conversation summary]"),
                        "the child's history must be the compacted view; got {history}"
                    );
                    child_got_message = true;
                    ctrl.send_text("got it");
                    ctrl.finish();
                } else {
                    ctrl.send_text("message sent");
                    ctrl.finish();
                }
            }
            assert!(
                child_got_message,
                "the parent's message must reach the child after the child compacts"
            );
        })
        .await;
}
