//! Validate an OpenAI style request and turn it into the provider neutral form.

use crate::config::Limits;
use crate::error::ApiError;
use crate::openai::{ChatRequest, Content, Stop};
use crate::provider::{NormMessage, NormalizedRequest, Role};

fn unsupported(code: &'static str, message: &str) -> ApiError {
    ApiError::invalid_request(code, message)
}

pub fn normalize(req: ChatRequest, limits: &Limits) -> Result<NormalizedRequest, ApiError> {
    if req.tools.is_some() || req.functions.is_some() {
        return Err(unsupported(
            "unsupported_feature",
            "tool calling is not supported yet",
        ));
    }
    if req.n.is_some_and(|n| n != 1) {
        return Err(unsupported(
            "unsupported_feature",
            "only n = 1 is supported",
        ));
    }
    if req.messages.is_empty() {
        return Err(ApiError::invalid_request(
            "invalid_messages",
            "messages must not be empty",
        ));
    }

    let mut system: Vec<String> = Vec::new();
    let mut messages: Vec<NormMessage> = Vec::new();
    for m in req.messages {
        let text = match m.content {
            None => String::new(),
            Some(Content::Text(t)) => t,
            Some(Content::Parts(parts)) => {
                let mut out = String::new();
                for p in parts {
                    match (p.kind.as_str(), p.text) {
                        ("text", Some(t)) => out.push_str(&t),
                        _ => {
                            return Err(unsupported(
                                "unsupported_content",
                                "only text content parts are supported",
                            ));
                        }
                    }
                }
                out
            }
        };
        let role = match m.role.as_str() {
            "system" | "developer" => {
                system.push(text);
                continue;
            }
            "user" => Role::User,
            "assistant" => Role::Assistant,
            _ => {
                return Err(unsupported(
                    "unsupported_role",
                    "message roles other than system, user and assistant are not supported",
                ));
            }
        };
        match messages.last_mut() {
            Some(last) if last.role == role => {
                last.text.push_str("\n\n");
                last.text.push_str(&text);
            }
            _ => messages.push(NormMessage { role, text }),
        }
    }
    if messages.first().map(|m| m.role) != Some(Role::User) {
        return Err(ApiError::invalid_request(
            "invalid_messages",
            "the conversation must start with a user message",
        ));
    }

    let max_tokens = req
        .max_completion_tokens
        .or(req.max_tokens)
        .unwrap_or(limits.default_max_tokens);
    if max_tokens == 0 {
        return Err(ApiError::invalid_request(
            "invalid_max_tokens",
            "max_tokens must be at least 1",
        ));
    }
    if max_tokens > limits.max_output_tokens {
        return Err(ApiError::invalid_request(
            "max_tokens_too_large",
            format!("max_tokens must be at most {}", limits.max_output_tokens),
        ));
    }

    let stop = match req.stop {
        None => Vec::new(),
        Some(Stop::One(s)) => vec![s],
        Some(Stop::Many(v)) => v,
    };
    Ok(NormalizedRequest {
        model: req.model,
        system: if system.is_empty() {
            None
        } else {
            Some(system.join("\n\n"))
        },
        messages,
        max_tokens,
        temperature: req.temperature,
        top_p: req.top_p,
        stop,
    })
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use serde_json::json;

    use super::*;

    fn parse(v: serde_json::Value) -> Result<NormalizedRequest, ApiError> {
        let req: ChatRequest = serde_json::from_value(v).expect("valid json shape");
        normalize(req, &Limits::default())
    }

    fn code(r: Result<NormalizedRequest, ApiError>) -> &'static str {
        r.err().map_or("ok", |e| e.code())
    }

    #[test]
    fn lifts_system_and_merges_neighbours() {
        let n = parse(json!({"model": "m", "messages": [
            {"role": "system", "content": "be brief"},
            {"role": "user", "content": "a"},
            {"role": "user", "content": [{"type": "text", "text": "b"}]},
            {"role": "assistant", "content": "c"}
        ]}))
        .expect("normalizes");
        assert_eq!(n.system.as_deref(), Some("be brief"));
        assert_eq!(n.messages.len(), 2);
        assert_eq!(n.messages[0].text, "a\n\nb");
        assert_eq!(n.max_tokens, 4096);
    }

    #[test]
    fn rejects_what_it_cannot_serve() {
        let m = json!([{"role": "user", "content": "hi"}]);
        assert_eq!(
            code(parse(json!({"model": "m", "messages": m, "tools": []}))),
            "unsupported_feature"
        );
        assert_eq!(
            code(parse(json!({"model": "m", "messages": m, "n": 2}))),
            "unsupported_feature"
        );
        assert_eq!(
            code(parse(json!({"model": "m", "messages": [
                {"role": "user", "content": [{"type": "image_url", "image_url": {"url": "x"}}]}
            ]}))),
            "unsupported_content"
        );
        assert_eq!(
            code(parse(
                json!({"model": "m", "messages": [{"role": "tool", "content": "x"}]})
            )),
            "unsupported_role"
        );
        assert_eq!(
            code(parse(json!({"model": "m", "messages": []}))),
            "invalid_messages"
        );
        assert_eq!(
            code(parse(
                json!({"model": "m", "messages": [{"role": "assistant", "content": "x"}]})
            )),
            "invalid_messages"
        );
    }

    #[test]
    fn checks_max_tokens() {
        let m = json!([{"role": "user", "content": "hi"}]);
        assert_eq!(
            code(parse(json!({"model": "m", "messages": m, "max_tokens": 0}))),
            "invalid_max_tokens"
        );
        assert_eq!(
            code(parse(
                json!({"model": "m", "messages": m, "max_tokens": 1_000_000})
            )),
            "max_tokens_too_large"
        );
        let n = parse(
            json!({"model": "m", "messages": m, "max_completion_tokens": 50, "max_tokens": 70}),
        )
        .expect("normalizes");
        assert_eq!(n.max_tokens, 50);
    }
}
