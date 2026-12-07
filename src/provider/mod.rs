//! Provider abstraction. One adapter per upstream, all speaking the normalized types below.

use std::fmt;
use std::pin::Pin;

use async_trait::async_trait;
use futures_util::Stream;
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

#[derive(Clone)]
pub struct NormMessage {
    pub role: Role,
    pub text: String,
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
}

impl FinishReason {
    pub fn as_openai(self) -> &'static str {
        match self {
            FinishReason::Stop => "stop",
            FinishReason::Length => "length",
            FinishReason::ContentFilter => "content_filter",
        }
    }
}

pub struct NormalizedResponse {
    pub id: String,
    pub model: String,
    pub text: String,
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
    Usage(Usage),
    Finish(FinishReason),
}

pub type EventStream = Pin<Box<dyn Stream<Item = Result<StreamEvent, ProviderError>> + Send>>;

/// Upstream credential for one call. `None` means the provider's own configured key.
#[derive(Clone, Default)]
pub struct Credentials {
    pub api_key: Option<String>,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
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
