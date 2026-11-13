//! Conversion of the Bedrock ConverseStream event stream into a
//! [`ModelStream`] of [`StreamChunk`]s.

use aws_sdk_bedrockruntime::operation::converse_stream::ConverseStreamOutput as ConverseStreamResponse;
use aws_sdk_bedrockruntime::types as bedrock;
use infinity_provider_protocol::{
    CompletionError, ErrorClass, FinalResponse, ModelStream, Reasoning, ReasoningContent,
    StreamChunk, ToolCall, ToolCallDeltaContent, Usage,
};

/// An in-progress tool-use content block.
#[derive(Default)]
struct ToolCallState {
    id: String,
    name: String,
    input_json: String,
}

/// The text of an in-progress reasoning segment (closed by its signature
/// delta, or by the end of the content block).
#[derive(Default)]
struct ReasoningState {
    text: String,
}

/// Build the [`StreamChunk::Reasoning`] for one reasoning segment. Signed
/// segments are always kept — even with empty (summarized-away) text — since
/// later segments' signatures can be bound to them; an unsigned empty
/// segment carries nothing and yields `None`.
fn signed_reasoning(text: String, signature: Option<String>) -> Option<StreamChunk> {
    if text.is_empty() && signature.is_none() {
        return None;
    }
    Some(StreamChunk::Reasoning(Reasoning {
        id: None,
        content: vec![ReasoningContent::Text { text, signature }],
    }))
}

/// Finalize a completed tool-use content block into a full tool call.
///
/// With fine-grained tool streaming enabled (see
/// `FINE_GRAINED_TOOL_STREAMING_BETA` in `lib.rs`) the input fragments are
/// *not* validated server-side, so the accumulated string may fail to
/// parse. That is classified [`ErrorClass::Transient`]: a retry regenerates
/// the whole turn and will usually produce valid JSON. (A truncation caused
/// by hitting max tokens additionally surfaces as its own fatal error at
/// `MessageStop`.)
fn finish_tool_call(state: ToolCallState) -> Result<StreamChunk, CompletionError> {
    // Tools without parameters stream no input at all.
    let arguments = if state.input_json.is_empty() {
        serde_json::json!({})
    } else {
        serde_json::from_str(&state.input_json).map_err(|e| {
            CompletionError::provider(
                ErrorClass::Transient,
                format!(
                    "streamed input for tool {} was not valid JSON: {e}",
                    state.name
                ),
            )
        })?
    };
    Ok(StreamChunk::ToolCall(ToolCall::new(
        state.id, state.name, arguments,
    )))
}

fn usage_from_metadata(usage: bedrock::TokenUsage) -> Usage {
    Usage {
        input_tokens: usage.input_tokens as u64,
        output_tokens: usage.output_tokens as u64,
        total_tokens: usage.total_tokens as u64,
        cached_input_tokens: usage.cache_read_input_tokens.unwrap_or(0) as u64,
    }
}

/// Adapt the SDK event stream into a [`ModelStream`].
pub(crate) fn convert_stream(response: ConverseStreamResponse) -> ModelStream {
    Box::pin(async_stream::stream! {
        let mut stream = response.stream;
        let mut tool_call: Option<ToolCallState> = None;
        let mut reasoning: Option<ReasoningState> = None;

        loop {
            let output = match stream.recv().await {
                Ok(Some(output)) => output,
                Ok(None) => break,
                Err(e) => {
                    // Forward mid-stream transport/service errors instead of
                    // silently ending the stream; the retry classification
                    // tells agent-core how to react.
                    tracing::error!(error = ?e, "Bedrock ConverseStream receive error");
                    yield Err(crate::completion_error(&e));
                    break;
                }
            };

            match output {
                bedrock::ConverseStreamOutput::ContentBlockStart(event) => {
                    match event.start {
                        Some(bedrock::ContentBlockStart::ToolUse(start)) => {
                            tool_call = Some(ToolCallState {
                                id: start.tool_use_id.clone(),
                                name: start.name.clone(),
                                input_json: String::new(),
                            });
                            yield Ok(StreamChunk::ToolCallDelta {
                                id: start.tool_use_id,
                                content: ToolCallDeltaContent::Name(start.name),
                            });
                        }
                        _ => {
                            yield Err(CompletionError::provider(
                                ErrorClass::Fatal,
                                "AWS Bedrock sent an unsupported ContentBlockStart",
                            ));
                        }
                    }
                }
                bedrock::ConverseStreamOutput::ContentBlockDelta(event) => {
                    let Some(delta) = event.delta else {
                        yield Err(CompletionError::provider(
                            ErrorClass::Fatal,
                            "The delta for a content block is missing",
                        ));
                        continue;
                    };
                    match delta {
                        // Text between tool-use start and stop belongs to
                        // the tool call, not the assistant message.
                        bedrock::ContentBlockDelta::Text(text) if tool_call.is_none() => {
                            yield Ok(StreamChunk::Text(text));
                        }
                        bedrock::ContentBlockDelta::Text(_) => {}
                        bedrock::ContentBlockDelta::ToolUse(delta) => {
                            if let Some(state) = tool_call.as_mut() {
                                state.input_json.push_str(delta.input());
                                yield Ok(StreamChunk::ToolCallDelta {
                                    id: state.id.clone(),
                                    content: ToolCallDeltaContent::Delta(delta.input),
                                });
                            }
                        }
                        bedrock::ContentBlockDelta::ReasoningContent(delta) => match delta {
                            bedrock::ReasoningContentBlockDelta::Text(text) => {
                                reasoning
                                    .get_or_insert_with(ReasoningState::default)
                                    .text
                                    .push_str(&text);
                                if !text.is_empty() {
                                    yield Ok(StreamChunk::ReasoningDelta { id: None, text });
                                }
                            }
                            bedrock::ReasoningContentBlockDelta::Signature(signature) => {
                                // A signature closes one reasoning segment. A
                                // single Bedrock content block can carry
                                // several signed segments (e.g. a `thinking`
                                // segment followed by a `narration` segment
                                // whose signature is bound to it), so each one
                                // must be kept as its own signed block —
                                // merging them and keeping only the last
                                // signature makes the server reject the
                                // history later ("The `thinking` block that
                                // preceded this one ... is missing").
                                let text = reasoning.take().map(|state| state.text).unwrap_or_default();
                                if let Some(chunk) = signed_reasoning(text, Some(signature)) {
                                    yield Ok(chunk);
                                }
                            }
                            _ => {}
                        },
                        _ => {}
                    }
                }
                bedrock::ConverseStreamOutput::ContentBlockStop(_) => {
                    // Each tool-use content block is closed individually;
                    // yield the completed tool call here so that multiple
                    // (concurrent) tool calls in a single assistant message
                    // are all emitted, not just the last one.
                    if let Some(state) = tool_call.take() {
                        yield finish_tool_call(state);
                    }
                    // Reasoning text after the last signature has no
                    // signature; it is yielded unsigned (agent-core skips
                    // unsigned reasoning, so it is never replayed).
                    if let Some(state) = reasoning.take()
                        && let Some(chunk) = signed_reasoning(state.text, None)
                    {
                        yield Ok(chunk);
                    }
                }
                bedrock::ConverseStreamOutput::MessageStop(event) => match event.stop_reason {
                    bedrock::StopReason::ToolUse => {
                        // Tool calls are normally yielded at ContentBlockStop;
                        // this only fires if the stream ended without closing
                        // the block.
                        if let Some(state) = tool_call.take() {
                            yield finish_tool_call(state);
                        }
                    }
                    bedrock::StopReason::MaxTokens => {
                        yield Err(CompletionError::provider(
                            ErrorClass::Fatal,
                            "Exceeded max tokens",
                        ));
                    }
                    _ => {}
                },
                bedrock::ConverseStreamOutput::Metadata(event) => {
                    if let Some(usage) = event.usage {
                        yield Ok(StreamChunk::Final(FinalResponse {
                            usage: Some(usage_from_metadata(usage)),
                        }));
                    }
                }
                _ => {}
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_tool_input_becomes_empty_object() {
        let chunk = finish_tool_call(ToolCallState {
            id: "tc-1".to_owned(),
            name: "list_docs".to_owned(),
            input_json: String::new(),
        })
        .expect("finish tool call");
        let StreamChunk::ToolCall(call) = chunk else {
            panic!("expected tool call chunk");
        };
        assert_eq!(call.id, "tc-1");
        assert_eq!(call.function.name, "list_docs");
        assert_eq!(call.function.arguments, serde_json::json!({}));
    }

    #[test]
    fn malformed_tool_input_is_a_transient_error() {
        let result = finish_tool_call(ToolCallState {
            id: "tc-3".to_owned(),
            name: "broken".to_owned(),
            input_json: "{not json".to_owned(),
        });
        // Fine-grained tool streaming skips server-side validation, so a
        // parse failure is retryable, not fatal.
        let err = result.expect_err("malformed input must error");
        assert_eq!(err.class(), ErrorClass::Transient);
        assert!(
            err.to_string().contains("broken"),
            "error should name the tool: {err}"
        );
    }

    #[test]
    fn signed_empty_reasoning_segment_is_kept() {
        // Later segments' signatures may be bound to this one, so it must
        // survive even without text.
        let chunk = signed_reasoning(String::new(), Some("sig".to_owned()))
            .expect("signed segment must be kept");
        let StreamChunk::Reasoning(r) = chunk else {
            panic!("expected reasoning chunk");
        };
        assert_eq!(r.first_signature(), Some("sig"));
        assert_eq!(r.first_text(), Some(""));
    }

    #[test]
    fn unsigned_empty_reasoning_segment_is_dropped() {
        assert!(signed_reasoning(String::new(), None).is_none());
    }

    #[test]
    fn usage_maps_cache_read_tokens() {
        let usage = usage_from_metadata(
            bedrock::TokenUsage::builder()
                .input_tokens(100)
                .output_tokens(50)
                .total_tokens(150)
                .cache_read_input_tokens(30)
                .build()
                .expect("build TokenUsage"),
        );
        assert_eq!(usage.input_tokens, 100);
        assert_eq!(usage.output_tokens, 50);
        assert_eq!(usage.total_tokens, 150);
        assert_eq!(usage.cached_input_tokens, 30);
    }
}
