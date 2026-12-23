#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
//! The limits an owner sets on an API key (billing's `docs/api-key-limits.md`): the router names
//! the key on the hold and the BYOK report, answers a refused hold with a 429 an SDK understands,
//! stops a used up key before a request on the caller's own provider key, and passes the limits
//! of `PUT /v1/keys/{id}/limits` on to billing. Billing is the fake; the model is the mock.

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
use graphrt_router::auth::{AccountVerifier, AuthError, Identity, TeamRole};
use graphrt_router::meter::{BillingMeter, BillingSettings};
use graphrt_router::provider::Registry;
use graphrt_router::provider::mock::MockProvider;
use serde_json::{Value, json};

const TEAM: &str = "ws_alpha";
const C: i64 = 1_000_000;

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

async fn rig() -> Rig {
    let billing = FakeBilling::start().await;
    let collab = Arc::new(Collab::default());
    for (token, account, role) in [
        ("alice", "acct_alice", None),
        ("owner", "acct_owner", Some(TeamRole::Owner)),
        ("operator", "acct_op", Some(TeamRole::Operator)),
        ("viewer", "acct_view", Some(TeamRole::Viewer)),
    ] {
        collab.people.lock().unwrap().insert(
            token.to_owned(),
            Identity {
                account_id: account.to_owned(),
                roles: role.map(|r| (TEAM.to_owned(), r)).into_iter().collect(),
                expires_at: i64::MAX,
                team_scope: None,
            },
        );
    }
    billing.set_balance("user", "acct_alice", 1_000_000 * C);
    let registry = Registry::new().with(Arc::new(MockProvider::new()));
    let cfg = config(&[
        ("ROUTER_ENABLE_MOCK", "1"),
        ("ROUTER_CONSOLE_URL", "https://console.example.com/"),
    ]);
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

fn req(
    method: &str,
    uri: &str,
    token: &str,
    extra: &[(&str, &str)],
    body: Option<Value>,
) -> Request<Body> {
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"));
    for (k, v) in extra {
        b = b.header(*k, *v);
    }
    match body {
        Some(v) => b
            .header("content-type", "application/json")
            .body(Body::from(v.to_string())),
        None => b.body(Body::empty()),
    }
    .unwrap()
}

fn chat(token: &str, extra: &[(&str, &str)]) -> Request<Body> {
    req(
        "POST",
        "/v1/chat/completions",
        token,
        extra,
        Some(json!({ "model": "mock-1", "messages": [{ "role": "user", "content": "hi" }] })),
    )
}

/// A key of Alice: `(id, secret)`.
async fn alice_key(r: &Rig) -> (String, String) {
    let made = send(
        &r.router,
        req(
            "POST",
            "/v1/keys",
            "alice",
            &[],
            Some(json!({ "label": "laptop" })),
        ),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    (
        made.body["id"].as_str().unwrap().to_owned(),
        made.body["key"].as_str().unwrap().to_owned(),
    )
}

#[tokio::test]
async fn a_request_with_a_key_names_the_key_on_its_hold_and_a_sign_in_does_not() {
    let r = rig().await;
    let (id, secret) = alice_key(&r).await;
    let ok = send(&r.router, chat(&secret, &[])).await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.body);
    let by_session = send(&r.router, chat("alice", &[])).await;
    assert_eq!(by_session.status, StatusCode::OK, "{}", by_session.body);
    let holds = r.billing.holds();
    assert_eq!(holds.len(), 2);
    let named: Vec<Option<String>> = holds.iter().map(|h| h.api_key_id.clone()).collect();
    assert!(named.contains(&Some(id)));
    assert!(named.contains(&None));
}

#[tokio::test]
async fn a_used_up_limit_is_a_429_no_sdk_retries_before_any_provider_call() {
    let r = rig().await;
    let (id, secret) = alice_key(&r).await;
    r.billing.set_key_daily_limit(&id, Some(C), C);
    let refused = send(&r.router, chat(&secret, &[])).await;
    assert_eq!(
        refused.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        refused.body
    );
    let e = &refused.body["error"];
    assert_eq!(e["type"], "billing_error");
    assert_eq!(e["code"], "key_limit_exceeded");
    assert_eq!(e["period"], "daily");
    assert_eq!(e["reason"], "used_up");
    assert_eq!(e["resumable"], false);
    let message = e["message"].as_str().unwrap();
    assert!(
        message.starts_with("key_limit_exceeded: the daily limit of this API key is used up (1.00 of 1.00 credits); it resets at 00.00 WIB, 8 Dec 2026"),
        "{message}"
    );
    assert!(
        message.ends_with("https://console.example.com/keys"),
        "{message}"
    );
    assert_eq!(refused.headers["retry-after"], "3600");
    assert_eq!(refused.headers["x-should-retry"], "false");
    // Nothing was held, so nothing ran.
    assert!(r.billing.holds().is_empty());
    // The same refusal, streamed: still a status, never an error inside an event stream.
    let streamed = send(
        &r.router,
        req(
            "POST",
            "/v1/chat/completions",
            &secret,
            &[],
            Some(json!({ "model": "mock-1", "stream": true,
                         "messages": [{ "role": "user", "content": "hi" }] })),
        ),
    )
    .await;
    assert_eq!(streamed.status, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn a_request_larger_than_what_is_left_says_how_much_is_left() {
    let r = rig().await;
    let (id, secret) = alice_key(&r).await;
    // Room for one credit; the mock's hold is about four.
    r.billing.set_key_daily_limit(&id, Some(2 * C), C);
    let refused = send(&r.router, chat(&secret, &[])).await;
    assert_eq!(
        refused.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        refused.body
    );
    assert_eq!(refused.body["error"]["reason"], "too_large");
    assert_eq!(refused.body["error"]["available_micro"], C);
    assert!(
        refused.body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("more than the 1.00 credits left of the daily limit")
    );
}

#[tokio::test]
async fn a_key_with_a_used_up_limit_is_stopped_on_its_own_provider_key_too() {
    let r = rig().await;
    let (id, secret) = alice_key(&r).await;
    let own = [("x-graphrt-provider-key", "sk-test-own")];
    let before = send(&r.router, chat(&secret, &own)).await;
    assert_eq!(before.status, StatusCode::OK, "{}", before.body);
    r.billing.set_key_daily_limit(&id, Some(C), C);
    // A limit set through this router forgets what it knew of the key at once.
    let set = send(
        &r.router,
        req(
            "PUT",
            &format!("/v1/keys/{id}/limits"),
            "alice",
            &[],
            Some(json!({ "daily_micro": C })),
        ),
    )
    .await;
    assert_eq!(set.status, StatusCode::OK, "{}", set.body);
    let after = send(&r.router, chat(&secret, &own)).await;
    assert_eq!(
        after.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        after.body
    );
    assert_eq!(after.body["error"]["code"], "key_limit_exceeded");
    assert_eq!(after.headers["x-should-retry"], "false");
}

#[tokio::test]
async fn a_person_sets_the_limits_of_their_own_keys() {
    let r = rig().await;
    let (id, secret) = alice_key(&r).await;
    let list = send(&r.router, req("GET", "/v1/keys", "alice", &[], None)).await;
    assert_eq!(list.body["can_set_limits"], true);
    let put = |token: &str, body: Value| {
        req(
            "PUT",
            &format!("/v1/keys/{id}/limits"),
            token,
            &[],
            Some(body),
        )
    };
    let set = send(
        &r.router,
        put(
            "alice",
            json!({ "daily_micro": 5 * C, "monthly_micro": null }),
        ),
    )
    .await;
    assert_eq!(set.status, StatusCode::OK, "{}", set.body);
    assert_eq!(set.body["limits"]["daily_micro"], 5 * C);
    let call = r
        .billing
        .calls()
        .into_iter()
        .find(|c| c.path.ends_with("/limits"))
        .unwrap();
    assert_eq!(call.body["account_id"], "acct_alice");
    assert_eq!(call.body["weekly_micro"], Value::Null);
    assert!(call.body.get("team_id").is_none());

    for (body, code) in [
        (json!({ "daily": 5 }), StatusCode::BAD_REQUEST),
        (json!({ "daily_micro": 0 }), StatusCode::BAD_REQUEST),
        (json!({ "weekly_micro": -1 }), StatusCode::BAD_REQUEST),
    ] {
        let r2 = send(&r.router, put("alice", body.clone())).await;
        assert_eq!(r2.status, code, "{body}: {}", r2.body);
    }
    // An API key cannot change any limit, its own included.
    let by_key = send(&r.router, put(&secret, json!({ "daily_micro": C }))).await;
    assert_eq!(by_key.status, StatusCode::UNAUTHORIZED);
    let bad_id = send(
        &r.router,
        req(
            "PUT",
            "/v1/keys/not-a-uuid/limits",
            "alice",
            &[],
            Some(json!({ "daily_micro": C })),
        ),
    )
    .await;
    assert_eq!(bad_id.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn only_the_owner_of_a_team_sets_the_limits_of_its_keys() {
    let r = rig().await;
    let team = [("x-graphrt-team", TEAM)];
    let made = send(
        &r.router,
        req(
            "POST",
            "/v1/keys",
            "operator",
            &team,
            Some(json!({ "label": "ci" })),
        ),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    let id = made.body["id"].as_str().unwrap().to_owned();
    let path = format!("/v1/keys/{id}/limits");
    for token in ["operator", "viewer"] {
        let refused = send(
            &r.router,
            req(
                "PUT",
                &path,
                token,
                &team,
                Some(json!({ "weekly_micro": C })),
            ),
        )
        .await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{token}");
        assert_eq!(refused.body["error"]["code"], "forbidden_role");
        let list = send(&r.router, req("GET", "/v1/keys", token, &team, None)).await;
        assert_eq!(list.body["can_set_limits"], false, "{token}");
    }
    assert!(
        !r.billing
            .calls()
            .iter()
            .any(|c| c.path.ends_with("/limits")),
        "a refused member never reaches billing"
    );
    let by_owner = send(
        &r.router,
        req(
            "PUT",
            &path,
            "owner",
            &team,
            Some(json!({ "weekly_micro": C })),
        ),
    )
    .await;
    assert_eq!(by_owner.status, StatusCode::OK, "{}", by_owner.body);
    let call = r
        .billing
        .calls()
        .into_iter()
        .find(|c| c.path.ends_with("/limits"))
        .unwrap();
    // Billing checks the role again, from the owner's own token.
    assert_eq!(call.key, "owner");
    assert_eq!(call.body["team_id"], TEAM);
    assert_eq!(call.body["account_id"], "acct_owner");
    let list = send(&r.router, req("GET", "/v1/keys", "owner", &team, None)).await;
    assert_eq!(list.body["can_set_limits"], true);
}
