//! Anthropic Messages API adapter.

use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use reqwest::{Client, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};

use super::claude;
use super::sse::SseDecoder;
use super::stream::{ToolIndexer, is_billing_message, is_out_of_credit, spawn_stream};
use super::{
    Credentials, EventStream, FinishReason, ForcedTool, Image, ImageSource, ImageSupport,
    NormMessage, NormalizedRequest, NormalizedResponse, Provider, ProviderError, Role, Segment,
    StreamEvent, ToolCall, ToolCallDelta, ToolChoice, Usage,
};

const ANTHROPIC_VERSION: &str = claude::API_VERSION;

/// Anthropic refuses a request with more than 4 cache breakpoints.
const MAX_BREAKPOINTS: usize = 4;

/// Default for [`CachePolicy::min_tokens`]. This is the highest minimum a cacheable prefix has
/// on the Claude models (below it Anthropic caches nothing), so a prefix this long is cached on
/// every model of the tiers.
pub const DEFAULT_CACHE_MIN_TOKENS: u64 = 4_096;

/// When the router adds prompt cache breakpoints the client did not ask for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CachePolicy {
    /// Mark the tool definitions and the system prompt when the request has no `cache_control`.
    pub auto: bool,
    /// Prefixes shorter than this (in estimated tokens) are not marked.
    pub min_tokens: u64,
}

impl Default for CachePolicy {
    fn default() -> Self {
        Self {
            auto: true,
            min_tokens: DEFAULT_CACHE_MIN_TOKENS,
        }
    }
}

pub struct AnthropicProvider {
    http: Client,
    base_url: String,
    api_key: Option<String>,
    /// Sent as `anthropic-workspace-id` when set. A key that is not tied to one workspace needs it.
    workspace_id: Option<String>,
    cache: CachePolicy,
}

impl AnthropicProvider {
    /// `base_url` has no trailing path, for example `https://api.anthropic.com`.
    pub fn new(
        base_url: impl Into<String>,
        api_key: Option<String>,
    ) -> Result<Self, reqwest::Error> {
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .build()?;
        Ok(Self {
            http,
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            api_key,
            workspace_id: None,
            cache: CachePolicy::default(),
        })
    }

    /// Automatic breakpoints (see [`CachePolicy`]). Breakpoints the client sets are always sent.
    #[must_use]
    pub fn with_cache_policy(mut self, cache: CachePolicy) -> Self {
        self.cache = cache;
        self
    }

    /// The workspace every call is made in (header `anthropic-workspace-id`). Not sent with a
    /// key the caller brought (`x-graphrt-provider-key`): that key has its own workspace.
    #[must_use]
    pub fn with_workspace(mut self, workspace_id: Option<String>) -> Self {
        self.workspace_id = workspace_id.filter(|w| !w.trim().is_empty());
        self
    }

    fn key<'a>(&'a self, creds: &'a Credentials) -> Result<&'a str, ProviderError> {
        creds
            .api_key
            .as_deref()
            .or(self.api_key.as_deref())
            .ok_or(ProviderError::NotConfigured)
    }

    async fn send(
        &self,
        req: &NormalizedRequest,
        creds: &Credentials,
        stream: bool,
    ) -> Result<reqwest::Response, ProviderError> {
        let key = self.key(creds)?;
        let body = request_body(req, stream, self.cache);
        let mut builder = self
            .http
            .post(format!("{}/v1/messages", self.base_url))
            .header("x-api-key", key)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .json(&body);
        // The workspace the caller stored with its own key wins; the router's own workspace only
        // goes with the router's own key.
        let workspace = match (&creds.workspace_id, &creds.api_key) {
            (Some(own), _) => Some(own),
            (None, None) => self.workspace_id.as_ref(),
            (None, Some(_)) => None,
        };
        if let Some(workspace) = workspace {
            builder = builder.header("anthropic-workspace-id", workspace);
        }
        if !stream {
            builder = builder.timeout(Duration::from_secs(300));
        }
        let res = builder.send().await.map_err(|e| {
            if e.is_timeout() {
                ProviderError::Unavailable("timeout")
            } else {
                ProviderError::Unavailable("connection")
            }
        })?;
        if res.status().is_success() {
            return Ok(res);
        }
        Err(error_from_response(res).await)
    }
}

/// Anthropic accepts only `[a-zA-Z0-9_-]` in a tool call id. Ids from other providers (and
/// the router's own for Gemini) can hold more, so every other character becomes `_`. The same
/// rule is applied to the call and to its result, so they still match.
fn tool_id(id: &str) -> String {
    // The router's own Gemini ids lose their thought signature first: Claude has no use for it.
    super::gemini::without_signature(id)
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// A picture as an Anthropic content block (inline base64, or an address Anthropic fetches).
fn image_block(i: &Image) -> Value {
    let source = match &i.source {
        ImageSource::Data { mime, base64 } => {
            json!({ "type": "base64", "media_type": mime, "data": base64 })
        }
        ImageSource::Url(u) => json!({ "type": "url", "url": u }),
    };
    json!({ "type": "image", "source": source })
}

/// Bytes a picture counts for when the prompt cache minimum is estimated: about 1600 tokens.
const IMAGE_BYTES_ESTIMATE: usize = 4_800;

fn ephemeral() -> Value {
    json!({ "type": "ephemeral" })
}

/// `cache` puts a breakpoint after the last block of the message. A message with no block
/// (empty text) cannot carry one: Anthropic refuses `cache_control` on an empty text block.
fn message_json(m: &NormMessage, cache: bool) -> Value {
    let plain = m.tool_calls.is_empty() && m.tool_results.is_empty() && m.images.is_empty();
    if plain && !cache {
        return json!({ "role": m.role.as_str(), "content": m.text });
    }
    let mut blocks: Vec<Value> = Vec::new();
    // Results come first in the user turn, then the user's own words.
    for r in &m.tool_results {
        blocks.push(json!({
            "type": "tool_result",
            "tool_use_id": tool_id(&r.call_id),
            "content": r.content,
        }));
    }
    for seg in m.segments() {
        match seg {
            Segment::Text(t) => blocks.push(json!({ "type": "text", "text": t })),
            Segment::Image(i) => blocks.push(image_block(i)),
        }
    }
    for c in &m.tool_calls {
        // The arguments were checked to be a JSON object when the request came in.
        let input: Value = serde_json::from_str(&c.arguments).unwrap_or_else(|_| json!({}));
        blocks.push(json!({
            "type": "tool_use",
            "id": tool_id(&c.id),
            "name": c.name,
            "input": input,
        }));
    }
    if cache && let Some(o) = blocks.last_mut().and_then(Value::as_object_mut) {
        o.insert("cache_control".into(), ephemeral());
    }
    json!({ "role": m.role.as_str(), "content": blocks })
}

/// Where the breakpoints of one request go: indices into the system blocks, the tools and the
/// messages.
#[derive(Debug, Default, PartialEq, Eq)]
struct Breakpoints {
    system: Vec<usize>,
    tools: Vec<usize>,
    messages: Vec<usize>,
}

/// The system prompt as separate texts, one per system message.
fn system_blocks(req: &NormalizedRequest) -> Vec<&str> {
    if !req.cache.system_blocks.is_empty() {
        return req.cache.system_blocks.iter().map(String::as_str).collect();
    }
    req.system
        .as_deref()
        .filter(|s| !s.is_empty())
        .into_iter()
        .collect()
}

/// Rough token count of a text. Bytes over 3 leans high on purpose: a prefix marked a little
/// under the real minimum is simply not cached by Anthropic (no write, no charge), while one
/// left unmarked above it would be paid in full on every call.
fn estimate_tokens(bytes: usize) -> u64 {
    u64::try_from(bytes).unwrap_or(u64::MAX).div_ceil(3)
}

fn tool_bytes(t: &super::ToolDef) -> usize {
    t.name.len() + t.description.as_deref().map_or(0, str::len) + t.parameters.to_string().len()
}

fn breakpoints(req: &NormalizedRequest, policy: CachePolicy) -> Breakpoints {
    let blocks = system_blocks(req);
    let mut found = if req.cache.explicit() {
        Breakpoints {
            system: req
                .cache
                .system
                .iter()
                .copied()
                .filter(|i| *i < blocks.len())
                .collect(),
            tools: req
                .cache
                .tools
                .iter()
                .copied()
                .filter(|i| *i < req.tools.len())
                .collect(),
            messages: req
                .cache
                .messages
                .iter()
                .copied()
                .filter(|i| *i < req.messages.len())
                .collect(),
        }
    } else if policy.auto {
        // The client set none. Mark what repeats on every call. The prefix order is tools, system,
        // messages, so a mark on the last tool caches the tools, one on the system caches both,
        // and one on a message caches everything up to it.
        let tool_bytes: usize = req.tools.iter().map(tool_bytes).sum();
        let system_bytes: usize = blocks.iter().map(|b| b.len()).sum();
        let tools = estimate_tokens(tool_bytes);
        let prefix = tool_bytes.saturating_add(system_bytes);
        Breakpoints {
            tools: if tools >= policy.min_tokens && !req.tools.is_empty() {
                vec![req.tools.len() - 1]
            } else {
                Vec::new()
            },
            system: if estimate_tokens(prefix) >= policy.min_tokens && !blocks.is_empty() {
                vec![blocks.len() - 1]
            } else {
                Vec::new()
            },
            messages: conversation_breakpoints(req, prefix, policy),
        }
    } else {
        Breakpoints::default()
    };
    // Over the limit of 4, the earliest in prefix order (tools, system, messages) go first:
    // the later a breakpoint, the more of the conversation it covers.
    let mut excess = (found.tools.len() + found.system.len() + found.messages.len())
        .saturating_sub(MAX_BREAKPOINTS);
    for list in [&mut found.tools, &mut found.system, &mut found.messages] {
        let drop = excess.min(list.len());
        list.drain(..drop);
        excess -= drop;
    }
    found
}

/// Bytes a message adds to the prompt, roughly.
fn message_bytes(m: &NormMessage) -> usize {
    m.text.len()
        + m.images.len() * IMAGE_BYTES_ESTIMATE
        + m.tool_calls
            .iter()
            .map(|c| c.name.len() + c.arguments.len())
            .sum::<usize>()
        + m.tool_results
            .iter()
            .map(|r| r.content.len())
            .sum::<usize>()
}

/// Breakpoints in the conversation of a request that has none from the client. A conversation
/// that goes on (at least user, assistant, user) is sent again with more at the end on the next
/// call, so the last message is marked: that call writes the cache of everything before and
/// including it, and the next one reads it. The user message of the turn before (two places
/// back, the roles alternate) is marked too. That is where the last call put its mark, so the
/// next call reads the cache exactly there and does not depend on Anthropic looking back for
/// it over the blocks added since. A prefix shorter than `policy.min_tokens` is not marked.
///
/// The marks never change a byte of the prompt: `cache_control` is not part of what is cached,
/// and every other byte of a message is a function of that message alone (no timestamps, ids
/// or reordering), so the messages of one call are the start of the next call.
fn conversation_breakpoints(
    req: &NormalizedRequest,
    prefix_bytes: usize,
    policy: CachePolicy,
) -> Vec<usize> {
    let n = req.messages.len();
    if n < 3 || req.messages[n - 1].role != Role::User {
        return Vec::new();
    }
    let mut total = prefix_bytes;
    let mut marks = Vec::new();
    for (i, m) in req.messages.iter().enumerate() {
        total = total.saturating_add(message_bytes(m));
        if (i == n - 1 || i == n - 3) && estimate_tokens(total) >= policy.min_tokens {
            marks.push(i);
        }
    }
    marks
}

/// The system prompt: a plain string, or blocks when a breakpoint falls inside it. Each block
/// runs up to a breakpoint (neighbours without one are folded into the next block), and a
/// rest after the last breakpoint is a block of its own.
fn system_json(blocks: &[&str], marks: &[usize]) -> Value {
    if marks.is_empty() {
        return json!(blocks.join("\n\n"));
    }
    let mut out: Vec<Value> = Vec::new();
    let mut start = 0;
    let mut ends: Vec<usize> = marks.to_vec();
    ends.sort_unstable();
    ends.dedup();
    for end in ends {
        out.push(json!({
            "type": "text",
            "text": blocks[start..=end].join("\n\n"),
            "cache_control": ephemeral(),
        }));
        start = end + 1;
    }
    if start < blocks.len() {
        out.push(json!({ "type": "text", "text": blocks[start..].join("\n\n") }));
    }
    Value::Array(out)
}

/// Does this Claude model take `output_config.effort`? Opus from 4.5, Sonnet from 4.6, Haiku
/// from 5, and Fable and Mythos. The older ones answer 400 to the field, so they are not sent it.
///
/// A model name is `claude-<family>-<major>[-<minor>][-<date>]`; the Claude 3 names
/// (`claude-3-5-sonnet-...`) start with the number and are all too old.
fn takes_effort(model: &str) -> bool {
    let mut parts = model.strip_prefix("claude-").unwrap_or(model).split('-');
    let family = parts.next().unwrap_or("");
    let Some(major) = parts.next().and_then(|p| p.parse::<u32>().ok()) else {
        return false;
    };
    // A date (`20250514`) right after the major means there is no minor.
    let minor = parts
        .next()
        .filter(|p| p.len() <= 2)
        .and_then(|p| p.parse::<u32>().ok())
        .unwrap_or(0);
    match family {
        "fable" | "mythos" => true,
        "opus" => (major, minor) >= (4, 5),
        "sonnet" => (major, minor) >= (4, 6),
        "haiku" => major >= 5,
        _ => false,
    }
}

/// Can this Claude model be asked not to think at all (`thinking: {"type": "disabled"}`)?
/// From the thinking types table of platform.claude.com/docs/en/build-with-claude/thinking/
/// reference/configuration (read 2026-12-26): of the models that think when the field is left
/// out, Haiku 5.5, Opus 5 and Sonnet 5 take it (Haiku 5.5 and Opus 5 at `high` effort or
/// lower). Every other one that thinks by default answers 400: Fable, Mythos, Opus 5.5 and 5.6,
/// Sonnet 5.5 (it takes only `between_tools`, which still thinks between tool calls) and
/// Sonnet 5.6. The 4.x models do not think unless asked, and the router never asks, so they
/// are left alone. A model not named here, a newer one included, is not sent the field.
fn can_skip_thinking(model: &str) -> bool {
    let mut parts = model.strip_prefix("claude-").unwrap_or(model).split('-');
    let family = parts.next().unwrap_or("");
    let Some(major) = parts.next().and_then(|p| p.parse::<u32>().ok()) else {
        return false;
    };
    let minor = parts
        .next()
        .filter(|p| p.len() <= 2)
        .and_then(|p| p.parse::<u32>().ok())
        .unwrap_or(0);
    matches!(
        (family, major, minor),
        ("haiku", 5, 5) | ("opus", 5, 0) | ("sonnet", 5, 0)
    )
}

/// The `output_config.effort` to send: what the caller asked for (`reasoning_effort`), in
/// Claude's words. Claude has no level under `low`, so `none` and `minimal` are `low`; `none`
/// also turns thinking off where the model allows it (see [`thinking_off`]). Nothing is sent
/// when the caller did not ask (the model's own default applies) or the model does not know
/// the field.
fn effort(req: &NormalizedRequest) -> Option<&'static str> {
    if !takes_effort(&req.model) {
        return None;
    }
    match req.reasoning_effort.as_deref()? {
        "none" | "minimal" | "low" => Some("low"),
        "medium" => Some("medium"),
        "high" => Some("high"),
        _ => None,
    }
}

/// `reasoning_effort: "none"` on a model that can stop thinking: send
/// `thinking: {"type": "disabled"}` with the `low` effort, so no thinking tokens are spent.
/// On the models that always think, `none` stays `low` effort only, as it was.
fn thinking_off(req: &NormalizedRequest) -> bool {
    req.reasoning_effort.as_deref() == Some("none") && can_skip_thinking(&req.model)
}

fn request_body(req: &NormalizedRequest, stream: bool, policy: CachePolicy) -> Value {
    let marks = breakpoints(req, policy);
    let messages: Vec<Value> = req
        .messages
        .iter()
        .enumerate()
        .map(|(i, m)| message_json(m, marks.messages.contains(&i)))
        .collect();
    let mut body = json!({
        "model": req.model,
        "max_tokens": req.max_tokens,
        "messages": messages,
        "stream": stream,
    });
    if let Some(obj) = body.as_object_mut() {
        let blocks = system_blocks(req);
        if !blocks.is_empty() {
            obj.insert("system".into(), system_json(&blocks, &marks.system));
        }
        // Claude has no switch for JSON, so it is asked in words. The instruction goes last, so
        // the cached prefix in front of it does not change.
        if let Some(format) = &req.response_format {
            let note = json!({ "type": "text", "text": format.instruction() });
            let system = match obj.remove("system") {
                Some(Value::Array(mut parts)) => {
                    parts.push(note);
                    Value::Array(parts)
                }
                Some(Value::String(text)) => json!([{ "type": "text", "text": text }, note]),
                _ => json!([note]),
            };
            obj.insert("system".into(), system);
        }
        // Claude 4.7 and later refuse any sampling value but their defaults, Claude 4.5 and
        // 4.6 refuse temperature and top_p together (see `claude.rs`). What a model refuses is
        // left out, as for the OpenAI reasoning models.
        if let Some(t) = req.temperature {
            obj.insert("temperature".into(), json!(t));
        }
        if let Some(p) = req.top_p {
            obj.insert("top_p".into(), json!(p));
        }
        claude::strip_sampling(obj, claude::sampling_for(&req.model, ANTHROPIC_VERSION));
        if !req.stop.is_empty() {
            obj.insert("stop_sequences".into(), json!(req.stop));
        }
        if let Some(effort) = effort(req) {
            obj.insert("output_config".into(), json!({ "effort": effort }));
        }
        if thinking_off(req) {
            obj.insert("thinking".into(), json!({ "type": "disabled" }));
        }
        if !req.tools.is_empty() {
            let tools: Vec<Value> = req
                .tools
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    let mut tool = json!({ "name": t.name, "input_schema": t.parameters });
                    if let (Some(o), Some(d)) = (tool.as_object_mut(), &t.description) {
                        o.insert("description".into(), json!(d));
                    }
                    if let (Some(o), true) = (tool.as_object_mut(), marks.tools.contains(&i)) {
                        o.insert("cache_control".into(), ephemeral());
                    }
                    tool
                })
                .collect();
            obj.insert("tools".into(), Value::Array(tools));
            // `disable_parallel_tool_use` rides on the tool choice, so asking for one call
            // at a time without a choice sends the default one.
            let one_at_a_time = req.parallel_tool_calls == Some(false);
            let choice = match (&req.tool_choice, one_at_a_time) {
                (Some(ToolChoice::None), _) => Some(json!({ "type": "none" })),
                (Some(ToolChoice::Auto), false) | (None, false) => None,
                (Some(ToolChoice::Auto) | None, true) => {
                    Some(json!({ "type": "auto", "disable_parallel_tool_use": true }))
                }
                (Some(ToolChoice::Required), p) => {
                    Some(json!({ "type": "any", "disable_parallel_tool_use": p }))
                }
                (Some(ToolChoice::Named(name)), p) => {
                    Some(json!({ "type": "tool", "name": name, "disable_parallel_tool_use": p }))
                }
            };
            if let Some(mut c) = choice {
                // Only send the flag when it is on; the default is off.
                if let Some(o) = c.as_object_mut()
                    && o.get("disable_parallel_tool_use") == Some(&json!(false))
                {
                    o.remove("disable_parallel_tool_use");
                }
                obj.insert("tool_choice".into(), c);
            }
        }
    }
    body
}

async fn error_from_response(res: reqwest::Response) -> ProviderError {
    let status = res.status();
    let retry_after = res
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    let provider_request_id = res
        .headers()
        .get("request-id")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.chars().take(64).collect::<String>());
    let body: Value = res.json().await.unwrap_or(Value::Null);
    // Facts only: the status, Anthropic's error type and its request id (to ask them about it).
    // Not the message, which can quote the request.
    tracing::warn!(
        target: "graphrt_router::provider",
        provider = "anthropic",
        status = status.as_u16(),
        error_type = body["error"]["type"].as_str().unwrap_or("unknown"),
        error_code = error_code(&body),
        retry_after_secs = retry_after,
        provider_request_id = provider_request_id.as_deref(),
        "provider answered with an error"
    );
    let message = body["error"]["message"]
        .as_str()
        .unwrap_or("the provider rejected the request")
        .to_owned();
    classify_error(status, retry_after, message)
}

/// Anthropic's `error.details.error_code` (`ramp_limit_exceeded`, `enforced_spend_limit_reached`,
/// ...), which tells a ramp limit from a rate limit with the same 429. Only a short word of
/// lowercase letters and `_` is taken: it is a code, never text that could quote the request.
fn error_code(body: &Value) -> Option<&str> {
    body["error"]["details"]["error_code"]
        .as_str()
        .filter(|c| !c.is_empty() && c.len() <= 64)
        .filter(|c| c.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'))
}

/// What an Anthropic error answer means for the router: the key's fault, a rate limit, the
/// provider being down, or a refusal of the request itself. Also used by `/v1/messages`, which
/// passes the answer on as it came and only needs to know whether another key should be tried.
pub(crate) fn classify_error(
    status: StatusCode,
    retry_after: Option<u64>,
    message: String,
) -> ProviderError {
    // Credit used up: Anthropic answers 400 `invalid_request_error` ("Your credit balance is too low
    // to access the Anthropic API"), and a billing 402 is treated the same. That is our account,
    // not the caller's request, so the next provider of the tier is tried (the breaker pauses this
    // one after a few of them) instead of the 400 going to the client.
    if is_out_of_credit(status, &message) {
        return ProviderError::Unavailable("billing");
    }
    if is_key_setup_error(status, &message) {
        return ProviderError::Unavailable("key_config");
    }
    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => ProviderError::Auth,
        StatusCode::TOO_MANY_REQUESTS => ProviderError::RateLimited {
            retry_after_secs: retry_after,
        },
        s if s.is_server_error() || s.as_u16() == 529 => ProviderError::Unavailable("upstream"),
        s => ProviderError::Rejected {
            status: s.as_u16(),
            message,
        },
    }
}

/// Whether Anthropic refused the call because of how the key is set up rather than what the
/// request asks: a wrong or unknown `anthropic-workspace-id`, or a key that does not belong to
/// that workspace (a 400, 403 or 404 that speaks of the workspace). That is the key's fault, not
/// the caller's: another key, or the next provider, can answer the same request. A request the
/// caller got wrong (a bad field, too many tokens) never names the workspace, so it stays a
/// rejection that goes back to the caller.
fn is_key_setup_error(status: StatusCode, message: &str) -> bool {
    matches!(status.as_u16(), 400 | 403 | 404) && message.to_ascii_lowercase().contains("workspace")
}

#[derive(Debug, Default, Deserialize)]
struct WireUsage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    cache_read_input_tokens: u64,
    #[serde(default)]
    cache_creation_input_tokens: u64,
    #[serde(default)]
    output_tokens_details: Option<OutputDetails>,
}

#[derive(Debug, Default, Deserialize)]
struct OutputDetails {
    #[serde(default)]
    thinking_tokens: u64,
}

impl WireUsage {
    /// Anthropic counts thinking inside `output_tokens` and, where it says how much, reports it
    /// as `output_tokens_details.thinking_tokens` (in the final usage of a stream, the
    /// `message_delta`). That part is moved to `reasoning`, so the two still add up to what
    /// Anthropic billed. No price book prices reasoning apart for Claude, so billing prices it
    /// as output, as before. Without the field `reasoning` stays 0 and all of it is `output`.
    fn normalize(&self) -> Usage {
        let reasoning = self
            .output_tokens_details
            .as_ref()
            .map_or(0, |d| d.thinking_tokens)
            .min(self.output_tokens);
        Usage {
            input: self.input_tokens,
            output: self.output_tokens - reasoning,
            cache_read: self.cache_read_input_tokens,
            cache_write: self.cache_creation_input_tokens,
            reasoning,
        }
    }
}

fn finish_reason(raw: Option<&str>) -> FinishReason {
    match raw {
        Some("tool_use") => FinishReason::ToolCalls,
        Some("max_tokens") => FinishReason::Length,
        Some("refusal") => FinishReason::ContentFilter,
        _ => FinishReason::Stop,
    }
}

#[derive(Deserialize)]
struct MessageBody {
    #[serde(default)]
    id: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    content: Vec<ContentBlock>,
    #[serde(default)]
    stop_reason: Option<String>,
    #[serde(default)]
    usage: WireUsage,
}

#[derive(Deserialize)]
struct ContentBlock {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    input: Option<Value>,
}

#[async_trait]
impl Provider for AnthropicProvider {
    fn id(&self) -> &'static str {
        "anthropic"
    }

    fn supports(&self, model: &str) -> bool {
        model.starts_with("claude-")
    }

    fn configured(&self) -> bool {
        self.api_key.is_some()
    }

    fn forced_tool(&self, model: &str) -> ForcedTool {
        claude::forced_tool(model)
    }

    fn images(&self, model: &str) -> ImageSupport {
        // Every Claude 3 and later model reads pictures; Claude 1, 2 and Instant do not.
        let old = ["claude-1", "claude-2", "claude-instant"];
        if old.iter().any(|p| model.starts_with(p)) {
            ImageSupport::None
        } else {
            ImageSupport::InlineAndUrl
        }
    }

    async fn chat(
        &self,
        req: &NormalizedRequest,
        creds: &Credentials,
    ) -> Result<NormalizedResponse, ProviderError> {
        let res = self.send(req, creds, false).await?;
        let msg: MessageBody = res.json().await.map_err(|_| ProviderError::Protocol)?;
        let text: String = msg
            .content
            .iter()
            .filter(|b| b.kind == "text")
            .filter_map(|b| b.text.as_deref())
            .collect();
        let tool_calls: Vec<ToolCall> = msg
            .content
            .iter()
            .filter(|b| b.kind == "tool_use")
            .filter_map(|b| {
                Some(ToolCall {
                    id: b.id.clone()?,
                    name: b.name.clone()?,
                    arguments: b
                        .input
                        .as_ref()
                        .map_or_else(|| "{}".to_owned(), Value::to_string),
                })
            })
            .collect();
        Ok(NormalizedResponse {
            id: msg.id,
            model: if msg.model.is_empty() {
                req.model.clone()
            } else {
                msg.model
            },
            text,
            tool_calls,
            finish: finish_reason(msg.stop_reason.as_deref()),
            usage: msg.usage.normalize(),
        })
    }

    async fn chat_stream(
        &self,
        req: &NormalizedRequest,
        creds: &Credentials,
    ) -> Result<EventStream, ProviderError> {
        let res = self.send(req, creds, true).await?;
        // Anthropic's id of this call comes with the headers, before any token. Kept so that a
        // stream that goes quiet can be asked about (see below).
        let provider_request_id = res
            .headers()
            .get("request-id")
            .and_then(|v| v.to_str().ok())
            .map(|v| v.chars().take(64).collect::<String>());
        let model = req.model.clone();
        let mut bytes = res.bytes_stream();
        let stream = spawn_stream(move |tx| async move {
            let mut decoder = SseDecoder::new();
            let mut tools = ToolIndexer::default();
            let opened = std::time::Instant::now();
            let mut bytes_seen = false;
            let mut token_seen = false;
            // What Anthropic said in `message_start` (the first usage report) and when, so a
            // call that then goes quiet can be told apart: did Anthropic read the prompt from
            // its cache, write it, or say nothing at all?
            let mut started: Option<(crate::provider::Usage, u64)> = None;
            // When Claude began to reason, if it did: a call that was dropped while it was
            // reasoning is a slow answer, not a dead provider.
            let mut thinking_ms: Option<u64> = None;
            loop {
                // Stop at once when the consumer is gone, so the provider call is cancelled
                // even while the provider is quiet.
                let next = tokio::select! {
                    () = tx.closed() => {
                        // Gone before the first token: the router gave up waiting (first token
                        // timeout) or the client hung up. Say which call it was, and whether
                        // Anthropic had said anything yet, so it can be asked about with its id.
                        if !token_seen {
                            tracing::warn!(
                                target: "graphrt_router::provider",
                                provider = "anthropic",
                                model = %model,
                                provider_request_id = provider_request_id.as_deref(),
                                bytes_received = bytes_seen,
                                message_start_ms = started.map(|(_, ms)| ms),
                                input_tokens = started.map(|(u, _)| u.input),
                                cache_read_tokens = started.map(|(u, _)| u.cache_read),
                                cache_write_tokens = started.map(|(u, _)| u.cache_write),
                                thinking_started_ms = thinking_ms,
                                waited_ms = u64::try_from(opened.elapsed().as_millis()).unwrap_or(u64::MAX),
                                "provider stream dropped before its first token"
                            );
                        }
                        return;
                    }
                    next = bytes.next() => next,
                };
                let Some(chunk) = next else { break };
                let chunk = match chunk {
                    Ok(c) => c,
                    Err(_) => {
                        let _ = tx.send(Err(ProviderError::Unavailable("stream"))).await;
                        return;
                    }
                };
                bytes_seen = true;
                let events = match decoder.push(&chunk) {
                    Ok(e) => e,
                    Err(_) => {
                        let _ = tx.send(Err(ProviderError::Protocol)).await;
                        return;
                    }
                };
                for ev in events {
                    match translate(ev.event.as_deref(), &ev.data, &mut tools) {
                        Ok(items) => {
                            for item in items {
                                if started.is_none()
                                    && let StreamEvent::Usage(u) = &item
                                {
                                    started = Some((
                                        *u,
                                        u64::try_from(opened.elapsed().as_millis())
                                            .unwrap_or(u64::MAX),
                                    ));
                                }
                                if matches!(item, StreamEvent::Thinking) {
                                    // One sign of life is enough: the rest of the reasoning
                                    // events say nothing new.
                                    if thinking_ms.is_some() || token_seen {
                                        continue;
                                    }
                                    thinking_ms = Some(
                                        u64::try_from(opened.elapsed().as_millis())
                                            .unwrap_or(u64::MAX),
                                    );
                                }
                                let first_token = !token_seen
                                    && matches!(
                                        item,
                                        StreamEvent::Delta(_)
                                            | StreamEvent::ToolCall(_)
                                            | StreamEvent::Finish(_)
                                    );
                                if first_token {
                                    token_seen = true;
                                    // How long the reasoning took before the first token, to
                                    // set the first token timeout by what really happens.
                                    if let Some(began) = thinking_ms {
                                        tracing::info!(
                                            target: "graphrt_router::provider",
                                            provider = "anthropic",
                                            model = %model,
                                            thinking_started_ms = began,
                                            first_token_ms = u64::try_from(opened.elapsed().as_millis()).unwrap_or(u64::MAX),
                                            "provider reasoned before its first token"
                                        );
                                    }
                                }
                                if tx.send(Ok(item)).await.is_err() {
                                    return;
                                }
                            }
                        }
                        Err(err) => {
                            let _ = tx.send(Err(err)).await;
                            return;
                        }
                    }
                }
            }
        });
        Ok(stream)
    }
}

/// Turn one Anthropic stream event into zero or more normalized events.
fn translate(
    event: Option<&str>,
    data: &str,
    tools: &mut ToolIndexer,
) -> Result<Vec<StreamEvent>, ProviderError> {
    let value: Value = serde_json::from_str(data).map_err(|_| ProviderError::Protocol)?;
    let kind = event.or_else(|| value["type"].as_str()).unwrap_or("");
    match kind {
        "message_start" => {
            let usage: WireUsage =
                serde_json::from_value(value["message"]["usage"].clone()).unwrap_or_default();
            Ok(vec![StreamEvent::Usage(usage.normalize())])
        }
        "content_block_start" => {
            let block = &value["content_block"];
            if block["type"] == "tool_use" {
                let index = tools.index(value["index"].as_u64(), true);
                return Ok(vec![StreamEvent::ToolCall(ToolCallDelta {
                    index,
                    id: block["id"].as_str().map(str::to_owned),
                    name: block["name"].as_str().map(str::to_owned),
                    arguments: String::new(),
                })]);
            }
            // Claude reasons before it answers (on by default from Opus 5 and Sonnet 5.5, and
            // the reasoning text is left out unless asked for). The block opening is the only
            // sign of it for a while, so it is passed on as a sign of life.
            if matches!(
                block["type"].as_str(),
                Some("thinking" | "redacted_thinking")
            ) {
                return Ok(vec![StreamEvent::Thinking]);
            }
            Ok(Vec::new())
        }
        "content_block_delta" => {
            if value["delta"]["type"] == "text_delta"
                && let Some(text) = value["delta"]["text"].as_str()
            {
                return Ok(vec![StreamEvent::Delta(text.to_owned())]);
            }
            if value["delta"]["type"] == "input_json_delta"
                && let Some(part) = value["delta"]["partial_json"].as_str()
                && !part.is_empty()
            {
                let index = tools.index(value["index"].as_u64(), false);
                return Ok(vec![StreamEvent::ToolCall(ToolCallDelta {
                    index,
                    id: None,
                    name: None,
                    arguments: part.to_owned(),
                })]);
            }
            if matches!(
                value["delta"]["type"].as_str(),
                Some("thinking_delta" | "signature_delta")
            ) {
                return Ok(vec![StreamEvent::Thinking]);
            }
            Ok(Vec::new())
        }
        "message_delta" => {
            let mut out = Vec::new();
            if let Ok(usage) = serde_json::from_value::<WireUsage>(value["usage"].clone()) {
                out.push(StreamEvent::Usage(usage.normalize()));
            }
            if let Some(reason) = value["delta"]["stop_reason"].as_str() {
                out.push(StreamEvent::Finish(finish_reason(Some(reason))));
            }
            Ok(out)
        }
        "error" => {
            let kind = value["error"]["type"].as_str();
            tracing::warn!(
                target: "graphrt_router::provider",
                provider = "anthropic",
                error_type = kind.unwrap_or("unknown"),
                "provider sent an error event in the stream"
            );
            match kind {
                Some("overloaded_error" | "api_error") => {
                    Err(ProviderError::Unavailable("upstream"))
                }
                Some("rate_limit_error") => Err(ProviderError::RateLimited {
                    retry_after_secs: None,
                }),
                Some("authentication_error" | "permission_error") => Err(ProviderError::Auth),
                Some("billing_error") => Err(ProviderError::Unavailable("billing")),
                _ if value["error"]["message"]
                    .as_str()
                    .is_some_and(is_billing_message) =>
                {
                    Err(ProviderError::Unavailable("billing"))
                }
                _ => Err(ProviderError::Rejected {
                    status: 400,
                    message: value["error"]["message"]
                        .as_str()
                        .unwrap_or("the provider rejected the request")
                        .to_owned(),
                }),
            }
        }
        _ => Ok(Vec::new()),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{ProviderError, StreamEvent, ToolIndexer, is_key_setup_error, translate};

    fn events(kind: &str, data: &serde_json::Value) -> Result<Vec<StreamEvent>, ProviderError> {
        translate(Some(kind), &data.to_string(), &mut ToolIndexer::default())
    }

    #[test]
    fn a_workspace_the_key_does_not_fit_is_the_keys_fault_not_the_callers() {
        use reqwest::StatusCode;
        for (status, message) in [
            (400, "Workspace wrkspc_01 not found"),
            (
                400,
                "The API key does not belong to the workspace given in anthropic-workspace-id",
            ),
            (403, "This key has no access to the workspace"),
            (404, "workspace not found"),
        ] {
            let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST);
            assert!(is_key_setup_error(status, message), "{status} {message}");
        }
        for (status, message) in [
            (
                400,
                "max_tokens: 900000 > 64000, which is the maximum allowed for this model",
            ),
            (400, "messages.0.content: Input should be a valid list"),
            (400, "prompt is too long: 250000 tokens > 200000 maximum"),
            (429, "workspace rate limit exceeded"),
            (500, "workspace service error"),
        ] {
            let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST);
            assert!(!is_key_setup_error(status, message), "{status} {message}");
        }
    }

    #[test]
    fn the_error_code_is_a_code_or_nothing() {
        use serde_json::json;
        let body = |code: serde_json::Value| json!({"error": {"type": "rate_limit_error", "details": {"error_code": code}}});
        assert_eq!(
            super::error_code(&body(json!("ramp_limit_exceeded"))),
            Some("ramp_limit_exceeded")
        );
        for bad in [
            json!("Your prompt: hello"),
            json!(""),
            json!(7),
            json!("x".repeat(65)),
        ] {
            assert_eq!(super::error_code(&body(bad.clone())), None, "{bad}");
        }
        assert_eq!(super::error_code(&json!({"error": {"type": "x"}})), None);
    }

    #[test]
    fn effort_is_for_the_models_that_know_it() {
        for model in [
            "claude-opus-5-5",
            "claude-opus-5",
            "claude-opus-4-8",
            "claude-opus-4-5",
            "claude-opus-4-5-20251101",
            "claude-sonnet-5-5",
            "claude-sonnet-5",
            "claude-sonnet-4-6",
            "claude-haiku-5-5",
            "claude-fable-5-2",
            "claude-mythos-5-2",
        ] {
            assert!(super::takes_effort(model), "{model}");
        }
        for model in [
            "claude-opus-4-1",
            "claude-opus-4-20250514",
            "claude-sonnet-4-5",
            "claude-sonnet-4-5-20250929",
            "claude-sonnet-4-20250514",
            "claude-haiku-4-5",
            "claude-3-5-sonnet-20241022",
            "claude-3-haiku-20240307",
            "claude-2.1",
            "claude-instant-1.2",
        ] {
            assert!(!super::takes_effort(model), "{model}");
        }
    }

    #[test]
    fn reasoning_is_a_sign_of_life_and_carries_no_text() {
        // Opus 5.5 and Sonnet 5.5 reason by default and leave the text out: the block opening
        // is all that comes for a while.
        for (kind, data) in [
            (
                "content_block_start",
                json!({"index": 0, "content_block": {"type": "thinking", "thinking": ""}}),
            ),
            (
                "content_block_start",
                json!({"index": 0, "content_block": {"type": "redacted_thinking", "data": "x"}}),
            ),
            (
                "content_block_delta",
                json!({"index": 0, "delta": {"type": "thinking_delta", "thinking": "private"}}),
            ),
            (
                "content_block_delta",
                json!({"index": 0, "delta": {"type": "signature_delta", "signature": "s"}}),
            ),
        ] {
            let out = events(kind, &data).unwrap_or_default();
            assert!(
                matches!(out.as_slice(), [StreamEvent::Thinking]),
                "{kind} {data}"
            );
        }
        // A text block opening says nothing yet, and a ping is not the model.
        let text = json!({"index": 1, "content_block": {"type": "text", "text": ""}});
        assert!(
            events("content_block_start", &text)
                .unwrap_or_default()
                .is_empty()
        );
        assert!(
            events("ping", &json!({"type": "ping"}))
                .unwrap_or_default()
                .is_empty()
        );
    }

    #[test]
    fn a_billing_error_in_the_stream_is_the_provider_unavailable() {
        for error in [
            json!({"type": "billing_error", "message": "x"}),
            json!({"type": "invalid_request_error", "message": "Your credit balance is too low"}),
        ] {
            let err = events("error", &json!({ "error": error }));
            assert!(
                matches!(err, Err(ProviderError::Unavailable("billing"))),
                "{error}"
            );
        }
        let err = events(
            "error",
            &json!({"error": {"type": "invalid_request_error", "message": "bad input"}}),
        );
        assert!(matches!(
            err,
            Err(ProviderError::Rejected { status: 400, .. })
        ));
    }
}
