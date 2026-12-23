use infinity_provider_protocol::message::{
    AssistantContent, Message, Text, ToolCall, ToolResult, ToolResultContent, UserContent,
};
use rap_protocol::{ChoiceId, ProviderCallId, ThreadId, ToolCallId};
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(untagged)]
pub enum InputMessageContent {
    OAuth(OAuthRequired),
    UserChoice(UserChoiceRequired),
    User(UserContent),
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct OAuthRequired {
    #[serde(rename = "type")]
    pub content_type: String,
    pub id: ToolCallId,
    pub call_id: Option<ProviderCallId>,
    pub auth_url: String,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct UserChoiceRequired {
    #[serde(rename = "type")]
    pub content_type: String,
    pub id: ChoiceId,
    pub call_id: Option<ProviderCallId>,
    pub prompt: String,
    pub choices: Vec<String>,
    pub default: usize,
    pub response_url: String,
}

/// Distinguishes subscription events (which spawn a subthread) from thread reports
/// (which inject directly into the target thread).
/// A plain string deserializes as SubscriptionEvent for backward compatibility.
#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(untagged)]
pub enum SyntheticKind {
    Tagged(TaggedSyntheticKind),
    /// Backward compat: a bare string is treated as a subscription event
    SubscriptionEvent(ToolCallId),
}

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(tag = "type")]
pub enum TaggedSyntheticKind {
    #[serde(rename = "subscription_event")]
    SubscriptionEvent {
        tool_call_id: ToolCallId,
        #[serde(default)]
        associative: bool,
        /// When true, this is the final event — the runtime removes the
        /// subscription from active tracking.
        #[serde(default)]
        r#final: bool,
    },
    #[serde(rename = "thread_report")]
    ThreadReport {
        tool_call_id: ToolCallId,
        child_thread_id: ThreadId,
        /// Sent by `close_thread`: the content is the child's raw final
        /// report (or empty), which the parent interprets — applying it as
        /// a compaction for a compaction thread, otherwise wording it for its
        /// history. `false` for `report_to_parent` reports (and close reports
        /// queued before this flag existed), which arrive already worded.
        #[serde(default)]
        closed: bool,
    },
    #[serde(rename = "parent_message")]
    ParentMessage { tool_call_id: ToolCallId },
    #[serde(rename = "compaction")]
    Compaction,
    /// Interrupt marker: folded into history as [`InfinityMessage::Interrupt`]
    /// at the point the thread's in-flight work was interrupted.
    #[serde(rename = "interrupt")]
    Interrupt,
    /// Stop the thread and its whole subtree: the user's "stop the agent".
    ///
    /// For the receiving thread it is an [`Interrupt`](Self::Interrupt)
    /// that also discards everything the thread had queued — a streaming
    /// completion is cancelled (its partial turn is kept), a pending tool
    /// call is settled as interrupted, and pending or deferred events are
    /// dropped — so the thread goes idle instead of starting another round.
    /// The thread then forwards the same message to each of its open child
    /// threads, which stop the same way. Only later user text resumes a
    /// stopped thread.
    #[serde(rename = "interrupt_recursively")]
    InterruptRecursively,
}

impl SyntheticKind {
    pub fn tool_call_id(&self) -> &ToolCallId<str> {
        match self {
            SyntheticKind::Tagged(TaggedSyntheticKind::SubscriptionEvent {
                tool_call_id, ..
            }) => tool_call_id,
            SyntheticKind::Tagged(TaggedSyntheticKind::ThreadReport { tool_call_id, .. }) => {
                tool_call_id
            }
            SyntheticKind::Tagged(TaggedSyntheticKind::ParentMessage { tool_call_id }) => {
                tool_call_id
            }
            SyntheticKind::Tagged(TaggedSyntheticKind::Compaction) => ToolCallId::from_ref(""),
            SyntheticKind::Tagged(
                TaggedSyntheticKind::Interrupt | TaggedSyntheticKind::InterruptRecursively,
            ) => ToolCallId::from_ref(""),
            SyntheticKind::SubscriptionEvent(id) => id,
        }
    }

    pub fn is_thread_report(&self) -> bool {
        matches!(
            self,
            SyntheticKind::Tagged(TaggedSyntheticKind::ThreadReport { .. })
        )
    }

    pub fn is_parent_message(&self) -> bool {
        matches!(
            self,
            SyntheticKind::Tagged(TaggedSyntheticKind::ParentMessage { .. })
        )
    }

    pub fn is_compaction(&self) -> bool {
        matches!(self, SyntheticKind::Tagged(TaggedSyntheticKind::Compaction))
    }

    /// Whether this is an interrupt marker.
    pub fn is_interrupt(&self) -> bool {
        matches!(self, SyntheticKind::Tagged(TaggedSyntheticKind::Interrupt))
    }

    /// Whether this is a recursive interrupt (see
    /// [`TaggedSyntheticKind::InterruptRecursively`]).
    pub fn is_interrupt_recursively(&self) -> bool {
        matches!(
            self,
            SyntheticKind::Tagged(TaggedSyntheticKind::InterruptRecursively)
        )
    }

    /// Associative subscription events are injected inline into the subscribing
    /// thread's history (like thread reports) rather than spawning a child thread.
    pub fn is_associative(&self) -> bool {
        matches!(
            self,
            SyntheticKind::Tagged(TaggedSyntheticKind::SubscriptionEvent {
                associative: true,
                ..
            })
        )
    }

    /// When true, this is the final subscription event — the runtime should
    /// remove the subscription from active tracking.
    pub fn is_final(&self) -> bool {
        matches!(
            self,
            SyntheticKind::Tagged(TaggedSyntheticKind::SubscriptionEvent { r#final: true, .. })
        )
    }
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct InputMessage {
    pub content: InputMessageContent,
    pub group_id: ThreadId,
    #[serde(default)]
    pub metadata: Option<serde_json::Value>,
    #[serde(default)]
    pub synthetic: Option<SyntheticKind>,
    /// Optional structured display segments for the CLI/UI. When present,
    /// the UI shows these instead of the full tool result text. The model
    /// still sees the full text.
    #[serde(default)]
    pub display_as: Option<Vec<rap_protocol::DisplaySegment>>,
    /// When true, indicates this tool result started a subscription — the
    /// runtime should track the tool call ID as an active subscription so
    /// the agent can later cancel it via `cancel_subscription`.
    #[serde(default)]
    pub subscription: bool,
}

impl InputMessage {
    /// A plain (non-synthetic) user text message addressed to `thread_id`.
    pub fn user_text(thread_id: impl Into<ThreadId>, text: impl Into<String>) -> Self {
        Self {
            content: InputMessageContent::User(UserContent::text(text.into())),
            group_id: thread_id.into(),
            metadata: None,
            synthetic: None,
            display_as: None,
            subscription: false,
        }
    }

    /// An interrupt marker addressed to `thread_id`; the content is unused.
    pub fn interrupt(thread_id: impl Into<ThreadId>) -> Self {
        Self {
            content: InputMessageContent::User(UserContent::text(String::new())),
            group_id: thread_id.into(),
            metadata: None,
            synthetic: Some(SyntheticKind::Tagged(TaggedSyntheticKind::Interrupt)),
            display_as: None,
            subscription: false,
        }
    }

    /// A recursive interrupt addressed to `thread_id` (see
    /// [`TaggedSyntheticKind::InterruptRecursively`]); the content is unused.
    pub fn interrupt_recursively(thread_id: impl Into<ThreadId>) -> Self {
        Self {
            content: InputMessageContent::User(UserContent::text(String::new())),
            group_id: thread_id.into(),
            metadata: None,
            synthetic: Some(SyntheticKind::Tagged(
                TaggedSyntheticKind::InterruptRecursively,
            )),
            display_as: None,
            subscription: false,
        }
    }

    /// Whether this is a recursive interrupt (see
    /// [`TaggedSyntheticKind::InterruptRecursively`]).
    pub fn is_interrupt_recursively(&self) -> bool {
        self.synthetic
            .as_ref()
            .is_some_and(SyntheticKind::is_interrupt_recursively)
    }
}

/// Wraps message content with optional display metadata that survives
/// serialization. On replay the display metadata is used directly instead of
/// being reconstructed or stored as sidecar data.
///
/// Each variant stores the type-specific content struct directly rather than
/// a full [`Message`]. Use [`into_messages`](Self::into_messages) to
/// reconstruct the `Message`s for LLM calls.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum InfinityMessage {
    /// Plain user text message.
    #[serde(rename = "user")]
    User { content: UserContent },
    /// Assistant text or reasoning message.
    #[serde(rename = "assistant")]
    Assistant {
        content: AssistantContent,
        /// For reasoning: the [`ContextWatermark`] it was generated under; it
        /// is only replayed under the same watermark (see
        /// [`retain_bound_reasoning`]). `None` for text, and for reasoning
        /// persisted before watermarks existed (never replayed).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context_watermark: Option<ContextWatermark>,
    },
    /// Assistant tool call with optional pretty-printed display string.
    #[serde(rename = "tool_call")]
    ToolCall {
        call: ToolCall,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display_as: Option<String>,
    },
    /// User tool result with optional display segments for the UI.
    #[serde(rename = "tool_result")]
    ToolResult {
        result: ToolResult,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display_segments: Option<Vec<rap_protocol::DisplaySegment>>,
    },
    /// Synthetic subscription event injected into history. The display name is
    /// recomputed on replay from the original tool call in history.
    ///
    /// The payloads are boxed to keep this rare variant from inflating the
    /// size of every `InfinityMessage` (histories store many of these enums
    /// inline). `Box` is transparent to serde, so the wire format is
    /// unchanged.
    #[serde(rename = "subscription_event")]
    SubscriptionEvent {
        result: Box<ToolResult>,
        /// The tool_call_id of the original subscription tool call.
        tool_call_id: ToolCallId,
        /// Set when this is a thread report (used to build the display name).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        child_thread_id: Option<ThreadId>,
        /// The synthetic `receive_event__injected` tool call. When present,
        /// `into_messages` emits both the tool call and the tool result for
        /// the LLM, but replay only emits the subscription display event.
        /// `None` for backward-compat with old serialized histories.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        invocation: Option<Box<ToolCall>>,
    },
    /// A system prompt. The first one in a view is the top-level system
    /// prompt: recorded the first time a thread with none in its view calls
    /// the model, then reused for every later request (and inherited by
    /// child threads), so the prompt — which reasoning signatures are bound
    /// to — stays frozen even when the configured prompt changes. Its
    /// position is irrelevant.
    ///
    /// Later entries are reserved for mid-conversation system messages,
    /// which would render in place; none are written yet, and they currently
    /// render as nothing.
    #[serde(rename = "system_prompt")]
    SystemPrompt { text: String },
    /// The thread's in-flight work was interrupted here. The model-facing
    /// [`INTERRUPT_TOKEN`] is derived at render time by [`render_history`].
    #[serde(rename = "interrupt")]
    Interrupt,
}

/// Which compaction (if any) heads a thread's history view. Reasoning
/// signatures are bound server-side to the exact conversation prefix they
/// were created with, and compaction replaces that prefix with a summary —
/// possibly an *ancestor's* summary, which changes when the ancestor compacts
/// again. Each reasoning block records the watermark it was generated under
/// and is only replayed while the view still has the same watermark.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextWatermark {
    /// No compaction: the view starts at the start of the thread tree (or of
    /// a fresh-context fork).
    Uncompacted,
    /// The view starts with `thread_id`'s compaction summary covering its
    /// first `up_to` rows.
    Compacted { thread_id: ThreadId, up_to: i64 },
}

/// Drop reasoning not generated under `watermark` (including reasoning
/// persisted without one). Such blocks would be rejected by the provider
/// ("bound to a different conversation"). Dropping them is consistent:
/// every surviving block was generated in a request rendered by this same
/// rule.
pub fn retain_bound_reasoning<'a>(
    history: impl IntoIterator<Item = &'a InfinityMessage>,
    watermark: &'a ContextWatermark,
) -> impl Iterator<Item = &'a InfinityMessage> {
    history.into_iter().filter(move |msg| {
        !matches!(
            msg,
            InfinityMessage::Assistant {
                content: AssistantContent::Reasoning(_),
                context_watermark,
            } if context_watermark.as_ref() != Some(watermark)
        )
    })
}

/// The message identifying the thread tree, rendered at the start of every
/// thread's model history. Thread IDs are deliberately *not* part of the
/// system prompt: every thread in a tree must share one system prompt so the
/// context (and the reasoning signatures bound to it) inherited by child
/// threads stays valid. Children learn their own ID from their spawn message.
pub fn thread_info_message(root_thread_id: &ThreadId<str>) -> Message {
    Message::user(format!(
        "[Thread info] The root thread ID of this conversation is `{root_thread_id}`. Unless a \
         later message tells you that you are inside another thread, you are in the root \
         thread: your current thread ID is `{root_thread_id}`."
    ))
}

/// The token the model sees for an [`InfinityMessage::Interrupt`]. Older
/// versions stored it as a literal prefix of the interrupting user text.
pub const INTERRUPT_TOKEN: &str = "<interrupt>";

/// Text used to settle a tool call as interrupted by the user. Rendered for a
/// call followed by an [`InfinityMessage::Interrupt`] (or, in histories cut
/// short by a crash, directly by user text), and also substituted for a
/// pending tool result during overflow recovery when user input had to be
/// dropped: the next thing the model sees is a fresh user message, and
/// "interrupted by user" describes that situation accurately, whereas a
/// "too large" placeholder could mislead the model into re-running the tool.
pub const TOOL_CALL_INTERRUPTED_TEXT: &str = "Tool call interrupted by user";

/// Text used to settle a tool call that was cut short by an incoming event
/// (a subscription event or a child thread's report), which follows it
/// directly in history.
pub const TOOL_CALL_INTERRUPTED_BY_EVENT_TEXT: &str =
    "Tool call interrupted by an incoming event (see the next message)";

/// Render history into the [`Message`]s sent to the model.
///
/// A tool call that is directly followed by anything other than a tool call
/// or a tool result was interrupted; it is rendered as answered with an
/// "interrupted" result whose text names the cause (the user for an
/// [`InfinityMessage::Interrupt`] or user text, an incoming event for a
/// subscription event). Event interruptions are *inferred* this way rather
/// than recorded: the event itself is the record, and a history that ends on
/// the bare tool call therefore means the thread was cut off mid-flight,
/// not stopped.
///
/// An [`InfinityMessage::Interrupt`] that does not settle a tool call is
/// prefixed onto the user text that follows it (the shape older versions
/// stored), or rendered standalone if none does. Consecutive interrupts
/// collapse into one token.
pub fn render_history<'a>(history: impl IntoIterator<Item = &'a InfinityMessage>) -> Vec<Message> {
    let mut messages = Vec::new();
    let mut interrupted = false;
    let mut prev: Option<&InfinityMessage> = None;
    // System prompt records produce no messages and must not count as
    // interrupting a preceding tool call. (Mid-conversation system messages
    // would be rendered from the non-first entries here.)
    let history = history
        .into_iter()
        .filter(|msg| !matches!(msg, InfinityMessage::SystemPrompt { .. }));
    for msg in history {
        if let Some(InfinityMessage::ToolCall { call, .. }) = prev.replace(msg)
            && !matches!(
                msg,
                InfinityMessage::ToolCall { .. } | InfinityMessage::ToolResult { .. }
            )
        {
            let reason = match msg {
                InfinityMessage::SubscriptionEvent { .. } => TOOL_CALL_INTERRUPTED_BY_EVENT_TEXT,
                _ => TOOL_CALL_INTERRUPTED_TEXT,
            };
            messages.push(Message::User {
                content: vec![UserContent::ToolResult(interrupted_result(call, reason))],
            });
            if matches!(msg, InfinityMessage::Interrupt) {
                // The marker's whole meaning was the settlement above.
                continue;
            }
        }
        match msg {
            InfinityMessage::Interrupt => interrupted = true,
            InfinityMessage::User {
                content: UserContent::Text(text),
            } if interrupted => {
                interrupted = false;
                messages.push(Message::User {
                    content: vec![UserContent::text(format!("{INTERRUPT_TOKEN}{}", text.text))],
                });
            }
            other => {
                if std::mem::take(&mut interrupted) {
                    messages.extend(InfinityMessage::Interrupt.into_messages());
                }
                messages.extend(other.clone().into_messages());
            }
        }
    }
    if interrupted {
        messages.extend(InfinityMessage::Interrupt.into_messages());
    }
    messages
}

/// The result the model sees for an interrupted tool call.
fn interrupted_result(call: &ToolCall, reason: &str) -> ToolResult {
    ToolResult {
        id: call.id.clone(),
        call_id: call.call_id.clone(),
        content: vec![ToolResultContent::Text(Text {
            text: reason.to_owned(),
        })],
    }
}

impl InfinityMessage {
    /// A plain assistant text message.
    pub fn assistant_text(text: impl Into<String>) -> Self {
        Self::Assistant {
            content: AssistantContent::text(text),
            context_watermark: None,
        }
    }

    /// Reconstruct [`Message`]s for LLM calls.
    /// Most variants produce one message; `SubscriptionEvent` with an
    /// `invocation` produces two (tool call + tool result).
    pub fn into_messages(self) -> Vec<Message> {
        match self {
            Self::User { content } => vec![Message::User {
                content: vec![content],
            }],
            Self::Assistant { content, .. } => vec![Message::Assistant {
                content: vec![content],
            }],
            Self::ToolCall { call, .. } => vec![Message::Assistant {
                content: vec![AssistantContent::ToolCall(call)],
            }],
            Self::ToolResult { result, .. } => vec![Message::User {
                content: vec![UserContent::ToolResult(result)],
            }],
            Self::SubscriptionEvent {
                result, invocation, ..
            } => {
                let mut msgs = Vec::new();
                if let Some(call) = invocation {
                    msgs.push(Message::Assistant {
                        content: vec![AssistantContent::ToolCall(*call)],
                    });
                }
                msgs.push(Message::User {
                    content: vec![UserContent::ToolResult(*result)],
                });
                msgs
            }
            Self::SystemPrompt { .. } => vec![],
            Self::Interrupt => vec![Message::User {
                content: vec![UserContent::text(INTERRUPT_TOKEN)],
            }],
        }
    }

    /// The tool result carried by a `ToolResult` or `SubscriptionEvent`
    /// message, if any.
    pub fn tool_result(&self) -> Option<&ToolResult> {
        match self {
            Self::ToolResult { result, .. } => Some(result),
            Self::SubscriptionEvent { result, .. } => Some(result),
            _ => None,
        }
    }

    /// Auto-classify a bare [`Message`] into the appropriate InfinityMessage
    /// variant. Display metadata fields are set to `None`/defaults.
    pub fn from_message(msg: Message) -> Self {
        match msg {
            Message::User { content } => {
                let first = content.into_iter().next().expect("bug: empty content");
                match first {
                    UserContent::ToolResult(result) => Self::ToolResult {
                        result,
                        display_segments: None,
                    },
                    other => Self::User { content: other },
                }
            }
            Message::Assistant { content } => {
                let first = content.into_iter().next().expect("bug: empty content");
                match first {
                    AssistantContent::ToolCall(call) => Self::ToolCall {
                        call,
                        display_as: None,
                    },
                    other => Self::Assistant {
                        content: other,
                        context_watermark: None,
                    },
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(text: &str) -> InfinityMessage {
        InfinityMessage::User {
            content: UserContent::text(text),
        }
    }

    fn rendered(history: impl IntoIterator<Item = InfinityMessage>) -> Vec<Message> {
        history
            .into_iter()
            .flat_map(InfinityMessage::into_messages)
            .collect()
    }

    #[test]
    fn interrupt_without_following_text_renders_standalone() {
        let assistant = InfinityMessage::Assistant {
            content: AssistantContent::text("hi"),
            context_watermark: None,
        };
        assert_eq!(
            render_history(&[user("go"), InfinityMessage::Interrupt]),
            rendered([user("go"), user("<interrupt>")])
        );
        assert_eq!(
            render_history(&[InfinityMessage::Interrupt, assistant.clone()]),
            rendered([user("<interrupt>"), assistant])
        );
    }

    #[test]
    fn interrupt_after_tool_call_renders_as_interrupted_result() {
        let tool_call = ToolCall {
            id: "tc-1".to_owned(),
            call_id: None,
            function: infinity_provider_protocol::message::ToolFunction {
                name: "some_tool".to_owned(),
                arguments: serde_json::json!({}),
            },
        };
        // Older versions stored this synthetic result; it renders unchanged.
        let legacy = InfinityMessage::ToolResult {
            result: interrupted_result(&tool_call, TOOL_CALL_INTERRUPTED_TEXT),
            display_segments: None,
        };
        let call = InfinityMessage::ToolCall {
            call: tool_call,
            display_as: None,
        };
        assert_eq!(
            render_history(&[call.clone(), InfinityMessage::Interrupt, user("hi")]),
            rendered([call.clone(), legacy.clone(), user("hi")])
        );
        assert_eq!(
            render_history(&[call.clone(), legacy.clone(), user("hi")]),
            rendered([call, legacy, user("hi")])
        );
    }

    #[test]
    fn consecutive_interrupts_collapse_into_one_token() {
        assert_eq!(
            render_history(&[
                InfinityMessage::Interrupt,
                InfinityMessage::Interrupt,
                user("again")
            ]),
            rendered([user("<interrupt>again")])
        );
    }

    fn reasoning(sig: &str, watermark: Option<ContextWatermark>) -> InfinityMessage {
        InfinityMessage::Assistant {
            content: AssistantContent::Reasoning(
                infinity_provider_protocol::message::Reasoning::new_with_signature(
                    "thinking",
                    Some(sig.to_owned()),
                ),
            ),
            context_watermark: watermark,
        }
    }

    #[test]
    fn only_reasoning_from_the_current_watermark_is_retained() {
        let current = ContextWatermark::Compacted {
            thread_id: "t1".into(),
            up_to: 7,
        };
        let history = [
            reasoning("legacy", None),
            reasoning("stale", Some(ContextWatermark::Uncompacted)),
            reasoning("bound", Some(current.clone())),
            InfinityMessage::assistant_text("text is always kept"),
        ];
        let kept: Vec<_> = retain_bound_reasoning(&history, &current).collect();
        assert_eq!(kept.len(), 2);
        assert!(matches!(
            kept[0],
            InfinityMessage::Assistant {
                content: AssistantContent::Reasoning(r),
                ..
            } if r.first_signature() == Some("bound")
        ));
    }

    #[test]
    fn assistant_without_watermark_deserializes() {
        // Rows persisted before watermarks existed.
        let msg: InfinityMessage = serde_json::from_str(
            r#"{"kind":"assistant","content":{"id":null,"content":[{"type":"text","content":{"text":"t","signature":"s"}}]}}"#,
        )
        .expect("legacy assistant row must deserialize");
        assert!(matches!(
            msg,
            InfinityMessage::Assistant {
                context_watermark: None,
                ..
            }
        ));
    }

    #[test]
    fn watermark_round_trips() {
        let msg = reasoning(
            "s",
            Some(ContextWatermark::Compacted {
                thread_id: "t1".into(),
                up_to: 3,
            }),
        );
        let json = serde_json::to_string(&msg).expect("serialize");
        assert!(
            json.contains(r#""context_watermark":{"compacted":{"thread_id":"t1","up_to":3}}"#),
            "{json}"
        );
        let back: InfinityMessage = serde_json::from_str(&json).expect("deserialize");
        assert!(matches!(
            back,
            InfinityMessage::Assistant {
                context_watermark: Some(ContextWatermark::Compacted { up_to: 3, .. }),
                ..
            }
        ));
    }
}
