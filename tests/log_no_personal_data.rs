#![allow(clippy::expect_used, clippy::unwrap_used)]
//! F16: a caller that sends an email as its user id (and as its run id), a client address and a
//! prompt leaves none of the three in the log, on the normal line (with the RTR-01 fields) and on
//! the `commit_failed` line. Own test
//! binary on purpose: the capturing subscriber is thread local.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::billing_fake::{FakeBilling, HoldStatus, SERVICE_TOKEN};
use common::*;
use graphrt_router::meter::{BillingMeter, BillingSettings};
use graphrt_router::provider::mock::{MockProvider, Script};
use graphrt_router::provider::{FinishReason, Registry, Usage};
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

const EMAIL: &str = "orang.privat@kantor-canary.co.id";
const IP: &str = "203.0.113.77";
const PROMPT: &str = "PROMPT-CANARY-c41d";

#[tokio::test(flavor = "current_thread")]
async fn email_ip_and_prompt_never_reach_the_log() {
    let capture = Capture::default();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(capture.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let billing = FakeBilling::start().await;
    billing.set_balance("user", EMAIL, 100_000_000);
    // The commit never goes through, so the `commit_failed` line is written too.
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
        &config(&[
            ("ROUTER_COMMIT_RETRY_DELAYS_MS", "5,5"),
            ("ROUTER_CLIENT_IP_HEADER", "cf-connecting-ip"),
        ]),
    );
    let res = send(
        &router,
        post(
            &chat_request(json!({
                "max_tokens": 100,
                "messages": [{"role": "user", "content": PROMPT}]
            })),
            &[
                ("x-graphrt-user", EMAIL),
                // A service picks its run ids: an email there is redacted like an owner (RTR-01).
                ("x-graphrt-run-id", EMAIL),
                ("cf-connecting-ip", IP),
                ("x-forwarded-for", IP),
            ],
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

    let logs = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    assert!(logs.contains("request done"), "{logs}");
    assert!(logs.contains("commit_failed"), "{logs}");
    // The owner is still marked, only the address is gone.
    assert!(logs.contains("[email-redacted]"), "{logs}");
    let line: serde_json::Value = logs
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|l| l["fields"]["message"] == "request done")
        .expect("the request line");
    assert_eq!(line["fields"]["run_id"], "[email-redacted]");
    assert_eq!(line["fields"]["source"], "studio");
    assert_eq!(line["fields"]["paid_with"], "credit");
    for secret in [EMAIL, "kantor-canary", "orang.privat", IP, PROMPT] {
        assert!(!logs.contains(secret), "the log holds {secret:?}:\n{logs}");
    }
}
