#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
//! F15: what a client sends that the router cannot do is refused by name or passed on, never
//! ignored; `GET /v1/models` lists what billing prices; structured output reaches the provider.
//! Every provider here is a mock or a local fake, no paid call is made.

mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::Request;
use common::billing_fake::{FakeBilling, SERVICE_TOKEN};
use common::http_fake::{Answer, start};
use common::*;
use graphrt_router::meter::{BillingMeter, BillingSettings, NoopMeter};
use graphrt_router::provider::Registry;
use graphrt_router::provider::anthropic::AnthropicProvider;
use graphrt_router::provider::gemini::GeminiProvider;
use graphrt_router::provider::mock::MockProvider;
use graphrt_router::provider::openai::OpenAiProvider;
use serde_json::{Value, json};

fn get_models(token: &str) -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri("/v1/models")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap()
}

async fn refused(extra: Value) -> Value {
    let (router, _mock) = mock_router(Arc::new(NoopMeter));
    let r = send(&router, post(&chat_request(extra), &[])).await;
    assert_eq!(r.status, 400, "{}", r.body);
    r.json()
}

#[tokio::test]
async fn parameters_with_an_effect_are_refused_by_name() {
    let v = refused(json!({"top_logprobs": 3, "presence_penalty": 0.5, "logprobs": true})).await;
    assert_eq!(v["error"]["code"], "unsupported_parameter");
    let msg = v["error"]["message"].as_str().unwrap();
    for name in ["top_logprobs", "presence_penalty", "logprobs"] {
        assert!(msg.contains(name), "{msg}");
    }
}

#[tokio::test]
async fn logprobs_and_unknown_fields_are_refused() {
    for extra in [
        json!({"logprobs": true}),
        json!({"frequency_penalty": 1.0}),
        json!({"logit_bias": {"50256": -100}}),
        json!({"some_future_field": 1}),
    ] {
        let v = refused(extra).await;
        assert_eq!(v["error"]["code"], "unsupported_parameter");
    }
}

#[tokio::test]
async fn off_values_and_harmless_fields_are_accepted() {
    let (router, mock) = mock_router(Arc::new(NoopMeter));
    mock.push(graphrt_router::provider::mock::Script::Reply {
        pieces: vec!["ok".into()],
        usage: Default::default(),
        finish: graphrt_router::provider::FinishReason::Stop,
    });
    let body = chat_request(json!({
        "presence_penalty": 0, "frequency_penalty": 0, "logprobs": false,
        "seed": null, "user": "u-1", "metadata": {"k": "v"}, "store": false
    }));
    let r = send(&router, post(&body, &[])).await;
    assert_eq!(r.status, 200, "{}", r.body);
}

#[tokio::test]
async fn an_image_that_is_not_one_is_refused_clearly() {
    let v = refused(json!({"messages": [{"role": "user", "content": [
        {"type": "text", "text": "what is this"},
        {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
    ]}]}))
    .await;
    assert_eq!(v["error"]["code"], "invalid_image");
    assert!(v["error"]["message"].as_str().unwrap().contains("image"));
}

#[tokio::test]
async fn a_bad_response_format_is_refused() {
    for rf in [
        json!({"type": "xml"}),
        json!({"type": "json_schema"}),
        json!({"type": "json_schema", "json_schema": {"name": "a b", "schema": {}}}),
        json!({"type": "json_schema", "json_schema": {"name": "out", "schema": 3}}),
    ] {
        let v = refused(json!({"response_format": rf})).await;
        assert_eq!(v["error"]["code"], "invalid_response_format");
    }
}

fn schema_format() -> Value {
    json!({"type": "json_schema", "json_schema": {
        "name": "answer", "strict": true,
        "schema": {"type": "object", "properties": {"n": {"type": "integer"}}, "required": ["n"],
                   "additionalProperties": false}
    }})
}

#[tokio::test]
async fn openai_gets_the_response_format_as_sent() {
    let (url, fake) = start(Answer::Json(json!({
        "id": "c", "model": "gpt-4o-mini",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "{\"n\":1}"}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 5, "completion_tokens": 3}
    })))
    .await;
    let p = OpenAiProvider::new(&url, Some("sk-test".into())).unwrap();
    let router = router_with(
        Registry::new().with(Arc::new(p)),
        Arc::new(NoopMeter),
        &config(&[]),
    );
    let body = json!({"model": "gpt-4o-mini", "response_format": schema_format(),
        "messages": [{"role": "user", "content": "one"}]});
    let r = send(&router, post(&body, &[])).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let (_, _, sent) = fake.last();
    assert_eq!(sent["response_format"]["type"], "json_schema");
    assert_eq!(sent["response_format"]["json_schema"]["name"], "answer");
    assert_eq!(sent["response_format"]["json_schema"]["strict"], true);
    assert_eq!(
        sent["response_format"]["json_schema"]["schema"]["required"],
        json!(["n"])
    );

    let body = json!({"model": "gpt-4o-mini", "response_format": {"type": "json_object"},
        "messages": [{"role": "user", "content": "one"}]});
    send(&router, post(&body, &[])).await;
    let (_, _, sent) = fake.last();
    assert_eq!(sent["response_format"], json!({"type": "json_object"}));
}

#[tokio::test]
async fn gemini_gets_mime_type_and_schema() {
    let (url, fake) = start(Answer::Json(json!({
        "candidates": [{"content": {"role": "model", "parts": [{"text": "{\"n\":1}"}]}, "finishReason": "STOP"}],
        "usageMetadata": {"promptTokenCount": 5, "candidatesTokenCount": 3}
    })))
    .await;
    let p = GeminiProvider::new(&url, Some("k".into())).unwrap();
    let router = router_with(
        Registry::new().with(Arc::new(p)),
        Arc::new(NoopMeter),
        &config(&[]),
    );
    let body = json!({"model": "gemini-2.5-flash-lite", "response_format": schema_format(),
        "messages": [{"role": "user", "content": "one"}]});
    let r = send(&router, post(&body, &[])).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let (_, _, sent) = fake.last();
    let cfg = &sent["generationConfig"];
    assert_eq!(cfg["responseMimeType"], "application/json");
    assert_eq!(cfg["responseSchema"]["required"], json!(["n"]));
    // Keys Gemini refuses are dropped from the schema.
    assert!(cfg["responseSchema"].get("additionalProperties").is_none());
}

#[tokio::test]
async fn anthropic_is_asked_for_json_in_words_after_the_system_prompt() {
    let (url, fake) = common::fake::start_fake(common::fake::Answer::Json(json!({
        "id": "m", "type": "message", "role": "assistant", "model": "claude-haiku-5-5",
        "content": [{"type": "text", "text": "{\"n\":1}"}], "stop_reason": "end_turn",
        "usage": {"input_tokens": 5, "output_tokens": 3}
    })))
    .await;
    let p = AnthropicProvider::new(&url, Some("k".into())).unwrap();
    let router = router_with(
        Registry::new().with(Arc::new(p)),
        Arc::new(NoopMeter),
        &config(&[]),
    );
    let body = json!({"model": "claude-haiku-5-5", "response_format": schema_format(),
        "messages": [{"role": "system", "content": "be brief"}, {"role": "user", "content": "one"}]});
    let r = send(&router, post(&body, &[])).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let seen = fake.seen.lock().unwrap();
    let sent = &seen[0].1;
    let system = sent["system"].as_array().expect("system blocks");
    assert_eq!(system[0]["text"], "be brief");
    let note = system[1]["text"].as_str().unwrap();
    assert!(
        note.contains("JSON") && note.contains("\"required\""),
        "{note}"
    );
}

#[tokio::test]
async fn models_are_the_priced_ones_the_router_serves() {
    let billing = FakeBilling::start().await;
    let meter = BillingMeter::new(BillingSettings::new(&billing.url, SERVICE_TOKEN)).unwrap();
    let registry = Registry::new().with(Arc::new(MockProvider::new()));
    let router = router_with(registry, Arc::new(meter), &config(&[]));
    let r = send(&router, get_models(TOKEN)).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let v = r.json();
    assert_eq!(v["object"], "list");
    let ids: Vec<&str> = v["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    // `unserved-model` is priced but no provider of this router serves it.
    assert_eq!(ids, ["mock-large", "mock-small"]);
    assert_eq!(v["data"][0]["object"], "model");
}

#[tokio::test]
async fn models_needs_a_token() {
    let (router, _mock) = mock_router(Arc::new(NoopMeter));
    let r = send(&router, get_models("wrong")).await;
    assert_eq!(r.status, 401, "{}", r.body);
}

#[tokio::test]
async fn seed_and_reasoning_effort_are_accepted_and_passed_where_the_provider_knows_them() {
    let (url, fake) = start(Answer::Json(json!({
        "id": "c", "model": "gpt-5",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 5, "completion_tokens": 3}
    })))
    .await;
    let p = OpenAiProvider::new(&url, Some("sk-test".into())).unwrap();
    let router = router_with(
        Registry::new().with(Arc::new(p)),
        Arc::new(NoopMeter),
        &config(&[]),
    );
    let ask = |model: &str| {
        json!({"model": model, "seed": 7, "reasoning_effort": "low",
            "messages": [{"role": "user", "content": "one"}]})
    };
    let r = send(&router, post(&ask("gpt-5"), &[])).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let (_, _, sent) = fake.last();
    assert_eq!(sent["seed"], 7);
    assert_eq!(sent["reasoning_effort"], "low");
    // A model that does not reason would answer 400 to the field, so it is not sent.
    let r = send(&router, post(&ask("gpt-4o-mini"), &[])).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let (_, _, sent) = fake.last();
    assert_eq!(sent["seed"], 7);
    assert!(sent.get("reasoning_effort").is_none());
}

#[tokio::test]
async fn gemini_gets_the_seed_and_claude_is_not_sent_one() {
    let (url, fake) = start(Answer::Json(json!({
        "candidates": [{"content": {"role": "model", "parts": [{"text": "ok"}]}, "finishReason": "STOP"}],
        "usageMetadata": {"promptTokenCount": 5, "candidatesTokenCount": 3}
    })))
    .await;
    let p = GeminiProvider::new(&url, Some("k".into())).unwrap();
    let router = router_with(
        Registry::new().with(Arc::new(p)),
        Arc::new(NoopMeter),
        &config(&[]),
    );
    let body = json!({"model": "gemini-2.5-flash-lite", "seed": 9, "reasoning_effort": "high",
        "messages": [{"role": "user", "content": "one"}]});
    let r = send(&router, post(&body, &[])).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let (_, _, sent) = fake.last();
    assert_eq!(sent["generationConfig"]["seed"], 9);

    let (url, fake) = common::fake::start_fake(common::fake::Answer::Json(json!({
        "id": "m", "type": "message", "role": "assistant", "model": "claude-haiku-5-5",
        "content": [{"type": "text", "text": "ok"}], "stop_reason": "end_turn",
        "usage": {"input_tokens": 5, "output_tokens": 3}
    })))
    .await;
    let p = AnthropicProvider::new(&url, Some("k".into())).unwrap();
    let router = router_with(
        Registry::new().with(Arc::new(p)),
        Arc::new(NoopMeter),
        &config(&[]),
    );
    let body = json!({"model": "claude-haiku-5-5", "seed": 9, "reasoning_effort": "high",
        "messages": [{"role": "user", "content": "one"}]});
    let r = send(&router, post(&body, &[])).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let seen = fake.seen.lock().unwrap();
    assert!(seen[0].1.get("seed").is_none() && seen[0].1.get("reasoning_effort").is_none());
    // Claude takes the effort under its own name.
    assert_eq!(seen[0].1["output_config"]["effort"], "high");
}

#[tokio::test]
async fn a_bad_reasoning_effort_is_refused() {
    let v = refused(json!({"reasoning_effort": "extreme"})).await;
    assert_eq!(v["error"]["code"], "invalid_reasoning_effort");
}

#[tokio::test]
async fn every_field_the_graphrt_runtime_sends_by_default_is_accepted() {
    // graphrt-llm builds: model, messages, stream, stream_options, tools, tool_choice,
    // temperature, top_p, max_tokens or max_completion_tokens, stop and response_format.
    let (router, mock) = mock_router(Arc::new(NoopMeter));
    for key in ["max_tokens", "max_completion_tokens"] {
        mock.push(graphrt_router::provider::mock::Script::Reply {
            pieces: vec!["ok".into()],
            usage: Default::default(),
            finish: graphrt_router::provider::FinishReason::Stop,
        });
        let body = chat_request(json!({
            "stream": false, "stream_options": {"include_usage": true},
            "temperature": 0.2, "top_p": 0.9, key: 200, "stop": ["END"],
            "tools": [{"type": "function", "function": {"name": "t", "description": "d",
                "parameters": {"type": "object", "properties": {}}}}],
            "tool_choice": "auto",
            "response_format": {"type": "json_object"}
        }));
        let r = send(&router, post(&body, &[])).await;
        assert_eq!(r.status, 200, "{key}: {}", r.body);
    }
}
