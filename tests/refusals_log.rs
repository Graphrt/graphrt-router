#![allow(clippy::expect_used, clippy::unwrap_used)]
//! RTR-01: a thousand requests turned away at the door in one minute leave one summary line,
//! with a count per cause, and no request line, address or token. A minute with no refusal
//! writes nothing. Own test binary on purpose: the capturing subscriber is thread local.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::Request;
use common::*;
use graphrt_router::app::{AppState, app};
use graphrt_router::provider::Registry;
use graphrt_router::provider::mock::MockProvider;
use serde_json::Value;
use tower::ServiceExt;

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

const BAD_TOKEN: &str = "TOKEN-CANARY-bad-1234";
const IP: &str = "203.0.113.9";

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_thousand_refusals_in_a_minute_are_one_line() {
    let capture = Capture::default();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(capture.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let state = AppState::new(
        Registry::new().with(Arc::new(MockProvider::new())),
        Arc::new(graphrt_router::meter::NoopMeter),
        &config(&[
            ("ROUTER_CLIENT_IP_HEADER", "cf-connecting-ip"),
            // The address limit stays out of the way: every refusal is the token's.
            ("ROUTER_IP_RATE_PER_MIN", "0"),
        ]),
    );
    let summary = graphrt_router::start_refusal_summary(&state);
    let router = app(state);

    for _ in 0..1000 {
        let req = Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("authorization", format!("Bearer {BAD_TOKEN}"))
            .header("cf-connecting-ip", IP)
            .header("content-type", "application/json")
            .body(Body::from(chat_request(serde_json::json!({})).to_string()))
            .unwrap();
        let res = router.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), 401);
    }
    // Nothing yet: the summary is written once the minute is over.
    let before = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    assert!(!before.contains("requests refused"), "{before}");

    // Paused time moves on to the next timer: the summary task's tick, then this sleep.
    tokio::time::sleep(Duration::from_secs(61)).await;
    // A quiet minute after it writes nothing more.
    tokio::time::sleep(Duration::from_secs(60)).await;
    summary.abort();

    let out = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    let lines: Vec<Value> = out
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .collect();
    let summaries: Vec<&Value> = lines
        .iter()
        .filter(|l| l["fields"]["message"] == "requests refused before a request line")
        .collect();
    assert_eq!(summaries.len(), 1, "{out}");
    let f = &summaries[0]["fields"];
    assert_eq!(f["total"], 1000);
    assert_eq!(f["counts"], "invalid_token:1000");
    assert_eq!(f["window_secs"], 60);
    assert!(f.get("owners").is_none(), "the switch is off");
    assert!(
        !lines
            .iter()
            .any(|l| l["fields"]["message"] == "request done"),
        "a refusal at the door has no request line"
    );
    assert_eq!(lines.len(), 1, "one line for a thousand refusals: {out}");
    assert!(!out.contains(BAD_TOKEN) && !out.contains(IP), "{out}");
}
