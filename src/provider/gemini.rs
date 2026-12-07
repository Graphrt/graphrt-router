//! Google Gemini (Generative Language API) adapter.
//!
//! Use a key from a paid project: Google reads and learns from prompts sent on the free tier.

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
    ProviderError, Role, StreamEvent, Usage,
};

pub const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com";

pub struct GeminiProvider {
    http: Client,
    base_url: String,
    api_key: Option<String>,
}

impl GeminiProvider {
    /// `base_url` has no trailing path, for example `https://generativelanguage.googleapis.com`.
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
        let url = if stream {
            format!(
                "{}/v1beta/models/{}:streamGenerateContent?alt=sse",
                self.base_url, req.model
            )
        } else {
            format!(
                "{}/v1beta/models/{}:generateContent",
                self.base_url, req.model
            )
        };
        let mut builder = self
            .http
            .post(url)
            // In a header, not the query string, so the key never lands in a URL log.
            .header("x-goog-api-key", key)
            .json(&request_body(req));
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
        // Google answers a bad key with a 400, not a 401.
        let bad_key = body["error"]["details"]
            .as_array()
            .is_some_and(|d| d.iter().any(|x| x["reason"] == "API_KEY_INVALID"));
        if bad_key {
            return Err(ProviderError::Auth);
        }
        let message = body["error"]["message"]
            .as_str()
            .unwrap_or("the provider rejected the request")
            .to_owned();
        Err(error_for_status(status, retry, message))
    }
}

fn request_body(req: &NormalizedRequest) -> Value {
    let contents: Vec<Value> = req
        .messages
        .iter()
        .map(|m| {
            let role = match m.role {
                Role::User => "user",
                Role::Assistant => "model",
            };
            json!({ "role": role, "parts": [{ "text": m.text }] })
        })
        .collect();
    let mut config = json!({ "maxOutputTokens": req.max_tokens });
    if let Some(obj) = config.as_object_mut() {
        if let Some(t) = req.temperature {
            obj.insert("temperature".into(), json!(t));
        }
        if let Some(p) = req.top_p {
            obj.insert("topP".into(), json!(p));
        }
        if !req.stop.is_empty() {
            obj.insert("stopSequences".into(), json!(req.stop));
        }
    }
    let mut body = json!({ "contents": contents, "generationConfig": config });
    if let (Some(obj), Some(system)) = (body.as_object_mut(), &req.system) {
        obj.insert(
            "systemInstruction".into(),
            json!({ "parts": [{ "text": system }] }),
        );
    }
    body
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireUsage {
    #[serde(default)]
    prompt_token_count: u64,
    #[serde(default)]
    candidates_token_count: u64,
    #[serde(default)]
    cached_content_token_count: u64,
    #[serde(default)]
    thoughts_token_count: u64,
}

impl WireUsage {
    /// `promptTokenCount` includes the cached tokens, while thinking tokens are reported
    /// apart from `candidatesTokenCount`. Both are billed, each as its own kind.
    fn normalize(&self) -> Usage {
        let cached = self.cached_content_token_count.min(self.prompt_token_count);
        Usage {
            input: self.prompt_token_count - cached,
            output: self.candidates_token_count,
            cache_read: cached,
            cache_write: 0,
            reasoning: self.thoughts_token_count,
        }
    }
}

fn finish_reason(raw: &str) -> FinishReason {
    match raw {
        "MAX_TOKENS" => FinishReason::Length,
        "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" | "IMAGE_SAFETY"
        | "LANGUAGE" => FinishReason::ContentFilter,
        _ => FinishReason::Stop,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Response {
    #[serde(default)]
    response_id: String,
    #[serde(default)]
    model_version: String,
    #[serde(default)]
    candidates: Vec<Candidate>,
    #[serde(default)]
    usage_metadata: Option<WireUsage>,
    #[serde(default)]
    prompt_feedback: Option<PromptFeedback>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PromptFeedback {
    #[serde(default)]
    block_reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Candidate {
    #[serde(default)]
    content: Option<Content>,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct Content {
    #[serde(default)]
    parts: Vec<Part>,
}

#[derive(Deserialize)]
struct Part {
    #[serde(default)]
    text: Option<String>,
    /// A summary of the model's thinking. Not part of the answer.
    #[serde(default)]
    thought: bool,
}

fn answer_text(c: &Candidate) -> String {
    c.content
        .iter()
        .flat_map(|c| &c.parts)
        .filter(|p| !p.thought)
        .filter_map(|p| p.text.as_deref())
        .collect()
}

#[async_trait]
impl Provider for GeminiProvider {
    fn id(&self) -> &'static str {
        "gemini"
    }

    fn supports(&self, model: &str) -> bool {
        model.starts_with("gemini-")
    }

    async fn chat(
        &self,
        req: &NormalizedRequest,
        creds: &Credentials,
    ) -> Result<NormalizedResponse, ProviderError> {
        let res = self.send(req, creds, false).await?;
        let body: Response = res.json().await.map_err(|_| ProviderError::Protocol)?;
        let blocked = body
            .prompt_feedback
            .as_ref()
            .and_then(|f| f.block_reason.as_deref())
            .is_some();
        let usage = body.usage_metadata.unwrap_or_default().normalize();
        let model = if body.model_version.is_empty() {
            req.model.clone()
        } else {
            body.model_version
        };
        let Some(candidate) = body.candidates.first() else {
            // Nothing came back and Google said why: the prompt was blocked.
            return if blocked {
                Ok(NormalizedResponse {
                    id: body.response_id,
                    model,
                    text: String::new(),
                    finish: FinishReason::ContentFilter,
                    usage,
                })
            } else {
                Err(ProviderError::Protocol)
            };
        };
        Ok(NormalizedResponse {
            id: body.response_id,
            model,
            text: answer_text(candidate),
            finish: candidate
                .finish_reason
                .as_deref()
                .map_or(FinishReason::Stop, finish_reason),
            usage,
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

/// One chunk of a Gemini stream (a whole `GenerateContentResponse`) as normalized events.
fn translate(data: &str) -> Result<Vec<StreamEvent>, ProviderError> {
    let value: Value = serde_json::from_str(data).map_err(|_| ProviderError::Protocol)?;
    if value.get("error").is_some() {
        return Err(match value["error"]["status"].as_str() {
            Some("UNAVAILABLE" | "INTERNAL" | "DEADLINE_EXCEEDED") => {
                ProviderError::Unavailable("upstream")
            }
            Some("RESOURCE_EXHAUSTED") => ProviderError::RateLimited {
                retry_after_secs: None,
            },
            Some("UNAUTHENTICATED" | "PERMISSION_DENIED") => ProviderError::Auth,
            _ => ProviderError::Rejected {
                status: 400,
                message: value["error"]["message"]
                    .as_str()
                    .unwrap_or("the provider rejected the request")
                    .to_owned(),
            },
        });
    }
    let chunk: Response = serde_json::from_value(value).map_err(|_| ProviderError::Protocol)?;
    let mut out = Vec::new();
    if let Some(u) = chunk.usage_metadata {
        out.push(StreamEvent::Usage(u.normalize()));
    }
    if let Some(c) = chunk.candidates.first() {
        let text = answer_text(c);
        if !text.is_empty() {
            out.push(StreamEvent::Delta(text));
        }
        if let Some(reason) = c.finish_reason.as_deref() {
            out.push(StreamEvent::Finish(finish_reason(reason)));
        }
    } else if chunk.prompt_feedback.and_then(|f| f.block_reason).is_some() {
        out.push(StreamEvent::Finish(FinishReason::ContentFilter));
    }
    Ok(out)
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn usage_splits_cached_prompt_tokens_and_keeps_thoughts_apart() {
        let u: WireUsage = serde_json::from_value(json!({
            "promptTokenCount": 1000, "candidatesTokenCount": 200,
            "cachedContentTokenCount": 300, "thoughtsTokenCount": 50
        }))
        .expect("usage");
        assert_eq!(
            u.normalize(),
            Usage {
                input: 700,
                output: 200,
                cache_read: 300,
                cache_write: 0,
                reasoning: 50
            }
        );
    }

    #[test]
    fn thought_parts_are_not_part_of_the_answer() {
        let events = translate(
            r#"{"candidates":[{"content":{"parts":[{"text":"thinking","thought":true},{"text":"Hi"}]},"finishReason":"STOP"}],
                "usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":1}}"#,
        )
        .expect("ok");
        assert!(matches!(
            &events[0],
            StreamEvent::Usage(Usage {
                input: 3,
                output: 1,
                ..
            })
        ));
        assert!(matches!(&events[1], StreamEvent::Delta(t) if t == "Hi"));
        assert!(matches!(
            &events[2],
            StreamEvent::Finish(FinishReason::Stop)
        ));
    }

    #[test]
    fn finish_reasons_map() {
        assert_eq!(finish_reason("MAX_TOKENS"), FinishReason::Length);
        assert_eq!(finish_reason("SAFETY"), FinishReason::ContentFilter);
        assert_eq!(finish_reason("STOP"), FinishReason::Stop);
    }

    #[test]
    fn the_request_has_roles_system_and_limits_in_geminis_shape() {
        use crate::provider::NormMessage;
        let req = NormalizedRequest {
            model: "gemini-x".into(),
            system: Some("be brief".into()),
            messages: vec![
                NormMessage {
                    role: Role::User,
                    text: "a".into(),
                },
                NormMessage {
                    role: Role::Assistant,
                    text: "b".into(),
                },
            ],
            max_tokens: 77,
            temperature: Some(0.2),
            top_p: None,
            stop: vec!["END".into()],
        };
        let body = request_body(&req);
        assert_eq!(
            body["contents"][1],
            json!({"role": "model", "parts": [{"text": "b"}]})
        );
        assert_eq!(
            body["systemInstruction"],
            json!({"parts": [{"text": "be brief"}]})
        );
        assert_eq!(body["generationConfig"]["maxOutputTokens"], 77);
        assert_eq!(body["generationConfig"]["stopSequences"], json!(["END"]));
        assert!(body["generationConfig"].get("topP").is_none());
    }

    #[test]
    fn stream_errors_map_to_causes() {
        let err = |status: &str| {
            translate(&format!(
                r#"{{"error":{{"status":"{status}","message":"m"}}}}"#
            ))
        };
        assert!(matches!(
            err("UNAVAILABLE"),
            Err(ProviderError::Unavailable(_))
        ));
        assert!(matches!(
            err("RESOURCE_EXHAUSTED"),
            Err(ProviderError::RateLimited { .. })
        ));
        assert!(matches!(err("PERMISSION_DENIED"), Err(ProviderError::Auth)));
        assert!(matches!(
            err("INVALID_ARGUMENT"),
            Err(ProviderError::Rejected { .. })
        ));
    }
}
