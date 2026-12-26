#![allow(clippy::expect_used, clippy::unwrap_used)]
//! The log says when a slow model starts to be left alone for a conversation, when a call goes
//! to the backup because of it, and when the model is tried again. Own test binary on purpose:
//! the capturing subscriber is thread local and tracing caches which callsites are on.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use graphrt_router::provider::breaker::{BreakerSettings, Health};
use graphrt_router::provider::fallback::{Candidate, FallbackSettings, chat_in};
use graphrt_router::provider::mock::{MockFailure, MockProvider};
use graphrt_router::provider::{Credentials, NormMessage, NormalizedRequest, Role};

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

fn request() -> NormalizedRequest {
    NormalizedRequest {
        model: "a-main".into(),
        system: None,
        messages: vec![NormMessage::text(Role::User, "a-secret-prompt-text")],
        max_tokens: 10,
        temperature: None,
        top_p: None,
        stop: Vec::new(),
        tools: Vec::new(),
        tool_choice: None,
        parallel_tool_calls: None,
        seed: None,
        reasoning_effort: None,
        response_format: None,
        cache: Default::default(),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn the_log_says_when_a_model_is_left_alone_and_when_it_is_tried_again() {
    let capture = Capture::default();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_max_level(tracing::Level::INFO)
        .with_writer(capture.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let a = MockProvider::with_identity("a", "a-");
    let b = MockProvider::with_identity("b", "b-");
    a.set_down(Some(MockFailure::Timeout));
    let chain = vec![
        Candidate {
            model: "a-main".into(),
            provider: Arc::new(a.clone()),
            creds: None,
        },
        Candidate {
            model: "b-backup".into(),
            provider: Arc::new(b),
            creds: None,
        },
    ];
    let health = Health::new(BreakerSettings::default());
    health.set_skip_for(Duration::from_millis(300));
    let settings = FallbackSettings {
        retry_delay: Duration::ZERO,
        first_token_timeout: Duration::from_secs(30),
        attempt_timeout: Duration::from_secs(120),
    };
    let go = || async {
        chat_in(
            &chain,
            &request(),
            &Credentials::default(),
            Some(&health),
            Some("conversation-1"),
            Some("req_trace_1"),
            &settings,
        )
        .await
        .expect("b answered")
    };
    go().await;
    go().await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    a.set_down(None);
    go().await;

    let out = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    let lines: Vec<serde_json::Value> = out
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let messages: Vec<&str> = lines
        .iter()
        .filter_map(|l| l["fields"]["message"].as_str())
        .collect();
    let started = messages
        .iter()
        .position(|m| m.starts_with("model will be left alone"))
        .expect("says it starts");
    let skipped = messages
        .iter()
        .position(|m| m.starts_with("model left alone for this conversation"))
        .expect("says a call went to the backup");
    let again = messages
        .iter()
        .position(|m| m.starts_with("model tried again"))
        .expect("says it is tried again");
    assert!(started < skipped && skipped < again, "{messages:?}");
    let f = &lines[started]["fields"];
    assert_eq!(f["model"], "a-main");
    // Each line about an attempt names the request, so it can be followed in HQ.
    for i in [started, skipped, again] {
        assert_eq!(
            lines[i]["fields"]["request_id"], "req_trace_1",
            "{:?}",
            lines[i]
        );
    }
    let failed = lines
        .iter()
        .find(|l| l["fields"]["message"] == "provider did not answer")
        .expect("the timeout is said");
    assert_eq!(failed["fields"]["request_id"], "req_trace_1");
    assert_eq!(f["skip_secs"], 0, "300 ms rounds down to 0 s");
    assert!(lines[skipped]["fields"]["remaining_secs"].is_u64());
    assert!(!out.contains("a-secret-prompt-text"));
    assert!(
        !out.contains("conversation-1"),
        "the conversation id is not logged"
    );
}
