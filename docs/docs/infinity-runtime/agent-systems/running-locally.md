---
sidebar_position: 2
title: Launching Local Threads
---

# Launching Local Threads
A **local agent system** runs for the lifetime of a Tokio process and exposes each conversation through a `ThreadHandle`. To create a new root thread and configure it in one operation, use a thread builder:

```rust
# use infinity_agent_core::stores::{InMemoryConversationStore, InMemoryStateStore};
# use infinity_agent_core::system::{AgentEvent, AgentSystemBuilder, StaticModel};
# use infinity_agent_core::system::local::ChannelSender;
# use infinity_agent_core::tools::{Tool, ToolContext};
# #[derive(Clone)]
# struct FetchDiffTool { repo: String }
# #[async_trait::async_trait]
# impl Tool<ChannelSender> for FetchDiffTool {
#     fn name(&self) -> &str { "FetchDiffTool" }
#     fn description(&self) -> &str { "" }
#     fn parameters(&self) -> serde_json::Value { serde_json::json!({}) }
#     async fn execute(
#         &self,
#         _: serde_json::Value,
#         _: rap_protocol::ToolCallId,
#         _: Option<rap_protocol::ProviderCallId>,
#         _: &ToolContext<ChannelSender>,
#     ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
#         Ok(())
#     }
# }
# fn render_event(_: AgentEvent) {}
# fn render_text(_: String) {}
# fn render_tool_call(_: String) {}
# fn render_history(_: &infinity_agent_core::system::ReplaySnapshot) {}
# async fn example() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
# let provider = infinity_mdtests::mock_provider();
# let model = StaticModel::new(provider.clone(), "global.anthropic.claude-sonnet-4-6").await?;
# let (conversation_store, state_store) =
#     (InMemoryConversationStore::new(), InMemoryStateStore::new());
# let review_model = StaticModel::new(provider, "global.anthropic.claude-opus-4-8").await?;
# let shared_tools: Vec<Box<dyn Tool<ChannelSender>>> = Vec::new();
# let repo = String::new();
let system = AgentSystemBuilder::new_local(conversation_store, state_store, model)
    .tools(shared_tools)
    .start();

let mut reviewer = system
    .thread_builder()
    .tool(Box::new(FetchDiffTool { repo: repo.clone() }))
    .extra_system_prompt("Review changes in the Infinity repository.")
    .model(review_model)
    .launch()
    .await;

reviewer.send_user_text("Review PR #92").await?;
while let Some(event) = reviewer.recv().await {
#   let finished = matches!(event, AgentEvent::CompletionFinished { .. });
    render_event(event);
#   if finished { break; }
}
# system.shutdown().await;
# Ok(())
# }
# fn main() { infinity_mdtests::run(example()); }
```

`start()` returns a `LaunchingSystem`. Calling `thread_builder()` on it will generate a thread ID, record the launch configuration, attach to the new thread, and return its handle.

## Configuring a New Thread
`ThreadBuilder` accepts four kinds of launch-time configuration:

```rust
# use infinity_agent_core::stores::{InMemoryConversationStore, InMemoryStateStore};
# use infinity_agent_core::system::{AgentEvent, AgentSystemBuilder, StaticModel};
# use infinity_agent_core::system::local::ChannelSender;
# use infinity_agent_core::tools::{Tool, ToolContext};
# #[derive(Clone)]
# struct ReadIssue { client: String }
# #[async_trait::async_trait]
# impl Tool<ChannelSender> for ReadIssue {
#     fn name(&self) -> &str { "ReadIssue" }
#     fn description(&self) -> &str { "" }
#     fn parameters(&self) -> serde_json::Value { serde_json::json!({}) }
#     async fn execute(
#         &self,
#         _: serde_json::Value,
#         _: rap_protocol::ToolCallId,
#         _: Option<rap_protocol::ProviderCallId>,
#         _: &ToolContext<ChannelSender>,
#     ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
#         Ok(())
#     }
# }
# async fn example() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
# let provider = infinity_mdtests::mock_provider();
# let model = StaticModel::new(provider.clone(), "global.anthropic.claude-sonnet-4-6").await?;
# let (conversation_store, state_store) =
#     (InMemoryConversationStore::new(), InMemoryStateStore::new());
# let payments_model = StaticModel::new(provider, "global.anthropic.claude-opus-4-8").await?;
# let system = AgentSystemBuilder::new_local(conversation_store, state_store, model).start();
# let repository_tools: Vec<Box<dyn Tool<ChannelSender>>> = Vec::new();
# let github = String::new();
let mut thread = system
    .thread_builder()
    .tool(Box::new(ReadIssue { client: github.clone() }))
    .tools(repository_tools)
    .extra_system_prompt("Work only in the payments repository.")
    .model(payments_model)
    .launch()
    .await;
# let _ = &mut thread;
# Ok(())
# }
# fn main() { infinity_mdtests::run(example()); }
```

`tool` and `tools` add capabilities on top of the tools registered on the system. `extra_system_prompt` appends instructions after the system-wide extra prompt, and `model` replaces the system-wide `ModelSource` for this root thread.

Subagents spawned by the thread will inherit its added tools, prompt, and model, so a root conversation and its child work stay on the same repository or tenant configuration.

:::caution

Launch configuration is stored in the current process. Conversation history remains in the stores, but a new process cannot recover the launch-time tools, prompt, or model from that history. Use [Dynamic Thread Configuration](./dynamic-configuration.md) when the configuration must survive a restart.

:::

## Sending Input and Receiving Events
A **`ThreadHandle`** combines the thread ID, a replay snapshot, an event receiver, and methods for sending input:

```rust
# use infinity_agent_core::stores::{InMemoryConversationStore, InMemoryStateStore};
# use infinity_agent_core::system::{AgentEvent, AgentSystemBuilder, StaticModel};
# use infinity_agent_core::system::local::ChannelSender;
# use infinity_agent_core::tools::{Tool, ToolContext};
# fn render_event(_: AgentEvent) {}
# fn render_text(_: String) {}
# fn render_tool_call(_: String) {}
# fn render_history(_: &infinity_agent_core::system::ReplaySnapshot) {}
# async fn example() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
# let provider = infinity_mdtests::mock_provider();
# let model = StaticModel::new(provider.clone(), "global.anthropic.claude-sonnet-4-6").await?;
# let (conversation_store, state_store) =
#     (InMemoryConversationStore::new(), InMemoryStateStore::new());
# let system = AgentSystemBuilder::new_local(conversation_store, state_store, model).start();
# let mut thread = system.thread_builder().launch().await;
let thread_id = thread.thread_id().to_owned();
render_history(thread.replay());

thread.send_user_text("Summarize the highest-risk change").await?;

while let Some(event) = thread.recv().await {
    match event {
        AgentEvent::TextChunk { text } => render_text(text),
        AgentEvent::ToolCall { name, .. } => render_tool_call(name),
        AgentEvent::CompletionFinished { .. } => break,
        other => render_event(other),
    }
}
# let _ = thread_id;
# Ok(())
# }
# fn main() { infinity_mdtests::run(example()); }
```

`replay()` contains the committed conversation plus any partial turn that was active when the handle attached, and `recv()` begins at the same boundary. This means that if you render the replay first and then the live events, each event will be rendered exactly once.

`send_user_text` marks the input as user-driven. If a completion is already streaming, the local system will interrupt it, persist the partial turn, and begin a new completion with the latest text. For tool results, timers, and other synthetic inputs, `send` accepts a complete `InputMessage`.

### Durability of Held Inputs
A thread holds inputs in memory for a while before they are committed as history: behind a streaming completion, held back behind a pending tool call (see [Deferral](./step-mode.md#deferral)), or already folded into history but not yet validated by model output. With a store that journals pending inputs (`ConversationStore::journals_pending_inputs`), every stage is recorded as the thread moves an input through it: `journal_inputs` when the thread takes an input off its channel, `journal_folded` with the history entry it became once it is folded (re-recorded if an overflow rewrites it), and either a commit under the same dedup ID or `discard_input` when it will never be committed (dropped by a stop, stale, or consumed without a history entry). The in-memory and the on-disk conversation stores both journal; a store that does not journal gets step-mode semantics instead.

Loading a thread reads the journal back (`ConversationStore::pending_inputs`) and restores the stages: folded entries return to the unvalidated history tail exactly as they were folded, and queued inputs return to the queue ahead of anything that arrives later. So an input the thread held when the process died — or when a completion failed and the driver idled out — is not lost. Nothing resumes by itself, though: a restored thread runs its next completion when its next input arrives (user text, a tool result, an event), and that completion sees everything restored. An uninterruptible call left unanswered is treated as an ordinary active call after a restart, so user text settles it as interrupted rather than waiting for a result that may never come.

`interrupt_recursively` stops the thread without resuming it: the streaming completion is cancelled (its partial turn is kept), a pending tool call is settled as interrupted (and its tool server notified), queued events are dropped, and the same happens to every open descendant thread — so a whole tree of agents stops, not just the thread you hold. The threads then idle out until user text is sent to them again. This is what a "stop the agent" button should call.

A handle can outlive the `LaunchingSystem`, so its send methods will return `ChannelSendError` if the system has already shut down.

## Attaching to an Existing Thread
If another client or a later part of the application must attach to a conversation, store the thread's ID:

```rust
# use infinity_agent_core::stores::{InMemoryConversationStore, InMemoryStateStore};
# use infinity_agent_core::system::{AgentEvent, AgentSystemBuilder, StaticModel};
# fn render_event(_: AgentEvent) {}
# fn render_history(_: &infinity_agent_core::system::ReplaySnapshot) {}
# async fn example() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
# let provider = infinity_mdtests::mock_provider();
# let model = StaticModel::new(provider, "global.anthropic.claude-sonnet-4-6").await?;
# let (conversation_store, state_store) =
#     (InMemoryConversationStore::new(), InMemoryStateStore::new());
# let system = AgentSystemBuilder::new_local(conversation_store, state_store, model).start();
# let saved_thread_id = {
#     let mut first = system.thread_builder().launch().await;
#     first.send_user_text("Hello").await?;
#     while let Some(event) = first.recv().await {
#         if matches!(event, AgentEvent::CompletionFinished { .. }) {
#             break;
#         }
#     }
#     first.thread_id().to_owned()
# };
let Some(mut thread) = system.thread_handle(&saved_thread_id).await? else {
    return Err("conversation does not exist".into());
};

render_history(thread.replay());
# thread.send_user_text("Hello again").await?;
while let Some(event) = thread.recv().await {
#   let finished = matches!(event, AgentEvent::CompletionFinished { .. });
    render_event(event);
#   if finished { break; }
}
# system.shutdown().await;
# Ok(())
# }
# fn main() { infinity_mdtests::run(example()); }
```

`LaunchingSystem::thread_handle` returns an error when the conversation store lookup fails, and it returns `None` when the ID was not launched in this process and does not exist in the store. This prevents a mistyped ID from creating a new unconfigured conversation; new threads always come from `thread_builder()`.

Multiple handles may attach to one thread, and each will receive its own replay boundary and every later event. Dropping a handle detaches that receiver without stopping the thread. When handles are not enough, for example when replay must be rendered in a protocol-specific format or events must fan out to many clients, you can implement an [observer](./observers.md) instead.
