---
sidebar_position: 5
title: Step Mode
---

# Step Mode
**Step mode** runs an agent system with no resident tasks: each delivery of messages is processed by one call to `AgentSystem::step`, and nothing survives between calls. This is the mode for platforms that schedule work themselves. On AWS, for example, SQS FIFO batches messages per thread and Lambda invokes your handler, whose whole job is one slice.

A step-mode system takes your platform's [`InputSender`](../low-level/overview.md#the-platform-traits) instead of creating an internal queue:

```rust
# use infinity_agent_core::message::InputMessage;
# use infinity_agent_core::stores::{InMemoryConversationStore, InMemoryStateStore};
# use infinity_agent_core::system::{AgentSystemBuilder, EventCollector, StaticModel};
# use infinity_agent_core::traits::InputSender;
# #[derive(Clone)]
# struct SqsSender;
# #[async_trait::async_trait]
# impl InputSender for SqsSender {
#     type Error = std::io::Error;
#     async fn send_to_input_queue(&self, _: InputMessage, _: &str) -> Result<(), Self::Error> {
#         Ok(())
#     }
# }
# use infinity_agent_core::tools::Tool;
# use rap_client::http::SimpleHttpClient;
# use rap_client::notifier::RapNotifier;
# async fn example() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
# let provider = infinity_mdtests::mock_provider();
# let model = StaticModel::new(provider, "global.anthropic.claude-sonnet-4-6").await?;
# let (conversation_store, state_store) =
#     (InMemoryConversationStore::new(), InMemoryStateStore::new());
# let sqs_sender = SqsSender;
# let tool_impls: Vec<Box<dyn Tool<SqsSender>>> = Vec::new();
# let callback_url = "https://callbacks.example.com".to_owned();
# let rap_notifier = RapNotifier::new(Vec::new(), SimpleHttpClient::new());
let mut system = AgentSystemBuilder::new(conversation_store, state_store, model, sqs_sender)
    .tools(tool_impls)
    .callback_url(callback_url)
    .rap_notifier(rap_notifier)
    .build();
# let _ = &mut system;
# Ok(())
# }
# fn main() { infinity_mdtests::run(example()); }
```

The sender is the loopback path. Everything the runtime wants to happen *later* (e.g. a child thread's seed message, a report to a parent, or a timer wake-up) is sent through it rather than called directly, which is what leaves the slice free to end. On Lambda, the sender is an SQS client pointed at the same FIFO queue that triggered the invocation, so the message will come back around as a future delivery.

## Anatomy of a Step
Once the system is built, the handler body is one call:

```rust
# use infinity_agent_core::message::InputMessage;
# use infinity_agent_core::stores::{InMemoryConversationStore, InMemoryStateStore};
# use infinity_agent_core::system::{AgentSystemBuilder, EventCollector, StaticModel};
# use infinity_agent_core::traits::InputSender;
# #[derive(Clone)]
# struct SqsSender;
# #[async_trait::async_trait]
# impl InputSender for SqsSender {
#     type Error = std::io::Error;
#     async fn send_to_input_queue(&self, _: InputMessage, _: &str) -> Result<(), Self::Error> {
#         Ok(())
#     }
# }
# async fn example() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
# let provider = infinity_mdtests::mock_provider();
# let model = StaticModel::new(provider, "global.anthropic.claude-sonnet-4-6").await?;
# let (conversation_store, state_store) =
#     (InMemoryConversationStore::new(), InMemoryStateStore::new());
# let sqs_sender = SqsSender;
# let mut system =
#     AgentSystemBuilder::new(conversation_store, state_store, model, sqs_sender).build();
# let inputs: Vec<(InputMessage, String)> = Vec::new();
let collector = EventCollector::new();
let outcomes = system.step(inputs, &collector).await?;

for (thread_id, event) in collector.take() {
    // turn each thread's events into your platform's output
#   let _ = (thread_id, event);
}
# let _ = outcomes;
# Ok(())
# }
# fn main() { infinity_mdtests::run(example()); }
```

`inputs` is a `Vec<(InputMessage, String)>`, pairing each message with a stable dedup ID (on SQS, the message ID) so that redeliveries will be absorbed idempotently. The batch may span multiple threads, because an SQS FIFO delivery with a batch size above 1 can interleave several message groups (order is guaranteed only within a group). `step` partitions the batch by thread and runs the per-thread slices concurrently. Each slice loads its thread's history and dedup state from the stores, queues its inputs, takes the processable ones (see [Deferral](#deferral)), prepares them into history, runs at most one completion, syncs history durably, and dispatches at most one tool call. Because nothing is cached between calls, the process is free to exit afterwards.

The observer receives every event as it happens, tagged with the emitting thread. `EventCollector` buffers `(thread_id, event)` pairs for inspection after the slice, which suits a handler that turns each thread's output into a response message; see [Observers](./observers.md) for richer integrations. Each thread's `StepOutcome` reports what happened: `Skipped` means every input was absorbed during preparation (duplicates, events routed to subscribing threads, messages for closed threads), and `Completed` carries the token usage and context window, which a scheduler can use to trigger [compaction](../architecture.md).

Steps must be serialized per thread across calls, because two concurrent steps for the same thread would race each other's history writes. Within a process, `step` takes `&mut self`, so one system instance can only run one call at a time. Across processes, serialization is the transport's contract: SQS FIFO message groups provide it, because Lambda never processes the same group in two invocations concurrently.

## Deferral
While a thread waits on a non-passive tool call, subscription events and child reports are held back rather than allowed to interrupt the pending call; while it waits on an [uninterruptible](../architecture.md#uninterruptible-tools) call, every other input is held back, user text included. A held-back input simply stays in the thread's input queue until a later step can process it, so holding one back is only possible when the queue survives the step. That is the conversation store's call: when `ConversationStore::journals_pending_inputs` is true, the store records every queued input as soon as the thread receives it (and tracks it through folding and commit, see [Running Locally](./running-locally.md#durability-of-held-inputs)), and `step` leaves unprocessable inputs queued for a later call. When it is false, as for the DSQL store the Lambda uses today, there is nowhere to hold an input between slices, so every input is processed as it arrives and the interruption is accepted.

A step-mode platform that wants driver-grade semantics implements the journal on its store: `journal_inputs`, `journal_folded`, `discard_input`, and `pending_inputs`.

## The Lambda Embedding
`infinity-agent-lambda` (`src/event_handler.rs`) is the production step-mode application and the reference implementation. An SQS FIFO input queue keyed by thread ID supplies the transport guarantees required by `step`: FIFO ordering within each message group, automatic batching of messages that arrive together, and stable message IDs for deduplication.

Each invocation builds the stores, model source, tools, sender, and system before processing its batch:

```rust
# use infinity_agent_core::message::InputMessage;
# use infinity_agent_core::stores::{InMemoryConversationStore, InMemoryStateStore};
# use infinity_agent_core::system::{AgentSystemBuilder, EventCollector, StaticModel};
# use infinity_agent_core::traits::InputSender;
# #[derive(Clone)]
# struct SqsSender;
# #[async_trait::async_trait]
# impl InputSender for SqsSender {
#     type Error = std::io::Error;
#     async fn send_to_input_queue(&self, _: InputMessage, _: &str) -> Result<(), Self::Error> {
#         Ok(())
#     }
# }
# use infinity_agent_core::ThreadId;
# use infinity_agent_core::system::{AgentEvent, StaticThreadConfig};
# use rap_client::http::SimpleHttpClient;
# async fn publish_events(
#     _: Vec<(ThreadId, AgentEvent)>,
# ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
#     Ok(())
# }
# async fn example() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
# let provider = infinity_mdtests::mock_provider();
# let model = StaticModel::new(provider, "global.anthropic.claude-sonnet-4-6").await?;
# let (dsql_conversations, dynamodb_state) =
#     (InMemoryConversationStore::new(), InMemoryStateStore::new());
# let sqs_sender = SqsSender;
# let thread_config = StaticThreadConfig::<SqsSender, SimpleHttpClient> {
#     tools: Vec::new(),
#     extra_system_prompt: None,
#     rap_notifier: None,
# };
# let inputs: Vec<(InputMessage, String)> = Vec::new();
let mut system = AgentSystemBuilder::new(
    dsql_conversations,
    dynamodb_state,
    model,
    sqs_sender,
)
.thread_config(thread_config)
.build();

let collector = EventCollector::new();
system.step(inputs, &collector).await?;
publish_events(collector.take()).await?;
# Ok(())
# }
# fn main() { infinity_mdtests::run(example()); }
```

The real handler uses DSQL and DynamoDB stores, Bedrock behind `StaticModel`, and the same SQS queue as the loopback sender. A [`ThreadConfigSource`](./dynamic-configuration.md) loads each thread's RAP toolsets through a DynamoDB manifest cache and adds the platform sleep tools, so a batch that spans several sessions will resolve each session's own tools.

After `step` returns, the handler drains each thread's collected events into an output-queue message, including accumulated text, tool-call notices, and OAuth challenges. No runtime task needs to survive the invocation because future work has already returned to SQS. The [Serverless Deployments quickstart](../serverless/quickstart.mdx) deploys this handler with the CDK constructs, and [AWS Architecture](../serverless/architecture.mdx) covers the queues, stores, IAM policy, and callback receiver around it.
