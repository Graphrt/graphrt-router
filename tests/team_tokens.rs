#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

//! A service token labeled `team:<ws_id>=<token>` may only spend that team's wallet.
//! The model is the mock provider: no paid call.

mod common;

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::billing_fake::{FakeBilling, SERVICE_TOKEN};
use common::*;
use graphrt_router::app::{AppState, app};
use graphrt_router::meter::{BillingMeter, BillingSettings};
use graphrt_router::provider::Registry;
use graphrt_router::provider::mock::MockProvider;
use serde_json::{Value, json};

const BOUND: &str = "bound-token-for-core";
const OTHER_BOUND: &str = "bound-token-for-acme";
const MB: i64 = 1_000_000;

/// What it is, the headers sent, the code word expected.
type Case<'a> = (&'a str, Vec<(&'a str, &'a str)>, &'a str);

struct Rig {
    router: Router,
    billing: FakeBilling,
}

async fn rig() -> Rig {
    let billing = FakeBilling::start().await;
    let mut settings = BillingSettings::new(&billing.url, SERVICE_TOKEN);
    settings.retry_delay = std::time::Duration::from_millis(5);
    let meter = BillingMeter::new(settings).unwrap();
    let registry = Registry::new().with(Arc::new(MockProvider::new()));
    let tokens = format!("{TOKEN},team:ws_core={BOUND},team:ws_acme={OTHER_BOUND}");
    let cfg = config(&[("ROUTER_SERVICE_TOKENS", tokens.as_str())]);
    Rig {
        router: app(AppState::new(registry, Arc::new(meter), &cfg)),
        billing,
    }
}

fn get(path: &str, token: &str, headers: &[(&str, &str)]) -> Request<Body> {
    let mut r = Request::builder()
        .method("GET")
        .uri(path)
        .header("authorization", format!("Bearer {token}"));
    for (k, v) in headers {
        r = r.header(*k, *v);
    }
    r.body(Body::empty()).unwrap()
}

fn chat(token: &str, headers: &[(&str, &str)], body: &Value) -> Request<Body> {
    let mut r = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"));
    for (k, v) in headers {
        r = r.header(*k, *v);
    }
    r.body(Body::from(body.to_string())).unwrap()
}

fn code(r: &Reply) -> String {
    r.json()["error"]["code"].as_str().unwrap_or("").to_owned()
}

#[tokio::test]
async fn a_bound_token_reads_and_spends_its_own_team_wallet() {
    let rig = rig().await;
    rig.billing.set_balance("team", "ws_core", 100 * MB);
    let r = send(
        &rig.router,
        get("/v1/wallet", BOUND, &[("x-graphrt-team", "ws_core")]),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.json()["team"]["wallet"]["available_micro"], 100 * MB);

    let ok = send(
        &rig.router,
        chat(
            BOUND,
            &[
                ("x-graphrt-team", "ws_core"),
                ("x-graphrt-actor", "acct_alice"),
            ],
            &chat_request(json!({})),
        ),
    )
    .await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.body);
    let hold = &rig.billing.calls()[0].body;
    assert_eq!(hold["owner_kind"], "team");
    assert_eq!(hold["owner_ref"], "ws_core");
}

#[tokio::test]
async fn a_bound_token_is_refused_for_another_team_a_user_or_no_team() {
    let rig = rig().await;
    rig.billing.set_balance("team", "ws_acme", 3 * MB);
    rig.billing.set_balance("user", "acct_alice", 3 * MB);
    let actor = ("x-graphrt-actor", "acct_alice");
    let cases: [Case; 5] = [
        (
            "another team",
            vec![("x-graphrt-team", "ws_acme"), actor],
            "team_mismatch",
        ),
        (
            "a personal wallet",
            vec![("x-graphrt-user", "acct_alice")],
            "token_bound_to_team",
        ),
        (
            "team and user",
            vec![
                ("x-graphrt-team", "ws_core"),
                ("x-graphrt-user", "acct_alice"),
            ],
            "token_bound_to_team",
        ),
        ("no owner", vec![], "team_required"),
        ("actor only", vec![actor], "team_required"),
    ];
    for (what, headers, want) in cases {
        let w = send(&rig.router, get("/v1/wallet", BOUND, &headers)).await;
        assert_eq!(
            w.status,
            StatusCode::FORBIDDEN,
            "wallet, {what}: {}",
            w.body
        );
        assert_eq!(code(&w), want, "wallet, {what}");
        let c = send(&rig.router, chat(BOUND, &headers, &chat_request(json!({})))).await;
        assert_eq!(c.status, StatusCode::FORBIDDEN, "chat, {what}: {}", c.body);
        assert_eq!(code(&c), want, "chat, {what}");
        let message = c.json()["error"]["message"].as_str().unwrap().to_owned();
        assert!(message.starts_with(&format!("{want}: ")), "{message}");
    }
    // Nothing reached billing, and the other wallets are untouched.
    assert!(rig.billing.calls().is_empty());
    assert_eq!(rig.billing.available("team", "ws_acme"), 3 * MB);
    assert_eq!(rig.billing.available("user", "acct_alice"), 3 * MB);
}

#[tokio::test]
async fn two_bound_tokens_do_not_swap_and_an_unknown_one_is_still_401() {
    let rig = rig().await;
    let core = [("x-graphrt-team", "ws_core")];
    let swapped = send(&rig.router, get("/v1/wallet", OTHER_BOUND, &core)).await;
    assert_eq!(swapped.status, StatusCode::FORBIDDEN);
    assert_eq!(code(&swapped), "team_mismatch");
    let unknown = send(&rig.router, get("/v1/wallet", "nobody", &core)).await;
    assert_eq!(unknown.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn an_unlabeled_token_works_as_before() {
    let rig = rig().await;
    rig.billing.set_balance("team", "ws_acme", 3 * MB);
    rig.billing.set_balance("user", "acct_alice", 4 * MB);
    let team = send(
        &rig.router,
        get("/v1/wallet", TOKEN, &[("x-graphrt-team", "ws_acme")]),
    )
    .await;
    assert_eq!(team.status, StatusCode::OK, "{}", team.body);
    let user = send(
        &rig.router,
        get("/v1/wallet", TOKEN, &[("x-graphrt-user", "acct_alice")]),
    )
    .await;
    assert_eq!(user.status, StatusCode::OK, "{}", user.body);
}
