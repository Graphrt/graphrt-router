#![allow(clippy::expect_used, clippy::unwrap_used)]
//! The Azure OpenAI adapter against a fake of its API. No real call is made.

mod common;

use std::sync::Arc;

use common::http_fake::*;
use common::*;
use graphrt_router::meter::NoopMeter;
use graphrt_router::provider::openai::OpenAiProvider;
use graphrt_router::provider::{Registry, Usage};
use serde_json::{Value, json};

const VERSION: &str = "2025-04-01-preview";

fn router_for(url: &str, key: Option<&str>) -> axum::Router {
    let p = OpenAiProvider::azure(url, key.map(str::to_owned), VERSION).unwrap();
    router_with(
        Registry::new().with(Arc::new(p)),
        Arc::new(NoopMeter),
        &config(&[]),
    )
}

fn body(extra: Value) -> Value {
    let mut b =
        json!({"model": "azure/gpt-5.4-nano", "messages": [{"role": "user", "content": "hello"}]});
    for (k, v) in extra.as_object().unwrap() {
        b[k] = v.clone();
    }
    b
}

fn completion() -> Value {
    json!({
        "id": "chatcmpl-az", "model": "gpt-5.4-nano-2026-03-17",
        "choices": [{"index": 0, "finish_reason": "stop",
            "message": {"role": "assistant", "content": "Halo"},
            "content_filter_results": {"hate": {"filtered": false, "severity": "safe"}}}],
        "prompt_filter_results": [{"prompt_index": 0, "content_filter_results": {}}],
        "usage": {
            "prompt_tokens": 1000, "completion_tokens": 300,
            "prompt_tokens_details": {"cached_tokens": 400},
            "completion_tokens_details": {"reasoning_tokens": 120}
        }
    })
}

#[tokio::test]
async fn asks_the_deployment_with_the_api_version_and_the_api_key_header() {
    let (url, fake) = start(Answer::Json(completion())).await;
    let router = router_for(&url, Some("az-configured"));
    let req = body(json!({"max_tokens": 16, "temperature": 0.4}));
    let r = send(&router, post(&req, &[])).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let v = r.json();
    assert_eq!(v["choices"][0]["message"]["content"], "Halo");
    assert_eq!(v["usage"]["prompt_tokens"], 1000);
    assert_eq!(v["usage"]["completion_tokens"], 300);

    let (uri, headers, sent) = fake.last();
    assert_eq!(
        uri,
        format!("/openai/deployments/gpt-5.4-nano/chat/completions?api-version={VERSION}")
    );
    assert_eq!(headers["api-key"], "az-configured");
    assert!(headers.get("authorization").is_none(), "no bearer header");
    // The body names the deployment, not the `azure/` form, and a gpt-5 model gets no sampling options.
    assert_eq!(sent["model"], "gpt-5.4-nano");
    assert_eq!(sent["max_completion_tokens"], 16);
    assert!(sent.get("temperature").is_none());
}

#[tokio::test]
async fn billing_gets_each_kind_of_token_once() {
    let (url, _fake) = start(Answer::Json(completion())).await;
    let p = OpenAiProvider::azure(&url, Some("k".into()), VERSION).unwrap();
    let meter = TestMeter::new();
    let router = router_with(
        Registry::new().with(Arc::new(p)),
        meter.clone(),
        &config(&[]),
    );
    let r = send(
        &router,
        post(&body(json!({})), &[("x-graphrt-user", "alice")]),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let commits = meter.commits.lock().unwrap();
    assert_eq!(
        commits[0].usage,
        Usage {
            input: 600,
            output: 180,
            cache_read: 400,
            cache_write: 0,
            reasoning: 120
        }
    );
}

#[tokio::test]
async fn only_azure_names_go_to_azure_and_plain_gpt_names_do_not() {
    let (url, fake) = start(Answer::Json(completion())).await;
    let router = router_for(&url, Some("k"));
    let r = send(&router, post(&body(json!({"model": "gpt-4o-mini"})), &[])).await;
    assert_ne!(r.status, 200, "an OpenAI name must not reach Azure");
    assert_eq!(fake.count(), 0);
}

#[tokio::test]
async fn streams_text_through_azure_chunks_that_carry_filter_results() {
    // Azure opens with a chunk that has no choices (prompt filter results) and adds filter
    // results to the others; usage comes in a last chunk with no choices.
    let sse = sse_lines(&[
        json!({"choices": [], "prompt_filter_results": [{"prompt_index": 0, "content_filter_results": {}}]}),
        json!({"choices": [{"delta": {"role": "assistant", "content": ""}, "finish_reason": null, "content_filter_results": {}}]}),
        json!({"choices": [{"delta": {"content": "Ha"}, "finish_reason": null}]}),
        json!({"choices": [{"delta": {"content": "lo"}, "finish_reason": null}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}),
        json!({"choices": [], "usage": {"prompt_tokens": 20, "completion_tokens": 4,
            "prompt_tokens_details": {"cached_tokens": 5}}}),
    ]) + "data: [DONE]\n\n";
    let (url, fake) = start(Answer::Sse(sse, 13)).await;
    let p = OpenAiProvider::azure(&url, Some("k".into()), VERSION).unwrap();
    let meter = TestMeter::new();
    let router = router_with(
        Registry::new().with(Arc::new(p)),
        meter.clone(),
        &config(&[]),
    );
    let req = body(json!({"stream": true}));
    let r = send(&router, post(&req, &[("x-graphrt-user", "alice")])).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let text: String = sse_data(&r.body)
        .iter()
        .filter_map(|d| serde_json::from_str::<Value>(d).ok())
        .filter_map(|v| {
            v["choices"][0]["delta"]["content"]
                .as_str()
                .map(str::to_owned)
        })
        .collect();
    assert_eq!(text, "Halo");
    let (uri, headers, sent) = fake.last();
    assert!(uri.contains("/openai/deployments/gpt-5.4-nano/chat/completions?api-version="));
    assert_eq!(headers["api-key"], "k");
    assert_eq!(sent["stream_options"], json!({"include_usage": true}));
    let events = meter.wait_for(2).await;
    assert!(
        matches!(
            events.last(),
            Some(Event::Commit {
                outcome: "ok",
                usage: Usage {
                    input: 15,
                    output: 4,
                    cache_read: 5,
                    ..
                },
                ..
            })
        ),
        "{events:?}"
    );
}

#[tokio::test]
async fn tool_calls_go_out_and_come_back_non_stream_and_stream() {
    let tools = json!([{"type": "function", "function": {
        "name": "get_weather", "description": "Weather of a city",
        "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}}}]);
    let reply = json!({"id": "c", "model": "gpt-5.4-nano", "choices": [{"index": 0,
        "message": {"role": "assistant", "content": null, "tool_calls": [
            {"id": "call_1", "type": "function", "function": {"name": "get_weather", "arguments": "{\"city\":\"Medan\"}"}}]},
        "finish_reason": "tool_calls"}],
        "usage": {"prompt_tokens": 100, "completion_tokens": 20}});
    let (url, fake) = start(Answer::Json(reply)).await;
    let router = router_for(&url, Some("k"));
    let mut b = body(json!({"tools": tools, "tool_choice": "required"}));
    b["messages"] = json!([
        {"role": "user", "content": "weather?"},
        {"role": "assistant", "content": null, "tool_calls": [
            {"id": "call_0", "type": "function", "function": {"name": "get_weather", "arguments": "{\"city\":\"Jakarta\"}"}}]},
        {"role": "tool", "tool_call_id": "call_0", "content": "sunny"},
        {"role": "user", "content": "and Medan?"}
    ]);
    let r = send(&router, post(&b, &[])).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let v = r.json();
    assert_eq!(v["choices"][0]["finish_reason"], "tool_calls");
    assert_eq!(
        v["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"],
        "{\"city\":\"Medan\"}"
    );
    let sent = fake.last().2;
    assert_eq!(sent["tools"][0]["function"]["name"], "get_weather");
    assert_eq!(sent["tool_choice"], "required");
    assert_eq!(sent["messages"][2]["role"], "tool");
    assert_eq!(sent["messages"][2]["tool_call_id"], "call_0");

    // Streamed: the call arrives in pieces and is put together.
    let sse = sse_lines(&[
        json!({"choices": [], "prompt_filter_results": []}),
        json!({"choices": [{"delta": {"role": "assistant", "tool_calls": [
            {"index": 0, "id": "call_s", "type": "function", "function": {"name": "get_weather", "arguments": ""}}]}, "finish_reason": null}]}),
        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": "{\"city\":"}}]}, "finish_reason": null}]}),
        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": "\"Medan\"}"}}]}, "finish_reason": null}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
        json!({"choices": [], "usage": {"prompt_tokens": 50, "completion_tokens": 9}}),
    ]) + "data: [DONE]\n\n";
    fake.set(Answer::Sse(sse, 29));
    let mut s = body(json!({"stream": true, "tools": b["tools"].clone()}));
    s["messages"] = json!([{"role": "user", "content": "weather in Medan?"}]);
    let r = send(&router, post(&s, &[])).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let args: String = sse_data(&r.body)
        .iter()
        .filter_map(|d| serde_json::from_str::<Value>(d).ok())
        .filter_map(|v| {
            v["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"]
                .as_str()
                .map(str::to_owned)
        })
        .collect();
    assert_eq!(args, "{\"city\":\"Medan\"}");
    assert!(
        r.body.contains("\"finish_reason\":\"tool_calls\""),
        "{}",
        r.body
    );
}

#[tokio::test]
async fn own_key_replaces_the_configured_one_and_errors_map_like_openai() {
    let (url, fake) = start(Answer::Json(completion())).await;
    let router = router_for(&url, Some("az-configured"));
    send(
        &router,
        post(&body(json!({})), &[("x-graphrt-provider-key", "az-mine")]),
    )
    .await;
    assert_eq!(fake.last().1["api-key"], "az-mine");

    let (url, _f) = start(Answer::Status(
        401,
        json!({"error": {"message": "Access denied due to invalid subscription key"}}),
        None,
    ))
    .await;
    let r = send(&router_for(&url, Some("bad")), post(&body(json!({})), &[])).await;
    assert_eq!(
        (r.status.as_u16(), r.json()["error"]["code"].as_str()),
        (502, Some("provider_auth_failed"))
    );
    let (url, _f) = start(Answer::Status(
        404,
        json!({"error": {"code": "DeploymentNotFound", "message": "The API deployment for this resource does not exist."}}),
        None,
    ))
    .await;
    let r = send(&router_for(&url, Some("k")), post(&body(json!({})), &[])).await;
    assert!(r.status.as_u16() >= 400, "{}", r.body);

    let (url, _f) = start(Answer::Json(completion())).await;
    let r = send(&router_for(&url, None), post(&body(json!({})), &[])).await;
    assert_eq!(
        (r.status.as_u16(), r.json()["error"]["code"].as_str()),
        (503, Some("provider_not_configured"))
    );
}
