//! Provider abstraction. One adapter per upstream, all speaking the normalized types below.

use std::fmt;
use std::pin::Pin;

use async_trait::async_trait;
use futures_util::Stream;
use serde_json::Value;
use thiserror::Error;

pub mod anthropic;
pub mod breaker;
pub mod fallback;
pub mod gemini;
pub mod mock;
pub mod openai;
pub mod sse;
mod stream;

/// Token usage as the provider reported it. Every kind is its own number so billing can
/// price them separately. `input` does not include cache tokens.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub reasoning: u64,
}

impl Usage {
    /// Merge a newer (cumulative) report into this one. A field the newer report leaves at
    /// zero keeps the earlier value, because some streams report input only at the start.
    #[must_use]
    pub fn merged(self, newer: Usage) -> Usage {
        let pick = |old: u64, new: u64| if new == 0 { old } else { new };
        Usage {
            input: pick(self.input, newer.input),
            output: pick(self.output, newer.output),
            cache_read: pick(self.cache_read, newer.cache_read),
            cache_write: pick(self.cache_write, newer.cache_write),
            reasoning: pick(self.reasoning, newer.reasoning),
        }
    }

    pub fn is_empty(&self) -> bool {
        *self == Usage::default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::User => "user",
            Role::Assistant => "assistant",
        }
    }
}

/// A tool the model may call (OpenAI `tools[].function`).
#[derive(Clone)]
pub struct ToolDef {
    pub name: String,
    pub description: Option<String>,
    /// JSON schema of the arguments. Always an object.
    pub parameters: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolChoice {
    Auto,
    None,
    /// The model must call some tool.
    Required,
    /// The model must call this tool.
    Named(String),
}

/// A call the model made. `arguments` is the JSON text of the arguments, as OpenAI sends it.
#[derive(Clone, PartialEq, Eq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

impl fmt::Debug for ToolCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Names only: arguments can hold anything the user typed.
        f.debug_struct("ToolCall")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// The answer to a call, from a `role: tool` message. `name` is the name of the call it
/// answers (looked up by `call_id`), which Gemini needs.
#[derive(Clone)]
pub struct ToolResult {
    pub call_id: String,
    pub name: String,
    pub content: String,
}

/// One message. A user message may carry tool results (they come first, then the text), an
/// assistant message may carry the tool calls it made.
#[derive(Clone)]
pub struct NormMessage {
    pub role: Role,
    pub text: String,
    pub tool_calls: Vec<ToolCall>,
    pub tool_results: Vec<ToolResult>,
}

impl NormMessage {
    pub fn text(role: Role, text: impl Into<String>) -> Self {
        Self {
            role,
            text: text.into(),
            tool_calls: Vec::new(),
            tool_results: Vec::new(),
        }
    }
}

/// Where the client asked for a prompt cache breakpoint (`cache_control`). Only Anthropic acts
/// on it; the other providers cache by themselves and ignore it. Indices point into the
/// request: `system` into `system_blocks`, `tools` into `tools`, `messages` into `messages`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CacheHints {
    /// Each system or developer message as its own text, in order (joined they are `system`).
    pub system_blocks: Vec<String>,
    pub system: Vec<usize>,
    pub tools: Vec<usize>,
    pub messages: Vec<usize>,
}

impl CacheHints {
    /// The client set at least one breakpoint, so the router adds none of its own.
    pub fn explicit(&self) -> bool {
        !(self.system.is_empty() && self.tools.is_empty() && self.messages.is_empty())
    }
}

/// Request after validation. System text is lifted out and same role neighbours are merged.
#[derive(Clone)]
pub struct NormalizedRequest {
    pub model: String,
    pub system: Option<String>,
    pub messages: Vec<NormMessage>,
    pub max_tokens: u64,
    pub temperature: Option<f32>,
    pub top_p: Option<f32>,
    pub stop: Vec<String>,
    pub tools: Vec<ToolDef>,
    pub tool_choice: Option<ToolChoice>,
    /// `Some(false)`: at most one tool call per answer.
    pub parallel_tool_calls: Option<bool>,
    pub cache: CacheHints,
    /// The JSON answer the client asked for. Each provider passes it on in its own way.
    pub response_format: Option<ResponseFormat>,
    /// A hint for repeatable answers. OpenAI, Azure and Gemini take it; Claude has no seed.
    pub seed: Option<i64>,
    /// `none`, `minimal`, `low`, `medium` or `high`. Only OpenAI reasoning models take it; every
    /// other model answers as it would without it.
    pub reasoning_effort: Option<String>,
}

/// `response_format` of the request: any JSON object, or JSON that follows a schema.
#[derive(Debug, Clone, PartialEq)]
pub enum ResponseFormat {
    JsonObject,
    JsonSchema {
        name: String,
        schema: Value,
        strict: bool,
    },
}

impl ResponseFormat {
    /// The instruction for a provider with no native switch for JSON (Anthropic).
    pub fn instruction(&self) -> String {
        match self {
            ResponseFormat::JsonObject => {
                "Answer with one valid JSON object and nothing else: no prose, no code fence."
                    .to_owned()
            }
            ResponseFormat::JsonSchema { schema, .. } => format!(
                "Answer with one valid JSON value that follows this JSON schema, and nothing else: no prose, no code fence.\nSchema: {schema}"
            ),
        }
    }
}

impl fmt::Debug for NormalizedRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NormalizedRequest")
            .field("model", &self.model)
            .field("messages", &self.messages.len())
            .field("max_tokens", &self.max_tokens)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinishReason {
    Stop,
    Length,
    ContentFilter,
    /// The model stopped to call tools.
    ToolCalls,
}

impl FinishReason {
    pub fn as_openai(self) -> &'static str {
        match self {
            FinishReason::Stop => "stop",
            FinishReason::Length => "length",
            FinishReason::ContentFilter => "content_filter",
            FinishReason::ToolCalls => "tool_calls",
        }
    }
}

pub struct NormalizedResponse {
    pub id: String,
    pub model: String,
    pub text: String,
    pub tool_calls: Vec<ToolCall>,
    pub finish: FinishReason,
    pub usage: Usage,
}

impl fmt::Debug for NormalizedResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NormalizedResponse")
            .field("model", &self.model)
            .field("usage", &self.usage)
            .finish_non_exhaustive()
    }
}

/// One step of a streamed answer. `Usage` is cumulative: the latest report wins.
pub enum StreamEvent {
    Delta(String),
    /// A piece of a tool call. The first piece of a call has its `id` and `name`, the next
    /// ones only more `arguments` text. `index` counts the calls of the answer from 0.
    ToolCall(ToolCallDelta),
    Usage(Usage),
    Finish(FinishReason),
}

#[derive(Clone, PartialEq, Eq)]
pub struct ToolCallDelta {
    pub index: u32,
    pub id: Option<String>,
    pub name: Option<String>,
    pub arguments: String,
}

pub type EventStream = Pin<Box<dyn Stream<Item = Result<StreamEvent, ProviderError>> + Send>>;

/// Upstream credential for one call. `None` means the provider's own configured key.
#[derive(Clone, Default)]
pub struct Credentials {
    pub api_key: Option<String>,
    /// The address of the caller's own Azure OpenAI resource. Read only by the Azure adapter,
    /// and only an address that passed `byok::azure_endpoint`.
    pub endpoint: Option<String>,
    /// Anthropic only: the workspace of a key that is not scoped to one.
    pub workspace_id: Option<String>,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("endpoint", &self.endpoint)
            .field("workspace_id", &self.workspace_id)
            .finish()
    }
}

#[derive(Debug, Error)]
pub enum ProviderError {
    /// The provider refused the request (a 4xx that is the caller's doing). The message is
    /// the provider's own error text.
    #[error("provider rejected the request")]
    Rejected { status: u16, message: String },
    /// The key was refused.
    #[error("provider refused the api key")]
    Auth,
    #[error("provider rate limited the request")]
    RateLimited { retry_after_secs: Option<u64> },
    /// Timeout, connection error, 5xx or overload.
    #[error("provider unavailable: {0}")]
    Unavailable(&'static str),
    /// The provider answered something the adapter cannot read.
    #[error("provider sent an unreadable answer")]
    Protocol,
    /// No key is configured for this provider and the caller brought none.
    #[error("provider has no api key configured")]
    NotConfigured,
    /// The circuit breaker is open: the provider failed again and again and is being left
    /// alone for a while. No call was made.
    #[error("provider is paused after repeated failures")]
    CircuitOpen { retry_after_secs: u64 },
}

#[async_trait]
pub trait Provider: Send + Sync {
    fn id(&self) -> &'static str;
    /// Whether this provider serves the model name.
    fn supports(&self, model: &str) -> bool;
    async fn chat(
        &self,
        req: &NormalizedRequest,
        creds: &Credentials,
    ) -> Result<NormalizedResponse, ProviderError>;
    async fn chat_stream(
        &self,
        req: &NormalizedRequest,
        creds: &Credentials,
    ) -> Result<EventStream, ProviderError>;
}

/// The providers a router serves. The first one that supports a model gets the request.
#[derive(Default)]
pub struct Registry {
    providers: Vec<std::sync::Arc<dyn Provider>>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with(mut self, provider: std::sync::Arc<dyn Provider>) -> Self {
        self.providers.push(provider);
        self
    }

    pub fn resolve(&self, model: &str) -> Option<std::sync::Arc<dyn Provider>> {
        self.providers.iter().find(|p| p.supports(model)).cloned()
    }
}
