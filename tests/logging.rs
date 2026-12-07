#![allow(clippy::expect_used, clippy::unwrap_used)]
//! Own test binary on purpose: the capturing subscriber is thread local, and other tests
//! running on other threads can race the callsite interest cache.

mod common;

use std::sync::{Arc, Mutex};

use axum::body::Body;
use common::fake::*;
use common::*;
use serde_json::json;

// --- logs never carry prompts ---------------------------------------------------------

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

const PROMPT: &str = "PROMPT-CANARY-8f3a";
const ANSWER: &str = "ANSWER-CANARY-51bc";
const BYOK: &str = "sk-KEY-CANARY-77de";
const UPSTREAM_ERROR: &str = "ERROR-CANARY-9a0c";

// Runs on one thread, so the thread local subscriber also sees the spawned stream tasks.
#[tokio::test(flavor = "current_thread")]
async fn logs_hold_metadata_and_never_prompt_answer_or_keys() {
    let capture = Capture::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(capture.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let reply = json!({
        "id": "msg_01", "model": "claude-haiku-5-5", "stop_reason": "end_turn",
        "content": [{"type": "text", "text": ANSWER}],
        "usage": {"input_tokens": 8, "output_tokens": 3}
    });
    let (url, fake) = start_fake(Answer::Json(reply)).await;
    let router = router_for(&url, Some("sk-configured"));
    let body = claude(json!({"messages": [{"role": "user", "content": PROMPT}]}));

    // Plain answer, own key, upstream error, and a stream.
    let ok = send(&router, post(&body, &[("x-graphrt-provider-key", BYOK)])).await;
    assert_eq!(ok.status, 200);
    assert!(ok.body.contains(ANSWER), "the client does get the answer");

    *fake.answer.lock().unwrap() = Answer::Status(
        400,
        json!({"error": {"type": "invalid_request_error", "message": UPSTREAM_ERROR}}),
        None,
    );
    let rejected = send(&router, post(&body, &[])).await;
    assert_eq!(rejected.status, 400);

    let events = vec![
        (
            "message_start",
            json!({"type": "message_start", "message": {"usage": {"input_tokens": 8, "output_tokens": 1}}}),
        ),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "delta": {"type": "text_delta", "text": ANSWER}}),
        ),
        (
            "message_delta",
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 3}}),
        ),
    ];
    *fake.answer.lock().unwrap() = Answer::Sse(sse(&events), 9);
    let streamed = send(
        &router,
        post(
            &claude(json!({"stream": true, "messages": [{"role": "user", "content": PROMPT}]})),
            &[],
        ),
    )
    .await;
    assert!(streamed.body.contains(ANSWER));
    // Let the stream task write its log line.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    // A malformed body must not be echoed either.
    let garbled = axum::http::Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("authorization", format!("Bearer {TOKEN}"))
        .header("content-type", "application/json")
        .body(Body::from(format!("{{\"model\": \"{PROMPT}\", ")))
        .unwrap();
    let r = send(&router, garbled).await;
    assert_eq!(r.status, 400);
    assert!(!r.body.contains(PROMPT));

    let logs = String::from_utf8_lossy(&capture.0.lock().unwrap()).into_owned();
    assert!(
        logs.contains("request done"),
        "metadata line is logged: {logs}"
    );
    assert!(logs.contains("input_tokens=8"), "{logs}");
    for secret in [PROMPT, ANSWER, BYOK, UPSTREAM_ERROR, "sk-configured", TOKEN] {
        assert!(!logs.contains(secret), "log leaked {secret}:\n{logs}");
    }
}
