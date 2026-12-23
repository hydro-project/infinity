pub mod cancel_subscription;
pub mod config;
pub mod rap_tool;
pub mod sleep;
pub mod thread;

use crate::message::{InputMessage, InputMessageContent};
use crate::traits::InputSender;
use async_trait::async_trait;
use infinity_provider_protocol::message::Text;
use infinity_provider_protocol::message::{ToolResult, ToolResultContent, UserContent};

pub(crate) type ToolError = Box<dyn std::error::Error + Send + Sync>;

/// Enqueue an error as the result of a tool call so the agent can recover.
pub(crate) async fn send_tool_error<M: InputSender>(
    context: &ToolContext<M>,
    id: &rap_protocol::ToolCallId<str>,
    call_id: Option<rap_protocol::ProviderCallId>,
    error: impl Into<String>,
) -> Result<(), ToolError>
where
    M::Error: 'static,
{
    send_tool_result_text(context, id, call_id, format!("Error: {}", error.into())).await
}

/// Enqueue `text` as the result of a tool call, keyed for dedup by the call
/// id: a redelivered or re-executed call yields the same result exactly once.
pub(crate) async fn send_tool_result_text<M: InputSender>(
    context: &ToolContext<M>,
    id: &rap_protocol::ToolCallId<str>,
    call_id: Option<rap_protocol::ProviderCallId>,
    text: String,
) -> Result<(), ToolError>
where
    M::Error: 'static,
{
    let message = InputMessage {
        content: InputMessageContent::User(UserContent::ToolResult(ToolResult {
            id: id.as_str().to_owned(),
            call_id: call_id.map(|c| c.into_inner()),
            content: vec![ToolResultContent::Text(Text { text })],
        })),
        group_id: context.group_id.clone(),
        metadata: None,
        synthetic: None,
        display_as: None,
        subscription: false,
    };

    context
        .message_sender
        .send_to_input_queue(message, id.as_str())
        .await
        .map_err(|error| Box::new(error) as ToolError)
}

/// Context passed to tool implementations — generic over platform backends.
#[derive(Clone)]
pub struct ToolContext<M: InputSender> {
    pub message_sender: M,
    pub group_id: rap_protocol::ThreadId,
    pub callback_url: String,
    pub user_id: Option<String>,
    /// Full thread stack: [root, ..ancestors, current_thread].
    pub thread_stack: Vec<rap_protocol::ThreadId>,
    /// The current thread's safe spawn point at the moment the tool call is
    /// dispatched: the absolute store order cutting right *before* the call
    /// being executed (see
    /// [`HistoryManager::safe_spawn_point`](crate::event_processor::HistoryManager::safe_spawn_point)).
    /// `spawn_thread` uses it to exclude its own call from the child's
    /// inherited history (the child gets a duplicated copy in its own store
    /// instead, so the call survives parent-side compaction). Set for every
    /// dispatch by the step pipeline; `None` in contexts built elsewhere.
    pub safe_spawn_point: Option<usize>,
    /// The calling thread's frozen system prompt. `spawn_thread` seeds it
    /// into fresh-context children, whose views exclude the parent's record
    /// of it.
    pub system_prompt: String,
}

#[async_trait]
pub trait Tool<M: InputSender>: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn parameters(&self) -> serde_json::Value;
    /// Dispatch a call. The result is not returned: it is delivered later as
    /// a tool-result [`InputMessage`] on the input queue (see
    /// [`ToolContext::message_sender`]), which is also how tools that
    /// complete immediately report back — there is a single durable path for
    /// every tool result.
    async fn execute(
        &self,
        args: serde_json::Value,
        id: rap_protocol::ToolCallId,
        call_id: Option<rap_protocol::ProviderCallId>,
        context: &ToolContext<M>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>;

    /// Whether a pending call to this tool must not be interrupted: while
    /// the thread's last history entry is an unanswered call to an
    /// uninterruptible tool, *every* other input — user text, events, child
    /// reports — is held back until the call's result arrives, and is then
    /// processed after it. Use this for tools whose result is produced
    /// locally and promptly, where an interruption would misrepresent what
    /// happened: `spawn_thread` spawned a child whether or not the user typed
    /// in the meantime, and the parent must learn its id.
    ///
    /// The guarantee holds while the dispatch is live in the current
    /// process. A call found pending when a thread is (re)loaded is treated
    /// as an ordinary active call, since its result may have been lost with
    /// the previous process and nothing replays inputs yet; a durable input
    /// journal will extend the guarantee across restarts.
    ///
    /// Uninterruptible does not mean cancelled-safe: the runtime makes no
    /// attempt to undo the call. Implementations should be idempotent per
    /// tool call id where possible.
    fn is_uninterruptible(&self) -> bool {
        false
    }

    /// Whether a dispatched call to this tool represents *waiting* rather
    /// than in-flight work (e.g. the sleep tools). While a thread's last
    /// history entry is an unanswered call to a non-passive tool, deferrable
    /// synthetic events are held back so they don't interrupt the running
    /// call; calls to passive tools may be interrupted freely.
    fn is_passive(&self) -> bool {
        false
    }

    /// Optional Rhai script for pretty-printing this tool call.
    fn display_script(&self) -> Option<&str> {
        None
    }
}

/// Evaluate a Rhai display script with tool arguments as scope variables.
/// Returns `Some(pretty_string)` on success, `None` if script is absent or fails.
pub fn eval_display_script(script: Option<&str>, args: &serde_json::Value) -> Option<String> {
    let script = script?;
    let engine = rhai::Engine::new();
    let mut scope = rhai::Scope::new();
    let mut map = rhai::Map::new();
    if let Some(obj) = args.as_object() {
        for (k, v) in obj {
            let val: rhai::Dynamic = match v {
                serde_json::Value::String(s) => s.clone().into(),
                serde_json::Value::Bool(b) => (*b).into(),
                serde_json::Value::Number(n) => {
                    if let Some(i) = n.as_i64() {
                        i.into()
                    } else if let Some(f) = n.as_f64() {
                        f.into()
                    } else {
                        continue;
                    }
                }
                other => other.to_string().into(),
            };
            map.insert(k.as_str().into(), val);
        }
    }
    scope.push("args", map);
    engine.eval_with_scope::<String>(&mut scope, script).ok()
}
