//! OpenAI Chat Completions adapter, for OpenAI itself, for Azure OpenAI, for the vendors
//! that speak the same shape (`compat.rs`: DeepSeek, Qwen, Moonshot, Zhipu, MiniMax) and for
//! Amazon Bedrock's OpenAI compatible endpoint.
//!
//! Azure speaks the same Chat Completions bodies and stream chunks. Only the address
//! (`<endpoint>/openai/deployments/<deployment>/chat/completions?api-version=<version>`),
//! the key header (`api-key`) and the model name differ. Models of an Azure provider are named
//! `azure/<deployment>`, so they never collide with the `gpt-*` names of OpenAI itself; the
//! deployment name is what Azure is asked for.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use futures_util::StreamExt;
use reqwest::Client;
use serde::Deserialize;
use serde_json::{Value, json};

use super::aws::{self, AwsCredentials};
use super::compat::Vendor;
use super::gemini::without_signature;
use super::sse::SseDecoder;
use super::stream::{
    ToolIndexer, error_for_status, is_billing_message, retry_after, spawn_stream, transport_error,
};
use super::{
    Credentials, EventStream, FinishReason, Image, ImageSource, ImageSupport, NormMessage,
    NormalizedRequest, NormalizedResponse, Provider, ProviderError, ResponseFormat, Segment,
    StreamEvent, ToolCall, ToolCallDelta, ToolChoice, Usage,
};

pub const DEFAULT_BASE_URL: &str = "https://api.openai.com";

/// Prefix of the model names of the Azure provider.
pub const AZURE_PREFIX: &str = "azure/";

/// Prefix of the model names of the Bedrock provider: `bedrock/<model id>`, for example
/// `bedrock/qwen.qwen3-235b-a22b-2507-v1:0`. The model id is what Bedrock is asked for.
pub const BEDROCK_PREFIX: &str = "bedrock/";

#[derive(Clone)]
enum Flavor {
    OpenAi,
    Azure {
        api_version: String,
    },
    /// Another vendor's OpenAI compatible API. `base_url` already has the vendor's path prefix.
    Compat(&'static Vendor),
    /// Amazon Bedrock in one region (`/openai/v1/chat/completions` of `bedrock-runtime`), signed
    /// with the task role. Never a caller's key: the role is the router's own account.
    /// Without credentials (outside a task) it is listed and skipped when its turn comes.
    Bedrock {
        region: String,
        credentials: Option<Arc<AwsCredentials>>,
    },
}

pub struct OpenAiProvider {
    http: Client,
    base_url: String,
    api_key: Option<String>,
    flavor: Flavor,
}

impl OpenAiProvider {
    /// `base_url` has no trailing path, for example `https://api.openai.com`.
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
            flavor: Flavor::OpenAi,
        })
    }

    /// An Azure OpenAI resource: `endpoint` is `https://<resource>.cognitiveservices.azure.com` (or
    /// `.openai.azure.com`), `api_version` for example `2025-04-01-preview`.
    pub fn azure(
        endpoint: impl Into<String>,
        api_key: Option<String>,
        api_version: impl Into<String>,
    ) -> Result<Self, reqwest::Error> {
        let mut p = Self::new(endpoint, api_key)?;
        p.flavor = Flavor::Azure {
            api_version: api_version.into(),
        };
        Ok(p)
    }

    /// An OpenAI compatible vendor. `base_url` replaces the vendor's own address (a proxy, a
    /// regional address, a test server); `/chat/completions` is appended to it.
    pub fn compatible(
        vendor: &'static Vendor,
        base_url: Option<String>,
        api_key: Option<String>,
    ) -> Result<Self, reqwest::Error> {
        let mut p = Self::new(
            base_url.unwrap_or_else(|| vendor.base_url.to_owned()),
            api_key,
        )?;
        p.flavor = Flavor::Compat(vendor);
        Ok(p)
    }

    /// Amazon Bedrock in `region`, called as the role `credentials` gives. `base_url` replaces
    /// `https://bedrock-runtime.<region>.amazonaws.com` (a test server).
    pub fn bedrock(
        region: impl Into<String>,
        credentials: Option<AwsCredentials>,
        base_url: Option<String>,
    ) -> Result<Self, reqwest::Error> {
        let region = region.into();
        let base =
            base_url.unwrap_or_else(|| format!("https://bedrock-runtime.{region}.amazonaws.com"));
        let mut p = Self::new(base, None)?;
        p.flavor = Flavor::Bedrock {
            region,
            credentials: credentials.map(Arc::new),
        };
        Ok(p)
    }

    /// One signed call to Bedrock. The body is serialized here because its bytes are signed.
    async fn bedrock_request(
        &self,
        req: &NormalizedRequest,
        creds: &Credentials,
        stream: bool,
        region: &str,
        credentials: Option<&AwsCredentials>,
    ) -> Result<reqwest::RequestBuilder, ProviderError> {
        // The role is the router's account. A caller's key does not make the call theirs, and
        // a request with an own key is not charged, so it is refused instead of given away.
        if creds.api_key.is_some() {
            return Err(ProviderError::Rejected {
                status: 400,
                message: "this model is not served with your own provider key".to_owned(),
            });
        }
        let credentials = credentials.ok_or(ProviderError::NotConfigured)?;
        let keys = credentials
            .keys(&self.http)
            .await
            .ok_or(ProviderError::Unavailable("credentials"))?;
        let mut named = req.clone();
        named.model = req
            .model
            .strip_prefix(BEDROCK_PREFIX)
            .unwrap_or(&req.model)
            .to_owned();
        let mut body = request_body(&named, stream);
        bedrock_adapt(&mut body, &named.model);
        let bytes = serde_json::to_vec(&body).map_err(|_| ProviderError::Protocol)?;
        let url = format!("{}{BEDROCK_PATH}", self.base_url);
        let host = reqwest::Url::parse(&url)
            .ok()
            .and_then(|u| {
                let host = u.host_str()?.to_owned();
                Some(match u.port() {
                    Some(port) => format!("{host}:{port}"),
                    None => host,
                })
            })
            .ok_or(ProviderError::NotConfigured)?;
        let signed = aws::sign(
            &aws::ToSign {
                method: "POST",
                host: &host,
                path: BEDROCK_PATH,
                query: "",
                headers: &[],
                body: &bytes,
                region,
                service: "bedrock",
            },
            &keys,
            SystemTime::now(),
        );
        let mut builder = self
            .http
            .post(url)
            .header("content-type", "application/json")
            .body(bytes);
        for (name, value) in signed {
            builder = builder.header(name, value);
        }
        Ok(builder)
    }

    fn vendor(&self) -> Option<&'static Vendor> {
        match self.flavor {
            Flavor::Compat(v) => Some(v),
            _ => None,
        }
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
        if let Flavor::Bedrock {
            region,
            credentials,
        } = &self.flavor
        {
            let builder = self
                .bedrock_request(req, creds, stream, region, credentials.as_deref())
                .await?;
            return self.finish(builder, stream).await;
        }
        let key = self.key(creds)?;
        let builder = match &self.flavor {
            Flavor::OpenAi => self
                .http
                .post(format!("{}/v1/chat/completions", self.base_url))
                .bearer_auth(key)
                .json(&request_body(req, stream)),
            Flavor::Azure { api_version } => {
                let deployment = req.model.strip_prefix(AZURE_PREFIX).unwrap_or(&req.model);
                // The body names the deployment too, and the reasoning model rules look at it.
                let mut named = req.clone();
                named.model = deployment.to_owned();
                let base = creds.endpoint.as_deref().unwrap_or(&self.base_url);
                self.http
                    .post(format!(
                        "{}/openai/deployments/{deployment}/chat/completions",
                        base.trim_end_matches('/')
                    ))
                    .query(&[("api-version", api_version.as_str())])
                    .header("api-key", key)
                    .json(&request_body(&named, stream))
            }
            Flavor::Compat(vendor) => {
                let mut body = request_body(req, stream);
                vendor.adapt(&mut body, req);
                self.http
                    .post(format!("{}/chat/completions", self.base_url))
                    .bearer_auth(key)
                    .json(&body)
            }
            // Returned above.
            Flavor::Bedrock { .. } => return Err(ProviderError::NotConfigured),
        };
        self.finish(builder, stream).await
    }

    /// Send a built request and turn an error status into the provider error it is.
    async fn finish(
        &self,
        mut builder: reqwest::RequestBuilder,
        stream: bool,
    ) -> Result<reqwest::Response, ProviderError> {
        if !stream {
            builder = builder.timeout(Duration::from_secs(300));
        }
        let res = builder.send().await.map_err(|e| transport_error(&e))?;
        if res.status().is_success() {
            return Ok(res);
        }
        let status = res.status();
        let retry = retry_after(&res);
        let body: Value = res.json().await.unwrap_or(Value::Null);
        if let Some(vendor) = self.vendor() {
            return Err(vendor.error(status, retry, &body));
        }
        // AWS answers `{"message": ...}` for what its front door refuses (signature, permission).
        let message = body["error"]["message"]
            .as_str()
            .or_else(|| body["message"].as_str())
            .unwrap_or("the provider rejected the request")
            .to_owned();
        Err(error_for_status(status, retry, message))
    }
}

const BEDROCK_PATH: &str = "/openai/v1/chat/completions";

/// The most output tokens a Bedrock model gives, where that is under what the router allows.
/// Asking for more is a 400, which would make a backup fail where it could have answered.
fn bedrock_max_output(model: &str) -> Option<u64> {
    model.starts_with("qwen.qwen3").then_some(8_000)
}

/// The OpenAI body as Bedrock's endpoint takes it for the open weight models: the older name of
/// the output limit, capped at what the model gives, and none of the fields only OpenAI has.
fn bedrock_adapt(body: &mut Value, model: &str) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    if let Some(limit) = obj.remove("max_completion_tokens") {
        let limit = match (limit.as_u64(), bedrock_max_output(model)) {
            (Some(asked), Some(most)) => json!(asked.min(most)),
            _ => limit,
        };
        obj.insert("max_tokens".into(), limit);
    }
    obj.remove("seed");
    obj.remove("parallel_tool_calls");
}

/// Models that only accept their default sampling. Sending `temperature`, `top_p` or `stop`
/// to them is a 400, which would turn a fallback into a failure, so they are left out.
fn is_reasoning_model(model: &str) -> bool {
    ["o1", "o3", "o4", "gpt-5"]
        .iter()
        .any(|p| model.starts_with(p))
}

/// The `content` of a user message that has pictures: text and `image_url` parts in order.
fn content_parts(m: &NormMessage) -> Value {
    let parts: Vec<Value> = m
        .segments()
        .into_iter()
        .map(|seg| match seg {
            Segment::Text(t) => json!({ "type": "text", "text": t }),
            Segment::Image(i) => image_part(i),
        })
        .collect();
    Value::Array(parts)
}

fn image_part(i: &Image) -> Value {
    let url = match &i.source {
        ImageSource::Data { mime, base64 } => format!("data:{mime};base64,{base64}"),
        ImageSource::Url(u) => u.clone(),
    };
    let mut inner = json!({ "url": url });
    if let (Some(o), Some(d)) = (inner.as_object_mut(), &i.detail) {
        o.insert("detail".into(), json!(d));
    }
    json!({ "type": "image_url", "image_url": inner })
}

/// Models of OpenAI that take pictures. A model that is not listed here is refused with a clear
/// 400 by the router, before any provider call.
fn openai_vision(model: &str) -> bool {
    const TEXT_ONLY: &[&str] = &[
        "gpt-3.5",
        "o1-mini",
        "o1-preview",
        "o3-mini",
        "gpt-4-0",
        "gpt-4-32k",
        "gpt-4o-audio",
        "gpt-4o-realtime",
        "gpt-4o-transcribe",
        "gpt-4o-mini-transcribe",
        "gpt-4o-mini-tts",
        "gpt-4o-mini-realtime",
        "gpt-4o-mini-audio",
    ];
    if model == "gpt-4"
        || TEXT_ONLY.iter().any(|p| model.starts_with(p))
        || model.contains("instruct")
    {
        return false;
    }
    [
        "gpt-4o",
        "chatgpt-4o",
        "gpt-4.1",
        "gpt-4.5",
        "gpt-4-turbo",
        "gpt-4-vision",
        "gpt-5",
        "o1",
        "o3",
        "o4",
    ]
    .iter()
    .any(|p| model.starts_with(p))
}

/// One normalized message as OpenAI messages. Tool results are their own `tool` messages,
/// ahead of the user's text; an assistant message with calls has `content: null` when it
/// said nothing (the shape OpenAI itself returns).
fn push_message(out: &mut Vec<Value>, m: &NormMessage) {
    for r in &m.tool_results {
        out.push(json!({
            "role": "tool",
            "tool_call_id": without_signature(&r.call_id),
            "content": r.content
        }));
    }
    if !m.tool_calls.is_empty() {
        let calls: Vec<Value> = m
            .tool_calls
            .iter()
            .map(|c| {
                json!({
                    "id": without_signature(&c.id),
                    "type": "function",
                    "function": { "name": c.name, "arguments": c.arguments },
                })
            })
            .collect();
        let content = if m.text.is_empty() {
            Value::Null
        } else {
            json!(m.text)
        };
        out.push(json!({ "role": "assistant", "content": content, "tool_calls": calls }));
    } else if !m.images.is_empty() {
        out.push(json!({ "role": m.role.as_str(), "content": content_parts(m) }));
    } else if !m.text.is_empty() || m.tool_results.is_empty() {
        out.push(json!({ "role": m.role.as_str(), "content": m.text }));
    }
}

fn request_body(req: &NormalizedRequest, stream: bool) -> Value {
    let mut messages: Vec<Value> = Vec::with_capacity(req.messages.len() + 1);
    if let Some(system) = &req.system {
        messages.push(json!({ "role": "system", "content": system }));
    }
    for m in &req.messages {
        push_message(&mut messages, m);
    }
    let mut body = json!({
        "model": req.model,
        "messages": messages,
        "max_completion_tokens": req.max_tokens,
        "stream": stream,
    });
    if let Some(obj) = body.as_object_mut() {
        if stream {
            obj.insert("stream_options".into(), json!({ "include_usage": true }));
        }
        if !req.tools.is_empty() {
            let tools: Vec<Value> = req
                .tools
                .iter()
                .map(|t| {
                    let mut f = json!({ "name": t.name, "parameters": t.parameters });
                    if let (Some(o), Some(d)) = (f.as_object_mut(), &t.description) {
                        o.insert("description".into(), json!(d));
                    }
                    json!({ "type": "function", "function": f })
                })
                .collect();
            obj.insert("tools".into(), Value::Array(tools));
            match &req.tool_choice {
                None => {}
                Some(ToolChoice::Auto) => {
                    obj.insert("tool_choice".into(), json!("auto"));
                }
                Some(ToolChoice::None) => {
                    obj.insert("tool_choice".into(), json!("none"));
                }
                Some(ToolChoice::Required) => {
                    obj.insert("tool_choice".into(), json!("required"));
                }
                Some(ToolChoice::Named(n)) => {
                    obj.insert(
                        "tool_choice".into(),
                        json!({ "type": "function", "function": { "name": n } }),
                    );
                }
            }
            if let Some(p) = req.parallel_tool_calls {
                obj.insert("parallel_tool_calls".into(), json!(p));
            }
        }
        if let Some(seed) = req.seed {
            obj.insert("seed".into(), json!(seed));
        }
        // Only the reasoning models know the field; the others would answer 400.
        if let (Some(effort), true) = (&req.reasoning_effort, is_reasoning_model(&req.model)) {
            obj.insert("reasoning_effort".into(), json!(effort));
        }
        match &req.response_format {
            None => {}
            Some(ResponseFormat::JsonObject) => {
                obj.insert("response_format".into(), json!({ "type": "json_object" }));
            }
            Some(ResponseFormat::JsonSchema {
                name,
                schema,
                strict,
            }) => {
                obj.insert(
                    "response_format".into(),
                    json!({
                        "type": "json_schema",
                        "json_schema": { "name": name, "schema": schema, "strict": strict },
                    }),
                );
            }
        }
        if !is_reasoning_model(&req.model) {
            if let Some(t) = req.temperature {
                obj.insert("temperature".into(), json!(t));
            }
            if let Some(p) = req.top_p {
                obj.insert("top_p".into(), json!(p));
            }
            if !req.stop.is_empty() {
                obj.insert("stop".into(), json!(req.stop));
            }
        }
    }
    body
}

#[derive(Debug, Default, Deserialize)]
struct WireUsage {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
    #[serde(default)]
    prompt_tokens_details: Option<PromptDetails>,
    #[serde(default)]
    completion_tokens_details: Option<CompletionDetails>,
    /// DeepSeek's own name for cached tokens, next to `prompt_tokens_details`.
    #[serde(default)]
    prompt_cache_hit_tokens: Option<u64>,
    /// Kimi K2 reported cached tokens here.
    #[serde(default)]
    cached_tokens: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
struct PromptDetails {
    #[serde(default)]
    cached_tokens: u64,
    /// Tokens this request wrote to the cache, billed apart: Kimi's name, then Model Studio's.
    #[serde(default)]
    cache_write_tokens: u64,
    #[serde(default)]
    cache_creation_input_tokens: u64,
}

#[derive(Debug, Default, Deserialize)]
struct CompletionDetails {
    #[serde(default)]
    reasoning_tokens: u64,
}

impl WireUsage {
    /// OpenAI counts cached tokens inside `prompt_tokens` and reasoning tokens inside
    /// `completion_tokens`. Billing prices each kind on its own, so they are split out here
    /// and nothing is counted twice. The compatible vendors do the same; where one reports
    /// cache writes they are inside `prompt_tokens` too.
    fn normalize(&self) -> Usage {
        let details = self.prompt_tokens_details.as_ref();
        let cached = details
            .map(|d| d.cached_tokens)
            .filter(|c| *c > 0)
            .or(self.prompt_cache_hit_tokens)
            .or(self.cached_tokens)
            .unwrap_or(0)
            .min(self.prompt_tokens);
        let written = details
            .map_or(0, |d| {
                d.cache_write_tokens.max(d.cache_creation_input_tokens)
            })
            .min(self.prompt_tokens - cached);
        let reasoning = self
            .completion_tokens_details
            .as_ref()
            .map_or(0, |d| d.reasoning_tokens)
            .min(self.completion_tokens);
        Usage {
            input: self.prompt_tokens - cached - written,
            output: self.completion_tokens - reasoning,
            cache_read: cached,
            cache_write: written,
            reasoning,
        }
    }
}

fn finish_reason(raw: Option<&str>) -> FinishReason {
    match raw {
        Some("tool_calls" | "function_call") => FinishReason::ToolCalls,
        Some("length") => FinishReason::Length,
        Some("content_filter") => FinishReason::ContentFilter,
        _ => FinishReason::Stop,
    }
}

#[derive(Deserialize)]
struct Completion {
    #[serde(default)]
    id: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    choices: Vec<WireChoice>,
    #[serde(default)]
    usage: Option<WireUsage>,
}

#[derive(Deserialize)]
struct WireChoice {
    #[serde(default)]
    message: Option<WireMessage>,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct WireMessage {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    refusal: Option<String>,
    #[serde(default)]
    tool_calls: Vec<WireCall>,
}

#[derive(Deserialize)]
struct WireCall {
    #[serde(default)]
    id: String,
    #[serde(default)]
    function: Option<WireFunction>,
}

#[derive(Deserialize)]
struct WireFunction {
    #[serde(default)]
    name: String,
    #[serde(default)]
    arguments: Option<Value>,
}

/// Arguments as JSON text. Some servers send the object itself instead of a string.
fn arguments_text(raw: Option<&Value>) -> String {
    match raw {
        None | Some(Value::Null) => "{}".to_owned(),
        Some(Value::String(s)) if s.trim().is_empty() => "{}".to_owned(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

#[async_trait]
impl Provider for OpenAiProvider {
    fn id(&self) -> &'static str {
        match self.flavor {
            Flavor::OpenAi => "openai",
            Flavor::Azure { .. } => "azure",
            Flavor::Compat(vendor) => vendor.id,
            Flavor::Bedrock { .. } => "bedrock",
        }
    }

    fn configured(&self) -> bool {
        match &self.flavor {
            Flavor::Bedrock { credentials, .. } => credentials.is_some(),
            _ => self.api_key.is_some(),
        }
    }

    fn supports(&self, model: &str) -> bool {
        match self.flavor {
            Flavor::OpenAi => {
                model.starts_with("gpt-")
                    || model.starts_with("chatgpt-")
                    || is_reasoning_model(model)
            }
            Flavor::Azure { .. } => model
                .strip_prefix(AZURE_PREFIX)
                .is_some_and(|deployment| !deployment.is_empty()),
            Flavor::Compat(vendor) => vendor.supports(model),
            Flavor::Bedrock { .. } => model
                .strip_prefix(BEDROCK_PREFIX)
                .is_some_and(|id| !id.is_empty()),
        }
    }

    fn images(&self, model: &str) -> ImageSupport {
        match self.flavor {
            // The deployment name says nothing about the model; Azure answers a 400 for one that
            // takes no pictures, and that answer is passed on.
            Flavor::Azure { .. } => ImageSupport::InlineAndUrl,
            Flavor::Compat(vendor) => vendor.images(model),
            // The open weight text models. A model that reads pictures says so in the routing
            // config (`vision: true`).
            Flavor::Bedrock { .. } => ImageSupport::None,
            Flavor::OpenAi if openai_vision(model) => ImageSupport::InlineAndUrl,
            Flavor::OpenAi => ImageSupport::None,
        }
    }

    async fn chat(
        &self,
        req: &NormalizedRequest,
        creds: &Credentials,
    ) -> Result<NormalizedResponse, ProviderError> {
        let res = self.send(req, creds, false).await?;
        let value: Value = res.json().await.map_err(|_| ProviderError::Protocol)?;
        // MiniMax reports an error inside a 200.
        if let Some(err) = self.vendor().and_then(|v| v.body_error(&value)) {
            return Err(err);
        }
        let body: Completion =
            serde_json::from_value(value).map_err(|_| ProviderError::Protocol)?;
        let choice = body
            .choices
            .into_iter()
            .next()
            .ok_or(ProviderError::Protocol)?;
        let message = choice.message.ok_or(ProviderError::Protocol)?;
        let refused = message.refusal.as_deref().is_some_and(|r| !r.is_empty());
        let tool_calls: Vec<ToolCall> = message
            .tool_calls
            .iter()
            .enumerate()
            .filter_map(|(i, c)| {
                let f = c.function.as_ref()?;
                Some(ToolCall {
                    // A server that gives no id still gets a usable one.
                    id: if c.id.is_empty() {
                        format!("call_{i}")
                    } else {
                        c.id.clone()
                    },
                    name: f.name.clone(),
                    arguments: arguments_text(f.arguments.as_ref()),
                })
            })
            .collect();
        Ok(NormalizedResponse {
            id: body.id,
            model: if body.model.is_empty() {
                req.model.clone()
            } else {
                body.model
            },
            text: message.content.unwrap_or_default(),
            finish: if refused {
                FinishReason::ContentFilter
            } else {
                finish_reason(choice.finish_reason.as_deref())
            },
            usage: body.usage.unwrap_or_default().normalize(),
            tool_calls,
        })
    }

    async fn chat_stream(
        &self,
        req: &NormalizedRequest,
        creds: &Credentials,
    ) -> Result<EventStream, ProviderError> {
        let res = self.send(req, creds, true).await?;
        let mut bytes = res.bytes_stream();
        let vendor = self.vendor();
        Ok(spawn_stream(move |tx| async move {
            let mut decoder = SseDecoder::new();
            let mut tools = ToolIndexer::default();
            loop {
                let next = tokio::select! {
                    () = tx.closed() => return,
                    next = bytes.next() => next,
                };
                let Some(chunk) = next else { break };
                let Ok(chunk) = chunk else {
                    let _ = tx.send(Err(ProviderError::Unavailable("stream"))).await;
                    return;
                };
                let Ok(events) = decoder.push(&chunk) else {
                    let _ = tx.send(Err(ProviderError::Protocol)).await;
                    return;
                };
                for ev in events {
                    match translate(&ev.data, &mut tools, vendor) {
                        Ok(items) => {
                            for item in items {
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
        }))
    }
}

/// One chunk of an OpenAI stream as zero or more normalized events. `vendor` is set for a
/// compatible vendor, whose own error codes are read first.
fn translate(
    data: &str,
    tools: &mut ToolIndexer,
    vendor: Option<&'static Vendor>,
) -> Result<Vec<StreamEvent>, ProviderError> {
    if data.trim() == "[DONE]" {
        return Ok(Vec::new());
    }
    let value: Value = serde_json::from_str(data).map_err(|_| ProviderError::Protocol)?;
    if let Some(err) = vendor.and_then(|v| v.body_error(&value)) {
        return Err(err);
    }
    if value.get("error").is_some() {
        return Err(match value["error"]["type"].as_str() {
            Some("server_error" | "service_unavailable") => ProviderError::Unavailable("upstream"),
            Some("rate_limit_exceeded" | "insufficient_quota") => ProviderError::RateLimited {
                retry_after_secs: None,
            },
            _ if value["error"]["message"]
                .as_str()
                .is_some_and(is_billing_message) =>
            {
                ProviderError::Unavailable("billing")
            }
            _ => ProviderError::Rejected {
                status: 400,
                message: value["error"]["message"]
                    .as_str()
                    .unwrap_or("the provider rejected the request")
                    .to_owned(),
            },
        });
    }
    let mut out = Vec::new();
    if let Some(u) = value.get("usage").filter(|u| !u.is_null())
        && let Ok(usage) = serde_json::from_value::<WireUsage>(u.clone())
    {
        out.push(StreamEvent::Usage(usage.normalize()));
    }
    if let Some(choice) = value["choices"].get(0) {
        // Reasoning text of the compatible vendors. It is not passed on; it only says the model
        // is at work, so the wait for the first token is not taken for silence.
        if choice["delta"]["reasoning_content"]
            .as_str()
            .is_some_and(|r| !r.is_empty())
        {
            out.push(StreamEvent::Thinking);
        }
        if let Some(text) = choice["delta"]["content"].as_str()
            && !text.is_empty()
        {
            out.push(StreamEvent::Delta(text.to_owned()));
        }
        if let Some(calls) = choice["delta"]["tool_calls"].as_array() {
            for call in calls {
                let id = call["id"].as_str().filter(|i| !i.is_empty());
                let key = call["index"].as_u64();
                let index = tools.index(key, id.is_some());
                out.push(StreamEvent::ToolCall(ToolCallDelta {
                    index,
                    id: id.map(str::to_owned),
                    name: call["function"]["name"]
                        .as_str()
                        .filter(|n| !n.is_empty())
                        .map(str::to_owned),
                    arguments: match &call["function"]["arguments"] {
                        Value::String(s) => s.clone(),
                        Value::Null => String::new(),
                        other => other.to_string(),
                    },
                }));
            }
        }
        if choice["delta"]["refusal"]
            .as_str()
            .is_some_and(|r| !r.is_empty())
        {
            out.push(StreamEvent::Finish(FinishReason::ContentFilter));
        } else if let Some(reason) = choice["finish_reason"].as_str() {
            out.push(StreamEvent::Finish(finish_reason(Some(reason))));
        }
    }
    Ok(out)
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    fn wire(v: Value) -> WireUsage {
        serde_json::from_value(v).expect("usage")
    }

    #[test]
    fn cached_and_reasoning_tokens_are_split_out_not_counted_twice() {
        let u = wire(json!({
            "prompt_tokens": 1000, "completion_tokens": 300,
            "prompt_tokens_details": {"cached_tokens": 400},
            "completion_tokens_details": {"reasoning_tokens": 120}
        }))
        .normalize();
        assert_eq!(
            u,
            Usage {
                input: 600,
                output: 180,
                cache_read: 400,
                cache_write: 0,
                reasoning: 120
            }
        );
        // The pieces add back up to what the provider reported.
        assert_eq!(u.input + u.cache_read, 1000);
        assert_eq!(u.output + u.reasoning, 300);
    }

    #[test]
    fn a_detail_larger_than_its_total_does_not_underflow() {
        let u = wire(json!({
            "prompt_tokens": 10, "completion_tokens": 5,
            "prompt_tokens_details": {"cached_tokens": 99},
            "completion_tokens_details": {"reasoning_tokens": 99}
        }))
        .normalize();
        assert_eq!(
            (u.input, u.cache_read, u.output, u.reasoning),
            (0, 10, 0, 5)
        );
    }

    #[test]
    fn stream_chunks_become_events() {
        let delta = translate(
            r#"{"choices":[{"delta":{"content":"hi"},"finish_reason":null}]}"#,
            &mut ToolIndexer::default(),
            None,
        )
        .expect("ok");
        assert!(matches!(delta.as_slice(), [StreamEvent::Delta(t)] if t == "hi"));
        let last = translate(
            r#"{"choices":[],"usage":{"prompt_tokens":4,"completion_tokens":2}}"#,
            &mut ToolIndexer::default(),
            None,
        )
        .expect("ok");
        assert!(matches!(
            last.as_slice(),
            [StreamEvent::Usage(Usage {
                input: 4,
                output: 2,
                ..
            })]
        ));
        let stop = translate(
            r#"{"choices":[{"delta":{},"finish_reason":"length"}]}"#,
            &mut ToolIndexer::default(),
            None,
        )
        .expect("ok");
        assert!(matches!(
            stop.as_slice(),
            [StreamEvent::Finish(FinishReason::Length)]
        ));
        assert!(
            translate("[DONE]", &mut ToolIndexer::default(), None)
                .expect("ok")
                .is_empty()
        );
        assert!(matches!(
            translate("nope", &mut ToolIndexer::default(), None),
            Err(ProviderError::Protocol)
        ));
        assert!(matches!(
            translate(
                r#"{"error":{"type":"server_error","message":"x"}}"#,
                &mut ToolIndexer::default(),
                None
            ),
            Err(ProviderError::Unavailable(_))
        ));
    }

    #[test]
    fn reasoning_models_get_no_sampling_options() {
        let req = |model: &str| NormalizedRequest {
            model: model.into(),
            system: Some("s".into()),
            messages: Vec::new(),
            max_tokens: 9,
            temperature: Some(0.5),
            top_p: Some(0.9),
            stop: vec!["x".into()],
            tools: Vec::new(),
            tool_choice: None,
            parallel_tool_calls: None,
            seed: None,
            reasoning_effort: None,
            response_format: None,
            cache: Default::default(),
        };
        let plain = request_body(&req("gpt-4o-mini"), true);
        assert_eq!(plain["temperature"], 0.5);
        assert_eq!(plain["stop"], json!(["x"]));
        assert_eq!(plain["stream_options"], json!({"include_usage": true}));
        assert_eq!(plain["max_completion_tokens"], 9);
        assert_eq!(
            plain["messages"][0],
            json!({"role": "system", "content": "s"})
        );
        let o = request_body(&req("o3-mini"), false);
        assert!(o.get("temperature").is_none() && o.get("stop").is_none());
        assert!(o.get("stream_options").is_none());
    }
}
