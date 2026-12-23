#![allow(clippy::expect_used, clippy::unwrap_used)]
//! `/v1/messages` writes metadata only: a prompt, an answer, an error message from Anthropic and
//! the caller's Anthropic key never reach the log, at TRACE. Own test binary on purpose: the
//! capturing subscriber is thread local.

mod common;

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::Request;
use common::fake::{Answer, sse, start_fake};
use common::*;
use graphrt_router::meter::NoopMeter;
use graphrt_router::provider::Registry;
use serde_json::json;

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
    type Writer = Capture;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

const PROMPT: &str = "PROMPT-CANARY-5be0";
const ANSWER: &str = "ANSWER-CANARY-91ac";
const ERROR: &str = "ERROR-CANARY-33f2";
const KEY: &str = "sk-ant-api03-KEY-CANARY-77d1";

#[tokio::test(flavor = "current_thread")]
async fn prompts_answers_errors_and_keys_never_reach_the_log() {
    let capture = Capture::default();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(capture.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let stream = sse(&[
        (
            "message_start",
            json!({"type": "message_start", "message": {"usage": {"input_tokens": 3, "output_tokens": 1}}}),
        ),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": ANSWER}}),
        ),
        (
            "message_delta",
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 4}}),
        ),
        ("message_stop", json!({"type": "message_stop"})),
    ]);
    let (url, fake) = start_fake(Answer::Sse(stream, 5)).await;
    let router = router_with(
        Registry::new(),
        Arc::new(NoopMeter),
        &config(&[("ANTHROPIC_BASE_URL", &url)]),
    );
    let body = json!({"model": "claude-haiku-5-5", "max_tokens": 100, "stream": true,
        "messages": [{"role": "user", "content": PROMPT}]});
    let req = |b: &serde_json::Value| {
        Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("authorization", format!("Bearer {TOKEN}"))
            .header("x-graphrt-provider-key", KEY)
            .header("content-type", "application/json")
            .body(Body::from(b.to_string()))
            .unwrap()
    };
    let res = send(&router, req(&body)).await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert!(res.body.contains(ANSWER));

    *fake.answer.lock().unwrap() = Answer::Status(
        400,
        json!({"type": "error", "error": {"type": "invalid_request_error", "message": ERROR}}),
        None,
    );
    let res = send(&router, req(&body)).await;
    assert_eq!(res.status, 400);
    assert!(res.body.contains(ERROR), "passed on to the caller");

    // The stream settles on its own task; give it a moment.
    for _ in 0..50 {
        tokio::task::yield_now().await;
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let log = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    assert!(log.contains("request done"), "{log}");
    for canary in [PROMPT, ANSWER, ERROR, KEY] {
        assert!(
            !log.contains(canary),
            "{canary} leaked into the log:\n{log}"
        );
    }
}
