#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
//! `ROUTER_IP_EXEMPT_KEYS`: a key staff chose is let past the per address limit, and only while it
//! is a key of a team, has a spending limit and is not revoked. Every other key, and a key the list
//! names but billing does not say all of that about, is limited by address as before. Billing is the
//! fake that follows the billing repo; no real provider is called.

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::billing_fake::{FakeBilling, SERVICE_TOKEN};
use common::config;
use graphrt_router::app::{AppState, app};
use graphrt_router::auth::{AccountVerifier, AuthError, Identity, TeamRole};
use graphrt_router::meter::{BillingMeter, BillingSettings};
use graphrt_router::provider::Registry;
use graphrt_router::provider::mock::MockProvider;
use serde_json::{Value, json};

const TEAM: &str = "ws_event";
/// The per address limit of these tests: 2 at once, then one a minute.
const BURST: usize = 2;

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

/// A router whose `ROUTER_IP_EXEMPT_KEYS` is `exempt`. The team owner signs in as `owner`.
fn rig(billing: FakeBilling, exempt: &[&str]) -> Rig {
    let collab = Arc::new(Collab::default());
    collab.people.lock().unwrap().insert(
        "owner".to_owned(),
        Identity {
            account_id: "acct_owner".to_owned(),
            roles: HashMap::from([(TEAM.to_owned(), TeamRole::Owner)]),
            expires_at: i64::MAX,
            team_scope: None,
        },
    );
    billing.set_balance("team", TEAM, 1_000_000_000_000);
    billing.set_balance("user", "acct_owner", 1_000_000_000_000);
    let list = exempt.join(",");
    let cfg = config(&[
        ("ROUTER_ENABLE_MOCK", "1"),
        ("ROUTER_IP_RATE_PER_MIN", "1"),
        ("ROUTER_IP_RATE_BURST", "2"),
        ("ROUTER_IP_EXEMPT_KEYS", list.as_str()),
    ]);
    let mut settings = BillingSettings::new(&billing.url, SERVICE_TOKEN);
    settings.retry_delay = std::time::Duration::from_millis(5);
    let meter = Arc::new(BillingMeter::new(settings).unwrap());
    let registry = Registry::new().with(Arc::new(MockProvider::new()));
    let state = AppState::new(registry, meter, &cfg).with_accounts(collab);
    Rig {
        router: app(state),
        billing,
    }
}

fn req(method: &str, uri: &str, token: &str, team: bool, body: Option<Value>) -> Request<Body> {
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"));
    if team {
        b = b.header("x-graphrt-team", TEAM);
    }
    match body {
        Some(v) => b
            .header("content-type", "application/json")
            .body(Body::from(v.to_string())),
        None => b.body(Body::empty()),
    }
    .unwrap()
}

async fn status(router: &Router, r: Request<Body>) -> StatusCode {
    use tower::ServiceExt;
    router.clone().oneshot(r).await.unwrap().status()
}

fn chat(token: &str) -> Request<Body> {
    req(
        "POST",
        "/v1/chat/completions",
        token,
        false,
        Some(json!({ "model": "mock-1", "messages": [{ "role": "user", "content": "hi" }] })),
    )
}

/// The statuses of `n` model calls with `key`, one after the other, from one address.
async fn calls(r: &Rig, key: &str, n: usize) -> Vec<StatusCode> {
    let mut out = Vec::new();
    for _ in 0..n {
        out.push(status(&r.router, chat(key)).await);
    }
    out
}

fn limited(statuses: &[StatusCode]) -> bool {
    statuses.contains(&StatusCode::TOO_MANY_REQUESTS)
}

fn all_ok(statuses: &[StatusCode]) -> bool {
    statuses.iter().all(|s| *s == StatusCode::OK)
}

#[tokio::test]
async fn a_listed_team_key_with_a_limit_is_past_the_address_limit() {
    let billing = FakeBilling::start().await;
    let (id, key) = billing.add_key("acct_owner", Some(TEAM));
    billing.set_key_daily_limit(&id, Some(1_000_000_000), 0);
    let r = rig(billing, &[&id]);
    let got = calls(&r, &key, BURST + 4).await;
    assert!(all_ok(&got), "{got:?}");
}

#[tokio::test]
async fn an_unlisted_key_and_an_unknown_key_are_still_limited_by_address() {
    let billing = FakeBilling::start().await;
    let (listed, _) = billing.add_key("acct_owner", Some(TEAM));
    let (other, other_key) = billing.add_key("acct_owner", Some(TEAM));
    billing.set_key_daily_limit(&listed, Some(1_000_000_000), 0);
    billing.set_key_daily_limit(&other, Some(1_000_000_000), 0);
    let r = rig(billing, &[&listed]);
    let got = calls(&r, &other_key, BURST + 2).await;
    assert!(
        limited(&got),
        "a team key with a limit, not in the list: {got:?}"
    );

    // A key billing does not know, from another address-less client: limited, and the router
    // never let it past without asking.
    let billing = FakeBilling::start().await;
    let (listed, _) = billing.add_key("acct_owner", Some(TEAM));
    let r = rig(billing, &[&listed]);
    let unknown = format!("grt_{}", "ab".repeat(32));
    let got = calls(&r, &unknown, BURST + 2).await;
    assert!(limited(&got), "an unknown key: {got:?}");
}

#[tokio::test]
async fn a_listed_key_without_a_limit_or_not_of_a_team_is_limited_by_address() {
    // No spending limit.
    let billing = FakeBilling::start().await;
    let (id, key) = billing.add_key("acct_owner", Some(TEAM));
    let r = rig(billing, &[&id]);
    let got = calls(&r, &key, BURST + 2).await;
    assert!(limited(&got), "no limit: {got:?}");

    // A personal key, with a limit.
    let billing = FakeBilling::start().await;
    let (id, key) = billing.add_key("acct_owner", None);
    billing.set_key_daily_limit(&id, Some(1_000_000_000), 0);
    let r = rig(billing, &[&id]);
    let got = calls(&r, &key, BURST + 2).await;
    assert!(limited(&got), "a personal key: {got:?}");
}

#[tokio::test]
async fn taking_the_limit_off_ends_the_exemption() {
    let billing = FakeBilling::start().await;
    let (id, key) = billing.add_key("acct_owner", Some(TEAM));
    billing.set_key_daily_limit(&id, Some(1_000_000_000), 0);
    let r = rig(billing, &[&id]);
    let got = calls(&r, &key, BURST + 2).await;
    assert!(all_ok(&got), "{got:?}");

    // The team owner takes the limits off through the console (this router forgets the keys it
    // knew at once; another router task within KEY_TTL).
    let off = status(
        &r.router,
        req(
            "PUT",
            &format!("/v1/keys/{id}/limits"),
            "owner",
            true,
            Some(json!({})),
        ),
    )
    .await;
    assert_eq!(off, StatusCode::OK);
    let got = calls(&r, &key, 2).await;
    assert!(
        limited(&got),
        "the address allowance was used up already: {got:?}"
    );
}

#[tokio::test]
async fn revoking_the_key_ends_the_exemption() {
    let billing = FakeBilling::start().await;
    let (id, key) = billing.add_key("acct_owner", Some(TEAM));
    billing.set_key_daily_limit(&id, Some(1_000_000_000), 0);
    let r = rig(billing, &[&id]);
    assert!(all_ok(&calls(&r, &key, BURST + 2).await));

    let gone = status(
        &r.router,
        req("DELETE", &format!("/v1/keys/{id}"), "owner", true, None),
    )
    .await;
    assert_eq!(gone, StatusCode::NO_CONTENT);
    // Revoked: by address (the allowance is used up) or as no key at all, never let through.
    let got = calls(&r, &key, 2).await;
    assert!(
        got.iter()
            .all(|s| *s == StatusCode::TOO_MANY_REQUESTS || *s == StatusCode::UNAUTHORIZED),
        "{got:?}"
    );
    // Revoked behind the router's back (in billing, by HQ): once the cache is gone it is no key.
    let billing = FakeBilling::start().await;
    let (id, key) = billing.add_key("acct_owner", Some(TEAM));
    billing.set_key_daily_limit(&id, Some(1_000_000_000), 0);
    billing.revoke(&id);
    let r = rig(billing, &[&id]);
    let got = calls(&r, &key, 1).await;
    assert_eq!(got, vec![StatusCode::UNAUTHORIZED]);
}

/// An older billing answers `keys/verify` without `has_limit`: the router reads that as no limit
/// and lets nobody past the address limit. (An older router reads the new answer and ignores the
/// field: the fake's answer with it is what every other test of this repo already sends.)
#[tokio::test]
async fn a_billing_without_has_limit_exempts_nobody() {
    let billing = FakeBilling::start().await;
    let (id, key) = billing.add_key("acct_owner", Some(TEAM));
    billing.set_key_daily_limit(&id, Some(1_000_000_000), 0);
    billing.forget_has_limit();
    let r = rig(billing, &[&id]);
    let got = calls(&r, &key, BURST + 2).await;
    assert!(limited(&got), "{got:?}");
    let _ = &r.billing;
}

/// The default: an empty list, every key by address, as before.
#[tokio::test]
async fn with_no_list_every_key_is_limited_by_address() {
    let billing = FakeBilling::start().await;
    let (id, key) = billing.add_key("acct_owner", Some(TEAM));
    billing.set_key_daily_limit(&id, Some(1_000_000_000), 0);
    let r = rig(billing, &[]);
    let got = calls(&r, &key, BURST + 2).await;
    assert!(limited(&got), "{got:?}");
}
