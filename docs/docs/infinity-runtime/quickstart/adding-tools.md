---
sidebar_position: 2
title: Adding Tools
---

# Adding Tools
In this tutorial, you will give your agent a **custom tool**: an implementation of the `Tool<ChannelSender>` trait that runs inside your process. Tool servers that live outside the process connect through [RAP or MCP](./connecting-rap-and-mcp.md) instead.

The tool implementation will use four more crates, so add them to `Cargo.toml`:

```toml
rap-protocol = "0.1"
async-trait = "0.1"
serde_json = "1"
tracing = "0.1"
```

The example tool looks up a build and reports its status. `execute` starts the lookup and returns immediately, so the agent can yield while the work runs; the result will arrive later as a message on the input queue.

```rust
# #[derive(Clone)]
# struct BuildClient;
# impl BuildClient {
#     async fn status(&self, _build_id: &str) -> Result<String, std::io::Error> {
#         Ok("passing".to_owned())
#     }
# }
use async_trait::async_trait;
use infinity_agent_core::ThreadId;
use infinity_agent_core::message::{InputMessage, InputMessageContent};
use infinity_agent_core::system::local::ChannelSender;
use infinity_agent_core::tools::{Tool, ToolContext};
use infinity_agent_core::traits::InputSender;
use infinity_provider_protocol::message::{Text, ToolResult, ToolResultContent, UserContent};
use rap_protocol::{ProviderCallId, ToolCallId};
use serde_json::json;

struct GetBuildStatus {
    builds: BuildClient,
}

#[async_trait]
impl Tool<ChannelSender> for GetBuildStatus {
    fn name(&self) -> &str {
        "get_build_status"
    }

    fn description(&self) -> &str {
        "Return the current status of a build."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "build_id": {
                    "type": "string",
                    "description": "Build identifier"
                }
            },
            "required": ["build_id"]
        })
    }

    fn display_script(&self) -> Option<&str> {
        Some(r#""Check build " + args.build_id"#)
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        id: ToolCallId,
        call_id: Option<ProviderCallId>,
        context: &ToolContext<ChannelSender>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let Some(build_id) = args.get("build_id").and_then(|value| value.as_str()) else {
            send_result(
                context.message_sender.clone(),
                context.group_id.clone(),
                id,
                call_id,
                "Error: build_id must be a string".to_owned(),
            )
            .await?;
            return Ok(());
        };

        let builds = self.builds.clone();
        let sender = context.message_sender.clone();
        let group_id = context.group_id.clone();
        let build_id = build_id.to_owned();

        tokio::spawn(async move {
            let text = match builds.status(&build_id).await {
                Ok(status) => format!("Build {build_id}: {status}"),
                Err(error) => format!("Error reading build {build_id}: {error}"),
            };

            if let Err(error) = send_result(sender, group_id, id.clone(), call_id, text).await {
                tracing::error!(
                    %error,
                    tool_call_id = %id,
                    "failed to deliver build status",
                );
            }
        });

        Ok(())
    }
}

async fn send_result(
    sender: ChannelSender,
    group_id: ThreadId,
    id: ToolCallId,
    call_id: Option<ProviderCallId>,
    text: String,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let message = InputMessage {
        content: InputMessageContent::User(UserContent::ToolResult(ToolResult {
            id: id.as_str().to_owned(),
            call_id: call_id.map(ProviderCallId::into_inner),
            content: vec![ToolResultContent::Text(Text { text })],
        })),
        group_id,
        metadata: None,
        synthetic: None,
        display_as: None,
        subscription: false,
    };

    sender
        .send_to_input_queue(message, id.as_str())
        .await
        .map_err(Into::into)
}
```

## Implementing the Tool
The methods before `execute` define how the model and clients see the tool. `name` is the identifier the model calls, and it must be unique within the thread's toolset. `description` tells the model when to use the tool, and `parameters` is the JSON Schema for the argument object. `display_script` is an optional [Rhai](https://rhai.rs) expression whose `args` variable contains the tool arguments; clients will render its result (such as `Check build build-42`) instead of raw JSON.

You should validate arguments again in `execute`, because the model can produce values that do not match the schema. Returning a tool result that describes a recoverable input error lets the model correct its call.

The result path must preserve three values from the invocation:

- `ToolResult::id` is the `id` passed to `execute` (a typed `ToolCallId`, stored in the result as a plain string).
- `ToolResult::call_id` preserves the optional provider-scoped `call_id` (`ProviderCallId`).
- `InputMessage::group_id` is `ToolContext::group_id`.

The message is sent through `ToolContext::message_sender`. The final argument to `send_to_input_queue` is the deduplication ID; if you retry delivering this one result, reuse the tool-call ID so the state store will drop the duplicate.

An error returned directly from `execute` becomes a generic failed tool result, so send a descriptive error result when the model can act on the details. Once a background task has started, its failures can no longer be returned from `execute`; convert operation failures into tool results, and log delivery failures. `ToolContext` also includes `user_id`, the thread stack from root to current thread, and a callback URL for protocol adapters, but most local tools need only `message_sender` and `group_id`.

To let a conversation call the tool, register it on the thread:

```rust
# use async_trait::async_trait;
# use infinity_agent_core::stores::{InMemoryConversationStore, InMemoryStateStore};
# use infinity_agent_core::system::local::ChannelSender;
# use infinity_agent_core::system::{AgentSystemBuilder, StaticModel};
# use infinity_agent_core::tools::{Tool, ToolContext};
# #[derive(Clone)]
# struct BuildClient;
# struct GetBuildStatus {
#     builds: BuildClient,
# }
# #[async_trait]
# impl Tool<ChannelSender> for GetBuildStatus {
#     fn name(&self) -> &str {
#         "get_build_status"
#     }
#     fn description(&self) -> &str {
#         "Return the current status of a build."
#     }
#     fn parameters(&self) -> serde_json::Value {
#         serde_json::json!({ "type": "object" })
#     }
#     async fn execute(
#         &self,
#         _args: serde_json::Value,
#         _id: rap_protocol::ToolCallId,
#         _call_id: Option<rap_protocol::ProviderCallId>,
#         _context: &ToolContext<ChannelSender>,
#     ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
#         let _ = &self.builds;
#         Ok(())
#     }
# }
# async fn example() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
# let provider = infinity_mdtests::mock_provider();
# let model = StaticModel::new(provider, "global.anthropic.claude-sonnet-4-6").await?;
# let system = AgentSystemBuilder::new_local(
#     InMemoryConversationStore::new(),
#     InMemoryStateStore::new(),
#     model,
# )
# .start();
# let builds = BuildClient;
let mut thread = system
    .thread_builder()
    .tool(Box::new(GetBuildStatus { builds }))
    .launch()
    .await;
# let _ = &mut thread;
# Ok(())
# }
# fn main() { infinity_mdtests::run(example()); }
```

The launched root and its subagents can now call the tool. When every thread in the system should receive the same tool, register it with `AgentSystemBuilder::tool` instead; both paths accept the same `Box<dyn Tool<ChannelSender>>`.

## Choosing the Execution Behavior
Every tool uses the same dispatched path shown above: `execute` starts the work and returns, and the result is sent through the input queue — immediately, for a fast local operation, or later, when a network request or subprocess finishes. The current agent slice ends after dispatch either way, and the result starts the next one. There is deliberately no second, inline path for results: one durable route means every result is deduplicated, persisted, and overflow-protected the same way.

Two trait flags refine how the runtime treats a *pending* call to your tool: `is_uninterruptible()` protects the call from being settled before its result lands, and `is_passive()` marks it as an idle wait rather than active work.

### Protecting a Call Until Its Result Lands
By default, user text that arrives while a tool call is pending interrupts the call: the runtime records an interruption, the model is told the call was interrupted, and the real result is discarded as stale when it arrives. That is the right behaviour for long-running external work the user wants to stop. It is the wrong behaviour for a tool that has *already done something* by the time it returns from `execute` — the built-in `spawn_thread` has created a child thread whether or not the user typed in the meantime, and the parent must learn its id.

Return `true` from `is_uninterruptible()` for such tools. While a call to an uninterruptible tool is pending, every other input — user text, subscription events, child reports — is held back until the result arrives, and is then processed after it in the same round, so user text typed in the meantime becomes the next turn rather than an interruption:

```rust
# use async_trait::async_trait;
# use infinity_agent_core::system::local::ChannelSender;
# use infinity_agent_core::tools::{Tool, ToolContext};
# struct RegisterWebhook;
# #[async_trait]
# impl Tool<ChannelSender> for RegisterWebhook {
#     fn name(&self) -> &str {
#         "register_webhook"
#     }
#     fn description(&self) -> &str {
#         "Register a webhook and return its id."
#     }
#     fn parameters(&self) -> serde_json::Value {
#         serde_json::json!({ "type": "object" })
#     }
#     async fn execute(
#         &self,
#         _args: serde_json::Value,
#         _id: rap_protocol::ToolCallId,
#         _call_id: Option<rap_protocol::ProviderCallId>,
#         _context: &ToolContext<ChannelSender>,
#     ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
#         // Register, then send the new id back as a tool result.
#         Ok(())
#     }
/// Once `execute` returns, the webhook exists: the model must learn its id,
/// even if the user typed something in the meantime.
fn is_uninterruptible(&self) -> bool {
    true
}
# }
```

Reserve the flag for tools whose result is produced locally and promptly: the thread holds back all other input until it arrives, so a slow uninterruptible tool would make the agent unresponsive. Uninterruptible does not mean *undone on failure* — the runtime never rolls a call back — so make `execute` idempotent per tool-call id where you can, and send a descriptive error result rather than returning an error when the operation itself fails.

### Allowing Events During a Wait
An unanswered non-passive call means that the agent is waiting for active work to finish. While such a call is pending, the runtime will defer subscription events and child reports so that unrelated input does not interrupt the operation.

Return `true` from `is_passive()` when the call itself represents an idle wait:

```rust
# use async_trait::async_trait;
# use infinity_agent_core::system::local::ChannelSender;
# use infinity_agent_core::tools::{Tool, ToolContext};
# struct WaitForDeploy;
# #[async_trait]
# impl Tool<ChannelSender> for WaitForDeploy {
#     fn name(&self) -> &str {
#         "wait_for_deploy"
#     }
#     fn description(&self) -> &str {
#         "Wait for the next deployment to finish."
#     }
#     fn parameters(&self) -> serde_json::Value {
#         serde_json::json!({ "type": "object" })
#     }
#     async fn execute(
#         &self,
#         _args: serde_json::Value,
#         _id: rap_protocol::ToolCallId,
#         _call_id: Option<rap_protocol::ProviderCallId>,
#         _context: &ToolContext<ChannelSender>,
#     ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
#         Ok(())
#     }
fn is_passive(&self) -> bool {
    true
}
# }
```

Sleep tools are passive because user input, a subscription event, or a child report should wake the agent before the timer result arrives. A build, database, or HTTP tool is not passive because its result should settle the pending call before deferred events run.

A subscription setup tool should normally remain non-passive: its initial result establishes the subscription and settles the call, and later events use the subscription path described below. Marking setup as passive would allow other events to run before the runtime has recorded the subscription.

## Delivering a Stream of Events {#subscription-streams}
A **subscription tool** sends an initial result with `subscription: true`, and then sends tagged events for the same tool-call ID. This shape fits file watchers, process output, and application-internal notifications.

The following execution body starts a finite counter stream:

```rust
# use async_trait::async_trait;
# use infinity_agent_core::ThreadId;
# use infinity_agent_core::message::{
#     InputMessage, InputMessageContent, SyntheticKind, TaggedSyntheticKind,
# };
# use infinity_agent_core::system::local::ChannelSender;
# use infinity_agent_core::tools::{Tool, ToolContext};
# use infinity_agent_core::traits::InputSender;
# use infinity_provider_protocol::message::{Text, ToolResult, ToolResultContent, UserContent};
# use rap_protocol::{ProviderCallId, ToolCallId};
# fn subscription_result(
#     group_id: &ThreadId<str>,
#     id: &ToolCallId<str>,
#     call_id: Option<ProviderCallId>,
#     text: String,
#     event: Option<TaggedSyntheticKind>,
#     starts_subscription: bool,
# ) -> InputMessage {
#     InputMessage {
#         content: InputMessageContent::User(UserContent::ToolResult(ToolResult {
#             id: id.as_str().to_owned(),
#             call_id: call_id.map(ProviderCallId::into_inner),
#             content: vec![ToolResultContent::Text(Text { text })],
#         })),
#         group_id: group_id.to_owned(),
#         metadata: None,
#         synthetic: event.map(SyntheticKind::Tagged),
#         display_as: None,
#         subscription: starts_subscription,
#     }
# }
# struct CounterStream;
# #[async_trait]
# impl Tool<ChannelSender> for CounterStream {
#     fn name(&self) -> &str {
#         "counter_stream"
#     }
#     fn description(&self) -> &str {
#         "Stream counter updates."
#     }
#     fn parameters(&self) -> serde_json::Value {
#         serde_json::json!({ "type": "object" })
#     }
async fn execute(
    &self,
    args: serde_json::Value,
    id: ToolCallId,
    call_id: Option<ProviderCallId>,
    context: &ToolContext<ChannelSender>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let updates = args
        .get("updates")
        .and_then(serde_json::Value::as_u64)
        .filter(|updates| *updates > 0)
        .ok_or("updates must be a positive integer")?;

    let started = subscription_result(
        &context.group_id,
        &id,
        call_id.clone(),
        format!("Subscribed to {updates} counter updates."),
        None,
        true,
    );
    context
        .message_sender
        .send_to_input_queue(started, id.as_str())
        .await?;

    let sender = context.message_sender.clone();
    let group_id = context.group_id.clone();
    let tool_call_id = id;

    tokio::spawn(async move {
        for sequence in 1..=updates {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;

            let event = subscription_result(
                &group_id,
                &tool_call_id,
                call_id.clone(),
                format!("Counter update: {sequence}"),
                Some(TaggedSyntheticKind::SubscriptionEvent {
                    tool_call_id: tool_call_id.clone(),
                    associative: false,
                    r#final: sequence == updates,
                }),
                false,
            );
            let dedup_id = format!("{tool_call_id}:counter:{sequence}");
            if let Err(error) = sender.send_to_input_queue(event, &dedup_id).await {
                tracing::error!(%error, %tool_call_id, sequence, "failed to deliver event");
                break;
            }
        }
    });

    Ok(())
}
# }
```

The `subscription_result` helper differs from `send_result` in that it accepts a synthetic event and a subscription flag:

```rust
# use infinity_agent_core::ThreadId;
# use infinity_agent_core::message::{InputMessage, InputMessageContent};
# use infinity_provider_protocol::message::{Text, ToolResult, ToolResultContent, UserContent};
use infinity_agent_core::message::{SyntheticKind, TaggedSyntheticKind};
use rap_protocol::{ProviderCallId, ToolCallId};

fn subscription_result(
    group_id: &ThreadId<str>,
    id: &ToolCallId<str>,
    call_id: Option<ProviderCallId>,
    text: String,
    event: Option<TaggedSyntheticKind>,
    starts_subscription: bool,
) -> InputMessage {
    InputMessage {
        content: InputMessageContent::User(UserContent::ToolResult(ToolResult {
            id: id.as_str().to_owned(),
            call_id: call_id.map(ProviderCallId::into_inner),
            content: vec![ToolResultContent::Text(Text { text })],
        })),
        group_id: group_id.to_owned(),
        metadata: None,
        synthetic: event.map(SyntheticKind::Tagged),
        display_as: None,
        subscription: starts_subscription,
    }
}
```

Send and await the initial ordinary tool result before scheduling events. `subscription: true` records the tool-call ID as active, so the thread can idle between events and each event will wake it on arrival. Later events use `subscription: false` and carry `TaggedSyntheticKind::SubscriptionEvent`.

Give every logical event a unique, stable deduplication ID, and reuse that ID if delivery retries. Set `final: true` on the last event so that the runtime removes the subscription from active tracking.

With `associative: false`, the runtime will process each event in a temporary child thread, which keeps an open-ended stream out of the root context. Set `associative: true` only when each event belongs directly in the subscribing thread's history.

Note that the producer task lives in the current process, and a plain local tool receives no cancellation signal when the built-in `cancel_subscription` removes runtime tracking. For an unbounded stream, keep task cancellation handles in an application-owned registry keyed by tool-call ID, and provide a local cancellation path that stops the producer. If a subscription must resume after a process restart, persist the source state separately.

Next, we will [connect external tool servers over RAP and MCP](./connecting-rap-and-mcp.md). For tools that are selected per tenant or per conversation, see [Dynamic Thread Configuration](../agent-systems/dynamic-configuration.md); the sleep, threading, and subscription tools that every agent already has are listed in [Built-in Tools](../built-in/built-in-tools.md).
