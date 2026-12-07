//! Anthropic Messages API adapter.

use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use reqwest::{Client, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};

use super::sse::SseDecoder;
use super::{
    Credentials, EventStream, FinishReason, NormalizedRequest, NormalizedResponse, Provider,
    ProviderError, StreamEvent, Usage,
};

const ANTHROPIC_VERSION: &str = "2023-06-01";

pub struct AnthropicProvider {
    http: Client,
    base_url: String,
    api_key: Option<String>,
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
        })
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
        let body = request_body(req, stream);
        let mut builder = self
            .http
            .post(format!("{}/v1/messages", self.base_url))
            .header("x-api-key", key)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .json(&body);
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

fn request_body(req: &NormalizedRequest, stream: bool) -> Value {
    let messages: Vec<Value> = req
        .messages
        .iter()
        .map(|m| json!({ "role": m.role.as_str(), "content": m.text }))
        .collect();
    let mut body = json!({
        "model": req.model,
        "max_tokens": req.max_tokens,
        "messages": messages,
        "stream": stream,
    });
    if let Some(obj) = body.as_object_mut() {
        if let Some(system) = &req.system {
            obj.insert("system".into(), json!(system));
        }
        if let Some(t) = req.temperature {
            obj.insert("temperature".into(), json!(t));
        }
        if let Some(p) = req.top_p {
            obj.insert("top_p".into(), json!(p));
        }
        if !req.stop.is_empty() {
            obj.insert("stop_sequences".into(), json!(req.stop));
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
    let body: Value = res.json().await.unwrap_or(Value::Null);
    let message = body["error"]["message"]
        .as_str()
        .unwrap_or("the provider rejected the request")
        .to_owned();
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
}

impl WireUsage {
    /// Anthropic folds thinking tokens into `output_tokens` and reports no separate count,
    /// so `reasoning` stays 0 here. They are billed as output either way.
    fn normalize(&self) -> Usage {
        Usage {
            input: self.input_tokens,
            output: self.output_tokens,
            cache_read: self.cache_read_input_tokens,
            cache_write: self.cache_creation_input_tokens,
            reasoning: 0,
        }
    }
}

fn finish_reason(raw: Option<&str>) -> FinishReason {
    match raw {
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
}

#[async_trait]
impl Provider for AnthropicProvider {
    fn id(&self) -> &'static str {
        "anthropic"
    }

    fn supports(&self, model: &str) -> bool {
        model.starts_with("claude-")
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
        Ok(NormalizedResponse {
            id: msg.id,
            model: if msg.model.is_empty() {
                req.model.clone()
            } else {
                msg.model
            },
            text,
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
        let mut bytes = res.bytes_stream();
        let stream = async_stream_like(move |tx| async move {
            let mut decoder = SseDecoder::new();
            loop {
                // Stop at once when the consumer is gone, so the provider call is cancelled
                // even while the provider is quiet.
                let next = tokio::select! {
                    () = tx.closed() => return,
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
                let events = match decoder.push(&chunk) {
                    Ok(e) => e,
                    Err(_) => {
                        let _ = tx.send(Err(ProviderError::Protocol)).await;
                        return;
                    }
                };
                for ev in events {
                    match translate(ev.event.as_deref(), &ev.data) {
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
        });
        Ok(stream)
    }
}

/// Turn one Anthropic stream event into zero or more normalized events.
fn translate(event: Option<&str>, data: &str) -> Result<Vec<StreamEvent>, ProviderError> {
    let value: Value = serde_json::from_str(data).map_err(|_| ProviderError::Protocol)?;
    let kind = event.or_else(|| value["type"].as_str()).unwrap_or("");
    match kind {
        "message_start" => {
            let usage: WireUsage =
                serde_json::from_value(value["message"]["usage"].clone()).unwrap_or_default();
            Ok(vec![StreamEvent::Usage(usage.normalize())])
        }
        "content_block_delta" => {
            if value["delta"]["type"] == "text_delta"
                && let Some(text) = value["delta"]["text"].as_str()
            {
                return Ok(vec![StreamEvent::Delta(text.to_owned())]);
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
        "error" => match value["error"]["type"].as_str() {
            Some("overloaded_error" | "api_error") => Err(ProviderError::Unavailable("upstream")),
            Some("rate_limit_error") => Err(ProviderError::RateLimited {
                retry_after_secs: None,
            }),
            Some("authentication_error" | "permission_error") => Err(ProviderError::Auth),
            _ => Err(ProviderError::Rejected {
                status: 400,
                message: value["error"]["message"]
                    .as_str()
                    .unwrap_or("the provider rejected the request")
                    .to_owned(),
            }),
        },
        _ => Ok(Vec::new()),
    }
}

/// Build an `EventStream` from a producer task. Dropping the stream drops the receiver, the
/// producer's next send fails, and it returns, which drops the upstream HTTP body and so
/// cancels the provider call.
fn async_stream_like<F, Fut>(producer: F) -> EventStream
where
    F: FnOnce(tokio::sync::mpsc::Sender<Result<StreamEvent, ProviderError>>) -> Fut,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    tokio::spawn(producer(tx));
    Box::pin(ReceiverStream { rx })
}

struct ReceiverStream {
    rx: tokio::sync::mpsc::Receiver<Result<StreamEvent, ProviderError>>,
}

impl futures_util::Stream for ReceiverStream {
    type Item = Result<StreamEvent, ProviderError>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}
