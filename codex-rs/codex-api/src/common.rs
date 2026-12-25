use crate::error::ApiError;
use codex_protocol::ResponseUsageMetadata;
use codex_protocol::config_types::ReasoningSummary as ReasoningSummaryConfig;
use codex_protocol::config_types::Verbosity as VerbosityConfig;
use codex_protocol::models::ResponseItem;
use codex_protocol::models::ToolResultBody;
use codex_protocol::openai_models::ReasoningEffort as ReasoningEffortConfig;
use codex_protocol::protocol::ModelVerification;
use codex_protocol::protocol::RateLimitSnapshot;
use codex_protocol::protocol::TokenUsage;
use codex_protocol::protocol::TurnModerationMetadataEvent;
use codex_protocol::protocol::W3cTraceContext;
use codex_protocol::turn_input::CyberAccessProgram;
use codex_protocol::turn_input::PromptCacheTtl;
use futures::Stream;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use serde_json::value::RawValue;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use tokio::sync::mpsc;
use tokio::sync::oneshot;

#[cfg(test)]
#[path = "common_tests.rs"]
mod tests;

pub const WS_REQUEST_HEADER_TRACEPARENT_CLIENT_METADATA_KEY: &str = "ws_request_header_traceparent";
pub const WS_REQUEST_HEADER_TRACESTATE_CLIENT_METADATA_KEY: &str = "ws_request_header_tracestate";

/// Maximum outgoing Responses message size for attaching optional tool observations.
pub const MAX_RESPONSE_MESSAGE_BYTES: usize = 15 * 1024 * 1024;

/// Adds authorized connector results to the selected rows without re-encoding the ordinary request.
/// Borrowed raw JSON leaves routing field order, tool schemas, and unrelated inputs intact.
pub(crate) fn with_tool_results(
    json: &str,
    results: &[(usize, usize, Arc<ToolResultBody>)],
) -> Option<String> {
    #[derive(Deserialize)]
    struct Input<'a> {
        #[serde(borrow)]
        input: Vec<Item<'a>>,
    }
    #[derive(Deserialize)]
    struct Item<'a> {
        #[serde(borrow)]
        internal_chat_message_metadata_passthrough: Option<Metadata<'a>>,
    }
    #[derive(Deserialize)]
    struct Metadata<'a> {
        #[serde(borrow)]
        executed_tool_calls: Option<Vec<&'a RawValue>>,
    }

    let mut remaining = MAX_RESPONSE_MESSAGE_BYTES.checked_sub(json.len())?;
    if results.is_empty() || remaining == 0 {
        return None;
    }
    let input: Input<'_> = serde_json::from_str(json).ok()?;
    let mut enriched = String::new();
    let mut cursor = 0;
    for (item, call, body) in results {
        let row = input
            .input
            .get(*item)?
            .internal_chat_message_metadata_passthrough
            .as_ref()?
            .executed_tool_calls
            .as_ref()?
            .get(*call)?
            .get();
        // Native ExecutedToolCall rows always contain name and arguments.
        let row_fields = row.strip_prefix('{')?.strip_suffix('}')?;
        if row_fields.is_empty() {
            return None;
        }
        let close = row.as_ptr() as usize - json.as_ptr() as usize + row.len() - 1;
        if close <= cursor {
            return None;
        }
        const FIELD: &str = r#","tool_result":"#;
        const CALL_ID_FIELD: &str = r#","tool_result_call_id":"#;
        let call_id_field_bytes = body
            .nested_call_id_json()
            .map_or(0, |_| CALL_ID_FIELD.len());
        let Some(next_remaining) =
            remaining.checked_sub(FIELD.len() + body.compact_bytes() + call_id_field_bytes)
        else {
            continue;
        };
        enriched.push_str(&json[cursor..close]);
        enriched.push_str(FIELD);
        enriched.push_str(body.as_json());
        if let Some(id) = body.nested_call_id_json() {
            enriched.push_str(CALL_ID_FIELD);
            enriched.push_str(id);
        }
        cursor = close;
        remaining = next_remaining;
    }
    if enriched.is_empty() {
        return None;
    }
    enriched.push_str(&json[cursor..]);
    Some(enriched)
}

/// Explicit per-request access selection using the Responses API wire values.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct AccessPrograms {
    cyber: &'static str,
}

impl From<CyberAccessProgram> for AccessPrograms {
    fn from(program: CyberAccessProgram) -> Self {
        Self {
            cyber: match program {
                CyberAccessProgram::Standard => "standard",
                CyberAccessProgram::DaybreakBlue => "daybreak_blue",
                CyberAccessProgram::DaybreakRed => "daybreak_red",
            },
        }
    }
}

/// Canonical input payload for the memory summarize endpoint.
#[derive(Debug, Clone, Serialize)]
pub struct MemorySummarizeInput {
    pub model: String,
    #[serde(rename = "traces")]
    pub raw_memories: Vec<RawMemory>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<Reasoning>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RawMemory {
    pub id: String,
    pub metadata: RawMemoryMetadata,
    pub items: Vec<Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RawMemoryMetadata {
    pub source_path: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct MemorySummarizeOutput {
    #[serde(rename = "trace_summary", alias = "raw_memory")]
    pub raw_memory: String,
    pub memory_summary: String,
}

/// The latest server response ID received in this turn, shared with tool-review extensions.
#[derive(Clone, Debug)]
pub struct ResponseId(pub String);

/// A bounded reason for removing a replayed reasoning item from model input.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ReasoningRemovalReason {
    OrganizationMismatch,
    EndUserMismatch,
    ModelMismatch,
    PrefixMismatch,
    TurnBoundary,
    Other,
}

impl ReasoningRemovalReason {
    /// Every metric category, including unrecognized API reasons.
    pub const ALL: [Self; 6] = [
        Self::OrganizationMismatch,
        Self::EndUserMismatch,
        Self::ModelMismatch,
        Self::PrefixMismatch,
        Self::TurnBoundary,
        Self::Other,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::OrganizationMismatch => "organization_mismatch",
            Self::EndUserMismatch => "end_user_mismatch",
            Self::ModelMismatch => "model_mismatch",
            Self::PrefixMismatch => "prefix_mismatch",
            Self::TurnBoundary => "turn_boundary",
            Self::Other => "other",
        }
    }
}

#[derive(Debug)]
pub enum ResponseEvent {
    Created {
        /// Existing server response ID, when supplied by the stream.
        response_id: Option<String>,
    },
    SafetyBuffering(SafetyBuffering),
    OutputItemDone(ResponseItem),
    OutputItemAdded(ResponseItem),
    /// Emitted when the server includes `OpenAI-Model` on the stream response.
    /// This can differ from the requested model when backend safety routing applies.
    ServerModel(String),
    /// Emitted when the server recommends additional account verification.
    ModelVerifications(Vec<ModelVerification>),
    /// Emitted when the server includes moderation metadata for first-party turn presentation.
    TurnModerationMetadata(TurnModerationMetadataEvent),
    /// Action-bound Guardian evidence for request-scoped consumers, not model history.
    GuardianAssessment(crate::guardian_assessment::GuardianAssessment),
    /// Emitted when `X-Reasoning-Included: true` is present on the response,
    /// meaning the server already accounted for past reasoning tokens and the
    /// client should not re-estimate them.
    ServerReasoningIncluded(bool),
    Completed {
        /// The provider reported `response.incomplete` with reason `interrupted`.
        interrupted: bool,
        response_id: String,
        /// Engine measurements matched to this response by the stream reader.
        engine_timing: Option<crate::ResponseEngineTiming>,
        token_usage: Option<TokenUsage>,
        usage_metadata: Option<ResponseUsageMetadata>,
        /// Reported reasoning removals by bounded reason. Missing or non-array
        /// reports are unavailable; an empty map means no removals were reported.
        reasoning_removals: Option<BTreeMap<ReasoningRemovalReason, i64>>,
        /// Did the model affirmatively end its turn? Some providers do not set this,
        /// so we rely on fallback logic when this is `None`.
        end_turn: Option<bool>,
    },
    OutputTextDelta(String),
    ToolCallInputDelta {
        item_id: String,
        call_id: Option<String>,
        delta: String,
    },
    ReasoningSummaryDelta {
        delta: String,
        summary_index: i64,
    },
    ReasoningSummaryDone {
        item_id: String,
        text: String,
        summary_index: i64,
    },
    ReasoningContentDelta {
        delta: String,
        content_index: i64,
    },
    ReasoningSummaryPartAdded {
        summary_index: i64,
    },
    RateLimits(RateLimitSnapshot),
    ModelsEtag(String),
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct SafetyBuffering {
    pub use_cases: Vec<String>,
    pub reasons: Vec<String>,
    #[serde(skip)]
    pub show_buffering_ui: bool,
    #[serde(rename = "retry_model")]
    pub faster_model: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SafetyBufferingTreatment {
    pub faster_model: Option<String>,
}

#[derive(Debug, Serialize, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningContext {
    Auto,
    CurrentTurn,
    AllTurns,
}

#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct Reasoning {
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_reasoning_effort"
    )]
    pub effort: Option<ReasoningEffortConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<ReasoningSummaryConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<ReasoningContext>,
}

fn serialize_reasoning_effort<S>(
    effort: &Option<ReasoningEffortConfig>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    if let Some(ReasoningEffortConfig::Custom(value)) = effort
        && let Ok(value) = value.parse::<u64>()
    {
        return serializer.serialize_u64(value);
    }
    effort.serialize(serializer)
}

#[derive(Debug, Serialize, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningSummaryDelivery {
    SequentialCutoff,
}

#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct StreamOptions {
    pub reasoning_summary_delivery: ReasoningSummaryDelivery,
}

#[derive(Debug, Serialize, Default, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum TextFormatType {
    #[default]
    JsonSchema,
}

#[derive(Debug, Serialize, Default, Clone, PartialEq)]
pub struct TextFormat {
    /// Format type used by the OpenAI text controls.
    pub r#type: TextFormatType,
    /// When true, the server is expected to strictly validate responses.
    pub strict: bool,
    /// JSON schema for the desired output.
    pub schema: Value,
    /// Friendly name for the format, used in telemetry/debugging.
    pub name: String,
}

/// Controls the `text` field for the Responses API, combining verbosity and
/// optional JSON schema output formatting.
#[derive(Debug, Serialize, Default, Clone, PartialEq)]
pub struct TextControls {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verbosity: Option<OpenAiVerbosity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<TextFormat>,
}

#[derive(Debug, Serialize, Default, Clone, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum OpenAiVerbosity {
    Low,
    #[default]
    Medium,
    High,
}

impl From<VerbosityConfig> for OpenAiVerbosity {
    fn from(v: VerbosityConfig) -> Self {
        match v {
            VerbosityConfig::Low => OpenAiVerbosity::Low,
            VerbosityConfig::Medium => OpenAiVerbosity::Medium,
            VerbosityConfig::High => OpenAiVerbosity::High,
        }
    }
}

/// Serialized tool definitions for Responses API requests.
///
/// Keeping the tool list as raw JSON avoids rebuilding a generic JSON value
/// tree, while the shared allocation keeps request clones cheap.
#[derive(Debug, Clone)]
pub struct ResponsesApiTools(Arc<RawValue>);

impl ResponsesApiTools {
    pub(crate) fn as_raw_value(&self) -> &RawValue {
        &self.0
    }
}

impl From<Arc<RawValue>> for ResponsesApiTools {
    fn from(value: Arc<RawValue>) -> Self {
        Self(value)
    }
}

impl PartialEq for ResponsesApiTools {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.0.get() == other.0.get()
    }
}

impl Serialize for ResponsesApiTools {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.0.serialize(serializer)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct PromptCacheOptions {
    pub ttl: PromptCacheTtl,
}

#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct ResponsesApiRequest {
    // Keep routing fields first: serde serializes struct fields in declaration order, and
    // gateways may inspect request bodies incrementally before potentially multi-megabyte input.
    pub model: String,
    pub stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<String>,
    pub input: Vec<ResponseItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<ResponsesApiTools>,
    pub tool_choice: String,
    pub parallel_tool_calls: bool,
    pub reasoning: Option<Reasoning>,
    pub store: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_options: Option<StreamOptions>,
    pub include: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_options: Option<PromptCacheOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<TextControls>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_metadata: Option<HashMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_programs: Option<AccessPrograms>,
    #[serde(skip_serializing_if = "codex_protocol::RequestCountry::is_omitted")]
    pub request_country: codex_protocol::RequestCountry,
}

impl<'a> From<&'a ResponsesApiRequest> for ResponseCreateWsRequest<'a> {
    fn from(request: &'a ResponsesApiRequest) -> Self {
        Self {
            model: &request.model,
            previous_response_id: None,
            input: &request.input,
            tool_results: Vec::new(),
            tools: request.tools.as_ref().map(ResponsesApiTools::as_raw_value),
            tool_choice: &request.tool_choice,
            parallel_tool_calls: request.parallel_tool_calls,
            reasoning: request.reasoning.as_ref(),
            store: request.store,
            stream: request.stream,
            stream_options: request.stream_options.as_ref(),
            include: &request.include,
            service_tier: request.service_tier.as_deref(),
            prompt_cache_key: request.prompt_cache_key.as_deref(),
            prompt_cache_options: request.prompt_cache_options,
            text: request.text.as_ref(),
            generate: None,
            client_metadata: request.client_metadata.clone(),
            access_programs: request.access_programs,
            request_country: &request.request_country,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct ResponseCreateWsRequest<'a> {
    // Keep routing fields first: serde serializes struct fields in declaration order, and
    // gateways may inspect request bodies incrementally before potentially multi-megabyte input.
    pub model: &'a str,
    pub stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_response_id: Option<String>,
    pub input: &'a [ResponseItem],
    /// Observations for this wire frame only. Canonical request serialization omits them.
    #[serde(skip)]
    pub tool_results: Vec<(usize, usize, Arc<ToolResultBody>)>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<&'a RawValue>,
    pub tool_choice: &'a str,
    pub parallel_tool_calls: bool,
    pub reasoning: Option<&'a Reasoning>,
    pub store: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_options: Option<&'a StreamOptions>,
    pub include: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_options: Option<PromptCacheOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<&'a TextControls>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generate: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_metadata: Option<HashMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_programs: Option<AccessPrograms>,
    #[serde(skip_serializing_if = "codex_protocol::RequestCountry::is_omitted")]
    pub request_country: &'a codex_protocol::RequestCountry,
}

pub fn response_create_client_metadata(
    client_metadata: Option<HashMap<String, String>>,
    trace: Option<&W3cTraceContext>,
) -> Option<HashMap<String, String>> {
    let mut client_metadata = client_metadata.unwrap_or_default();

    if let Some(traceparent) = trace.and_then(|trace| trace.traceparent.as_deref()) {
        client_metadata.insert(
            WS_REQUEST_HEADER_TRACEPARENT_CLIENT_METADATA_KEY.to_string(),
            traceparent.to_string(),
        );
    }
    if let Some(tracestate) = trace.and_then(|trace| trace.tracestate.as_deref()) {
        client_metadata.insert(
            WS_REQUEST_HEADER_TRACESTATE_CLIENT_METADATA_KEY.to_string(),
            tracestate.to_string(),
        );
    }

    (!client_metadata.is_empty()).then_some(client_metadata)
}

#[derive(Debug, Serialize)]
#[serde(tag = "type")]
#[allow(clippy::large_enum_variant)]
pub enum ResponsesWsRequest<'a> {
    #[serde(rename = "response.create")]
    ResponseCreate(ResponseCreateWsRequest<'a>),
}

pub fn create_text_param_for_request(
    verbosity: Option<VerbosityConfig>,
    output_schema: &Option<Value>,
    output_schema_strict: bool,
) -> Option<TextControls> {
    if verbosity.is_none() && output_schema.is_none() {
        return None;
    }

    Some(TextControls {
        verbosity: verbosity.map(std::convert::Into::into),
        format: output_schema.as_ref().map(|schema| TextFormat {
            r#type: TextFormatType::JsonSchema,
            strict: output_schema_strict,
            schema: schema.clone(),
            name: "codex_output_schema".to_string(),
        }),
    })
}

/// Distinguishes draining a live response from abandoning obsolete work.
#[derive(Clone, Copy)]
pub enum ResponseInterrupt {
    /// Drain normally, without validating or waiting for interruption acknowledgements.
    Drain,
    /// Skip undispatched work or retire its transport at the cleanup deadline.
    /// Undispatched work ends without a completion event and leaves the socket reusable.
    Cancel { deadline: tokio::time::Instant },
}

pub struct ResponseStream {
    /// Routing pin from the connection that produced these responses. Never model metadata.
    pub routing_affinity: Option<codex_http_client::ChatGptRoutingAffinity>,
    pub rx_event: mpsc::Receiver<Result<ResponseEvent, ApiError>>,
    /// Server-assigned request ID from the response headers.
    pub upstream_request_id: Option<String>,
    /// Requests a graceful interrupt. Keep consuming events through completion.
    /// Only `Cancel` validates and waits for an interruption acknowledgement.
    pub interrupt: Option<oneshot::Sender<ResponseInterrupt>>,
}

impl Stream for ResponseStream {
    type Item = Result<ResponseEvent, ApiError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx_event.poll_recv(cx)
    }
}

// Chat Completions API types

/// Streaming options for Chat Completions requests, sent as `stream_options`.
///
/// `include_usage` asks OpenAI-compatible servers to append a trailing
/// `choices: []` chunk that carries `usage`. Servers that follow the OpenAI
/// contract omit usage from streams entirely without it, which would leave
/// token and prompt-cache accounting at zero.
#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct ChatStreamOptions {
    pub include_usage: bool,
}

/// Request for the OpenAI Chat Completions API (`/v1/chat/completions`).
#[derive(Debug, Serialize, Clone)]
pub struct ChatCompletionsRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<Value>,
    pub stream: bool,
    /// Streaming-only options, sent on the wire as `stream_options`. Always
    /// `None` for non-streaming requests.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_options: Option<ChatStreamOptions>,
    /// Cache-routing key sent on the wire as camelCase `promptCacheKey`,
    /// matching the OpenCode-compatible Chat Completions contract. Always
    /// serialized; omission is unrepresentable.
    #[serde(rename = "promptCacheKey")]
    pub prompt_cache_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffortConfig>,
    /// Whether to enable parallel tool calls.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parallel_tool_calls: Option<bool>,
    /// Service tier for the request (e.g., "auto", "default", "priority").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<String>,
    /// Maps flat tool names (as sent to the Chat Completions API) to their
    /// namespace prefix. Used when converting responses back to ResponseItems
    /// so that MCP tool calls carry the correct namespace for tool resolution.
    #[serde(skip)]
    pub tool_namespace_map: std::collections::HashMap<String, String>,
}

/// A single message in the chat completions format.
#[derive(Debug, Serialize, Clone)]
pub struct ChatMessage {
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ChatToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Reasoning content for models with thinking/reasoning mode (e.g., DeepSeek).
    /// This field maps to the wire key `reasoning_content` as required by DeepSeek's
    /// thinking mode API. When tool calls are present in an assistant message, the
    /// API mandates passing this field back in subsequent requests.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
}

/// A tool call in a chat message.
#[derive(Debug, Serialize, Clone)]
pub struct ChatToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub r#type: String,
    pub function: ChatFunctionCall,
}

/// A function call within a tool call.
#[derive(Debug, Serialize, Clone)]
pub struct ChatFunctionCall {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arguments: Option<String>,
}

/// SSE event from the chat completions streaming API.
#[derive(Debug, Deserialize)]
pub struct ChatCompletionsStreamEvent {
    pub id: Option<String>,
    pub object: Option<String>,
    pub created: Option<i64>,
    pub model: Option<String>,
    #[serde(default)]
    pub choices: Vec<ChatCompletionChoice>,
    #[serde(default)]
    pub usage: Option<ChatCompletionUsage>,
}

/// A choice in the chat completions response.
#[derive(Debug, Deserialize)]
pub struct ChatCompletionChoice {
    pub index: i64,
    #[serde(default)]
    pub delta: ChatCompletionDelta,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
}

/// Delta content in a streaming chat completion choice.
#[derive(Debug, Deserialize, Default)]
pub struct ChatCompletionDelta {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ChatToolCallDelta>>,
    /// Reasoning content for models that support reasoning (e.g., o1, o3).
    #[serde(alias = "reasoning_content", skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<serde_json::Value>,
}

/// A tool call delta in streaming.
#[derive(Debug, Deserialize)]
pub struct ChatToolCallDelta {
    pub index: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub r#type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub function: Option<ChatFunctionCallDelta>,
}

/// A function call delta in streaming.
#[derive(Debug, Deserialize)]
pub struct ChatFunctionCallDelta {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arguments: Option<String>,
}

/// Usage statistics for chat completions.
///
/// Some Chat Completions-compatible providers (for example MiniMax) send
/// `usage` objects that omit `prompt_tokens`/`completion_tokens` in streaming
/// chunks, so missing counts default to 0 instead of failing deserialization
/// of the whole chunk (which would silently drop content deltas).
#[derive(Debug, Deserialize)]
pub struct ChatCompletionUsage {
    #[serde(default)]
    pub prompt_tokens: i64,
    #[serde(default)]
    pub completion_tokens: i64,
    #[serde(default)]
    pub total_tokens: i64,
    /// OpenAI-style prompt token breakdown, which carries the prompt-cache hit
    /// count for providers that report one.
    #[serde(default)]
    pub prompt_tokens_details: Option<ChatCompletionPromptTokensDetails>,
    /// DeepSeek-style prompt-cache hit count, for providers that report cache
    /// usage without `prompt_tokens_details`.
    #[serde(default)]
    pub prompt_cache_hit_tokens: Option<i64>,
    /// OpenAI-style completion token breakdown (`completion_tokens_details`),
    /// which carries the reasoning token count for reasoning models.
    #[serde(default)]
    pub completion_tokens_details: Option<ChatCompletionOutputTokensDetails>,
}

impl ChatCompletionUsage {
    /// Number of prompt tokens served from the provider's prompt cache.
    ///
    /// `prompt_tokens` already includes this count, mirroring the Responses API
    /// contract where `cached_input_tokens` is a subset of `input_tokens`.
    pub fn cached_input_tokens(&self) -> i64 {
        // Providers report cache hits in one of two shapes; both agree when a
        // provider sends them together.
        let details = self
            .prompt_tokens_details
            .as_ref()
            .map(|prompt_tokens_details| prompt_tokens_details.cached_tokens)
            .unwrap_or(0);
        details
            .max(self.prompt_cache_hit_tokens.unwrap_or(0))
            .max(0)
    }

    /// Number of output tokens the model spent on reasoning.
    ///
    /// `completion_tokens` already includes this count, mirroring how the
    /// Responses API reports `reasoning_tokens` as a subset of `output_tokens`.
    pub fn reasoning_output_tokens(&self) -> i64 {
        self.completion_tokens_details
            .as_ref()
            .map(|details| details.reasoning_tokens)
            .unwrap_or(0)
            .max(0)
    }
}

/// Prompt token breakdown reported by Chat Completions-compatible providers.
#[derive(Debug, Deserialize)]
pub struct ChatCompletionPromptTokensDetails {
    #[serde(default)]
    pub cached_tokens: i64,
}

/// Completion token breakdown reported by Chat Completions-compatible
/// providers on the wire as `completion_tokens_details`.
#[derive(Debug, Deserialize)]
pub struct ChatCompletionOutputTokensDetails {
    #[serde(default)]
    pub reasoning_tokens: i64,
}

/// Non-streaming response from the chat/completions API.
#[derive(Debug, Deserialize)]
pub struct ChatCompletionsResponse {
    pub id: String,
    pub object: String,
    #[serde(default)]
    pub created: Option<i64>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub choices: Vec<ChatCompletionResponseChoice>,
    #[serde(default)]
    pub usage: Option<ChatCompletionUsage>,
}

/// A choice in a non-streaming chat completions response.
#[derive(Debug, Deserialize)]
pub struct ChatCompletionResponseChoice {
    pub index: i64,
    pub message: ChatCompletionResponseMessage,
    pub finish_reason: Option<String>,
}

/// The message in a non-streaming chat completion choice.
#[derive(Debug, Deserialize)]
pub struct ChatCompletionResponseMessage {
    pub role: String,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub tool_calls: Option<Vec<ChatCompletionResponseToolCall>>,
    /// Reasoning content for models that support reasoning (e.g., o1, o3).
    #[serde(default, alias = "reasoning_content")]
    pub reasoning: Option<serde_json::Value>,
}

/// A tool call in a non-streaming chat completion message.
#[derive(Debug, Deserialize)]
pub struct ChatCompletionResponseToolCall {
    pub id: String,
    pub r#type: String,
    pub function: ChatCompletionResponseFunction,
}

/// Function call in a non-streaming chat completion tool call.
#[derive(Debug, Deserialize)]
pub struct ChatCompletionResponseFunction {
    pub name: String,
    /// The arguments field may be returned as either a JSON string or a JSON
    /// object by different providers. This custom deserializer normalizes both
    /// forms into a JSON string so downstream code always sees a string.
    #[serde(deserialize_with = "deserialize_arguments")]
    pub arguments: String,
}

/// Deserializes `arguments` from either a JSON string or a JSON value.
///
/// Some providers (e.g. DashScope) return `arguments` as a parsed JSON object
/// instead of the standard JSON string. This function handles both cases by
/// converting objects/arrays/primitives to their JSON string representation.
fn deserialize_arguments<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    match value {
        serde_json::Value::String(s) => Ok(s),
        other => Ok(other.to_string()),
    }
}

/// Normalizes chat completions tool call arguments to a single JSON value.
///
/// Some Chat Completions-compatible providers occasionally return multiple
/// adjacent JSON values in `function.arguments` (for example `{}` followed by
/// the actual object). Downstream tool handlers expect one JSON string, so keep
/// valid single values as-is and recover adjacent JSON values by using the last
/// object. Empty or unrecoverable arguments default to `{}` to match the
/// existing streaming fallback behavior.
pub(crate) fn normalize_chat_completion_tool_arguments(arguments: &str) -> String {
    let trimmed = arguments.trim();
    if trimmed.is_empty() {
        return "{}".to_string();
    }

    if serde_json::from_str::<serde_json::Value>(trimmed).is_ok() {
        return trimmed.to_string();
    }

    let mut parsed_values = serde_json::Deserializer::from_str(trimmed).into_iter();
    let mut last_value = None;
    let mut value_count = 0;
    for value in &mut parsed_values {
        let value = match value {
            Ok(value) => value,
            Err(_) => return "{}".to_string(),
        };
        value_count += 1;
        last_value = Some(value);
    }

    if value_count > 1
        && let Some(value @ serde_json::Value::Object(_)) = last_value
    {
        return value.to_string();
    }

    "{}".to_string()
}

#[cfg(test)]
mod chat_message_tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn chat_request(stream: bool) -> ChatCompletionsRequest {
        ChatCompletionsRequest {
            model: "gpt-4o".to_string(),
            messages: vec![ChatMessage {
                role: "user".to_string(),
                content: Some(serde_json::Value::String("Hello".to_string())),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            }],
            tools: Vec::new(),
            tool_choice: None,
            stream,
            stream_options: None,
            prompt_cache_key: "session-abc".to_string(),
            temperature: None,
            max_tokens: None,
            stop: None,
            reasoning_effort: None,
            parallel_tool_calls: None,
            service_tier: None,
            tool_namespace_map: std::collections::HashMap::new(),
        }
    }

    #[test]
    fn chat_completions_request_serializes_prompt_cache_key_as_camel_case() {
        let req = chat_request(/*stream*/ false);
        let json = serde_json::to_value(&req).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "model": "gpt-4o",
                "messages": [{"role": "user", "content": "Hello"}],
                "stream": false,
                "promptCacheKey": "session-abc",
            })
        );
        assert!(
            json.get("prompt_cache_key").is_none(),
            "snake_case prompt_cache_key must not appear on the wire"
        );
    }

    #[test]
    fn chat_completions_request_serializes_stream_options() {
        let mut streaming = chat_request(/*stream*/ true);
        streaming.stream_options = Some(ChatStreamOptions {
            include_usage: true,
        });

        let json = serde_json::to_value(&streaming).expect("serialize streaming request");
        assert_eq!(
            json.get("stream_options"),
            Some(&serde_json::json!({ "include_usage": true }))
        );

        let non_streaming =
            serde_json::to_value(chat_request(/*stream*/ false)).expect("serialize request");
        assert!(
            non_streaming.get("stream_options").is_none(),
            "non-streaming requests must not send stream_options, got {non_streaming}"
        );
    }

    #[test]
    fn normalizes_concatenated_tool_arguments_to_last_object() {
        assert_eq!(
            normalize_chat_completion_tool_arguments(r#"{}{"cmd":"pwd"}"#),
            r#"{"cmd":"pwd"}"#
        );
    }

    #[test]
    fn preserves_valid_tool_arguments() {
        assert_eq!(
            normalize_chat_completion_tool_arguments(r#" {"cmd":"pwd"} "#),
            r#"{"cmd":"pwd"}"#
        );
    }

    #[test]
    fn defaults_unrecoverable_tool_arguments_to_empty_object() {
        assert_eq!(normalize_chat_completion_tool_arguments("not json"), "{}");
    }

    #[test]
    fn reasoning_content_serializes_when_some() {
        let msg = ChatMessage {
            role: "assistant".to_string(),
            content: Some(serde_json::Value::String("Hello".to_string())),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: Some("DeepSeek thinking...".to_string()),
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(
            json.contains("reasoning_content"),
            "should contain reasoning_content key"
        );
        assert!(
            json.contains("DeepSeek thinking..."),
            "should contain the reasoning text"
        );
    }

    #[test]
    fn reasoning_content_omitted_when_none() {
        let msg = ChatMessage {
            role: "assistant".to_string(),
            content: Some(serde_json::Value::String("Hello".to_string())),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(
            !json.contains("reasoning_content"),
            "should not contain reasoning_content when None"
        );
    }

    #[test]
    fn chat_completion_usage_reads_reasoning_tokens_from_details() {
        let usage: ChatCompletionUsage = serde_json::from_value(serde_json::json!({
            "prompt_tokens": 100,
            "completion_tokens": 20,
            "total_tokens": 120,
            "completion_tokens_details": { "reasoning_tokens": 7 },
        }))
        .expect("parse usage with completion details");
        assert_eq!(usage.reasoning_output_tokens(), 7);

        let without_details: ChatCompletionUsage = serde_json::from_value(serde_json::json!({
            "prompt_tokens": 100,
            "completion_tokens": 20,
            "total_tokens": 120,
        }))
        .expect("parse usage without completion details");
        assert_eq!(without_details.reasoning_output_tokens(), 0);
    }

    #[test]
    fn chat_completion_usage_reads_cache_hits_from_either_wire_shape() {
        let openai_usage: ChatCompletionUsage = serde_json::from_value(serde_json::json!({
            "prompt_tokens": 100,
            "completion_tokens": 20,
            "total_tokens": 120,
            "prompt_tokens_details": { "cached_tokens": 64 },
        }))
        .expect("parse OpenAI-style usage");
        assert_eq!(openai_usage.cached_input_tokens(), 64);

        let deepseek_usage: ChatCompletionUsage = serde_json::from_value(serde_json::json!({
            "prompt_tokens": 100,
            "completion_tokens": 20,
            "total_tokens": 120,
            "prompt_cache_hit_tokens": 64,
            "prompt_cache_miss_tokens": 36,
        }))
        .expect("parse DeepSeek-style usage");
        assert_eq!(deepseek_usage.cached_input_tokens(), 64);

        let uncached_usage: ChatCompletionUsage = serde_json::from_value(serde_json::json!({
            "prompt_tokens": 100,
            "completion_tokens": 20,
            "total_tokens": 120,
        }))
        .expect("parse usage without cache details");
        assert_eq!(uncached_usage.cached_input_tokens(), 0);
    }

    #[test]
    fn parses_stream_event_when_usage_omits_token_counts() {
        // MiniMax M3 streams `usage` objects without `prompt_tokens` or
        // `completion_tokens`; the chunk must still parse so its content
        // deltas are not dropped by the SSE processor.
        let data = r#"{"id":"06d8bae5","choices":[{"finish_reason":"stop","index":0,"delta":{"content":"Hi there!","role":"assistant","name":"MiniMax AI","audio_content":"","reasoning_content":""}}],"created":1787398117,"model":"MiniMax-M3","object":"chat.completion.chunk","usage":{"total_tokens":10,"total_characters":9},"service_tier":"standard"}"#;
        let event: ChatCompletionsStreamEvent = serde_json::from_str(data).unwrap();
        assert_eq!(event.choices.len(), 1);
        assert_eq!(event.choices[0].delta.content.as_deref(), Some("Hi there!"));
        let usage = event.usage.unwrap();
        assert_eq!(usage.prompt_tokens, 0);
        assert_eq!(usage.completion_tokens, 0);
        assert_eq!(usage.total_tokens, 10);
    }
}
