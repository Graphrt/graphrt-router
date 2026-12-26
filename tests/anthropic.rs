#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use common::fake::*;
use common::*;
use graphrt_router::provider::Usage;
use serde_json::{Value, json};

fn message_reply() -> Value {
    json!({
        "id": "msg_01", "type": "message", "role": "assistant", "model": "claude-haiku-5-5",
        "content": [{"type": "text", "text": "Halo "}, {"type": "text", "text": "dunia"}],
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 25, "output_tokens": 9,
                  "cache_read_input_tokens": 1000, "cache_creation_input_tokens": 200}
    })
}

#[tokio::test]
async fn sends_the_anthropic_request_and_reads_full_usage() {
    let (url, fake) = start_fake(Answer::Json(message_reply())).await;
    let router = router_for(&url, Some("sk-configured"));
    let body = claude(json!({
        "messages": [
            {"role": "system", "content": "be brief"},
            {"role": "user", "content": "one"},
            {"role": "user", "content": "two"}
        ],
        "max_tokens": 321, "temperature": 0.5, "stop": ["END"]
    }));
    let r = send(&router, post(&body, &[])).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let v = r.json();
    assert_eq!(v["choices"][0]["message"]["content"], "Halo dunia");
    assert_eq!(v["choices"][0]["finish_reason"], "stop");
    assert_eq!(v["usage"]["prompt_tokens"], 1225);
    assert_eq!(v["usage"]["completion_tokens"], 9);
    assert_eq!(v["usage"]["prompt_tokens_details"]["cached_tokens"], 1000);
    assert_eq!(v["usage"]["cache_write_tokens"], 200);

    let seen = fake.seen.lock().unwrap();
    let (headers, sent) = &seen[0];
    assert_eq!(headers["x-api-key"], "sk-configured");
    assert_eq!(headers["anthropic-version"], "2023-06-01");
    assert_eq!(sent["model"], "claude-haiku-5-5");
    assert_eq!(sent["system"], "be brief");
    assert_eq!(sent["max_tokens"], 321);
    assert_eq!(sent["stream"], false);
    assert_eq!(sent["stop_sequences"], json!(["END"]));
    assert_eq!(
        sent["messages"],
        json!([{"role": "user", "content": "one\n\ntwo"}])
    );
}

#[tokio::test]
async fn own_key_replaces_the_configured_key() {
    let (url, fake) = start_fake(Answer::Json(message_reply())).await;
    let router = router_for(&url, Some("sk-configured"));
    let r = send(
        &router,
        post(&claude(json!({})), &[("x-graphrt-provider-key", "sk-user")]),
    )
    .await;
    assert_eq!(r.status, 200);
    assert_eq!(fake.seen.lock().unwrap()[0].0["x-api-key"], "sk-user");
}

#[tokio::test]
async fn no_key_anywhere_is_503() {
    let (url, fake) = start_fake(Answer::Json(message_reply())).await;
    let router = router_for(&url, None);
    let r = send(&router, post(&claude(json!({})), &[])).await;
    assert_eq!(r.status, 503);
    assert_eq!(r.json()["error"]["code"], "provider_not_configured");
    assert!(fake.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn upstream_errors_map_to_clean_codes() {
    let cases = [
        (
            401,
            json!({"error": {"type": "authentication_error", "message": "bad key"}}),
            None,
            502,
            "provider_auth_failed",
        ),
        (
            429,
            json!({"error": {"type": "rate_limit_error", "message": "slow down"}}),
            Some("7"),
            429,
            "provider_rate_limited",
        ),
        (
            529,
            json!({"error": {"type": "overloaded_error", "message": "busy"}}),
            None,
            502,
            "provider_unavailable",
        ),
        (
            500,
            json!({"error": {"type": "api_error", "message": "oops"}}),
            None,
            502,
            "provider_unavailable",
        ),
        (
            400,
            json!({"error": {"type": "invalid_request_error", "message": "max_tokens too big for model"}}),
            None,
            400,
            "provider_rejected",
        ),
    ];
    for (upstream, body, retry, status, code) in cases {
        let (url, _) = start_fake(Answer::Status(upstream, body, retry)).await;
        let router = router_for(&url, Some("sk"));
        let r = send(&router, post(&claude(json!({})), &[])).await;
        assert_eq!(r.status, status, "upstream {upstream}: {}", r.body);
        assert_eq!(r.json()["error"]["code"], code);
        if let Some(secs) = retry {
            assert_eq!(r.headers["retry-after"], secs);
        }
        if upstream == 400 {
            assert!(r.body.contains("max_tokens too big for model"));
        }
    }
}

#[tokio::test]
async fn upstream_auth_failure_with_own_key_is_401() {
    let (url, _) = start_fake(Answer::Status(
        401,
        json!({"error": {"message": "x"}}),
        None,
    ))
    .await;
    let router = router_for(&url, None);
    let r = send(
        &router,
        post(&claude(json!({})), &[("x-graphrt-provider-key", "sk-bad")]),
    )
    .await;
    assert_eq!(r.status, 401);
    assert_eq!(r.json()["error"]["code"], "invalid_provider_key");
}

fn stream_events() -> Vec<(&'static str, Value)> {
    vec![
        (
            "message_start",
            json!({"type": "message_start", "message": {"id": "msg_1", "model": "claude-haiku-5-5",
            "usage": {"input_tokens": 25, "output_tokens": 1, "cache_read_input_tokens": 1000, "cache_creation_input_tokens": 200}}}),
        ),
        (
            "content_block_start",
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        ),
        ("ping", json!({"type": "ping"})),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Halo "}}),
        ),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "private"}}),
        ),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "d\u{fc}nya"}}),
        ),
        (
            "content_block_stop",
            json!({"type": "content_block_stop", "index": 0}),
        ),
        (
            "message_delta",
            json!({"type": "message_delta", "delta": {"stop_reason": "max_tokens"}, "usage": {"output_tokens": 42}}),
        ),
        ("message_stop", json!({"type": "message_stop"})),
    ]
}

#[tokio::test]
async fn streams_text_and_merges_usage_from_start_and_end() {
    for size in [1, 7, 64, 100_000] {
        let (url, _) = start_fake(Answer::Sse(sse(&stream_events()), size)).await;
        let router = router_for(&url, Some("sk"));
        let body = claude(json!({"stream": true, "stream_options": {"include_usage": true}}));
        let r = send(&router, post(&body, &[])).await;
        assert_eq!(r.status, 200);
        let data = sse_data(&r.body);
        let chunks: Vec<Value> = data[..data.len() - 1]
            .iter()
            .map(|d| serde_json::from_str(d).unwrap())
            .collect();
        let text: String = chunks
            .iter()
            .filter_map(|c| c["choices"][0]["delta"]["content"].as_str())
            .collect();
        assert_eq!(text, "Halo d\u{fc}nya", "chunk size {size}");
        assert!(
            !r.body.contains("private"),
            "thinking text is not forwarded"
        );
        let finish = chunks
            .iter()
            .find_map(|c| c["choices"][0]["finish_reason"].as_str());
        assert_eq!(finish, Some("length"));
        let u = &chunks.last().unwrap()["usage"];
        assert_eq!(u["prompt_tokens"], 1225);
        assert_eq!(u["completion_tokens"], 42);
        assert_eq!(u["prompt_tokens_details"]["cached_tokens"], 1000);
    }
}

#[tokio::test]
async fn upstream_error_event_mid_stream_reaches_the_client() {
    let mut events = stream_events();
    events.truncate(4);
    events.push((
        "error",
        json!({"type": "error", "error": {"type": "overloaded_error", "message": "busy"}}),
    ));
    let (url, _) = start_fake(Answer::Sse(sse(&events), 50)).await;
    let router = router_for(&url, Some("sk"));
    let r = send(&router, post(&claude(json!({"stream": true})), &[])).await;
    assert_eq!(r.status, 200);
    assert!(r.body.contains("Halo "));
    assert!(r.body.contains("provider_unavailable"));
    assert!(r.body.trim_end().ends_with("[DONE]"));
}

#[tokio::test]
async fn stream_cut_off_without_message_stop_is_flagged() {
    let mut events = stream_events();
    events.truncate(4);
    let (url, _) = start_fake(Answer::Sse(sse(&events), 50)).await;
    let router = router_for(&url, Some("sk"));
    let r = send(&router, post(&claude(json!({"stream": true})), &[])).await;
    assert!(r.body.contains("stream_truncated"), "{}", r.body);
}

#[tokio::test]
async fn usage_type_is_exposed_for_other_adapters() {
    // Guard for the contract the billing meter relies on: five separate counters.
    let u = Usage {
        input: 1,
        output: 2,
        cache_read: 3,
        cache_write: 4,
        reasoning: 5,
    };
    assert_eq!(
        u.input + u.output + u.cache_read + u.cache_write + u.reasoning,
        15
    );
}

#[tokio::test]
async fn the_workspace_header_goes_with_the_routers_own_key_only() {
    use graphrt_router::meter::NoopMeter;
    use graphrt_router::provider::Registry;
    use graphrt_router::provider::anthropic::AnthropicProvider;
    use std::sync::Arc;

    let (url, fake) = start_fake(Answer::Json(message_reply())).await;
    let provider = AnthropicProvider::new(&url, Some("sk-configured".into()))
        .unwrap()
        .with_workspace(Some("wrkspc_test".into()));
    let router = router_with(
        Registry::new().with(Arc::new(provider)),
        Arc::new(NoopMeter),
        &config(&[]),
    );
    let r = send(&router, post(&claude(json!({})), &[])).await;
    assert_eq!(r.status, 200, "{}", r.body);
    // A key the caller brought belongs to the caller's own workspace: no header there.
    let r = send(
        &router,
        post(&claude(json!({})), &[("x-graphrt-provider-key", "sk-mine")]),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let seen = fake.seen.lock().unwrap();
    assert_eq!(seen[0].0["anthropic-workspace-id"], "wrkspc_test");
    assert!(seen[1].0.get("anthropic-workspace-id").is_none());
}

#[tokio::test]
async fn no_workspace_header_when_none_is_configured() {
    let (url, fake) = start_fake(Answer::Json(message_reply())).await;
    let router = router_for(&url, Some("sk"));
    send(&router, post(&claude(json!({})), &[])).await;
    assert!(
        fake.seen.lock().unwrap()[0]
            .0
            .get("anthropic-workspace-id")
            .is_none()
    );
}

#[tokio::test]
async fn used_up_credit_is_an_unavailable_provider_so_the_tier_can_move_on() {
    // Anthropic answers 400 with the credit message; a billing 402 is the same thing. Neither
    // is the caller's fault, so neither is a 400 to the client.
    for (upstream, message) in [
        (
            400,
            "Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing",
        ),
        (402, "payment required"),
        (400, "You have reached your workspace spend limit"),
    ] {
        let (url, _) = start_fake(Answer::Status(
            upstream,
            json!({"type": "error", "error": {"type": "invalid_request_error", "message": message}}),
            None,
        ))
        .await;
        let router = router_for(&url, Some("sk"));
        let r = send(&router, post(&claude(json!({})), &[])).await;
        assert_eq!(r.status, 502, "{upstream} {message}: {}", r.body);
        assert_eq!(r.json()["error"]["code"], "provider_unavailable");
    }
    // An ordinary 400 still goes back as the caller's own error.
    let (url, _) = start_fake(Answer::Status(
        400,
        json!({"type": "error", "error": {"type": "invalid_request_error", "message": "messages: field required"}}),
        None,
    ))
    .await;
    let r = send(&router_for(&url, Some("sk")), post(&claude(json!({})), &[])).await;
    assert_eq!(r.json()["error"]["code"], "provider_rejected");
}

/// Anthropic counts thinking inside `output_tokens` and says how much of it was thinking in
/// `output_tokens_details.thinking_tokens`. The router reports that part as reasoning, and the
/// completion total stays what Anthropic billed.
#[tokio::test]
async fn thinking_tokens_are_reported_as_reasoning_inside_the_same_total() {
    let mut reply = message_reply();
    reply["usage"] = json!({"input_tokens": 25, "output_tokens": 53,
                            "output_tokens_details": {"thinking_tokens": 50}});
    let (url, _) = start_fake(Answer::Json(reply)).await;
    let router = router_for(&url, Some("sk"));
    let r = send(&router, post(&claude(json!({})), &[])).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let u = &r.json()["usage"];
    assert_eq!(u["completion_tokens"], 53);
    assert_eq!(u["completion_tokens_details"]["reasoning_tokens"], 50);
    assert_eq!(u["total_tokens"], 78);
}

/// Without the field (an older answer, or a model that did not think) nothing is guessed.
#[tokio::test]
async fn no_thinking_count_means_no_reasoning_tokens() {
    let (url, _) = start_fake(Answer::Json(message_reply())).await;
    let router = router_for(&url, Some("sk"));
    let r = send(&router, post(&claude(json!({})), &[])).await;
    let u = &r.json()["usage"];
    assert_eq!(u["completion_tokens"], 9);
    assert_eq!(u["completion_tokens_details"]["reasoning_tokens"], 0);
}

/// In a stream the count comes with the last usage (`message_delta`), cumulative. An answer
/// that was all thinking (cut at `max_tokens`) keeps its total: the output of `message_start`
/// is not added on top of it.
#[tokio::test]
async fn a_stream_reports_thinking_from_its_last_usage() {
    for (output, thinking) in [(53u64, 50u64), (40, 40)] {
        let mut events = stream_events();
        let last = events.len() - 2;
        events[last].1 = json!({"type": "message_delta", "delta": {"stop_reason": "max_tokens"},
            "usage": {"output_tokens": output, "output_tokens_details": {"thinking_tokens": thinking}}});
        let (url, _) = start_fake(Answer::Sse(sse(&events), 64)).await;
        let router = router_for(&url, Some("sk"));
        let body = claude(json!({"stream": true, "stream_options": {"include_usage": true}}));
        let r = send(&router, post(&body, &[])).await;
        assert_eq!(r.status, 200);
        let data = sse_data(&r.body);
        let last: Value = serde_json::from_str(&data[data.len() - 2]).unwrap();
        let u = &last["usage"];
        assert_eq!(u["completion_tokens"], output, "{output}/{thinking}");
        assert_eq!(
            u["completion_tokens_details"]["reasoning_tokens"], thinking,
            "{output}/{thinking}"
        );
    }
}
