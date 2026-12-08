#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
//! Account tokens (confirmed by collab), roles for team credit, and rate limits.

mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::*;
use graphrt_router::app::{AppState, app};
use graphrt_router::auth::{AccountVerifier, AuthError, Identity, TeamRole};
use graphrt_router::provider::Registry;
use graphrt_router::provider::mock::MockProvider;
use serde_json::json;

/// Collab in a box. Counts how often it was asked.
#[derive(Default)]
struct FakeCollab {
    answers: Mutex<HashMap<String, Result<Identity, AuthError>>>,
    calls: AtomicUsize,
}

impl FakeCollab {
    fn person(&self, token: &str, account: &str, roles: &[(&str, TeamRole)]) {
        let who = Identity {
            account_id: account.into(),
            roles: roles.iter().map(|(t, r)| ((*t).to_owned(), *r)).collect(),
            expires_at: i64::MAX,
            team_scope: None,
        };
        self.answers.lock().unwrap().insert(token.into(), Ok(who));
    }

    fn scoped(&self, token: &str, account: &str, roles: &[(&str, TeamRole)], scope: &str) {
        self.person(token, account, roles);
        if let Some(Ok(who)) = self.answers.lock().unwrap().get_mut(token) {
            who.team_scope = Some(scope.to_owned());
        }
    }

    fn fail(&self, token: &str, err: AuthError) {
        self.answers.lock().unwrap().insert(token.into(), Err(err));
    }
}

#[async_trait]
impl AccountVerifier for FakeCollab {
    async fn verify(&self, token: &str) -> Result<Identity, AuthError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.answers
            .lock()
            .unwrap()
            .get(token)
            .cloned()
            .unwrap_or(Err(AuthError::Unauthorized("token_rejected")))
    }
}

struct Rig {
    router: Router,
    meter: Arc<TestMeter>,
    collab: Arc<FakeCollab>,
}

fn rig(extra: &[(&str, &str)]) -> Rig {
    let meter = TestMeter::new();
    let collab = Arc::new(FakeCollab::default());
    let registry = Registry::new().with(Arc::new(MockProvider::new()));
    let cfg = config(extra);
    let router = app(AppState::new(registry, meter.clone(), &cfg).with_accounts(collab.clone()));
    Rig {
        router,
        meter,
        collab,
    }
}

fn chat(token: Option<&str>, headers: &[(&str, &str)]) -> Request<Body> {
    let mut req = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("content-type", "application/json");
    if let Some(t) = token {
        req = req.header("authorization", format!("Bearer {t}"));
    }
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    req.body(Body::from(chat_request(json!({})).to_string()))
        .unwrap()
}

fn reserved_owner(rig: &Rig) -> Option<(String, String, String)> {
    rig.meter.events().into_iter().find_map(|e| match e {
        Event::Reserve {
            owner_kind,
            owner_ref,
            actor,
            ..
        } => Some((owner_kind.to_owned(), owner_ref, actor)),
        _ => None,
    })
}

#[tokio::test]
async fn an_account_token_spends_its_own_personal_credit() {
    let rig = rig(&[]);
    rig.collab.person("alice-token", "acct_alice", &[]);
    let r = send(&rig.router, chat(Some("alice-token"), &[])).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(
        reserved_owner(&rig),
        Some(("user".into(), "acct_alice".into(), "acct_alice".into()))
    );
}

#[tokio::test]
async fn an_account_cannot_spend_someone_elses_credit() {
    let rig = rig(&[]);
    rig.collab.person(
        "alice-token",
        "acct_alice",
        &[("ws_acme", TeamRole::Operator)],
    );
    let r = send(
        &rig.router,
        chat(Some("alice-token"), &[("x-graphrt-user", "acct_bob")]),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(r.json()["error"]["code"], "owner_mismatch");
    // Not a team she is not in either.
    let r = send(
        &rig.router,
        chat(Some("alice-token"), &[("x-graphrt-team", "ws_other")]),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(r.json()["error"]["code"], "team_not_found");
    assert!(rig.meter.events().is_empty(), "nothing was reserved");
}

#[tokio::test]
async fn team_credit_needs_the_operator_or_owner_role_and_the_actor_is_the_account() {
    let rig = rig(&[]);
    rig.collab
        .person("op", "acct_op", &[("ws_acme", TeamRole::Operator)]);
    rig.collab
        .person("owner", "acct_owner", &[("ws_acme", TeamRole::Owner)]);
    rig.collab
        .person("view", "acct_view", &[("ws_acme", TeamRole::Viewer)]);

    let denied = send(
        &rig.router,
        chat(Some("view"), &[("x-graphrt-team", "ws_acme")]),
    )
    .await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN);
    assert_eq!(denied.json()["error"]["code"], "viewer_cannot_call_models");
    assert!(rig.meter.events().is_empty());

    // The operator tries to blame someone else: the header is ignored.
    let ok = send(
        &rig.router,
        chat(
            Some("op"),
            &[
                ("x-graphrt-team", "ws_acme"),
                ("x-graphrt-actor", "acct_owner"),
            ],
        ),
    )
    .await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.body);
    assert_eq!(
        reserved_owner(&rig),
        Some(("team".into(), "ws_acme".into(), "acct_op".into()))
    );

    let owner = send(
        &rig.router,
        chat(Some("owner"), &[("x-graphrt-team", "ws_acme")]),
    )
    .await;
    assert_eq!(owner.status, StatusCode::OK);

    let both = send(
        &rig.router,
        chat(
            Some("owner"),
            &[
                ("x-graphrt-team", "ws_acme"),
                ("x-graphrt-user", "acct_owner"),
            ],
        ),
    )
    .await;
    assert_eq!(both.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn bad_tokens_are_refused_and_a_collab_outage_fails_closed() {
    let rig = rig(&[]);
    rig.collab.fail("down", AuthError::Unavailable);
    rig.collab
        .fail("old", AuthError::Unauthorized("token_expired"));
    for (token, status, code) in [
        (None, StatusCode::UNAUTHORIZED, "invalid_token"),
        (Some(""), StatusCode::UNAUTHORIZED, "invalid_token"),
        (
            Some("who-is-this"),
            StatusCode::UNAUTHORIZED,
            "invalid_token",
        ),
        (Some("old"), StatusCode::UNAUTHORIZED, "invalid_token"),
        (
            Some("down"),
            StatusCode::SERVICE_UNAVAILABLE,
            "identity_unavailable",
        ),
    ] {
        let r = send(&rig.router, chat(token, &[])).await;
        assert_eq!(
            (
                r.status,
                r.json()["error"]["code"].as_str().unwrap().to_owned()
            ),
            (status, code.to_owned()),
            "{token:?}"
        );
    }
    assert!(rig.meter.events().is_empty());
}

#[tokio::test]
async fn without_collab_an_account_token_is_just_a_wrong_token() {
    let meter = TestMeter::new();
    let registry = Registry::new().with(Arc::new(MockProvider::new()));
    let router = app(AppState::new(registry, meter.clone(), &config(&[])));
    let r = send(&router, chat(Some("gca1.e30.sig"), &[])).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_service_token_still_names_its_own_owner_and_actor() {
    let rig = rig(&[]);
    let r = send(
        &rig.router,
        chat(
            Some(TOKEN),
            &[("x-graphrt-team", "ws_acme"), ("x-graphrt-actor", "acct_x")],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(
        reserved_owner(&rig),
        Some(("team".into(), "ws_acme".into(), "acct_x".into()))
    );
    assert_eq!(
        rig.collab.calls.load(Ordering::SeqCst),
        0,
        "collab is not asked for a service token"
    );
}

#[tokio::test]
async fn each_account_has_its_own_rate_limit() {
    // One request a second on average, burst of 2.
    let rig = rig(&[("ROUTER_RATE_PER_MIN", "60"), ("ROUTER_RATE_BURST", "2")]);
    rig.collab.person("a", "acct_a", &[]);
    rig.collab.person("b", "acct_b", &[]);
    assert_eq!(
        send(&rig.router, chat(Some("a"), &[])).await.status,
        StatusCode::OK
    );
    assert_eq!(
        send(&rig.router, chat(Some("a"), &[])).await.status,
        StatusCode::OK
    );
    let limited = send(&rig.router, chat(Some("a"), &[])).await;
    assert_eq!(limited.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(limited.json()["error"]["code"], "rate_limit_exceeded");
    assert!(limited.headers.get("retry-after").is_some());
    // Another account is not slowed down by it.
    assert_eq!(
        send(&rig.router, chat(Some("b"), &[])).await.status,
        StatusCode::OK
    );
    // And the limited call never reached the meter.
    let reserves = rig
        .meter
        .events()
        .iter()
        .filter(|e| matches!(e, Event::Reserve { .. }))
        .count();
    assert_eq!(reserves, 3);
}

#[tokio::test]
async fn a_service_is_limited_per_team_not_as_one_shared_token() {
    let rig = rig(&[
        ("ROUTER_TEAM_RATE_PER_MIN", "60"),
        ("ROUTER_TEAM_RATE_BURST", "1"),
    ]);
    let team = |t: &str| {
        chat(
            Some(TOKEN),
            &[("x-graphrt-team", t), ("x-graphrt-actor", "m1")],
        )
    };
    assert_eq!(send(&rig.router, team("ws_a")).await.status, StatusCode::OK);
    assert_eq!(
        send(&rig.router, team("ws_a")).await.status,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(send(&rig.router, team("ws_b")).await.status, StatusCode::OK);
}

#[tokio::test]
async fn addresses_of_one_ipv6_64_share_one_allowance() {
    let rig = rig(&[
        ("ROUTER_IP_RATE_PER_MIN", "60"),
        ("ROUTER_IP_RATE_BURST", "3"),
        ("ROUTER_CLIENT_IP_HEADER", "X-Client-Ip"),
    ]);
    // A client that changes its address on every call, all inside one /64, is still one client.
    for n in 0..3 {
        let ip = format!("2001:db8:1:2:{n:x}::1");
        let r = send(&rig.router, chat(Some("junk"), &[("x-client-ip", &ip)])).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    }
    let blocked = send(
        &rig.router,
        chat(Some("junk"), &[("x-client-ip", "2001:db8:1:2:ffff::9")]),
    )
    .await;
    assert_eq!(blocked.status, StatusCode::TOO_MANY_REQUESTS);
    // The next /64 is another network.
    let other = send(
        &rig.router,
        chat(Some("junk"), &[("x-client-ip", "2001:db8:1:3::1")]),
    )
    .await;
    assert_eq!(other.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn an_address_is_limited_before_any_token_is_looked_at() {
    let rig = rig(&[
        ("ROUTER_IP_RATE_PER_MIN", "60"),
        ("ROUTER_IP_RATE_BURST", "3"),
        ("ROUTER_CLIENT_IP_HEADER", "X-Client-Ip"),
    ]);
    rig.collab.person("good", "acct_a", &[]);
    // Junk tokens from one address use up its allowance and never reach collab beyond that.
    for _ in 0..3 {
        let r = send(
            &rig.router,
            chat(Some("junk"), &[("x-client-ip", "203.0.113.7")]),
        )
        .await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    }
    let blocked = send(
        &rig.router,
        chat(Some("good"), &[("x-client-ip", "203.0.113.7")]),
    )
    .await;
    assert_eq!(blocked.status, StatusCode::TOO_MANY_REQUESTS);
    // Junk repeats are answered from the short cache, not collab each time.
    assert_eq!(
        rig.collab.calls.load(Ordering::SeqCst),
        3,
        "the fake has no cache, so one call per allowed attempt"
    );
    // Another address is fine.
    let other = send(
        &rig.router,
        chat(Some("good"), &[("x-client-ip", "203.0.113.8")]),
    )
    .await;
    assert_eq!(other.status, StatusCode::OK);
    // A list from a proxy: the first entry is the client.
    let proxied = send(
        &rig.router,
        chat(Some("good"), &[("x-client-ip", "203.0.113.8, 10.0.0.1")]),
    )
    .await;
    assert_eq!(proxied.status, StatusCode::OK);
}

#[tokio::test]
async fn health_check_is_open_and_not_limited() {
    let rig = rig(&[
        ("ROUTER_IP_RATE_PER_MIN", "60"),
        ("ROUTER_IP_RATE_BURST", "1"),
    ]);
    for _ in 0..5 {
        let req = Request::builder()
            .uri("/healthz")
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(&rig.router, req).await.status, StatusCode::OK);
    }
}

#[tokio::test]
async fn a_scoped_token_spends_its_scope_team_not_the_personal_wallet() {
    let rig = rig(&[]);
    rig.collab.scoped(
        "scoped",
        "acct_op",
        &[("ws_a", TeamRole::Operator), ("ws_b", TeamRole::Operator)],
        "ws_a",
    );

    // No header: the team of the scope, never the personal wallet.
    let r = send(&rig.router, chat(Some("scoped"), &[])).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(
        reserved_owner(&rig),
        Some(("team".into(), "ws_a".into(), "acct_op".into()))
    );

    // The header agreeing with the scope is fine.
    let r = send(
        &rig.router,
        chat(Some("scoped"), &[("x-graphrt-team", "ws_a")]),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
}

#[tokio::test]
async fn a_scoped_token_cannot_reach_another_team_or_the_personal_wallet() {
    let rig = rig(&[]);
    rig.collab.scoped(
        "scoped",
        "acct_op",
        &[("ws_a", TeamRole::Operator), ("ws_b", TeamRole::Operator)],
        "ws_a",
    );

    // The account is an operator of ws_b too, but this token is scoped to ws_a.
    let r = send(
        &rig.router,
        chat(Some("scoped"), &[("x-graphrt-team", "ws_b")]),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.json()["error"]["code"], "ambiguous_team");

    // Naming the personal wallet does not get around it.
    let r = send(
        &rig.router,
        chat(Some("scoped"), &[("x-graphrt-user", "acct_op")]),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.json()["error"]["code"], "ambiguous_owner");

    assert!(rig.meter.events().is_empty(), "nothing was reserved");
}

#[tokio::test]
async fn a_scoped_token_of_a_viewer_or_a_stranger_is_refused() {
    let rig = rig(&[]);
    rig.collab
        .scoped("view", "acct_v", &[("ws_a", TeamRole::Viewer)], "ws_a");
    rig.collab.scoped("out", "acct_o", &[], "ws_a");
    let r = send(&rig.router, chat(Some("view"), &[])).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = send(&rig.router, chat(Some("out"), &[])).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert!(rig.meter.events().is_empty());
}
