//! Give a model a hard problem and check that it reasons, logging how the
//! reasoning arrives (streamed in many deltas, or summarized into one chunk
//! at the end).
//!
//! ```sh
//! cargo run -p infinity-provider-bedrock --example reasoning -- [MODEL_ID]
//! ```
//!
//! `MODEL_ID` defaults to `global.anthropic.claude-opus-5-6`. The request
//! sets no thinking parameters, so this checks the provider's defaults.

use std::time::Instant;

use futures_util::StreamExt;
use infinity_provider_bedrock::BedrockProvider;
use infinity_provider_protocol::{
    CompletionRequest, Message, ModelProvider, ReasoningContent, StreamChunk,
};

const DEFAULT_MODEL: &str = "global.anthropic.claude-opus-5-6";

const PROBLEM: &str = "Compute 7^2026 mod 1000003 (1000003 is prime). \
    Work it out carefully by hand, then give only the final number.";

#[tokio::main]
async fn main() {
    let model = std::env::args()
        .nth(1)
        .unwrap_or_else(|| DEFAULT_MODEL.to_owned());
    println!("model: {model}");

    let request = CompletionRequest {
        preamble: None,
        chat_history: vec![Message::user(PROBLEM)],
        tools: vec![],
        max_tokens: None,
        additional_params: None,
    };

    let start = Instant::now();
    let mut stream = BedrockProvider::from_env()
        .invoke_model(&model, request)
        .await
        .expect("invoke model");

    let mut deltas = Vec::new(); // (seconds since start, chars) per delta
    let mut first_text_at = None;
    let mut blocks = Vec::new(); // completed reasoning blocks
    let mut text = String::new();
    while let Some(chunk) = stream.next().await {
        let at = start.elapsed().as_secs_f64();
        match chunk.expect("stream chunk") {
            StreamChunk::ReasoningDelta { text, .. } => deltas.push((at, text.chars().count())),
            StreamChunk::Reasoning(reasoning) => blocks.push((at, reasoning)),
            StreamChunk::Text(t) => {
                first_text_at.get_or_insert(at);
                text.push_str(&t);
            }
            StreamChunk::Final(f) => println!("usage: {:?}", f.usage),
            _ => {}
        }
    }
    let total = start.elapsed().as_secs_f64();

    println!("\n== reasoning deltas: {}", deltas.len());
    if let (Some(first), Some(last)) = (deltas.first(), deltas.last()) {
        let chars: usize = deltas.iter().map(|(_, n)| n).sum();
        let largest = deltas.iter().map(|(_, n)| *n).max().unwrap_or(0);
        println!(
            "   {chars} chars, first at {:.1}s, last at {:.1}s, largest delta {largest} chars",
            first.0, last.0
        );
        if deltas.len() == 1 {
            println!("   -> summary arrived as a single chunk");
        }
    }

    println!("== reasoning blocks: {}", blocks.len());
    for (at, block) in &blocks {
        for content in &block.content {
            if let ReasoningContent::Text { text, signature } = content {
                println!(
                    "   at {at:.1}s: {} chars, signed: {}",
                    text.chars().count(),
                    signature.is_some()
                );
            }
        }
    }

    println!(
        "== answer (first text at {}, done at {total:.1}s):\n{}",
        first_text_at.map_or("-".to_owned(), |t| format!("{t:.1}s")),
        text.trim()
    );

    let signed = blocks.iter().any(|(_, b)| b.first_signature().is_some());
    assert!(signed, "expected at least one signed reasoning block");
    assert!(!text.trim().is_empty(), "expected an answer");
    println!("\nOK: the model reasoned and answered");
}
