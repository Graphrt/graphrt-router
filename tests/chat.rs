#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

mod common;

use std::sync::Arc;

use common::*;
use graphrt_router::meter::{MeterError, NoopMeter};
use graphrt_router::provider::FinishReason;
use graphrt_router::provider::Usage;
use graphrt_router::provider::mock::{MockFailure, Script};
use serde_json::json;

fn usage(input: u64, output: u64) -> Usage {
    Usage {
        input,
        output,
        ..Usage::default()
    }
}

#[tokio::test]
async fn non_stream_reply_has_full_usage_in_openai_shape() {
    let (router, mock) = mock_router(Arc::new(NoopMeter));
    mock.push(Script::Reply {
        pieces: vec!["hi ".into(), "you".into()],
        usage: Usage {
            input: 100,
            output: 20,
            cache_read: 300,
            cache_write: 50,
            reasoning: 7,
        },
        finish: FinishReason::Stop,
    });
    let r = send(&router, post(&chat_request(json!({})), &[])).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let v = r.json();
    assert_eq!(v["object"], "chat.completion");
    assert_eq!(v["choices"][0]["message"]["content"], "hi you");
    assert_eq!(v["choices"][0]["finish_reason"], "stop");
    assert_eq!(v["usage"]["prompt_tokens"], 450);
    // Like OpenAI, completion_tokens includes the reasoning tokens (20 + 7).
    assert_eq!(v["usage"]["completion_tokens"], 27);
    assert_eq!(v["usage"]["total_tokens"], 477);
    assert_eq!(v["usage"]["prompt_tokens_details"]["cached_tokens"], 300);
    assert_eq!(
        v["usage"]["completion_tokens_details"]["reasoning_tokens"],
        7
    );
    assert_eq!(v["usage"]["cache_write_tokens"], 50);
    assert!(r.headers.contains_key("x-request-id"));
}

#[tokio::test]
async fn stream_sends_chunks_usage_and_done() {
    let (router, mock) = mock_router(Arc::new(NoopMeter));
    mock.push(Script::Reply {
        pieces: vec!["a".into(), "b".into()],
        usage: usage(10, 2),
        finish: FinishReason::Length,
    });
    let body = chat_request(json!({"stream": true, "stream_options": {"include_usage": true}}));
    let r = send(&router, post(&body, &[])).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.headers["content-type"], "text/event-stream");
    let data = sse_data(&r.body);
    assert_eq!(data.last().map(String::as_str), Some("[DONE]"));
    let chunks: Vec<serde_json::Value> = data[..data.len() - 1]
        .iter()
        .map(|d| serde_json::from_str(d).expect("chunk is json"))
        .collect();
    assert_eq!(chunks[0]["choices"][0]["delta"]["role"], "assistant");
    let text: String = chunks
        .iter()
        .filter_map(|c| c["choices"][0]["delta"]["content"].as_str())
        .collect();
    assert_eq!(text, "ab");
    let finish = chunks
        .iter()
        .find_map(|c| c["choices"][0]["finish_reason"].as_str())
        .expect("finish reason");
    assert_eq!(finish, "length");
    let last = chunks.last().expect("usage chunk");
    assert_eq!(last["choices"].as_array().map(Vec::len), Some(0));
    assert_eq!(last["usage"]["prompt_tokens"], 10);
    assert_eq!(last["usage"]["completion_tokens"], 2);
}

#[tokio::test]
async fn stream_without_include_usage_has_no_usage_chunk() {
    let (router, _) = mock_router(Arc::new(NoopMeter));
    let r = send(&router, post(&chat_request(json!({"stream": true})), &[])).await;
    assert!(!r.body.contains("\"usage\""), "{}", r.body);
    assert!(r.body.contains("[DONE]"));
}

#[tokio::test]
async fn token_is_required_and_healthz_is_open() {
    let (router, _) = mock_router(Arc::new(NoopMeter));
    let health = send(
        &router,
        axum::http::Request::builder()
            .uri("/healthz")
            .body(axum::body::Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(health.status, 200);
    for auth in [
        None,
        Some("Bearer wrong"),
        Some("Bearer "),
        Some("test-token"),
    ] {
        let mut req = axum::http::Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("content-type", "application/json");
        if let Some(a) = auth {
            req = req.header("authorization", a);
        }
        let req = req
            .body(axum::body::Body::from(chat_request(json!({})).to_string()))
            .expect("request");
        let r = send(&router, req).await;
        assert_eq!(r.status, 401, "auth {auth:?}");
        assert_eq!(r.json()["error"]["code"], "invalid_token");
    }
}

#[tokio::test]
async fn bad_requests_get_clear_codes() {
    let (router, mock) = mock_router(Arc::new(NoopMeter));
    let cases = [
        (
            chat_request(json!({"model": "gpt-nope"})),
            404,
            "model_not_found",
        ),
        (
            chat_request(json!({"functions": []})),
            400,
            "unsupported_feature",
        ),
        (
            chat_request(json!({"messages": []})),
            400,
            "invalid_messages",
        ),
        (
            chat_request(json!({"max_tokens": 10_000_000})),
            400,
            "max_tokens_too_large",
        ),
    ];
    for (body, status, code) in cases {
        let r = send(&router, post(&body, &[])).await;
        assert_eq!(r.status, status, "{}", r.body);
        assert_eq!(r.json()["error"]["code"], code);
    }
    let broken = axum::http::Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("authorization", format!("Bearer {TOKEN}"))
        .header("content-type", "application/json")
        .body(axum::body::Body::from("{not json"))
        .expect("request");
    let r = send(&router, broken).await;
    assert_eq!(r.status, 400);
    assert_eq!(r.json()["error"]["code"], "invalid_body");
    assert_eq!(mock.calls(), 0, "nothing reached the provider");
}

#[tokio::test]
async fn oversized_body_is_413() {
    let mock = graphrt_router::provider::mock::MockProvider::new();
    let registry = graphrt_router::provider::Registry::new().with(Arc::new(mock));
    let cfg = config(&[("ROUTER_MAX_BODY_BYTES", "200")]);
    let router = router_with(registry, Arc::new(NoopMeter), &cfg);
    let big = chat_request(json!({"messages": [{"role": "user", "content": "x".repeat(500)}]}));
    let r = send(&router, post(&big, &[])).await;
    assert_eq!(r.status, 413, "{}", r.body);
    assert_eq!(r.json()["error"]["code"], "request_too_large");
}

#[tokio::test]
async fn provider_failures_map_to_http_errors() {
    let (router, mock) = mock_router(Arc::new(NoopMeter));
    for (failure, status, code) in [
        (MockFailure::Unavailable, 502, "provider_unavailable"),
        (MockFailure::RateLimited, 429, "provider_rate_limited"),
        (MockFailure::Rejected, 400, "provider_rejected"),
        (MockFailure::Auth, 502, "provider_auth_failed"),
    ] {
        mock.push(Script::FailEarly(failure));
        if matches!(failure, MockFailure::Unavailable) {
            // The router tries a failing provider a second time before it gives up.
            mock.push(Script::FailEarly(failure));
        }
        let r = send(&router, post(&chat_request(json!({})), &[])).await;
        assert_eq!(r.status, status, "{}", r.body);
        assert_eq!(r.json()["error"]["code"], code);
        if status == 429 {
            assert_eq!(r.headers["retry-after"], "2");
        }
    }
}

#[tokio::test]
async fn stream_failing_before_a_token_is_an_http_error() {
    let (router, mock) = mock_router(Arc::new(NoopMeter));
    mock.set_down(Some(MockFailure::Unavailable));
    let r = send(&router, post(&chat_request(json!({"stream": true})), &[])).await;
    assert_eq!(r.status, 502);
}

// --- owner headers and metering -------------------------------------------------------

#[tokio::test]
async fn charged_requests_need_an_owner_and_teams_need_an_actor() {
    let meter = TestMeter::new();
    let (router, _) = mock_router(meter.clone());
    let body = chat_request(json!({}));

    let r = send(&router, post(&body, &[])).await;
    assert_eq!(
        (r.status.as_u16(), r.json()["error"]["code"].clone()),
        (400, json!("owner_required"))
    );

    let r = send(&router, post(&body, &[("x-graphrt-team", "ws_1")])).await;
    assert_eq!(
        (r.status.as_u16(), r.json()["error"]["code"].clone()),
        (400, json!("actor_required"))
    );

    let r = send(
        &router,
        post(
            &body,
            &[
                ("x-graphrt-team", "ws_1"),
                ("x-graphrt-user", "u1"),
                ("x-graphrt-actor", "a"),
            ],
        ),
    )
    .await;
    assert_eq!(
        (r.status.as_u16(), r.json()["error"]["code"].clone()),
        (400, json!("ambiguous_owner"))
    );
    assert!(
        meter.events().is_empty(),
        "no reservation without a valid owner"
    );
}

#[tokio::test]
async fn team_request_reserves_on_the_team_wallet_and_commits_provider_usage() {
    let meter = TestMeter::new();
    let (router, mock) = mock_router(meter.clone());
    mock.push(Script::Reply {
        pieces: vec!["ok".into()],
        usage: Usage {
            input: 11,
            output: 3,
            cache_read: 5,
            cache_write: 1,
            reasoning: 2,
        },
        finish: FinishReason::Stop,
    });
    let r = send(
        &router,
        post(
            &chat_request(json!({"max_tokens": 77})),
            &[
                ("x-graphrt-team", "ws_acme"),
                ("x-graphrt-actor", "acct-9"),
                ("idempotency-key", "client-key-1"),
                ("x-graphrt-run-id", "run-5"),
            ],
        ),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let events = meter.events();
    let mut sent_request_id = String::new();
    match &events[0] {
        Event::Reserve {
            owner_kind,
            owner_ref,
            actor,
            request_id,
            model,
            max_output_tokens,
            input_tokens,
        } => {
            assert_eq!(
                (*owner_kind, owner_ref.as_str(), actor.as_str()),
                ("team", "ws_acme", "acct-9")
            );
            assert!(request_id.starts_with("req_"), "{request_id}");
            assert_ne!(
                request_id, "client-key-1",
                "the client key is never the request id"
            );
            sent_request_id.clone_from(request_id);
            assert_eq!(model, "mock-small");
            assert_eq!(*max_output_tokens, 77);
            assert!(*input_tokens > 0);
        }
        other => panic!("expected reserve, got {other:?}"),
    }
    assert_eq!(
        events[1],
        Event::Commit {
            outcome: "ok",
            usage: Usage {
                input: 11,
                output: 3,
                cache_read: 5,
                cache_write: 1,
                reasoning: 2
            },
            estimated: false,
        }
    );
    assert_eq!(events.len(), 2);
    // Balance after the charge, in micro credits.
    assert_eq!(r.headers["x-graphrt-balance"], "98000000");
    assert_eq!(r.headers["x-request-id"], sent_request_id.as_str());
}

#[tokio::test]
async fn personal_request_is_its_own_actor() {
    let meter = TestMeter::new();
    let (router, _) = mock_router(meter.clone());
    let r = send(
        &router,
        post(&chat_request(json!({})), &[("x-graphrt-user", "alice")]),
    )
    .await;
    assert_eq!(r.status, 200);
    match &meter.events()[0] {
        Event::Reserve {
            owner_kind,
            owner_ref,
            actor,
            ..
        } => {
            assert_eq!(
                (*owner_kind, owner_ref.as_str(), actor.as_str()),
                ("user", "alice", "alice")
            );
        }
        other => panic!("expected reserve, got {other:?}"),
    }
}

#[tokio::test]
async fn provider_error_releases_the_reservation() {
    let meter = TestMeter::new();
    let (router, mock) = mock_router(meter.clone());
    mock.set_down(Some(MockFailure::Unavailable));
    let r = send(
        &router,
        post(&chat_request(json!({})), &[("x-graphrt-user", "u")]),
    )
    .await;
    assert_eq!(r.status, 502);
    let events = meter.events();
    assert_eq!(events.len(), 2);
    assert_eq!(events[1], Event::Release);
}

#[tokio::test]
async fn meter_refusals_become_402_before_the_provider_is_called() {
    let meter = TestMeter::new();
    let (router, mock) = mock_router(meter.clone());
    meter.fail_reserve(MeterError::InsufficientCredit {
        requested_micro: 5_000_000,
        available_micro: 1_000_000,
        resumable: true,
    });
    let r = send(
        &router,
        post(&chat_request(json!({})), &[("x-graphrt-user", "u")]),
    )
    .await;
    assert_eq!(r.status, 402);
    let e = &r.json()["error"];
    assert_eq!(e["code"], "insufficient_credit");
    assert_eq!(e["resumable"], true);
    assert_eq!(e["requested_micro"], 5_000_000);
    assert_eq!(e["available_micro"], 1_000_000);

    meter.fail_reserve(MeterError::TrialLimit {
        requested_micro: 20_000_000_000,
        limit_micro: 12_000_000_000,
    });
    let r = send(
        &router,
        post(&chat_request(json!({})), &[("x-graphrt-user", "u")]),
    )
    .await;
    assert_eq!(r.status, 402);
    assert_eq!(r.json()["error"]["code"], "trial_hold_limit_exceeded");
    assert_eq!(r.json()["error"]["resumable"], false);

    meter.fail_reserve(MeterError::Unavailable);
    let r = send(
        &router,
        post(&chat_request(json!({})), &[("x-graphrt-user", "u")]),
    )
    .await;
    assert_eq!(r.status, 503, "billing down means fail closed");
    assert_eq!(r.json()["error"]["code"], "billing_unavailable");
    // An own provider key stops too when billing is down, so the message does not offer it.
    assert_eq!(
        r.json()["error"]["message"],
        "billing_unavailable: billing is unavailable, so requests with credit are paused; try again in a moment"
    );
    assert_eq!(mock.calls(), 0);
}

#[tokio::test]
async fn expensive_request_needs_confirmation_and_is_released_meanwhile() {
    // Holds 30 of a balance of 100 (70 after the hold): over the 25 percent line.
    let meter = TestMeter::with(30_000_000, 70_000_000);
    let (router, mock) = mock_router(meter.clone());
    let r = send(
        &router,
        post(&chat_request(json!({})), &[("x-graphrt-user", "u")]),
    )
    .await;
    assert_eq!(r.status, 402);
    let e = &r.json()["error"];
    assert_eq!(e["code"], "confirm_required");
    assert_eq!(e["estimate_micro"], 30_000_000);
    assert_eq!(e["balance_micro"], 100_000_000);
    assert_eq!(mock.calls(), 0);
    assert_eq!(meter.events().last(), Some(&Event::Release));

    let r = send(
        &router,
        post(
            &chat_request(json!({})),
            &[("x-graphrt-user", "u"), ("x-graphrt-confirm", "true")],
        ),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(mock.calls(), 1);
}

#[tokio::test]
async fn small_request_needs_no_confirmation() {
    // 25 of 100 is exactly on the line, not over it.
    let meter = TestMeter::with(25_000_000, 75_000_000);
    let (router, _) = mock_router(meter);
    let r = send(
        &router,
        post(&chat_request(json!({})), &[("x-graphrt-user", "u")]),
    )
    .await;
    assert_eq!(r.status, 200);
}

#[tokio::test]
async fn stream_commits_provider_usage_and_reports_balance() {
    let meter = TestMeter::new();
    let (router, mock) = mock_router(meter.clone());
    mock.push(Script::Reply {
        pieces: vec!["x".into()],
        usage: usage(12, 4),
        finish: FinishReason::Stop,
    });
    let body = chat_request(json!({"stream": true, "stream_options": {"include_usage": true}}));
    let r = send(&router, post(&body, &[("x-graphrt-user", "u")])).await;
    assert_eq!(r.status, 200);
    // At the start of a stream the balance is what the request began with.
    assert_eq!(r.headers["x-graphrt-balance"], "99001000");
    let events = meter.wait_for(2).await;
    assert_eq!(
        events[1],
        Event::Commit {
            outcome: "ok",
            usage: usage(12, 4),
            estimated: false
        }
    );
    let last = sse_data(&r.body);
    let usage_chunk: serde_json::Value =
        serde_json::from_str(&last[last.len() - 2]).expect("usage chunk");
    assert_eq!(usage_chunk["x_graphrt"]["balance_micro"], 98_000_000);
}

#[tokio::test]
async fn stream_broken_after_tokens_commits_what_was_sent() {
    let meter = TestMeter::new();
    let (router, mock) = mock_router(meter.clone());
    mock.push(Script::FailMidStream {
        pieces: vec!["twelve chars".into()],
        usage: Some(usage(40, 0)),
        failure: MockFailure::Unavailable,
    });
    let r = send(
        &router,
        post(
            &chat_request(json!({"stream": true})),
            &[("x-graphrt-user", "u")],
        ),
    )
    .await;
    assert_eq!(r.status, 200, "headers were already sent");
    let data = sse_data(&r.body);
    assert!(
        data.iter().any(|d| d.contains("provider_unavailable")),
        "{}",
        r.body
    );
    assert_eq!(data.last().map(String::as_str), Some("[DONE]"));
    let events = meter.wait_for(2).await;
    // 12 characters delivered = 3 tokens by the router's own count.
    assert_eq!(
        events[1],
        Event::Commit {
            outcome: "partial",
            usage: usage(40, 3),
            estimated: true
        }
    );
    assert_eq!(events.len(), 2);
}

#[tokio::test]
async fn stream_broken_before_any_token_releases() {
    let meter = TestMeter::new();
    let (router, mock) = mock_router(meter.clone());
    // Twice: the router tries a failing provider a second time before it gives up.
    for _ in 0..2 {
        mock.push(Script::FailMidStream {
            pieces: vec![],
            usage: None,
            failure: MockFailure::Unavailable,
        });
    }
    let r = send(
        &router,
        post(
            &chat_request(json!({"stream": true})),
            &[("x-graphrt-user", "u")],
        ),
    )
    .await;
    assert!(r.body.contains("provider_unavailable"));
    let events = meter.wait_for(2).await;
    assert_eq!(events[1], Event::Release);
}

#[tokio::test]
async fn client_going_away_cancels_the_provider_and_commits_known_usage() {
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    let meter = TestMeter::new();
    let (router, mock) = mock_router(meter.clone());
    mock.push(Script::Slow {
        pieces: vec!["abcdefgh".into(); 50],
        usage: usage(30, 1),
        gap: std::time::Duration::from_millis(20),
    });
    let req = post(
        &chat_request(json!({"stream": true})),
        &[("x-graphrt-user", "u")],
    );
    let res = router.clone().oneshot(req).await.expect("answers");
    let mut body = res.into_body();
    // Read the role chunk and one text chunk, then hang up.
    for _ in 0..2 {
        let frame = body.frame().await.expect("frame").expect("ok");
        assert!(frame.is_data());
    }
    drop(body);

    let events = meter.wait_for(2).await;
    match &events[1] {
        Event::Commit {
            outcome, usage: u, ..
        } => {
            assert_eq!(*outcome, "client_disconnected");
            assert_eq!(u.input, 30);
            assert!(u.output >= 1);
        }
        other => panic!("expected commit, got {other:?}"),
    }
    assert!(mock.was_cancelled(), "the provider stream was dropped");
}

#[tokio::test]
async fn client_hanging_up_before_the_first_token_still_commits_the_input() {
    use tower::ServiceExt;

    for _ in 0..20 {
        let meter = TestMeter::new();
        let (router, mock) = mock_router(meter.clone());
        // The provider took the request: it answers its first event, the client is already gone.
        mock.push(Script::Reply {
            pieces: vec!["abcdefgh".into(); 50],
            usage: usage(0, 0),
            finish: FinishReason::Stop,
        });
        let req = post(
            &chat_request(json!({"stream": true})),
            &[("x-graphrt-user", "u")],
        );
        let res = router.clone().oneshot(req).await.expect("answers");
        drop(res);

        let events = meter.wait_for(2).await;
        match &events[1] {
            Event::Commit {
                outcome,
                usage: u,
                estimated,
                ..
            } => {
                assert_eq!(*outcome, "client_disconnected");
                assert!(u.input > 0, "the input is charged at least as an estimate");
                assert!(*estimated);
            }
            other => panic!("a provider that has the input is paid, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn stream_that_ends_without_a_finish_is_truncated() {
    // An upstream that just stops (no stop reason) must not look like a clean answer.
    let meter = TestMeter::new();
    let (router, mock) = mock_router(meter.clone());
    mock.push(Script::EndWithoutFinish {
        pieces: vec!["cutoff".into()],
        usage: usage(5, 1),
    });
    let r = send(
        &router,
        post(
            &chat_request(json!({"stream": true})),
            &[("x-graphrt-user", "u")],
        ),
    )
    .await;
    assert!(r.body.contains("stream_truncated"), "{}", r.body);
    let events = meter.wait_for(2).await;
    assert_eq!(
        events[1],
        Event::Commit {
            outcome: "partial",
            usage: usage(5, 2),
            estimated: true
        }
    );
}

#[tokio::test]
async fn own_provider_key_skips_metering_and_reaches_the_provider() {
    let meter = TestMeter::new();
    let (router, mock) = mock_router(meter.clone());
    let r = send(
        &router,
        post(
            &chat_request(json!({})),
            &[("x-graphrt-provider-key", "sk-byok-123")],
        ),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(
        meter.events().is_empty(),
        "a request with the user's own key is not charged"
    );
    assert_eq!(mock.last_key().as_deref(), Some("sk-byok-123"));

    let r = send(
        &router,
        post(
            &chat_request(json!({"stream": true})),
            &[("x-graphrt-provider-key", "sk-byok-123")],
        ),
    )
    .await;
    assert_eq!(r.status, 200);
    assert!(meter.events().is_empty());
    assert!(!r.headers.contains_key("x-graphrt-balance"));
}

#[tokio::test]
async fn bad_own_key_is_a_401_not_a_502() {
    let (router, mock) = mock_router(Arc::new(NoopMeter));
    mock.push(Script::FailEarly(MockFailure::Auth));
    let r = send(
        &router,
        post(
            &chat_request(json!({})),
            &[("x-graphrt-provider-key", "sk-bad")],
        ),
    )
    .await;
    assert_eq!(r.status, 401);
    assert_eq!(r.json()["error"]["code"], "invalid_provider_key");
}

#[tokio::test]
async fn provider_without_usage_is_estimated_and_marked() {
    let meter = TestMeter::new();
    let (router, mock) = mock_router(meter.clone());
    mock.push(Script::Reply {
        pieces: vec!["12345678".into()],
        usage: Usage::default(),
        finish: FinishReason::Stop,
    });
    let r = send(
        &router,
        post(&chat_request(json!({})), &[("x-graphrt-user", "u")]),
    )
    .await;
    assert_eq!(r.status, 200);
    match &meter.events()[1] {
        Event::Commit {
            usage: u,
            estimated,
            ..
        } => {
            assert!(*estimated);
            assert_eq!(u.output, 2);
            assert!(u.input > 0);
        }
        other => panic!("expected commit, got {other:?}"),
    }
}

#[tokio::test]
async fn client_hanging_up_on_a_plain_request_still_settles() {
    use tower::ServiceExt;

    let meter = TestMeter::new();
    let (router, mock) = mock_router(meter.clone());
    mock.push(Script::Slow {
        pieces: vec!["late".into()],
        usage: usage(9, 2),
        gap: std::time::Duration::from_millis(120),
    });
    let req = post(&chat_request(json!({})), &[("x-graphrt-user", "u")]);
    // The client gives up long before the provider answers.
    let gave_up = tokio::time::timeout(
        std::time::Duration::from_millis(30),
        router.clone().oneshot(req),
    )
    .await;
    assert!(gave_up.is_err(), "the request was still running");

    let events = meter.wait_for(2).await;
    assert_eq!(
        events[1],
        Event::Commit {
            outcome: "ok",
            usage: usage(9, 2),
            estimated: false
        },
        "the hold is committed, not left to expire"
    );
}
