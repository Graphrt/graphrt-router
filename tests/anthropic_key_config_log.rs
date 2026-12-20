#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
//! A platform key in the wrong Anthropic workspace fails: the log says which key (by its id) and
//! why (`key_config`), never the key's value. Own test binary on purpose: the capturing
//! subscriber is thread local. A fake of Anthropic's API; no paid call anywhere.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use common::*;
use graphrt_router::platform_keys::KeySet;
use graphrt_router::provider::Registry;
use graphrt_router::provider::anthropic::AnthropicProvider;
use graphrt_router::provider::breaker::BreakerSettings;
use graphrt_router::provider::fallback::FallbackSettings;
use serde_json::{Value, json};

const KEY_ID: &str = "6b1d2e4f-0a9c-4e7b-8d3f-2c5a7e9b1f40";
const KEY_VALUE: &str = "sk-ant-SECRET-bad-7d02c3";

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

async fn wrong_workspace() -> impl IntoResponse {
    (
        StatusCode::BAD_REQUEST,
        axum::Json(json!({
            "type": "error",
            "error": {
                "type": "invalid_request_error",
                "message": "Workspace wrkspc_gone not found or the API key does not belong to it",
            },
        })),
    )
}

#[tokio::test(flavor = "current_thread")]
async fn the_failure_is_logged_with_the_key_id_and_reason_never_its_value() {
    let capture = Capture::default();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(capture.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let app = Router::new().route("/v1/messages", axum::routing::post(wrong_workspace));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let provider = AnthropicProvider::new(&url, None).unwrap();
    let state = graphrt_router::app::AppState::new(
        Registry::new().with(Arc::new(provider)),
        TestMeter::new(),
        &config(&[]),
    )
    .with_resilience(
        BreakerSettings {
            failure_threshold: 2,
            window: Duration::from_secs(60),
            open_for: Duration::from_secs(60),
        },
        FallbackSettings {
            retry_delay: Duration::from_millis(1),
            first_token_timeout: Duration::from_millis(500),
            attempt_timeout: Duration::from_millis(1000),
        },
    );
    // Only the bad key: nothing else is left, so the "provider did not answer" line is written.
    let set = KeySet::from_json(&json!({
        "revision": "rev1",
        "keys": [{
            "id": KEY_ID, "provider": "anthropic", "label": "anthropic-bad", "weight": 1,
            "api_key": KEY_VALUE, "workspace_id": "wrkspc_gone",
        }],
    }))
    .unwrap();
    state.health().keys().install(set);
    let router = graphrt_router::app::app(state);

    let res = send(
        &router,
        post(
            &chat_request(json!({"model": "claude-haiku-5-5"})),
            &[("x-graphrt-user", "alice")],
        ),
    )
    .await;
    assert_eq!(res.status, 502, "{}", res.body);
    assert_eq!(res.json()["error"]["code"], "provider_unavailable");
    assert!(
        !res.body.contains("Workspace"),
        "the provider's text stays here"
    );

    let log = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    assert!(!log.contains("SECRET"), "no key value in the log: {log}");
    let lines: Vec<Value> = log
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let line = |message: &str| {
        lines
            .iter()
            .find(|l| l["fields"]["message"] == message)
            .unwrap_or_else(|| panic!("a line {message:?}: {log}"))
            .clone()
    };
    let paused = line("platform key paused, another key of the provider is used");
    assert_eq!(paused["fields"]["key_id"], KEY_ID);
    assert_eq!(paused["fields"]["reason"], "key_config");
    let failed = line("provider did not answer");
    assert_eq!(failed["fields"]["platform_key_id"], KEY_ID);
    assert_eq!(failed["fields"]["reason"], "unavailable");
    assert_eq!(failed["fields"]["detail"], "key_config");
}
