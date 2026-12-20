#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
//! Usage per platform key (billing's `docs/platform-key-usage.md`): the commit of a hold names the
//! platform key the answering call used (`platform_key_id`), only when that key came from
//! billing. After a failover between keys it is the key that answered. A fake billing over real
//! HTTP and two mock providers; no paid call anywhere.

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use common::billing_fake::{Call, FakeBilling, HoldStatus, SERVICE_TOKEN};
use common::*;
use graphrt_router::meter::{BillingMeter, BillingSettings};
use graphrt_router::platform_keys::{KeyRing, KeySet};
use graphrt_router::provider::Registry;
use graphrt_router::provider::breaker::BreakerSettings;
use graphrt_router::provider::fallback::FallbackSettings;
use graphrt_router::provider::mock::{MockFailure, MockProvider};
use graphrt_router::routing::{Planner, RoutingStore};
use serde_json::{Value, json};

const A1: &str = "0f8e3c1a-7f2b-4d55-9a51-3b8a3f0c2d11";
const A2: &str = "6b1d2e4f-0a9c-4e7b-8d3f-2c5a7e9b1f40";
const B1: &str = "c3a9f7e2-5d1b-4b8e-a6c4-9e2f0d7b3a58";

struct Rig {
    router: Router,
    alpha: MockProvider,
    beta: MockProvider,
    ring: Arc<KeyRing>,
    billing: FakeBilling,
}

async fn rig() -> Rig {
    rig_with(true).await
}

/// `alpha_env`: whether the router has alpha's environment key, the last try after its platform
/// keys.
async fn rig_with(alpha_env: bool) -> Rig {
    let billing = FakeBilling::start().await;
    billing.set_balance("user", "alice", 100_000_000);
    let mut settings = BillingSettings::new(&billing.url, SERVICE_TOKEN);
    settings.retry_delay = Duration::from_millis(5);
    settings.timeout = Duration::from_secs(2);
    let meter = BillingMeter::new(settings).expect("client builds");

    let mut alpha = MockProvider::with_identity("alpha", "alpha-");
    if !alpha_env {
        alpha = alpha.without_env_key();
    }
    let beta = MockProvider::with_identity("beta", "beta-");
    let registry = Registry::new()
        .with(Arc::new(alpha.clone()))
        .with(Arc::new(beta.clone()));
    let limits = [
        ("ROUTER_RATE_PER_MIN", "10000"),
        ("ROUTER_RATE_BURST", "10000"),
        ("ROUTER_IP_RATE_PER_MIN", "10000"),
        ("ROUTER_IP_RATE_BURST", "10000"),
    ];
    let state = graphrt_router::app::AppState::new(registry, Arc::new(meter), &config(&limits))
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
    Rig {
        router: graphrt_router::app::app(state),
        alpha,
        beta,
        ring,
        billing,
    }
}

/// The secret value of a fake key. Long and odd, so it is easy to look for.
fn value_of(id: &str) -> String {
    format!("sk-SECRET-{}-9f3c71", &id[..8])
}

fn key(id: &str, provider: &str, weight: u64) -> Value {
    json!({
        "id": id,
        "provider": provider,
        "label": format!("{provider}-{}", &id[..4]),
        "weight": weight,
        "api_key": value_of(id),
    })
}

/// Billing's answer to `GET /v1/service/platform-keys`, put in use as the refresh task would.
fn install(ring: &KeyRing, keys: Vec<Value>) {
    let set = KeySet::from_json(&json!({"revision": "rev1", "keys": keys})).expect("a list");
    ring.install(set);
}

fn request(stream: bool) -> Value {
    auto_request(json!({"stream": stream}))
}

async fn routed(r: &Rig, stream: bool) -> Reply {
    let res = send(
        &r.router,
        post(
            &request(stream),
            &[("x-graphrt-user", "alice"), ("x-graphrt-task", "extract")],
        ),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.body);
    res
}

/// The commit calls billing has seen, waiting for `n` of them (a stream commits after its end,
/// in its own task).
async fn commits(billing: &FakeBilling, n: usize) -> Vec<Call> {
    for _ in 0..200 {
        let seen: Vec<Call> = billing
            .calls()
            .into_iter()
            .filter(|c| c.path.ends_with("/commit"))
            .collect();
        if seen.len() >= n {
            return seen;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("billing never saw {n} commits: {:?}", billing.calls());
}

fn no_secret(calls: &[Call]) {
    for c in calls {
        let body = c.body.to_string();
        assert!(!body.contains("SECRET"), "no key value to billing: {body}");
    }
}

#[tokio::test]
async fn the_key_that_answered_is_committed_not_the_one_refused_before_it() {
    let r = rig().await;
    // a1 is nearly always picked first, and is refused: a2 of the same provider answers.
    install(&r.ring, vec![key(A1, "alpha", 1000), key(A2, "alpha", 1)]);
    r.alpha.fail_key(&value_of(A1), Some(MockFailure::Auth));
    let mut n = 0;
    while !r.alpha.keys().contains(&Some(value_of(A1))) {
        assert!(n < 5, "a1 is tried at some point");
        let res = routed(&r, false).await;
        assert_eq!(res.json()["model"], "alpha-lite");
        n += 1;
    }
    let calls = commits(&r.billing, n).await;
    assert_eq!(calls.len(), n);
    for c in &calls {
        assert_eq!(c.body["platform_key_id"], A2, "{}", c.body);
        assert!(c.body.get("served_by").is_none(), "no fallback of provider");
    }
    assert_eq!(r.beta.calls(), 0);
    assert!(
        r.billing
            .holds()
            .iter()
            .all(|h| h.status == HoldStatus::Committed)
    );
    no_secret(&calls);
}

#[tokio::test]
async fn a_stream_commits_the_key_that_answered() {
    let r = rig().await;
    install(&r.ring, vec![key(A1, "alpha", 1000), key(A2, "alpha", 1)]);
    r.alpha
        .fail_key(&value_of(A1), Some(MockFailure::RateLimited));
    let mut n = 0;
    while !r.alpha.keys().contains(&Some(value_of(A1))) {
        assert!(n < 5, "a1 is tried at some point");
        let res = routed(&r, true).await;
        assert!(res.body.contains("[DONE]"), "{}", res.body);
        n += 1;
    }
    let calls = commits(&r.billing, n).await;
    for c in &calls {
        assert_eq!(c.body["platform_key_id"], A2, "{}", c.body);
    }
    no_secret(&calls);
}

#[tokio::test]
async fn after_a_fallback_the_backup_providers_key_is_committed() {
    let r = rig_with(false).await;
    install(&r.ring, vec![key(A1, "alpha", 1), key(B1, "beta", 1)]);
    r.alpha.fail_key(&value_of(A1), Some(MockFailure::Billing));
    let res = routed(&r, false).await;
    assert_eq!(res.json()["model"], "beta-lite");
    let calls = commits(&r.billing, 1).await;
    let body = &calls[0].body;
    assert_eq!(body["served_by"]["provider"], "beta", "{body}");
    assert_eq!(body["platform_key_id"], B1, "{body}");
    no_secret(&calls);
}

#[tokio::test]
async fn a_backup_on_its_environment_key_commits_no_key() {
    let r = rig_with(false).await;
    // Only alpha has platform keys and no environment key; its key is out, beta answers with its
    // environment key.
    install(&r.ring, vec![key(A1, "alpha", 1)]);
    r.alpha.fail_key(&value_of(A1), Some(MockFailure::Auth));
    let res = routed(&r, false).await;
    assert_eq!(res.json()["model"], "beta-lite");
    assert_eq!(r.beta.keys(), [None]);
    let calls = commits(&r.billing, 1).await;
    let body = &calls[0].body;
    assert_eq!(body["served_by"]["provider"], "beta", "{body}");
    assert!(
        body.get("platform_key_id").is_none(),
        "the refused alpha key is not the one that answered: {body}"
    );
}

#[tokio::test]
async fn an_environment_key_commits_no_key() {
    let r = rig().await;
    let res = routed(&r, false).await;
    assert_eq!(res.json()["model"], "alpha-lite");
    assert_eq!(r.alpha.keys(), [None]);
    let calls = commits(&r.billing, 1).await;
    assert!(
        calls[0].body.get("platform_key_id").is_none(),
        "{}",
        calls[0].body
    );
}

#[tokio::test]
async fn an_id_that_is_not_a_uuid_is_left_out_and_the_commit_goes_through() {
    let r = rig().await;
    install(
        &r.ring,
        vec![json!({
            "id": "not-a-uuid",
            "provider": "alpha",
            "label": "alpha-odd",
            "weight": 1,
            "api_key": "sk-SECRET-odd-9f3c71",
        })],
    );
    let res = routed(&r, false).await;
    assert_eq!(res.json()["model"], "alpha-lite");
    assert_eq!(r.alpha.keys(), [Some("sk-SECRET-odd-9f3c71".to_owned())]);
    let calls = commits(&r.billing, 1).await;
    assert!(
        calls[0].body.get("platform_key_id").is_none(),
        "{}",
        calls[0].body
    );
    assert_eq!(r.billing.holds()[0].status, HoldStatus::Committed);
}

#[tokio::test]
async fn an_id_in_another_form_is_sent_in_the_usual_one() {
    let r = rig().await;
    let upper = A2.to_uppercase();
    install(&r.ring, vec![key(&upper, "alpha", 1)]);
    routed(&r, false).await;
    let calls = commits(&r.billing, 1).await;
    assert_eq!(calls[0].body["platform_key_id"], A2, "{}", calls[0].body);
}

#[tokio::test]
async fn the_providers_environment_key_after_its_platform_keys_commits_no_key() {
    let r = rig().await;
    install(&r.ring, vec![key(A1, "alpha", 1)]);
    r.alpha.fail_key(&value_of(A1), Some(MockFailure::Auth));
    let res = routed(&r, false).await;
    assert_eq!(
        res.json()["model"],
        "alpha-lite",
        "alpha's environment key answered"
    );
    assert_eq!(r.alpha.keys(), [Some(value_of(A1)), None]);
    assert_eq!(r.beta.calls(), 0);
    let calls = commits(&r.billing, 1).await;
    let body = &calls[0].body;
    assert!(body.get("served_by").is_none(), "{body}");
    assert!(body.get("platform_key_id").is_none(), "{body}");
}
