//! Provider abstraction. One adapter per upstream, all speaking the normalized types below.

use std::fmt;
use std::pin::Pin;

use async_trait::async_trait;
use futures_util::Stream;
use serde_json::Value;
use thiserror::Error;

pub mod anthropic;
pub mod aws;
pub mod breaker;
pub mod claude;
pub mod compat;
pub mod fallback;
pub mod gemini;
pub mod google;
pub mod mock;
pub mod openai;
pub mod sse;
mod stream;

pub use claude::ForcedTool;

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
    ///
    /// `output` and `reasoning` are one cumulative count split in two, so they are taken
    /// together: a newer report whose whole output was reasoning (`output` 0) replaces both,
    /// and does not keep an earlier, smaller `output` next to the new `reasoning`.
    #[must_use]
    pub fn merged(self, newer: Usage) -> Usage {
        let pick = |old: u64, new: u64| if new == 0 { old } else { new };
        let (output, reasoning) = if newer.output == 0 && newer.reasoning == 0 {
            (self.output, self.reasoning)
        } else {
            (newer.output, newer.reasoning)
        };
        Usage {
            input: pick(self.input, newer.input),
            output,
            cache_read: pick(self.cache_read, newer.cache_read),
            cache_write: pick(self.cache_write, newer.cache_write),
            reasoning,
        }
    }

    pub fn is_empty(&self) -> bool {
        *self == Usage::default()
    }
}

/// Whether a model takes pictures, and which kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageSupport {
    /// A text only model.
    None,
    /// Inline pictures (base64) only.
    Inline,
    /// Inline pictures and https addresses that the provider fetches itself.
    InlineAndUrl,
}

impl ImageSupport {
    /// Can this model serve a request that has these pictures?
    pub fn serves(self, has_inline: bool, has_url: bool) -> bool {
        match self {
            ImageSupport::None => !has_inline && !has_url,
            ImageSupport::Inline => !has_url,
            ImageSupport::InlineAndUrl => true,
        }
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

/// Where the bytes of an image are. The router never downloads a picture: a `Url` goes to the
/// provider as it is, and the provider fetches it.
#[derive(Clone, PartialEq, Eq)]
pub enum ImageSource {
    /// An inline picture: its MIME type (checked against the allow list) and the base64 text.
    Data { mime: String, base64: String },
    /// A public `https` address that passed the router's checks.
    Url(String),
}

/// An image of a user message. `at` is the byte offset into the message `text` where the picture
/// sits, so a text, a picture and the next text keep their order for every provider.
#[derive(Clone, PartialEq, Eq)]
pub struct Image {
    pub at: usize,
    pub source: ImageSource,
    /// OpenAI `detail` (`low`, `high`, `auto`). Only OpenAI and Azure act on it.
    pub detail: Option<String>,
}

impl fmt::Debug for Image {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never the picture itself, nor its address: a signed URL is a credential.
        let kind = match &self.source {
            ImageSource::Data { mime, .. } => mime.as_str(),
            ImageSource::Url(_) => "url",
        };
        f.debug_struct("Image")
            .field("kind", &kind)
            .finish_non_exhaustive()
    }
}

/// One piece of a message in the order the client sent it.
pub enum Segment<'a> {
    Text(&'a str),
    Image(&'a Image),
}

/// One message. A user message may carry tool results (they come first, then the text), an
/// assistant message may carry the tool calls it made.
#[derive(Clone)]
pub struct NormMessage {
    pub role: Role,
    pub text: String,
    /// Pictures of a user message, in order of `at`.
    pub images: Vec<Image>,
    pub tool_calls: Vec<ToolCall>,
    pub tool_results: Vec<ToolResult>,
}

impl NormMessage {
    /// The text and the pictures in the order of the request. A text piece is never empty.
    pub fn segments(&self) -> Vec<Segment<'_>> {
        let mut out = Vec::with_capacity(self.images.len() * 2 + 1);
        let mut from = 0;
        for img in &self.images {
            let at = img.at.min(self.text.len());
            if at > from
                && let Some(piece) = self.text.get(from..at)
            {
                out.push(Segment::Text(piece));
                from = at;
            }
            out.push(Segment::Image(img));
        }
        if let Some(rest) = self.text.get(from..)
            && !rest.is_empty()
        {
            out.push(Segment::Text(rest));
        }
        out
    }
}

impl NormMessage {
    pub fn text(role: Role, text: impl Into<String>) -> Self {
        Self {
            role,
            text: text.into(),
            images: Vec::new(),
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

impl NormalizedRequest {
    /// All pictures of the request.
    pub fn images(&self) -> impl Iterator<Item = &Image> {
        self.messages.iter().flat_map(|m| m.images.iter())
    }

    /// `(has inline pictures, has https pictures)`.
    pub fn image_kinds(&self) -> (bool, bool) {
        self.images()
            .fold((false, false), |(d, u), i| match i.source {
                ImageSource::Data { .. } => (true, u),
                ImageSource::Url(_) => (d, true),
            })
    }

    /// The request forces a tool call: `tool_choice` is `required` or names a function.
    pub fn forces_tool(&self) -> bool {
        matches!(
            self.tool_choice,
            Some(ToolChoice::Required | ToolChoice::Named(_))
        )
    }

    /// Whether `provider` can serve this request as `model` as far as a forced tool goes: a
    /// request that forces none, or a model known to take it.
    pub fn tool_choice_served_by(&self, provider: &dyn Provider, model: &str) -> bool {
        !self.forces_tool() || provider.forced_tool(model) == ForcedTool::Takes
    }

    /// Whether `provider` can serve this request's pictures as `model`.
    pub fn served_by(&self, provider: &dyn Provider, model: &str) -> bool {
        let (inline, url) = self.image_kinds();
        provider.images(model).serves(inline, url)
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
    /// The model is reasoning before it answers. It carries no text and nothing of it goes to
    /// the client: it only says the provider is at work, so a long silence before the first
    /// token is not taken for a provider that went quiet.
    Thinking,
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
    /// Whether the router has a key of its own for this provider. Without one, only a caller
    /// who brings a key is served.
    fn configured(&self) -> bool {
        true
    }
    /// What this provider can do with pictures when it serves `model`.
    fn images(&self, _model: &str) -> ImageSupport {
        ImageSupport::None
    }
    /// Whether `model` takes a forced tool choice (`required` or a named function). Only some
    /// Claude models refuse it. The adapters that need to adapt it do so themselves.
    fn forced_tool(&self, _model: &str) -> ForcedTool {
        ForcedTool::Takes
    }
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

    /// Every provider once, in the order they were added: its id and whether the router has a
    /// key of its own for it.
    pub fn providers(&self) -> Vec<(&'static str, bool)> {
        let mut out: Vec<(&'static str, bool)> = Vec::with_capacity(self.providers.len());
        for p in &self.providers {
            if !out.iter().any(|(id, _)| *id == p.id()) {
                out.push((p.id(), p.configured()));
            }
        }
        out
    }
}

#[cfg(test)]
mod usage_tests {
    use super::Usage;

    fn usage(output: u64, reasoning: u64) -> Usage {
        Usage {
            input: 10,
            output,
            reasoning,
            ..Usage::default()
        }
    }

    #[test]
    fn output_and_reasoning_are_merged_as_one_count() {
        // A report of all thinking replaces the earlier output instead of sitting beside it.
        assert_eq!(usage(1, 0).merged(usage(0, 40)), usage(0, 40));
        // A report that says nothing of either keeps both.
        assert_eq!(usage(3, 50).merged(usage(0, 0)), usage(3, 50));
        // The usual case: the newer cumulative report wins.
        assert_eq!(usage(1, 0).merged(usage(3, 50)), usage(3, 50));
        // Input the newer report leaves at zero is still kept.
        let later = Usage {
            output: 7,
            ..Usage::default()
        };
        assert_eq!(usage(1, 0).merged(later).input, 10);
    }
}
