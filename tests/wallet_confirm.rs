#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
//! The balance endpoint, the code word at the start of every error message, and the
//! confirmation of an expensive request bound to its actor.

mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::billing_fake::{FakeBilling, SERVICE_TOKEN};
use common::*;
use graphrt_router::app::{AppState, app};
use graphrt_router::auth::{AccountVerifier, AuthError, Identity, TeamRole};
use graphrt_router::confirm::token_in_message;
use graphrt_router::meter::{BillingMeter, BillingSettings, Meter, MeterError};
use graphrt_router::provider::Registry;
use graphrt_router::provider::mock::{MockProvider, Script};
use graphrt_router::provider::{FinishReason, Usage};
use serde_json::{Value, json};

/// Collab in a box.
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
    mock: MockProvider,
}

async fn billed_rig(extra: &[(&str, &str)]) -> Rig {
    let billing = FakeBilling::start().await;
    let mut settings = BillingSettings::new(&billing.url, SERVICE_TOKEN);
    settings.retry_delay = std::time::Duration::from_millis(5);
    let meter = BillingMeter::new(settings).unwrap();
    rig_with(Arc::new(meter), billing, extra)
}

fn rig_with(meter: Arc<dyn Meter>, billing: FakeBilling, extra: &[(&str, &str)]) -> Rig {
    let mock = MockProvider::new();
    let registry = Registry::new().with(Arc::new(mock.clone()));
    let collab = Arc::new(Collab::default());
    let state = AppState::new(registry, meter, &config(extra)).with_accounts(collab.clone());
    Rig {
        router: app(state),
        collab,
        billing,
        mock,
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

const MB: i64 = 1_000_000;

// ------------------------------------------------------------------------ the balance

#[tokio::test]
async fn an_account_sees_its_personal_wallet_and_trial_and_nobody_elses() {
    let rig = billed_rig(&[]).await;
    rig.billing.set_balance("user", "acct_alice", 8_000 * MB);
    rig.billing.set_balance("user", "acct_bob", 99_000 * MB);
    rig.billing
        .set_trial("acct_alice", "active", Some("2027-01-06T00:00:00Z"));
    rig.collab
        .person("alice", "acct_alice", &[("ws_acme", TeamRole::Owner)], None);
    // Spoofed headers have no say for an account.
    let r = send(
        &rig.router,
        get(
            "/v1/wallet",
            "alice",
            &[
                ("x-graphrt-user", "acct_bob"),
                ("x-graphrt-team", "ws_other"),
            ],
        ),
    )
    .await;
    // The header names a team she is not in: not found, and nothing was asked of billing.
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.body);
    assert!(rig.billing.calls().is_empty());

    let r = send(
        &rig.router,
        get("/v1/wallet", "alice", &[("x-graphrt-user", "acct_bob")]),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let v = r.json();
    assert_eq!(v["account_id"], "acct_alice");
    assert_eq!(v["personal"]["available_micro"], 8_000 * MB);
    assert_eq!(v["personal"]["paid_micro"], 8_000 * MB);
    assert_eq!(v["personal"]["trial"]["status"], "active");
    assert_eq!(v["personal"]["trial"]["expires_at"], "2027-01-06T00:00:00Z");
    assert!(v["team"].is_null());
    assert!(!r.body.contains("99000") && !r.body.contains("acct_bob"));
    let calls = rig.billing.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].body["owner_ref"], "acct_alice");
}

#[tokio::test]
async fn a_token_scoped_to_a_workspace_adds_the_team_with_the_role_and_viewers_see_the_balance() {
    let rig = billed_rig(&[]).await;
    rig.billing.set_balance("user", "acct_o", 1_000 * MB);
    rig.billing.set_balance("team", "ws_acme", 50_000 * MB);
    rig.billing.set_low_balance("ws_acme", true);
    rig.collab.person(
        "owner",
        "acct_o",
        &[("ws_acme", TeamRole::Owner)],
        Some("ws_acme"),
    );
    rig.collab.person(
        "op",
        "acct_p",
        &[("ws_acme", TeamRole::Operator)],
        Some("ws_acme"),
    );
    rig.collab.person(
        "view",
        "acct_v",
        &[("ws_acme", TeamRole::Viewer)],
        Some("ws_acme"),
    );
    // Scoped to a workspace the account is not in: not found.
    rig.collab.person("out", "acct_x", &[], Some("ws_acme"));

    for (token, role, can_use, can_top_up) in [
        ("owner", "owner", true, true),
        ("op", "operator", true, false),
        ("view", "viewer", false, false),
    ] {
        let r = send(&rig.router, get("/v1/wallet", token, &[])).await;
        assert_eq!(r.status, StatusCode::OK, "{token}: {}", r.body);
        let team = &r.json()["team"];
        assert_eq!(team["team_id"], "ws_acme");
        assert_eq!(team["role"], role);
        assert_eq!(
            (team["can_use"].as_bool(), team["can_top_up"].as_bool()),
            (Some(can_use), Some(can_top_up)),
            "{token}"
        );
        // Even a viewer sees what the team has.
        assert_eq!(team["wallet"]["available_micro"], 50_000 * MB, "{token}");
        assert_eq!(team["wallet"]["low_balance"], true);
    }
    // A viewer still cannot call a model with the team wallet.
    let denied = send(
        &rig.router,
        chat(
            "view",
            &[("x-graphrt-team", "ws_acme")],
            &chat_request(json!({})),
        ),
    )
    .await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN);
    assert_eq!(
        send(&rig.router, get("/v1/wallet", "out", &[]))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    // The scope and the header must agree.
    let clash = send(
        &rig.router,
        get("/v1/wallet", "owner", &[("x-graphrt-team", "ws_other")]),
    )
    .await;
    assert_eq!(clash.status, StatusCode::BAD_REQUEST);
    assert_eq!(clash.json()["error"]["code"], "ambiguous_team");
}

#[tokio::test]
async fn an_unscoped_token_can_name_its_team_in_a_header() {
    let rig = billed_rig(&[]).await;
    rig.billing.set_balance("team", "ws_acme", 7 * MB);
    rig.collab.person(
        "op",
        "acct_p",
        &[("ws_acme", TeamRole::Operator), ("ws_two", TeamRole::Owner)],
        None,
    );
    let r = send(
        &rig.router,
        get("/v1/wallet", "op", &[("x-graphrt-team", "ws_acme")]),
    )
    .await;
    assert_eq!(r.json()["team"]["wallet"]["available_micro"], 7 * MB);
    assert_eq!(r.json()["team"]["role"], "operator");
}

#[tokio::test]
async fn a_service_names_the_owner_and_gets_no_role() {
    let rig = billed_rig(&[]).await;
    rig.billing.set_balance("team", "ws_acme", 3 * MB);
    let r = send(
        &rig.router,
        get("/v1/wallet", TOKEN, &[("x-graphrt-team", "ws_acme")]),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let v = r.json();
    assert!(v["personal"].is_null() && v["account_id"].is_null());
    assert!(v["team"]["role"].is_null() && v["team"]["can_use"].is_null());
    assert_eq!(v["team"]["wallet"]["available_micro"], 3 * MB);
    let none = send(&rig.router, get("/v1/wallet", TOKEN, &[])).await;
    assert_eq!(none.status, StatusCode::BAD_REQUEST);
    assert_eq!(none.json()["error"]["code"], "owner_required");
    // No token, no balance.
    let anon = send(
        &rig.router,
        Request::builder()
            .uri("/v1/wallet")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(anon.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn without_billing_or_when_it_is_down_the_answer_is_a_clear_503() {
    // The router with no credit service.
    let (router, _mock) = mock_router(Arc::new(graphrt_router::meter::NoopMeter));
    let r = send(
        &router,
        get("/v1/wallet", TOKEN, &[("x-graphrt-user", "alice")]),
    )
    .await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r.json()["error"]["code"], "billing_unavailable");
    // Billing that fails.
    let rig = billed_rig(&[]).await;
    rig.billing.fail("/v1/wallets", 10, 500, false);
    let r = send(
        &rig.router,
        get("/v1/wallet", TOKEN, &[("x-graphrt-user", "alice")]),
    )
    .await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
}

// ------------------------------------------------------------------------ code words

#[tokio::test]
async fn every_error_message_starts_with_its_code_word() {
    let rig = billed_rig(&[
        ("ROUTER_TEAM_RATE_PER_MIN", "60"),
        ("ROUTER_TEAM_RATE_BURST", "1"),
    ])
    .await;
    rig.billing.set_balance("user", "alice", 10 * MB);
    rig.billing.set_trial_limit(1);
    let cases: Vec<(Request<Body>, &str)> = vec![
        (
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .body(Body::empty())
                .unwrap(),
            "invalid_token",
        ),
        (
            chat(
                TOKEN,
                &[("x-graphrt-user", "alice")],
                &json!({"model": "mock-small", "messages": []}),
            ),
            "invalid_messages",
        ),
        (
            chat(
                TOKEN,
                &[("x-graphrt-user", "alice")],
                &chat_request(json!({"model": "nope"})),
            ),
            "model_not_found",
        ),
        // Over the per request limit of a trial wallet (billing says so, limit of 1 micro).
        (
            chat(
                TOKEN,
                &[("x-graphrt-user", "alice")],
                &chat_request(json!({})),
            ),
            "trial_hold_limit_exceeded",
        ),
    ];
    // From here the trial limit is out of the way.
    let mut later: Vec<(Request<Body>, &str)> = Vec::new();
    rig.billing.set_balance("user", "poor", 0);
    later.push((
        chat(
            TOKEN,
            &[("x-graphrt-user", "poor")],
            &chat_request(json!({})),
        ),
        "insufficient_credit",
    ));
    // A request that is most of the balance.
    later.push((
        chat(
            TOKEN,
            &[("x-graphrt-user", "alice2")],
            &chat_request(json!({})),
        ),
        "confirm_required",
    ));
    rig.billing.set_balance("user", "alice2", 5 * MB);
    for (i, (req, code)) in cases.into_iter().chain(later).enumerate() {
        if i == 4 {
            rig.billing.set_trial_limit(i64::MAX);
        }
        let r = send(&rig.router, req).await;
        let v = r.json();
        assert_eq!(v["error"]["code"], code, "{}", r.body);
        let msg = v["error"]["message"].as_str().unwrap();
        assert!(msg.starts_with(&format!("{code}: ")), "{msg}");
        assert!(
            msg.len() > code.len() + 2,
            "there is prose after the code word: {msg}"
        );
    }
    // Rate limit: the second call for the same team is limited.
    let hit = |t: &str| {
        chat(
            TOKEN,
            &[("x-graphrt-team", t), ("x-graphrt-actor", "m")],
            &chat_request(json!({})),
        )
    };
    let _ = send(&rig.router, hit("ws_rl")).await;
    let limited = send(&rig.router, hit("ws_rl")).await;
    let _ = rig.mock;
    assert_eq!(limited.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(
        limited.json()["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("rate_limit_exceeded: ")
    );
}

#[tokio::test]
async fn an_error_inside_a_stream_has_the_code_word_too() {
    use graphrt_router::provider::mock::{MockFailure, Script};
    let meter = TestMeter::new();
    let (router, mock) = mock_router(meter);
    mock.push(Script::FailMidStream {
        pieces: vec!["hi".into()],
        usage: None,
        failure: MockFailure::Unavailable,
    });
    let r = send(
        &router,
        post(
            &chat_request(json!({"stream": true})),
            &[("x-graphrt-user", "alice")],
        ),
    )
    .await;
    let errors: Vec<Value> = sse_data(&r.body)
        .iter()
        .filter_map(|d| serde_json::from_str::<Value>(d).ok())
        .filter(|v| v.get("error").is_some())
        .collect();
    assert_eq!(errors.len(), 1, "{}", r.body);
    let code = errors[0]["error"]["code"].as_str().unwrap();
    assert!(
        errors[0]["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with(&format!("{code}: "))
    );
}

// ------------------------------------------------------------------------ confirmation

/// A meter whose hold is 60% of the balance, over the 25% that needs a confirmation.
fn expensive_rig(extra: &[(&str, &str)]) -> (Rig, Arc<TestMeter>) {
    let meter = TestMeter::with(60, 40);
    let rig = rig_with(meter.clone(), FakeBilling::unstarted(), extra);
    (rig, meter)
}

fn big() -> Value {
    chat_request(json!({"model": "mock-small"}))
}

fn team(actor: &'static str) -> [(&'static str, &'static str); 2] {
    [("x-graphrt-team", "ws_acme"), ("x-graphrt-actor", actor)]
}

async fn ask_for_token(rig: &Rig, actor: &'static str, body: &Value) -> String {
    let r = send(&rig.router, chat(TOKEN, &team(actor), body)).await;
    assert_eq!(r.status, StatusCode::PAYMENT_REQUIRED, "{}", r.body);
    let v = r.json();
    assert_eq!(v["error"]["code"], "confirm_required");
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("confirm_required: ")
    );
    assert!(v["error"]["confirm_expires_in_secs"].as_u64().is_some());
    let token = v["error"]["confirm_token"].as_str().unwrap().to_owned();
    // The message ends with the same token, for clients that only keep the message.
    let message = v["error"]["message"].as_str().unwrap();
    assert!(
        message.ends_with(&format!(" confirm_token={token}")),
        "{message}"
    );
    assert_eq!(token_in_message(message), Some(token.as_str()));
    token
}

#[tokio::test]
async fn the_token_read_from_the_message_confirms_the_request() {
    let (rig, _meter) = expensive_rig(&[]);
    let r = send(&rig.router, chat(TOKEN, &team("alice"), &big())).await;
    let message = r.json()["error"]["message"].as_str().unwrap().to_owned();
    let from_message = token_in_message(&message)
        .expect("token in message")
        .to_owned();
    let mut h = team("alice").to_vec();
    h.push(("x-graphrt-confirm", &from_message));
    let ok = send(&rig.router, chat(TOKEN, &h, &big())).await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.body);
}

#[tokio::test]
async fn the_token_confirms_the_same_request_once_for_the_actor_it_was_made_for() {
    let (rig, meter) = expensive_rig(&[]);
    let token = ask_for_token(&rig, "alice", &big()).await;
    assert_eq!(
        rig.mock.calls(),
        0,
        "nothing went to the provider before the confirmation"
    );

    // Someone else cannot use alice's token.
    let bob = send(&rig.router, chat(TOKEN, &team("bob"), &big())).await;
    assert_eq!(bob.status, StatusCode::PAYMENT_REQUIRED);
    let bob_try = send(&rig.router, {
        let mut h = team("bob").to_vec();
        h.push(("x-graphrt-confirm", &token));
        chat(TOKEN, &h, &big())
    })
    .await;
    assert_eq!(bob_try.status, StatusCode::PAYMENT_REQUIRED);
    assert_eq!(
        bob_try.json()["error"]["confirm_rejected"],
        "not_for_this_request"
    );
    // A changed request cannot use it either.
    let mut other = big();
    other["messages"][0]["content"] = json!("something much bigger");
    let changed = send(&rig.router, {
        let mut h = team("alice").to_vec();
        h.push(("x-graphrt-confirm", &token));
        chat(TOKEN, &h, &other)
    })
    .await;
    assert_eq!(
        changed.json()["error"]["confirm_rejected"],
        "not_for_this_request"
    );
    assert_eq!(rig.mock.calls(), 0);

    // Alice, same request, goes ahead.
    let mut h = team("alice").to_vec();
    h.push(("x-graphrt-confirm", &token));
    let ok = send(&rig.router, chat(TOKEN, &h, &big())).await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.body);
    assert_eq!(rig.mock.calls(), 1);
    // And only once.
    let again = send(&rig.router, chat(TOKEN, &h, &big())).await;
    assert_eq!(again.status, StatusCode::PAYMENT_REQUIRED);
    assert_eq!(again.json()["error"]["confirm_rejected"], "already_used");
    assert_eq!(rig.mock.calls(), 1);
    // The refused tries were released, not charged.
    let events = meter.events();
    let reserves = events
        .iter()
        .filter(|e| matches!(e, Event::Reserve { .. }))
        .count();
    let commits = events
        .iter()
        .filter(|e| matches!(e, Event::Commit { .. }))
        .count();
    assert_eq!((reserves >= 6, commits), (true, 1));
}

#[tokio::test]
async fn a_token_expires_and_garbage_is_refused_and_a_new_token_comes_with_each_refusal() {
    let (rig, _m) = expensive_rig(&[("ROUTER_CONFIRM_TTL_SECS", "0")]);
    let token = ask_for_token(&rig, "alice", &big()).await;
    tokio::time::sleep(std::time::Duration::from_millis(1_200)).await;
    let mut h = team("alice").to_vec();
    h.push(("x-graphrt-confirm", &token));
    let late = send(&rig.router, chat(TOKEN, &h, &big())).await;
    assert_eq!(late.json()["error"]["confirm_rejected"], "expired");
    assert!(late.json()["error"]["confirm_token"].is_string());
    for junk in ["gcf1.e30.AAAA", "maybe", "gcf1."] {
        let mut h = team("alice").to_vec();
        h.push(("x-graphrt-confirm", junk));
        let r = send(&rig.router, chat(TOKEN, &h, &big())).await;
        assert_eq!(r.json()["error"]["confirm_rejected"], "invalid", "{junk}");
    }
    assert_eq!(rig.mock.calls(), 0);
}

#[tokio::test]
async fn the_bare_true_still_works_until_tokens_are_required() {
    let (rig, _m) = expensive_rig(&[]);
    let mut h = team("alice").to_vec();
    h.push(("x-graphrt-confirm", "true"));
    assert_eq!(
        send(&rig.router, chat(TOKEN, &h, &big())).await.status,
        StatusCode::OK
    );

    let (strict, _m) = expensive_rig(&[("ROUTER_CONFIRM_REQUIRE_TOKEN", "1")]);
    let r = send(&strict.router, chat(TOKEN, &h, &big())).await;
    assert_eq!(r.status, StatusCode::PAYMENT_REQUIRED);
    assert_eq!(r.json()["error"]["confirm_rejected"], "invalid");
    // With the token it goes through.
    let token = r.json()["error"]["confirm_token"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut h2 = team("alice").to_vec();
    h2.push(("x-graphrt-confirm", &token));
    assert_eq!(
        send(&strict.router, chat(TOKEN, &h2, &big())).await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn tokens_signed_with_the_same_secret_work_on_another_task_and_not_otherwise() {
    let secret = ("ROUTER_CONFIRM_SECRET", "a-shared-secret-of-sixteen+");
    let (a, _m) = expensive_rig(&[secret]);
    let (b, _mb) = expensive_rig(&[secret]);
    let (c, _mc) = expensive_rig(&[]);
    let token = ask_for_token(&a, "alice", &big()).await;
    let mut h = team("alice").to_vec();
    h.push(("x-graphrt-confirm", &token));
    assert_eq!(
        send(&b.router, chat(TOKEN, &h, &big())).await.status,
        StatusCode::OK
    );
    let other = send(&c.router, chat(TOKEN, &h, &big())).await;
    assert_eq!(other.json()["error"]["confirm_rejected"], "invalid");
    // A short secret is a configuration error, not a weak key.
    let bad = graphrt_router::config::Config::from_lookup(|k| match k {
        "ROUTER_SERVICE_TOKENS" => Some("t".into()),
        "ROUTER_CONFIRM_SECRET" => Some("short".into()),
        _ => None,
    });
    assert!(bad.is_err());
}

#[tokio::test]
async fn an_account_confirms_as_itself_not_as_a_name_in_a_header() {
    let (rig, _m) = expensive_rig(&[]);
    rig.collab.person(
        "alice",
        "acct_alice",
        &[("ws_acme", TeamRole::Operator)],
        None,
    );
    rig.collab
        .person("bob", "acct_bob", &[("ws_acme", TeamRole::Operator)], None);
    let h = [
        ("x-graphrt-team", "ws_acme"),
        ("x-graphrt-actor", "acct_bob"),
    ];
    let r = send(&rig.router, chat("alice", &h, &big())).await;
    let token = r.json()["error"]["confirm_token"]
        .as_str()
        .unwrap()
        .to_owned();
    // Bob cannot use it, naming alice in a header changes nothing.
    let mut hb = vec![
        ("x-graphrt-team", "ws_acme"),
        ("x-graphrt-actor", "acct_alice"),
    ];
    hb.push(("x-graphrt-confirm", &token));
    let r = send(&rig.router, chat("bob", &hb, &big())).await;
    assert_eq!(
        r.json()["error"]["confirm_rejected"],
        "not_for_this_request"
    );
    // Alice can.
    let mut ha = h.to_vec();
    ha.push(("x-graphrt-confirm", &token));
    assert_eq!(
        send(&rig.router, chat("alice", &ha, &big())).await.status,
        StatusCode::OK
    );
}

// ------------------------------------------------------------------------ once per run

fn run_headers(actor: &'static str, run: &'static str) -> Vec<(&'static str, &'static str)> {
    let mut h = team(actor).to_vec();
    h.push(("x-graphrt-run-id", run));
    h
}

/// Another request of the same run: not the same bytes as `big()`, so no token of an earlier
/// call could be used for it.
fn step(n: u32) -> Value {
    chat_request(
        json!({"model": "mock-small", "messages": [{"role": "user", "content": format!("step {n}")}]}),
    )
}

async fn confirm_with_token(rig: &Rig, h: &[(&'static str, &'static str)], body: &Value) -> Reply {
    let r = send(&rig.router, chat(TOKEN, h, body)).await;
    assert_eq!(r.status, StatusCode::PAYMENT_REQUIRED, "{}", r.body);
    assert_eq!(r.json()["error"]["run_confirm"], true, "{}", r.body);
    let token = r.json()["error"]["confirm_token"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut with = h.to_vec();
    with.push(("x-graphrt-confirm", &token));
    send(&rig.router, chat(TOKEN, &with, body)).await
}

/// A wallet of 100 where every call holds 30 (over the 25% that needs a confirmation) and is
/// charged 10, and a run may use all of the balance it was confirmed with.
fn run_rig(extra: &[(&str, &str)]) -> Rig {
    let mut env = vec![("ROUTER_CONFIRM_RUN_CAP_PCT", "100")];
    env.extend_from_slice(extra);
    rig_with(
        TestMeter::charging(30, 70, 10),
        FakeBilling::unstarted(),
        &env,
    )
}

#[tokio::test]
async fn one_confirmation_covers_the_calls_of_the_run_that_fit_in_it() {
    // With tokens required and not: the run reuses the same token flow, so both behave alike.
    for extra in [&[][..], &[("ROUTER_CONFIRM_REQUIRE_TOKEN", "1")][..]] {
        let rig = run_rig(extra);
        let h = run_headers("alice", "run-1");
        let first = confirm_with_token(&rig, &h, &step(0)).await;
        assert_eq!(first.status, StatusCode::OK, "{}", first.body);
        assert!(
            first.headers.contains_key("x-graphrt-run-confirmed"),
            "the answer says the run is confirmed"
        );
        // The cap is 100, a call holds 30 and is charged 10: the confirmed call and nine more
        // start (10 charged each, under 100 until 90 is spent; the one that starts at 90 crosses
        // the cap, then 100 is spent and the next is asked).
        let mut covered = 0;
        loop {
            let r = send(&rig.router, chat(TOKEN, &h, &step(covered + 1))).await;
            if r.status != StatusCode::OK {
                assert_eq!(r.status, StatusCode::PAYMENT_REQUIRED);
                assert_eq!(r.json()["error"]["code"], "confirm_required");
                assert_eq!(r.json()["error"]["run_confirm_ended"], "exhausted");
                assert!(r.json()["error"]["confirm_token"].is_string());
                break;
            }
            assert!(r.headers.contains_key("x-graphrt-run-confirmed"));
            covered += 1;
            assert!(covered < 50, "the cap never stopped the run");
        }
        assert_eq!(covered, 9, "{extra:?}");
        // A fresh confirmation opens the allowance again.
        let again = confirm_with_token(&rig, &h, &step(99)).await;
        assert_eq!(again.status, StatusCode::OK, "{}", again.body);
        let next = send(&rig.router, chat(TOKEN, &h, &step(100))).await;
        assert_eq!(next.status, StatusCode::OK, "{}", next.body);
    }
}

#[tokio::test]
async fn holds_count_against_the_total_when_billing_does_not_say_what_it_charged() {
    // Charged is unknown, so each covered call keeps counting as its hold (30): the confirmed
    // call and three more start under 100 (30, 60, 90 spent; the one at 90 crosses it).
    let rig = rig_with(
        TestMeter::with(30, 70),
        FakeBilling::unstarted(),
        &[("ROUTER_CONFIRM_RUN_CAP_PCT", "100")],
    );
    let h = run_headers("alice", "run-1");
    assert_eq!(
        confirm_with_token(&rig, &h, &step(0)).await.status,
        StatusCode::OK
    );
    for n in 1..=3 {
        let r = send(&rig.router, chat(TOKEN, &h, &step(n))).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    }
    let r = send(&rig.router, chat(TOKEN, &h, &step(4))).await;
    assert_eq!(r.status, StatusCode::PAYMENT_REQUIRED);
    assert_eq!(r.json()["error"]["run_confirm_ended"], "exhausted");
}

#[tokio::test]
async fn the_default_total_is_half_of_the_balance_at_the_confirmation() {
    // 50 of 100 by default: the confirmed call holds 30 (under 50), so one more starts and
    // crosses the total (60); the third is asked.
    let rig = rig_with(TestMeter::with(30, 70), FakeBilling::unstarted(), &[]);
    let h = run_headers("alice", "run-1");
    assert_eq!(
        confirm_with_token(&rig, &h, &step(0)).await.status,
        StatusCode::OK
    );
    let crossing = send(&rig.router, chat(TOKEN, &h, &step(1))).await;
    assert_eq!(crossing.status, StatusCode::OK, "{}", crossing.body);
    let r = send(&rig.router, chat(TOKEN, &h, &step(2))).await;
    assert_eq!(r.status, StatusCode::PAYMENT_REQUIRED);
    assert_eq!(r.json()["error"]["run_confirm_ended"], "exhausted");
}

#[tokio::test]
async fn a_call_that_holds_more_than_half_the_balance_is_still_confirmed_once_per_run() {
    // Round 17: a wallet of 64 (thousands), calls that hold 29 and are charged 8, the default
    // total of half the balance (32). Every call used to be asked again because the charge of
    // the first (8) plus the hold of the next (29) is over 32.
    let rig = rig_with(
        TestMeter::charging(29, 35, 8),
        FakeBilling::unstarted(),
        &[],
    );
    let h = run_headers("alice", "run-1");
    let first = confirm_with_token(&rig, &h, &step(0)).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    // Spent 8, 16, 24 (all under 32): three more calls go through without asking.
    for n in 1..=3 {
        let r = send(&rig.router, chat(TOKEN, &h, &step(n))).await;
        assert_eq!(r.status, StatusCode::OK, "call {n}: {}", r.body);
        assert!(
            r.headers.contains_key("x-graphrt-run-confirmed"),
            "call {n}"
        );
    }
    // 32 spent: the run asks again, once.
    let r = send(&rig.router, chat(TOKEN, &h, &step(4))).await;
    assert_eq!(r.status, StatusCode::PAYMENT_REQUIRED);
    assert_eq!(r.json()["error"]["run_confirm_ended"], "exhausted");
}

#[tokio::test]
async fn a_run_id_is_no_pass_for_another_wallet_member_or_run_and_nothing_without_a_confirmation() {
    let rig = run_rig(&[]);
    // Nobody confirmed yet: a run id alone confirms nothing.
    let h = run_headers("alice", "run-1");
    let r = send(&rig.router, chat(TOKEN, &h, &step(0))).await;
    assert_eq!(r.status, StatusCode::PAYMENT_REQUIRED);
    assert_eq!(rig.mock.calls(), 0);
    assert_eq!(
        confirm_with_token(&rig, &h, &step(0)).await.status,
        StatusCode::OK
    );
    assert_eq!(rig.mock.calls(), 1);

    let refused = |label: &str, r: &Reply| {
        assert_eq!(
            r.status,
            StatusCode::PAYMENT_REQUIRED,
            "{label}: {}",
            r.body
        );
        assert_eq!(r.json()["error"]["code"], "confirm_required", "{label}");
    };
    // Another member of the same wallet, with the same run id.
    let bob = send(
        &rig.router,
        chat(TOKEN, &run_headers("bob", "run-1"), &step(1)),
    )
    .await;
    refused("another member", &bob);
    // The same member on another wallet, with the same run id.
    let other_wallet = send(
        &rig.router,
        chat(
            TOKEN,
            &[
                ("x-graphrt-team", "ws_other"),
                ("x-graphrt-actor", "alice"),
                ("x-graphrt-run-id", "run-1"),
            ],
            &step(1),
        ),
    )
    .await;
    refused("another wallet", &other_wallet);
    // Another run of the same member.
    let other_run = send(
        &rig.router,
        chat(TOKEN, &run_headers("alice", "run-2"), &step(1)),
    )
    .await;
    refused("another run", &other_run);
    // No run id at all.
    let none = send(&rig.router, chat(TOKEN, &team("alice"), &step(1))).await;
    refused("no run id", &none);
    assert!(
        none.json()["error"]["run_confirm"].is_null(),
        "no run id, no promise about the run"
    );
    assert_eq!(rig.mock.calls(), 1, "none of them reached the provider");
    // The run that was confirmed still goes on.
    let ok = send(&rig.router, chat(TOKEN, &h, &step(2))).await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.body);
}

#[tokio::test]
async fn the_bare_true_never_opens_an_allowance() {
    let rig = run_rig(&[]);
    let mut h = run_headers("alice", "run-1");
    h.push(("x-graphrt-confirm", "true"));
    assert_eq!(
        send(&rig.router, chat(TOKEN, &h, &step(0))).await.status,
        StatusCode::OK
    );
    let next = send(
        &rig.router,
        chat(TOKEN, &run_headers("alice", "run-1"), &step(1)),
    )
    .await;
    assert_eq!(next.status, StatusCode::PAYMENT_REQUIRED);
}

#[tokio::test]
async fn an_allowance_is_not_renewed_and_ends_with_its_time() {
    let rig = run_rig(&[("ROUTER_CONFIRM_RUN_TTL_SECS", "1")]);
    let h = run_headers("alice", "run-1");
    assert_eq!(
        confirm_with_token(&rig, &h, &step(0)).await.status,
        StatusCode::OK
    );
    assert_eq!(
        send(&rig.router, chat(TOKEN, &h, &step(1))).await.status,
        StatusCode::OK
    );
    tokio::time::sleep(std::time::Duration::from_millis(1_200)).await;
    let late = send(&rig.router, chat(TOKEN, &h, &step(2))).await;
    assert_eq!(late.status, StatusCode::PAYMENT_REQUIRED);
    assert_eq!(late.json()["error"]["run_confirm_ended"], "expired");
    // And the old token of that run does not come back either: a new one is needed.
    assert!(late.json()["error"]["confirm_token"].is_string());
}

#[tokio::test]
async fn confirming_each_call_still_works_when_runs_are_switched_off() {
    let rig = run_rig(&[("ROUTER_CONFIRM_RUN_TTL_SECS", "0")]);
    let h = run_headers("alice", "run-1");
    let r = send(&rig.router, chat(TOKEN, &h, &step(0))).await;
    assert!(r.json()["error"]["run_confirm"].is_null());
    let token = r.json()["error"]["confirm_token"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut with = h.clone();
    with.push(("x-graphrt-confirm", &token));
    let ok = send(&rig.router, chat(TOKEN, &with, &step(0))).await;
    assert_eq!(ok.status, StatusCode::OK);
    assert!(!ok.headers.contains_key("x-graphrt-run-confirmed"));
    let next = send(&rig.router, chat(TOKEN, &h, &step(1))).await;
    assert_eq!(next.status, StatusCode::PAYMENT_REQUIRED);
}

#[tokio::test]
async fn the_balance_never_goes_negative_inside_a_confirmed_run() {
    // Billing (the fake) refuses a hold the wallet cannot cover, whatever the run was confirmed for.
    let rig = billed_rig(&[("ROUTER_CONFIRM_RUN_CAP_PCT", "100")]).await;
    rig.billing.set_balance("team", "ws_acme", 10 * MB);
    let body = |n: u32| {
        chat_request(json!({"model": "mock-small", "max_tokens": 3_000,
            "messages": [{"role": "user", "content": format!("step {n}")}]}))
    };
    for _ in 0..4 {
        rig.mock.push(Script::Reply {
            pieces: vec!["big".into()],
            usage: Usage {
                input: 10,
                output: 3_000,
                ..Usage::default()
            },
            finish: FinishReason::Stop,
        });
    }
    let h = run_headers("alice", "run-1");
    assert_eq!(
        confirm_with_token(&rig, &h, &body(0)).await.status,
        StatusCode::OK
    );
    let mut refused = None;
    for n in 1..6 {
        let r = send(&rig.router, chat(TOKEN, &h, &body(n))).await;
        assert!(rig.billing.balance("team", "ws_acme") >= 0);
        if r.status != StatusCode::OK {
            refused = Some(r);
            break;
        }
    }
    let r = refused.expect("the wallet ran out and a call was refused");
    assert_eq!(r.status, StatusCode::PAYMENT_REQUIRED);
    assert_eq!(
        r.json()["error"]["code"],
        "insufficient_credit",
        "{}",
        r.body
    );
    assert!(rig.billing.balance("team", "ws_acme") >= 0);
}

#[allow(dead_code)]
fn _unused(_: MeterError) {}

// ------------------------------------------------------------------------ owner comes from collab

#[tokio::test]
async fn billing_is_told_the_owner_and_actor_collab_verified_never_the_headers() {
    let rig = billed_rig(&[]).await;
    rig.billing.set_balance("user", "acct_alice", 100_000 * MB);
    rig.billing.set_balance("team", "ws_acme", 100_000 * MB);
    rig.collab.person(
        "alice",
        "acct_alice",
        &[("ws_acme", TeamRole::Operator)],
        None,
    );

    // Personal: headers that name someone else are refused, a header that names herself is fine,
    // and the hold is for her.
    let theft = send(
        &rig.router,
        chat(
            "alice",
            &[("x-graphrt-user", "acct_bob")],
            &chat_request(json!({})),
        ),
    )
    .await;
    assert_eq!(theft.status, StatusCode::FORBIDDEN);
    assert_eq!(theft.json()["error"]["code"], "owner_mismatch");
    assert!(
        rig.billing.calls().is_empty(),
        "nothing reached billing for a stolen owner"
    );
    let own = send(
        &rig.router,
        chat(
            "alice",
            &[("x-graphrt-actor", "acct_mallory")],
            &chat_request(json!({})),
        ),
    )
    .await;
    assert_eq!(own.status, StatusCode::OK, "{}", own.body);
    let hold = rig
        .billing
        .calls()
        .into_iter()
        .find(|c| c.path == "/v1/holds")
        .unwrap()
        .body;
    assert_eq!(
        (
            hold["owner_kind"].as_str(),
            hold["owner_ref"].as_str(),
            hold["actor_account_id"].as_str()
        ),
        (Some("user"), Some("acct_alice"), Some("acct_alice"))
    );

    // Team: the actor is the account whatever x-graphrt-actor says, and a team she is not in
    // is not found.
    let calls_before = rig.billing.calls().len();
    let other = send(
        &rig.router,
        chat(
            "alice",
            &[("x-graphrt-team", "ws_other")],
            &chat_request(json!({})),
        ),
    )
    .await;
    assert_eq!(other.status, StatusCode::NOT_FOUND);
    assert_eq!(rig.billing.calls().len(), calls_before);
    let team = send(
        &rig.router,
        chat(
            "alice",
            &[
                ("x-graphrt-team", "ws_acme"),
                ("x-graphrt-actor", "acct_owner_of_acme"),
            ],
            &chat_request(json!({})),
        ),
    )
    .await;
    assert_eq!(team.status, StatusCode::OK, "{}", team.body);
    let hold = rig
        .billing
        .calls()
        .into_iter()
        .rfind(|c| c.path == "/v1/holds")
        .unwrap()
        .body;
    assert_eq!(
        (
            hold["owner_kind"].as_str(),
            hold["owner_ref"].as_str(),
            hold["actor_account_id"].as_str(),
            hold["context_team_id"].as_str()
        ),
        (
            Some("team"),
            Some("ws_acme"),
            Some("acct_alice"),
            Some("ws_acme")
        )
    );
}

#[tokio::test]
async fn an_account_token_is_never_taken_for_a_service_token_and_the_reverse_needs_no_collab() {
    let rig = billed_rig(&[]).await;
    rig.collab.person("alice", "acct_alice", &[], None);
    // The service token is not asked of collab; an account token is not a service token: it
    // gets no right to name an owner (see the test above).
    let svc = send(
        &rig.router,
        chat(
            TOKEN,
            &[("x-graphrt-user", "anyone")],
            &chat_request(json!({})),
        ),
    )
    .await;
    assert_ne!(svc.status, StatusCode::UNAUTHORIZED);
    let nobody = send(
        &rig.router,
        chat(
            "alice-without-collab-entry",
            &[("x-graphrt-user", "anyone")],
            &chat_request(json!({})),
        ),
    )
    .await;
    assert_eq!(nobody.status, StatusCode::UNAUTHORIZED);
}

// ------------------------------------------------------------- the numbers of the confirmation

#[tokio::test]
async fn the_confirmation_says_the_estimate_and_the_balance_in_credits_and_rupiah() {
    // Hold 60 credits, 40 left after it: the balance was 100 credits.
    let meter = TestMeter::with(60_000_000, 40_000_000);
    let rig = rig_with(meter, FakeBilling::unstarted(), &[]);
    let r = send(&rig.router, chat(TOKEN, &team("alice"), &big())).await;
    assert_eq!(r.status, StatusCode::PAYMENT_REQUIRED, "{}", r.body);
    let e = &r.json()["error"];
    assert_eq!(e["code"], "confirm_required");
    assert_eq!(e["estimate_credits_max"], 60);
    assert_eq!(e["estimate_idr_max"], 60);
    assert_eq!(e["balance_credits"], 100);
    assert_eq!(e["balance_idr"], 100);
    // There is no lower figure: the router does not know prices.
    assert!(e.get("estimate_credits_min").is_none());
    let message = e["message"].as_str().unwrap();
    assert!(
        message.contains("up to 60 credits (about Rp 60)"),
        "{message}"
    );
    assert!(message.contains("balance of 100 credits"), "{message}");
    // The token is still the end of the message.
    let token = e["confirm_token"].as_str().unwrap();
    assert_eq!(token_in_message(message), Some(token));
}

#[tokio::test]
async fn the_old_fields_and_the_prefix_of_the_confirmation_stay() {
    let meter = TestMeter::with(60_000_000, 40_000_000);
    let rig = rig_with(meter, FakeBilling::unstarted(), &[]);
    let r = send(&rig.router, chat(TOKEN, &team("alice"), &big())).await;
    let e = &r.json()["error"];
    assert_eq!(e["estimate_micro"], 60_000_000);
    assert_eq!(e["balance_micro"], 100_000_000);
    assert_eq!(e["threshold_pct"], 25);
    assert_eq!(e["type"], "billing_error");
    assert!(
        e["message"]
            .as_str()
            .unwrap()
            .starts_with("confirm_required: ")
    );
}

#[tokio::test]
async fn the_numbers_are_the_callers_own_wallet_and_hold_only() {
    // Two teams, two different wallets: each only ever sees its own numbers.
    for (held, after, est, bal) in [
        (60_000_000, 40_000_000, 60, 100),
        (9_000_000, 11_000_000, 9, 20),
    ] {
        let rig = rig_with(TestMeter::with(held, after), FakeBilling::unstarted(), &[]);
        let r = send(&rig.router, chat(TOKEN, &team("alice"), &big())).await;
        let e = &r.json()["error"];
        assert_eq!(e["estimate_credits_max"], est);
        assert_eq!(e["balance_credits"], bal);
        let text = r.body.to_string();
        let other = if est == 60 {
            "balance of 20 credits"
        } else {
            "balance of 100 credits"
        };
        assert!(!text.contains(other), "{text}");
    }
}
