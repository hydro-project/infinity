//! What we know about models that the Bedrock API does not tell us: context
//! windows, output ceilings and a few capabilities.
//!
//! The data is `model-info.json` in this crate, a verbatim copy of
//! [`shared/model-info.json`](https://github.com/strands-agents/harness-sdk/blob/main/shared/model-info.json)
//! from the Strands Agents harness SDK (Apache-2.0). To update it, copy the
//! upstream file over ours; only the fields read here matter, the rest are
//! ignored.

use std::collections::HashMap;
use std::sync::LazyLock;

use serde::Deserialize;

const MODEL_INFO_JSON: &str = include_str!("../model-info.json");

/// Context window assumed for a model whose window the data does not give.
///
/// Deliberately not the data file's own `defaults.limits.contextWindow`
/// (200k): new models are almost always 1M-context, and an underestimate
/// makes the agent compact far too early, while an overestimate is caught
/// by context-overflow recovery.
pub(crate) const DEFAULT_CONTEXT_WINDOW: u64 = 1_000_000;

/// Output limit assumed for a model the data does not list at all.
///
/// Without one, Bedrock applies the model's own (often small) default and
/// replies get cut off. 128k is the limit Bedrock reports for current
/// models (Claude, GPT, Kimi, GLM, …); a higher value is rejected outright
/// for models whose limit is lower. Models the data lists *without* an
/// output limit keep Bedrock's default, since some of them (e.g. Nova 2
/// Lite, 65535) have a lower ceiling.
pub(crate) const DEFAULT_MAX_OUTPUT_TOKENS: u64 = 128_000;

#[derive(Deserialize)]
struct ModelInfoData {
    models: HashMap<String, ModelInfo>,
}

/// One model's entry. Every field is optional; `None` means unknown.
#[derive(Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ModelInfo {
    #[serde(default)]
    pub limits: ModelLimits,
    #[serde(default)]
    pub capabilities: ModelCapabilities,
}

#[derive(Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ModelLimits {
    pub context_window: Option<u64>,
    pub max_output_tokens: Option<u64>,
}

#[derive(Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ModelCapabilities {
    /// The effort level the vendor's own harness runs the model at. Present
    /// only for models that take an effort / adaptive-thinking setting.
    pub default_effort: Option<String>,
    /// MIME types accepted in user-message media blocks. `None` means every
    /// type; an empty list means text only.
    pub accepted_mime_types: Option<Vec<String>>,
}

impl ModelInfo {
    /// Whether the model takes image input, per `acceptedMimeTypes`.
    pub fn accepts_images(&self) -> bool {
        match &self.capabilities.accepted_mime_types {
            None => true,
            Some(types) => types.iter().any(|t| t.starts_with("image/")),
        }
    }
}

static DATA: LazyLock<ModelInfoData> = LazyLock::new(|| {
    serde_json::from_str(MODEL_INFO_JSON).expect("bug: embedded model-info.json is invalid")
});

/// The context window for a model id, or [`DEFAULT_CONTEXT_WINDOW`] when
/// unknown.
pub(crate) fn context_window(model_id: &str) -> u64 {
    lookup(model_id)
        .and_then(|i| i.limits.context_window)
        .unwrap_or(DEFAULT_CONTEXT_WINDOW)
}

/// The default `max_tokens` for a model id: its output limit when the data
/// lists the model, [`DEFAULT_MAX_OUTPUT_TOKENS`] when it does not.
pub(crate) fn max_output_tokens(model_id: &str) -> Option<u64> {
    match lookup(model_id) {
        Some(info) => info.limits.max_output_tokens,
        None => Some(DEFAULT_MAX_OUTPUT_TOKENS),
    }
}

/// Find the entry for a model id.
///
/// Same rule as the Strands SDKs: try the id as given, then without a
/// trailing Bedrock version suffix (`-v1:0`), then without a trailing date
/// (`-20260401`, `@20251001`, `-2026-03-05`), then with each leading
/// `provider/` segment removed in turn, then with each leading dot-separated
/// segment removed in turn. So `global.anthropic.claude-opus-5-5`,
/// `us.anthropic.claude-opus-5-5-20260401-v1:0` and `claude-opus-5-5` all
/// resolve to the one `claude-opus-5-5` entry.
pub(crate) fn lookup(model_id: &str) -> Option<&'static ModelInfo> {
    let models = &DATA.models;
    let mut candidate = model_id;
    loop {
        let unversioned = strip_version_suffix(candidate);
        let keys = [candidate, unversioned, strip_date_suffix(unversioned)];
        if let Some(info) = keys.iter().find_map(|key| models.get(*key)) {
            return Some(info);
        }
        // A `provider/` prefix goes before any dot, so the dot in
        // `openai/gpt-5.6` does not split the model name.
        let (_, rest) = candidate
            .split_once('/')
            .or_else(|| candidate.split_once('.'))?;
        candidate = rest;
    }
}

fn all_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// Strip a trailing Bedrock version suffix (`-v1:0`, `-v2`, `-1:0`).
fn strip_version_suffix(model_id: &str) -> &str {
    let Some((head, tail)) = model_id.rsplit_once('-') else {
        return model_id;
    };
    let is_version = match tail.strip_prefix('v') {
        Some(version) => match version.split_once(':') {
            Some((major, minor)) => all_digits(major) && all_digits(minor),
            None => all_digits(version),
        },
        None => tail
            .split_once(':')
            .is_some_and(|(major, minor)| all_digits(major) && all_digits(minor)),
    };
    if is_version { head } else { model_id }
}

/// Strip a trailing snapshot date (`-20260401`, `@20251001`, `-2026-03-05`).
fn strip_date_suffix(model_id: &str) -> &str {
    let bytes = model_id.as_bytes();
    // `d` is one ASCII digit.
    for shape in [&b"dddddddd"[..], b"dddd-dd-dd"] {
        let Some(start) = bytes.len().checked_sub(shape.len() + 1) else {
            continue;
        };
        let dated = matches!(bytes[start], b'-' | b'@')
            && bytes[start + 1..].iter().zip(shape).all(|(byte, want)| {
                if *want == b'd' {
                    byte.is_ascii_digit()
                } else {
                    byte == want
                }
            });
        if dated {
            return &model_id[..start];
        }
    }
    model_id
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_bedrock_ids_to_their_entry() {
        let entry = lookup("claude-opus-5-5").expect("entry");
        for id in [
            "anthropic.claude-opus-5-5",
            "global.anthropic.claude-opus-5-5",
            "us.anthropic.claude-opus-5-5-20260401-v1:0",
            "arn:aws:bedrock:us-west-2:123:inference-profile/global.anthropic.claude-opus-5-5",
        ] {
            assert!(std::ptr::eq(lookup(id).expect(id), entry), "{id}");
        }
        assert_eq!(
            lookup("global.anthropic.claude-opus-4-6-v1")
                .expect("opus 4.6")
                .limits
                .context_window,
            Some(1_000_000)
        );
        // Bedrock-specific entries win over the vendor-hosted ones.
        assert_eq!(
            lookup("global.openai.gpt-oss-120b-1:0")
                .expect("gpt-oss")
                .limits
                .context_window,
            Some(128_000)
        );
    }

    #[test]
    fn unknown_ids_resolve_to_nothing() {
        assert_eq!(lookup("global.unknown.model-v1:0"), None);
        assert_eq!(lookup(""), None);
    }

    #[test]
    fn version_and_date_suffixes_strip_only_their_exact_forms() {
        assert_eq!(strip_version_suffix("model-v1:0"), "model");
        assert_eq!(strip_version_suffix("model-v2"), "model");
        assert_eq!(strip_version_suffix("model-1:0"), "model");
        assert_eq!(strip_version_suffix("model-1"), "model-1");
        assert_eq!(strip_version_suffix("model-v1:"), "model-v1:");
        assert_eq!(strip_date_suffix("model-20260401"), "model");
        assert_eq!(strip_date_suffix("model@20251001"), "model");
        assert_eq!(strip_date_suffix("model-2026-03-05"), "model");
        assert_eq!(strip_date_suffix("model-2026040"), "model-2026040");
        assert_eq!(strip_date_suffix("é20260401"), "é20260401");
    }
}
