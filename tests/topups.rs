#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
//! `POST /v1/topups` and `GET /v1/topups/{id}`: the router checks who asks and passes the
//! request to billing (a fake that follows the billing repo), which talks to a fake payment
//! gateway. No test here talks to a real billing or a real Xendit.

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::billing_fake::{FakeBilling, SERVICE_TOKEN};
use common::*;
use graphrt_router::app::{AppState, app};
use graphrt_router::auth::{AccountVerifier, AuthError, Identity, TeamRole};
use graphrt_router::meter::{BillingMeter, BillingSettings, NoopMeter};
use graphrt_router::provider::Registry;
use graphrt_router::provider::mock::MockProvider;
use serde_json::{Value, json};

#[derive(Default)]
struct Collab {
    people: Mutex<HashMap<String, Identity>>,
}

impl Collab {
    fn person(&self, token: &str, account: &str, roles: &[(&str, TeamRole)], scope: Option<&str>) {
        self.people.lock().unwrap().insert(
            token.to_owned(),
            Identity {
                account_id: account.to_owned(),
                roles: roles.iter().map(|(t, r)| ((*t).to_owned(), *r)).collect(),
                expires_at: i64::MAX,
                team_scope: scope.map(str::to_owned),
            },
        );
    }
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
    collab: Arc<Collab>,
    billing: FakeBilling,
}

fn rig_with(extra: &[(&str, &str)], billing: &FakeBilling, noop: bool) -> Rig {
    let collab = Arc::new(Collab::default());
    collab.person("alice", "acct_alice", &[], None);
    collab.person("bob", "acct_bob", &[], None);
    collab.person("owner", "acct_o", &[("ws_acme", TeamRole::Owner)], None);
    collab.person("op", "acct_p", &[("ws_acme", TeamRole::Operator)], None);
    collab.person("view", "acct_v", &[("ws_acme", TeamRole::Viewer)], None);
    collab.person(
        "scoped",
        "acct_o2",
        &[("ws_acme", TeamRole::Owner), ("ws_two", TeamRole::Owner)],
        Some("ws_acme"),
    );
    let registry = Registry::new().with(Arc::new(MockProvider::new()));
    let cfg = config(extra);
    let meter: Arc<dyn graphrt_router::meter::Meter> = if noop {
        Arc::new(NoopMeter)
    } else {
        let mut settings = BillingSettings::new(&billing.url, SERVICE_TOKEN);
        settings.retry_delay = std::time::Duration::from_millis(5);
        Arc::new(BillingMeter::new(settings).unwrap())
    };
    let state = AppState::new(registry, meter, &cfg).with_accounts(collab.clone());
    Rig {
        router: app(state),
        collab,
        billing: billing.clone(),
    }
}

async fn rig() -> Rig {
    rig_with(&[], &FakeBilling::start().await, false)
}

struct Reply {
    status: StatusCode,
    body: Value,
    retry_after: Option<String>,
}

async fn send(router: &Router, req: Request<Body>) -> Reply {
    use http_body_util::BodyExt;
    use tower::ServiceExt;
    let res = router.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let retry_after = res
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    Reply {
        status,
        body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        retry_after,
    }
}

fn topup_req(token: &str, key: Option<&str>, body: &Value) -> Request<Body> {
    let mut r = Request::builder()
        .method("POST")
        .uri("/v1/topups")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"));
    if let Some(k) = key {
        r = r.header("idempotency-key", k);
    }
    r.body(Body::from(body.to_string())).unwrap()
}

fn status_req(token: &str, id: &str) -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri(format!("/v1/topups/{id}"))
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap()
}

fn personal(amount: i64) -> Value {
    json!({ "wallet": "personal", "amount_idr": amount })
}

fn team(amount: i64) -> Value {
    json!({ "wallet": "team", "team_id": "ws_acme", "amount_idr": amount })
}

fn code(r: &Reply) -> &str {
    r.body["error"]["code"].as_str().unwrap_or("")
}

/// The message starts with the code word, as `docs/errors.md` promises.
fn assert_word(r: &Reply, word: &str) {
    assert_eq!(code(r), word, "{}", r.body);
    let message = r.body["error"]["message"].as_str().unwrap_or("");
    assert!(
        message.starts_with(&format!("{word}: ")),
        "message must start with the code word: {message}"
    );
}

#[tokio::test]
async fn a_personal_top_up_returns_the_hosted_page_in_the_contract_shape() {
    let rig = rig().await;
    let r = send(
        &rig.router,
        topup_req("alice", Some("k1"), &personal(50_000)),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    let b = r.body.as_object().unwrap();
    let mut keys: Vec<_> = b.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "amount_idr",
            "customer_paid_idr",
            "expires_at",
            "fee_borne_by",
            "fee_idr",
            "gateway_fee_idr",
            "payment_method",
            "payment_url",
            "status",
            "test_mode",
            "topup_id",
            "total_idr"
        ]
    );
    // A billing from before BorderPay (0.1.15) sends none of the payment fields: absent, and no test.
    for f in [
        "customer_paid_idr",
        "gateway_fee_idr",
        "fee_borne_by",
        "payment_method",
    ] {
        assert!(r.body[f].is_null(), "{f}: {}", r.body);
    }
    assert_eq!(r.body["test_mode"], false);
    assert_eq!(r.body["status"], "pending");
    assert_eq!(
        (
            r.body["amount_idr"].as_i64(),
            r.body["fee_idr"].as_i64(),
            r.body["total_idr"].as_i64()
        ),
        (Some(50_000), Some(0), Some(50_000))
    );
    assert!(
        r.body["payment_url"]
            .as_str()
            .unwrap()
            .starts_with("https://")
    );
    assert!(r.body["expires_at"].is_string());
    // Billing got the service token, the verified account, the key, and no channel.
    let calls = rig.billing.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].path, "/v1/service/topups");
    assert_eq!(calls[0].key, "k1");
    assert_eq!(calls[0].body["account_id"], "acct_alice");
    assert_eq!(calls[0].body["wallet"], "personal");
    assert!(calls[0].body.get("channel_code").is_none());
}

#[tokio::test]
async fn a_named_channel_keeps_the_old_behaviour_and_returns_its_actions() {
    let rig = rig().await;
    let body = json!({ "wallet": "personal", "amount_idr": 50_000, "channel_code": "BCA_VIRTUAL_ACCOUNT" });
    let r = send(&rig.router, topup_req("alice", Some("k1"), &body)).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    // A fixed fee is on the bill, not in the credit.
    assert_eq!(
        (
            r.body["amount_idr"].as_i64(),
            r.body["fee_idr"].as_i64(),
            r.body["total_idr"].as_i64()
        ),
        (Some(50_000), Some(4_000), Some(54_000))
    );
    assert_eq!(r.body["channel_code"], "BCA_VIRTUAL_ACCOUNT");
    assert_eq!(r.body["actions"][0]["descriptor"], "VIRTUAL_ACCOUNT_NUMBER");
    assert_eq!(r.body["payment_url"], Value::Null);
    assert_eq!(
        rig.billing.calls()[0].body["channel_code"],
        "BCA_VIRTUAL_ACCOUNT"
    );
}

#[tokio::test]
async fn the_same_key_returns_the_same_top_up_and_one_payment() {
    let rig = rig().await;
    let a = send(
        &rig.router,
        topup_req("alice", Some("k1"), &personal(50_000)),
    )
    .await;
    let b = send(
        &rig.router,
        topup_req("alice", Some("k1"), &personal(50_000)),
    )
    .await;
    assert_eq!(
        (a.status, b.status),
        (StatusCode::CREATED, StatusCode::CREATED)
    );
    assert_eq!(a.body["topup_id"], b.body["topup_id"]);
    assert_eq!(a.body["payment_url"], b.body["payment_url"]);
    assert_eq!(rig.billing.gateway_payments(), 1);
    assert_eq!(rig.billing.topups().len(), 1);
    // Both calls carried the key, so billing could tell them apart from a new request.
    assert!(rig.billing.calls().iter().all(|c| c.key == "k1"));
    // The same key for another amount is a conflict, not a second payment.
    let other = send(
        &rig.router,
        topup_req("alice", Some("k1"), &personal(60_000)),
    )
    .await;
    assert_eq!(other.status, StatusCode::CONFLICT, "{}", other.body);
    assert_word(&other, "idempotency_conflict");
    assert_eq!(rig.billing.gateway_payments(), 1);
    // Another key is another top up.
    let c = send(
        &rig.router,
        topup_req("alice", Some("k2"), &personal(50_000)),
    )
    .await;
    assert_ne!(a.body["topup_id"], c.body["topup_id"]);
}

#[tokio::test]
async fn the_key_is_required_and_checked_before_billing() {
    let rig = rig().await;
    for key in [
        None,
        Some(""),
        Some("has space"),
        Some(&"k".repeat(201)[..]),
    ] {
        let r = send(&rig.router, topup_req("alice", key, &personal(50_000))).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{key:?}: {}", r.body);
        assert_word(&r, "invalid_request");
    }
    assert!(rig.billing.calls().is_empty());
}

#[tokio::test]
async fn below_the_minimum_is_a_400_invalid_request() {
    let rig = rig().await;
    let r = send(
        &rig.router,
        topup_req("alice", Some("k1"), &personal(49_999)),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    assert_word(&r, "invalid_request");
    assert_eq!(r.body["error"]["reason"], "amount_too_small");
    assert!(
        r.body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("minimum")
    );
    assert!(rig.billing.topups().is_empty());
    // Nothing that is not a positive amount even gets to billing.
    for amount in [0, -5] {
        let r = send(
            &rig.router,
            topup_req("alice", Some("k2"), &personal(amount)),
        )
        .await;
        assert_word(&r, "invalid_request");
    }
    assert_eq!(rig.billing.calls().len(), 1);
}

#[tokio::test]
async fn bad_bodies_are_400() {
    let rig = rig().await;
    let cases = [
        (
            json!({ "wallet": "team", "amount_idr": 50_000 }),
            "invalid_request",
        ),
        (
            json!({ "wallet": "personal", "team_id": "ws_acme", "amount_idr": 50_000 }),
            "invalid_request",
        ),
        (
            json!({ "wallet": "personal", "amount_idr": 50_000, "channel_code": "bad channel" }),
            "invalid_request",
        ),
        (
            json!({ "wallet": "company", "amount_idr": 50_000 }),
            "invalid_body",
        ),
        (json!({ "wallet": "personal" }), "invalid_body"),
        (
            json!({ "wallet": "personal", "amount_idr": "50000" }),
            "invalid_body",
        ),
    ];
    for (body, word) in cases {
        let r = send(&rig.router, topup_req("owner", Some("k"), &body)).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{body}: {}", r.body);
        assert_word(&r, word);
    }
    assert!(rig.billing.calls().is_empty());
}

#[tokio::test]
async fn only_the_owner_of_a_team_tops_up_its_wallet() {
    let rig = rig().await;
    for token in ["op", "view"] {
        let r = send(&rig.router, topup_req(token, Some("k"), &team(50_000))).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{token}: {}", r.body);
        assert_word(&r, "owner_required");
    }
    // Not a member: the same answer as a team that does not exist.
    let r = send(&rig.router, topup_req("alice", Some("k"), &team(50_000))).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.body);
    assert_word(&r, "team_not_found");
    // Billing was never asked: the role is collab's word, checked here.
    assert!(rig.billing.calls().is_empty());

    let ok = send(&rig.router, topup_req("owner", Some("k"), &team(50_000))).await;
    assert_eq!(ok.status, StatusCode::CREATED, "{}", ok.body);
    let call = &rig.billing.calls()[0];
    assert_eq!(call.body["wallet"], "team");
    assert_eq!(call.body["team_id"], "ws_acme");
    assert_eq!(call.body["team_role"], "owner");
    assert_eq!(call.body["account_id"], "acct_o");
    assert_eq!(
        rig.billing.topups()[0].owner,
        ("team".into(), "ws_acme".into())
    );
}

#[tokio::test]
async fn identity_comes_from_collab_not_from_headers() {
    let rig = rig().await;
    let mut req = topup_req("alice", Some("k"), &personal(50_000));
    for (k, v) in [
        ("x-graphrt-user", "acct_bob"),
        ("x-graphrt-actor", "acct_bob"),
        ("x-graphrt-team", "ws_acme"),
    ] {
        req.headers_mut().insert(k, v.parse().unwrap());
    }
    let r = send(&rig.router, req).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    assert_eq!(rig.billing.calls()[0].body["account_id"], "acct_alice");
    // A token scoped to one team cannot top up another.
    let other = json!({ "wallet": "team", "team_id": "ws_two", "amount_idr": 50_000 });
    let r = send(&rig.router, topup_req("scoped", Some("k2"), &other)).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    assert_word(&r, "ambiguous_team");
}

#[tokio::test]
async fn bad_tokens_and_service_tokens_are_401() {
    let rig = rig().await;
    for token in ["nobody", ""] {
        let r = send(&rig.router, topup_req(token, Some("k"), &personal(50_000))).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{token:?}");
        assert_word(&r, "invalid_token");
    }
    // A service token names no account: it cannot top up.
    let r = send(&rig.router, topup_req(TOKEN, Some("k"), &personal(50_000))).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{}", r.body);
    assert_word(&r, "invalid_token");
    let none = Request::builder()
        .method("POST")
        .uri("/v1/topups")
        .header("content-type", "application/json")
        .body(Body::from(personal(50_000).to_string()))
        .unwrap();
    assert_eq!(
        send(&rig.router, none).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert!(rig.billing.calls().is_empty());
}

#[tokio::test]
async fn payments_not_configured_is_a_503_and_no_money_moves() {
    // Billing without a payment gateway (the state of production now).
    let billing = FakeBilling::start().await;
    billing.set_payments_off(true);
    let rig = rig_with(&[], &billing, false);
    let r = send(
        &rig.router,
        topup_req("alice", Some("k"), &personal(50_000)),
    )
    .await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.body);
    assert_word(&r, "payments_not_configured");
    assert!(rig.billing.topups().is_empty());
    // Billing's 503 is told apart from an outage: it is not retried three times.
    assert_eq!(rig.billing.calls().len(), 1);
    let g = send(
        &rig.router,
        status_req("alice", "00000000-0000-0000-0000-000000000001"),
    )
    .await;
    assert_eq!(g.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_word(&g, "payments_not_configured");

    // A router with no billing at all says the same.
    let none = rig_with(&[], &FakeBilling::unstarted(), true);
    let r = send(
        &none.router,
        topup_req("alice", Some("k"), &personal(50_000)),
    )
    .await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.body);
    assert_word(&r, "payments_not_configured");
}

#[tokio::test]
async fn a_busy_gateway_is_502_or_503_and_billing_down_is_billing_unavailable() {
    let rig = rig().await;
    rig.billing.fail_gateway(503);
    let r = send(
        &rig.router,
        topup_req("alice", Some("k1"), &personal(50_000)),
    )
    .await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.body);
    assert_word(&r, "payment_gateway_unavailable");
    assert!(r.retry_after.is_some());
    rig.billing.fail_gateway(502);
    let r = send(
        &rig.router,
        topup_req("alice", Some("k2"), &personal(50_000)),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{}", r.body);
    assert_word(&r, "payment_gateway_rejected");
    // The retry of a failed one with the same key works once the gateway is back.
    let ok = send(
        &rig.router,
        topup_req("alice", Some("k1"), &personal(50_000)),
    )
    .await;
    assert_eq!(ok.status, StatusCode::CREATED, "{}", ok.body);

    // Billing not reachable at all.
    let down = rig_with(&[], &FakeBilling::unstarted(), false);
    let r = send(
        &down.router,
        topup_req("alice", Some("k"), &personal(50_000)),
    )
    .await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.body);
    assert_word(&r, "billing_unavailable");
}

#[tokio::test]
async fn rate_limits_from_billing_and_from_the_router_are_429() {
    let rig = rig().await;
    rig.billing.set_topup_rate_limited(true);
    let r = send(
        &rig.router,
        topup_req("alice", Some("k"), &personal(50_000)),
    )
    .await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.body);
    assert_word(&r, "rate_limit_exceeded");
    assert_eq!(r.retry_after.as_deref(), Some("7"));

    // The router's own per account bucket, before billing hears anything.
    let tight = rig_with(
        &[("ROUTER_RATE_PER_MIN", "60"), ("ROUTER_RATE_BURST", "2")],
        &FakeBilling::start().await,
        false,
    );
    let mut statuses = Vec::new();
    for i in 0..4 {
        let r = send(
            &tight.router,
            topup_req("alice", Some(&format!("k{i}")), &personal(50_000)),
        )
        .await;
        statuses.push(r.status);
    }
    assert_eq!(
        statuses,
        [
            StatusCode::CREATED,
            StatusCode::CREATED,
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::TOO_MANY_REQUESTS
        ]
    );
}

#[tokio::test]
async fn the_status_is_seen_by_its_owner_and_the_team_owner_only() {
    let rig = rig().await;
    let mine = send(
        &rig.router,
        topup_req("alice", Some("k1"), &personal(50_000)),
    )
    .await;
    let mine_id = mine.body["topup_id"].as_str().unwrap().to_owned();
    let teams = send(&rig.router, topup_req("owner", Some("k2"), &team(50_000))).await;
    let team_id = teams.body["topup_id"].as_str().unwrap().to_owned();

    let pending = send(&rig.router, status_req("alice", &mine_id)).await;
    assert_eq!(pending.status, StatusCode::OK, "{}", pending.body);
    assert_eq!(pending.body["status"], "pending");
    assert_eq!(pending.body["payment_url"], mine.body["payment_url"]);
    rig.billing.pay_topup(&mine_id);
    let paid = send(&rig.router, status_req("alice", &mine_id)).await;
    assert_eq!(paid.body["status"], "paid");
    assert!(paid.body["paid_at"].is_string());

    // Someone else's: the same 404 as an id that does not exist.
    let other = send(&rig.router, status_req("bob", &mine_id)).await;
    let missing = send(
        &rig.router,
        status_req("bob", "00000000-0000-0000-0000-00000000dead"),
    )
    .await;
    assert_eq!(other.status, StatusCode::NOT_FOUND);
    assert_eq!(other.body, missing.body);
    assert_word(&other, "topup_not_found");
    // A team top up: its owner sees it (even when another owner started it), an operator does not.
    assert_eq!(
        send(&rig.router, status_req("owner", &team_id))
            .await
            .status,
        StatusCode::OK
    );
    for token in ["op", "view", "alice"] {
        assert_eq!(
            send(&rig.router, status_req(token, &team_id)).await.status,
            StatusCode::NOT_FOUND,
            "{token}"
        );
    }
    // Not an id: never passed on to billing's path.
    let before = rig.billing.calls().len();
    let junk = send(&rig.router, status_req("alice", "..%2Fholds")).await;
    assert_eq!(junk.status, StatusCode::NOT_FOUND);
    assert_eq!(rig.billing.calls().len(), before);
    // A service token has no account.
    assert_eq!(
        send(&rig.router, status_req(TOKEN, &mine_id)).await.status,
        StatusCode::UNAUTHORIZED
    );
    let _ = &rig.collab;
}

#[tokio::test]
async fn a_paid_top_up_carries_what_the_payer_paid_and_how_to_its_owner_only() {
    let rig = rig().await;
    let made = send(
        &rig.router,
        topup_req("alice", Some("bp1"), &personal(50_000)),
    )
    .await;
    let id = made.body["topup_id"].as_str().unwrap().to_owned();
    rig.billing.pay_topup(&id);
    rig.billing.set_topup_extra(json!({
        "customer_paid_idr": 53_500,
        "gateway_fee_idr": 3_500,
        "fee_borne_by": "customer",
        "payment_method": "va",
        "test_mode": true,
    }));
    let paid = send(&rig.router, status_req("alice", &id)).await;
    assert_eq!(paid.status, StatusCode::OK, "{}", paid.body);
    assert_eq!(paid.body["customer_paid_idr"], 53_500);
    assert_eq!(paid.body["gateway_fee_idr"], 3_500);
    assert_eq!(paid.body["fee_borne_by"], "customer");
    assert_eq!(paid.body["payment_method"], "va");
    assert_eq!(paid.body["test_mode"], true);
    // Billing's account, wallet and owner never reach the client.
    for f in ["account_id", "wallet_id", "owner_kind", "owner_ref"] {
        assert!(paid.body.get(f).is_none(), "{f}: {}", paid.body);
    }
    // Someone else still gets the 404 of an id that does not exist, with none of it.
    let other = send(&rig.router, status_req("bob", &id)).await;
    assert_eq!(other.status, StatusCode::NOT_FOUND);
    assert!(!other.body.to_string().contains("53500"));

    // A word billing should not send is read as absent, not passed on.
    rig.billing.set_topup_extra(json!({
        "fee_borne_by": "<script>",
        "payment_method": "va; drop",
        "test_mode": "yes",
    }));
    let odd = send(&rig.router, status_req("alice", &id)).await;
    assert!(odd.body["fee_borne_by"].is_null(), "{}", odd.body);
    assert!(odd.body["payment_method"].is_null(), "{}", odd.body);
    assert_eq!(odd.body["test_mode"], false);
}

#[tokio::test]
async fn too_many_open_pages_lists_the_callers_pages_with_four_fields_only() {
    let rig = rig().await;
    rig.billing.set_open_topups(json!([
        {
            "topup_id": "00000000-0000-0000-0000-000000009001",
            "amount_idr": 50_000,
            "expires_at": "2026-12-29T13:00:00Z",
            "payment_url": "https://pay.borderpay.test/s/abc",
            "account_id": "acct_alice",
            "wallet_id": "wal-user-acct_alice",
        },
        {
            "topup_id": "00000000-0000-0000-0000-000000009002",
            "amount_idr": 100_000,
            "expires_at": "2026-12-29T14:00:00Z",
            "payment_url": "javascript:alert(1)",
        },
        { "topup_id": "not-an-id", "amount_idr": 1, "expires_at": "x" },
    ]));
    let r = send(
        &rig.router,
        topup_req("alice", Some("open1"), &personal(50_000)),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    assert_eq!(r.body["error"]["reason"], "too_many_open_topups");
    let pages = r.body["error"]["details"]["open_topups"]
        .as_array()
        .unwrap();
    assert_eq!(pages.len(), 2, "{}", r.body);
    let mut keys: Vec<_> = pages[0]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["amount_idr", "expires_at", "payment_url", "topup_id"]
    );
    assert_eq!(pages[0]["payment_url"], "https://pay.borderpay.test/s/abc");
    assert_eq!(pages[0]["amount_idr"], 50_000);
    // A link that is not https is dropped, the page stays so it can be seen.
    assert!(pages[1]["payment_url"].is_null());
    assert!(!r.body.to_string().contains("wal-user"));
    // Another refusal has no list.
    let fresh = rig_with(&[], &FakeBilling::start().await, false);
    let small = send(
        &fresh.router,
        topup_req("alice", Some("small"), &personal(10_000)),
    )
    .await;
    assert!(
        small.body["error"].get("details").is_none(),
        "{}",
        small.body
    );
}

#[tokio::test]
async fn pages_asked_for_too_fast_keep_billings_word() {
    let rig = rig().await;
    rig.billing.set_topup_rate_limited(true);
    rig.billing.set_topup_rate_code("topup_rate_limited");
    let r = send(
        &rig.router,
        topup_req("alice", Some("fast"), &personal(50_000)),
    )
    .await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    assert_word(&r, "rate_limit_exceeded");
    assert_eq!(r.body["error"]["reason"], "topup_rate_limited");
}
