#![allow(clippy::expect_used, clippy::unwrap_used)]
//! A provider that did not answer leaves one log line with the cause, how long the call
//! lasted and how big the input was, and never the prompt. Own test binary on purpose: the
//! capturing subscriber is thread local and tracing caches which callsites are on.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use graphrt_router::provider::fallback::{Candidate, FallbackSettings, chat};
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

#[tokio::test(flavor = "current_thread")]
async fn a_provider_that_did_not_answer_leaves_a_line_with_the_cause_and_no_prompt() {
    let capture = Capture::default();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_max_level(tracing::Level::WARN)
        .with_writer(capture.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let a = MockProvider::with_identity("a", "a-");
    let b = MockProvider::with_identity("b", "b-");
    a.set_down(Some(MockFailure::Timeout));
    let chain_with = |creds: Option<Credentials>| {
        vec![
            Candidate {
                model: "a-main".into(),
                provider: Arc::new(a.clone()),
                creds,
            },
            Candidate {
                model: "b-backup".into(),
                provider: Arc::new(b.clone()),
                creds: None,
            },
        ]
    };
    let chain = chain_with(None);
    let request = NormalizedRequest {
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
    };
    let settings = FallbackSettings {
        retry_delay: Duration::ZERO,
        first_token_timeout: Duration::from_secs(30),
        attempt_timeout: Duration::from_secs(120),
    };
    chat(&chain, &request, &Credentials::default(), None, &settings)
        .await
        .expect("b answered");

    let out = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    let line: serde_json::Value =
        serde_json::from_str(out.lines().next().expect("a line")).unwrap();
    let f = &line["fields"];
    assert_eq!(f["message"], "provider did not answer");
    assert_eq!(f["provider"], "a");
    assert_eq!(f["model"], "a-main");
    assert_eq!(f["reason"], "unavailable");
    assert_eq!(f["detail"], "timeout");
    assert_eq!(f["first_token_timeout_secs"], 30);
    assert!(f["elapsed_ms"].is_u64() && f["input_tokens"].is_u64());
    assert_eq!(f["byok"], false, "the router's own key");
    assert!(!out.contains("a-secret-prompt-text"));

    // The caller's own key, sent with the call or stored in the console (the candidate's own
    // credentials): the failed attempt says so.
    let own = Credentials {
        api_key: Some("sk-CALLERS-OWN-KEY".into()),
        ..Credentials::default()
    };
    for (chain, creds) in [
        (chain_with(None), own),
        (
            chain_with(Some(Credentials {
                api_key: Some("sk-STORED-KEY".into()),
                ..Credentials::default()
            })),
            Credentials::default(),
        ),
    ] {
        capture.0.lock().unwrap().clear();
        chat(&chain, &request, &creds, None, &settings)
            .await
            .expect("b answered");
        let out = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
        let line: serde_json::Value =
            serde_json::from_str(out.lines().next().expect("a line")).unwrap();
        assert_eq!(line["fields"]["message"], "provider did not answer");
        assert_eq!(line["fields"]["byok"], true, "{out}");
        assert!(!out.contains("CALLERS-OWN-KEY") && !out.contains("STORED-KEY"));
    }
}
