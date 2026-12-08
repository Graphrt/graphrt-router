#![allow(clippy::expect_used, clippy::unwrap_used)]
//! A commit billing never takes leaves one `commit_failed` log line with what is needed to
//! charge it by hand. Own test binary on purpose: the capturing subscriber is thread local.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::billing_fake::{FakeBilling, HoldStatus, SERVICE_TOKEN};
use common::*;
use graphrt_router::meter::{BillingMeter, BillingSettings};
use graphrt_router::provider::mock::{MockProvider, Script};
use graphrt_router::provider::{FinishReason, Registry, Usage};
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

#[tokio::test(flavor = "current_thread")]
async fn a_lost_commit_logs_commit_failed_with_the_numbers_to_charge() {
    let capture = Capture::default();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_max_level(tracing::Level::INFO)
        .with_writer(capture.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let billing = FakeBilling::start().await;
    billing.set_balance("user", "alice", 100_000_000);
    billing.fail("commit", 100, 503, false);
    let mut settings = BillingSettings::new(&billing.url, SERVICE_TOKEN);
    settings.retry_delay = Duration::from_millis(1);
    let meter = BillingMeter::new(settings).expect("client builds");
    let mock = MockProvider::new();
    mock.push(Script::Reply {
        pieces: vec!["hello".into()],
        usage: Usage {
            input: 10,
            output: 5,
            ..Usage::default()
        },
        finish: FinishReason::Stop,
    });
    let router = router_with(
        Registry::new().with(Arc::new(mock.clone())),
        Arc::new(meter),
        &config(&[("ROUTER_COMMIT_RETRY_DELAYS_MS", "5,5")]),
    );
    let res = send(
        &router,
        post(
            &chat_request(json!({"max_tokens": 100})),
            &[("x-graphrt-user", "alice")],
        ),
    )
    .await;
    assert_eq!(res.status, 200);

    for _ in 0..300 {
        if billing.holds()[0].status == HoldStatus::Released {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(billing.holds()[0].status, HoldStatus::Released);

    let text = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    let line: Value = text
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|v| v["fields"]["event"] == "commit_failed")
        .expect("a commit_failed line in the log");
    let f = &line["fields"];
    assert_eq!(line["level"], "ERROR");
    assert_eq!(f["owner"], "alice");
    assert_eq!(f["input_tokens"], 10);
    assert_eq!(f["output_tokens"], 5);
    assert_eq!(f["outcome"], "ok");
    assert_eq!(f["tries"], 3);
    assert!(f["request_id"].as_str().is_some_and(|r| !r.is_empty()));
    assert!(f["provider"].as_str().is_some());
    assert!(f["model"].as_str().is_some());
}
