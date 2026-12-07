#![allow(clippy::expect_used, clippy::unwrap_used)]
//! The OpenAI adapter against a fake of its API. No real call is made.

mod common;

use std::sync::Arc;

use common::http_fake::*;
use common::*;
use graphrt_router::meter::NoopMeter;
use graphrt_router::provider::openai::OpenAiProvider;
use graphrt_router::provider::{Registry, Usage};
use serde_json::{Value, json};

fn router_for(url: &str, key: Option<&str>) -> axum::Router {
    let p = OpenAiProvider::new(url, key.map(str::to_owned)).unwrap();
    router_with(
        Registry::new().with(Arc::new(p)),
        Arc::new(NoopMeter),
        &config(&[]),
    )
}

fn body(extra: Value) -> Value {
    let mut b = json!({"model": "gpt-4o-mini", "messages": [{"role": "user", "content": "hello"}]});
    for (k, v) in extra.as_object().unwrap() {
        b[k] = v.clone();
    }
    b
}

fn completion() -> Value {
    json!({
        "id": "chatcmpl-1", "model": "gpt-4o-mini-2026-01-01",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "Halo"}, "finish_reason": "stop"}],
        "usage": {
            "prompt_tokens": 1000, "completion_tokens": 300,
            "prompt_tokens_details": {"cached_tokens": 400},
            "completion_tokens_details": {"reasoning_tokens": 120}
        }
    })
}

#[tokio::test]
async fn sends_the_openai_request_and_reads_usage_without_counting_anything_twice() {
    let (url, fake) = start(Answer::Json(completion())).await;
    let router = router_for(&url, Some("sk-configured"));
    let req = body(json!({
        "messages": [
            {"role": "system", "content": "be brief"},
            {"role": "user", "content": "one"}
        ],
        "max_tokens": 77, "temperature": 0.4, "stop": ["END"]
    }));
    let r = send(&router, post(&req, &[])).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let v = r.json();
    assert_eq!(v["choices"][0]["message"]["content"], "Halo");
    assert_eq!(v["model"], "gpt-4o-mini-2026-01-01");
    // The client sees the OpenAI shape again: prompt includes cache, completion includes thinking.
    assert_eq!(v["usage"]["prompt_tokens"], 1000);
    assert_eq!(v["usage"]["completion_tokens"], 300);
    assert_eq!(v["usage"]["prompt_tokens_details"]["cached_tokens"], 400);
    assert_eq!(
        v["usage"]["completion_tokens_details"]["reasoning_tokens"],
        120
    );

    let (uri, headers, sent) = fake.last();
    assert_eq!(uri, "/v1/chat/completions");
    assert_eq!(headers["authorization"], "Bearer sk-configured");
    assert_eq!(sent["model"], "gpt-4o-mini");
    assert_eq!(sent["max_completion_tokens"], 77);
    assert_eq!(sent["stream"], false);
    let t = sent["temperature"].as_f64().unwrap();
    assert!((t - 0.4).abs() < 1e-6, "{t}");
    assert_eq!(sent["stop"], json!(["END"]));
    assert_eq!(
        sent["messages"][0],
        json!({"role": "system", "content": "be brief"})
    );
    assert_eq!(
        sent["messages"][1],
        json!({"role": "user", "content": "one"})
    );
}

#[tokio::test]
async fn billing_gets_each_kind_of_token_once() {
    let (url, _fake) = start(Answer::Json(completion())).await;
    let p = OpenAiProvider::new(&url, Some("k".into())).unwrap();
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
async fn own_key_replaces_the_configured_one() {
    let (url, fake) = start(Answer::Json(completion())).await;
    let router = router_for(&url, Some("sk-configured"));
    send(
        &router,
        post(&body(json!({})), &[("x-graphrt-provider-key", "sk-mine")]),
    )
    .await;
    assert_eq!(fake.last().1["authorization"], "Bearer sk-mine");
}

#[tokio::test]
async fn a_reasoning_model_gets_no_sampling_options() {
    let (url, fake) = start(Answer::Json(completion())).await;
    let router = router_for(&url, Some("k"));
    let req = body(json!({"model": "o3-mini", "temperature": 0.3, "stop": ["x"]}));
    let r = send(&router, post(&req, &[])).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let sent = fake.last().2;
    assert!(sent.get("temperature").is_none() && sent.get("stop").is_none());
}

#[tokio::test]
async fn a_refusal_is_a_content_filter_finish() {
    let (url, _f) = start(Answer::Json(json!({
        "id": "x", "model": "gpt-4o-mini",
        "choices": [{"message": {"role": "assistant", "content": null, "refusal": "no"}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 3, "completion_tokens": 1}
    })))
    .await;
    let r = send(&router_for(&url, Some("k")), post(&body(json!({})), &[])).await;
    assert_eq!(r.json()["choices"][0]["finish_reason"], "content_filter");
}

#[tokio::test]
async fn upstream_errors_map_to_the_router_errors() {
    let (url, fake) = start(Answer::Status(
        401,
        json!({"error": {"message": "bad key"}}),
        None,
    ))
    .await;
    let router = router_for(&url, Some("k"));
    let r = send(&router, post(&body(json!({})), &[])).await;
    assert_eq!(
        (r.status.as_u16(), r.json()["error"]["code"].as_str()),
        (502, Some("provider_auth_failed"))
    );
    let r = send(
        &router,
        post(&body(json!({})), &[("x-graphrt-provider-key", "sk-bad")]),
    )
    .await;
    assert_eq!(
        (r.status.as_u16(), r.json()["error"]["code"].as_str()),
        (401, Some("invalid_provider_key"))
    );

    fake.set(Answer::Status(
        429,
        json!({"error": {"message": "slow"}}),
        Some("7"),
    ));
    let r = send(&router, post(&body(json!({})), &[])).await;
    assert_eq!(r.status, 429);
    assert_eq!(r.headers["retry-after"], "7");

    fake.set(Answer::Status(
        503,
        json!({"error": {"message": "x"}}),
        None,
    ));
    assert_eq!(send(&router, post(&body(json!({})), &[])).await.status, 502);

    // Enough failures in a row pause the provider, so the next check uses a fresh router.
    let router = router_for(&url, Some("k"));
    fake.set(Answer::Status(
        400,
        json!({"error": {"message": "bad input"}}),
        None,
    ));
    let r = send(&router, post(&body(json!({})), &[])).await;
    assert_eq!(
        (r.status.as_u16(), r.json()["error"]["message"].as_str()),
        (400, Some("provider_rejected: bad input"))
    );
}

#[tokio::test]
async fn no_key_at_all_is_provider_not_configured() {
    let (url, _f) = start(Answer::Json(completion())).await;
    let r = send(&router_for(&url, None), post(&body(json!({})), &[])).await;
    assert_eq!(
        (r.status.as_u16(), r.json()["error"]["code"].as_str()),
        (503, Some("provider_not_configured"))
    );
}

#[tokio::test]
async fn streams_text_asks_for_usage_and_reports_it() {
    let sse = sse_lines(&[
        json!({"choices": [{"delta": {"role": "assistant"}, "finish_reason": null}]}),
        json!({"choices": [{"delta": {"content": "Ha"}, "finish_reason": null}]}),
        json!({"choices": [{"delta": {"content": "lo"}, "finish_reason": null}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}),
        json!({"choices": [], "usage": {"prompt_tokens": 20, "completion_tokens": 4,
            "prompt_tokens_details": {"cached_tokens": 5}}}),
    ]) + "data: [DONE]\n\n";
    let (url, fake) = start(Answer::Sse(sse, 17)).await;
    let p = OpenAiProvider::new(&url, Some("k".into())).unwrap();
    let meter = TestMeter::new();
    let router = router_with(
        Registry::new().with(Arc::new(p)),
        meter.clone(),
        &config(&[]),
    );
    let req = body(json!({"stream": true, "stream_options": {"include_usage": true}}));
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
    assert_eq!(
        fake.last().2["stream_options"],
        json!({"include_usage": true})
    );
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
                estimated: false
            })
        ),
        "{events:?}"
    );
}

#[tokio::test]
async fn an_error_inside_the_stream_is_a_failure_not_text() {
    let sse = sse_lines(&[
        json!({"choices": [{"delta": {"content": "Ha"}, "finish_reason": null}]}),
        json!({"error": {"type": "server_error", "message": "boom"}}),
    ]);
    let (url, _f) = start(Answer::Sse(sse, 64)).await;
    let router = router_for(&url, Some("k"));
    let r = send(&router, post(&body(json!({"stream": true})), &[])).await;
    assert!(r.body.contains("provider_unavailable"), "{}", r.body);
    assert!(r.body.contains("[DONE]"));
}
