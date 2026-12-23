//! Daemon-level tests of the session wiring on top of the core agent system:
//! per-round model resolution via [`CatalogModelSource`], model inheritance
//! for spawned threads, and the [`DaemonObserver`]'s state persistence.
//!
//! The generic driver behaviors (batching, interruption, deferral, idling,
//! compaction) are tested in `infinity_agent_core::system::tests`.

use infinity_agent_core::ThreadId;
use std::sync::Arc;

use infinity_agent_core::message::{InputMessage, InputMessageContent, UserChoiceRequired};
use infinity_agent_core::system::local::{ChannelSender, RunningSystem, ThreadLifecycleState};
use infinity_agent_core::system::{AgentSystemBuilder, UserChoice};
use infinity_agent_core::tools::Tool;
use infinity_agent_core::traits::{
    ConversationStore, SpawnContext, SpawnKind, StateStore, ThreadSpawn,
};
use infinity_protocol::{DaemonMessage, SessionStatus};
use infinity_provider_protocol::message::UserContent;
use infinity_provider_protocol::mock::mock_model;
use infinity_provider_protocol::{ModelEntry, ModelProvider, SingleModelProvider};
use tokio::sync::mpsc;

use super::observer::{DaemonObserver, SubscribeRequest, Subscriber, SubscriberMap};
use super::{SessionManager, SessionManagerConfig};
use crate::ids::SequentialIdSource;
use crate::memory_store::{PersistentConversationStore, PersistentStateStore};
use crate::models::{CatalogModelSource, ModelCatalog};

fn model1_ref() -> infinity_protocol::ModelRef {
    infinity_protocol::ModelRef {
        provider_id: "provider1".to_owned(),
        model_id: "model1".to_owned(),
    }
}

fn model2_ref() -> infinity_protocol::ModelRef {
    infinity_protocol::ModelRef {
        provider_id: "provider2".to_owned(),
        model_id: "model2".to_owned(),
    }
}

async fn two_model_catalog(
    model1: infinity_provider_protocol::mock::MockCompletionModel,
    model2: infinity_provider_protocol::mock::MockCompletionModel,
) -> Arc<ModelCatalog> {
    let entry = |id: &str| ModelEntry {
        model_id: id.to_owned(),
        display_name: id.to_owned(),
        context_window: 0,
        max_output_tokens: None,
        supports_image_input: false,
    };
    Arc::new(
        ModelCatalog::new(
            vec![
                (
                    "provider1".to_owned(),
                    Arc::new(SingleModelProvider::new(entry("model1"), model1)) as _,
                ),
                (
                    "provider2".to_owned(),
                    Arc::new(SingleModelProvider::new(entry("model2"), model2)) as _,
                ),
            ],
            Vec::new(),
        )
        .await
        .expect("build two-model catalog"),
    )
}

fn tmp_stores(
    default_model: infinity_protocol::ModelRef,
) -> (
    PersistentConversationStore,
    infinity_agent_core::stores::InMemoryStateStore,
    tempfile::TempDir,
) {
    let dir = tempfile::tempdir().expect("create temp dir");
    let conv = PersistentConversationStore::new_with_dir(
        dir.path().join("threads"),
        default_model,
        Arc::new(crate::ids::UuidIdSource),
    );
    let state = infinity_agent_core::stores::InMemoryStateStore::new();
    (conv, state, dir)
}

/// Start an agent system wired exactly like a daemon session: a
/// [`CatalogModelSource`] over the catalog + conversation store, and a
/// [`DaemonObserver`] per thread. Returns the running handle and a subscriber
/// channel receiving the root thread's `DaemonMessage`s.
fn start_daemon_system(
    root: &ThreadId<str>,
    conv: PersistentConversationStore,
    state: impl StateStore + 'static,
    catalog: Arc<ModelCatalog>,
    tools: Vec<Box<dyn Tool<ChannelSender>>>,
) -> (
    RunningSystem<SubscribeRequest>,
    mpsc::UnboundedReceiver<DaemonMessage>,
    SubscriberMap,
) {
    let system = AgentSystemBuilder::new_local(
        conv.clone(),
        state,
        CatalogModelSource {
            catalog,
            conversation_store: conv.clone(),
        },
    )
    .tools(tools)
    .build_local();

    let (client_tx, client_rx) = mpsc::unbounded_channel();
    let subscriber_map: SubscriberMap = Default::default();
    subscriber_map.lock().expect("bug: mutex poisoned").insert(
        root.to_owned(),
        Arc::new(std::sync::Mutex::new(vec![Subscriber {
            tx: client_tx,
            keeps_session_alive: true,
        }])),
    );

    let make_observer = {
        let subscriber_map = subscriber_map.clone();
        move |thread_id: &ThreadId<str>| {
            let parent_subs = {
                let parent_id = conv.get_thread_parent_id(thread_id);
                let smap = subscriber_map.lock().expect("bug: mutex poisoned");
                let source = parent_id.as_deref().unwrap_or(thread_id);
                smap.get(source)
                    .map(|arc| arc.lock().expect("bug: mutex poisoned").clone())
                    .unwrap_or_default()
            };
            let subscribers = subscriber_map
                .lock()
                .expect("bug: mutex poisoned")
                .entry(thread_id.to_owned())
                .or_insert_with(|| Arc::new(std::sync::Mutex::new(parent_subs)))
                .clone();
            DaemonObserver {
                subscribers,
                conversation_store: conv.clone(),
            }
        }
    };
    let running = system.start_with_observer(make_observer);
    (running, client_rx, subscriber_map)
}

async fn collect_until_done(rx: &mut mpsc::UnboundedReceiver<DaemonMessage>) -> Vec<String> {
    let mut texts = Vec::new();
    loop {
        match tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv()).await {
            Ok(Some(DaemonMessage::TextChunk { chunk, .. })) => texts.push(chunk),
            Ok(Some(DaemonMessage::ResponseDone { .. })) => break,
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(_) => panic!("timed out waiting for ResponseDone"),
        }
    }
    texts
}

fn tool_result_input(group_id: &ThreadId<str>, id: &str, text: &str) -> InputMessage {
    InputMessage {
        content: InputMessageContent::User(UserContent::ToolResult(
            infinity_provider_protocol::message::ToolResult {
                id: id.into(),
                call_id: None,
                content: vec![
                    infinity_provider_protocol::message::ToolResultContent::Text(
                        infinity_provider_protocol::message::Text { text: text.into() },
                    ),
                ],
            },
        )),
        group_id: group_id.to_owned(),
        metadata: None,
        synthetic: None,
        display_as: None,
        subscription: false,
    }
}

/// An async tool whose result is delivered later via the input queue —
/// keeps the driver alive between completion rounds.
struct AsyncStubTool;

#[async_trait::async_trait]
impl Tool<ChannelSender> for AsyncStubTool {
    fn name(&self) -> &str {
        "async_tool"
    }
    fn description(&self) -> &str {
        "a"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type":"object","properties":{}})
    }
    async fn execute(
        &self,
        _: serde_json::Value,
        _: rap_protocol::ToolCallId,
        _: Option<rap_protocol::ProviderCallId>,
        _: &infinity_agent_core::tools::ToolContext<ChannelSender>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Ok(())
    }
}

/// A model switch persisted while the thread waits for an async tool result
/// is applied to the next completion round.
#[tokio::test(flavor = "current_thread")]
async fn model_switch_applies_to_next_completion() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (conv, state, _dir) = tmp_stores(model1_ref());
            let (model1, mut ctrl1) = mock_model();
            let (model2, mut ctrl2) = mock_model();
            let catalog = two_model_catalog(model1, model2).await;
            conv.ensure_root_thread(ThreadId::from_ref("t1"))
                .await
                .expect("ensure root");

            let (running, mut display_rx, _smap) = start_daemon_system(
                ThreadId::from_ref("t1"),
                conv.clone(),
                state,
                catalog,
                vec![Box::new(AsyncStubTool)],
            );

            // First round runs on model1 and leaves an async tool call
            // pending (so the driver stays alive).
            running
                .send_user_text(ThreadId::from_ref("t1"), "use the tool")
                .await;
            let _req = ctrl1.next_request().await;
            ctrl1.send_tool_call("tc-1", "async_tool", serde_json::json!({}));
            ctrl1.finish();
            collect_until_done(&mut display_rx).await;

            // Switch while the driver waits for the tool result. (The session
            // manager persists the selection; each round resolves it fresh.)
            conv.set_thread_model(ThreadId::from_ref("t1"), model2_ref());

            // The tool result triggers the next round — on model2.
            running
                .send(
                    tool_result_input(ThreadId::from_ref("t1"), "tc-1", "tool done"),
                    "res-1",
                )
                .await;
            let _req2 = ctrl2.next_request().await;
            ctrl2.send_text("hello from model2");
            ctrl2.finish();
            collect_until_done(&mut display_rx).await;
            assert!(
                ctrl1.try_next_request().is_none(),
                "model1 should not receive requests after the switch"
            );
        })
        .await;
}

/// A switch persisted while a completion is in flight does not disturb that
/// completion — it finishes on the old model — but the next round uses the
/// new one.
#[tokio::test(flavor = "current_thread")]
async fn model_switch_during_completion_applies_to_next_round() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (conv, state, _dir) = tmp_stores(model1_ref());
            let (model1, mut ctrl1) = mock_model();
            let (model2, mut ctrl2) = mock_model();
            let catalog = two_model_catalog(model1, model2).await;
            conv.ensure_root_thread(ThreadId::from_ref("t1"))
                .await
                .expect("ensure root");

            let (running, mut display_rx, _smap) = start_daemon_system(
                ThreadId::from_ref("t1"),
                conv.clone(),
                state,
                catalog,
                vec![Box::new(AsyncStubTool)],
            );

            // Start a completion on model1 and leave it in flight.
            running
                .send_user_text(ThreadId::from_ref("t1"), "start")
                .await;
            let _req = ctrl1.next_request().await;
            ctrl1.send_text("streaming on model1...");
            loop {
                match tokio::time::timeout(std::time::Duration::from_secs(2), display_rx.recv())
                    .await
                {
                    Ok(Some(DaemonMessage::TextChunk { .. })) => break,
                    Ok(Some(_)) => {}
                    _ => panic!("timed out waiting for text chunk"),
                }
            }

            // Switch mid-completion: the in-flight round keeps streaming on
            // model1 (it resolved its model at round start).
            conv.set_thread_model(ThreadId::from_ref("t1"), model2_ref());

            // The in-flight completion finishes undisturbed on model1
            // (ending with an async tool call so the driver stays alive).
            ctrl1.send_tool_call("tc-1", "async_tool", serde_json::json!({}));
            ctrl1.finish();
            collect_until_done(&mut display_rx).await;

            // The next round (tool result) goes to model2.
            running
                .send(
                    tool_result_input(ThreadId::from_ref("t1"), "tc-1", "tool done"),
                    "res-1",
                )
                .await;
            let _req2 = ctrl2.next_request().await;
            ctrl2.send_text("hello from model2");
            ctrl2.finish();
            collect_until_done(&mut display_rx).await;
            assert!(
                ctrl1.try_next_request().is_none(),
                "model1 should not receive requests after the switch"
            );
        })
        .await;
}

/// Regression test for issue #32: a spawned thread inherits the parent's
/// model, not the global default.
#[tokio::test(flavor = "current_thread")]
async fn spawned_thread_inherits_parent_model() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (conv, state, _dir) = tmp_stores(model1_ref());
            let (model1, mut ctrl1) = mock_model();
            let (model2, mut ctrl2) = mock_model();
            let catalog = two_model_catalog(model1, model2).await;

            conv.ensure_root_thread(ThreadId::from_ref("root"))
                .await
                .expect("ensure root");
            // Set root thread to use the non-default model (provider2/model2).
            conv.set_thread_model(ThreadId::from_ref("root"), model2_ref());

            // The built-in spawn_thread tool comes from the system builder.
            let (running, mut display_rx, _smap) = start_daemon_system(
                ThreadId::from_ref("root"),
                conv.clone(),
                state,
                catalog,
                vec![],
            );

            // Send user input to root thread (which uses model2).
            running
                .send_user_text(ThreadId::from_ref("root"), "spawn a child")
                .await;

            // Root thread uses model2, so ctrl2 gets the request.
            let _req = ctrl2.next_request().await;
            ctrl2.send_tool_call(
                "tc-spawn",
                "spawn_thread",
                serde_json::json!({
                    "instructions": "do something",
                    "child_of": ["root"]
                }),
            );
            ctrl2.finish();

            // After spawn_thread, the parent loops back on ctrl2.
            let parent_followup = ctrl2.next_request().await;
            let is_parent = parent_followup.chat_history.iter().any(|m| {
                if let infinity_provider_protocol::message::Message::User { content } = m
                    && let Some(UserContent::ToolResult(r)) = content.first()
                    && let Some(infinity_provider_protocol::message::ToolResultContent::Text(t)) =
                        r.content.first()
                {
                    return t.text.contains("successfully spawned");
                }
                false
            });
            assert!(is_parent, "expected parent follow-up request on ctrl2");
            ctrl2.send_text("ok");
            ctrl2.finish();
            collect_until_done(&mut display_rx).await;

            // The child thread should also use model2 (inherited from the
            // parent). With the bug, the child would use the default model
            // (provider1), so ctrl1 would get the request instead.
            let child_req =
                tokio::time::timeout(std::time::Duration::from_secs(5), ctrl2.next_request())
                    .await
                    .expect(
                        "child thread should use model2 (parent's model), not model1 (default)",
                    );
            let has_instructions = child_req.chat_history.iter().any(|m| {
                if let infinity_provider_protocol::message::Message::User { content } = m
                    && let Some(UserContent::ToolResult(r)) = content.first()
                    && let Some(infinity_provider_protocol::message::ToolResultContent::Text(t)) =
                        r.content.first()
                {
                    return t.text.contains("do something");
                }
                false
            });
            assert!(
                has_instructions,
                "child thread should have received spawn instructions"
            );
            assert!(
                ctrl1.try_next_request().is_none(),
                "default model (provider1/model1) should not have received any requests"
            );

            ctrl2.send_text("child done");
            ctrl2.finish();
        })
        .await;
}

/// The daemon observer persists token usage on `CompletionFinished` and
/// resets it when compaction is applied — synchronously at the emission
/// point, before the event reaches any client.
#[tokio::test(flavor = "current_thread")]
async fn observer_persists_usage_and_resets_on_compaction() {
    use infinity_agent_core::system::{AgentEvent, ThreadObserver};

    let (conv, _state, _dir) = tmp_stores(model1_ref());
    conv.ensure_root_thread(ThreadId::from_ref("t1"))
        .await
        .expect("ensure root");
    let observer = DaemonObserver {
        subscribers: Default::default(),
        conversation_store: conv.clone(),
    };

    observer.on_event(
        ThreadId::from_ref("t1"),
        &AgentEvent::CompletionFinished {
            usage: Some(infinity_provider_protocol::Usage {
                input_tokens: 40,
                output_tokens: 2,
                total_tokens: 42,
                cached_input_tokens: 0,
            }),
        },
    );
    assert_eq!(conv.get_total_tokens_used(ThreadId::from_ref("t1")), 42);

    // A usage-less response must not reset the stored total.
    observer.on_event(
        ThreadId::from_ref("t1"),
        &AgentEvent::CompletionFinished { usage: None },
    );
    assert_eq!(conv.get_total_tokens_used(ThreadId::from_ref("t1")), 42);

    // Compaction resets the stale pre-compaction total.
    observer.on_event(ThreadId::from_ref("t1"), &AgentEvent::CompactionApplied);
    assert_eq!(conv.get_total_tokens_used(ThreadId::from_ref("t1")), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn answered_user_choice_emits_complete_and_disappears_from_replay() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (conv, state, _dir) = tmp_stores(model1_ref());
            let (model, mut ctrl) = mock_model();
            let catalog = two_model_catalog(model.clone(), model).await;
            conv.ensure_root_thread(ThreadId::from_ref("t1"))
                .await
                .expect("ensure root");
            let (running, mut display_rx, _) = start_daemon_system(
                ThreadId::from_ref("t1"),
                conv,
                state.clone(),
                catalog,
                vec![Box::new(AsyncStubTool)],
            );

            running
                .send_user_text(ThreadId::from_ref("t1"), "use the tool")
                .await;
            let _request = ctrl.next_request().await;
            ctrl.send_tool_call("tc-choice", "async_tool", serde_json::json!({}));
            ctrl.finish();
            collect_until_done(&mut display_rx).await;

            running
                .send(
                    InputMessage {
                        content: InputMessageContent::UserChoice(UserChoiceRequired {
                            content_type: "user_choice_required".to_owned(),
                            id: "tc-choice".into(),
                            call_id: None,
                            prompt: "Pick one".to_owned(),
                            choices: vec!["A".to_owned(), "B".to_owned()],
                            default: 0,
                            response_url: "http://example.test/choice".to_owned(),
                        }),
                        group_id: "t1".into(),
                        metadata: None,
                        synthetic: None,
                        display_as: None,
                        subscription: false,
                    },
                    "choice-message",
                )
                .await;
            assert!(matches!(
                display_rx.recv().await,
                Some(DaemonMessage::UserChoiceRequired { id, .. }) if id.as_str() == "tc-choice"
            ));

            running
                .send(
                    tool_result_input(ThreadId::from_ref("t1"), "tc-choice", "selected A"),
                    "choice-result",
                )
                .await;
            let mut saw_complete = false;
            while !saw_complete {
                match tokio::time::timeout(std::time::Duration::from_secs(5), display_rx.recv())
                    .await
                    .expect("complete event timeout")
                    .expect("display channel closed")
                {
                    DaemonMessage::UserChoiceComplete { choice_id } => {
                        assert_eq!(choice_id.as_str(), "tc-choice");
                        saw_complete = true;
                    }
                    DaemonMessage::StartOutput { .. } => {
                        ctrl.send_text("done");
                        ctrl.finish();
                    }
                    _ => {}
                }
            }
            assert!(
                state
                    .get_pending_user_choices(ThreadId::from_ref("t1"))
                    .await
                    .expect("load choices")
                    .is_empty()
            );

            let (replay_tx, mut replay_rx) = mpsc::unbounded_channel();
            running
                .subscribe(
                    ThreadId::from_ref("t1"),
                    SubscribeRequest {
                        tx: replay_tx,
                        wants_replay: true,
                        keeps_session_alive: true,
                    },
                )
                .await;
            match tokio::time::timeout(std::time::Duration::from_secs(5), replay_rx.recv())
                .await
                .expect("replay timeout")
                .expect("replay channel closed")
            {
                DaemonMessage::Replay {
                    pending_choices, ..
                } => assert!(pending_choices.is_empty()),
                other => panic!("expected replay, got {other:?}"),
            }
        })
        .await;
}

/// A pending choice on any child thread represents session-wide waiting state,
/// even though choice lookup and response routing remain thread-scoped.
#[tokio::test(flavor = "current_thread")]
async fn child_pending_choice_updates_root_session_status() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (model, _ctrl) = mock_model();
            let entry = ModelEntry {
                model_id: "model1".to_owned(),
                display_name: "model1".to_owned(),
                context_window: 100_000,
                max_output_tokens: None,
                supports_image_input: false,
            };
            let state_dir = tempfile::tempdir().expect("create daemon state dir");
            let cwd = tempfile::tempdir().expect("create session cwd");
            let manager = SessionManager::with_providers(
                SessionManagerConfig {
                    state_dir: state_dir.path().to_path_buf(),
                    callback_url: "http://127.0.0.1:0".to_owned(),
                    user_rap_config: None,
                    id_source: Arc::new(SequentialIdSource::new()),
                },
                vec![(
                    "provider1".to_owned(),
                    Arc::new(SingleModelProvider::new(entry, model)) as Arc<dyn ModelProvider>,
                )],
                vec![],
            )
            .await
            .expect("build session manager");

            let mut emit = |_message| async {};
            let session_id = manager
                .create_session(cwd.path(), model1_ref(), &mut emit)
                .await
                .expect("create session");
            let child_id = manager
                .conversation_store
                .spawn_thread(ThreadSpawn::new(
                    &session_id,
                    rap_protocol::ToolCallId::from_ref("spawn-call"),
                    SpawnKind::Child,
                    SpawnContext::InheritUpTo(0),
                ))
                .await
                .expect("spawn child thread");
            let choice = UserChoice {
                id: "choice-1".into(),
                prompt: "Choose".to_owned(),
                choices: vec!["one".to_owned(), "two".to_owned()],
                default: 0,
                response_url: "http://127.0.0.1:0/choice".to_owned(),
            };

            manager
                .state_store
                .add_pending_user_choice(&child_id, choice.clone())
                .await
                .expect("add pending choice to child");
            assert!(manager.state_store.has_pending_choices(&child_id));
            assert!(!manager.state_store.has_pending_choices(&session_id));
            assert_eq!(
                manager
                    .list_sessions(None)
                    .await
                    .get(&infinity_protocol::ThreadRef::local(session_id.clone()))
                    .expect("created session is listed")
                    .status,
                SessionStatus::WaitingForChoice
            );

            manager
                .state_store
                .remove_pending_user_choice(&child_id, &choice.id)
                .await
                .expect("dismiss child pending choice");
            assert_eq!(
                manager
                    .list_sessions(None)
                    .await
                    .get(&infinity_protocol::ThreadRef::local(session_id.clone()))
                    .expect("created session is still listed")
                    .status,
                SessionStatus::Running
            );

            manager
                .state_store
                .add_pending_user_choice(&child_id, choice)
                .await
                .expect("restore pending choice before cleanup");
            manager.cleanup_session(&session_id).await;
            assert!(!manager.state_store.has_pending_choices(&child_id));
            assert_eq!(
                manager
                    .list_sessions(None)
                    .await
                    .get(&infinity_protocol::ThreadRef::local(session_id.clone()))
                    .expect("cleaned-up session is listed")
                    .status,
                SessionStatus::Stopped
            );
        })
        .await;
}

/// Build a [`SessionManager`] over a single mock provider (`provider1` /
/// `model1`), with a fresh session created in a temp cwd and a client
/// attached to its root thread. Returns the manager, the session id, the
/// client's message receiver, and the mock model's controller.
async fn manager_with_attached_session() -> (
    SessionManager,
    ThreadId,
    mpsc::UnboundedReceiver<DaemonMessage>,
    infinity_provider_protocol::mock::MockModelController,
    (tempfile::TempDir, tempfile::TempDir),
) {
    let (model, ctrl) = mock_model();
    let entry = ModelEntry {
        model_id: "model1".to_owned(),
        display_name: "model1".to_owned(),
        context_window: 100_000,
        max_output_tokens: None,
        supports_image_input: false,
    };
    let state_dir = tempfile::tempdir().expect("create daemon state dir");
    let cwd = tempfile::tempdir().expect("create session cwd");
    let manager = SessionManager::with_providers(
        SessionManagerConfig {
            state_dir: state_dir.path().to_path_buf(),
            callback_url: "http://127.0.0.1:0".to_owned(),
            user_rap_config: None,
            id_source: Arc::new(SequentialIdSource::new()),
        },
        vec![(
            "provider1".to_owned(),
            Arc::new(SingleModelProvider::new(entry, model)) as Arc<dyn ModelProvider>,
        )],
        vec![],
    )
    .await
    .expect("build session manager");

    let mut emit = |_message| async {};
    let session_id = manager
        .create_session(cwd.path(), model1_ref(), &mut emit)
        .await
        .expect("create session");
    let (client_tx, client_rx) = mpsc::unbounded_channel();
    manager
        .attach_client(&session_id, client_tx, false, true)
        .await;
    (manager, session_id, client_rx, ctrl, (state_dir, cwd))
}

/// Wait until the client observes a `TextChunk` from `thread_id`.
async fn wait_for_text_chunk_from(
    rx: &mut mpsc::UnboundedReceiver<DaemonMessage>,
    thread_id: &ThreadId<str>,
) {
    loop {
        match tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("timed out waiting for a text chunk")
            .expect("client channel closed")
        {
            DaemonMessage::TextChunk {
                thread_id: Some(tid),
                ..
            } if tid.id == *thread_id => break,
            _ => {}
        }
    }
}

/// Poll until the session has no active threads, failing after a timeout.
async fn wait_for_session_idle(manager: &SessionManager, session_id: &ThreadId<str>) {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !manager.is_session_idle(session_id) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the agent kept running after the session was shut down (never went idle)");
}

/// Regression test for issue #131: shutting a session down while its root
/// thread's completion is streaming must interrupt that completion: the
/// thread must not keep consuming model output, act on a tool call the model
/// produces after the shutdown, or loop back for another round.
#[tokio::test(flavor = "current_thread")]
async fn shutdown_interrupts_in_flight_root_completion() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (manager, session_id, mut client_rx, mut ctrl, _dirs) =
                manager_with_attached_session().await;

            manager
                .send_input((InputMessage::user_text(session_id.clone(), "go"), None))
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_text("working...");
            wait_for_text_chunk_from(&mut client_rx, &session_id).await;

            // The user picks "Shut down agent".
            manager.cleanup_session(&session_id).await;

            // The model's stream carries on producing output: a tool call that,
            // if acted upon, spawns a child and loops the root back for another
            // round. A stopped agent must ignore all of it.
            ctrl.send_tool_call(
                "tc-spawn",
                "spawn_thread",
                serde_json::json!({
                    "instructions": "keep going",
                    "child_of": [session_id.as_str()],
                }),
            );
            ctrl.finish();

            wait_for_session_idle(&manager, &session_id).await;
            assert!(
                ctrl.try_next_request().is_none(),
                "the model must not receive further requests after shutdown"
            );
            assert!(
                manager
                    .conversation_store
                    .get_open_subthreads(&session_id)
                    .is_empty(),
                "no child thread may be spawned after shutdown"
            );
        })
        .await;
}

/// Regression test for issue #131: shutting a session down must stop its live
/// child threads too, not just the root: a child mid-completion is
/// interrupted and does not act on later model output.
#[tokio::test(flavor = "current_thread")]
async fn shutdown_interrupts_live_child_threads() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (manager, session_id, mut client_rx, mut ctrl, _dirs) =
                manager_with_attached_session().await;

            // Root spawns a child, then finishes its own round and idles.
            manager
                .send_input((
                    InputMessage::user_text(session_id.clone(), "spawn a child"),
                    None,
                ))
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_tool_call(
                "tc-spawn",
                "spawn_thread",
                serde_json::json!({
                    "instructions": "do the sub-task",
                    "child_of": [session_id.as_str()],
                }),
            );
            ctrl.finish();
            let followup = ctrl.next_request().await;
            assert!(
                last_tool_result_text(&followup).contains("successfully spawned"),
                "expected the root's loop-back round"
            );
            ctrl.send_text("waiting for the child");
            ctrl.finish();

            // The child starts working and is left mid-completion.
            let child_req = ctrl.next_request().await;
            assert!(
                last_tool_result_text(&child_req).contains("You are now INSIDE"),
                "expected the child's first round"
            );
            let open = manager.conversation_store.get_open_subthreads(&session_id);
            assert_eq!(open.len(), 1, "exactly one open child thread: {open:?}");
            let child_id = open[0].thread_id.id.clone();
            ctrl.send_text("child working...");
            wait_for_text_chunk_from(&mut client_rx, &child_id).await;

            // The user picks "Shut down agent".
            manager.cleanup_session(&session_id).await;

            // The child's stream carries on: a tool call that would spawn a
            // grandchild and loop the child back for another round.
            ctrl.send_tool_call(
                "tc-grandchild",
                "spawn_thread",
                serde_json::json!({
                    "instructions": "keep going",
                    "child_of": [session_id.as_str(), child_id.as_str()],
                }),
            );
            ctrl.finish();

            wait_for_session_idle(&manager, &session_id).await;
            assert!(
                ctrl.try_next_request().is_none(),
                "the model must not receive further requests after shutdown"
            );
        })
        .await;
}

/// The text of the last tool result in a request's history (empty if the
/// last message is not a tool result).
fn last_tool_result_text(req: &infinity_provider_protocol::CompletionRequest) -> String {
    match req.chat_history.last() {
        Some(infinity_provider_protocol::message::Message::User { content }) => content
            .iter()
            .filter_map(|c| match c {
                UserContent::ToolResult(r) => Some(r.content.iter().filter_map(|c| match c {
                    infinity_provider_protocol::message::ToolResultContent::Text(t) => {
                        Some(t.text.as_str())
                    }
                    _ => None,
                })),
                _ => None,
            })
            .flatten()
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Inputs a thread is holding while a completion streams — here, an event
/// that arrived mid-stream and was queued behind the round — are journaled
/// durably as soon as the driver receives them, so a process that dies
/// while the model is talking leaves them pending, and a daemon restarted
/// on the same directory restores them into the thread. The input that
/// started the round was validated by the model's output and committed, so
/// it is not pending.
#[tokio::test(flavor = "current_thread")]
async fn inputs_held_during_a_completion_are_journaled() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (model, mut ctrl) = mock_model();
            let (model2, _ctrl2) = mock_model();
            let catalog = two_model_catalog(model, model2).await;
            let (conv, state, dir) = tmp_stores(model1_ref());
            conv.ensure_root_thread(ThreadId::from_ref("t1"))
                .await
                .expect("ensure root");
            let (running, mut display_rx, _smap) = start_daemon_system(
                ThreadId::from_ref("t1"),
                conv.clone(),
                state,
                catalog,
                vec![],
            );

            running
                .send_user_text(ThreadId::from_ref("t1"), "start")
                .await;
            let _req = ctrl.next_request().await;

            // The request is in flight: the text is folded into history but
            // not yet validated by any output, so it is journaled in the
            // folded stage as the history entry it became.
            let pending = conv
                .pending_inputs(ThreadId::from_ref("t1"))
                .await
                .expect("pending inputs");
            assert!(pending.queued.is_empty(), "{pending:?}");
            assert!(
                matches!(
                    pending.folded.as_slice(),
                    [(
                        infinity_agent_core::message::InfinityMessage::User {
                            content: UserContent::Text(t)
                        },
                        _
                    )] if t.text == "start"
                ),
                "the folded text must be journaled while unvalidated: {pending:?}"
            );

            ctrl.send_text("thinking out loud...");
            loop {
                if let DaemonMessage::TextChunk { .. } =
                    tokio::time::timeout(std::time::Duration::from_secs(5), display_rx.recv())
                        .await
                        .expect("text chunk timeout")
                        .expect("display channel closed")
                {
                    break;
                }
            }

            // An event arrives mid-stream and is queued behind the round.
            running
                .send(
                    tool_result_input(ThreadId::from_ref("t1"), "tc-late", "late result"),
                    "res-late",
                )
                .await;
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }

            // The process goes away with the completion still streaming.
            running.shutdown().await;

            let reopened = PersistentConversationStore::new_with_dir(
                dir.path().join("threads"),
                model1_ref(),
                Arc::new(crate::ids::UuidIdSource),
            );
            let pending = reopened
                .pending_inputs(ThreadId::from_ref("t1"))
                .await
                .expect("pending inputs");
            assert_eq!(
                pending
                    .queued
                    .iter()
                    .map(|(_, id)| id.as_str())
                    .collect::<Vec<_>>(),
                ["res-late"],
                "the queued event must be pending, the committed text must not: {pending:?}"
            );
            assert!(
                pending.folded.is_empty(),
                "the text was validated and committed: {pending:?}"
            );
            let history = reopened
                .load_history_up_to(ThreadId::from_ref("t1"), None, None)
                .await
                .expect("history");
            assert!(
                history.iter().any(|m| matches!(
                    m,
                    infinity_agent_core::message::InfinityMessage::User { content: UserContent::Text(t) }
                        if t.text == "start"
                )),
                "the input the model answered is committed: {history:?}"
            );

            // A daemon restarted on the same directory restores the queued
            // event into the thread. Nothing runs until the next input; that
            // input's round then processes the restored event first — here
            // it is a stale result (its call is not in history), so folding
            // discards it, which settles its journal entry.
            let (model, mut ctrl) = mock_model();
            let (model2, _ctrl2) = mock_model();
            let catalog = two_model_catalog(model, model2).await;
            let (running, mut display_rx, _smap) = start_daemon_system(
                ThreadId::from_ref("t1"),
                reopened.clone(),
                infinity_agent_core::stores::InMemoryStateStore::new(),
                catalog,
                vec![],
            );
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            assert!(ctrl.try_next_request().is_none(), "nothing resumes by itself");
            running
                .send_user_text(ThreadId::from_ref("t1"), "next")
                .await;
            let req = ctrl.next_request().await;
            let history = format!("{:?}", req.chat_history);
            assert!(history.contains("next"));
            assert!(
                !history.contains("late result"),
                "a stale restored result is not shown to the model: {history}"
            );
            ctrl.send_text("ok");
            ctrl.finish();
            collect_until_done(&mut display_rx).await;
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while !running.is_idle() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("idle");
            let pending = reopened
                .pending_inputs(ThreadId::from_ref("t1"))
                .await
                .expect("pending inputs");
            assert!(
                pending.is_empty(),
                "the restored event was settled on fold, the text committed: {pending:?}"
            );
            running.shutdown().await;
        })
        .await;
}

/// A callback-style event (a tool result with no live driver) for a session
/// the user shut down is refused by the stopped-thread policy inside the
/// router, while the same event for a live session wakes its thread. This
/// keeps stale RAP callbacks from reviving stopped sessions regardless of
/// which input surface delivered them.
#[tokio::test(flavor = "current_thread")]
async fn shut_down_session_events_do_not_wake_threads() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (model, mut ctrl) = mock_model();
            let (model2, _ctrl2) = mock_model();
            let catalog = two_model_catalog(model, model2).await;
            let (conv, _state, dir) = tmp_stores(model1_ref());
            conv.ensure_root_thread(ThreadId::from_ref("live"))
                .await
                .expect("ensure root");
            conv.ensure_root_thread(ThreadId::from_ref("stopped"))
                .await
                .expect("ensure root");

            // Session registry: both sessions exist; one is shut down.
            let (change_tx, _change_rx) = mpsc::unbounded_channel();
            let session_store = Arc::new(tokio::sync::Mutex::new(
                crate::session_store::SessionStore::load(
                    &dir.path().join("sessions.json").to_string_lossy(),
                    change_tx,
                )
                .expect("load session index"),
            ));
            {
                let mut store = session_store.lock().await;
                store.create(ThreadId::from_ref("live"), dir.path().to_path_buf());
                store.create(ThreadId::from_ref("stopped"), dir.path().to_path_buf());
                store.mark_shut_down(ThreadId::from_ref("stopped"));
            }
            let state =
                PersistentStateStore::new(dir.path().join("state"), conv.clone(), session_store);

            let (mut running, mut display_rx, _smap) = start_daemon_system(
                ThreadId::from_ref("live"),
                conv.clone(),
                state,
                catalog,
                vec![],
            );

            // The stopped session's event is dropped: no driver wakes, so no
            // thread exit is ever reported for it.
            running
                .send(
                    tool_result_input(ThreadId::from_ref("stopped"), "tc-stale", "late result"),
                    "cb-stale",
                )
                .await;

            // The live session processes user text normally afterwards,
            // proving the router did not stall on the dropped event.
            running
                .send_user_text(ThreadId::from_ref("live"), "hello")
                .await;
            let _req = ctrl.next_request().await;
            ctrl.send_text("hi");
            ctrl.finish();
            collect_until_done(&mut display_rx).await;

            // Every lifecycle transition must belong to the live session;
            // the stopped session's event may never wake a driver.
            let mut saw_live_idle = false;
            while !saw_live_idle {
                let event = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    running.next_lifecycle_event(),
                )
                .await
                .expect("timed out waiting for the live thread to idle")
                .expect("thread lifecycle channel closed");
                assert_eq!(
                    event.thread_id.as_str(),
                    "live",
                    "only the live session's driver may run"
                );
                if event.state == ThreadLifecycleState::Idle {
                    saw_live_idle = true;
                }
            }
            assert!(
                running.is_idle(),
                "the stopped session must not have a live driver"
            );
        })
        .await;
}
