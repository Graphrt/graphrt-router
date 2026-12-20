#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
//! Platform keys from billing (`docs/platform-keys.md`, `src/platform_keys.rs`): many keys per
//! provider, picked by weight, a breaker per key, and the environment key whenever billing has
//! nothing to say. A fake billing route and two mock providers; no paid call anywhere.

mod common;

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use common::*;
use graphrt_router::admin::{self, AdminConfig, Signed};
use graphrt_router::platform_keys::{self, BillingKeys, KeyRing};
use graphrt_router::provider::Registry;
use graphrt_router::provider::breaker::BreakerSettings;
use graphrt_router::provider::fallback::FallbackSettings;
use graphrt_router::provider::mock::{MockFailure, MockProvider};
use graphrt_router::routing::{Planner, RoutingStore};
use serde_json::{Value, json};

const ROUTER_TOKEN: &str = "billing-router-token";
const ADMIN_KEY: &str = "0123456789abcdef0123456789abcdef-test-key";

// --- a fake of billing's route ------------------------------------------------------------

#[derive(Clone)]
enum Mode {
    /// 200 with this revision and these keys (304 when the revision is asked for).
    Keys(String, Vec<Value>),
    /// An error, as billing words it.
    Status(u16, &'static str),
}

#[derive(Clone)]
struct FakeKeys {
    mode: Arc<Mutex<Mode>>,
    /// `If-None-Match` of every call, in order.
    asked: Arc<Mutex<Vec<Option<String>>>>,
    url: String,
}

impl FakeKeys {
    async fn start(mode: Mode) -> Self {
        let mode = Arc::new(Mutex::new(mode));
        let asked = Arc::new(Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let fake = Self { mode, asked, url };
        let app = Router::new()
            .route(
                "/v1/service/platform-keys",
                axum::routing::get(platform_keys_route),
            )
            .with_state(fake.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        fake
    }

    fn set(&self, mode: Mode) {
        *self.mode.lock().unwrap() = mode;
    }

    fn asked(&self) -> Vec<Option<String>> {
        self.asked.lock().unwrap().clone()
    }

    fn client(&self) -> BillingKeys {
        BillingKeys::new(&self.url, ROUTER_TOKEN, Duration::from_secs(2)).unwrap()
    }
}

async fn platform_keys_route(State(f): State<FakeKeys>, headers: HeaderMap) -> Response {
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let tag = headers
        .get("if-none-match")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    f.asked.lock().unwrap().push(tag.clone());
    if auth != format!("Bearer {ROUTER_TOKEN}") {
        return error(403, "insufficient_scope");
    }
    let mode = f.mode.lock().unwrap().clone();
    match mode {
        Mode::Status(status, code) => error(status, code),
        Mode::Keys(revision, keys) => {
            let etag = format!("\"{revision}\"");
            if tag.as_deref() == Some(etag.as_str()) {
                return (StatusCode::NOT_MODIFIED, [("etag", etag)]).into_response();
            }
            (
                StatusCode::OK,
                [("etag", etag), ("cache-control", "no-store".to_owned())],
                axum::Json(json!({"revision": revision, "keys": keys})),
            )
                .into_response()
        }
    }
}

fn error(status: u16, code: &str) -> Response {
    (
        StatusCode::from_u16(status).unwrap(),
        axum::Json(json!({"error": {"code": code, "message": "fake"}})),
    )
        .into_response()
}

fn key(id: &str, provider: &str, weight: u64) -> Value {
    json!({
        "id": id,
        "provider": provider,
        "label": format!("{provider}-{id}"),
        "weight": weight,
        "api_key": value_of(id),
        "endpoint": null,
        "workspace_id": null,
    })
}

/// The secret value of a fake key. Long and odd, so it is easy to look for.
fn value_of(id: &str) -> String {
    format!("sk-SECRET-{id}-9f3c71")
}

// --- the router -------------------------------------------------------------------------------

struct Rig {
    router: Router,
    admin: Router,
    alpha: MockProvider,
    beta: MockProvider,
    ring: Arc<KeyRing>,
}

fn rig() -> Rig {
    rig_with(true)
}

/// `alpha_env`: whether the router has alpha's environment key, the last try after its platform
/// keys.
fn rig_with(alpha_env: bool) -> Rig {
    let mut alpha = MockProvider::with_identity("alpha", "alpha-");
    if !alpha_env {
        alpha = alpha.without_env_key();
    }
    let beta = MockProvider::with_identity("beta", "beta-");
    let registry = Registry::new()
        .with(Arc::new(alpha.clone()))
        .with(Arc::new(beta.clone()));
    // The router's own rate limits are not what these tests are about.
    let limits = [
        ("ROUTER_RATE_PER_MIN", "10000"),
        ("ROUTER_RATE_BURST", "10000"),
        ("ROUTER_IP_RATE_PER_MIN", "10000"),
        ("ROUTER_IP_RATE_BURST", "10000"),
    ];
    let state = graphrt_router::app::AppState::new(registry, TestMeter::new(), &config(&limits))
        .with_resilience(
            BreakerSettings {
                failure_threshold: 2,
                window: Duration::from_secs(60),
                open_for: Duration::from_secs(60),
            },
            FallbackSettings {
                retry_delay: Duration::from_millis(1),
                first_token_timeout: Duration::from_millis(300),
                attempt_timeout: Duration::from_millis(400),
            },
        );
    let price = |p: &str| json!({"provider": p, "input_usd_micro_per_mtok": 100_000, "output_usd_micro_per_mtok": 400_000});
    let routing = json!({
        "version": 1,
        "models": {"alpha-lite": price("alpha"), "beta-lite": price("beta")},
        "tiers": {
            "lite": {"models": ["alpha-lite", "beta-lite"]},
            "standard": {"models": ["alpha-lite", "beta-lite"]},
            "pro": {"models": ["alpha-lite"]},
        },
        "rules": {"hints": {"extract": "lite"}},
    });
    let path = write_routing(&temp_dir(), &routing);
    let store = Arc::new(RoutingStore::from_file(path, state.registry()).expect("valid"));
    let state = state.with_routing(Arc::new(Planner::new(store, None)));
    let ring = Arc::clone(state.health().keys());
    let admin_config =
        AdminConfig::new("127.0.0.1:0".parse().unwrap(), "hq", &[ADMIN_KEY]).expect("admin");
    Rig {
        admin: admin::admin_app(state.clone(), &admin_config),
        router: graphrt_router::app::app(state),
        alpha,
        beta,
        ring,
    }
}

async fn named(r: &Rig) -> Reply {
    send(
        &r.router,
        post(
            &chat_request(json!({"model": "alpha-lite"})),
            &[("x-graphrt-user", "alice")],
        ),
    )
    .await
}

async fn routed(r: &Rig) -> Reply {
    send(
        &r.router,
        post(
            &auto_request(json!({})),
            &[("x-graphrt-user", "alice"), ("x-graphrt-task", "extract")],
        ),
    )
    .await
}

fn signed_get(path: &str) -> Request<Body> {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut signed = Signed {
        client: "hq".into(),
        timestamp: timestamp.to_string(),
        actor: "ops@staff.example".into(),
        request_id: "req-1".into(),
        reason: String::new(),
        signature: String::new(),
    };
    signed.signature = admin::sign(ADMIN_KEY, &signed, "GET", path, b"");
    Request::builder()
        .method("GET")
        .uri(path)
        .header("x-admin-client", &signed.client)
        .header("x-admin-timestamp", &signed.timestamp)
        .header("x-admin-actor", &signed.actor)
        .header("x-admin-request-id", &signed.request_id)
        .header("x-admin-reason", &signed.reason)
        .header("x-admin-signature", &signed.signature)
        .body(Body::empty())
        .unwrap()
}

async fn admin_provider(r: &Rig, id: &str) -> (Value, String) {
    let res = send(&r.admin, signed_get("/admin/v1/resources/providers")).await;
    assert_eq!(res.status, 200, "{}", res.body);
    let item = res.json()["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == id)
        .cloned()
        .unwrap_or_else(|| panic!("{id} is listed: {}", res.body));
    (item, res.body)
}

fn used(p: &MockProvider) -> Vec<Option<String>> {
    p.keys()
}

// --- tests ------------------------------------------------------------------------------------

#[tokio::test]
async fn keys_from_billing_replace_the_environment_key_and_follow_the_weights() {
    let r = rig();
    let billing = FakeKeys::start(Mode::Keys(
        "rev1".into(),
        vec![key("a1", "alpha", 100), key("a2", "alpha", 300)],
    ))
    .await;
    platform_keys::refresh(&r.ring, &billing.client()).await;
    for _ in 0..80 {
        let res = named(&r).await;
        assert_eq!(res.status, 200, "{}", res.body);
    }
    let keys = used(&r.alpha);
    assert_eq!(keys.len(), 80);
    assert!(
        keys.iter().all(Option::is_some),
        "never the environment key"
    );
    let a2 = keys
        .iter()
        .filter(|k| k.as_deref() == Some(value_of("a2").as_str()))
        .count();
    // Three in four go to the key with three times the weight, with room for chance.
    assert!((45..=75).contains(&a2), "{a2} of 80");
    assert_eq!(r.beta.calls(), 0);
}

#[tokio::test]
async fn a_refused_key_gives_way_to_another_key_of_the_same_provider_before_the_backup() {
    let r = rig();
    let billing = FakeKeys::start(Mode::Keys(
        "rev1".into(),
        vec![key("a1", "alpha", 1), key("a2", "alpha", 1)],
    ))
    .await;
    platform_keys::refresh(&r.ring, &billing.client()).await;
    r.alpha.fail_key(&value_of("a1"), Some(MockFailure::Auth));
    for _ in 0..10 {
        let res = routed(&r).await;
        assert_eq!(res.status, 200, "{}", res.body);
        assert_eq!(res.json()["model"], "alpha-lite", "alpha answered");
    }
    assert_eq!(r.beta.calls(), 0, "the backup provider was never needed");
    // a1 was tried at most once: after that it is paused.
    let a1 = used(&r.alpha)
        .iter()
        .filter(|k| k.as_deref() == Some(value_of("a1").as_str()))
        .count();
    assert!(a1 <= 1, "{a1}");

    let (alpha, body) = admin_provider(&r, "alpha").await;
    assert_eq!(alpha["key_source"], "billing");
    assert_eq!(alpha["has_key"], true);
    // A refused key says nothing about the provider.
    assert_eq!(alpha["state"], "closed");
    let keys = alpha["keys"].as_array().unwrap();
    assert_eq!(keys.len(), 2);
    assert_eq!(keys[1]["id"], "a2");
    assert_eq!(keys[1]["state"], "closed");
    assert_eq!(keys[1]["last4"], "3c71");
    if a1 == 1 {
        assert_eq!(keys[0]["state"], "open");
        assert_eq!(keys[0]["last_reason"], "auth");
        assert_eq!(keys[0]["failures_total"], 1);
    }
    assert!(
        !body.contains("SECRET"),
        "no key value in the admin API: {body}"
    );
}

#[tokio::test]
async fn without_an_environment_key_the_next_provider_answers_when_every_key_is_out() {
    let r = rig_with(false);
    let billing = FakeKeys::start(Mode::Keys(
        "rev1".into(),
        vec![key("a1", "alpha", 1), key("a2", "alpha", 1)],
    ))
    .await;
    platform_keys::refresh(&r.ring, &billing.client()).await;
    r.alpha
        .fail_key(&value_of("a1"), Some(MockFailure::RateLimited));
    r.alpha
        .fail_key(&value_of("a2"), Some(MockFailure::Billing));
    let res = routed(&r).await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(res.json()["model"], "beta-lite");
    assert_eq!(r.alpha.calls(), 2, "each key once, no retry");
    assert_eq!(used(&r.beta), [None], "beta with its own environment key");
    // Both keys paused: the next request goes to beta without calling alpha.
    let res = routed(&r).await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(res.json()["model"], "beta-lite");
    assert_eq!(r.alpha.calls(), 2);
    let (alpha, _) = admin_provider(&r, "alpha").await;
    assert_eq!(
        alpha["state"], "closed",
        "the provider breaker is not opened by keys"
    );
    let reasons: Vec<&str> = alpha["keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|k| k["last_reason"].as_str().unwrap())
        .collect();
    assert_eq!(reasons, ["rate_limited", "billing"]);

    // A named model with every key paused: the provider is said to be paused, nothing is called.
    let res = named(&r).await;
    assert_eq!(res.status, 503, "{}", res.body);
    assert_eq!(r.alpha.calls(), 2);
}

#[tokio::test]
async fn a_failing_billing_keeps_the_last_list_and_the_environment_before_the_first() {
    let r = rig();
    let billing = FakeKeys::start(Mode::Status(404, "not_found")).await;
    let client = billing.client();
    // An older billing without the route: the environment key.
    platform_keys::refresh(&r.ring, &client).await;
    assert_eq!(named(&r).await.status, 200);
    assert_eq!(r.alpha.last_key(), None);
    assert_eq!(r.ring.source_status().last_error, Some("not_found"));

    billing.set(Mode::Keys("rev1".into(), vec![key("a1", "alpha", 1)]));
    platform_keys::refresh(&r.ring, &client).await;
    assert_eq!(named(&r).await.status, 200);
    assert_eq!(r.alpha.last_key(), Some(value_of("a1")));
    assert_eq!(r.ring.source_status().last_error, None);

    for (status, code, said) in [
        (503, "not_configured", "not_configured"),
        (500, "internal_error", "unavailable"),
        (403, "insufficient_scope", "forbidden"),
        (404, "not_found", "not_found"),
    ] {
        billing.set(Mode::Status(status, code));
        platform_keys::refresh(&r.ring, &client).await;
        assert_eq!(named(&r).await.status, 200);
        assert_eq!(r.alpha.last_key(), Some(value_of("a1")), "{status}");
        let source = r.ring.source_status();
        assert_eq!(source.last_error, Some(said));
        assert_eq!(source.revision.as_deref(), Some("rev1"));
    }

    // An empty list is a real answer: back to the environment key.
    billing.set(Mode::Keys("rev2".into(), vec![]));
    platform_keys::refresh(&r.ring, &client).await;
    assert_eq!(named(&r).await.status, 200);
    assert_eq!(r.alpha.last_key(), None);
    let (alpha, _) = admin_provider(&r, "alpha").await;
    assert_eq!(alpha["key_source"], "env");
    assert_eq!(alpha["keys"], json!([]));
}

#[tokio::test]
async fn the_revision_is_asked_for_and_304_keeps_the_list() {
    let r = rig();
    let billing = FakeKeys::start(Mode::Keys("rev1".into(), vec![key("a1", "alpha", 1)])).await;
    let client = billing.client();
    platform_keys::refresh(&r.ring, &client).await;
    platform_keys::refresh(&r.ring, &client).await;
    assert_eq!(billing.asked(), [None, Some("\"rev1\"".to_owned())]);
    assert_eq!(r.ring.revision().as_deref(), Some("rev1"));
    assert_eq!(named(&r).await.status, 200);
    assert_eq!(r.alpha.last_key(), Some(value_of("a1")));

    let res = send(&r.admin, signed_get("/admin/v1/summary")).await;
    assert_eq!(res.status, 200, "{}", res.body);
    let v = res.json();
    assert_eq!(v["platform_keys"]["revision"], "rev1");
    assert!(v["platform_keys"]["last_ok_at_ms"].is_u64());
    assert!(v["platform_keys"]["last_error"].is_null());
}

#[tokio::test]
async fn a_wrong_token_is_a_failure_and_changes_nothing() {
    let r = rig();
    let billing = FakeKeys::start(Mode::Keys("rev1".into(), vec![key("a1", "alpha", 1)])).await;
    let wrong = BillingKeys::new(&billing.url, "ops-token", Duration::from_secs(2)).unwrap();
    platform_keys::refresh(&r.ring, &wrong).await;
    assert_eq!(r.ring.source_status().last_error, Some("forbidden"));
    assert_eq!(r.ring.revision(), None);
    assert_eq!(named(&r).await.status, 200);
    assert_eq!(r.alpha.last_key(), None);
}

#[tokio::test]
async fn a_billing_that_cannot_be_reached_is_a_failure() {
    let r = rig();
    let nobody =
        BillingKeys::new("http://127.0.0.1:9", ROUTER_TOKEN, Duration::from_secs(2)).unwrap();
    platform_keys::refresh(&r.ring, &nobody).await;
    assert_eq!(r.ring.source_status().last_error, Some("unreachable"));
    assert_eq!(named(&r).await.status, 200);
    assert_eq!(r.alpha.last_key(), None);
}

#[tokio::test]
async fn the_callers_own_key_never_takes_a_platform_key() {
    let r = rig();
    let billing = FakeKeys::start(Mode::Keys("rev1".into(), vec![key("a1", "alpha", 1)])).await;
    platform_keys::refresh(&r.ring, &billing.client()).await;
    let res = send(
        &r.router,
        post(
            &chat_request(json!({"model": "alpha-lite"})),
            &[
                ("x-graphrt-user", "alice"),
                ("x-graphrt-provider-key", "sk-callers-own"),
            ],
        ),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(used(&r.alpha), [Some("sk-callers-own".to_owned())]);
}

#[tokio::test]
async fn when_every_key_is_out_the_providers_environment_key_answers_before_the_backup() {
    let r = rig();
    let billing = FakeKeys::start(Mode::Keys(
        "rev1".into(),
        vec![key("a1", "alpha", 1), key("a2", "alpha", 1)],
    ))
    .await;
    platform_keys::refresh(&r.ring, &billing.client()).await;
    r.alpha.fail_key(&value_of("a1"), Some(MockFailure::Auth));
    r.alpha
        .fail_key(&value_of("a2"), Some(MockFailure::KeyConfig));
    let res = routed(&r).await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(
        res.json()["model"],
        "alpha-lite",
        "alpha answered, with its own key"
    );
    let keys = used(&r.alpha);
    assert_eq!(
        keys.len(),
        3,
        "each key once, then the environment key: {keys:?}"
    );
    assert_eq!(keys[2], None);
    assert_eq!(r.beta.calls(), 0, "the backup provider was not needed");

    // Both keys paused: the next request goes to the environment key at once.
    let res = named(&r).await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(used(&r.alpha)[3..], [None]);
    let (alpha, _) = admin_provider(&r, "alpha").await;
    assert_eq!(alpha["state"], "closed");
    let reasons: Vec<&str> = alpha["keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|k| k["last_reason"].as_str().unwrap())
        .collect();
    assert_eq!(reasons, ["auth", "key_config"]);
}

#[tokio::test]
async fn the_environment_key_is_not_used_while_a_platform_key_is_healthy() {
    let r = rig();
    let billing = FakeKeys::start(Mode::Keys(
        "rev1".into(),
        vec![key("a1", "alpha", 1), key("a2", "alpha", 1)],
    ))
    .await;
    platform_keys::refresh(&r.ring, &billing.client()).await;
    r.alpha
        .fail_key(&value_of("a1"), Some(MockFailure::RateLimited));
    for _ in 0..10 {
        let res = named(&r).await;
        assert_eq!(res.status, 200, "{}", res.body);
    }
    let keys = used(&r.alpha);
    assert!(
        keys.iter().all(Option::is_some),
        "never the environment key: {keys:?}"
    );
    assert!(keys.contains(&Some(value_of("a2"))));
}

#[tokio::test]
async fn an_environment_key_that_fails_too_leaves_it_to_the_backup() {
    let r = rig();
    let billing = FakeKeys::start(Mode::Keys("rev1".into(), vec![key("a1", "alpha", 1)])).await;
    platform_keys::refresh(&r.ring, &billing.client()).await;
    r.alpha
        .fail_key(&value_of("a1"), Some(MockFailure::Billing));
    r.alpha.set_down(Some(MockFailure::Billing));
    let res = routed(&r).await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(res.json()["model"], "beta-lite");
    assert_eq!(used(&r.alpha), [Some(value_of("a1")), None]);
}
