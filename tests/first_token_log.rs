#![allow(clippy::expect_used, clippy::unwrap_used)]
//! The request log line of a stream says how long the first token took, and when the model
//! began to reason if it did. Own test binary: the capturing subscriber is thread local.

mod common;

use std::sync::{Arc, Mutex};

use common::fake::*;
use common::*;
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

fn text_events(reasoned: bool) -> Vec<(&'static str, serde_json::Value)> {
    let mut events = vec![(
        "message_start",
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 8, "output_tokens": 1}}}),
    )];
    if reasoned {
        // What Opus 5.5 and Sonnet 5.5 send before the answer: a thinking block with no text
        // (the reasoning is left out by default), closed by its signature.
        events.extend([
            ("ping", json!({"type": "ping"})),
            (
                "content_block_start",
                json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
            ),
            (
                "content_block_delta",
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "c2ln"}}),
            ),
            (
                "content_block_stop",
                json!({"type": "content_block_stop", "index": 0}),
            ),
        ]);
    }
    events.extend([
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": "four"}}),
        ),
        (
            "message_delta",
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 3}}),
        ),
    ]);
    events
}

/// The `request done` lines, oldest first.
fn done_lines(capture: &Capture) -> Vec<String> {
    String::from_utf8_lossy(&capture.0.lock().unwrap())
        .lines()
        .filter(|l| l.contains("request done"))
        .map(str::to_owned)
        .collect()
}

fn number(line: &str, field: &str) -> Option<u64> {
    let at = line.find(&format!(" {field}="))?;
    line[at + field.len() + 2..]
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

// Runs on one thread, so the thread local subscriber also sees the spawned stream tasks.
#[tokio::test(flavor = "current_thread")]
async fn the_request_line_of_a_stream_has_its_first_token_time() {
    let capture = Capture::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_ansi(false)
        .with_writer(capture.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let (url, fake) = start_fake(Answer::Sse(sse(&text_events(true)), 9)).await;
    let router = router_for(&url, Some("sk-configured"));
    let stream = claude(
        json!({"stream": true, "reasoning_effort": "low", "messages": [{"role": "user", "content": "2+2"}]}),
    );

    // 1. A stream whose model reasoned first.
    let reasoned = send(&router, post(&stream, &[])).await;
    assert!(reasoned.body.contains("four"), "{}", reasoned.body);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    // 2. A stream that answered at once.
    *fake.answer.lock().unwrap() = Answer::Sse(sse(&text_events(false)), 9);
    let direct = send(&router, post(&stream, &[])).await;
    assert!(direct.body.contains("four"), "{}", direct.body);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    // 3. A normal call: there is no first token to time.
    *fake.answer.lock().unwrap() = Answer::Json(json!({
        "id": "msg_01", "model": "claude-haiku-5-5", "stop_reason": "end_turn",
        "content": [{"type": "text", "text": "four"}],
        "usage": {"input_tokens": 8, "output_tokens": 3}
    }));
    let plain = claude(json!({"messages": [{"role": "user", "content": "2+2"}]}));
    assert_eq!(send(&router, post(&plain, &[])).await.status, 200);

    let lines = done_lines(&capture);
    assert_eq!(lines.len(), 3, "{lines:#?}");

    let first = number(&lines[0], "first_token_ms").expect("a stream logs first_token_ms");
    let began = number(&lines[0], "thinking_started_ms").expect("it reasoned, so it is logged");
    let waited = number(&lines[0], "request_first_token_ms").expect("what the caller waited");
    assert!(began <= first, "{}", lines[0]);
    // What the caller asked of the reasoning is on the line too, and only when it asked.
    assert!(
        lines[0].contains("reasoning_effort=\"low\""),
        "{}",
        lines[0]
    );
    assert!(!lines[2].contains("reasoning_effort"), "{}", lines[2]);
    assert!(first <= waited, "{}", lines[0]);
    assert!(
        waited <= number(&lines[0], "latency_ms").unwrap(),
        "{}",
        lines[0]
    );

    assert!(
        number(&lines[1], "first_token_ms").is_some(),
        "{}",
        lines[1]
    );
    assert!(
        number(&lines[1], "request_first_token_ms").is_some(),
        "{}",
        lines[1]
    );
    assert!(!lines[1].contains("thinking_started_ms"), "{}", lines[1]);

    for field in [
        "first_token_ms",
        "thinking_started_ms",
        "request_first_token_ms",
    ] {
        assert!(!lines[2].contains(field), "{}", lines[2]);
    }
}
