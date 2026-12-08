#![allow(clippy::expect_used, clippy::unwrap_used)]
//! Own test binary on purpose, like `logging.rs`: the capturing subscriber is thread local.
//! Routing must log why it chose what it chose, and still never log prompt text.

mod common;

use std::sync::{Arc, Mutex};

use common::jev_fake::{FakeJev, JevMode};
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

const PROMPT: &str = "PROMPT-CANARY-31aa";
const SYSTEM: &str = "SYSTEM-CANARY-77cc";

#[tokio::test(flavor = "current_thread")]
async fn a_scorer_failure_is_logged_by_cause_and_the_prompt_is_not() {
    let capture = Capture::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(capture.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let jev = FakeJev::start(JevMode::Status(429)).await;
    let rig = routed(
        TestMeter::new(),
        &routing_json(1),
        Some(jev_scorer(&jev.url, 500, 2_000)),
    );
    let body = auto_request(json!({"messages": [
        {"role": "system", "content": SYSTEM},
        {"role": "user", "content": PROMPT},
    ]}));
    let res = send(
        &rig.router,
        post(
            &body,
            &[("x-graphrt-user", "alice"), ("x-graphrt-task", "extract")],
        ),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.body);

    jev.set(JevMode::Answer {
        weights: [0.0, 0.0, 1.0],
        confidence: 0.9,
    });
    let res = send(
        &rig.router,
        post(
            &body,
            &[("x-graphrt-user", "alice"), ("x-graphrt-task", "extract")],
        ),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.body);

    let logs = String::from_utf8_lossy(&capture.0.lock().unwrap()).into_owned();
    assert!(logs.contains("hosted scorer failed"), "{logs}");
    assert!(logs.contains("reason=\"rate_limited\""), "{logs}");
    assert!(logs.contains("route_fallback=\"rate_limited\""), "{logs}");
    assert!(logs.contains("tier=\"lite\""), "{logs}");
    assert!(logs.contains("tier=\"pro\""), "{logs}");
    assert!(logs.contains("scored_by=\"jev\""), "{logs}");
    assert!(logs.contains("scorer_input_tokens=120"), "{logs}");
    // What Jev cost us is recorded as ours (120 tokens at $0.042 per million is 6 micro USD,
    // rounded up), once, for the one request Jev answered.
    assert_eq!(
        logs.matches("event=\"helper_cost_absorbed\"").count(),
        1,
        "{logs}"
    );
    assert!(logs.contains("input_tokens=120"), "{logs}");
    assert!(logs.contains("cost_usd_micro=6"), "{logs}");
    // The raw score of the scorer is logged as numbers: one per tier and the confidence.
    assert!(logs.contains("weight_pro=1.0"), "{logs}");
    assert!(logs.contains("weight_lite=0.0"), "{logs}");
    assert!(logs.contains("score_confidence=0.9"), "{logs}");
    for secret in [PROMPT, SYSTEM, common::jev_fake::JEV_KEY, TOKEN] {
        assert!(!logs.contains(secret), "log leaked {secret}:\n{logs}");
    }
}
