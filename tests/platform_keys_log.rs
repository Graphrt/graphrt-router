#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
//! The value of a platform key never reaches the log: not when the list is read, not when a key
//! is paused, not on the request line, which names the key by its id. Own test binary on purpose:
//! the capturing subscriber is thread local.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use common::*;
use graphrt_router::platform_keys::{self, BillingKeys};
use graphrt_router::provider::Registry;
use graphrt_router::provider::mock::{MockFailure, MockProvider};
use serde_json::json;

const SECRET_A: &str = "sk-LOG-CANARY-a-77e1d0";
const SECRET_B: &str = "sk-LOG-CANARY-b-0c9a42";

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
async fn a_key_value_never_reaches_the_log() {
    let capture = Capture::default();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(capture.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let keys = json!({
        "revision": "rev-log",
        "keys": [
            {"id": "ka", "provider": "alpha", "label": "alpha-a", "weight": 1, "api_key": SECRET_A},
            {"id": "kb", "provider": "alpha", "label": "alpha-b", "weight": 1, "api_key": SECRET_B},
            // Left out (bad weight): said in the log by its id only.
            {"id": "kc", "provider": "alpha", "label": "alpha-c", "weight": 0, "api_key": SECRET_B},
        ],
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let billing = Router::new().route(
        "/v1/service/platform-keys",
        axum::routing::get(move || {
            let keys = keys.clone();
            async move { axum::Json(keys) }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, billing).await.unwrap() });

    let alpha = MockProvider::with_identity("alpha", "alpha-");
    let state = graphrt_router::app::AppState::new(
        Registry::new().with(Arc::new(alpha.clone())),
        TestMeter::new(),
        &config(&[]),
    );
    let client = BillingKeys::new(&url, "router-token", Duration::from_secs(2)).unwrap();
    platform_keys::refresh(state.health().keys(), &client).await;
    let router = graphrt_router::app::app(state);

    // One key refused, so a pause is logged too; the request is served by the other one.
    alpha.fail_key(SECRET_A, Some(MockFailure::Auth));
    for _ in 0..4 {
        let res = send(
            &router,
            post(
                &chat_request(json!({"model": "alpha-lite"})),
                &[("x-graphrt-user", "alice")],
            ),
        )
        .await;
        assert_eq!(res.status, 200, "{}", res.body);
    }

    // Now the other key is refused too: the environment key answers, and the log says so.
    alpha.fail_key(SECRET_B, Some(MockFailure::Auth));
    let res = send(
        &router,
        post(
            &chat_request(json!({"model": "alpha-lite"})),
            &[("x-graphrt-user", "alice")],
        ),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(alpha.last_key(), None, "the environment key");

    let log = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    let env_line = log
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|l| {
            l["fields"]["message"]
                == "no platform key of the provider can serve, its environment key is used"
        })
        .unwrap_or_else(|| panic!("the switch to the environment key is logged: {log}"));
    assert_eq!(env_line["fields"]["source"], "env");
    assert_eq!(env_line["fields"]["provider"], "alpha");
    assert!(log.contains("platform keys in use"), "{log}");
    assert!(
        log.contains("\"key_id\":\"kc\""),
        "the bad key is named: {log}"
    );
    assert!(log.contains("\"platform_key_id\":\"kb\""), "{log}");
    for secret in [SECRET_A, SECRET_B, "LOG-CANARY"] {
        assert!(!log.contains(secret), "{secret} is in the log: {log}");
    }
}
