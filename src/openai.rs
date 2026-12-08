//! Wire types of the OpenAI compatible chat completions API (the subset the router serves).
//!
//! Request types have hand written `Debug` impls that print sizes only, so a stray
//! `{:?}` in a log line can never put prompt text in the log.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::provider::Usage;

#[derive(Deserialize)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    #[serde(default)]
    pub max_tokens: Option<u64>,
    #[serde(default)]
    pub max_completion_tokens: Option<u64>,
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default)]
    pub top_p: Option<f32>,
    #[serde(default)]
    pub stop: Option<Stop>,
    #[serde(default)]
    pub stream: bool,
    #[serde(default)]
    pub stream_options: Option<StreamOptions>,
    #[serde(default)]
    pub n: Option<u32>,
    /// `tools: [{"type": "function", "function": {name, description, parameters}}]`. Checked
    /// in `normalize`, which answers a bad one with a precise error.
    #[serde(default)]
    pub tools: Option<Value>,
    /// `"auto"`, `"none"`, `"required"` or `{"type": "function", "function": {"name": ...}}`.
    #[serde(default)]
    pub tool_choice: Option<Value>,
    #[serde(default)]
    pub parallel_tool_calls: Option<bool>,
    /// The legacy `functions` field is not served; `tools` is.
    #[serde(default)]
    pub functions: Option<Value>,
    /// `{"type": "text" | "json_object" | "json_schema", ...}`. Checked in `normalize` and passed
    /// on to the provider; the router also checks the answer is JSON when routing on its own.
    #[serde(default)]
    pub response_format: Option<Value>,
    #[serde(default)]
    pub seed: Option<i64>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    /// Every field the router has no meaning for. `normalize` refuses the ones that would change
    /// the answer, so a client never thinks a parameter was applied when it was not.
    #[serde(flatten)]
    pub other: serde_json::Map<String, Value>,
}

impl ChatRequest {
    /// The client asked for a JSON answer (`json_object` or `json_schema`).
    pub fn wants_json(&self) -> bool {
        self.response_format
            .as_ref()
            .and_then(|v| v.get("type"))
            .and_then(Value::as_str)
            .is_some_and(|t| t == "json_object" || t == "json_schema")
    }
}

impl fmt::Debug for ChatRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChatRequest")
            .field("model", &self.model)
            .field("messages", &self.messages.len())
            .field("stream", &self.stream)
            .finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
pub struct ChatMessage {
    pub role: String,
    #[serde(default)]
    pub content: Option<Content>,
    /// Calls the assistant made (role `assistant`).
    #[serde(default)]
    pub tool_calls: Option<Vec<WireToolCall>>,
    /// The call a `tool` message answers.
    #[serde(default)]
    pub tool_call_id: Option<String>,
    /// Prompt cache breakpoint after this message (`{"type": "ephemeral"}`). Checked in `normalize`.
    #[serde(default)]
    pub cache_control: Option<Value>,
}

#[derive(Deserialize)]
pub struct WireToolCall {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub function: Option<WireFunctionCall>,
}

#[derive(Deserialize)]
pub struct WireFunctionCall {
    #[serde(default)]
    pub name: String,
    /// A JSON string in the OpenAI shape. Some clients send the object itself.
    #[serde(default)]
    pub arguments: Option<Value>,
}

impl fmt::Debug for ChatMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChatMessage")
            .field("role", &self.role)
            .finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
pub enum Content {
    Text(String),
    Parts(Vec<ContentPart>),
}

#[derive(Deserialize)]
pub struct ContentPart {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub text: Option<String>,
    /// `{"url": "...", "detail": "low" | "high" | "auto"}` of an `image_url` part (a plain string
    /// is also taken). Checked in `normalize`; never logged.
    #[serde(default)]
    pub image_url: Option<Value>,
    /// Prompt cache breakpoint after this part. Checked in `normalize`.
    #[serde(default)]
    pub cache_control: Option<Value>,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub enum Stop {
    One(String),
    Many(Vec<String>),
}

#[derive(Debug, Deserialize)]
pub struct StreamOptions {
    #[serde(default)]
    pub include_usage: bool,
}

#[derive(Debug, Serialize)]
pub struct UsageBody {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub prompt_tokens_details: PromptDetails,
    pub completion_tokens_details: CompletionDetails,
    /// Extra detail the OpenAI shape has no field for. Anthropic style cache writes.
    pub cache_write_tokens: u64,
}

#[derive(Debug, Serialize)]
pub struct PromptDetails {
    pub cached_tokens: u64,
    /// Tokens written to the prompt cache by this call (Anthropic). Same number as the top level
    /// `cache_write_tokens`, where OpenRouter style clients look for it.
    pub cache_write_tokens: u64,
}

#[derive(Debug, Serialize)]
pub struct CompletionDetails {
    pub reasoning_tokens: u64,
}

impl From<&Usage> for UsageBody {
    fn from(u: &Usage) -> Self {
        // OpenAI counts cached tokens inside prompt_tokens, so cache reads and writes are added.
        let prompt = u
            .input
            .saturating_add(u.cache_read)
            .saturating_add(u.cache_write);
        // OpenAI counts reasoning tokens inside completion_tokens too.
        let completion = u.output.saturating_add(u.reasoning);
        Self {
            prompt_tokens: prompt,
            completion_tokens: completion,
            total_tokens: prompt.saturating_add(completion),
            prompt_tokens_details: PromptDetails {
                cached_tokens: u.cache_read,
                cache_write_tokens: u.cache_write,
            },
            completion_tokens_details: CompletionDetails {
                reasoning_tokens: u.reasoning,
            },
            cache_write_tokens: u.cache_write,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct ChatCompletion {
    pub id: String,
    pub object: &'static str,
    pub created: u64,
    pub model: String,
    pub choices: Vec<Choice>,
    pub usage: UsageBody,
    /// How a routed request was served: tier, who answered, whether a backup did and why.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub x_graphrt: Option<Value>,
}

#[derive(Serialize)]
pub struct Choice {
    pub index: u32,
    pub message: AssistantMessage,
    pub finish_reason: &'static str,
}

impl fmt::Debug for Choice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Choice")
            .field("finish_reason", &self.finish_reason)
            .finish_non_exhaustive()
    }
}

#[derive(Serialize)]
pub struct AssistantMessage {
    pub role: &'static str,
    /// `null` when the assistant only made tool calls.
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCallOut>,
}

#[derive(Serialize)]
pub struct ToolCallOut {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub function: FunctionOut,
}

#[derive(Serialize)]
pub struct FunctionOut {
    pub name: String,
    pub arguments: String,
}

/// A piece of a tool call in a stream chunk.
#[derive(Serialize)]
pub struct ToolCallChunk {
    pub index: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub kind: Option<&'static str>,
    pub function: FunctionChunk,
}

#[derive(Serialize)]
pub struct FunctionChunk {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub arguments: String,
}

#[derive(Serialize)]
pub struct ChatChunk {
    pub id: String,
    pub object: &'static str,
    pub created: u64,
    pub model: String,
    pub choices: Vec<ChunkChoice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<UsageBody>,
    /// Router extras, only on the final usage chunk.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub x_graphrt: Option<Value>,
}

#[derive(Serialize)]
pub struct ChunkChoice {
    pub index: u32,
    pub delta: ChunkDelta,
    pub finish_reason: Option<&'static str>,
}

#[derive(Serialize, Default)]
pub struct ChunkDelta {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCallChunk>>,
}
