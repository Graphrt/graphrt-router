//! Validate an OpenAI style request and turn it into the provider neutral form.

use std::collections::HashMap;

use serde_json::{Value, json};

use crate::config::Limits;
use crate::error::ApiError;
use crate::image;
use crate::openai::{ChatMessage, ChatRequest, Content, Stop};
use crate::provider::gemini::CALL_ID_PREFIX as GEMINI_CALL_ID_PREFIX;
use crate::provider::{
    CacheHints, Image, NormMessage, NormalizedRequest, ResponseFormat, Role, ToolCall, ToolChoice,
    ToolDef, ToolResult,
};

fn unsupported(code: &'static str, message: &str) -> ApiError {
    ApiError::invalid_request(code, message)
}

/// Most tools one request may define, and the size limits a provider would hit anyway.
const MAX_TOOLS: usize = 128;
const MAX_TOOL_NAME: usize = 64;
const MAX_DESCRIPTION_CHARS: usize = 8_192;

fn valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_TOOL_NAME
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn bad_tools(message: impl Into<String>) -> ApiError {
    ApiError::invalid_request("invalid_tools", message)
}

/// `tools: [{"type": "function", "function": {name, description?, parameters?}}]`.
fn parse_tools(raw: &Value) -> Result<Vec<ToolDef>, ApiError> {
    let list = raw
        .as_array()
        .ok_or_else(|| bad_tools("tools must be a list"))?;
    if list.len() > MAX_TOOLS {
        return Err(bad_tools(format!("at most {MAX_TOOLS} tools")));
    }
    let mut out: Vec<ToolDef> = Vec::with_capacity(list.len());
    for item in list {
        if item.get("type").and_then(Value::as_str) != Some("function") {
            return Err(bad_tools("only tools of type function are supported"));
        }
        let f = item
            .get("function")
            .ok_or_else(|| bad_tools("a tool needs a function"))?;
        let name = f.get("name").and_then(Value::as_str).unwrap_or("");
        if !valid_tool_name(name) {
            return Err(bad_tools(
                "a tool name is 1 to 64 letters, digits, underscores or dashes",
            ));
        }
        if out.iter().any(|t| t.name == name) {
            return Err(bad_tools("tool names must be unique"));
        }
        let description = match f.get("description") {
            None | Some(Value::Null) => None,
            Some(Value::String(d)) if d.chars().count() <= MAX_DESCRIPTION_CHARS => Some(d.clone()),
            Some(_) => return Err(bad_tools("a tool description must be a short text")),
        };
        let parameters = match f.get("parameters") {
            None | Some(Value::Null) => json!({ "type": "object", "properties": {} }),
            Some(p) if p.is_object() => p.clone(),
            Some(_) => return Err(bad_tools("tool parameters must be a JSON schema object")),
        };
        out.push(ToolDef {
            name: name.to_owned(),
            description,
            parameters,
        });
    }
    Ok(out)
}

fn parse_tool_choice(raw: &Value, tools: &[ToolDef]) -> Result<ToolChoice, ApiError> {
    let bad = || ApiError::invalid_request("invalid_tool_choice", "tool_choice is not valid");
    let choice = match raw {
        Value::String(s) => match s.as_str() {
            "auto" => ToolChoice::Auto,
            "none" => ToolChoice::None,
            "required" => ToolChoice::Required,
            _ => return Err(bad()),
        },
        Value::Object(_) => {
            if raw.get("type").and_then(Value::as_str) != Some("function") {
                return Err(bad());
            }
            let name = raw
                .pointer("/function/name")
                .and_then(Value::as_str)
                .ok_or_else(bad)?;
            ToolChoice::Named(name.to_owned())
        }
        _ => return Err(bad()),
    };
    match &choice {
        ToolChoice::Named(name) if !tools.iter().any(|t| &t.name == name) => {
            Err(ApiError::invalid_request(
                "invalid_tool_choice",
                "tool_choice names a tool that is not in tools",
            ))
        }
        ToolChoice::Required | ToolChoice::Named(_) if tools.is_empty() => Err(
            ApiError::invalid_request("invalid_tool_choice", "tool_choice needs tools"),
        ),
        _ => Ok(choice),
    }
}

/// Is this `cache_control` a breakpoint? `{"type": "ephemeral"}` is; a `ttl` is accepted and
/// ignored, because every breakpoint is the 5 minute kind that the price book has a cache write
/// price for (the 1 hour kind is billed at a higher rate).
fn is_breakpoint(raw: Option<&Value>) -> Result<bool, ApiError> {
    match raw {
        None | Some(Value::Null) => Ok(false),
        Some(v) if v.get("type").and_then(Value::as_str) == Some("ephemeral") => Ok(true),
        Some(_) => Err(ApiError::invalid_request(
            "invalid_cache_control",
            "cache_control must be {\"type\": \"ephemeral\"}",
        )),
    }
}

/// The client put `cache_control` on the message or on any of its content parts.
fn message_breakpoint(m: &ChatMessage) -> Result<bool, ApiError> {
    let mut on = is_breakpoint(m.cache_control.as_ref())?;
    if let Some(Content::Parts(parts)) = &m.content {
        for p in parts {
            on |= is_breakpoint(p.cache_control.as_ref())?;
        }
    }
    Ok(on)
}

/// Tools the client put `cache_control` on, on the item or inside its `function`.
fn tool_breakpoints(raw: &Value) -> Result<Vec<usize>, ApiError> {
    let mut out = Vec::new();
    for (i, item) in raw.as_array().into_iter().flatten().enumerate() {
        let on = is_breakpoint(item.get("cache_control"))?
            | is_breakpoint(item.pointer("/function/cache_control"))?;
        if on {
            out.push(i);
        }
    }
    Ok(out)
}

/// The text of a message and its pictures. A picture records where in the text it sits.
fn message_content(
    m: &ChatMessage,
    limits: &Limits,
    images_so_far: usize,
) -> Result<(String, Vec<Image>), ApiError> {
    Ok(match &m.content {
        None => (String::new(), Vec::new()),
        Some(Content::Text(t)) => (t.clone(), Vec::new()),
        Some(Content::Parts(parts)) => {
            let mut out = String::new();
            let mut images: Vec<Image> = Vec::new();
            for p in parts {
                match (p.kind.as_str(), &p.text) {
                    ("text", Some(t)) => out.push_str(t),
                    ("image_url", _) => {
                        if images_so_far + images.len() >= limits.max_images {
                            return Err(ApiError::invalid_request(
                                "too_many_images",
                                format!("a request may have at most {} images", limits.max_images),
                            ));
                        }
                        images.push(image::parse(p.image_url.as_ref(), out.len(), limits)?);
                    }
                    ("input_image" | "image", _) => {
                        return Err(unsupported(
                            "unsupported_content",
                            "send an image as {\"type\": \"image_url\", \"image_url\": {\"url\": ...}}",
                        ));
                    }
                    _ => {
                        return Err(unsupported(
                            "unsupported_content",
                            "only text and image_url content parts are supported",
                        ));
                    }
                }
            }
            (out, images)
        }
    })
}

/// Calls an assistant message made. Arguments must be JSON text of an object (an empty
/// string means no arguments), because providers parse them.
fn message_calls(m: &ChatMessage) -> Result<Vec<ToolCall>, ApiError> {
    let bad = |why: &str| ApiError::invalid_request("invalid_tool_calls", why.to_owned());
    let mut out = Vec::new();
    for c in m.tool_calls.iter().flatten() {
        let f = c
            .function
            .as_ref()
            .ok_or_else(|| bad("a tool call needs a function"))?;
        // The router's own Gemini ids carry a thought signature, which has no size limit
        // (Google). The body limit bounds them.
        let too_long = c.id.len() > 256 && !c.id.starts_with(GEMINI_CALL_ID_PREFIX);
        if c.id.is_empty() || too_long || !valid_tool_name(&f.name) {
            return Err(bad("a tool call needs an id and a valid function name"));
        }
        if out.iter().any(|x: &ToolCall| x.id == c.id) {
            return Err(bad("tool call ids must be unique"));
        }
        let arguments = match &f.arguments {
            None | Some(Value::Null) => "{}".to_owned(),
            Some(Value::String(s)) if s.trim().is_empty() => "{}".to_owned(),
            Some(Value::String(s)) => {
                if !serde_json::from_str::<Value>(s).is_ok_and(|v| v.is_object()) {
                    return Err(bad("tool call arguments must be a JSON object"));
                }
                s.clone()
            }
            Some(v) if v.is_object() => v.to_string(),
            Some(_) => return Err(bad("tool call arguments must be a JSON object")),
        };
        out.push(ToolCall {
            id: c.id.clone(),
            name: f.name.clone(),
            arguments,
        });
    }
    Ok(out)
}

/// Fields that are accepted and have no effect on the answer or on the price, so ignoring them
/// is honest. Anything else the router does not know is refused by name.
const HARMLESS_FIELDS: &[&str] = &["user", "metadata", "store"];

/// Fields whose off value is the default of the API: sending it asks for nothing.
fn is_default_value(name: &str, v: &Value) -> bool {
    match name {
        "presence_penalty" | "frequency_penalty" => v.as_f64() == Some(0.0),
        "logprobs" => v.is_null() || v == &Value::Bool(false),
        "top_logprobs" | "service_tier" | "prediction" | "audio" | "modalities"
        | "web_search_options" | "logit_bias" => {
            v.is_null() || v.as_object().is_some_and(serde_json::Map::is_empty)
        }
        _ => false,
    }
}

/// Refuse a parameter the router cannot honour, with the names, instead of ignoring it.
fn check_unsupported(other: &serde_json::Map<String, Value>) -> Result<(), ApiError> {
    let mut names: Vec<&str> = other
        .iter()
        .filter(|(k, v)| !HARMLESS_FIELDS.contains(&k.as_str()) && !is_default_value(k, v))
        .map(|(k, _)| k.as_str())
        .collect();
    if names.is_empty() {
        return Ok(());
    }
    names.sort_unstable();
    Err(unsupported(
        "unsupported_parameter",
        &format!(
            "these parameters are not supported and would change nothing: {}. Remove them from the request",
            names.join(", ")
        ),
    ))
}

/// `response_format`: `text` (the default), `json_object` or `json_schema`.
fn parse_response_format(raw: Option<&Value>) -> Result<Option<ResponseFormat>, ApiError> {
    let bad = |why: &str| ApiError::invalid_request("invalid_response_format", why.to_owned());
    let raw = match raw {
        None | Some(Value::Null) => return Ok(None),
        Some(v) => v,
    };
    match raw.get("type").and_then(Value::as_str) {
        Some("text") => Ok(None),
        Some("json_object") => Ok(Some(ResponseFormat::JsonObject)),
        Some("json_schema") => {
            let js = raw
                .get("json_schema")
                .and_then(Value::as_object)
                .ok_or_else(|| bad("json_schema needs a json_schema object"))?;
            let name = js.get("name").and_then(Value::as_str).unwrap_or("");
            if !valid_tool_name(name) {
                return Err(bad(
                    "json_schema.name is 1 to 64 letters, digits, underscores or dashes",
                ));
            }
            let schema = js
                .get("schema")
                .filter(|s| s.is_object())
                .ok_or_else(|| bad("json_schema.schema must be a JSON schema object"))?;
            let strict = js.get("strict").and_then(Value::as_bool).unwrap_or(false);
            Ok(Some(ResponseFormat::JsonSchema {
                name: name.to_owned(),
                schema: schema.clone(),
                strict,
            }))
        }
        _ => Err(bad(
            "response_format.type must be text, json_object or json_schema",
        )),
    }
}

pub fn normalize(req: ChatRequest, limits: &Limits) -> Result<NormalizedRequest, ApiError> {
    check_unsupported(&req.other)?;
    let response_format = parse_response_format(req.response_format.as_ref())?;
    if let Some(e) = &req.reasoning_effort
        && !["none", "minimal", "low", "medium", "high"].contains(&e.as_str())
    {
        return Err(ApiError::invalid_request(
            "invalid_reasoning_effort",
            "reasoning_effort must be none, minimal, low, medium or high",
        ));
    }
    if req.functions.is_some() {
        return Err(unsupported(
            "unsupported_feature",
            "the legacy functions field is not supported, use tools",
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
    let tools = match &req.tools {
        None | Some(Value::Null) => Vec::new(),
        Some(raw) => parse_tools(raw)?,
    };
    let mut cache = CacheHints {
        tools: match &req.tools {
            None | Some(Value::Null) => Vec::new(),
            Some(raw) => tool_breakpoints(raw)?,
        },
        ..CacheHints::default()
    };
    let tool_choice = match &req.tool_choice {
        None | Some(Value::Null) => None,
        Some(raw) => Some(parse_tool_choice(raw, &tools)?),
    };
    // Without tools there is nothing to choose, and the providers refuse the field.
    let tool_choice = if tools.is_empty() { None } else { tool_choice };

    let mut system: Vec<String> = Vec::new();
    let mut messages: Vec<NormMessage> = Vec::new();
    // Calls made so far, by id: a tool message must answer one of them.
    let mut known_calls: HashMap<String, String> = HashMap::new();
    let mut image_count = 0usize;
    for m in &req.messages {
        let (text, images) = message_content(m, limits, image_count)?;
        image_count += images.len();
        // Pictures belong to the user's turn (graphrt-llm puts the pictures of a tool result in
        // a user message after the tool messages).
        if !images.is_empty() && m.role != "user" {
            return Err(unsupported(
                "unsupported_content",
                "images are only accepted in user messages",
            ));
        }
        let (role, calls, results) = match m.role.as_str() {
            "system" | "developer" => {
                if !text.is_empty() {
                    cache.system_blocks.push(text.clone());
                    if message_breakpoint(m)? {
                        cache.system.push(cache.system_blocks.len() - 1);
                    }
                }
                system.push(text);
                continue;
            }
            "user" => (Role::User, Vec::new(), Vec::new()),
            "assistant" => {
                let calls = message_calls(m)?;
                for c in &calls {
                    known_calls.insert(c.id.clone(), c.name.clone());
                }
                (Role::Assistant, calls, Vec::new())
            }
            "tool" => {
                let id = m
                    .tool_call_id
                    .as_deref()
                    .filter(|i| !i.is_empty())
                    .ok_or_else(|| {
                        ApiError::invalid_request(
                            "invalid_tool_message",
                            "a tool message needs tool_call_id",
                        )
                    })?;
                let name = known_calls.get(id).ok_or_else(|| {
                    ApiError::invalid_request(
                        "invalid_tool_message",
                        "a tool message must answer a tool call made earlier in the conversation",
                    )
                })?;
                let result = ToolResult {
                    call_id: id.to_owned(),
                    name: name.clone(),
                    content: text,
                };
                // The text of a tool message is its result, not a user's words.
                messages_push(
                    &mut messages,
                    NormMessage {
                        role: Role::User,
                        text: String::new(),
                        images: Vec::new(),
                        tool_calls: Vec::new(),
                        tool_results: vec![result],
                    },
                );
                note_breakpoint(&mut cache, messages.len(), message_breakpoint(m)?);
                continue;
            }
            _ => {
                return Err(unsupported(
                    "unsupported_role",
                    "message roles other than system, user, assistant and tool are not supported",
                ));
            }
        };
        messages_push(
            &mut messages,
            NormMessage {
                role,
                text,
                images,
                tool_calls: calls,
                tool_results: results,
            },
        );
        note_breakpoint(&mut cache, messages.len(), message_breakpoint(m)?);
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
        parallel_tool_calls: if tools.is_empty() {
            None
        } else {
            req.parallel_tool_calls
        },
        tools,
        tool_choice,
        cache,
        response_format,
        seed: req.seed,
        reasoning_effort: req.reasoning_effort,
    })
}

/// A breakpoint after the message that was just added (the last one, `count` long in all).
fn note_breakpoint(cache: &mut CacheHints, count: usize, on: bool) {
    let index = count.saturating_sub(1);
    if on && cache.messages.last() != Some(&index) {
        cache.messages.push(index);
    }
}

/// Add a message, folding it into the one before when the role is the same: neighbours of
/// one role are one turn for every provider. Texts are joined with a blank line, tool calls
/// and tool results are kept together (parallel calls are answered in one user turn).
fn messages_push(messages: &mut Vec<NormMessage>, next: NormMessage) {
    match messages.last_mut() {
        Some(last) if last.role == next.role => {
            if !next.text.is_empty() && !last.text.is_empty() {
                last.text.push_str("\n\n");
            }
            // Pictures keep their place: their offsets move by what the message had before.
            let base = last.text.len();
            last.images.extend(next.images.into_iter().map(|mut i| {
                i.at += base;
                i
            }));
            last.text.push_str(&next.text);
            last.tool_calls.extend(next.tool_calls);
            last.tool_results.extend(next.tool_results);
        }
        _ => messages.push(next),
    }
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
            code(parse(json!({"model": "m", "messages": m, "functions": []}))),
            "unsupported_feature"
        );
        assert_eq!(
            code(parse(json!({"model": "m", "messages": m, "n": 2}))),
            "unsupported_feature"
        );
        assert_eq!(
            code(parse(json!({"model": "m", "messages": [
                {"role": "user", "content": [{"type": "input_audio"}]}
            ]}))),
            "unsupported_content"
        );
        assert_eq!(
            code(parse(
                json!({"model": "m", "messages": [{"role": "critic", "content": "x"}]})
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

    const PNG: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";

    #[test]
    fn pictures_keep_their_place_between_texts_and_when_messages_merge() {
        use crate::provider::Segment;
        let n = parse(json!({"model": "m", "messages": [
            {"role": "user", "content": "first"},
            {"role": "user", "content": [
                {"type": "text", "text": "a"},
                {"type": "image_url", "image_url": {"url": PNG}},
                {"type": "text", "text": "b"},
                {"type": "image_url", "image_url": {"url": "https://img.example.com/x.png"}}
            ]},
            {"role": "user", "content": [{"type": "image_url", "image_url": PNG}]}
        ]}))
        .expect("valid");
        assert_eq!(n.messages.len(), 1, "one turn");
        let m = &n.messages[0];
        assert_eq!(m.images.len(), 3);
        let shape: Vec<String> = m
            .segments()
            .iter()
            .map(|s| match s {
                Segment::Text(t) => format!("t:{}", t.replace('\n', "|")),
                Segment::Image(_) => "img".to_owned(),
            })
            .collect();
        assert_eq!(shape, ["t:first||a", "img", "t:b", "img", "img"]);
        assert_eq!(n.image_kinds(), (true, true));
    }

    #[test]
    fn a_picture_only_in_a_user_message() {
        let img = json!([{"type": "image_url", "image_url": {"url": PNG}}]);
        assert_eq!(
            code(parse(json!({"model": "m", "messages": [
                {"role": "user", "content": "x"}, {"role": "assistant", "content": img}]}))),
            "unsupported_content"
        );
        assert_eq!(
            code(parse(json!({"model": "m", "messages": [
                {"role": "system", "content": img}, {"role": "user", "content": "x"}]}))),
            "unsupported_content"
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

    fn tools() -> serde_json::Value {
        json!([
            {"type": "function", "function": {"name": "get_weather", "description": "d",
              "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}}},
            {"type": "function", "function": {"name": "clock"}}
        ])
    }

    fn conversation() -> serde_json::Value {
        json!([
            {"role": "user", "content": "weather in Jakarta and the time?"},
            {"role": "assistant", "content": null, "tool_calls": [
                {"id": "c1", "type": "function", "function": {"name": "get_weather", "arguments": "{\"city\":\"Jakarta\"}"}},
                {"id": "c2", "type": "function", "function": {"name": "clock", "arguments": ""}}
            ]},
            {"role": "tool", "tool_call_id": "c1", "content": "sunny"},
            {"role": "tool", "tool_call_id": "c2", "content": "noon"}
        ])
    }

    #[test]
    fn tools_and_a_parallel_tool_round_trip_normalize() {
        let n = parse(
            json!({"model": "m", "messages": conversation(), "tools": tools(),
            "tool_choice": {"type": "function", "function": {"name": "clock"}},
            "parallel_tool_calls": false}),
        )
        .expect("normalizes");
        assert_eq!(n.tools.len(), 2);
        // A tool without parameters gets an empty object schema.
        assert_eq!(
            n.tools[1].parameters,
            json!({"type": "object", "properties": {}})
        );
        assert_eq!(n.tool_choice, Some(ToolChoice::Named("clock".into())));
        assert_eq!(n.parallel_tool_calls, Some(false));
        assert_eq!(n.messages.len(), 3);
        // Two parallel calls, then both answers in one user turn, names looked up by id.
        assert_eq!(n.messages[1].tool_calls.len(), 2);
        assert_eq!(n.messages[1].tool_calls[1].arguments, "{}");
        let results = &n.messages[2].tool_results;
        assert_eq!(results.len(), 2);
        assert_eq!(
            (results[0].name.as_str(), results[0].content.as_str()),
            ("get_weather", "sunny")
        );
        assert_eq!(n.messages[2].role, Role::User);
    }

    #[test]
    fn tool_text_after_results_stays_in_the_same_user_turn() {
        let mut msgs = conversation().as_array().cloned().unwrap_or_default();
        msgs.push(json!({"role": "user", "content": "thanks"}));
        let n = parse(json!({"model": "m", "messages": msgs, "tools": tools()})).expect("ok");
        assert_eq!(n.messages.len(), 3);
        assert_eq!(n.messages[2].tool_results.len(), 2);
        assert_eq!(n.messages[2].text, "thanks");
    }

    #[test]
    fn bad_tool_input_is_a_precise_400() {
        let m = conversation();
        let with = |extra: serde_json::Value| {
            let mut v = json!({"model": "m", "messages": m, "tools": tools()});
            if let (Some(base), Some(add)) = (v.as_object_mut(), extra.as_object()) {
                for (k, x) in add {
                    base.insert(k.clone(), x.clone());
                }
            }
            code(parse(v))
        };
        assert_eq!(
            with(json!({"tool_choice": "sometimes"})),
            "invalid_tool_choice"
        );
        assert_eq!(
            with(json!({"tool_choice": {"type": "function", "function": {"name": "nope"}}})),
            "invalid_tool_choice"
        );
        assert_eq!(
            with(json!({"tools": [{"type": "retrieval"}]})),
            "invalid_tools"
        );
        assert_eq!(
            with(json!({"tools": [{"type": "function", "function": {"name": "bad name"}}]})),
            "invalid_tools"
        );
        assert_eq!(
            with(json!({"tools": [tools()[0].clone(), tools()[0].clone()]})),
            "invalid_tools"
        );
        assert_eq!(
            with(
                json!({"tools": [{"type": "function", "function": {"name": "a", "parameters": "x"}}]})
            ),
            "invalid_tools"
        );
        // A tool message that answers nothing, or has no id.
        let orphan = json!([{"role": "user", "content": "x"}, {"role": "tool", "tool_call_id": "zz", "content": "r"}]);
        assert_eq!(
            code(parse(json!({"model": "m", "messages": orphan}))),
            "invalid_tool_message"
        );
        let no_id = json!([{"role": "user", "content": "x"}, {"role": "tool", "content": "r"}]);
        assert_eq!(
            code(parse(json!({"model": "m", "messages": no_id}))),
            "invalid_tool_message"
        );
        // Arguments that are not a JSON object.
        let broken = json!([{"role": "user", "content": "x"},
            {"role": "assistant", "tool_calls": [{"id": "c", "function": {"name": "f", "arguments": "{not json"}}]}]);
        assert_eq!(
            code(parse(json!({"model": "m", "messages": broken}))),
            "invalid_tool_calls"
        );
        // tool_choice without tools is dropped, not forwarded.
        let n = parse(json!({"model": "m", "messages": [{"role": "user", "content": "x"}], "tool_choice": "auto"}))
            .expect("ok");
        assert!(n.tool_choice.is_none() && n.tools.is_empty());
        // Required without tools is an error.
        assert_eq!(
            code(parse(
                json!({"model": "m", "messages": [{"role": "user", "content": "x"}], "tool_choice": "required"})
            )),
            "invalid_tool_choice"
        );
    }
}
