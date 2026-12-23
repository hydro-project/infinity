//! AWS Bedrock implementations of the [`ModelProvider`] trait, built directly
//! on the official `aws-sdk-bedrockruntime` Converse API.
//!
//! * [`BedrockProvider`] discovers its models from the Bedrock API (global
//!   cross-region inference profiles).
//! * [`BedrockModelProvider`] serves one explicitly chosen model without
//!   calling the Bedrock control plane.
//!
//! Both share the same invocation path. Since Bedrock does not report token
//! limits, context windows and output limits come from the bundled
//! `model-info.json` (shared with the Strands Agents SDKs).
//!
//! The providers handle all Bedrock-specific request parameters internally:
//! per-model `additional_model_request_fields` (e.g. anthropic thinking
//! configuration and beta flags), per-model max output token limits, and
//! prompt caching (a cache point is appended to the last message of every
//! request). Callers only deal in plain
//! [`CompletionRequest`]s.

mod catalog;
mod convert;
mod model_info;
mod stream;

use async_trait::async_trait;
use aws_sdk_bedrockruntime::error::{DisplayErrorContext, ProvideErrorMetadata, SdkError};
use infinity_provider_protocol::{
    CompletionError, CompletionRequest, ErrorClass, ModelEntry, ModelProvider, ModelStream,
};
use tokio::sync::OnceCell;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// How long to wait for Bedrock to accept a `ConverseStream` request before
/// giving up. Bedrock occasionally black-holes a request (it neither
/// responds nor fails); classifying the timeout as [`ErrorClass::Transient`]
/// lets the caller retry. This deliberately only covers request
/// *initiation* — once a response stream is live it is never artificially
/// cut off by us.
const REQUEST_INITIATION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Anthropic beta flag enabling fine-grained tool streaming. Without it the
/// backend buffers and validates each tool-input parameter server-side
/// before streaming it back, so a large tool call produces a long silent
/// gap after the tool-use block starts — long enough for Bedrock's stream
/// watchdog to kill the request with a `ModelTimeoutException`. With the
/// flag, input fragments stream as they are generated and the stream never
/// goes idle. The modern per-tool `eager_input_streaming` field replaces
/// this header on the Anthropic-native API, but Bedrock's Converse
/// `ToolSpecification` does not model it (checked through
/// aws-sdk-bedrockruntime 1.145.0 — only `strict` has been added), so the
/// legacy header is the only Bedrock-expressible mechanism; switch to the
/// per-tool field in `convert::tool_config` once the SDK exposes it. The
/// header is incompatible only with computer-use/browser-use system
/// toolsets, which this provider never emits.
///
/// Trade-off: streamed fragments are not validated server-side, so the
/// accumulated tool input may not parse — see `finish_tool_call` in
/// `stream.rs` for how that is classified.
const FINE_GRAINED_TOOL_STREAMING_BETA: &str = "fine-grained-tool-streaming-2025-05-14";

/// Anthropic beta flag enabling the 1M-token context window.
const CONTEXT_1M_BETA: &str = "context-1m-2025-08-07";

/// Extract a useful message from an AWS SDK error: the service error message
/// when present (the SDK's plain `Display` omits it), otherwise the full
/// error chain.
pub(crate) fn sdk_error_message<E, R>(err: &SdkError<E, R>) -> String
where
    E: ProvideErrorMetadata + std::error::Error + 'static,
    R: std::fmt::Debug,
{
    match err.message() {
        Some(message) => message.to_owned(),
        None => DisplayErrorContext(err).to_string(),
    }
}

/// Classify a Bedrock error into the retry classification declared to
/// callers, from the service error code (when the failure reached the
/// service) and the error message.
///
/// The message heuristics live *here*, in the provider — the agent runtime
/// only ever sees the resulting [`ErrorClass`].
pub(crate) fn classify_bedrock_error(code: Option<&str>, message: &str) -> ErrorClass {
    let msg = message.to_ascii_lowercase();
    if matches!(
        code,
        Some("ThrottlingException" | "ServiceQuotaExceededException")
    ) || msg.contains("please wait before trying again")
        || msg.contains("too many requests")
        || msg.contains("please try again")
    {
        return ErrorClass::Throttled;
    }
    // Context overflow: Bedrock reports it as a ValidationException
    // ("Input is too long for requested model."), anthropic models as
    // "input length and `max_tokens` exceed context limit".
    if msg.contains("too long")
        || msg.contains("too large")
        || msg.contains("input length")
        || (msg.contains("exceed") && msg.contains("context"))
    {
        return ErrorClass::ContextOverflow;
    }
    if matches!(
        code,
        Some(
            "InternalServerException"
                | "ServiceUnavailableException"
                | "ModelTimeoutException"
                | "ModelNotReadyException"
                | "ModelStreamErrorException"
                | "ModelErrorException"
        )
    ) || msg.contains("unexpected end of stream")
        || msg.contains("unexpected error when processing the request")
        || msg.contains("unexpected error during processing")
        || msg.contains("try your request again")
        || msg.contains("is unable to process your request")
    {
        return ErrorClass::Transient;
    }
    ErrorClass::Fatal
}

/// Classify a full [`SdkError`]: service errors go through
/// [`classify_bedrock_error`]; transport-level failures (dispatch, timeout,
/// unparsable response) are transient; request construction failures are
/// ours and fatal.
pub(crate) fn classify_sdk_error<E, R>(err: &SdkError<E, R>) -> ErrorClass
where
    E: ProvideErrorMetadata + std::error::Error + 'static,
    R: std::fmt::Debug,
{
    match err {
        SdkError::ConstructionFailure(_) => ErrorClass::Fatal,
        SdkError::TimeoutError(_) | SdkError::DispatchFailure(_) | SdkError::ResponseError(_) => {
            ErrorClass::Transient
        }
        _ => classify_bedrock_error(err.code(), &sdk_error_message(err)),
    }
}

/// Convert an [`SdkError`] into a classified [`CompletionError`].
pub(crate) fn completion_error<E, R>(err: &SdkError<E, R>) -> CompletionError
where
    E: ProvideErrorMetadata + std::error::Error + 'static,
    R: std::fmt::Debug,
{
    CompletionError::provider(classify_sdk_error(err), sdk_error_message(err))
}

/// Anthropic models with a context window above this need the
/// [`CONTEXT_1M_BETA`] flag to use it.
const STANDARD_ANTHROPIC_CONTEXT_WINDOW: u64 = 200_000;

/// Per-model invocation parameters that stay internal to this crate.
#[derive(Debug, Clone, Default, PartialEq)]
struct ModelParams {
    /// Default `max_tokens` when the request does not set one.
    max_output_tokens: Option<u64>,
    /// Extra `additional_model_request_fields` merged into every request.
    additional_request_params: Option<serde_json::Value>,
}

/// Derive a model's invocation parameters from its model info. Only
/// anthropic models get extra request fields:
///
/// * fine-grained tool streaming, always (see
///   [`FINE_GRAINED_TOOL_STREAMING_BETA`]);
/// * the 1M-context beta when the model's context window (including the
///   1M default for models the data does not list) exceeds 200k, so the
///   advertised window is actually usable;
/// * adaptive thinking with summarized display when the model takes an
///   effort setting (`capabilities.defaultEffort`), which is exactly the
///   models that support adaptive thinking — or when the data does not
///   list the model at all, since unlisted models are new ones (like the
///   1M context and 128k output defaults).
fn model_params(model_id: &str) -> ModelParams {
    let info = model_info::lookup(model_id);
    let max_output_tokens = model_info::max_output_tokens(model_id);
    if !model_id.contains("anthropic.") {
        return ModelParams {
            max_output_tokens,
            additional_request_params: None,
        };
    }

    let mut betas = Vec::new();
    if model_info::context_window(model_id) > STANDARD_ANTHROPIC_CONTEXT_WINDOW {
        betas.push(CONTEXT_1M_BETA);
    }
    betas.push(FINE_GRAINED_TOOL_STREAMING_BETA);
    let mut params = serde_json::json!({ "anthropic_beta": betas });
    if info.is_none_or(|i| i.capabilities.default_effort.is_some()) {
        params["thinking"] = serde_json::json!({
            "type": "adaptive",
            "display": "summarized"
        });
    }
    ModelParams {
        max_output_tokens,
        additional_request_params: Some(params),
    }
}

/// Build a [`ModelEntry`] for a model id from the model info alone (no
/// Bedrock API call).
fn entry_from_model_info(model_id: &str) -> ModelEntry {
    let info = model_info::lookup(model_id);
    ModelEntry {
        model_id: model_id.to_owned(),
        display_name: model_id.to_owned(),
        context_window: model_info::context_window(model_id) as usize,
        max_output_tokens: model_info::max_output_tokens(model_id),
        supports_image_input: info.is_some_and(|i| i.accepts_images()),
    }
}

async fn load_aws_config() -> aws_config::SdkConfig {
    aws_config::defaults(aws_config::BehaviorVersion::latest())
        .load()
        .await
}

/// A lazily-created Bedrock runtime client, so constructors stay
/// synchronous (AWS config loading is async).
struct RuntimeClient(OnceCell<aws_sdk_bedrockruntime::Client>);

impl RuntimeClient {
    async fn get(&self) -> &aws_sdk_bedrockruntime::Client {
        self.0
            .get_or_init(|| async { aws_sdk_bedrockruntime::Client::new(&load_aws_config().await) })
            .await
    }
}

/// [`ModelProvider`] that discovers its models from Bedrock: every active
/// global cross-region inference profile (`global.*`) whose model takes
/// text and streams text, e.g. Claude, GPT and Nova models.
///
/// Bedrock does not report token limits, so context windows and output
/// limits come from the bundled model info (`model-info.json`, shared with
/// the Strands Agents SDKs); models it does not list get a default context
/// window and no output limit.
///
/// Listing calls `bedrock:ListInferenceProfiles` and
/// `bedrock:ListFoundationModels` once; the result is cached. To use a
/// single, known model without any listing, see [`BedrockModelProvider`].
pub struct BedrockProvider {
    runtime: RuntimeClient,
    control: OnceCell<aws_sdk_bedrock::Client>,
    catalog: OnceCell<Vec<ModelEntry>>,
}

impl BedrockProvider {
    /// Create a provider using AWS configuration from the environment
    /// (region, credentials, profiles — the standard AWS lookup chain).
    pub fn from_env() -> Self {
        Self {
            runtime: RuntimeClient(OnceCell::new()),
            control: OnceCell::new(),
            catalog: OnceCell::new(),
        }
    }

    /// Create a provider from existing Bedrock runtime (invocation) and
    /// control-plane (model listing) clients.
    pub fn new(runtime: aws_sdk_bedrockruntime::Client, control: aws_sdk_bedrock::Client) -> Self {
        Self {
            runtime: RuntimeClient(OnceCell::from(runtime)),
            control: OnceCell::from(control),
            catalog: OnceCell::new(),
        }
    }

    async fn control(&self) -> &aws_sdk_bedrock::Client {
        self.control
            .get_or_init(|| async { aws_sdk_bedrock::Client::new(&load_aws_config().await) })
            .await
    }
}

#[async_trait]
impl ModelProvider for BedrockProvider {
    async fn list_models(&self) -> Result<Vec<ModelEntry>, BoxError> {
        let catalog = self
            .catalog
            .get_or_try_init(|| async { catalog::discover(self.control().await).await })
            .await?;
        Ok(catalog.clone())
    }

    /// Invoke any Bedrock model id or inference profile, listed or not.
    async fn invoke_model(
        &self,
        model_id: &str,
        request: CompletionRequest,
    ) -> Result<ModelStream, CompletionError> {
        let prepared = prepare_request(model_id, &model_params(model_id), request)?;
        converse_stream(self.runtime.get().await, prepared).await
    }
}

/// [`ModelProvider`] for one explicitly chosen Bedrock model. It never calls
/// the Bedrock control plane, so it needs only invocation permissions —
/// useful when the model is fixed (e.g. in a Lambda).
///
/// [`list_models`](ModelProvider::list_models) returns the single
/// configured entry; [`invoke_model`](ModelProvider::invoke_model) rejects
/// any other model id.
pub struct BedrockModelProvider {
    runtime: RuntimeClient,
    entry: ModelEntry,
    params: ModelParams,
}

impl BedrockModelProvider {
    /// Create a provider for `model_id` (a model id or inference profile
    /// id, e.g. `global.anthropic.claude-sonnet-4-6`) using AWS
    /// configuration from the environment. The entry and request parameters
    /// are derived from the bundled model info, as [`BedrockProvider`] does;
    /// override them with [`with_entry`](Self::with_entry) and
    /// [`with_additional_request_params`](Self::with_additional_request_params).
    pub fn from_env(model_id: impl Into<String>) -> Self {
        Self::with_client(RuntimeClient(OnceCell::new()), model_id.into())
    }

    /// Like [`from_env`](Self::from_env), with an existing runtime client.
    pub fn new(client: aws_sdk_bedrockruntime::Client, model_id: impl Into<String>) -> Self {
        Self::with_client(RuntimeClient(OnceCell::from(client)), model_id.into())
    }

    fn with_client(runtime: RuntimeClient, model_id: String) -> Self {
        Self {
            runtime,
            params: model_params(&model_id),
            entry: entry_from_model_info(&model_id),
        }
    }

    /// Replace the model's catalog entry (context window, output limit,
    /// image support, display name). The entry's `model_id` is the Bedrock
    /// model id that gets invoked.
    pub fn with_entry(mut self, entry: ModelEntry) -> Self {
        self.params.max_output_tokens = entry.max_output_tokens;
        self.entry = entry;
        self
    }

    /// Replace the `additional_model_request_fields` sent with every
    /// request (e.g. anthropic thinking configuration and beta flags).
    pub fn with_additional_request_params(mut self, params: Option<serde_json::Value>) -> Self {
        self.params.additional_request_params = params;
        self
    }

    /// The model's catalog entry.
    pub fn entry(&self) -> &ModelEntry {
        &self.entry
    }
}

#[async_trait]
impl ModelProvider for BedrockModelProvider {
    async fn list_models(&self) -> Result<Vec<ModelEntry>, BoxError> {
        Ok(vec![self.entry.clone()])
    }

    async fn invoke_model(
        &self,
        model_id: &str,
        request: CompletionRequest,
    ) -> Result<ModelStream, CompletionError> {
        if model_id != self.entry.model_id {
            return Err(CompletionError::provider(
                ErrorClass::Fatal,
                format!(
                    "this provider only serves model '{}', not '{model_id}'",
                    self.entry.model_id
                ),
            ));
        }
        let prepared = prepare_request(model_id, &self.params, request)?;
        converse_stream(self.runtime.get().await, prepared).await
    }
}

/// The fully resolved parameters for one Bedrock invocation, separated from
/// the send so the request assembly is unit-testable.
struct PreparedRequest {
    bedrock_model_id: String,
    system: Option<Vec<aws_sdk_bedrockruntime::types::SystemContentBlock>>,
    messages: Vec<aws_sdk_bedrockruntime::types::Message>,
    tool_config: Option<aws_sdk_bedrockruntime::types::ToolConfiguration>,
    inference_config: aws_sdk_bedrockruntime::types::InferenceConfiguration,
    additional_params: Option<aws_smithy_types::Document>,
}

fn prepare_request(
    model_id: &str,
    model: &ModelParams,
    mut request: CompletionRequest,
) -> Result<PreparedRequest, CompletionError> {
    // Merge the per-model request parameters (e.g. anthropic thinking
    // config) with any caller-supplied additional params (caller wins).
    let params = match (
        model.additional_request_params.clone(),
        request.additional_params.take(),
    ) {
        (Some(mut base), Some(caller)) => {
            merge_params(&mut base, &caller);
            Some(base)
        }
        (base, caller) => base.or(caller),
    };

    let max_tokens = request.max_tokens.or(model.max_output_tokens);

    let mut messages = convert::messages(request.chat_history)?;
    // Prompt caching: cache everything up to (and including) the last
    // message, so the shared history prefix is reused across calls.
    convert::append_cache_point(&mut messages);

    Ok(PreparedRequest {
        bedrock_model_id: model_id.to_owned(),
        system: request.preamble.map(|preamble| {
            vec![aws_sdk_bedrockruntime::types::SystemContentBlock::Text(
                preamble,
            )]
        }),
        messages,
        tool_config: convert::tool_config(&request.tools)?,
        inference_config: aws_sdk_bedrockruntime::types::InferenceConfiguration::builder()
            .set_max_tokens(max_tokens.map(|t| t.min(i32::MAX as u64) as i32))
            .build(),
        additional_params: params.map(convert::json_to_document),
    })
}

/// Send a prepared `ConverseStream` request and convert the response stream.
async fn converse_stream(
    client: &aws_sdk_bedrockruntime::Client,
    prepared: PreparedRequest,
) -> Result<ModelStream, CompletionError> {
    let send = client
        .converse_stream()
        .model_id(prepared.bedrock_model_id)
        .set_system(prepared.system)
        .set_messages(Some(prepared.messages))
        .set_tool_config(prepared.tool_config)
        .set_inference_config(Some(prepared.inference_config))
        .set_additional_model_request_fields(prepared.additional_params)
        .send();

    // Guard request *initiation* only (see REQUEST_INITIATION_TIMEOUT);
    // the returned stream itself is never timed out.
    let response = tokio::time::timeout(REQUEST_INITIATION_TIMEOUT, send)
        .await
        .map_err(|_| {
            tracing::error!(
                "Bedrock ConverseStream request initiation timed out after {:?}",
                REQUEST_INITIATION_TIMEOUT
            );
            CompletionError::provider(
                ErrorClass::Transient,
                format!(
                    "timed out waiting {}s for Bedrock to accept the request",
                    REQUEST_INITIATION_TIMEOUT.as_secs()
                ),
            )
        })?
        .map_err(|e| {
            tracing::error!(error = %DisplayErrorContext(&e), "Bedrock ConverseStream SDK error");
            completion_error(&e)
        })?;

    Ok(stream::convert_stream(response))
}

/// Shallow-merge `extra`'s top-level keys into `base` (extra wins).
fn merge_params(base: &mut serde_json::Value, extra: &serde_json::Value) {
    if let (Some(base_obj), Some(extra_obj)) = (base.as_object_mut(), extra.as_object()) {
        for (k, v) in extra_obj {
            base_obj.insert(k.clone(), v.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use infinity_provider_protocol::Message;

    fn request(prompt: &str) -> CompletionRequest {
        CompletionRequest {
            preamble: Some("system".to_owned()),
            chat_history: vec![Message::user(prompt)],
            tools: vec![],
            max_tokens: None,
            additional_params: None,
        }
    }

    #[test]
    fn caller_params_win_in_merge() {
        let model = "global.anthropic.claude-sonnet-4-6";
        let mut req = request("hi");
        req.additional_params = Some(serde_json::json!({
            "thinking": { "type": "disabled" },
            "custom": 1,
        }));
        let prepared = prepare_request(model, &model_params(model), req).expect("prepare");
        let aws_smithy_types::Document::Object(obj) =
            prepared.additional_params.expect("params set")
        else {
            panic!("expected object params");
        };
        // Caller override replaced the per-model thinking config.
        assert_eq!(
            obj.get("thinking"),
            Some(&convert::json_to_document(
                serde_json::json!({ "type": "disabled" })
            ))
        );
        assert!(obj.contains_key("custom"));
    }

    #[test]
    fn caller_max_tokens_wins_over_model_default() {
        let model = "global.anthropic.claude-sonnet-4-6";
        let mut req = request("hi");
        req.max_tokens = Some(1000);
        let prepared = prepare_request(model, &model_params(model), req).expect("prepare");
        assert_eq!(prepared.inference_config.max_tokens, Some(1000));
    }

    // ── Error classification ──
    //
    // Classification is mostly string/code matching against real Bedrock
    // responses, so asserting the match table here would be tautological.
    // The real assertions live in `tests/live.rs` (feature `live-tests`),
    // which classifies actual Bedrock service errors using local AWS
    // credentials.

    /// A black-holed `ConverseStream` request must fail with a transient
    /// (retryable) error after the initiation timeout instead of hanging
    /// forever. Uses a Bedrock client whose HTTP connector never responds.
    #[tokio::test(start_paused = true)]
    async fn request_initiation_times_out_with_transient_error() {
        #[derive(Debug)]
        struct NeverRespond;
        impl aws_smithy_runtime_api::client::http::HttpConnector for NeverRespond {
            fn call(
                &self,
                _request: aws_smithy_runtime_api::client::orchestrator::HttpRequest,
            ) -> aws_smithy_runtime_api::client::http::HttpConnectorFuture {
                aws_smithy_runtime_api::client::http::HttpConnectorFuture::new(
                    std::future::pending(),
                )
            }
        }
        impl aws_smithy_runtime_api::client::http::HttpClient for NeverRespond {
            fn http_connector(
                &self,
                _settings: &aws_smithy_runtime_api::client::http::HttpConnectorSettings,
                _components: &aws_smithy_runtime_api::client::runtime_components::RuntimeComponents,
            ) -> aws_smithy_runtime_api::client::http::SharedHttpConnector {
                aws_smithy_runtime_api::client::http::SharedHttpConnector::new(NeverRespond)
            }
        }

        let config = aws_sdk_bedrockruntime::Config::builder()
            .behavior_version(aws_config::BehaviorVersion::latest())
            .region(aws_sdk_bedrockruntime::config::Region::new("us-east-1"))
            .credentials_provider(aws_sdk_bedrockruntime::config::Credentials::for_tests())
            .http_client(NeverRespond)
            .build();
        let provider = BedrockModelProvider::new(
            aws_sdk_bedrockruntime::Client::from_conf(config),
            "global.anthropic.claude-sonnet-4-6",
        );

        let started = tokio::time::Instant::now();
        let Err(err) = provider
            .invoke_model("global.anthropic.claude-sonnet-4-6", request("hi"))
            .await
        else {
            panic!("black-holed request must time out")
        };
        assert_eq!(err.class(), ErrorClass::Transient);
        assert!(
            err.to_string().contains("timed out"),
            "unexpected message: {err}"
        );
        // The timeout must be the initiation timeout, not some other layer.
        assert!(started.elapsed() >= REQUEST_INITIATION_TIMEOUT);
    }
}
