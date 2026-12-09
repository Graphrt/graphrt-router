#![allow(clippy::expect_used, clippy::unwrap_used)]
//! The Gemini adapter against a fake of its API. No real call is made.

mod common;

use std::sync::Arc;

use common::http_fake::*;
use common::*;
use graphrt_router::meter::NoopMeter;
use graphrt_router::provider::gemini::GeminiProvider;
use graphrt_router::provider::{Registry, Usage};
use serde_json::{Value, json};

fn router_for(url: &str, key: Option<&str>) -> axum::Router {
    let p = GeminiProvider::new(url, key.map(str::to_owned)).unwrap();
    router_with(
        Registry::new().with(Arc::new(p)),
        Arc::new(NoopMeter),
        &config(&[]),
    )
}

fn body(extra: Value) -> Value {
    let mut b = json!({"model": "gemini-2.5-flash-lite", "messages": [{"role": "user", "content": "hello"}]});
    for (k, v) in extra.as_object().unwrap() {
        b[k] = v.clone();
    }
    b
}

fn answer() -> Value {
    json!({
        "responseId": "r1", "modelVersion": "gemini-2.5-flash-lite-001",
        "candidates": [{"content": {"role": "model", "parts": [
            {"text": "pondering", "thought": true}, {"text": "Halo "}, {"text": "dunia"}]},
            "finishReason": "STOP"}],
        "usageMetadata": {"promptTokenCount": 1000, "candidatesTokenCount": 200,
            "cachedContentTokenCount": 300, "thoughtsTokenCount": 50}
    })
}

#[tokio::test]
async fn sends_the_gemini_request_and_reads_usage_with_thinking_apart() {
    let (url, fake) = start(Answer::Json(answer())).await;
    let router = router_for(&url, Some("g-configured"));
    let req = body(json!({
        "messages": [
            {"role": "system", "content": "be brief"},
            {"role": "user", "content": "one"},
            {"role": "assistant", "content": "two"},
            {"role": "user", "content": "three"}
        ],
        "max_tokens": 55, "temperature": 0.2, "top_p": 0.9, "stop": ["END"]
    }));
    let r = send(&router, post(&req, &[])).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let v = r.json();
    assert_eq!(
        v["choices"][0]["message"]["content"], "Halo dunia",
        "thoughts are not the answer"
    );
    assert_eq!(v["model"], "gemini-2.5-flash-lite-001");
    assert_eq!(v["usage"]["prompt_tokens"], 1000);
    assert_eq!(v["usage"]["completion_tokens"], 250, "answer plus thinking");
    assert_eq!(v["usage"]["prompt_tokens_details"]["cached_tokens"], 300);
    assert_eq!(
        v["usage"]["completion_tokens_details"]["reasoning_tokens"],
        50
    );

    let (uri, headers, sent) = fake.last();
    assert_eq!(uri, "/v1beta/models/gemini-2.5-flash-lite:generateContent");
    assert_eq!(headers["x-goog-api-key"], "g-configured");
    assert!(!uri.contains("g-configured"), "the key is not in the URL");
    assert_eq!(
        sent["systemInstruction"],
        json!({"parts": [{"text": "be brief"}]})
    );
    assert_eq!(
        sent["contents"][1],
        json!({"role": "model", "parts": [{"text": "two"}]})
    );
    assert_eq!(sent["generationConfig"]["maxOutputTokens"], 55);
    let top_p = sent["generationConfig"]["topP"].as_f64().unwrap();
    assert!((top_p - 0.9).abs() < 1e-6, "{top_p}");
    assert_eq!(sent["generationConfig"]["stopSequences"], json!(["END"]));
}

#[tokio::test]
async fn billing_gets_cached_input_and_thinking_as_their_own_kinds() {
    let (url, _f) = start(Answer::Json(answer())).await;
    let p = GeminiProvider::new(&url, Some("k".into())).unwrap();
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
    assert_eq!(
        meter.commits.lock().unwrap()[0].usage,
        Usage {
            input: 700,
            output: 200,
            cache_read: 300,
            cache_write: 0,
            reasoning: 50
        }
    );
}

#[tokio::test]
async fn a_blocked_prompt_is_a_content_filter_answer_and_not_an_error() {
    let (url, _f) = start(Answer::Json(json!({
        "promptFeedback": {"blockReason": "SAFETY"},
        "usageMetadata": {"promptTokenCount": 7}
    })))
    .await;
    let r = send(&router_for(&url, Some("k")), post(&body(json!({})), &[])).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["choices"][0]["finish_reason"], "content_filter");
}

#[tokio::test]
async fn an_answer_with_nothing_in_it_is_unreadable() {
    let (url, _f) = start(Answer::Json(json!({"candidates": []}))).await;
    let r = send(&router_for(&url, Some("k")), post(&body(json!({})), &[])).await;
    assert_eq!(
        (r.status.as_u16(), r.json()["error"]["code"].as_str()),
        (502, Some("provider_protocol_error"))
    );
}

// Round 21: the prepaid credit of the AI Studio project ran out. Google answers 402 with its
// billing text. That is our account, not the caller's request: no 400, and no billing text of
// Google's in what the caller reads.
#[tokio::test]
async fn our_google_account_out_of_credit_is_an_unavailable_provider_without_googles_text() {
    let (url, _fake) = start(Answer::Status(
        402,
        json!({"error": {"code": 402, "status": "FAILED_PRECONDITION", "message":
            "Your prepayment credits are depleted. Please go to AI Studio at https://ai.studio/projects to manage your project and billing."}}),
        None,
    ))
    .await;
    let router = router_for(&url, Some("k"));
    let r = send(&router, post(&body(json!({})), &[])).await;
    assert_eq!(
        (r.status.as_u16(), r.json()["error"]["code"].as_str()),
        (502, Some("provider_unavailable")),
        "{}",
        r.body
    );
    for word in ["prepayment", "ai.studio", "billing", "depleted"] {
        assert!(!r.body.contains(word), "{word} leaked: {}", r.body);
    }
    // With the caller's own key it is the caller's account, and they are told so in our words.
    let r = send(
        &router,
        post(&body(json!({})), &[("x-graphrt-provider-key", "own")]),
    )
    .await;
    assert_eq!(
        (r.status.as_u16(), r.json()["error"]["code"].as_str()),
        (402, Some("provider_key_out_of_credit")),
        "{}",
        r.body
    );
    assert!(!r.body.contains("ai.studio"), "{}", r.body);
}

#[tokio::test]
async fn errors_map_and_a_bad_key_is_auth_even_though_google_says_400() {
    let (url, fake) = start(Answer::Status(
        400,
        json!({"error": {"message": "API key not valid", "status": "INVALID_ARGUMENT",
            "details": [{"reason": "API_KEY_INVALID"}]}}),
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
        post(&body(json!({})), &[("x-graphrt-provider-key", "bad")]),
    )
    .await;
    assert_eq!(
        (r.status.as_u16(), r.json()["error"]["code"].as_str()),
        (401, Some("invalid_provider_key"))
    );

    fake.set(Answer::Status(
        429,
        json!({"error": {"status": "RESOURCE_EXHAUSTED"}}),
        None,
    ));
    assert_eq!(send(&router, post(&body(json!({})), &[])).await.status, 429);
    fake.set(Answer::Status(
        503,
        json!({"error": {"status": "UNAVAILABLE"}}),
        None,
    ));
    assert_eq!(send(&router, post(&body(json!({})), &[])).await.status, 502);
    // Enough failures in a row pause the provider, so the next checks use a fresh router.
    let router = router_for(&url, Some("k"));
    fake.set(Answer::Status(
        400,
        json!({"error": {"message": "bad input", "status": "INVALID_ARGUMENT"}}),
        None,
    ));
    let r = send(&router, post(&body(json!({})), &[])).await;
    assert_eq!(
        (r.status.as_u16(), r.json()["error"]["message"].as_str()),
        (400, Some("provider_rejected: bad input"))
    );
    fake.set(Answer::Status(
        404,
        json!({"error": {"message": "no such model"}}),
        None,
    ));
    assert_eq!(send(&router, post(&body(json!({})), &[])).await.status, 404);
}

#[tokio::test]
async fn streams_with_usage_in_the_chunks() {
    let sse = sse_lines(&[
        json!({"candidates": [{"content": {"parts": [{"text": "Ha"}]}}],
               "usageMetadata": {"promptTokenCount": 9, "candidatesTokenCount": 1}}),
        json!({"candidates": [{"content": {"parts": [{"text": "lo"}]}, "finishReason": "STOP"}],
               "usageMetadata": {"promptTokenCount": 9, "candidatesTokenCount": 2, "thoughtsTokenCount": 3}}),
    ]);
    let (url, fake) = start(Answer::Sse(sse, 23)).await;
    let p = GeminiProvider::new(&url, Some("k".into())).unwrap();
    let meter = TestMeter::new();
    let router = router_with(
        Registry::new().with(Arc::new(p)),
        meter.clone(),
        &config(&[]),
    );
    let r = send(
        &router,
        post(
            &body(json!({"stream": true})),
            &[("x-graphrt-user", "alice")],
        ),
    )
    .await;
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
        fake.last().0,
        "/v1beta/models/gemini-2.5-flash-lite:streamGenerateContent?alt=sse"
    );
    let events = meter.wait_for(2).await;
    assert!(
        matches!(
            events.last(),
            Some(Event::Commit {
                outcome: "ok",
                usage: Usage {
                    input: 9,
                    output: 2,
                    reasoning: 3,
                    ..
                },
                estimated: false
            })
        ),
        "{events:?}"
    );
}
