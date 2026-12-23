//! Model discovery for [`BedrockProvider`](crate::BedrockProvider): the
//! catalog is every active, system-defined **global** inference profile
//! (`global.*`) whose underlying foundation model takes text in and streams
//! text out.
//!
//! The Bedrock API says which models exist and what they take as input, but
//! not their token limits; those come from [`crate::model_info`].

use std::cmp::Ordering;
use std::collections::HashMap;

use aws_sdk_bedrock::types::{
    FoundationModelLifecycleStatus, FoundationModelSummary, InferenceProfileStatus,
    InferenceProfileSummary, InferenceProfileType, ModelModality,
};
use infinity_provider_protocol::ModelEntry;

use crate::BoxError;

/// Prefix of global cross-region inference profile ids.
const GLOBAL_PROFILE_PREFIX: &str = "global.";

/// Fetch the global inference profiles and foundation models from Bedrock
/// and build the catalog from them.
pub(crate) async fn discover(
    client: &aws_sdk_bedrock::Client,
) -> Result<Vec<ModelEntry>, BoxError> {
    let mut profiles = Vec::new();
    let mut next_token = None;
    loop {
        let page = client
            .list_inference_profiles()
            .type_equals(InferenceProfileType::SystemDefined)
            .set_next_token(next_token)
            .send()
            .await
            .map_err(|e| {
                format!(
                    "ListInferenceProfiles failed: {}",
                    crate::sdk_error_message(&e)
                )
            })?;
        profiles.extend(page.inference_profile_summaries().iter().cloned());
        match page.next_token() {
            Some(token) if !token.is_empty() => next_token = Some(token.to_owned()),
            _ => break,
        }
    }

    let foundation_models = client
        .list_foundation_models()
        .send()
        .await
        .map_err(|e| {
            format!(
                "ListFoundationModels failed: {}",
                crate::sdk_error_message(&e)
            )
        })?
        .model_summaries()
        .to_vec();

    Ok(build_catalog(&profiles, &foundation_models))
}

/// Build the catalog from the listed profiles and foundation models.
///
/// Entries are ordered by display name, with newer versions of the same
/// model family first (so `Claude Opus 5.5` precedes `Claude Opus 4.8`);
/// the first entry is the provider's default.
pub(crate) fn build_catalog(
    profiles: &[InferenceProfileSummary],
    foundation_models: &[FoundationModelSummary],
) -> Vec<ModelEntry> {
    let by_id: HashMap<&str, &FoundationModelSummary> = foundation_models
        .iter()
        .map(|m| (m.model_id(), m))
        .collect();

    let mut entries: Vec<ModelEntry> = profiles
        .iter()
        .filter(|p| {
            p.inference_profile_id().starts_with(GLOBAL_PROFILE_PREFIX)
                && *p.status() == InferenceProfileStatus::Active
        })
        .filter_map(|profile| {
            let profile_id = profile.inference_profile_id();
            let Some(model) = underlying_model(profile, &by_id) else {
                tracing::debug!(
                    profile_id,
                    "skipping profile with no known foundation model"
                );
                return None;
            };
            if !is_streaming_text_model(model) {
                tracing::debug!(profile_id, "skipping non-text or non-streaming model");
                return None;
            }
            Some(entry(profile, model))
        })
        .collect();

    entries.sort_by(|a, b| version_aware_cmp(&a.display_name, &b.display_name));
    entries
}

/// Resolve the foundation model behind a profile: from the model ARNs it
/// routes to (`arn:aws:bedrock:<region>::foundation-model/<model-id>`),
/// falling back to the profile id without its `global.` prefix.
fn underlying_model<'a>(
    profile: &InferenceProfileSummary,
    by_id: &HashMap<&str, &'a FoundationModelSummary>,
) -> Option<&'a FoundationModelSummary> {
    profile
        .models()
        .iter()
        .filter_map(|m| m.model_arn())
        .filter_map(|arn| arn.rsplit_once('/').map(|(_, id)| id))
        .chain(
            profile
                .inference_profile_id()
                .strip_prefix(GLOBAL_PROFILE_PREFIX),
        )
        .find_map(|id| by_id.get(id).copied())
}

fn is_streaming_text_model(model: &FoundationModelSummary) -> bool {
    let has = |modalities: &[ModelModality], m: ModelModality| modalities.contains(&m);
    has(model.input_modalities(), ModelModality::Text)
        && has(model.output_modalities(), ModelModality::Text)
        && model.response_streaming_supported() != Some(false)
        && model
            .model_lifecycle()
            .is_none_or(|l| *l.status() != FoundationModelLifecycleStatus::Legacy)
}

fn entry(profile: &InferenceProfileSummary, model: &FoundationModelSummary) -> ModelEntry {
    let model_id = profile.inference_profile_id().to_owned();
    ModelEntry {
        display_name: model
            .model_name()
            .unwrap_or(profile.inference_profile_name())
            .to_owned(),
        context_window: crate::model_info::context_window(&model_id) as usize,
        max_output_tokens: crate::model_info::max_output_tokens(&model_id),
        supports_image_input: model.input_modalities().contains(&ModelModality::Image),
        model_id,
    }
}

/// Compare names chunk by chunk: text chunks alphabetically
/// (case-insensitive), number chunks in *descending* order, and a name that
/// continues past a shared prefix first. So newer versions sort first
/// within a family: `Claude Fable 5.2`, `Claude Fable 5`, `Claude Haiku 4.5`.
fn version_aware_cmp(a: &str, b: &str) -> Ordering {
    let (ca, cb) = (chunks(a), chunks(b));
    for (x, y) in ca.iter().zip(&cb) {
        let ord = match (x.parse::<u64>(), y.parse::<u64>()) {
            (Ok(nx), Ok(ny)) => ny.cmp(&nx),
            _ => x.to_lowercase().cmp(&y.to_lowercase()),
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    cb.len().cmp(&ca.len()).then_with(|| a.cmp(b))
}

/// Split into maximal runs of ASCII digits and non-digits.
fn chunks(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut prev_digit = None;
    for (i, c) in s.char_indices() {
        let digit = c.is_ascii_digit();
        if prev_digit.is_some_and(|p| p != digit) {
            out.push(&s[start..i]);
            start = i;
        }
        prev_digit = Some(digit);
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_sdk_bedrock::types::{FoundationModelLifecycle, InferenceProfileModel};

    fn foundation_model(
        id: &str,
        name: &str,
        input: &[ModelModality],
        output: &[ModelModality],
    ) -> FoundationModelSummary {
        FoundationModelSummary::builder()
            .model_arn(format!("arn:aws:bedrock:us-east-1::foundation-model/{id}"))
            .model_id(id)
            .model_name(name)
            .set_input_modalities(Some(input.to_vec()))
            .set_output_modalities(Some(output.to_vec()))
            .response_streaming_supported(true)
            .model_lifecycle(
                FoundationModelLifecycle::builder()
                    .status(FoundationModelLifecycleStatus::Active)
                    .build()
                    .expect("lifecycle"),
            )
            .build()
            .expect("foundation model")
    }

    fn profile(id: &str, model_ids: &[&str]) -> InferenceProfileSummary {
        let mut builder = InferenceProfileSummary::builder()
            .inference_profile_id(id)
            .inference_profile_name(format!("profile {id}"))
            .inference_profile_arn(format!(
                "arn:aws:bedrock:us-east-1:1:inference-profile/{id}"
            ))
            .status(InferenceProfileStatus::Active)
            .r#type(InferenceProfileType::SystemDefined)
            .set_models(Some(Vec::new()));
        for model_id in model_ids {
            builder = builder.models(
                InferenceProfileModel::builder()
                    .model_arn(format!(
                        "arn:aws:bedrock:us-west-2::foundation-model/{model_id}"
                    ))
                    .build(),
            );
        }
        builder.build().expect("profile")
    }

    use ModelModality::{Embedding, Image, Text};

    #[test]
    fn catalog_lists_global_text_models() {
        let fms = [
            foundation_model(
                "anthropic.claude-opus-4-6-v1",
                "Claude Opus 4.6",
                &[Text, Image],
                &[Text],
            ),
            foundation_model(
                "anthropic.claude-opus-5-5",
                "Claude Opus 5.5",
                &[Text, Image],
                &[Text],
            ),
            foundation_model("openai.gpt-oss-120b-1:0", "gpt-oss-120b", &[Text], &[Text]),
            foundation_model(
                "cohere.embed-v4:0",
                "Embed v4",
                &[Text, Image],
                &[Embedding],
            ),
            foundation_model("acme.mystery-v1:0", "Mystery", &[Text], &[Text]),
        ];
        let profiles = [
            profile(
                "global.anthropic.claude-opus-4-6-v1",
                &["anthropic.claude-opus-4-6-v1"],
            ),
            profile(
                "global.anthropic.claude-opus-5-5",
                &["anthropic.claude-opus-5-5"],
            ),
            // Regional profiles are ignored.
            profile(
                "us.anthropic.claude-opus-5-5",
                &["anthropic.claude-opus-5-5"],
            ),
            // No model ARNs: resolved by stripping `global.`.
            profile("global.openai.gpt-oss-120b-1:0", &[]),
            // Embedding models are not chat models.
            profile("global.cohere.embed-v4:0", &["cohere.embed-v4:0"]),
            profile("global.acme.mystery-v1:0", &["acme.mystery-v1:0"]),
            // Unknown foundation model: skipped.
            profile("global.acme.ghost-v1:0", &["acme.ghost-v1:0"]),
        ];

        let catalog = build_catalog(&profiles, &fms);
        let ids: Vec<&str> = catalog.iter().map(|e| e.model_id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "global.anthropic.claude-opus-5-5",
                "global.anthropic.claude-opus-4-6-v1",
                "global.openai.gpt-oss-120b-1:0",
                "global.acme.mystery-v1:0",
            ]
        );
    }

    #[test]
    fn version_aware_order_puts_newer_versions_first() {
        let mut names = vec![
            "Claude Haiku 4.5",
            "Claude Fable 5",
            "Claude Opus 4.8",
            "Claude Fable 5.2",
            "Claude Opus 5.5",
            "Claude Opus 4.10",
            "gpt-oss-20b",
            "gpt-oss-120b",
        ];
        names.sort_by(|a, b| version_aware_cmp(a, b));
        assert_eq!(
            names,
            [
                "Claude Fable 5.2",
                "Claude Fable 5",
                "Claude Haiku 4.5",
                "Claude Opus 5.5",
                "Claude Opus 4.10",
                "Claude Opus 4.8",
                "gpt-oss-120b",
                "gpt-oss-20b",
            ]
        );
    }
}
