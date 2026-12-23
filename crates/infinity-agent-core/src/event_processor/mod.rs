use std::{collections::HashMap, time::Duration};

use futures_util::StreamExt;
use infinity_provider_protocol::{
    CompletionRequest, StreamChunk, ToolCallDeltaContent, ToolDefinition,
    message::{ToolResult, ToolResultContent, UserContent},
};
use rap_protocol::{ChoiceId, ProviderCallId, ThreadId, ToolCallId};
use serde::Serialize;
use tracing;

use crate::message::{
    InfinityMessage, InputMessage, InputMessageContent, SyntheticKind, TOOL_CALL_INTERRUPTED_TEXT,
    TaggedSyntheticKind,
};
use crate::system::AgentEvent;
use crate::tools::{Tool, ToolContext};
use crate::traits::{
    ConversationStore, InputSender, SpawnContext, SpawnKind, StateStore, ThreadSpawn,
};
use infinity_provider_protocol::{ErrorClass, FinalResponse, ModelProvider};

mod history;
#[cfg(test)]
mod test_support;

pub use history::{HistoryManager, IMAGE_OMITTED_PLACEHOLDER, PendingItem};

// ── Public types ──

type BoxError = Box<dyn std::error::Error + Send + Sync>;

#[derive(Debug, Serialize)]
pub struct OutputMessage {
    pub text: String,
    pub metadata: serde_json::Value,
}

#[derive(Debug, Serialize)]
pub struct OAuthOutputMessage {
    #[serde(rename = "type")]
    pub message_type: String,
    pub auth_url: String,
    pub metadata: serde_json::Value,
}

#[derive(Debug, Serialize)]
pub struct UserChoiceOutputMessage {
    #[serde(rename = "type")]
    pub message_type: String,
    pub id: String,
    pub prompt: String,
    pub choices: Vec<String>,
    pub default: usize,
    pub metadata: serde_json::Value,
}

#[derive(Debug, Serialize)]
pub struct UserChoiceCompleteOutputMessage {
    #[serde(rename = "type")]
    pub message_type: String,
    pub choice_id: String,
    pub metadata: serde_json::Value,
}

/// The result of preparing an input message before sending it to the model.
#[derive(Debug, PartialEq, Serialize)]
pub enum PrepareResult {
    /// The input was processed and the history manager is ready for completion.
    Ready,
    /// The input was handled without needing a completion (e.g. duplicate, closed thread).
    Handled,
    /// An OAuth challenge must be forwarded to the user.
    OAuthRequired { auth_url: String },
    /// A user choice prompt must be surfaced to the user.
    UserChoiceRequired {
        id: ChoiceId,
        prompt: String,
        choices: Vec<String>,
        default: usize,
        response_url: String,
    },
    /// Compaction was applied to the in-memory history.
    CompactionApplied,
}

/// What the model wants to do after a completion stream finishes.
pub enum CompletionAction {
    /// Model produced text and is done (no tool call).
    Done(FinalResponse),
    /// Model wants to execute a tool call. Tools are fire-and-forget: the
    /// agent loop stops after dispatching the call and the result arrives as
    /// a new input message later — whether the tool runs on a remote RAP
    /// server or completes locally in microseconds. Tools that must not be
    /// interrupted before that result lands say so via
    /// [`Tool::is_uninterruptible`].
    ExecuteToolCall {
        tool_name: String,
        tool_args: serde_json::Value,
        tool_call_id: ToolCallId,
        call_id: Option<ProviderCallId>,
        display_as: Option<String>,
    },
}

/// Items yielded by the completion stream.
pub enum CompletionEvent {
    /// A chunk of text from the model.
    TextChunk(String),
    /// The terminal event — what to do next.
    Action(CompletionAction),
    /// The model has started thinking (reasoning).
    ThinkingStart,
    /// The model has stopped thinking (reasoning).
    ThinkingEnd,
    /// A chunk of thinking/reasoning text from the model.
    ThinkingChunk(String),
    /// Some piece of information to log to the user.
    Info(String),
}

// ═══════════════════════════════════════════════════════════════════════
// (a) prepare_input — process the raw InputMessage into history, handling
//     synthetics, subscription events, OAuth, dedup, closed threads.
// ═══════════════════════════════════════════════════════════════════════

/// Forward a recursive interrupt to every open child of `thread_id` (see
/// [`TaggedSyntheticKind::InterruptRecursively`]). Each copy's dedup id is
/// derived from `message_id` and the child's id, so re-forwarding the same
/// interrupt (a redelivery, or the router and a driver both relaying it) is
/// absorbed by the children's dedup rather than interrupting them twice.
pub(crate) async fn interrupt_child_threads<C, M>(
    thread_id: &ThreadId<str>,
    message_id: &str,
    conversation_store: &C,
    message_sender: &M,
) -> Result<(), BoxError>
where
    C: ConversationStore,
    M: InputSender,
{
    let children = conversation_store
        .get_open_child_threads(thread_id)
        .await
        .map_err(|e| Box::new(e) as BoxError)?;
    for child in children {
        tracing::info!(%thread_id, %child, "forwarding interrupt to child thread");
        message_sender
            .send_to_input_queue(
                InputMessage::interrupt_recursively(child.clone()),
                &format!("{message_id}:{child}"),
            )
            .await
            .map_err(|e| Box::new(e) as BoxError)?;
    }
    Ok(())
}

pub async fn prepare_input<C, S, M>(
    mut input_msg: InputMessage,
    message_id: String,
    current_history: &HistoryManager<C, S>,
    conversation_store: &C,
    message_sender: &M,
) -> Result<PrepareResult, BoxError>
where
    C: ConversationStore,
    S: StateStore,
    M: InputSender,
{
    // Skip messages for closed threads
    if conversation_store
        .is_thread_closed(&input_msg.group_id)
        .await
        .unwrap_or(false)
    {
        tracing::warn!(
            "Received message for closed thread {}, skipping",
            input_msg.group_id
        );
        return Ok(PrepareResult::Handled);
    }

    // A child's close report carries its raw final report; interpret it.
    if let Some(SyntheticKind::Tagged(TaggedSyntheticKind::ThreadReport {
        tool_call_id,
        child_thread_id,
        closed: true,
    })) = &input_msg.synthetic
    {
        let report = match &input_msg.content {
            InputMessageContent::User(UserContent::ToolResult(result)) => result
                .content
                .iter()
                .filter_map(|c| match c {
                    ToolResultContent::Text(t) => Some(t.text.as_str()),
                    ToolResultContent::Image(_) => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        };
        let store_err = |e| Box::new(e) as BoxError;

        // A compaction thread's report is the summary of this thread's
        // history up to the point it was spawned at.
        if conversation_store
            .is_compaction_thread(child_thread_id)
            .await
            .map_err(store_err)?
        {
            let Some(up_to_order) = conversation_store
                .get_thread_spawn_order(child_thread_id)
                .await
                .map_err(store_err)?
            else {
                return Err(
                    format!("bug: compaction thread {child_thread_id} has no spawn order").into(),
                );
            };
            if report.trim().is_empty() {
                tracing::warn!(
                    "Compaction thread {child_thread_id} closed without a summary; not compacting"
                );
                return Ok(PrepareResult::Handled);
            }
            tracing::info!(
                "Compacting thread {} up to order {up_to_order}",
                input_msg.group_id
            );
            current_history.compact(&report, up_to_order).await?;
            return Ok(PrepareResult::CompactionApplied);
        }

        // Otherwise word it for this thread's history.
        let text = if conversation_store
            .is_subscription_event_thread(child_thread_id)
            .await
            .map_err(store_err)?
        {
            if report.is_empty() {
                return Ok(PrepareResult::Handled);
            }
            format!(
                "An event from your subscription {tool_call_id} was processed by a child thread {child_thread_id}. The subscription remains active. Report from the child:\n{report}"
            )
        } else if report.is_empty() {
            format!("Child thread with ID {child_thread_id} has shut down")
        } else {
            format!(
                "Child thread with ID {child_thread_id} has shut down. Report from child thread: {report}"
            )
        };
        if let InputMessageContent::User(UserContent::ToolResult(result)) = &mut input_msg.content {
            result.content = vec![ToolResultContent::Text(
                infinity_provider_protocol::message::Text { text },
            )];
        }
    }

    // Handle compaction trigger: spawn a compaction child thread
    if input_msg
        .synthetic
        .as_ref()
        .is_some_and(SyntheticKind::is_compaction)
    {
        // The trigger's dedup id identifies the spawn, so a redelivered
        // trigger resolves to the same compaction thread.
        let spawn_call_id = ToolCallId::from(format!("compaction-{message_id}"));

        // Compute a safe compaction point: exclude trailing unanswered tool calls
        // from the compaction range so they aren't lost when the compaction is applied.
        let safe_point = current_history.safe_spawn_point();

        // The child's seed is its spawn call. No need to prepend an
        // "interrupted" result for trailing tool calls because the
        // safe_spawn_point already excludes them from the child's inherited
        // history.
        let spawn_tool_call = InfinityMessage::ToolCall {
            call: infinity_provider_protocol::message::ToolCall {
                id: spawn_call_id.as_str().to_owned(),
                call_id: None,
                function: infinity_provider_protocol::message::ToolFunction {
                    name: "__harness_begin_compaction__".to_owned(),
                    arguments: serde_json::json!({}),
                },
            },
            display_as: None,
        };
        let sub_thread_id = conversation_store
            .spawn_thread(
                ThreadSpawn::new(
                    &input_msg.group_id,
                    &spawn_call_id,
                    SpawnKind::Compaction,
                    SpawnContext::InheritUpTo(safe_point),
                )
                .with_seed(vec![(spawn_tool_call, None)]),
            )
            .await
            .map_err(|e| Box::new(e) as BoxError)?;

        tracing::info!(
            "Spawned compaction thread {} for parent {}",
            sub_thread_id,
            input_msg.group_id
        );

        // Send child its instructions via message sender
        let child_msg = InputMessage {
            content: InputMessageContent::User(UserContent::ToolResult(ToolResult {
                id: spawn_call_id.as_str().to_owned(),
                call_id: None,
                content: vec![ToolResultContent::Text(
                    infinity_provider_protocol::message::Text {
                        text: format!(
                            "This tool call was synthetically injected by the harness. You are now INSIDE a compaction thread. You can see the full conversation history inherited from your parent thread, including all ancestor thread context. \
                        Summarize ALL of this content into a concise but comprehensive summary that preserves: all important context, decisions made, \
                        current task progress, relevant code changes and file paths, and any pending work. \
                        Then call close_thread with your thread ID ({}) and include the summary in report_to_parent.",
                            sub_thread_id
                        ),
                    },
                )],
            })),
            group_id: sub_thread_id.clone(),
            metadata: None,
            synthetic: None,
            display_as: None,
            subscription: false,
        };
        message_sender
            .send_to_input_queue(child_msg, spawn_call_id.as_str())
            .await
            .map_err(|e| Box::new(e) as BoxError)?;

        return Ok(PrepareResult::Handled);
    }

    // Update metadata if provided
    if let Some(metadata) = input_msg.metadata {
        current_history.update_metadata(metadata).await?;
    }

    // Handle OAuth required messages — return to caller, don't add to history
    if let InputMessageContent::OAuth(oauth) = &input_msg.content {
        assert!(oauth.content_type == "oauth_required");
        tracing::info!("Received OAuth required message, returning to caller");
        return Ok(PrepareResult::OAuthRequired {
            auth_url: oauth.auth_url.clone(),
        });
    }

    // Handle user choice required messages — return to caller, don't add to history
    if let InputMessageContent::UserChoice(choice) = &input_msg.content {
        assert!(choice.content_type == "user_choice_required");
        tracing::info!("Received user choice required message, returning to caller");
        return Ok(PrepareResult::UserChoiceRequired {
            id: choice.id.clone(),
            prompt: choice.prompt.clone(),
            choices: choice.choices.clone(),
            default: choice.default,
            response_url: choice.response_url.clone(),
        });
    }

    // Interrupt marker: like any non-result entry, folding it settles a
    // trailing unanswered tool call.
    if input_msg
        .synthetic
        .as_ref()
        .is_some_and(SyntheticKind::is_interrupt)
    {
        current_history
            .handle_input(InfinityMessage::Interrupt, message_id)
            .await?;
        return Ok(PrepareResult::Handled);
    }

    // Recursive interrupt: the same marker for this thread (settling a
    // trailing tool call, which the step then reports as cancelled), then
    // the same instruction for every open child so the whole subtree stops.
    // Discarding this thread's queued work is the driver's job — it owns the
    // queues. A redelivered copy folds nothing and forwards nothing: the
    // first delivery already did both.
    if input_msg
        .synthetic
        .as_ref()
        .is_some_and(SyntheticKind::is_interrupt_recursively)
    {
        if !current_history
            .handle_input(InfinityMessage::Interrupt, message_id.clone())
            .await?
        {
            return Ok(PrepareResult::Handled);
        }
        interrupt_child_threads(
            &input_msg.group_id,
            &message_id,
            conversation_store,
            message_sender,
        )
        .await?;
        return Ok(PrepareResult::Handled);
    }

    let is_subscription = input_msg.subscription;

    let user_content = match input_msg.content {
        InputMessageContent::User(content) => content,
        InputMessageContent::OAuth(_) | InputMessageContent::UserChoice(_) => {
            return Ok(PrepareResult::Handled);
        }
    };

    // Handle synthetic tool results (subscription events / thread reports)
    // Capture metadata for SubscriptionEvent variant before synthetic_kind is consumed.
    let subscription_event_meta: Option<(ToolCallId, Option<ThreadId>)> =
        input_msg.synthetic.as_ref().and_then(|s| {
            if s.is_thread_report() || s.is_associative() || s.is_parent_message() {
                let child_id = if let SyntheticKind::Tagged(TaggedSyntheticKind::ThreadReport {
                    child_thread_id,
                    ..
                }) = s
                {
                    Some(child_thread_id.clone())
                } else {
                    None
                };
                Some((s.tool_call_id().to_owned(), child_id))
            } else {
                None
            }
        });

    // Will be set to the synthetic invocation ToolCall for inlined subscription events.
    let mut subscription_invocation: Option<infinity_provider_protocol::message::ToolCall> = None;

    let content = if let Some(synthetic_kind) = input_msg.synthetic {
        let original_tool_call_id = synthetic_kind.tool_call_id().to_owned();
        let is_final_subscription = synthetic_kind.is_final();
        tracing::info!(
            "Processing synthetic tool result for tool call: {}",
            original_tool_call_id
        );

        // Resolve the originating tool call, unwinding past compaction
        // boundaries: the call may have been folded into a compaction
        // summary in the loaded view, but the store still holds it (and
        // dropping the event would lose e.g. a child's close report
        // forever, leaving a sleeping parent parked with no wake-up).
        let original_call = current_history
            .find_tool_call(original_tool_call_id.as_str())
            .await;

        let Some(original_call) = original_call else {
            tracing::warn!(
                "Could not find original tool call for synthetic message: {}, dropping",
                original_tool_call_id
            );
            return Ok(PrepareResult::Handled);
        };

        if synthetic_kind.is_thread_report()
            || synthetic_kind.is_associative()
            || synthetic_kind.is_parent_message()
        {
            let new_tool_call_id = uuid::Uuid::new_v4().to_string();
            if let UserContent::ToolResult(mut tool_result) = user_content {
                subscription_invocation = Some(infinity_provider_protocol::message::ToolCall {
                    id: new_tool_call_id.clone(),
                    call_id: None,
                    function: infinity_provider_protocol::message::ToolFunction {
                        name: "receive_event__injected".to_owned(),
                        arguments: serde_json::json!({
                            "original_tool_name": original_call.function.name,
                            "original_tool_call_id": original_tool_call_id,
                            "original_args": original_call.function.arguments,
                        }),
                    },
                });
                tool_result.id = new_tool_call_id;
                // Remove subscription if this is the final event
                if is_final_subscription {
                    current_history
                        .remove_subscription(&original_tool_call_id)
                        .await
                        .ok();
                }
                UserContent::ToolResult(tool_result)
            } else {
                return Err("Synthetic message is not a tool result".into());
            }
        } else {
            // Subscription events spawn a new subthread via message sender
            tracing::info!(
                "Spawning subthread for subscription event from tool call: {}",
                original_tool_call_id
            );

            // Compute safe point excluding trailing unanswered tool calls,
            // so the child doesn't inherit them as "interrupted".
            let safe_point = current_history.safe_spawn_point();

            // The event's dedup id identifies the spawn (one child per
            // event, even if the event is redelivered); the ids of the
            // child's synthetic calls derive from it for the same reason.
            let spawn_call_id = ToolCallId::from(format!("event-{message_id}"));
            let event_call_id = ToolCallId::from(format!("event-{message_id}-receive"));

            let event_content = if let UserContent::ToolResult(mut tool_result) = user_content {
                tool_result.id = event_call_id.as_str().to_owned();
                tool_result.call_id = None;
                tool_result
            } else {
                return Err("Synthetic subscription event is not a tool result".into());
            };

            // The child's seed: the synthetic spawn call and its result
            // (which names the child, so it is built once the store has
            // chosen the id), then the synthetic event call whose result is
            // the event itself, sent below. No need to prepend an
            // "interrupted" result for trailing tool calls because the
            // safe_spawn_point already excludes them from the child's
            // inherited history.
            let parent_stack = current_history.get_thread_stack();
            let parent_id = input_msg.group_id.clone();
            let seed = {
                let spawn_call_id = spawn_call_id.clone();
                let event_call_id = event_call_id.clone();
                let original_tool_call_id = original_tool_call_id.clone();
                let original_call = original_call.clone();
                move |sub_thread_id: &ThreadId<str>| {
                    let event_tool_call = InfinityMessage::ToolCall {
                        call: infinity_provider_protocol::message::ToolCall {
                            id: event_call_id.as_str().to_owned(),
                            call_id: None,
                            function: infinity_provider_protocol::message::ToolFunction {
                                name: "receive_event__injected".to_owned(),
                                arguments: serde_json::json!({
                                    "original_tool_name": original_call.function.name,
                                    "original_tool_call_id": original_tool_call_id,
                                    "original_args": original_call.function.arguments,
                                }),
                            },
                        },
                        display_as: None,
                    };
                    let spawn_tool_call = InfinityMessage::ToolCall {
                        call: infinity_provider_protocol::message::ToolCall {
                            id: spawn_call_id.as_str().to_owned(),
                            call_id: None,
                            function: infinity_provider_protocol::message::ToolFunction {
                                name: "spawn_thread".to_owned(),
                                arguments: serde_json::json!({
                                    "instructions": "Spawning thread to process incoming event."
                                }),
                            },
                        },
                        display_as: None,
                    };
                    let spawn_tool_result = InfinityMessage::ToolResult {
                        result: ToolResult {
                            id: spawn_call_id.as_str().to_owned(),
                            call_id: None,
                            content: vec![ToolResultContent::Text(
                                infinity_provider_protocol::message::Text {
                                    text: format!(
                                        "You are now INSIDE the thread for processing the single event above. Your thread ID is {} and your thread stack is [{}], the parent which is still subscribing is {}. Process the single subscription event above, report to the parent if appropriate, then close the thread after processing this event. Your outputs are NOT VISIBLE to the user, if you want to show them something, send a report to your parent.",
                                        sub_thread_id,
                                        parent_stack
                                            .iter()
                                            .chain(std::iter::once(&sub_thread_id.to_owned()))
                                            .map(|t| format!("\"{t}\""))
                                            .collect::<Vec<_>>()
                                            .join(", "),
                                        parent_id
                                    ),
                                },
                            )],
                        },
                        display_segments: None,
                    };
                    vec![
                        (spawn_tool_call, None),
                        (spawn_tool_result, None),
                        (event_tool_call, None),
                    ]
                }
            };
            let sub_thread_id = conversation_store
                .spawn_thread(
                    ThreadSpawn::new(
                        &input_msg.group_id,
                        &original_tool_call_id,
                        SpawnKind::SubscriptionEvent,
                        SpawnContext::InheritUpTo(safe_point),
                    )
                    .with_spawn_key(spawn_call_id.as_str())
                    .with_seed_fn(seed),
                )
                .await
                .map_err(|e| Box::new(e) as BoxError)?;

            tracing::info!(
                "Created subthread {} for subscription event in parent {}",
                sub_thread_id,
                input_msg.group_id
            );

            // Send child its instructions via message sender
            let child_msg = InputMessage {
                content: InputMessageContent::User(UserContent::ToolResult(event_content)),
                group_id: sub_thread_id.clone(),
                metadata: None,
                synthetic: None,
                display_as: None,
                subscription: false,
            };
            message_sender
                .send_to_input_queue(child_msg, event_call_id.as_str())
                .await
                .map_err(|e| Box::new(e) as BoxError)?;

            // Remove subscription if this is the final event
            if is_final_subscription {
                current_history
                    .remove_subscription(&original_tool_call_id)
                    .await
                    .ok();
            }

            return Ok(PrepareResult::Handled);
        }
    } else {
        user_content
    };

    // Capture tool call ID before `content` is moved, so we can track
    // subscriptions after the message is added to history.
    let subscription_tool_call_id = if is_subscription {
        match &content {
            UserContent::ToolResult(result) => Some(result.id.clone()),
            _ => None,
        }
    } else {
        None
    };

    let infinity_msg = if let Some((tool_call_id, child_thread_id)) = subscription_event_meta {
        if let UserContent::ToolResult(result) = content {
            InfinityMessage::SubscriptionEvent {
                result: Box::new(result),
                tool_call_id,
                child_thread_id,
                invocation: subscription_invocation.map(Box::new),
            }
        } else {
            InfinityMessage::User { content }
        }
    } else {
        match content {
            UserContent::ToolResult(result) => InfinityMessage::ToolResult {
                result,
                display_segments: input_msg.display_as.clone(),
            },
            other => InfinityMessage::User { content: other },
        }
    };

    let is_new = current_history
        .handle_input(infinity_msg, message_id.clone())
        .await?;

    if !is_new {
        tracing::info!("Message was duplicate or ignored, skipping agent processing");
        return Ok(PrepareResult::Handled);
    }

    // Track subscription if this tool result started one
    if let Some(ref tool_call_id) = subscription_tool_call_id {
        tracing::info!(
            "Tracking subscription {} in thread {}",
            tool_call_id,
            current_history.thread_id
        );
        current_history
            .track_subscription(ToolCallId::from_ref(tool_call_id))
            .await?;
    }

    Ok(PrepareResult::Ready)
}

/// Compute the [`AgentEvent`] for an input that was just accepted into
/// history. Returns `None` for inputs with no display representation.
pub fn input_event<C, S>(
    current_history: &HistoryManager<C, S>,
    input_msg: &InputMessage,
) -> Option<AgentEvent>
where
    C: ConversationStore,
    S: StateStore,
{
    if let Some(synth) = input_msg.synthetic.as_ref() {
        if let InputMessageContent::User(UserContent::ToolResult(res)) = &input_msg.content
            && let Some(ToolResultContent::Text(text)) = res.content.first()
        {
            // A thread report is named after its child thread; everything
            // else is named after the originating tool call. That call may
            // have been folded into a compaction summary (it still resolves
            // from the store for processing, see
            // [`HistoryManager::find_tool_call`]), in which case the display
            // falls back to the call ID rather than hiding the event.
            let name = if let SyntheticKind::Tagged(TaggedSyntheticKind::ThreadReport {
                ref child_thread_id,
                ..
            }) = *synth
            {
                format!("Report from child thread {}", child_thread_id)
            } else {
                match current_history.tool_call_in_view(synth.tool_call_id().as_str()) {
                    Some(c) => format!("{}({})", c.function.name, c.function.arguments),
                    None => format!("Event for tool call {}", synth.tool_call_id()),
                }
            };
            return Some(AgentEvent::SubscriptionEvent {
                name,
                text: text.text.clone(),
            });
        }
        None
    } else if let InputMessageContent::User(UserContent::ToolResult(res)) = &input_msg.content
        && let Some(ToolResultContent::Text(text)) = res.content.first()
    {
        Some(AgentEvent::ToolResult {
            segments: rap_protocol::build_display_segments(
                input_msg.display_as.as_deref(),
                &text.text,
            ),
        })
    } else if let InputMessageContent::User(UserContent::Text(ref text)) = input_msg.content {
        Some(AgentEvent::UserInput {
            text: text.text.clone(),
        })
    } else {
        None
    }
}

// ═══════════════════════════════════════════════════════════════════════
// (b) run_completion — yields CompletionEvent items (text chunks and a
//     terminal Action). Handles stream errors and unknown tools internally.
// ═══════════════════════════════════════════════════════════════════════

/// Fixed text substituted for a pending tool result when the model reports
/// a context overflow ([`ErrorClass::ContextOverflow`]): the oversized
/// result cannot be sent, but its tool call must still be answered, so the
/// call is resolved with this placeholder instead.
pub const TOOL_RESULT_TOO_LARGE_PLACEHOLDER: &str =
    "[tool result omitted: it was too large for the model's remaining context window]";

/// Maximum number of retries for one completion round (transient and
/// throttled provider errors).
const MAX_COMPLETION_RETRIES: u32 = 10;
/// Backoff before retrying a [`ErrorClass::Throttled`] provider error.
const THROTTLED_RETRY_DELAY: Duration = Duration::from_secs(30);
/// Backoff before retrying a [`ErrorClass::Transient`] request-initiation
/// error.
const TRANSIENT_RETRY_DELAY: Duration = Duration::from_secs(5);

/// How [`run_completion`] recovered from a provider-declared context
/// overflow (see [`ErrorClass::ContextOverflow`]).
#[derive(Debug, PartialEq, Eq)]
enum OverflowRecovery {
    /// The not-known-safe queue was exactly one replaceable item (tool
    /// result / subscription event) — the culprit is unambiguous, so it was
    /// replaced with [`TOOL_RESULT_TOO_LARGE_PLACEHOLDER`] and the
    /// completion should be retried.
    RetryWithPlaceholder,
    /// Anything else: replaceable items were settled with
    /// [`TOOL_CALL_INTERRUPTED_TEXT`], user inputs were dropped (count
    /// `usize`, they have no safe substitute), and the completion must
    /// fail. Dropping is never followed by a retry — the user clearly
    /// wanted to say something, and silently re-running the round without
    /// their words would act on stale instructions.
    DroppedInputs(usize),
}

/// Recover from a context overflow.
///
/// * If exactly one unvalidated item is pending and it is replaceable (a
///   tool result or subscription event), it must be what overflowed:
///   replace its body with the "too large" placeholder and retry.
/// * Otherwise the culprit is ambiguous (or is user text, which has no safe
///   substitute): settle replaceable items with the same "interrupted by
///   user" text a user interruption would inject — the next thing the model
///   sees is a fresh user message, and a "too large" note could mislead it
///   into re-running the tool — drop the user inputs, and stop.
///
/// TODO(deferral): when the *committed* history is what overflows (shrinking
/// the fresh inputs does not help), the thread should block on a
/// lower-threshold compaction instead of erroring. That needs deferral
/// support for "wait for the in-flight compaction child", which does not
/// exist yet.
async fn recover_from_overflow<C: ConversationStore, S: StateStore>(
    history: &HistoryManager<C, S>,
) -> OverflowRecovery {
    if history.unvalidated_len() == 1
        && history
            .replace_unvalidated_tool_results(TOOL_RESULT_TOO_LARGE_PLACEHOLDER)
            .await
    {
        return OverflowRecovery::RetryWithPlaceholder;
    }
    history
        .replace_unvalidated_tool_results(TOOL_CALL_INTERRUPTED_TEXT)
        .await;
    let dropped = history.drop_unvalidated_user_inputs().await;
    OverflowRecovery::DroppedInputs(dropped)
}

/// The system prompt configured for a thread whose config contributes
/// `extra_system_prompt`. This is what a thread tree's prompt is frozen to
/// when first recorded (see [`HistoryManager::ensure_system_prompt`]); it
/// must not vary between threads of one tree, so it carries no thread IDs
/// (see [`crate::message::thread_info_message`]).
pub fn configured_system_prompt(extra_system_prompt: Option<&str>) -> String {
    let base = include_str!("../default_prompt.md");
    match extra_system_prompt {
        Some(extra) => format!("{base}\n\n{extra}"),
        None => base.to_owned(),
    }
}

pub fn run_completion<'a: 'b, 'b, P, C, S, M>(
    provider: &'a P,
    model_id: &'a str,
    // Whether the active model accepts image inputs (from its `ModelEntry`).
    // When `false`, image tool results are replaced with a text placeholder
    // before the model is invoked.
    supports_image_input: bool,
    history: &'a HistoryManager<C, S>,
    tools: &'a [ToolDefinition],
    // Consulted for display scripts only; dispatch is the caller's job (see
    // `execute_action`).
    tool_registry: &'a HashMap<String, &'a dyn Tool<M>>,
    cancel_rx: tokio::sync::oneshot::Receiver<()>,
) -> impl futures_util::Stream<Item = Result<CompletionEvent, BoxError>> + 'b
where
    P: ModelProvider + ?Sized,
    C: ConversationStore,
    S: StateStore,
    M: InputSender + 'static,
{
    async_stream::try_stream! {
        let mut cancel_rx = cancel_rx;
        let mut is_thinking = false;
        let mut retry_count = 0;

        'outer: loop {
            // The turn buffer should be flushed or discarded at the end of each turn.
            assert!(
                history.turn_buffer_is_empty(),
                "bug: entered completion loop with un-flushed turn buffer"
            );

            // Frozen for the thread tree (see `ensure_system_prompt`): child
            // threads and later requests replay context, including reasoning
            // signatures, bound to it.
            let preamble = history.system_prompt();
            let (chat_history, request_watermark) = history.model_history(supports_image_input);
            let stream_result = provider
                .invoke_model(model_id, CompletionRequest {
                    preamble: Some(preamble.clone()),
                    chat_history,
                    tools: tools.to_vec(),
                    max_tokens: None,
                    additional_params: None,
                });

            // No initiation timeout here: request timeouts are the
            // provider's responsibility (e.g. infinity-provider-bedrock
            // applies its own 60s initiation timeout and reports it as an
            // `ErrorClass::Transient` error). Only cancellation ends the
            // wait.
            let stream_result = tokio::select! {
                biased;
                _ = &mut cancel_rx => {
                    tracing::info!("Completion cancelled during request initiation");
                    // The model never accepted this request, so this
                    // round's inputs remain unvalidated: they stay in
                    // memory for the next round but are not persisted.
                    return;
                }
                r = stream_result => r,
            };

            let mut llm_stream = match stream_result {
                Ok(s) => s,
                Err(e) => {
                    tracing::error!(error = %e, class = ?e.class(), "Completion stream initiation failed");

                    match e.class() {
                        ErrorClass::Throttled if retry_count < MAX_COMPLETION_RETRIES => {
                            tracing::warn!("Stream error (rate limit), retrying...");
                            yield CompletionEvent::Info(format!(
                                "Stream error (rate limit), retrying after {} seconds...",
                                THROTTLED_RETRY_DELAY.as_secs()
                            ));
                            tokio::select! {
                                _ = tokio::time::sleep(THROTTLED_RETRY_DELAY) => {}
                                _ = &mut cancel_rx => {
                                    tracing::info!("Completion cancelled during retry wait");
                                    return;
                                }
                            }
                            retry_count += 1;
                            continue 'outer;
                        }
                        ErrorClass::Transient if retry_count < MAX_COMPLETION_RETRIES => {
                            tracing::warn!("Stream error ({e}), retrying...");
                            yield CompletionEvent::Info(format!("Stream error ({e}), retrying..."));
                            tokio::select! {
                                _ = tokio::time::sleep(TRANSIENT_RETRY_DELAY) => {}
                                _ = &mut cancel_rx => {
                                    tracing::info!("Completion cancelled during retry wait");
                                    return;
                                }
                            }
                            retry_count += 1;
                            continue 'outer;
                        }
                        ErrorClass::ContextOverflow => {
                            match recover_from_overflow(history).await {
                                OverflowRecovery::RetryWithPlaceholder => {
                                    tracing::warn!("Context overflow: replaced oversized tool result with a placeholder, retrying...");
                                    yield CompletionEvent::Info("Tool result too large for the model's context window; replaced it with a placeholder and retrying...".to_owned());
                                    retry_count += 1;
                                    continue 'outer;
                                }
                                OverflowRecovery::DroppedInputs(dropped) => {
                                    if dropped > 0 {
                                        tracing::warn!("Context overflow: dropped {dropped} oversized input message(s)");
                                        yield CompletionEvent::Info("The last input was too large for the model's context window and has been discarded.".to_owned());
                                    }
                                    Err(Into::<BoxError>::into(e))?;
                                    unreachable!()
                                }
                            }
                        }
                        _ => {
                            Err(Into::<BoxError>::into(e))?;
                            unreachable!()
                        }
                    }
                }
            };

            let mut has_emitted_tool_call = false;

            loop {
                // Race between LLM output and cancellation signal.
                // We avoid `yield` inside `select!` (async_stream limitation)
                // by capturing the result into locals first. Cancellation
                // wins when both are ready: once the user has interrupted,
                // no further output may be consumed — in particular a tool
                // call the stream carries next (such as spawning a child
                // thread) is never dispatched.
                //
                // Deliberately no inactivity timer here: once a stream is
                // live it is never artificially cut off by us. Stall
                // handling, if any, belongs to the provider.
                let cancelled;
                let llm_next = tokio::select! {
                    biased;
                    _ = &mut cancel_rx => { cancelled = true; None },
                    res = llm_stream.next() => { cancelled = false; res },
                };

                if cancelled {
                    tracing::info!("Completion cancelled");
                    // Terminal: keep the visible partial text, but trim trailing
                    // reasoning. This path fires on user interruption, so the next
                    // message is a user turn and must not follow a reasoning block.
                    // If the model produced no output yet, this is a no-op and the
                    // round's inputs stay unvalidated (in memory, unpersisted).
                    history.flush_turn_trimming_reasoning();
                    if is_thinking {
                        yield CompletionEvent::ThinkingEnd;
                    }
                    return;
                }

                let Some(res) = llm_next else {
                    if is_thinking {
                        is_thinking = false;
                        yield CompletionEvent::ThinkingEnd;
                    }
                    if retry_count < MAX_COMPLETION_RETRIES {
                        // Retry rebuilds the request from committed history, so
                        // drop the abandoned partial turn.
                        history.discard_turn();
                        yield CompletionEvent::Info("Stream error (unexpected end), retrying...".to_owned());
                        tracing::warn!("Stream ended unexpectedly, discarding partial turn and retrying...");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        retry_count += 1;
                        continue 'outer;
                    } else {
                        // Giving up: keep visible text, trim trailing reasoning
                        // (the next appended message is a user turn).
                        history.flush_turn_trimming_reasoning();
                        Err(Into::<BoxError>::into("Stream ended unexpectedly"))?;
                        unreachable!()
                    }
                };

                let chunk = match res {
                    Ok(c) => {
                        retry_count = 0;
                        // The model produced output for this request, so its
                        // context accepted the inputs: they are now safe to
                        // persist.
                        history.mark_inputs_model_validated();
                        c
                    },
                    Err(e) => {
                        if is_thinking {
                            is_thinking = false;
                            yield CompletionEvent::ThinkingEnd;
                        }
                        tracing::error!(error = %e, class = ?e.class(), "Completion stream error");
                        match e.class() {
                            ErrorClass::Transient if retry_count < MAX_COMPLETION_RETRIES => {
                                // Retry rebuilds from committed history.
                                history.discard_turn();
                                yield CompletionEvent::Info(format!("Stream error ({e}), retrying..."));
                                tracing::warn!("Stream error (transient), discarding partial turn and retrying...");
                                tokio::time::sleep(Duration::from_secs(1)).await;
                                retry_count += 1;
                                continue 'outer;
                            }
                            ErrorClass::Throttled if retry_count < MAX_COMPLETION_RETRIES => {
                                history.discard_turn();
                                yield CompletionEvent::Info(format!(
                                    "Stream error (rate limit), retrying after {} seconds...",
                                    THROTTLED_RETRY_DELAY.as_secs()
                                ));
                                tokio::select! {
                                    _ = tokio::time::sleep(THROTTLED_RETRY_DELAY) => {}
                                    _ = &mut cancel_rx => {
                                        tracing::info!("Completion cancelled during retry wait");
                                        return;
                                    }
                                }
                                retry_count += 1;
                                continue 'outer;
                            }
                            ErrorClass::ContextOverflow => {
                                // The request never fit the model's context;
                                // any partial turn is unusable.
                                history.discard_turn();
                                match recover_from_overflow(history).await {
                                    OverflowRecovery::RetryWithPlaceholder => {
                                        tracing::warn!("Context overflow: replaced oversized tool result with a placeholder, retrying...");
                                        yield CompletionEvent::Info("Tool result too large for the model's context window; replaced it with a placeholder and retrying...".to_owned());
                                        retry_count += 1;
                                        continue 'outer;
                                    }
                                    OverflowRecovery::DroppedInputs(dropped) => {
                                        if dropped > 0 {
                                            tracing::warn!("Context overflow: dropped {dropped} oversized input message(s)");
                                            yield CompletionEvent::Info("The last input was too large for the model's context window and has been discarded.".to_owned());
                                        }
                                        Err(Into::<BoxError>::into(e))?;
                                        unreachable!()
                                    }
                                }
                            }
                            _ => {
                                // Giving up: keep visible text, trim trailing reasoning
                                // (the next appended message is a user turn).
                                history.flush_turn_trimming_reasoning();
                                Err(Into::<BoxError>::into(e))?;
                                unreachable!()
                            }
                        }
                    }
                };

                // Skip reasoning blocks that cannot be replayed to the
                // provider (only unsigned text or summaries). Signed text,
                // encrypted (e.g. OpenAI-style models) and redacted (Anthropic
                // `redacted_thinking`) payloads are kept so the model keeps
                // its chain of thought on the next request.
                if let StreamChunk::Reasoning(ref r) = chunk
                    && !r.is_replayable() { continue; }

                // Note on ordering: a reasoning block is only kept if it is
                // streamed *before* the turn's first tool call — anything
                // after it is dropped below. Providers whose upstream sends
                // reasoning after the tool-use events must hold back the tool
                // call until the end of the stream so the reasoning precedes
                // it. Keeping post-tool-call reasoning here is not done: the
                // tool call is flushed and (for sync tools) executed as soon
                // as it arrives, so later reasoning could only be committed
                // after the call and would break the tool-result match
                // described below.
                //
                // After the turn's first tool call, the model may keep
                // streaming: Bedrock emits *concurrent* tool calls in one
                // assistant message (each closed content block yields
                // another `ToolCall`), with interleaved reasoning between
                // them. Only the first call is executed — its result
                // arrives in a later round — so everything streamed after
                // it must be dropped here. Forwarding it would surface the
                // ignored calls' argument deltas and reasoning as
                // "thinking" that reaches clients *before* the executed
                // call's result, and committing trailing reasoning/text to
                // history after the tool call would break the
                // `history.last()` match when the result arrives (dropping
                // the result and stranding the call as unanswered). `Final`
                // still flows through below to flush the turn and finish
                // the round.
                if has_emitted_tool_call && !matches!(chunk, StreamChunk::Final(_)) {
                    tracing::info!("Ignoring post-tool-call stream content: {:?}", chunk);
                } else {
                    // Compute display_as for tool calls before inserting into history.
                    let tool_display_as = if let StreamChunk::ToolCall(ref call) = chunk {
                        let ds = tool_registry
                            .get(call.function.name.as_str())
                            .and_then(|t| t.display_script().map(String::from));
                        crate::tools::eval_display_script(ds.as_deref(), &call.function.arguments)
                    } else {
                        None
                    };
                    history.handle_completion(&chunk, tool_display_as.clone(), &request_watermark);
                    match chunk {
                        StreamChunk::Text(text) => {
                            if is_thinking {
                                is_thinking = false;
                                yield CompletionEvent::ThinkingEnd;
                            }
                            tracing::info!("[Text] {}", &text);
                            yield CompletionEvent::TextChunk(text);
                        }
                        StreamChunk::ToolCall(call) => {
                            if is_thinking {
                                is_thinking = false;
                                yield CompletionEvent::ThinkingEnd;
                            }
                            tracing::info!("[Tool Call: {} with arguments {}]", &call.function.name, &call.function.arguments);

                            has_emitted_tool_call = true;
                            // A tool call ends the turn: commit the buffered
                            // assistant content (any preceding text/reasoning
                            // plus this tool call) so the call is persisted by
                            // the caller's `sync()` before its result can
                            // arrive on a later turn.
                            history.flush_turn();

                            // Every call — known or not — is dispatched by the
                            // caller after the commit barrier; the result,
                            // including an error for an unknown tool, comes
                            // back through the input queue like any other.
                            yield CompletionEvent::Action(CompletionAction::ExecuteToolCall {
                                tool_name: call.function.name.clone(),
                                tool_args: call.function.arguments.clone(),
                                tool_call_id: ToolCallId::from(call.id.clone()),
                                call_id: call.call_id.clone().map(ProviderCallId::from),
                                display_as: tool_display_as,
                            });
                        }
                        StreamChunk::ToolCallDelta { content, .. } => {
                            match content {
                                ToolCallDeltaContent::Name(n) => {
                                    yield CompletionEvent::ThinkingChunk(format!("Invoking tool: {}", n));
                                }
                                ToolCallDeltaContent::Delta(d) => {
                                    yield CompletionEvent::ThinkingChunk(d)
                                }
                            }
                        }
                        StreamChunk::Reasoning(reasoning) => {
                            if is_thinking {
                                is_thinking = false;
                                yield CompletionEvent::ThinkingEnd;
                            }
                            tracing::info!("[Reasoning: {:?}]", reasoning.first_text());
                        }
                        StreamChunk::ReasoningDelta { text: reasoning, .. } => {
                            if !is_thinking {
                                is_thinking = true;
                                yield CompletionEvent::ThinkingStart;
                            }
                            yield CompletionEvent::ThinkingChunk(reasoning);
                        }
                        StreamChunk::Final(r) => {
                            if is_thinking {
                                yield CompletionEvent::ThinkingEnd;
                            }
                            tracing::info!("Received final message");
                            // Turn complete
                            history.flush_turn();
                            yield CompletionEvent::Action(CompletionAction::Done(r));
                            return;
                        }
                    }
                }
            }
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════
// (c) execute_action — dispatch the CompletionAction (execute tool call
//     or emit output).
// ═══════════════════════════════════════════════════════════════════════

pub async fn execute_action<M>(
    action: CompletionAction,
    tool_registry: &HashMap<String, &dyn Tool<M>>,
    tool_context: &ToolContext<M>,
) -> Result<(), BoxError>
where
    M: InputSender + 'static,
{
    match action {
        CompletionAction::Done(_) => {}
        CompletionAction::ExecuteToolCall {
            tool_name,
            tool_args,
            tool_call_id,
            call_id,
            display_as: _,
        } => {
            let Some(tool) = tool_registry.get(&tool_name) else {
                // The model called a tool it does not have: a hallucinated
                // name, or the synthetic `receive_event__injected` the
                // runtime uses to inject events. Answer the call with an
                // error result through the usual path so the next round can
                // recover — one extra completion rather than a stuck
                // conversation. Not a runtime failure, so not an error.
                let text = if tool_name == "receive_event__injected" {
                    format!(
                        "you cannot directly invoke {tool_name}, invocations will automatically be injected when events arrive."
                    )
                } else {
                    format!("tool '{tool_name}' does not exist")
                };
                tracing::warn!("Unknown tool '{tool_name}' called, answering with an error result");
                return crate::tools::send_tool_error(tool_context, &tool_call_id, call_id, text)
                    .await;
            };
            tool.execute(tool_args, tool_call_id, call_id, tool_context)
                .await?;
        }
    }
    Ok(())
}

/// Dispatch `action`; when asynchronous tool execution fails, enqueue a
/// generic error `ToolResult` (with the original tool/call IDs) so the agent
/// can recover instead of waiting forever, then surface the original error.
pub(crate) async fn execute_action_with_error_result<M>(
    action: CompletionAction,
    tool_registry: &HashMap<String, &dyn Tool<M>>,
    tool_context: &ToolContext<M>,
) -> Result<(), crate::tools::ToolError>
where
    M: InputSender + 'static,
{
    let failed_tool_call = match &action {
        CompletionAction::ExecuteToolCall {
            tool_call_id,
            call_id,
            ..
        } => Some((tool_call_id.clone(), call_id.clone())),
        CompletionAction::Done(_) => None,
    };

    if let Err(error) = execute_action(action, tool_registry, tool_context).await {
        if let Some((tool_call_id, call_id)) = failed_tool_call
            && let Err(send_error) = crate::tools::send_tool_error(
                tool_context,
                &tool_call_id,
                call_id,
                "Tool call failed",
            )
            .await
        {
            tracing::error!(
                "failed to send fallback result after tool execution error: {}",
                send_error
            );
        }
        return Err(error);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::test_support::{add_user_input, make_history, persisted};
    use super::*;
    use crate::message::{
        InputMessage, InputMessageContent, OAuthRequired, SyntheticKind, TaggedSyntheticKind,
    };
    use crate::stores::{InMemoryConversationStore, InMemoryStateStore};
    use crate::traits::{ConversationStore, InputSender};
    use async_trait::async_trait;
    use infinity_provider_protocol::message::{
        AssistantContent, Message, ToolCall, ToolFunction, ToolResult, ToolResultContent,
        UserContent,
    };
    // ── No-op InputSender ──

    #[derive(Clone)]
    struct StubSender;

    #[async_trait]
    impl InputSender for StubSender {
        type Error = std::io::Error;
        async fn send_to_input_queue(
            &self,
            _message: crate::message::InputMessage,
            _dedup_id: &str,
        ) -> Result<(), std::io::Error> {
            Ok(())
        }
    }

    // ── Helpers ──

    fn user_text_msg(group_id: &str, text: &str) -> InputMessage {
        InputMessage {
            content: InputMessageContent::User(UserContent::text(text)),
            group_id: group_id.into(),
            metadata: None,
            synthetic: None,
            display_as: None,
            subscription: false,
        }
    }

    fn tool_call_msg(id: &str, name: &str, args: serde_json::Value) -> Message {
        Message::Assistant {
            content: vec![AssistantContent::ToolCall(ToolCall {
                id: id.to_owned(),
                call_id: None,
                function: ToolFunction {
                    name: name.to_owned(),
                    arguments: args,
                },
            })],
        }
    }

    fn tool_result_input(
        group_id: &str,
        tool_call_id: &str,
        result_text: &str,
        synthetic: Option<SyntheticKind>,
    ) -> InputMessage {
        InputMessage {
            content: InputMessageContent::User(UserContent::ToolResult(ToolResult {
                id: tool_call_id.to_owned(),
                call_id: None,
                content: vec![ToolResultContent::Text(
                    infinity_provider_protocol::message::Text {
                        text: result_text.to_owned(),
                    },
                )],
            })),
            group_id: group_id.into(),
            metadata: None,
            synthetic,
            display_as: None,
            subscription: false,
        }
    }

    // ── Tests ──

    #[tokio::test]
    async fn simple_user_message_on_empty_history() {
        let store = InMemoryConversationStore::new();
        let hm = make_history(&store, vec![]).await;

        let result = prepare_input(
            user_text_msg("thread-1", "hello"),
            "msg-1".to_owned(),
            &hm,
            &store,
            &StubSender,
        )
        .await
        .expect("prepare input");

        assert_eq!(result, PrepareResult::Ready);
        insta::assert_json_snapshot!(hm.history.into_inner());
    }

    #[tokio::test]
    async fn closed_thread_ignores() {
        let store = InMemoryConversationStore::new();
        store
            .ensure_root_thread(ThreadId::from_ref("thread-1"))
            .await
            .expect("testing");
        store
            .close_thread(ThreadId::from_ref("thread-1"))
            .await
            .expect("testing");
        let hm = make_history(&store, vec![]).await;

        let result = prepare_input(
            user_text_msg("thread-1", "hello"),
            "msg-1".to_owned(),
            &hm,
            &store,
            &StubSender,
        )
        .await
        .expect("prepare input");

        assert_eq!(result, PrepareResult::Handled);
        assert!(hm.history.into_inner().is_empty());
    }

    #[tokio::test]
    async fn oauth_required_returns_auth_url() {
        let store = InMemoryConversationStore::new();
        let hm = make_history(&store, vec![]).await;

        let input = InputMessage {
            content: InputMessageContent::OAuth(OAuthRequired {
                content_type: "oauth_required".to_owned(),
                id: "oauth-1".into(),
                call_id: None,
                auth_url: "https://example.com/auth".to_owned(),
            }),
            group_id: "thread-1".into(),
            metadata: None,
            synthetic: None,
            display_as: None,
            subscription: false,
        };

        let result = prepare_input(input, "msg-1".to_owned(), &hm, &store, &StubSender)
            .await
            .expect("prepare input");

        insta::assert_json_snapshot!(result);
        assert!(hm.history.into_inner().is_empty());
    }

    #[tokio::test]
    async fn duplicate_message_returns_handled() {
        let store = InMemoryConversationStore::new();
        let hm = make_history(&store, vec![]).await;

        // First call succeeds
        let r1 = prepare_input(
            user_text_msg("thread-1", "hello"),
            "msg-1".to_owned(),
            &hm,
            &store,
            &StubSender,
        )
        .await
        .expect("prepare input");
        assert!(matches!(r1, PrepareResult::Ready));

        // Same message_id again
        let r2 = prepare_input(
            user_text_msg("thread-1", "hello"),
            "msg-1".to_owned(),
            &hm,
            &store,
            &StubSender,
        )
        .await
        .expect("prepare input");

        assert_eq!(r2, PrepareResult::Handled);
        // History should still have only one user message
        insta::assert_json_snapshot!(hm.history.into_inner());
    }

    #[tokio::test]
    async fn user_message_interrupts_pending_tool_call() {
        let store = InMemoryConversationStore::new();
        // History has a user msg, then an assistant tool call that hasn't been answered
        let initial = vec![
            Message::User {
                content: vec![UserContent::text("do something")],
            },
            tool_call_msg("tc-1", "some_tool", serde_json::json!({"x": 1})),
        ];
        let hm = make_history(&store, initial).await;

        let result = prepare_input(
            user_text_msg("thread-1", "actually, never mind"),
            "msg-2".to_owned(),
            &hm,
            &store,
            &StubSender,
        )
        .await
        .expect("prepare input");

        assert_eq!(result, PrepareResult::Ready);
        // Should have: original user, tool call, interrupt, new user msg
        // (no synthetic result is stored)...
        insta::assert_json_snapshot!(hm.history.borrow().clone());
        // ...but the model still sees the call answered as interrupted.
        let rendered = hm.model_history(true).0;
        assert_eq!(
            rendered[3..],
            [
                Message::User {
                    content: vec![UserContent::ToolResult(ToolResult {
                        id: "tc-1".to_owned(),
                        call_id: None,
                        content: vec![ToolResultContent::Text(
                            infinity_provider_protocol::message::Text {
                                text: TOOL_CALL_INTERRUPTED_TEXT.to_owned(),
                            }
                        )],
                    })],
                },
                Message::User {
                    content: vec![UserContent::text("actually, never mind")],
                },
            ]
        );
    }

    /// An interrupt marker settles a pending call by itself (no second
    /// entry), and a late real result for the call is ignored.
    #[tokio::test]
    async fn interrupt_marker_settles_pending_tool_call() {
        let store = InMemoryConversationStore::new();
        let initial = vec![tool_call_msg("tc-1", "some_tool", serde_json::json!({}))];
        let hm = make_history(&store, initial).await;
        for (input, id) in [
            (InputMessage::interrupt("thread-1"), "msg-1"),
            (tool_result_input("thread-1", "tc-1", "late", None), "msg-2"),
        ] {
            prepare_input(input, id.to_owned(), &hm, &store, &StubSender)
                .await
                .expect("prepare input");
        }
        assert!(matches!(
            hm.history.borrow().as_slice(),
            [InfinityMessage::ToolCall { .. }, InfinityMessage::Interrupt]
        ));
        assert_eq!(
            hm.take_interrupted_tool_calls(),
            vec![ToolCallId::from("tc-1")]
        );
    }

    /// An interruption that settles a pending tool call is committed
    /// known-safe, so the step's commit barrier persists it before any
    /// completion runs — while the interrupting input itself stays
    /// unvalidated and unpersisted.
    #[tokio::test]
    async fn interrupt_settling_tool_call_is_known_safe() {
        let store = InMemoryConversationStore::new();
        let initial = vec![
            Message::User {
                content: vec![UserContent::text("do something")],
            },
            tool_call_msg("tc-1", "some_tool", serde_json::json!({})),
        ];
        let hm = make_history(&store, initial).await;

        prepare_input(
            user_text_msg("thread-1", "never mind"),
            "msg-2".to_owned(),
            &hm,
            &store,
            &StubSender,
        )
        .await
        .expect("prepare input");

        assert!(
            matches!(
                hm.pending_items.borrow().as_slice(),
                [PendingItem {
                    message: InfinityMessage::Interrupt,
                    ..
                }]
            ),
            "the marker is the only known-safe item"
        );
        assert_eq!(hm.unvalidated_len(), 1, "the user text awaits validation");

        // What the step's commit barrier writes before invoking the model:
        hm.sync().await.expect("sync");
        let stored = persisted(&store);
        assert!(
            stored.contains("(Interrupt, None)"),
            "interrupt is durable: {stored}"
        );
        assert!(
            !stored.contains("never mind"),
            "the interrupting input is not: {stored}"
        );
    }

    /// If the interrupting input turns out to be oversized and is dropped on
    /// context overflow, the interruption is still recorded and the tool
    /// call stays settled in the retry request.
    #[tokio::test]
    async fn oversized_interrupting_input_keeps_the_tool_call_settled() {
        let store = InMemoryConversationStore::new();
        let initial = vec![
            Message::User {
                content: vec![UserContent::text("do something")],
            },
            tool_call_msg("tc-1", "some_tool", serde_json::json!({})),
        ];
        let hm = make_history(&store, initial).await;
        prepare_input(
            user_text_msg("thread-1", "enormous"),
            "msg-2".to_owned(),
            &hm,
            &store,
            &StubSender,
        )
        .await
        .expect("prepare input");

        assert_eq!(
            recover_from_overflow(&hm).await,
            OverflowRecovery::DroppedInputs(1)
        );
        assert!(matches!(
            hm.history.borrow().as_slice(),
            [
                InfinityMessage::User { .. },
                InfinityMessage::ToolCall { .. },
                InfinityMessage::Interrupt
            ]
        ));
        // The model never sees an unanswered tool_use.
        let rendered = hm.model_history(true).0;
        assert_eq!(
            rendered.last(),
            Some(&Message::User {
                content: vec![UserContent::ToolResult(ToolResult {
                    id: "tc-1".to_owned(),
                    call_id: None,
                    content: vec![ToolResultContent::Text(
                        infinity_provider_protocol::message::Text {
                            text: TOOL_CALL_INTERRUPTED_TEXT.to_owned(),
                        }
                    )],
                })],
            })
        );
    }

    #[tokio::test]
    async fn tool_result_appended_to_history() {
        let store = InMemoryConversationStore::new();
        let initial = vec![
            Message::User {
                content: vec![UserContent::text("do something")],
            },
            tool_call_msg("tc-1", "some_tool", serde_json::json!({"x": 1})),
        ];
        let hm = make_history(&store, initial).await;

        let input = tool_result_input("thread-1", "tc-1", "tool output", None);

        let result = prepare_input(input, "msg-2".to_owned(), &hm, &store, &StubSender)
            .await
            .expect("prepare input");

        assert_eq!(result, PrepareResult::Ready);
        insta::assert_json_snapshot!(hm.history.into_inner());
    }

    #[tokio::test]
    async fn thread_report_synthetic_event() {
        let store = InMemoryConversationStore::new();
        // Tool call already completed before the thread report arrives
        let initial = vec![
            Message::User {
                content: vec![UserContent::text("subscribe")],
            },
            tool_call_msg(
                "tc-sub",
                "subscribe_tool",
                serde_json::json!({"topic": "events"}),
            ),
            Message::User {
                content: vec![UserContent::ToolResult(ToolResult {
                    id: "tc-sub".to_owned(),
                    call_id: None,
                    content: vec![ToolResultContent::Text(
                        infinity_provider_protocol::message::Text {
                            text: "subscribed successfully".to_owned(),
                        },
                    )],
                })],
            },
        ];
        let hm = make_history(&store, initial).await;

        let input = tool_result_input(
            "thread-1",
            "tc-sub",
            "thread report data",
            Some(SyntheticKind::Tagged(TaggedSyntheticKind::ThreadReport {
                tool_call_id: "tc-sub".into(),
                child_thread_id: "thread-1".into(),
                closed: false,
            })),
        );

        let result = prepare_input(input, "msg-2".to_owned(), &hm, &store, &StubSender)
            .await
            .expect("prepare input");

        assert_eq!(result, PrepareResult::Ready);
        // Should have: original user, original tool call, original result, subscription event (with embedded invocation)
        insta::assert_json_snapshot!(
            hm.history.into_inner(),
            { "[3].result.id" => "[uuid]", "[3].invocation.id" => "[uuid]" }
        );
    }

    #[tokio::test]
    async fn thread_report_tool_interruption() {
        let store = InMemoryConversationStore::new();
        // Tool call is still pending when the thread report arrives
        let initial = vec![
            Message::User {
                content: vec![UserContent::text("subscribe")],
            },
            tool_call_msg(
                "tc-sub",
                "subscribe_tool",
                serde_json::json!({"topic": "events"}),
            ),
        ];
        let hm = make_history(&store, initial).await;

        let input = tool_result_input(
            "thread-1",
            "tc-sub",
            "thread report data",
            Some(SyntheticKind::Tagged(TaggedSyntheticKind::ThreadReport {
                tool_call_id: "tc-sub".into(),
                child_thread_id: "thread-1".into(),
                closed: false,
            })),
        );

        let result = prepare_input(input, "msg-2".to_owned(), &hm, &store, &StubSender)
            .await
            .expect("prepare input");

        assert_eq!(result, PrepareResult::Ready);
        insta::assert_json_snapshot!(
            hm.history.into_inner(),
            { "[2].result.id" => "[uuid]", "[2].invocation.id" => "[uuid]" }
        );
    }

    #[tokio::test]
    async fn subscription_event_spawned_thread() {
        let store = InMemoryConversationStore::new();
        // Tool call already completed with a result before the event arrives
        let initial = vec![
            Message::User {
                content: vec![UserContent::text("subscribe")],
            },
            tool_call_msg(
                "tc-sub",
                "subscribe_tool",
                serde_json::json!({"topic": "events"}),
            ),
            Message::User {
                content: vec![UserContent::ToolResult(ToolResult {
                    id: "tc-sub".to_owned(),
                    call_id: None,
                    content: vec![ToolResultContent::Text(
                        infinity_provider_protocol::message::Text {
                            text: "subscribed successfully".to_owned(),
                        },
                    )],
                })],
            },
        ];
        let hm = make_history(&store, initial).await;

        let input = tool_result_input(
            "thread-1",
            "tc-sub",
            "event payload",
            Some(SyntheticKind::Tagged(
                TaggedSyntheticKind::SubscriptionEvent {
                    tool_call_id: "tc-sub".into(),
                    associative: false,
                    r#final: false,
                },
            )),
        );

        let result = prepare_input(input, "msg-2".to_owned(), &hm, &store, &StubSender)
            .await
            .expect("prepare input");

        assert_eq!(result, PrepareResult::Handled);
        assert_eq!(hm.thread_id.as_str(), "thread-1");
    }

    #[tokio::test]
    async fn subscription_event_tool_interruption() {
        let store = InMemoryConversationStore::new();
        // Tool call is still pending (no result yet) when the event arrives
        let initial = vec![
            Message::User {
                content: vec![UserContent::text("subscribe")],
            },
            tool_call_msg(
                "tc-sub",
                "subscribe_tool",
                serde_json::json!({"topic": "events"}),
            ),
        ];
        let hm = make_history(&store, initial).await;

        let input = tool_result_input(
            "thread-1",
            "tc-sub",
            "event payload",
            Some(SyntheticKind::Tagged(
                TaggedSyntheticKind::SubscriptionEvent {
                    tool_call_id: "tc-sub".into(),
                    associative: false,
                    r#final: false,
                },
            )),
        );

        let result = prepare_input(input, "msg-2".to_owned(), &hm, &store, &StubSender)
            .await
            .expect("prepare input");

        assert_eq!(result, PrepareResult::Handled);
        assert_eq!(hm.thread_id.as_str(), "thread-1");
    }

    #[tokio::test]
    async fn synthetic_with_missing_tool_call_returns_handled() {
        let store = InMemoryConversationStore::new();
        // Empty history — no tool call to match
        let hm = make_history(&store, vec![]).await;

        let input = tool_result_input(
            "thread-1",
            "nonexistent-tc",
            "some data",
            Some(SyntheticKind::Tagged(
                TaggedSyntheticKind::SubscriptionEvent {
                    tool_call_id: "nonexistent-tc".into(),
                    associative: false,
                    r#final: false,
                },
            )),
        );

        let result = prepare_input(input, "msg-1".to_owned(), &hm, &store, &StubSender)
            .await
            .expect("prepare input");

        assert_eq!(result, PrepareResult::Handled);
        assert!(hm.history.into_inner().is_empty());
    }

    #[tokio::test]
    async fn metadata_is_updated_before_processing() {
        let store = InMemoryConversationStore::new();
        let hm = make_history(&store, vec![]).await;
        assert!(hm.get_metadata().is_none());

        let input = InputMessage {
            content: InputMessageContent::User(UserContent::text("hi")),
            group_id: "thread-1".into(),
            metadata: Some(serde_json::json!({"user_id": "u-123"})),
            synthetic: None,
            display_as: None,
            subscription: false,
        };

        let _ = prepare_input(input, "msg-1".to_owned(), &hm, &store, &StubSender)
            .await
            .expect("prepare input");

        insta::assert_json_snapshot!(hm.get_metadata());
    }

    #[tokio::test]
    async fn associative_subscription_event_inlined() {
        let store = InMemoryConversationStore::new();
        // Tool call already completed with a result before the associative event arrives
        let initial = vec![
            Message::User {
                content: vec![UserContent::text("run command")],
            },
            tool_call_msg(
                "tc-cmd",
                "execute_command",
                serde_json::json!({"command": "make build"}),
            ),
            Message::User {
                content: vec![UserContent::ToolResult(ToolResult {
                    id: "tc-cmd".to_owned(),
                    call_id: None,
                    content: vec![ToolResultContent::Text(infinity_provider_protocol::message::Text {
                        text: "Command is still running. Output will be streamed via subscription events.".to_owned(),
                    })],
                })],
            },
        ];
        let hm = make_history(&store, initial).await;

        let input = tool_result_input(
            "thread-1",
            "tc-cmd",
            "build output chunk\n[exit code: 0]",
            Some(SyntheticKind::Tagged(
                TaggedSyntheticKind::SubscriptionEvent {
                    tool_call_id: "tc-cmd".into(),
                    associative: true,
                    r#final: false,
                },
            )),
        );

        let result = prepare_input(input, "msg-2".to_owned(), &hm, &store, &StubSender)
            .await
            .expect("prepare input");

        assert_eq!(result, PrepareResult::Ready);
        // Should NOT spawn a subthread — stays in the same thread
        assert_eq!(hm.thread_id.as_str(), "thread-1");
        // Should have: original user, tool call, original result, subscription event (with embedded invocation)
        insta::assert_json_snapshot!(
            hm.history.into_inner(),
            { "[3].result.id" => "[uuid]", "[3].invocation.id" => "[uuid]" }
        );
    }

    #[tokio::test]
    async fn associative_subscription_event_tool_interruption() {
        let store = InMemoryConversationStore::new();
        // Tool call is still pending (no result yet) when the associative event arrives
        let initial = vec![
            Message::User {
                content: vec![UserContent::text("run command")],
            },
            tool_call_msg(
                "tc-cmd",
                "execute_command",
                serde_json::json!({"command": "make build"}),
            ),
        ];
        let hm = make_history(&store, initial).await;

        let input = tool_result_input(
            "thread-1",
            "tc-cmd",
            "build output chunk\n[exit code: 0]",
            Some(SyntheticKind::Tagged(
                TaggedSyntheticKind::SubscriptionEvent {
                    tool_call_id: "tc-cmd".into(),
                    associative: true,
                    r#final: false,
                },
            )),
        );

        let result = prepare_input(input, "msg-2".to_owned(), &hm, &store, &StubSender)
            .await
            .expect("prepare input");

        assert_eq!(result, PrepareResult::Ready);
        // Should NOT spawn a subthread — stays in the same thread
        assert_eq!(hm.thread_id.as_str(), "thread-1");
        insta::assert_json_snapshot!(
            hm.history.into_inner(),
            { "[2].result.id" => "[uuid]", "[2].invocation.id" => "[uuid]" }
        );
    }

    /// An event that interrupts a pending tool call records no marker: the
    /// event is the record. Nothing is persisted until the model validates
    /// it (so a crash here leaves the log ending on the tool call — "in
    /// flight", not "stopped"), the call is still reported for
    /// cancellation, and the model sees it answered as interrupted by an
    /// event.
    #[tokio::test]
    async fn event_interruption_is_inferred_not_recorded() {
        let store = InMemoryConversationStore::new();
        let initial = vec![
            Message::User {
                content: vec![UserContent::text("wait for it")],
            },
            tool_call_msg("tc-sleep", "sleep", serde_json::json!({"seconds": 60})),
        ];
        let hm = make_history(&store, initial).await;

        let input = tool_result_input(
            "thread-1",
            "tc-sleep",
            "something happened",
            Some(SyntheticKind::Tagged(
                TaggedSyntheticKind::SubscriptionEvent {
                    tool_call_id: "tc-sleep".into(),
                    associative: true,
                    r#final: false,
                },
            )),
        );
        prepare_input(input, "msg-2".to_owned(), &hm, &store, &StubSender)
            .await
            .expect("prepare input");

        assert!(matches!(
            hm.history.borrow().as_slice(),
            [
                InfinityMessage::User { .. },
                InfinityMessage::ToolCall { .. },
                InfinityMessage::SubscriptionEvent { .. }
            ]
        ));
        assert_eq!(hm.unvalidated_len(), 1, "the event is unvalidated");
        assert!(hm.pending_items.borrow().is_empty(), "nothing known-safe");
        assert_eq!(
            persisted(&store),
            "[]",
            "nothing reached the store before validation"
        );
        assert_eq!(
            hm.take_interrupted_tool_calls(),
            vec![ToolCallId::from("tc-sleep")]
        );
        let rendered = hm.model_history(true).0;
        assert_eq!(
            rendered[3],
            Message::User {
                content: vec![UserContent::ToolResult(ToolResult {
                    id: "tc-sleep".to_owned(),
                    call_id: None,
                    content: vec![ToolResultContent::Text(
                        infinity_provider_protocol::message::Text {
                            text: crate::message::TOOL_CALL_INTERRUPTED_BY_EVENT_TEXT.to_owned(),
                        }
                    )],
                })],
            }
        );
    }

    // `run_completion` tests
    use std::collections::HashMap;

    use super::{CompletionAction, CompletionEvent, HistoryManager};
    use crate::test_helpers::{mock_provider, mock_provider_with_image_support};
    use crate::tools::{Tool, ToolContext};
    use futures_util::StreamExt;
    use infinity_provider_protocol::ToolDefinition;
    use rap_protocol::ThreadId;

    fn no_tools() -> (
        Vec<ToolDefinition>,
        HashMap<String, &'static dyn Tool<StubSender>>,
    ) {
        (vec![], HashMap::new())
    }

    // ── Tests ──

    #[tokio::test(flavor = "current_thread")]
    async fn basic_text_completion() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (provider, mut ctrl) = mock_provider();
                let convo_store = InMemoryConversationStore::new();
                let hm = make_history(
                    &convo_store,
                    vec![Message::User {
                        content: vec![UserContent::text("hello")],
                    }],
                )
                .await;
                let (tool_defs, tool_registry) = no_tools();
                let (_cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();

                // Spawn the stream consumer
                let handle = tokio::task::spawn_local(async move {
                    let stream = run_completion(
                        &provider,
                        "mock",
                        false,
                        &hm,
                        &tool_defs,
                        &tool_registry,
                        cancel_rx,
                    );
                    tokio::pin!(stream);
                    let mut texts = Vec::new();
                    let mut got_done = false;
                    while let Some(ev) = stream.next().await {
                        match ev.expect("receive stream event") {
                            CompletionEvent::TextChunk(t) => texts.push(t),
                            CompletionEvent::Action(CompletionAction::Done(_)) => {
                                got_done = true;
                            }
                            _ => {}
                        }
                    }
                    (texts, got_done)
                });

                // Feed the model
                let _req = ctrl.next_request().await;
                ctrl.send_text("Hello ");
                ctrl.send_text("world!");
                ctrl.finish();

                let (texts, got_done) = handle.await.expect("await task handle");
                assert_eq!(texts, vec!["Hello ", "world!"]);
                assert!(got_done);
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancellation_mid_stream() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (provider, mut ctrl) = mock_provider();
                let convo_store = InMemoryConversationStore::new();
                let hm = make_history(
                    &convo_store,
                    vec![Message::User {
                        content: vec![UserContent::text("hello")],
                    }],
                )
                .await;
                let (tool_defs, tool_registry) = no_tools();
                let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();

                let handle = tokio::task::spawn_local(async move {
                    let stream = run_completion(
                        &provider,
                        "mock",
                        false,
                        &hm,
                        &tool_defs,
                        &tool_registry,
                        cancel_rx,
                    );
                    tokio::pin!(stream);
                    let mut texts = Vec::new();
                    let mut got_done = false;
                    while let Some(ev) = stream.next().await {
                        match ev.expect("receive stream event") {
                            CompletionEvent::TextChunk(t) => texts.push(t),
                            CompletionEvent::Action(CompletionAction::Done(_)) => {
                                got_done = true;
                            }
                            _ => {}
                        }
                    }
                    (texts, got_done)
                });

                let _req = ctrl.next_request().await;
                ctrl.send_text("partial");
                // Give the stream a moment to process the chunk
                tokio::task::yield_now().await;
                tokio::task::yield_now().await;
                // Cancel before finishing
                cancel_tx.send(()).expect("send cancel signal");

                let (texts, got_done) = handle.await.expect("await task handle");
                assert_eq!(texts, vec!["partial"]);
                // Should NOT get Done — stream was cancelled
                assert!(!got_done);
            })
            .await;
    }

    /// Run one completion over `hm` against a mock model that answers with a
    /// single tool call, and return the terminal action.
    async fn completion_ending_in_tool_call(
        hm: &HistoryManager<InMemoryConversationStore, InMemoryStateStore>,
        tool_name: &str,
    ) -> CompletionAction {
        let (provider, mut ctrl) = mock_provider();
        let (tool_defs, tool_registry) = no_tools();
        let (_cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
        let stream = run_completion(
            &provider,
            "mock",
            false,
            hm,
            &tool_defs,
            &tool_registry,
            cancel_rx,
        );
        tokio::pin!(stream);
        let drive = async {
            let mut action = None;
            while let Some(ev) = stream.next().await {
                if let CompletionEvent::Action(a @ CompletionAction::ExecuteToolCall { .. }) =
                    ev.expect("receive stream event")
                {
                    action = Some(a);
                }
            }
            action.expect("a tool call action")
        };
        let respond = async {
            let _req = ctrl.next_request().await;
            ctrl.send_tool_call("tc-1", tool_name, serde_json::json!({}));
            ctrl.finish();
        };
        let (action, ()) = tokio::join!(drive, respond);
        action
    }

    /// A call to a tool the thread does not have ends the round like any
    /// other tool call; dispatching it answers the call with an error result
    /// through the input queue, so the next round can recover.
    #[tokio::test(flavor = "current_thread")]
    async fn unknown_tool_call_is_answered_with_error_result() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let convo_store = InMemoryConversationStore::new();
                let hm = make_history(
                    &convo_store,
                    vec![Message::User {
                        content: vec![UserContent::text("do it")],
                    }],
                )
                .await;
                let action = completion_ending_in_tool_call(&hm, "nonexistent_tool").await;
                assert!(
                    matches!(&action, CompletionAction::ExecuteToolCall { tool_name, .. } if tool_name == "nonexistent_tool"),
                    "the unknown call is handed to dispatch like any other"
                );
                assert!(
                    matches!(hm.history.borrow().last(), Some(InfinityMessage::ToolCall { .. })),
                    "the call is committed before dispatch"
                );

                let (context, mut rx) = capturing_ctx("thread-1", vec!["thread-1".into()]);
                let registry: HashMap<String, &dyn Tool<CapturingSender>> = HashMap::new();
                execute_action(action, &registry, &context)
                    .await
                    .expect("an unknown tool is not a dispatch failure");
                let (id, _, text) = captured_tool_result(&mut rx);
                assert_eq!(id, "tc-1");
                assert!(
                    text.contains("does not exist"),
                    "expected an error about the nonexistent tool, got: {text}"
                );
            })
            .await;
    }

    /// The synthetic `receive_event__injected` call cannot be invoked by the
    /// model; it is answered with an explanatory error result.
    #[tokio::test(flavor = "current_thread")]
    async fn receive_event_injected_tool_rejected() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let convo_store = InMemoryConversationStore::new();
                let hm = make_history(
                    &convo_store,
                    vec![Message::User {
                        content: vec![UserContent::text("do it")],
                    }],
                )
                .await;
                let action = completion_ending_in_tool_call(&hm, "receive_event__injected").await;
                let (context, mut rx) = capturing_ctx("thread-1", vec!["thread-1".into()]);
                let registry: HashMap<String, &dyn Tool<CapturingSender>> = HashMap::new();
                execute_action(action, &registry, &context)
                    .await
                    .expect("not a dispatch failure");
                let (id, _, text) = captured_tool_result(&mut rx);
                assert_eq!(id, "tc-1");
                assert!(
                    text.contains("cannot directly invoke"),
                    "expected the injected-only explanation, got: {text}"
                );
            })
            .await;
    }

    // ── Image tool result handling ──

    /// History ending in a tool result that carries both text and an image.
    fn image_tool_result_history() -> Vec<Message> {
        vec![
            Message::User {
                content: vec![UserContent::text("show me the logo")],
            },
            tool_call_msg(
                "tc-img",
                "read_file",
                serde_json::json!({"path": "logo.png"}),
            ),
            Message::User {
                content: vec![UserContent::ToolResult(ToolResult {
                    id: "tc-img".to_owned(),
                    call_id: None,
                    content: vec![
                        ToolResultContent::text("Read image file \"logo.png\""),
                        ToolResultContent::Image(infinity_provider_protocol::message::Image {
                            data: infinity_provider_protocol::message::ImageSource::Base64(
                                "aGVsbG8=".to_owned(),
                            ),
                            media_type: Some(
                                infinity_provider_protocol::message::ImageMediaType::PNG,
                            ),
                        }),
                    ],
                })],
            },
        ]
    }

    /// Collect the tool-result content items of the `tc-img` tool result in a
    /// request's chat history.
    fn image_result_content(req: &CompletionRequest) -> Vec<ToolResultContent> {
        req.chat_history
            .iter()
            .find_map(|m| {
                if let Message::User { content } = m
                    && let Some(UserContent::ToolResult(res)) = content.first()
                    && res.id == "tc-img"
                {
                    Some(res.content.to_vec())
                } else {
                    None
                }
            })
            .expect("tool result tc-img should be in chat history")
    }

    #[tokio::test(flavor = "current_thread")]
    async fn image_tool_result_sent_to_image_capable_model() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (provider, mut ctrl) = mock_provider_with_image_support(true);
                let convo_store = InMemoryConversationStore::new();
                let hm = make_history(&convo_store, image_tool_result_history()).await;
                let (tool_defs, tool_registry) = no_tools();
                let (_cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
                let handle = tokio::task::spawn_local(async move {
                    let stream = run_completion(
                        &provider,
                        "mock",
                        true,
                        &hm,
                        &tool_defs,
                        &tool_registry,
                        cancel_rx,
                    );
                    tokio::pin!(stream);
                    while stream.next().await.is_some() {}
                });

                let req = ctrl.next_request().await;
                let content = image_result_content(&req);
                assert_eq!(content.len(), 2);
                assert!(
                    matches!(&content[1], ToolResultContent::Image(img)
                        if img.data == infinity_provider_protocol::message::ImageSource::Base64("aGVsbG8=".to_owned())),
                    "image content should be passed through unchanged, got {content:?}"
                );

                ctrl.send_text("nice logo");
                ctrl.finish();
                handle.await.expect("await task handle");
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn image_tool_result_stripped_for_non_image_model() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                // The default mock provider does not declare image support.
                let (provider, mut ctrl) = mock_provider();
                let convo_store = InMemoryConversationStore::new();
                let hm = make_history(&convo_store, image_tool_result_history()).await;
                let (tool_defs, tool_registry) = no_tools();
                let (_cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();

                let handle = tokio::task::spawn_local(async move {
                    let stream = run_completion(
                        &provider,
                        "mock",
                        false,
                        &hm,
                        &tool_defs,
                        &tool_registry,
                        cancel_rx,
                    );
                    tokio::pin!(stream);
                    while stream.next().await.is_some() {}
                });

                let req = ctrl.next_request().await;
                let content = image_result_content(&req);
                assert_eq!(content.len(), 2);
                match &content[0] {
                    ToolResultContent::Text(t) => {
                        assert_eq!(t.text, "Read image file \"logo.png\"")
                    }
                    other => panic!("expected text content, got {other:?}"),
                }
                match &content[1] {
                    ToolResultContent::Text(t) => assert_eq!(t.text, IMAGE_OMITTED_PLACEHOLDER),
                    other => panic!("image should be replaced with placeholder, got {other:?}"),
                }

                ctrl.send_text("cannot see images");
                ctrl.finish();
                handle.await.expect("await task handle");
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn thinking_chunks_emitted() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (provider, mut ctrl) = mock_provider();
                let convo_store = InMemoryConversationStore::new();
                let hm = make_history(
                    &convo_store,
                    vec![Message::User {
                        content: vec![UserContent::text("think hard")],
                    }],
                )
                .await;
                let (tool_defs, tool_registry) = no_tools();
                let (_cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();

                let handle = tokio::task::spawn_local(async move {
                    let stream = run_completion(
                        &provider,
                        "mock",
                        false,
                        &hm,
                        &tool_defs,
                        &tool_registry,
                        cancel_rx,
                    );
                    tokio::pin!(stream);
                    let mut events = Vec::new();
                    while let Some(ev) = stream.next().await {
                        match ev.expect("receive stream event") {
                            CompletionEvent::ThinkingStart => events.push("start".to_owned()),
                            CompletionEvent::ThinkingEnd => events.push("end".to_owned()),
                            CompletionEvent::ThinkingChunk(c) => {
                                events.push(format!("think:{}", c))
                            }
                            CompletionEvent::TextChunk(t) => events.push(format!("text:{}", t)),
                            _ => {}
                        }
                    }
                    events
                });

                let _req = ctrl.next_request().await;
                ctrl.send_chunk(StreamChunk::ReasoningDelta {
                    id: None,
                    text: "hmm".into(),
                });
                ctrl.send_chunk(StreamChunk::ReasoningDelta {
                    id: None,
                    text: "...".into(),
                });
                ctrl.send_text("answer");
                ctrl.finish();

                let events = handle.await.expect("await task handle");
                assert_eq!(
                    events,
                    vec!["start", "think:hmm", "think:...", "end", "text:answer"]
                );
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn async_tool_call_yields_execute_action() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (provider, mut ctrl) = mock_provider();
                let convo_store = InMemoryConversationStore::new();
                let hm = make_history(
                    &convo_store,
                    vec![Message::User {
                        content: vec![UserContent::text("run tool")],
                    }],
                )
                .await;

                struct AsyncTool;
                #[async_trait]
                impl Tool<StubSender> for AsyncTool {
                    fn name(&self) -> &str {
                        "async_tool"
                    }
                    fn description(&self) -> &str {
                        "async"
                    }
                    fn parameters(&self) -> serde_json::Value {
                        serde_json::json!({"type": "object", "properties": {}})
                    }
                    async fn execute(
                        &self,
                        _: serde_json::Value,
                        _: ToolCallId,
                        _: Option<ProviderCallId>,
                        _: &ToolContext<StubSender>,
                    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
                        Ok(())
                    }
                }
                static ASYNC_TOOL: AsyncTool = AsyncTool;

                let tool_defs = vec![ToolDefinition {
                    name: "async_tool".into(),
                    description: "async".into(),
                    parameters: serde_json::json!({"type": "object"}),
                }];
                let mut tool_registry: HashMap<String, &dyn Tool<StubSender>> = HashMap::new();
                tool_registry.insert("async_tool".into(), &ASYNC_TOOL);
                let (_cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();

                let handle = tokio::task::spawn_local(async move {
                    let stream = run_completion(
                        &provider,
                        "mock",
                        false,
                        &hm,
                        &tool_defs,
                        &tool_registry,
                        cancel_rx,
                    );
                    tokio::pin!(stream);
                    let mut tool_call_name = None;
                    while let Some(ev) = stream.next().await {
                        if let Ok(CompletionEvent::Action(CompletionAction::ExecuteToolCall {
                            tool_name,
                            ..
                        })) = ev
                        {
                            tool_call_name = Some(tool_name);
                        }
                    }
                    tool_call_name
                });

                let _req = ctrl.next_request().await;
                ctrl.send_tool_call("tc-1", "async_tool", serde_json::json!({"x": 1}));
                ctrl.finish();

                let name = handle.await.expect("await task handle");
                assert_eq!(name, Some("async_tool".to_owned()));
            })
            .await;
    }

    /// Regression test: Bedrock streams *concurrent* tool calls in a single
    /// assistant message (each closed content block yields another
    /// `ToolCall`), with interleaved reasoning between them. Only the first
    /// call is executed — its result arrives in a later round — so everything
    /// streamed after it must be suppressed. Previously the ignored second
    /// call's name/argument deltas and the interleaved reasoning were
    /// forwarded as `ThinkingChunk`s, so clients saw "thinking" streaming
    /// *before* the executed call's `ToolResult`. Worse, the trailing
    /// reasoning block was committed to history after the tool call, which
    /// broke the `history.last()` match when the result arrived (the result
    /// was dropped and the call stranded as unanswered).
    #[tokio::test(flavor = "current_thread")]
    async fn concurrent_tool_calls_suppress_trailing_stream_content() {
        use infinity_provider_protocol::StreamChunk;
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (provider, mut ctrl) = mock_provider();
                let convo_store = InMemoryConversationStore::new();
                let hm = make_history(
                    &convo_store,
                    vec![Message::User {
                        content: vec![UserContent::text("run tools")],
                    }],
                )
                .await;

                struct AsyncTool;
                #[async_trait]
                impl Tool<StubSender> for AsyncTool {
                    fn name(&self) -> &str {
                        "async_tool"
                    }
                    fn description(&self) -> &str {
                        "async"
                    }
                    fn parameters(&self) -> serde_json::Value {
                        serde_json::json!({"type": "object", "properties": {}})
                    }
                    async fn execute(
                        &self,
                        _: serde_json::Value,
                        _: ToolCallId,
                        _: Option<ProviderCallId>,
                        _: &ToolContext<StubSender>,
                    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
                        Ok(())
                    }
                }
                static ASYNC_TOOL2: AsyncTool = AsyncTool;

                let tool_defs = vec![ToolDefinition {
                    name: "async_tool".into(),
                    description: "async".into(),
                    parameters: serde_json::json!({"type": "object"}),
                }];
                let mut tool_registry: HashMap<String, &dyn Tool<StubSender>> = HashMap::new();
                tool_registry.insert("async_tool".into(), &ASYNC_TOOL2);
                let (_cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();

                let handle = tokio::task::spawn_local(async move {
                    let stream = run_completion(
                        &provider,
                        "mock",
                        false,
                        &hm,
                        &tool_defs,
                        &tool_registry,
                        cancel_rx,
                    );
                    tokio::pin!(stream);
                    let mut tags: Vec<&'static str> = Vec::new();
                    while let Some(ev) = stream.next().await {
                        tags.push(match ev.expect("receive stream event") {
                            CompletionEvent::Info(_) => "Info",
                            CompletionEvent::TextChunk(_) => "Text",
                            CompletionEvent::ThinkingStart => "ThinkingStart",
                            CompletionEvent::ThinkingEnd => "ThinkingEnd",
                            CompletionEvent::ThinkingChunk(_) => "ThinkingChunk",
                            CompletionEvent::Action(CompletionAction::ExecuteToolCall {
                                ..
                            }) => "ExecuteToolCall",
                            CompletionEvent::Action(CompletionAction::Done(_)) => "Done",
                        });
                    }
                    // Return the final history so the test can check that the
                    // executed tool call stayed the last committed entry.
                    let last = hm.history.borrow().last().cloned();
                    (tags, last)
                });

                let _req = ctrl.next_request().await;
                // Bedrock-style single assistant message with two concurrent
                // tool calls and interleaved reasoning between them.
                ctrl.send_chunk(StreamChunk::ReasoningDelta {
                    id: None,
                    text: "planning the calls".into(),
                });
                ctrl.send_chunk(StreamChunk::Reasoning(
                    infinity_provider_protocol::message::Reasoning::new_with_signature(
                        "planning the calls",
                        Some("sig-1".to_owned()),
                    ),
                ));
                ctrl.send_chunk(StreamChunk::ToolCallDelta {
                    id: "tc-1".into(),
                    content: ToolCallDeltaContent::Name("async_tool".into()),
                });
                ctrl.send_tool_call("tc-1", "async_tool", serde_json::json!({"x": 1}));
                // Second concurrent call: its deltas must not leak out as
                // thinking, and it must not be executed.
                ctrl.send_chunk(StreamChunk::ToolCallDelta {
                    id: "tc-2".into(),
                    content: ToolCallDeltaContent::Name("async_tool".into()),
                });
                ctrl.send_chunk(StreamChunk::ToolCallDelta {
                    id: "tc-2".into(),
                    content: ToolCallDeltaContent::Delta("{\"x\":2}".into()),
                });
                // Interleaved reasoning after the first call.
                ctrl.send_chunk(StreamChunk::ReasoningDelta {
                    id: None,
                    text: "now the second call".into(),
                });
                ctrl.send_chunk(StreamChunk::Reasoning(
                    infinity_provider_protocol::message::Reasoning::new_with_signature(
                        "now the second call",
                        Some("sig-2".to_owned()),
                    ),
                ));
                ctrl.send_tool_call("tc-2", "async_tool", serde_json::json!({"x": 2}));
                ctrl.finish();

                let (tags, last_history) = handle.await.expect("await task handle");

                let action_idx = tags
                    .iter()
                    .position(|t| *t == "ExecuteToolCall")
                    .expect("first tool call should be executed");
                assert_eq!(
                    tags[action_idx + 1..]
                        .iter()
                        .filter(|t| **t != "Done")
                        .count(),
                    0,
                    "no display events may be emitted after the executed tool call \
                     (they would stream as thinking before the tool result); got {tags:?}"
                );

                // The executed call must remain the last committed history
                // entry so its result matches when it arrives.
                match last_history {
                    Some(InfinityMessage::ToolCall { call, .. }) => {
                        assert_eq!(call.id, "tc-1");
                    }
                    other => panic!("history must end with the executed tool call, got {other:?}"),
                }
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stream_drop_triggers_retry() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                // When the model stream ends unexpectedly (None from next()), the loop retries.
                let (provider, mut ctrl) = mock_provider();
                let convo_store = InMemoryConversationStore::new();
                let hm = make_history(
                    &convo_store,
                    vec![Message::User {
                        content: vec![UserContent::text("go")],
                    }],
                )
                .await;
                let (tool_defs, tool_registry) = no_tools();
                let (_cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();

                let handle = tokio::task::spawn_local(async move {
                    let stream = run_completion(
                        &provider,
                        "mock",
                        false,
                        &hm,
                        &tool_defs,
                        &tool_registry,
                        cancel_rx,
                    );
                    tokio::pin!(stream);
                    let mut texts = Vec::new();
                    let mut info_count = 0;
                    while let Some(ev) = stream.next().await {
                        match ev.expect("receive stream event") {
                            CompletionEvent::TextChunk(t) => texts.push(t),
                            CompletionEvent::Info(_) => info_count += 1,
                            _ => {}
                        }
                    }
                    (texts, info_count)
                });

                // Round 1: drop the stream without sending Final (simulates unexpected end)
                let _req = ctrl.next_request().await;
                ctrl.drop_stream();

                // Round 2: retry should happen, model responds normally
                let _req2 = ctrl.next_request().await;
                ctrl.send_text("recovered");
                ctrl.finish();

                let (texts, info_count) = handle.await.expect("await task handle");
                assert_eq!(texts, vec!["recovered"]);
                assert!(
                    info_count >= 1,
                    "Should have emitted at least one Info about retry"
                );
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancellation_during_thinking_emits_thinking_end() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (provider, mut ctrl) = mock_provider();
                let convo_store = InMemoryConversationStore::new();
                let hm = make_history(
                    &convo_store,
                    vec![Message::User {
                        content: vec![UserContent::text("think")],
                    }],
                )
                .await;
                let (tool_defs, tool_registry) = no_tools();
                let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();

                let handle = tokio::task::spawn_local(async move {
                    let stream = run_completion(
                        &provider,
                        "mock",
                        false,
                        &hm,
                        &tool_defs,
                        &tool_registry,
                        cancel_rx,
                    );
                    tokio::pin!(stream);
                    let mut events = Vec::new();
                    while let Some(ev) = stream.next().await {
                        match ev.expect("receive stream event") {
                            CompletionEvent::ThinkingStart => events.push("start"),
                            CompletionEvent::ThinkingEnd => events.push("end"),
                            CompletionEvent::ThinkingChunk(_) => events.push("chunk"),
                            _ => {}
                        }
                    }
                    events
                });

                let _req = ctrl.next_request().await;
                ctrl.send_chunk(StreamChunk::ReasoningDelta {
                    id: None,
                    text: "deep thought".into(),
                });
                tokio::task::yield_now().await;
                tokio::task::yield_now().await;
                cancel_tx.send(()).expect("send cancel signal");

                let events = handle.await.expect("await task handle");
                // Should have: start, chunk, end (end emitted on cancellation)
                assert!(events.contains(&"start"));
                assert!(
                    events.last() == Some(&"end"),
                    "ThinkingEnd should be emitted on cancel, got: {:?}",
                    events
                );
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancellation_after_reasoning_does_not_commit_trailing_reasoning() {
        // A user interrupts the model after it streamed some visible text and a
        // complete reasoning block. On cancel we keep the text but must trim the
        // trailing reasoning: the next input is a user turn, and a user message
        // immediately following a reasoning block is rejected by some providers.
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (provider, mut ctrl) = mock_provider();
                let convo_store = InMemoryConversationStore::new();
                let hm = std::rc::Rc::new(
                    make_history(
                        &convo_store,
                        vec![Message::User {
                            content: vec![UserContent::text("do the thing")],
                        }],
                    )
                    .await,
                );
                let (tool_defs, tool_registry) = no_tools();
                let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();

                let hm_task = hm.clone();
                let handle = tokio::task::spawn_local(async move {
                    let stream = run_completion(
                        &provider,
                        "mock",
                        false,
                        &hm_task,
                        &tool_defs,
                        &tool_registry,
                        cancel_rx,
                    );
                    tokio::pin!(stream);
                    while stream.next().await.is_some() {}
                });

                let _req = ctrl.next_request().await;
                ctrl.send_text("here is the answer");
                // A complete reasoning block (has a signature, so it is buffered).
                ctrl.send_chunk(StreamChunk::Reasoning(
                    infinity_provider_protocol::message::Reasoning::new_with_signature(
                        "still thinking",
                        Some("sig".to_owned()),
                    ),
                ));
                tokio::task::yield_now().await;
                tokio::task::yield_now().await;
                cancel_tx.send(()).expect("send cancel signal");

                handle.await.expect("await task handle");

                // Committed history: user + assistant text, with the trailing
                // reasoning trimmed off.
                let history = hm.history.borrow();
                assert!(
                    !matches!(
                        history.last(),
                        Some(InfinityMessage::Assistant {
                            content: AssistantContent::Reasoning(_),
                            ..
                        })
                    ),
                    "history must not end on a reasoning block, got: {:?}",
                    history.last()
                );
                assert!(matches!(
                    history.last(),
                    Some(InfinityMessage::Assistant {
                        content: AssistantContent::Text(t),
                        ..
                    }) if t.text == "here is the answer"
                ));
            })
            .await;
    }

    /// Stream `reasoning` followed by a tool call in round 1, fold the call's
    /// result as the next input, and run a round 2 that returns a final text.
    /// Returns the committed history after the run and the round-2 request's
    /// `chat_history`.
    async fn run_reasoning_before_tool_call(
        reasoning: infinity_provider_protocol::message::Reasoning,
    ) -> (Vec<InfinityMessage>, Vec<Message>) {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async move {
                let (provider, mut ctrl) = mock_provider();
                let provider = std::rc::Rc::new(provider);
                let convo_store = InMemoryConversationStore::new();
                let hm = std::rc::Rc::new(
                    make_history(
                        &convo_store,
                        vec![Message::User {
                            content: vec![UserContent::text("echo something")],
                        }],
                    )
                    .await,
                );

                let tool_defs = vec![ToolDefinition {
                    name: "echo".into(),
                    description: "echoes".into(),
                    parameters: serde_json::json!({"type": "object", "properties": {"text": {"type": "string"}}}),
                }];
                let tool_registry: HashMap<String, &'static dyn Tool<StubSender>> = HashMap::new();

                type Hm = std::rc::Rc<HistoryManager<InMemoryConversationStore, InMemoryStateStore>>;
                type Provider = std::rc::Rc<
                    infinity_provider_protocol::SingleModelProvider<
                        infinity_provider_protocol::mock::MockCompletionModel,
                    >,
                >;
                let run_round = |hm: Hm,
                                 tool_defs: Vec<ToolDefinition>,
                                 tool_registry: HashMap<String, &'static dyn Tool<StubSender>>,
                                 provider: Provider| {
                    tokio::task::spawn_local(async move {
                        let (_cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
                        let stream = run_completion(
                            &*provider,
                            "mock",
                            false,
                            &*hm,
                            &tool_defs,
                            &tool_registry,
                            cancel_rx,
                        );
                        tokio::pin!(stream);
                        while let Some(ev) = stream.next().await {
                            ev.expect("receive stream event");
                        }
                    })
                };

                // Round 1: the reasoning block arrives before the tool call.
                let handle = run_round(
                    hm.clone(),
                    tool_defs.clone(),
                    tool_registry.clone(),
                    provider.clone(),
                );
                let _req = ctrl.next_request().await;
                ctrl.send_chunk(StreamChunk::Reasoning(reasoning));
                ctrl.send_tool_call("tc-1", "echo", serde_json::json!({"text": "hi"}));
                ctrl.finish();
                handle.await.expect("await task handle");

                // The call's result arrives as the next input.
                hm.handle_input(
                    InfinityMessage::ToolResult {
                        result: ToolResult {
                            id: "tc-1".to_owned(),
                            call_id: None,
                            content: vec![ToolResultContent::Text(
                                infinity_provider_protocol::message::Text {
                                    text: "echo: hi".to_owned(),
                                },
                            )],
                        },
                        display_segments: None,
                    },
                    "res-1".to_owned(),
                )
                .await
                .expect("fold tool result");

                // Round 2: capture the replayed history, then finish.
                let handle = run_round(hm.clone(), tool_defs, tool_registry, provider);
                let req2 = ctrl.next_request().await;
                ctrl.send_text("done");
                ctrl.finish();
                handle.await.expect("await task handle");

                let history = hm.history.borrow().clone();
                (history, req2.chat_history.into_iter().collect())
            })
            .await
    }

    fn history_has_reasoning(
        history: &[InfinityMessage],
        expected: &infinity_provider_protocol::message::Reasoning,
    ) -> bool {
        history.iter().any(|m| {
            matches!(
                m,
                InfinityMessage::Assistant {
                    content: AssistantContent::Reasoning(r),
                    ..
                } if r == expected
            )
        })
    }

    fn chat_history_has_reasoning(
        chat_history: &[Message],
        expected: &infinity_provider_protocol::message::Reasoning,
    ) -> bool {
        chat_history.iter().any(|m| {
            matches!(m, Message::Assistant { content }
                if content.iter().any(|c| matches!(c, AssistantContent::Reasoning(r) if r == expected)))
        })
    }

    #[tokio::test(flavor = "current_thread")]
    async fn encrypted_reasoning_before_tool_call_is_kept_and_replayed() {
        // OpenAI-style models return reasoning as an opaque
        // encrypted blob with no signed text. It must be committed and sent
        // back on the next request.
        let reasoning = infinity_provider_protocol::message::Reasoning {
            id: Some("rs-1".to_owned()),
            content: vec![
                infinity_provider_protocol::message::ReasoningContent::Encrypted(
                    "opaque-blob".to_owned(),
                ),
            ],
        };
        let (history, chat_history) = run_reasoning_before_tool_call(reasoning.clone()).await;
        assert!(
            history_has_reasoning(&history, &reasoning),
            "encrypted reasoning must be committed to history, got: {history:?}"
        );
        assert!(
            chat_history_has_reasoning(&chat_history, &reasoning),
            "encrypted reasoning must be replayed in the next request, got: {chat_history:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn redacted_reasoning_before_tool_call_is_kept_and_replayed() {
        // Anthropic `redacted_thinking` carries no signed text either.
        let reasoning = infinity_provider_protocol::message::Reasoning {
            id: None,
            content: vec![
                infinity_provider_protocol::message::ReasoningContent::Redacted {
                    data: "redacted-payload".to_owned(),
                },
            ],
        };
        let (history, chat_history) = run_reasoning_before_tool_call(reasoning.clone()).await;
        assert!(
            history_has_reasoning(&history, &reasoning),
            "redacted reasoning must be committed to history, got: {history:?}"
        );
        assert!(
            chat_history_has_reasoning(&chat_history, &reasoning),
            "redacted reasoning must be replayed in the next request, got: {chat_history:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn unsigned_text_reasoning_before_tool_call_is_skipped() {
        // Unsigned text cannot be verified by the provider on replay, so it is
        // still dropped.
        let reasoning =
            infinity_provider_protocol::message::Reasoning::new_with_signature("unsigned", None);
        let (history, chat_history) = run_reasoning_before_tool_call(reasoning).await;
        assert!(
            !history.iter().any(|m| matches!(
                m,
                InfinityMessage::Assistant {
                    content: AssistantContent::Reasoning(_),
                    ..
                }
            )),
            "unsigned reasoning must not be committed, got: {history:?}"
        );
        assert!(
            !chat_history
                .iter()
                .any(|m| matches!(m, Message::Assistant { content }
                if content.iter().any(|c| matches!(c, AssistantContent::Reasoning(_))))),
            "unsigned reasoning must not be replayed, got: {chat_history:?}"
        );
        // The tool round itself still completed normally.
        assert!(history.iter().any(|m| matches!(
            m,
            InfinityMessage::ToolCall { call, .. } if call.id == "tc-1"
        )));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn broken_stream_discards_partial_turn_before_retry() {
        // End-to-end guard for the original bug: the model streams visible text,
        // then the stream breaks. The retry must rebuild the request from clean
        // committed history — ending on the user message, not the partial
        // assistant text (which Bedrock thinking models reject as "assistant
        // message prefill"). Under the buffering model this holds structurally:
        // the partial turn was never committed, so the discard is implicit.
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (provider, mut ctrl) = mock_provider();
                let convo_store = InMemoryConversationStore::new();
                let hm = make_history(
                    &convo_store,
                    vec![Message::User {
                        content: vec![UserContent::text("do the thing")],
                    }],
                )
                .await;
                let (tool_defs, tool_registry) = no_tools();
                let (_cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();

                let handle = tokio::task::spawn_local(async move {
                    let stream = run_completion(
                        &provider,
                        "mock",
                        false,
                        &hm,
                        &tool_defs,
                        &tool_registry,
                        cancel_rx,
                    );
                    tokio::pin!(stream);
                    let mut texts = Vec::new();
                    let mut got_done = false;
                    while let Some(ev) = stream.next().await {
                        match ev.expect("receive stream event") {
                            CompletionEvent::TextChunk(t) => texts.push(t),
                            CompletionEvent::Action(CompletionAction::Done(_)) => got_done = true,
                            _ => {}
                        }
                    }
                    (texts, got_done)
                });

                // Round 1: stream text, then break the stream without a Final.
                let _req = ctrl.next_request().await;
                ctrl.send_text("I'll take a look");
                tokio::task::yield_now().await;
                tokio::task::yield_now().await;
                ctrl.drop_stream();

                // Round 2: the retry request must end on the user message.
                let req2 = ctrl.next_request().await;
                let last_msg = req2
                    .chat_history
                    .into_iter()
                    .last()
                    .expect("bug: chat history is empty");
                assert!(
                    matches!(last_msg, Message::User { .. }),
                    "retry request must not end on an assistant message, got: {last_msg:?}"
                );

                ctrl.send_text("done");
                ctrl.finish();

                let (texts, got_done) = handle.await.expect("await task handle");
                assert!(got_done, "completion should finish after a clean retry");
                assert_eq!(texts, vec!["I'll take a look", "done"]);
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn async_tool_call_flushes_tool_call_before_turn_ends() {
        // An async tool call ends the turn; its result arrives on a later,
        // separate turn. The assistant tool-call message (and any preceding
        // text) must be committed to history before the turn exits so the
        // caller's sync() persists it and the returning result matches.
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (provider, mut ctrl) = mock_provider();
                let convo_store = InMemoryConversationStore::new();
                let hm = std::rc::Rc::new(
                    make_history(
                        &convo_store,
                        vec![Message::User {
                            content: vec![UserContent::text("use the tool")],
                        }],
                    )
                    .await,
                );

                struct AsyncTool;
                #[async_trait]
                impl Tool<StubSender> for AsyncTool {
                    fn name(&self) -> &str {
                        "do_async"
                    }
                    fn description(&self) -> &str {
                        "async"
                    }
                    fn parameters(&self) -> serde_json::Value {
                        serde_json::json!({"type": "object"})
                    }
                    async fn execute(
                        &self,
                        _: serde_json::Value,
                        _: ToolCallId,
                        _: Option<ProviderCallId>,
                        _: &ToolContext<StubSender>,
                    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
                        Ok(())
                    }
                }
                static ASYNC_TOOL: AsyncTool = AsyncTool;

                let tool_defs = vec![ToolDefinition {
                    name: "do_async".into(),
                    description: "async".into(),
                    parameters: serde_json::json!({"type": "object"}),
                }];
                let mut tool_registry: HashMap<String, &dyn Tool<StubSender>> = HashMap::new();
                tool_registry.insert("do_async".into(), &ASYNC_TOOL);
                let (_cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();

                let hm_task = hm.clone();
                let handle = tokio::task::spawn_local(async move {
                    let stream = run_completion(
                        &provider,
                        "mock",
                        false,
                        &hm_task,
                        &tool_defs,
                        &tool_registry,
                        cancel_rx,
                    );
                    tokio::pin!(stream);
                    let mut got_action = false;
                    while let Some(ev) = stream.next().await {
                        if let CompletionEvent::Action(CompletionAction::ExecuteToolCall {
                            ..
                        }) = ev.expect("receive stream event")
                        {
                            got_action = true;
                        }
                    }
                    got_action
                });

                let _req = ctrl.next_request().await;
                ctrl.send_text("let me check");
                ctrl.send_tool_call("tc-1", "do_async", serde_json::json!({}));
                ctrl.finish();

                let got_action = handle.await.expect("await task handle");
                assert!(got_action, "async tool call should yield ExecuteToolCall");

                // The text and the tool call are committed to history (and
                // pending_items), so a subsequent tool-result turn will match.
                let history = hm.history.borrow();
                assert!(matches!(
                    history.last(),
                    Some(InfinityMessage::ToolCall { .. })
                ));
                assert!(
                    history
                        .iter()
                        .any(|m| matches!(m, InfinityMessage::Assistant { .. })),
                    "preceding assistant text should be committed too"
                );
                assert!(
                    hm.turn_buffer.borrow().is_empty(),
                    "buffer must be flushed when the turn ends"
                );
            })
            .await;
    }

    // ── Tool dispatch failure fallbacks (ported from the removed
    //    batch_processor, regression coverage for #88) ──

    /// An `InputSender` that hands sent messages to the test.
    #[derive(Clone)]
    struct CapturingSender(tokio::sync::mpsc::UnboundedSender<InputMessage>);

    #[async_trait]
    impl InputSender for CapturingSender {
        type Error = std::io::Error;
        async fn send_to_input_queue(
            &self,
            message: InputMessage,
            _dedup_id: &str,
        ) -> Result<(), std::io::Error> {
            self.0.send(message).expect("testing");
            Ok(())
        }
    }

    #[derive(Clone)]
    struct StubHttp;

    #[async_trait]
    impl rap_client::http::HttpClient for StubHttp {
        type Error = std::io::Error;
        async fn post(&self, _: &str, _: &str) -> Result<u16, std::io::Error> {
            Ok(200)
        }
        async fn get(&self, _: &str) -> Result<(u16, Vec<u8>), std::io::Error> {
            Ok((200, Vec::new()))
        }
    }

    /// A tool whose dispatch always fails.
    struct FailingTool;

    #[async_trait]
    impl Tool<CapturingSender> for FailingTool {
        fn name(&self) -> &str {
            "failing_tool"
        }
        fn description(&self) -> &str {
            "always fails"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type":"object","properties":{}})
        }
        async fn execute(
            &self,
            _: serde_json::Value,
            _: ToolCallId,
            _: Option<ProviderCallId>,
            _: &ToolContext<CapturingSender>,
        ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            Err("stub".into())
        }
    }

    fn capturing_ctx(
        group_id: &str,
        thread_stack: Vec<ThreadId>,
    ) -> (
        ToolContext<CapturingSender>,
        tokio::sync::mpsc::UnboundedReceiver<InputMessage>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        (
            ToolContext {
                message_sender: CapturingSender(tx),
                group_id: group_id.into(),
                callback_url: String::new(),
                user_id: None,
                thread_stack,
                safe_spawn_point: None,
                system_prompt: "test system prompt".to_owned(),
            },
            rx,
        )
    }

    /// Extract the single text tool-result the context's sender captured.
    fn captured_tool_result(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<InputMessage>,
    ) -> (String, Option<String>, String) {
        let message = rx.try_recv().expect("a tool result should be enqueued");
        let InputMessageContent::User(UserContent::ToolResult(result)) = message.content else {
            panic!("expected a tool result");
        };
        let Some(ToolResultContent::Text(text)) = result.content.first() else {
            panic!("expected text content");
        };
        (result.id.clone(), result.call_id.clone(), text.text.clone())
    }

    /// A tool's own argument validation failure comes back to the agent as an
    /// error tool result (not a propagated error).
    #[tokio::test]
    async fn close_thread_missing_id_enqueues_error_result() {
        let (context, mut rx) = capturing_ctx("child", vec!["root".into(), "child".into()]);
        let tool = crate::tools::thread::CloseThreadTool::<_, StubHttp> {
            conversation_store: InMemoryConversationStore::new(),
            rap_notifier: None,
        };

        tool.execute(
            serde_json::json!({}),
            "tc-close".into(),
            Some("call-close".into()),
            &context,
        )
        .await
        .expect("validation error should be returned as a tool result");

        let (id, call_id, text) = captured_tool_result(&mut rx);
        assert_eq!(id, "tc-close");
        assert_eq!(call_id.as_deref(), Some("call-close"));
        assert_eq!(text, "Error: thread_id is required");
    }

    /// A tool whose dispatch fails still gets a generic error result enqueued
    /// so the agent can recover, and the original error is surfaced.
    #[tokio::test]
    async fn failed_tool_execution_enqueues_fallback_result() {
        let (context, mut rx) = capturing_ctx("t1", vec!["t1".into()]);
        let tool = FailingTool;
        let tools: HashMap<String, &dyn Tool<CapturingSender>> =
            HashMap::from([("failing_tool".into(), &tool as &dyn Tool<CapturingSender>)]);
        let action = CompletionAction::ExecuteToolCall {
            tool_name: "failing_tool".into(),
            tool_args: serde_json::json!({}),
            tool_call_id: "tc-1".into(),
            call_id: Some("call-1".into()),
            display_as: None,
        };

        let error = execute_action_with_error_result(action, &tools, &context)
            .await
            .expect_err("tool execution should fail");
        assert_eq!(error.to_string(), "stub");

        let (id, call_id, text) = captured_tool_result(&mut rx);
        assert_eq!(id, "tc-1");
        assert_eq!(call_id.as_deref(), Some("call-1"));
        assert_eq!(text, "Error: Tool call failed");
    }

    /// A user-choice callback is surfaced out-of-band instead of entering
    /// history.
    #[tokio::test]
    async fn user_choice_input_surfaces_prompt() {
        let store = InMemoryConversationStore::new();
        let hm = make_history(&store, vec![]).await;

        let input = InputMessage {
            content: InputMessageContent::UserChoice(crate::message::UserChoiceRequired {
                content_type: "user_choice_required".to_owned(),
                id: "choice-1".into(),
                call_id: None,
                prompt: "pick one".to_owned(),
                choices: vec!["a".to_owned(), "b".to_owned()],
                default: 0,
                response_url: "https://example.com/choice".to_owned(),
            }),
            group_id: "thread-1".into(),
            metadata: None,
            synthetic: None,
            display_as: None,
            subscription: false,
        };

        let result = prepare_input(input, "msg-1".to_owned(), &hm, &store, &StubSender)
            .await
            .expect("prepare input");

        let PrepareResult::UserChoiceRequired {
            id,
            prompt,
            choices,
            default,
            response_url,
        } = result
        else {
            panic!("expected UserChoiceRequired, got {result:?}");
        };
        assert_eq!(id.as_str(), "choice-1");
        assert_eq!(prompt, "pick one");
        assert_eq!(choices, vec!["a".to_owned(), "b".to_owned()]);
        assert_eq!(default, 0);
        assert_eq!(response_url, "https://example.com/choice");
        assert!(hm.history.into_inner().is_empty());
    }

    // ═══════════════════════════════════════════════════════════════════
    // Context overflow & input-persistence safety
    //
    // Inputs must not be persisted to the conversation store until the
    // model has produced output for them (which proves the context did not
    // overflow). Provider errors carry an `ErrorClass`; core reacts to the
    // classification instead of parsing message strings, and never applies
    // its own timeouts to model requests.
    // ═══════════════════════════════════════════════════════════════════

    use infinity_provider_protocol::{CompletionError, ErrorClass, ModelProvider};

    /// Feed a tool-result input through the same path a step uses.
    async fn add_tool_result_input(
        hm: &HistoryManager<InMemoryConversationStore, InMemoryStateStore>,
        tool_call_id: &str,
        text: &str,
        message_id: &str,
    ) {
        let accepted = hm
            .handle_input(
                InfinityMessage::ToolResult {
                    result: ToolResult {
                        id: tool_call_id.to_owned(),
                        call_id: None,
                        content: vec![ToolResultContent::Text(
                            infinity_provider_protocol::message::Text {
                                text: text.to_owned(),
                            },
                        )],
                    },
                    display_segments: None,
                },
                message_id.to_owned(),
            )
            .await
            .expect("handle tool result input");
        assert!(accepted, "tool result should be accepted");
    }

    /// Run one completion to termination, summarizing the yielded events as
    /// strings (`text:`, `info:`, `error:`, `done`).
    async fn collect_completion_events<P: ModelProvider>(
        provider: &P,
        hm: &HistoryManager<InMemoryConversationStore, InMemoryStateStore>,
        cancel_rx: tokio::sync::oneshot::Receiver<()>,
    ) -> Vec<String> {
        let (tool_defs, tool_registry) = no_tools();
        let stream = run_completion(
            provider,
            "mock",
            false,
            hm,
            &tool_defs,
            &tool_registry,
            cancel_rx,
        );
        tokio::pin!(stream);
        let mut events = Vec::new();
        while let Some(ev) = stream.next().await {
            match ev {
                Ok(CompletionEvent::TextChunk(t)) => events.push(format!("text:{t}")),
                Ok(CompletionEvent::Info(t)) => events.push(format!("info:{t}")),
                Ok(CompletionEvent::Action(CompletionAction::Done(_))) => {
                    events.push("done".to_owned());
                }
                Ok(_) => {}
                Err(e) => events.push(format!("error:{e}")),
            }
        }
        events
    }

    fn overflow_error() -> CompletionError {
        CompletionError::provider(
            ErrorClass::ContextOverflow,
            "input is too long for the model",
        )
    }

    /// An oversized *user input* cannot be shrunk: on a context-overflow
    /// error it must be dropped from the in-memory history and never
    /// persisted, so the thread does not permanently hang on a poison
    /// message.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn oversized_user_input_is_dropped_and_not_persisted() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (provider, mut ctrl) = mock_provider();
                let convo_store = InMemoryConversationStore::new();
                let hm = make_history(&convo_store, vec![]).await;
                add_user_input(&hm, "HUGE INPUT", "msg-huge").await;
                let (_cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();

                let handle = tokio::task::spawn_local(async move {
                    let events = collect_completion_events(&provider, &hm, cancel_rx).await;
                    (hm, events)
                });

                let _req = ctrl.next_request().await;
                ctrl.send_error(overflow_error());
                ctrl.drop_stream();

                let (hm, events) = handle.await.expect("join completion task");
                assert!(
                    events.iter().any(|e| e.starts_with("error:")),
                    "the overflow must surface as a terminal error, got {events:?}"
                );
                // The poison input is gone from the in-memory history...
                assert!(
                    !format!("{:?}", hm.history.borrow()).contains("HUGE INPUT"),
                    "oversized input must be dropped from in-memory history"
                );
                // ...and the commit that ends the step persists nothing.
                hm.sync().await.expect("sync");
                assert!(
                    !persisted(&convo_store).contains("HUGE INPUT"),
                    "oversized input must not be persisted"
                );
            })
            .await;
    }

    /// An oversized *tool result* can be shrunk: on a context-overflow
    /// error it is replaced with a fixed placeholder (the tool call must
    /// still be answered) and the completion is retried.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn oversized_tool_result_is_replaced_with_placeholder_and_retried() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (provider, mut ctrl) = mock_provider();
                let convo_store = InMemoryConversationStore::new();
                let hm = make_history(
                    &convo_store,
                    vec![
                        Message::User {
                            content: vec![UserContent::text("run it")],
                        },
                        tool_call_msg("tc-1", "some_tool", serde_json::json!({})),
                    ],
                )
                .await;
                add_tool_result_input(&hm, "tc-1", "HUGE RESULT", "msg-tr").await;
                let (_cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();

                let handle = tokio::task::spawn_local(async move {
                    let events = collect_completion_events(&provider, &hm, cancel_rx).await;
                    (hm, events)
                });

                let _req1 = ctrl.next_request().await;
                ctrl.send_error(overflow_error());
                ctrl.drop_stream();

                // The retry must present the placeholder instead of the
                // oversized result.
                let req2 = tokio::time::timeout(Duration::from_secs(300), ctrl.next_request())
                    .await
                    .expect("core should retry after replacing the oversized tool result");
                let history_debug = format!("{:?}", req2.chat_history);
                assert!(
                    !history_debug.contains("HUGE RESULT"),
                    "retry must not include the oversized tool result"
                );
                assert!(
                    history_debug.contains(TOOL_RESULT_TOO_LARGE_PLACEHOLDER),
                    "retry must include the placeholder tool result"
                );
                ctrl.send_text("recovered");
                ctrl.finish();

                let (hm, events) = handle.await.expect("join completion task");
                assert!(events.contains(&"done".to_owned()), "events: {events:?}");
                hm.sync().await.expect("sync");
                let stored = persisted(&convo_store);
                assert!(
                    stored.contains(TOOL_RESULT_TOO_LARGE_PLACEHOLDER),
                    "the placeholder result must be persisted"
                );
                assert!(
                    !stored.contains("HUGE RESULT"),
                    "the oversized result must not be persisted"
                );
            })
            .await;
    }

    /// An oversized *subscription event* is also replaced with the
    /// placeholder (its body is a tool result) rather than dropped: the
    /// agent should still learn that an event arrived.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn oversized_subscription_event_is_replaced_with_placeholder_and_retried() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (provider, mut ctrl) = mock_provider();
                let convo_store = InMemoryConversationStore::new();
                let hm = make_history(
                    &convo_store,
                    vec![Message::User {
                        content: vec![UserContent::text("subscribe to things")],
                    }],
                )
                .await;
                let accepted = hm
                    .handle_input(
                        InfinityMessage::SubscriptionEvent {
                            result: Box::new(ToolResult {
                                id: "evt-1".to_owned(),
                                call_id: None,
                                content: vec![ToolResultContent::Text(
                                    infinity_provider_protocol::message::Text {
                                        text: "HUGE EVENT BODY".to_owned(),
                                    },
                                )],
                            }),
                            tool_call_id: "sub-1".into(),
                            child_thread_id: None,
                            invocation: Some(Box::new(ToolCall::new(
                                "evt-1",
                                "receive_event__injected",
                                serde_json::json!({}),
                            ))),
                        },
                        "msg-evt".to_owned(),
                    )
                    .await
                    .expect("handle subscription event");
                assert!(accepted);
                let (_cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();

                let handle = tokio::task::spawn_local(async move {
                    let events = collect_completion_events(&provider, &hm, cancel_rx).await;
                    (hm, events)
                });

                let _req1 = ctrl.next_request().await;
                ctrl.send_error(overflow_error());
                ctrl.drop_stream();

                let req2 = tokio::time::timeout(Duration::from_secs(300), ctrl.next_request())
                    .await
                    .expect("core should retry after replacing the oversized event body");
                let history_debug = format!("{:?}", req2.chat_history);
                assert!(
                    !history_debug.contains("HUGE EVENT BODY"),
                    "retry must not include the oversized event body"
                );
                assert!(
                    history_debug.contains(TOOL_RESULT_TOO_LARGE_PLACEHOLDER),
                    "retry must include the placeholder event body"
                );
                ctrl.send_text("noted");
                ctrl.finish();

                let (hm, events) = handle.await.expect("join completion task");
                assert!(events.contains(&"done".to_owned()), "events: {events:?}");
                hm.sync().await.expect("sync");
                let stored = persisted(&convo_store);
                assert!(
                    stored.contains(TOOL_RESULT_TOO_LARGE_PLACEHOLDER)
                        && !stored.contains("HUGE EVENT BODY"),
                    "the placeholder event must be persisted, not the oversized body; store: {stored}"
                );
            })
            .await;
    }

    /// If the unvalidated inputs include *user text* alongside a tool
    /// result, an overflow must not trigger a retry: the culprit is
    /// ambiguous and the user's words have to be dropped, so the tool
    /// result is settled with the same "interrupted by user" text a user
    /// interruption would inject (a "too large" note could mislead the
    /// model into re-running the tool) and the round stops so the user can
    /// re-send.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn overflow_with_pending_tool_result_and_user_input_does_not_retry() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (provider, mut ctrl) = mock_provider();
                let convo_store = InMemoryConversationStore::new();
                let hm = make_history(
                    &convo_store,
                    vec![
                        Message::User {
                            content: vec![UserContent::text("run it")],
                        },
                        tool_call_msg("tc-1", "some_tool", serde_json::json!({})),
                    ],
                )
                .await;
                // The tool result arrives first, then a huge user input
                // interrupts before the model produced any output.
                add_tool_result_input(&hm, "tc-1", "normal tool result", "msg-tr").await;
                add_user_input(&hm, "HUGE USER INPUT", "msg-huge").await;
                let (_cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();

                let handle = tokio::task::spawn_local(async move {
                    let events = collect_completion_events(&provider, &hm, cancel_rx).await;
                    (hm, events)
                });

                let _req1 = ctrl.next_request().await;
                ctrl.send_error(overflow_error());
                ctrl.drop_stream();

                // Time-boxed so a wrong retry attempt fails fast instead of
                // hanging the test (the consumer would wait forever on the
                // retry round's mock stream).
                let (hm, events) = tokio::time::timeout(Duration::from_secs(600), handle)
                    .await
                    .expect("the round must stop, not retry")
                    .expect("join completion task");
                assert!(
                    events.iter().any(|e| e.starts_with("error:")),
                    "the overflow must surface as a terminal error, got {events:?}"
                );
                assert!(
                    ctrl.try_next_request().is_none(),
                    "dropping user input must stop the round, not retry it"
                );

                let history = format!("{:?}", hm.history.borrow());
                // The user text was dropped...
                assert!(
                    !history.contains("HUGE USER INPUT"),
                    "oversized user input must be dropped; history: {history}"
                );
                // ...and the tool call stays answered — settled as
                // interrupted, not "too large" (the culprit is ambiguous).
                assert!(
                    history.contains(TOOL_CALL_INTERRUPTED_TEXT),
                    "the tool result must be settled as interrupted; history: {history}"
                );
                assert!(
                    !history.contains(TOOL_RESULT_TOO_LARGE_PLACEHOLDER),
                    "ambiguous overflows must not blame the tool result; history: {history}"
                );
                assert!(!history.contains("normal tool result"));

                // Nothing from this round persists (the settled result is
                // still unvalidated).
                hm.sync().await.expect("sync");
                let stored = persisted(&convo_store);
                assert!(
                    !stored.contains("HUGE USER INPUT")
                        && !stored.contains("normal tool result")
                        && !stored.contains(TOOL_CALL_INTERRUPTED_TEXT),
                    "nothing unvalidated may persist; store: {stored}"
                );
            })
            .await;
    }

    /// If the *placeholder* tool result still overflows, give up: surface a
    /// terminal error and persist nothing. Only user input is ever dropped,
    /// so the tool call stays answered in memory — re-settled as
    /// "interrupted by user", since the round is over and the next thing
    /// the model sees will be a fresh user message (a "too large" note
    /// could mislead it into re-running the tool). After a process restart
    /// the store ends on the unanswered call and the next input settles it
    /// the same way (see
    /// `rebooted_session_settles_persisted_unanswered_tool_call`).
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn second_overflow_after_placeholder_gives_up_without_persisting_result() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (provider, mut ctrl) = mock_provider();
                let convo_store = InMemoryConversationStore::new();
                let hm = make_history(
                    &convo_store,
                    vec![
                        Message::User {
                            content: vec![UserContent::text("run it")],
                        },
                        tool_call_msg("tc-1", "some_tool", serde_json::json!({})),
                    ],
                )
                .await;
                add_tool_result_input(&hm, "tc-1", "HUGE RESULT", "msg-tr").await;
                let (_cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();

                let handle = tokio::task::spawn_local(async move {
                    let events = collect_completion_events(&provider, &hm, cancel_rx).await;
                    (hm, events)
                });

                let _req1 = ctrl.next_request().await;
                ctrl.send_error(overflow_error());
                ctrl.drop_stream();
                let _req2 = tokio::time::timeout(Duration::from_secs(300), ctrl.next_request())
                    .await
                    .expect("core should retry once with the placeholder result");
                ctrl.send_error(overflow_error());
                ctrl.drop_stream();

                let (hm, events) = handle.await.expect("join completion task");
                assert!(
                    events.iter().any(|e| e.starts_with("error:")),
                    "the second overflow must surface as a terminal error, got {events:?}"
                );
                assert!(
                    ctrl.try_next_request().is_none(),
                    "the placeholder round must not be retried again"
                );
                // The tool call stays answered in memory — re-settled as
                // "interrupted" now that the round is abandoned — but
                // nothing about the result persists.
                let last = format!("{:?}", hm.history.borrow().last());
                assert!(
                    last.contains("tc-1") && last.contains(TOOL_CALL_INTERRUPTED_TEXT),
                    "the call must stay answered as interrupted, got {last}"
                );
                assert!(
                    !last.contains(TOOL_RESULT_TOO_LARGE_PLACEHOLDER),
                    "a 'too large' note would mislead the next round, got {last}"
                );
                hm.sync().await.expect("sync");
                let stored = persisted(&convo_store);
                assert!(!stored.contains("HUGE RESULT"), "stored: {stored}");
                assert!(
                    !stored.contains(TOOL_RESULT_TOO_LARGE_PLACEHOLDER)
                        && !stored.contains(TOOL_CALL_INTERRUPTED_TEXT),
                    "stored: {stored}"
                );

                // A later user input does not need to interrupt anything —
                // the call is already answered in memory.
                add_user_input(&hm, "hello again", "msg-next").await;
                let history = format!("{:?}", hm.history.borrow());
                assert!(history.contains(TOOL_CALL_INTERRUPTED_TEXT));
                assert!(history.contains("hello again"));
            })
            .await;
    }

    /// Interrupting a completion *before the model produced any output*
    /// must not persist the batch's inputs — the model never validated them
    /// (they could be the poison input) — but they stay in memory so the
    /// next round still sends them.
    #[tokio::test(flavor = "current_thread")]
    async fn interrupt_before_model_output_keeps_input_in_memory_unpersisted() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (provider, mut ctrl) = mock_provider();
                let convo_store = InMemoryConversationStore::new();
                let hm = make_history(&convo_store, vec![]).await;
                add_user_input(&hm, "hello there", "msg-1").await;
                let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();

                let handle = tokio::task::spawn_local(async move {
                    let events = collect_completion_events(&provider, &hm, cancel_rx).await;
                    (hm, events)
                });

                // Request is in flight; no output yet. Interrupt.
                let _req = ctrl.next_request().await;
                cancel_tx.send(()).expect("send cancel");

                let (hm, _events) = handle.await.expect("join completion task");
                // The input survives in memory (the next step resends it)...
                assert!(
                    format!("{:?}", hm.history.borrow()).contains("hello there"),
                    "interrupted input must stay in the in-memory history"
                );
                // ...but must not be persisted: the model never accepted it.
                hm.sync().await.expect("sync");
                assert!(
                    !persisted(&convo_store).contains("hello there"),
                    "input must not be persisted before the model produced output"
                );
            })
            .await;
    }

    /// Interrupting *after* the model produced output persists both the
    /// input and the partial output: streamed output proves the context did
    /// not overflow.
    #[tokio::test(flavor = "current_thread")]
    async fn interrupt_after_model_output_persists_input_and_partial_text() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (provider, mut ctrl) = mock_provider();
                let convo_store = InMemoryConversationStore::new();
                let hm = make_history(&convo_store, vec![]).await;
                add_user_input(&hm, "hello there", "msg-1").await;
                let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();

                let handle = tokio::task::spawn_local(async move {
                    let events = collect_completion_events(&provider, &hm, cancel_rx).await;
                    (hm, events)
                });

                let _req = ctrl.next_request().await;
                ctrl.send_text("partial answer");
                tokio::task::yield_now().await;
                tokio::task::yield_now().await;
                cancel_tx.send(()).expect("send cancel");

                let (hm, events) = handle.await.expect("join completion task");
                assert!(events.contains(&"text:partial answer".to_owned()));
                hm.sync().await.expect("sync");
                let stored = persisted(&convo_store);
                assert!(
                    stored.contains("hello there"),
                    "model output validated the input: it must persist"
                );
                assert!(
                    stored.contains("partial answer"),
                    "the partial output must persist"
                );
            })
            .await;
    }

    /// A throttled error retries after a longer backoff — driven by the
    /// provider's classification, not by message-string matching.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn throttled_error_waits_and_retries() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (provider, mut ctrl) = mock_provider();
                let convo_store = InMemoryConversationStore::new();
                let hm = make_history(&convo_store, vec![]).await;
                add_user_input(&hm, "hi", "msg-1").await;
                let (_cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();

                let handle = tokio::task::spawn_local(async move {
                    collect_completion_events(&provider, &hm, cancel_rx).await
                });

                let started = tokio::time::Instant::now();
                let _req1 = ctrl.next_request().await;
                ctrl.send_error(CompletionError::provider(
                    ErrorClass::Throttled,
                    "simulated throttle",
                ));
                ctrl.drop_stream();

                let _req2 = tokio::time::timeout(Duration::from_secs(600), ctrl.next_request())
                    .await
                    .expect("core should retry after a throttled error");
                assert!(
                    started.elapsed() >= Duration::from_secs(10),
                    "throttled retries should back off"
                );
                ctrl.send_text("ok");
                ctrl.finish();

                let events = handle.await.expect("join completion task");
                assert!(events.contains(&"done".to_owned()), "events: {events:?}");
            })
            .await;
    }

    /// A transient error retries quickly — again from the classification,
    /// regardless of the message text.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn transient_error_discards_turn_and_retries() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (provider, mut ctrl) = mock_provider();
                let convo_store = InMemoryConversationStore::new();
                let hm = make_history(&convo_store, vec![]).await;
                add_user_input(&hm, "hi", "msg-1").await;
                let (_cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();

                let handle = tokio::task::spawn_local(async move {
                    collect_completion_events(&provider, &hm, cancel_rx).await
                });

                let _req1 = ctrl.next_request().await;
                ctrl.send_error(CompletionError::provider(
                    ErrorClass::Transient,
                    "connection reset by peer",
                ));
                ctrl.drop_stream();

                let _req2 = tokio::time::timeout(Duration::from_secs(600), ctrl.next_request())
                    .await
                    .expect("core should retry after a transient error");
                ctrl.send_text("ok");
                ctrl.finish();

                let events = handle.await.expect("join completion task");
                assert!(events.contains(&"done".to_owned()), "events: {events:?}");
            })
            .await;
    }

    /// A fatal error terminates immediately: no retry request is made.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn fatal_error_gives_up_immediately() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (provider, mut ctrl) = mock_provider();
                let convo_store = InMemoryConversationStore::new();
                let hm = make_history(&convo_store, vec![]).await;
                add_user_input(&hm, "hi", "msg-1").await;
                let (_cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();

                let handle = tokio::task::spawn_local(async move {
                    collect_completion_events(&provider, &hm, cancel_rx).await
                });

                let _req1 = ctrl.next_request().await;
                ctrl.send_error(CompletionError::provider(
                    ErrorClass::Fatal,
                    "the model does not exist",
                ));
                ctrl.drop_stream();

                let events = handle.await.expect("join completion task");
                assert!(
                    events.iter().any(|e| e.starts_with("error:")),
                    "fatal errors must surface, got {events:?}"
                );
                assert!(
                    ctrl.try_next_request().is_none(),
                    "fatal errors must not be retried"
                );
            })
            .await;
    }

    // ── HistoryManager three-phase pending safeguards ──
}
