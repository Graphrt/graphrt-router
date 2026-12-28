#![allow(clippy::expect_used, clippy::unwrap_used)]
//! Text posted to `/v1/estimate`, `/v1/savings/plan` and `/v1/savings/recommend` (prompts,
//! answers, tool arguments, node and model names) never reaches the router's log at debug level
//! and above: not on an answered request, and not on one refused with an error, even when the
//! error text sent back names part of the body. Own test binary on purpose: the capturing
//! subscriber is thread local (see `log_no_personal_data.rs`).

mod common;

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::Request;
use common::*;
use serde_json::{Value, json};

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

const PROMPT: &str = "PROMPT-CANARY-5e2a";
const ANSWER: &str = "ANSWER-CANARY-91bf";
const TOOL_ARG: &str = "TOOLARG-CANARY-07c3";
const NODE: &str = "NODE-CANARY-d4e8";
const MODEL: &str = "MODEL-CANARY-a6f0";
const REASON: &str = "REASON-CANARY-3b71";
const MARKERS: [&str; 6] = [PROMPT, ANSWER, TOOL_ARG, NODE, MODEL, REASON];

fn model_line(seq: u64, model: &str, answer: &str, usage: Option<(u64, u64)>) -> String {
    let mut deltas = vec![
        json!({"text": answer}),
        json!({"tool_call": {"index": 0, "id": "c1", "name": "orders_search",
                             "arguments": format!("{{\"q\":\"{TOOL_ARG}\"}}")}}),
    ];
    if let Some((p, c)) = usage {
        deltas.push(json!({"usage": {"prompt_tokens": p, "completion_tokens": c}}));
    }
    json!({
        "seq": seq, "kind": "model", "node": NODE, "target": "openai",
        "input": {"model": model, "max_tokens": 300,
                  "messages": [{"role": "user", "content": PROMPT}]},
        "output": {"deltas": deltas}
    })
    .to_string()
}

fn recording(lines: &[String]) -> String {
    std::iter::once(r#"{"graphrt_recording":1}"#.to_owned())
        .chain(lines.iter().cloned())
        .collect::<Vec<_>>()
        .join("\n")
}

fn call(path: &str, body: &str, token: bool) -> Request<Body> {
    let mut req = Request::builder()
        .method("POST")
        .uri(path)
        .header("content-type", "application/json");
    if token {
        req = req.header("authorization", format!("Bearer {TOKEN}"));
    }
    req.body(Body::from(body.to_owned())).expect("request")
}

#[tokio::test(flavor = "current_thread")]
async fn text_posted_to_estimate_and_savings_never_reaches_the_log() {
    let capture = Capture::default();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(capture.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let rig = routed(TestMeter::new(), &routing_json(1), None);
    let original = recording(&[
        model_line(1, "mock-pro", ANSWER, Some((900, 30))),
        model_line(2, "mock-pro", ANSWER, None),
    ]);
    let candidate = recording(&[
        model_line(1, "mock-pro", ANSWER, Some((900, 30))),
        model_line(2, "mock-pro", ANSWER, None),
        model_line(
            3,
            "mock-lite",
            &format!("{ANSWER} other words"),
            Some((900, 25)),
        ),
        model_line(4, "mock-lite", &format!("{ANSWER} other words"), None),
    ]);
    let candidates = json!([{"model": "mock-lite", "recording": candidate}]);
    let unpriced = recording(&[model_line(1, MODEL, ANSWER, Some((900, 30)))]);
    let broken = format!("{{\"graphrt_recording\":1}}\nnot json {PROMPT}");

    // (path, body, with a token, expected status)
    let cases: Vec<(&str, String, bool, u16)> =
        vec![
        // Answered.
        ("/v1/estimate", json!({"recording": original}).to_string(), true, 200),
        (
            "/v1/estimate",
            json!({"calls": [{"node": NODE, "model": "mock-pro", "prompt_chars": 10}]}).to_string(),
            true,
            200,
        ),
        ("/v1/savings/plan", json!({"recording": original}).to_string(), true, 200),
        (
            "/v1/savings/recommend",
            json!({"original": original, "candidates": candidates, "judge": {}}).to_string(),
            true,
            200,
        ),
        (
            "/v1/savings/recommend",
            json!({"original": original, "candidates": candidates,
                   "judgements": [{"id": "x", "same": true, "reason": REASON}]})
            .to_string(),
            true,
            200,
        ),
        // Refused: the error text names the model, the log must not.
        ("/v1/estimate", json!({"recording": unpriced}).to_string(), true, 422),
        (
            "/v1/estimate",
            json!({"calls": [{"model": MODEL, "input_tokens": 1}]}).to_string(),
            true,
            422,
        ),
        (
            "/v1/savings/plan",
            json!({"recording": original, "models": [MODEL]}).to_string(),
            true,
            400,
        ),
        (
            "/v1/savings/recommend",
            json!({"original": original, "candidates": [{"model": MODEL, "recording": candidate}]})
                .to_string(),
            true,
            422,
        ),
        // Refused: a line that is not JSON, in each route.
        ("/v1/estimate", json!({"recording": broken}).to_string(), true, 400),
        ("/v1/savings/plan", json!({"recording": broken}).to_string(), true, 400),
        (
            "/v1/savings/recommend",
            json!({"original": broken, "candidates": candidates}).to_string(),
            true,
            400,
        ),
        // Refused before the handler: a JSON error (its text would quote the input).
        (
            "/v1/estimate",
            json!({"recording": original, PROMPT: ANSWER}).to_string(),
            true,
            400,
        ),
        (
            "/v1/savings/plan",
            json!({"recording": original, "max_test_cost_idr": PROMPT}).to_string(),
            true,
            400,
        ),
        (
            "/v1/savings/recommend",
            format!("{{\"original\": \"{PROMPT}"),
            true,
            400,
        ),
        // Refused by the guard: no token.
        ("/v1/savings/plan", json!({"recording": original}).to_string(), false, 401),
    ];
    for (path, body, token, status) in &cases {
        let res = send(&rig.router, call(path, body, *token)).await;
        assert_eq!(res.status.as_u16(), *status, "{path} {}", res.body);
    }

    // The capture is live on this thread: a debug line of the test itself is in it.
    tracing::debug!(probe = "capture-works", "test probe");
    let logs = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    assert!(logs.contains("capture-works"), "{logs}");
    for marker in MARKERS {
        assert!(!logs.contains(marker), "the log holds {marker:?}:\n{logs}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn the_error_text_names_only_the_model_and_never_the_prompt_or_answer() {
    // Not the log: what the caller gets back. A refused request may name the model it sent
    // (`model_not_priced`, `models names ...`), but never its prompts, answers or tool arguments.
    let rig = routed(TestMeter::new(), &routing_json(1), None);
    let unpriced = recording(&[model_line(1, MODEL, ANSWER, Some((900, 30)))]);
    let res = send(
        &rig.router,
        call(
            "/v1/estimate",
            &json!({"recording": unpriced}).to_string(),
            true,
        ),
    )
    .await;
    assert_eq!(res.status.as_u16(), 422);
    let v: Value = res.json();
    assert_eq!(v["error"]["code"], "model_not_priced");
    assert!(res.body.contains(MODEL));
    for marker in [PROMPT, ANSWER, TOOL_ARG, NODE] {
        assert!(!res.body.contains(marker), "{marker} in {}", res.body);
    }
}
