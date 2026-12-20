#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
//! A platform key that is set up wrong (an `anthropic-workspace-id` the key does not belong to):
//! Anthropic answers 400, and that is the key's fault, not the caller's. The key is paused and
//! the same request goes to another key. A 400 about the request itself is still the caller's
//! answer: no failover, no pause. The real Anthropic adapter against a fake of Anthropic's API;
//! no paid call anywhere.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use common::*;
use graphrt_router::platform_keys::{KeyRing, KeySet};
use graphrt_router::provider::Registry;
use graphrt_router::provider::anthropic::AnthropicProvider;
use graphrt_router::provider::breaker::BreakerSettings;
use graphrt_router::provider::fallback::FallbackSettings;
use serde_json::{Value, json};

const GOOD: &str = "0f8e3c1a-7f2b-4d55-9a51-3b8a3f0c2d11";
const BAD: &str = "6b1d2e4f-0a9c-4e7b-8d3f-2c5a7e9b1f40";
const GOOD_VALUE: &str = "sk-ant-SECRET-good-4b1e90";
const BAD_VALUE: &str = "sk-ant-SECRET-bad-7d02c3";
const ENV_VALUE: &str = "sk-ant-SECRET-env-11aa22";

// --- a fake of Anthropic's messages API -------------------------------------------------------

/// `(x-api-key, anthropic-workspace-id)` of one call.
type Seen = (String, Option<String>);

#[derive(Clone, Default)]
struct FakeAnthropic {
    /// `(x-api-key, anthropic-workspace-id)` of every call, in order.
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl FakeAnthropic {
    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

fn header(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}

async fn messages(
    State(fake): State<FakeAnthropic>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    let key = header(&headers, "x-api-key").unwrap_or_default();
    let workspace = header(&headers, "anthropic-workspace-id");
    fake.seen.lock().unwrap().push((key, workspace.clone()));
    let refuse = |message: &str| {
        (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({
                "type": "error",
                "error": {"type": "invalid_request_error", "message": message},
            })),
        )
            .into_response()
    };
    if workspace.as_deref() == Some("wrkspc_gone") {
        return refuse("Workspace wrkspc_gone not found or the API key does not belong to it");
    }
    // A request Anthropic finds wrong (here: a word in the text stands for it).
    if body.to_string().contains("REFUSE-ME") {
        return refuse("messages.0.content.0.text: Input should be a valid string");
    }
    axum::Json(json!({
        "id": "msg_01", "type": "message", "role": "assistant", "model": "claude-haiku-5-5",
        "content": [{"type": "text", "text": "hello"}],
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 12, "output_tokens": 3},
    }))
    .into_response()
}

async fn start_fake() -> (String, FakeAnthropic) {
    let fake = FakeAnthropic::default();
    let app = Router::new()
        .route("/v1/messages", axum::routing::post(messages))
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, fake)
}

// --- the router -------------------------------------------------------------------------------

struct Rig {
    router: Router,
    fake: FakeAnthropic,
    ring: Arc<KeyRing>,
    meter: Arc<TestMeter>,
}

async fn rig() -> Rig {
    let (url, fake) = start_fake().await;
    let provider = AnthropicProvider::new(&url, Some(ENV_VALUE.to_owned())).unwrap();
    let registry = Registry::new().with(Arc::new(provider));
    let meter = TestMeter::new();
    let state = graphrt_router::app::AppState::new(registry, meter.clone(), &config(&[]))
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
    let ring = Arc::clone(state.health().keys());
    Rig {
        router: graphrt_router::app::app(state),
        fake,
        ring,
        meter,
    }
}

/// The bad key nearly always picked first; the good one in its own workspace.
fn install(ring: &KeyRing) {
    let key = |id: &str, value: &str, weight: u64, workspace: &str| {
        json!({
            "id": id, "provider": "anthropic", "label": format!("anthropic-{}", &id[..4]),
            "weight": weight, "api_key": value, "workspace_id": workspace,
        })
    };
    let set = KeySet::from_json(&json!({
        "revision": "rev1",
        "keys": [key(BAD, BAD_VALUE, 1000, "wrkspc_gone"), key(GOOD, GOOD_VALUE, 1, "wrkspc_ok")],
    }))
    .expect("a list");
    assert_eq!(set.len(), 2);
    ring.install(set);
}

async fn ask(r: &Rig, extra: Value) -> Reply {
    let mut body = chat_request(json!({"model": "claude-haiku-5-5"}));
    for (k, v) in extra.as_object().unwrap() {
        body[k] = v.clone();
    }
    send(&r.router, post(&body, &[("x-graphrt-user", "alice")])).await
}

fn reason_of(r: &Rig, id: &str) -> Option<&'static str> {
    r.ring
        .statuses("anthropic")
        .into_iter()
        .find(|s| s.id == id)
        .and_then(|s| s.last_reason)
}

// --- tests ------------------------------------------------------------------------------------

#[tokio::test]
async fn a_key_in_the_wrong_workspace_is_paused_and_another_key_answers() {
    let r = rig().await;
    install(&r.ring);
    let mut n = 0;
    while !r.fake.seen().iter().any(|(k, _)| k == BAD_VALUE) {
        assert!(n < 5, "the bad key is tried at some point");
        let res = ask(&r, json!({})).await;
        assert_eq!(res.status, 200, "{}", res.body);
        n += 1;
    }
    let seen = r.fake.seen();
    assert_eq!(
        seen.iter().filter(|(k, _)| k == BAD_VALUE).count(),
        1,
        "tried once, then paused, never retried: {seen:?}"
    );
    assert!(
        seen.iter()
            .filter(|(k, _)| k == GOOD_VALUE)
            .all(|(_, w)| w.as_deref() == Some("wrkspc_ok")),
        "each key with its own workspace"
    );
    assert_eq!(reason_of(&r, BAD), Some("key_config"));
    assert_eq!(reason_of(&r, GOOD), None);
    // The commit names the key that answered.
    let commits = r.meter.commits.lock().unwrap().clone();
    assert_eq!(commits.len(), n);
    assert!(
        commits
            .iter()
            .all(|c| c.platform_key_id.as_deref() == Some(GOOD))
    );

    // Paused: the next request goes straight to the good key.
    let before = r.fake.seen().len();
    assert_eq!(ask(&r, json!({})).await.status, 200);
    assert_eq!(
        r.fake.seen()[before..],
        [(GOOD_VALUE.to_owned(), Some("wrkspc_ok".to_owned()))]
    );
}

#[tokio::test]
async fn a_400_about_the_request_goes_to_the_caller_without_a_failover() {
    let r = rig().await;
    install(&r.ring);
    // Pause the bad key first, so the good key is the one that sees the bad request.
    while !r.fake.seen().iter().any(|(k, _)| k == BAD_VALUE) {
        assert_eq!(ask(&r, json!({})).await.status, 200);
    }
    let before = r.fake.seen().len();
    let res = ask(
        &r,
        json!({"messages": [{"role": "user", "content": "REFUSE-ME"}]}),
    )
    .await;
    assert_eq!(res.status, 400, "{}", res.body);
    assert_eq!(
        res.json()["error"]["code"],
        "provider_rejected",
        "{}",
        res.body
    );
    assert_eq!(
        r.fake.seen().len(),
        before + 1,
        "one call: not another key, not a retry"
    );
    assert_eq!(
        reason_of(&r, GOOD),
        None,
        "the key that saw it is not paused"
    );
    let statuses = r.ring.statuses("anthropic");
    let good = statuses.iter().find(|s| s.id == GOOD).unwrap();
    assert_eq!(good.failures_total, 0);
}
