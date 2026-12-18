#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
//! The console calls: API keys, usage, trial claim, API key auth on model calls, CORS.
//! Billing is the fake that follows the billing repo; nothing here calls a real provider.

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use common::billing_fake::{FakeBilling, SERVICE_TOKEN};
use common::*;
use graphrt_router::app::{AppState, app};
use graphrt_router::auth::{AccountVerifier, AuthError, Identity};
use graphrt_router::meter::{BillingMeter, BillingSettings, NoopMeter};
use graphrt_router::provider::Registry;
use graphrt_router::provider::mock::MockProvider;
use serde_json::{Value, json};

#[derive(Default)]
struct Collab {
    people: Mutex<HashMap<String, Identity>>,
}

#[async_trait]
impl AccountVerifier for Collab {
    async fn verify(&self, token: &str) -> Result<Identity, AuthError> {
        self.people
            .lock()
            .unwrap()
            .get(token)
            .cloned()
            .ok_or(AuthError::Unauthorized("token_rejected"))
    }
}

struct Rig {
    router: Router,
    billing: FakeBilling,
}

const ORIGIN: &str = "https://console.graphrt.com";

async fn rig() -> Rig {
    let billing = FakeBilling::start().await;
    let collab = Arc::new(Collab::default());
    for (token, account) in [("alice", "acct_alice"), ("bob", "acct_bob")] {
        collab.people.lock().unwrap().insert(
            token.to_owned(),
            Identity {
                account_id: account.to_owned(),
                roles: HashMap::new(),
                expires_at: i64::MAX,
                team_scope: None,
            },
        );
    }
    billing.set_balance("user", "acct_alice", 1_000_000_000_000);
    let registry = Registry::new().with(Arc::new(MockProvider::new()));
    let cfg = config(&[("ROUTER_CORS_ORIGINS", ORIGIN), ("ROUTER_ENABLE_MOCK", "1")]);
    let mut settings = BillingSettings::new(&billing.url, SERVICE_TOKEN);
    settings.retry_delay = std::time::Duration::from_millis(5);
    let meter = Arc::new(BillingMeter::new(settings).unwrap());
    let state = AppState::new(registry, meter, &cfg).with_accounts(collab);
    Rig {
        router: app(state),
        billing,
    }
}

struct Reply {
    status: StatusCode,
    body: Value,
    headers: HeaderMap,
}

async fn send(router: &Router, req: Request<Body>) -> Reply {
    use http_body_util::BodyExt;
    use tower::ServiceExt;
    let res = router.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    Reply {
        status,
        body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        headers,
    }
}

fn req(method: &str, uri: &str, token: &str, body: Option<Value>) -> Request<Body> {
    let b = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"));
    match body {
        Some(v) => b
            .header("content-type", "application/json")
            .body(Body::from(v.to_string())),
        None => b.body(Body::empty()),
    }
    .unwrap()
}

async fn make_key(r: &Rig, token: &str, label: &str) -> Reply {
    send(
        &r.router,
        req("POST", "/v1/keys", token, Some(json!({ "label": label }))),
    )
    .await
}

fn chat(token: &str) -> Request<Body> {
    req(
        "POST",
        "/v1/chat/completions",
        token,
        Some(json!({ "model": "mock-1", "messages": [{ "role": "user", "content": "hi" }] })),
    )
}

#[tokio::test]
async fn an_account_makes_lists_and_revokes_keys() {
    let r = rig().await;
    let made = make_key(&r, "alice", "laptop").await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    let secret = made.body["key"].as_str().unwrap().to_owned();
    let id = made.body["id"].as_str().unwrap().to_owned();
    assert_eq!(made.body["label"], "laptop");

    let list = send(&r.router, req("GET", "/v1/keys", "alice", None)).await;
    assert_eq!(list.status, StatusCode::OK);
    assert_eq!(list.body["keys"].as_array().unwrap().len(), 1);
    assert!(!list.body.to_string().contains(&secret));
    // Bob sees nothing of Alice's.
    let theirs = send(&r.router, req("GET", "/v1/keys", "bob", None)).await;
    assert_eq!(theirs.body["keys"], json!([]));
    let steal = send(
        &r.router,
        req("DELETE", &format!("/v1/keys/{id}"), "bob", None),
    )
    .await;
    assert_eq!(steal.status, StatusCode::NOT_FOUND);

    let gone = send(
        &r.router,
        req("DELETE", &format!("/v1/keys/{id}"), "alice", None),
    )
    .await;
    assert_eq!(gone.status, StatusCode::NO_CONTENT);
    let list = send(&r.router, req("GET", "/v1/keys", "alice", None)).await;
    assert!(list.body["keys"][0]["revoked_at"].is_string());
}

#[tokio::test]
async fn labels_are_checked_before_billing() {
    let r = rig().await;
    for bad in ["", "   ", &"x".repeat(81)] {
        let res = make_key(&r, "alice", bad).await;
        assert_eq!(res.status, StatusCode::BAD_REQUEST, "{bad:?}");
        assert_eq!(res.body["error"]["code"], "invalid_label");
    }
    let bad_id = send(
        &r.router,
        req("DELETE", "/v1/keys/not-a-uuid", "alice", None),
    )
    .await;
    assert_eq!(bad_id.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_key_calls_models_and_billing_is_asked_once_in_a_while() {
    let r = rig().await;
    let secret = make_key(&r, "alice", "app").await.body["key"]
        .as_str()
        .unwrap()
        .to_owned();
    for _ in 0..3 {
        let res = send(&r.router, chat(&secret)).await;
        assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    }
    assert_eq!(r.billing.verify_calls(), 1, "the answer is remembered");
}

#[tokio::test]
async fn a_revoked_key_stops_at_once_on_this_router() {
    let r = rig().await;
    let made = make_key(&r, "alice", "app").await;
    let secret = made.body["key"].as_str().unwrap().to_owned();
    let id = made.body["id"].as_str().unwrap().to_owned();
    assert_eq!(send(&r.router, chat(&secret)).await.status, StatusCode::OK);
    send(
        &r.router,
        req("DELETE", &format!("/v1/keys/{id}"), "alice", None),
    )
    .await;
    let res = send(&r.router, chat(&secret)).await;
    assert_eq!(res.status, StatusCode::UNAUTHORIZED);
    assert_eq!(res.body["error"]["code"], "invalid_api_key");
}

#[tokio::test]
async fn an_unknown_key_is_401_and_not_asked_twice() {
    let r = rig().await;
    let guess = format!("grt_{}", "ab".repeat(32));
    for _ in 0..2 {
        let res = send(&r.router, chat(&guess)).await;
        assert_eq!(res.status, StatusCode::UNAUTHORIZED);
    }
    assert_eq!(r.billing.verify_calls(), 1);
}

#[tokio::test]
async fn a_key_cannot_manage_keys_claim_or_top_up() {
    let r = rig().await;
    let secret = make_key(&r, "alice", "app").await.body["key"]
        .as_str()
        .unwrap()
        .to_owned();
    for (m, u, b) in [
        ("POST", "/v1/keys", Some(json!({ "label": "more" }))),
        ("GET", "/v1/keys", None),
        ("GET", "/v1/usage", None),
        (
            "POST",
            "/v1/trial/claim",
            Some(json!({ "device_id": "d".repeat(20) })),
        ),
        (
            "POST",
            "/v1/topups",
            Some(json!({ "wallet": "personal", "amount_idr": 50000 })),
        ),
    ] {
        let res = send(&r.router, req(m, u, &secret, b)).await;
        assert_eq!(res.status, StatusCode::UNAUTHORIZED, "{m} {u}");
    }
    // It still sees its own wallet.
    let w = send(&r.router, req("GET", "/v1/wallet", &secret, None)).await;
    assert_eq!(w.status, StatusCode::OK, "{}", w.body);
}

#[tokio::test]
async fn the_service_token_has_no_account_for_the_console() {
    let r = rig().await;
    let res = send(&r.router, req("GET", "/v1/keys", TOKEN, None)).await;
    assert_eq!(res.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn usage_pages_and_is_the_callers_own() {
    let r = rig().await;
    let rows: Vec<Value> = (1..=5)
        .rev()
        .map(|i| json!({ "id": i, "model": "claude-haiku-5-5", "tokens_in": 10, "tokens_out": 5, "charged_micro": 100 }))
        .collect();
    r.billing.set_usage(rows);
    let p1 = send(&r.router, req("GET", "/v1/usage?limit=2", "alice", None)).await;
    assert_eq!(p1.status, StatusCode::OK, "{}", p1.body);
    assert_eq!(p1.body["usage"].as_array().unwrap().len(), 2);
    let next = p1.body["next_before"].as_i64().unwrap();
    let p2 = send(
        &r.router,
        req(
            "GET",
            &format!("/v1/usage?limit=10&before={next}"),
            "alice",
            None,
        ),
    )
    .await;
    assert_eq!(p2.body["usage"].as_array().unwrap().len(), 3);
    assert!(p2.body["next_before"].is_null());
    for bad in [
        "/v1/usage?limit=0",
        "/v1/usage?limit=201",
        "/v1/usage?before=0",
    ] {
        let res = send(&r.router, req("GET", bad, "alice", None)).await;
        assert_eq!(res.status, StatusCode::BAD_REQUEST, "{bad}");
    }
}

#[tokio::test]
async fn the_trial_claim_passes_the_account_token_and_the_address_to_billing() {
    let r = rig().await;
    let device = "device-0000000001";
    let mut rq = req(
        "POST",
        "/v1/trial/claim",
        "alice",
        Some(json!({ "device_id": device })),
    );
    rq.headers_mut()
        .insert("idempotency-key", "claim-1".parse().unwrap());
    let res = send(&r.router, rq).await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    assert_eq!(res.body["trial"]["status"], "active");
    let seen = r.billing.claims();
    assert_eq!(seen.len(), 1);
    assert_eq!(
        seen[0].0, "alice",
        "the person's own token, not the service token"
    );
    assert_eq!(seen[0].1, "claim-1");
    assert_eq!(seen[0].3, json!({ "device_id": device }));
}

#[tokio::test]
async fn the_trial_claim_needs_a_key_and_a_device_id_and_relays_refusals() {
    let r = rig().await;
    let no_key = send(
        &r.router,
        req(
            "POST",
            "/v1/trial/claim",
            "alice",
            Some(json!({ "device_id": "d".repeat(20) })),
        ),
    )
    .await;
    assert_eq!(no_key.status, StatusCode::BAD_REQUEST);
    let mut short = req(
        "POST",
        "/v1/trial/claim",
        "alice",
        Some(json!({ "device_id": "short" })),
    );
    short
        .headers_mut()
        .insert("idempotency-key", "k".parse().unwrap());
    assert_eq!(send(&r.router, short).await.status, StatusCode::BAD_REQUEST);
    assert!(r.billing.claims().is_empty(), "nothing reached billing");

    r.billing.set_claim_answer(
        403,
        json!({ "error": { "code": "trial_already_claimed", "message": "already claimed" } }),
    );
    let mut again = req(
        "POST",
        "/v1/trial/claim",
        "alice",
        Some(json!({ "device_id": "d".repeat(20) })),
    );
    again
        .headers_mut()
        .insert("idempotency-key", "k2".parse().unwrap());
    let res = send(&r.router, again).await;
    assert_eq!(res.status, StatusCode::FORBIDDEN);
    assert_eq!(res.body["error"]["reason"], "trial_already_claimed");
}

fn preflight(origin: &str) -> Request<Body> {
    Request::builder()
        .method("OPTIONS")
        .uri("/v1/keys")
        .header("origin", origin)
        .header("access-control-request-method", "POST")
        .header(
            "access-control-request-headers",
            "authorization, content-type",
        )
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn cors_answers_the_console_origin_and_nobody_else() {
    let r = rig().await;
    let ok = send(&r.router, preflight(ORIGIN)).await;
    assert_eq!(ok.status, StatusCode::NO_CONTENT);
    assert_eq!(ok.headers["access-control-allow-origin"], ORIGIN);
    assert!(
        ok.headers["access-control-allow-headers"]
            .to_str()
            .unwrap()
            .contains("authorization")
    );
    assert!(
        ok.headers["access-control-allow-methods"]
            .to_str()
            .unwrap()
            .contains("DELETE")
    );

    for other in [
        "https://evil.example",
        "https://console.graphrt.com.evil.example",
        "http://console.graphrt.com",
    ] {
        let res = send(&r.router, preflight(other)).await;
        assert!(
            res.headers.get("access-control-allow-origin").is_none(),
            "{other}"
        );
        assert_ne!(res.status, StatusCode::NO_CONTENT, "{other}");
    }

    // A real call from the console carries the header on the answer, errors included.
    let mut call = req("GET", "/v1/keys", "alice", None);
    call.headers_mut().insert("origin", ORIGIN.parse().unwrap());
    let res = send(&r.router, call).await;
    assert_eq!(res.headers["access-control-allow-origin"], ORIGIN);
    let mut denied = req("GET", "/v1/keys", "nobody", None);
    denied
        .headers_mut()
        .insert("origin", ORIGIN.parse().unwrap());
    let res = send(&r.router, denied).await;
    assert_eq!(res.status, StatusCode::UNAUTHORIZED);
    assert_eq!(res.headers["access-control-allow-origin"], ORIGIN);
}

#[tokio::test]
async fn without_billing_keys_are_unavailable_and_a_key_is_not_a_pass() {
    let registry = Registry::new().with(Arc::new(MockProvider::new()));
    let cfg = config(&[("ROUTER_ENABLE_MOCK", "1")]);
    let collab = Arc::new(Collab::default());
    collab.people.lock().unwrap().insert(
        "alice".into(),
        Identity {
            account_id: "acct_alice".into(),
            roles: HashMap::new(),
            expires_at: i64::MAX,
            team_scope: None,
        },
    );
    let router = app(AppState::new(registry, Arc::new(NoopMeter), &cfg).with_accounts(collab));
    let res = send(
        &router,
        req("POST", "/v1/keys", "alice", Some(json!({ "label": "x" }))),
    )
    .await;
    assert_eq!(res.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(res.body["error"]["code"], "console_not_configured");
    let key = format!("grt_{}", "ab".repeat(32));
    assert_eq!(
        send(&router, chat(&key)).await.status,
        StatusCode::UNAUTHORIZED
    );
}

// --- source: which product a request came from, told to billing on the hold -------------------

/// The `source` of the last hold billing was asked for.
fn last_hold_source(r: &Rig) -> Value {
    r.billing
        .calls()
        .iter()
        .rev()
        .find(|c| c.path.ends_with("/v1/holds"))
        .map(|c| c.body.get("source").cloned().unwrap_or(Value::Null))
        .expect("a hold was asked for")
}

#[tokio::test]
async fn every_hold_says_which_product_the_request_came_from() {
    let r = rig().await;

    // A person's sign in without a browser: the Desktop app.
    assert_eq!(send(&r.router, chat("alice")).await.status, StatusCode::OK);
    assert_eq!(last_hold_source(&r), "desktop");

    // The same sign in from a browser (an Origin header): the console.
    let mut from_browser = chat("alice");
    from_browser
        .headers_mut()
        .insert("origin", ORIGIN.parse().unwrap());
    assert_eq!(send(&r.router, from_browser).await.status, StatusCode::OK);
    assert_eq!(last_hold_source(&r), "console");

    // An API key.
    let secret = make_key(&r, "alice", "script").await.body["key"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(send(&r.router, chat(&secret)).await.status, StatusCode::OK);
    assert_eq!(last_hold_source(&r), "api_key");

    // A service token naming the user: a Studio server.
    let mut service = chat(TOKEN);
    service
        .headers_mut()
        .insert("x-graphrt-user", "acct_alice".parse().unwrap());
    let res = send(&r.router, service).await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    assert_eq!(last_hold_source(&r), "studio");
}
