//! OpenAI Chat Completions adapter.

use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use reqwest::Client;
use serde::Deserialize;
use serde_json::{Value, json};

use super::sse::SseDecoder;
use super::stream::{error_for_status, retry_after, spawn_stream, transport_error};
use super::{
    Credentials, EventStream, FinishReason, NormalizedRequest, NormalizedResponse, Provider,
    ProviderError, StreamEvent, Usage,
};

pub const DEFAULT_BASE_URL: &str = "https://api.openai.com";

pub struct OpenAiProvider {
    http: Client,
    base_url: String,
    api_key: Option<String>,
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
        let mut builder = self
            .http
            .post(format!("{}/v1/chat/completions", self.base_url))
            .bearer_auth(key)
            .json(&request_body(req, stream));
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
        let message = body["error"]["message"]
            .as_str()
            .unwrap_or("the provider rejected the request")
            .to_owned();
        Err(error_for_status(status, retry, message))
    }
}

/// Models that only accept their default sampling. Sending `temperature`, `top_p` or `stop`
/// to them is a 400, which would turn a fallback into a failure, so they are left out.
fn is_reasoning_model(model: &str) -> bool {
    ["o1", "o3", "o4", "gpt-5"]
        .iter()
        .any(|p| model.starts_with(p))
}

fn request_body(req: &NormalizedRequest, stream: bool) -> Value {
    let mut messages: Vec<Value> = Vec::with_capacity(req.messages.len() + 1);
    if let Some(system) = &req.system {
        messages.push(json!({ "role": "system", "content": system }));
    }
    messages.extend(
        req.messages
            .iter()
            .map(|m| json!({ "role": m.role.as_str(), "content": m.text })),
    );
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
}

#[derive(Debug, Default, Deserialize)]
struct PromptDetails {
    #[serde(default)]
    cached_tokens: u64,
}

#[derive(Debug, Default, Deserialize)]
struct CompletionDetails {
    #[serde(default)]
    reasoning_tokens: u64,
}

impl WireUsage {
    /// OpenAI counts cached tokens inside `prompt_tokens` and reasoning tokens inside
    /// `completion_tokens`. Billing prices each kind on its own, so they are split out here
    /// and nothing is counted twice.
    fn normalize(&self) -> Usage {
        let cached = self
            .prompt_tokens_details
            .as_ref()
            .map_or(0, |d| d.cached_tokens)
            .min(self.prompt_tokens);
        let reasoning = self
            .completion_tokens_details
            .as_ref()
            .map_or(0, |d| d.reasoning_tokens)
            .min(self.completion_tokens);
        Usage {
            input: self.prompt_tokens - cached,
            output: self.completion_tokens - reasoning,
            cache_read: cached,
            cache_write: 0,
            reasoning,
        }
    }
}

fn finish_reason(raw: Option<&str>) -> FinishReason {
    match raw {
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
}

#[async_trait]
impl Provider for OpenAiProvider {
    fn id(&self) -> &'static str {
        "openai"
    }

    fn supports(&self, model: &str) -> bool {
        model.starts_with("gpt-") || model.starts_with("chatgpt-") || is_reasoning_model(model)
    }

    async fn chat(
        &self,
        req: &NormalizedRequest,
        creds: &Credentials,
    ) -> Result<NormalizedResponse, ProviderError> {
        let res = self.send(req, creds, false).await?;
        let body: Completion = res.json().await.map_err(|_| ProviderError::Protocol)?;
        let choice = body
            .choices
            .into_iter()
            .next()
            .ok_or(ProviderError::Protocol)?;
        let message = choice.message.ok_or(ProviderError::Protocol)?;
        let refused = message.refusal.as_deref().is_some_and(|r| !r.is_empty());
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
        })
    }

    async fn chat_stream(
        &self,
        req: &NormalizedRequest,
        creds: &Credentials,
    ) -> Result<EventStream, ProviderError> {
        let res = self.send(req, creds, true).await?;
        let mut bytes = res.bytes_stream();
        Ok(spawn_stream(move |tx| async move {
            let mut decoder = SseDecoder::new();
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
                    match translate(&ev.data) {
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

/// One chunk of an OpenAI stream as zero or more normalized events.
fn translate(data: &str) -> Result<Vec<StreamEvent>, ProviderError> {
    if data.trim() == "[DONE]" {
        return Ok(Vec::new());
    }
    let value: Value = serde_json::from_str(data).map_err(|_| ProviderError::Protocol)?;
    if value.get("error").is_some() {
        return Err(match value["error"]["type"].as_str() {
            Some("server_error" | "service_unavailable") => ProviderError::Unavailable("upstream"),
            Some("rate_limit_exceeded" | "insufficient_quota") => ProviderError::RateLimited {
                retry_after_secs: None,
            },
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
        if let Some(text) = choice["delta"]["content"].as_str()
            && !text.is_empty()
        {
            out.push(StreamEvent::Delta(text.to_owned()));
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
        let delta = translate(r#"{"choices":[{"delta":{"content":"hi"},"finish_reason":null}]}"#)
            .expect("ok");
        assert!(matches!(delta.as_slice(), [StreamEvent::Delta(t)] if t == "hi"));
        let last = translate(r#"{"choices":[],"usage":{"prompt_tokens":4,"completion_tokens":2}}"#)
            .expect("ok");
        assert!(matches!(
            last.as_slice(),
            [StreamEvent::Usage(Usage {
                input: 4,
                output: 2,
                ..
            })]
        ));
        let stop = translate(r#"{"choices":[{"delta":{},"finish_reason":"length"}]}"#).expect("ok");
        assert!(matches!(
            stop.as_slice(),
            [StreamEvent::Finish(FinishReason::Length)]
        ));
        assert!(translate("[DONE]").expect("ok").is_empty());
        assert!(matches!(translate("nope"), Err(ProviderError::Protocol)));
        assert!(matches!(
            translate(r#"{"error":{"type":"server_error","message":"x"}}"#),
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
