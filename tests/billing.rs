#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
//! The router against a billing service over real HTTP (an in-memory fake that follows the
//! contract) and the mock provider.

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use common::billing_fake::{FakeBilling, HoldStatus, SERVICE_TOKEN};
use common::*;
use graphrt_router::meter::{BillingMeter, BillingSettings};
use graphrt_router::provider::mock::{MockFailure, MockProvider, Script};
use graphrt_router::provider::{FinishReason, Registry, Usage};
use serde_json::json;

const BALANCE: i64 = 100_000_000;

struct Rig {
    router: Router,
    mock: MockProvider,
    billing: FakeBilling,
}

fn settings(url: &str, token: &str) -> BillingSettings {
    let mut s = BillingSettings::new(url, token);
    s.retry_delay = Duration::from_millis(5);
    s.timeout = Duration::from_secs(2);
    s
}

async fn rig() -> Rig {
    let billing = FakeBilling::start().await;
    billing.set_balance("user", "alice", BALANCE);
    billing.set_balance("team", "ws_acme", BALANCE);
    rig_with(billing, SERVICE_TOKEN).await
}

async fn rig_with(billing: FakeBilling, token: &str) -> Rig {
    let meter = BillingMeter::new(settings(&billing.url, token)).expect("client builds");
    let mock = MockProvider::new();
    let registry = Registry::new().with(Arc::new(mock.clone()));
    let router = router_with(
        registry,
        Arc::new(meter),
        &config(&[("ROUTER_COMMIT_RETRY_DELAYS_MS", "20,20,20")]),
    );
    Rig {
        router,
        mock,
        billing,
    }
}

fn usage(input: u64, output: u64) -> Usage {
    Usage {
        input,
        output,
        ..Usage::default()
    }
}

fn reply(input: u64, output: u64) -> Script {
    Script::Reply {
        pieces: vec!["hello".into()],
        usage: usage(input, output),
        finish: FinishReason::Stop,
    }
}

fn alice() -> [(&'static str, &'static str); 1] {
    [("x-graphrt-user", "alice")]
}

// hold 116_000 (16 estimated input: chars * 0,5 + framing, plus 20 percent; + 100 max output, 1000 micro each in the fake),
// charge for 10 in + 5 out = 10_000 + 25_000.
const CHARGE: i64 = 35_000;

#[tokio::test]
async fn hold_then_provider_then_commit_and_balance_drops_by_usage() {
    let r = rig().await;
    r.mock.push(reply(10, 5));
    let res = send(
        &r.router,
        post(&chat_request(json!({"max_tokens": 100})), &alice()),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(r.billing.balance("user", "alice"), BALANCE - CHARGE);
    assert_eq!(r.billing.available("user", "alice"), BALANCE - CHARGE);
    assert_eq!(
        res.headers["x-graphrt-balance"],
        (BALANCE - CHARGE).to_string().as_str()
    );

    let calls = r.billing.calls();
    assert_eq!(calls.len(), 2);
    assert!(calls[0].path.ends_with("/v1/holds"));
    assert!(calls[1].path.ends_with("/commit"));
    // The hold is a token estimate: the router never sends an amount.
    let hold = &calls[0].body;
    assert_eq!(hold["owner_kind"], "user");
    assert_eq!(hold["owner_ref"], "alice");
    assert_eq!(hold["actor_account_id"], "alice");
    assert_eq!(hold["estimate"]["provider"], "mock");
    assert_eq!(hold["estimate"]["model"], "mock-small");
    assert_eq!(hold["estimate"]["max_output_tokens"], 100);
    assert!(hold.get("amount").is_none());
    // A service token without a team: a Studio server.
    assert_eq!(hold["source"], "studio");
    assert!(calls[0].key.starts_with("hold:req_"));
    assert!(calls[1].key.starts_with("commit:req_"));
    let tokens = &calls[1].body["primary"]["tokens"];
    assert_eq!(
        *tokens,
        json!({"input": 10, "output": 5, "cache_read": 0, "cache_write": 0, "reasoning": 0})
    );
    assert_eq!(calls[1].body["outcome"], "ok");
}

#[tokio::test]
async fn team_request_names_team_and_actor() {
    let r = rig().await;
    let res = send(
        &r.router,
        post(
            &chat_request(json!({})),
            &[("x-graphrt-team", "ws_acme"), ("x-graphrt-actor", "acct-9")],
        ),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.body);
    let hold = &r.billing.calls()[0].body;
    assert_eq!(hold["owner_kind"], "team");
    assert_eq!(hold["owner_ref"], "ws_acme");
    assert_eq!(hold["actor_account_id"], "acct-9");
    assert_eq!(hold["context_team_id"], "ws_acme");
    assert!(r.billing.balance("team", "ws_acme") < BALANCE);
    assert_eq!(
        r.billing.balance("user", "alice"),
        BALANCE,
        "the personal wallet is untouched"
    );
}

#[tokio::test]
async fn not_enough_credit_is_402_and_the_provider_is_never_called() {
    let r = rig().await;
    r.billing.set_balance("user", "poor", 50_000);
    let res = send(
        &r.router,
        post(
            &chat_request(json!({"max_tokens": 100})),
            &[("x-graphrt-user", "poor")],
        ),
    )
    .await;
    assert_eq!(res.status, 402);
    let e = &res.json()["error"];
    assert_eq!(e["code"], "insufficient_credit");
    assert_eq!(e["resumable"], true);
    assert_eq!(e["requested_micro"], 116_000);
    assert_eq!(e["available_micro"], 50_000);
    assert_eq!(r.mock.calls(), 0);
    assert_eq!(
        r.billing.calls().len(),
        1,
        "no commit or release for a refused hold"
    );
}

#[tokio::test]
async fn trial_wallet_limit_is_402_without_resume() {
    let r = rig().await;
    r.billing.set_trial_limit(100_000);
    let res = send(
        &r.router,
        post(&chat_request(json!({"max_tokens": 100})), &alice()),
    )
    .await;
    assert_eq!(res.status, 402);
    assert_eq!(res.json()["error"]["code"], "trial_hold_limit_exceeded");
    assert_eq!(res.json()["error"]["resumable"], false);
    assert_eq!(res.json()["error"]["limit_micro"], 100_000);
}

#[tokio::test]
async fn unpriced_model_is_404_and_nothing_is_held() {
    let r = rig().await;
    let res = send(
        &r.router,
        post(&chat_request(json!({"model": "mock-unpriced"})), &alice()),
    )
    .await;
    assert_eq!(res.status, 404);
    assert_eq!(res.json()["error"]["code"], "model_not_available");
    assert_eq!(r.mock.calls(), 0);
}

#[tokio::test]
async fn provider_failure_releases_the_hold_and_the_balance_is_back() {
    let r = rig().await;
    // The router tries once more on the same provider before it gives up.
    r.mock.push(Script::FailEarly(MockFailure::Unavailable));
    r.mock.push(Script::FailEarly(MockFailure::Unavailable));
    let res = send(&r.router, post(&chat_request(json!({})), &alice())).await;
    assert_eq!(res.status, 502);
    assert_eq!(r.billing.balance("user", "alice"), BALANCE);
    assert_eq!(r.billing.available("user", "alice"), BALANCE);
    let holds = r.billing.holds();
    assert_eq!(holds.len(), 1);
    assert_eq!(holds[0].status, HoldStatus::Released);
    assert!(r.billing.calls()[1].key.starts_with("release:req_"));
}

#[tokio::test]
async fn expensive_request_is_released_and_asks_for_confirmation() {
    let r = rig().await;
    r.billing.set_balance("user", "alice", 300_000);
    let body = chat_request(json!({"max_tokens": 100}));
    let res = send(&r.router, post(&body, &alice())).await;
    assert_eq!(res.status, 402);
    let e = &res.json()["error"];
    assert_eq!(e["code"], "confirm_required");
    assert_eq!(e["estimate_micro"], 116_000);
    assert_eq!(e["balance_micro"], 300_000);
    assert_eq!(
        r.billing.available("user", "alice"),
        300_000,
        "the hold was given back"
    );
    assert_eq!(r.mock.calls(), 0);

    r.mock.push(reply(10, 5));
    let res = send(
        &r.router,
        post(
            &body,
            &[("x-graphrt-user", "alice"), ("x-graphrt-confirm", "true")],
        ),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(r.billing.balance("user", "alice"), 300_000 - CHARGE);
}

#[tokio::test]
async fn billing_down_means_503_and_no_provider_call() {
    let r = rig().await;
    // Every try of the hold fails.
    r.billing.fail("/v1/holds", 10, 500, false);
    let res = send(&r.router, post(&chat_request(json!({})), &alice())).await;
    assert_eq!(res.status, 503);
    assert_eq!(res.json()["error"]["code"], "billing_unavailable");
    assert_eq!(r.mock.calls(), 0);
    assert_eq!(r.billing.calls().len(), 3, "three tries");

    // Nothing listens at all.
    let meter = BillingMeter::new(settings("http://127.0.0.1:1", SERVICE_TOKEN)).expect("client");
    let registry = Registry::new().with(Arc::new(MockProvider::new()));
    let router = router_with(registry, Arc::new(meter), &config(&[]));
    let res = send(&router, post(&chat_request(json!({})), &alice())).await;
    assert_eq!(res.status, 503);
}

#[tokio::test]
async fn own_key_requests_never_touch_billing() {
    let r = rig().await;
    let res = send(
        &r.router,
        post(
            &chat_request(json!({})),
            &[("x-graphrt-provider-key", "sk-mine")],
        ),
    )
    .await;
    assert_eq!(res.status, 200);
    assert!(r.billing.calls().is_empty());
    assert_eq!(r.billing.balance("user", "alice"), BALANCE);
}

#[tokio::test]
async fn a_wrong_service_token_is_a_billing_error_not_a_free_ride() {
    let billing = FakeBilling::start().await;
    billing.set_balance("user", "alice", BALANCE);
    let r = rig_with(billing, "wrong-token").await;
    let res = send(&r.router, post(&chat_request(json!({})), &alice())).await;
    assert_eq!(res.status, 502);
    assert_eq!(res.json()["error"]["code"], "billing_error");
    assert_eq!(r.mock.calls(), 0);
}

// --- idempotency and lost answers -----------------------------------------------------

#[tokio::test]
async fn a_commit_whose_answer_was_lost_is_retried_and_charged_once() {
    let r = rig().await;
    // The first commit is applied, then the answer is a 500. The retry replays it.
    r.billing.fail("commit", 1, 500, true);
    r.mock.push(reply(10, 5));
    let res = send(
        &r.router,
        post(&chat_request(json!({"max_tokens": 100})), &alice()),
    )
    .await;
    assert_eq!(res.status, 200);
    assert_eq!(
        r.billing.balance("user", "alice"),
        BALANCE - CHARGE,
        "charged once"
    );
    let commits: Vec<_> = r
        .billing
        .calls()
        .into_iter()
        .filter(|c| c.path.ends_with("/commit"))
        .collect();
    assert_eq!(commits.len(), 2);
    assert_eq!(
        commits[0].key, commits[1].key,
        "same idempotency key on the retry"
    );
}

/// Waits until `hold` (the first one) has this status, or the time is up.
async fn wait_for_hold(r: &Rig, status: HoldStatus) -> HoldStatus {
    for _ in 0..300 {
        let now = r.billing.holds()[0].status;
        if now == status {
            return now;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    r.billing.holds()[0].status
}

fn commit_keys(r: &Rig) -> Vec<String> {
    r.billing
        .calls()
        .into_iter()
        .filter(|c| c.path.ends_with("/commit"))
        .map(|c| c.key)
        .collect()
}

#[tokio::test]
async fn a_commit_lost_while_billing_is_down_is_retried_in_the_background_and_charged() {
    let r = rig().await;
    // The first round (3 tries) fails, the first background try fails, the next one works.
    r.billing.fail("commit", 4, 503, false);
    r.mock.push(reply(10, 5));
    let res = send(
        &r.router,
        post(&chat_request(json!({"max_tokens": 100})), &alice()),
    )
    .await;
    assert_eq!(res.status, 200, "the answer does not wait for billing");
    assert!(!res.headers.contains_key("x-graphrt-balance"));

    assert_eq!(
        wait_for_hold(&r, HoldStatus::Committed).await,
        HoldStatus::Committed,
        "the queued commit went through"
    );
    assert_eq!(r.billing.balance("user", "alice"), BALANCE - CHARGE);
    let keys = commit_keys(&r);
    assert_eq!(keys.len(), 5, "3 tries, then 2 background tries");
    assert!(
        keys.iter().all(|k| k == &keys[0]),
        "every try carries the same idempotency key: {keys:?}"
    );
}

#[tokio::test]
async fn a_commit_that_never_works_is_released_after_the_retries_so_the_credit_is_not_locked() {
    let r = rig().await;
    r.billing.fail("commit", 100, 500, false);
    r.mock.push(reply(10, 5));
    let res = send(
        &r.router,
        post(&chat_request(json!({"max_tokens": 100})), &alice()),
    )
    .await;
    assert_eq!(res.status, 200, "the user already has the answer");
    assert_eq!(
        r.billing.available("user", "alice"),
        BALANCE - 116_000,
        "while the retries run the credit is still held"
    );

    assert_eq!(
        wait_for_hold(&r, HoldStatus::Released).await,
        HoldStatus::Released,
        "after the last try the hold is released, not left for the 15 minute sweep"
    );
    assert_eq!(r.billing.available("user", "alice"), BALANCE);
    assert_eq!(r.billing.balance("user", "alice"), BALANCE);
    assert_eq!(commit_keys(&r).len(), 12, "3 tries in each of 4 rounds");
}

#[tokio::test]
async fn a_streamed_answer_whose_commit_is_lost_is_retried_too() {
    let r = rig().await;
    r.billing.fail("commit", 5, 503, false);
    r.mock.push(reply(10, 5));
    let res = send(
        &r.router,
        post(
            &chat_request(json!({"max_tokens": 100, "stream": true})),
            &alice(),
        ),
    )
    .await;
    assert_eq!(res.status, 200);
    assert_eq!(
        wait_for_hold(&r, HoldStatus::Committed).await,
        HoldStatus::Committed
    );
    assert_eq!(r.billing.balance("user", "alice"), BALANCE - CHARGE);
}

#[tokio::test]
async fn a_fixed_client_idempotency_key_never_gets_a_free_answer() {
    let r = rig().await;
    let headers = [
        ("x-graphrt-user", "alice"),
        ("idempotency-key", "client-retry-1"),
    ];
    let body = chat_request(json!({"max_tokens": 100}));
    r.mock.push(reply(10, 5));
    let first = send(&r.router, post(&body, &headers)).await;
    r.mock.push(reply(10, 5));
    let second = send(&r.router, post(&body, &headers)).await;
    assert_eq!((first.status.as_u16(), second.status.as_u16()), (200, 200));
    // Each request has a hold and a charge of its own: nothing is replayed for free.
    assert_eq!(r.billing.balance("user", "alice"), BALANCE - 2 * CHARGE);
    assert_eq!(r.billing.holds().len(), 2);
    let keys: Vec<_> = r.billing.calls().into_iter().map(|c| c.key).collect();
    assert_eq!(keys.len(), 4);
    assert!(
        keys.iter().all(|k| !k.contains("client-retry-1")),
        "the client key is not a billing key: {keys:?}"
    );
    assert_ne!(keys[0], keys[2], "a new hold key per request");
    assert_ne!(
        first.headers["x-request-id"], second.headers["x-request-id"],
        "the request id is made by the router"
    );
}

#[tokio::test]
async fn a_spent_hold_is_refused_before_the_provider_is_called() {
    use graphrt_router::meter::{
        CommitRequest, Meter, MeterError, OwnerKind, Principal, ReserveRequest,
    };
    // Billing answers 409 hold_not_open when a hold key comes back after the hold was used
    // (the fake behaves like billing). The meter reports a closed hold, which the router
    // turns into a refusal before any provider is called.
    let billing = FakeBilling::start().await;
    billing.set_balance("user", "alice", BALANCE);
    let meter = BillingMeter::new(settings(&billing.url, SERVICE_TOKEN)).expect("client builds");
    let req = ReserveRequest {
        principal: Principal {
            kind: OwnerKind::User,
            owner_ref: "alice".into(),
            actor: "alice".into(),
        },
        request_id: "fixed-id".into(),
        run_id: None,
        provider: "mock".into(),
        model: "mock-small".into(),
        input_tokens: 10,
        max_output_tokens: 100,
        attempt: 0,
        source: None,
        api_key_id: None,
    };
    let reservation = meter.reserve(&req).await.expect("first reserve");
    // No source: the field is left out, as for a billing that does not know it.
    assert!(billing.calls()[0].body.get("source").is_none());
    assert!(billing.calls()[0].body.get("api_key_id").is_none());
    // Still open: a lost answer can be asked for again.
    assert!(meter.reserve(&req).await.is_ok());
    meter
        .commit(
            &reservation,
            &CommitRequest {
                provider: "mock".into(),
                model: "mock-small".into(),
                usage: usage(10, 5),
                route_tier: None,
                served_by: None,
                outcome: "ok",
                usage_estimated: false,
                platform_key_id: None,
            },
        )
        .await
        .expect("commit");
    let replay = meter.reserve(&req).await;
    assert!(matches!(replay, Err(MeterError::HoldClosed)), "{replay:?}");
    assert_eq!(billing.holds().len(), 1);
}

// --- expiry ------------------------------------------------------------------------

#[tokio::test]
async fn hold_swept_before_commit_does_not_break_the_answer() {
    let r = rig().await;
    // The provider is slow; while it runs, billing expires the hold.
    r.mock.push(Script::Slow {
        pieces: vec!["late".into()],
        usage: usage(10, 5),
        gap: Duration::from_millis(150),
    });
    let billing = r.billing.clone();
    let sweeper = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        billing.expire_open_holds();
    });
    // Slow never finishes on its own, so use the non stream path (it sleeps once).
    let res = send(
        &r.router,
        post(&chat_request(json!({"max_tokens": 100})), &alice()),
    )
    .await;
    sweeper.await.expect("sweeper ends");
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(r.billing.holds()[0].status, HoldStatus::Expired);
    assert_eq!(
        r.billing.balance("user", "alice"),
        BALANCE,
        "an expired hold is not charged"
    );
    let commits = r
        .billing
        .calls()
        .into_iter()
        .filter(|c| c.path.ends_with("/commit"))
        .count();
    assert_eq!(commits, 1, "a closed hold is not retried");
}

// --- streams ------------------------------------------------------------------------

#[tokio::test]
async fn stream_commits_usage_and_final_chunk_has_the_balance() {
    let r = rig().await;
    r.mock.push(reply(10, 5));
    let body = chat_request(
        json!({"stream": true, "max_tokens": 100, "stream_options": {"include_usage": true}}),
    );
    let res = send(&r.router, post(&body, &alice())).await;
    assert_eq!(res.status, 200);
    assert_eq!(
        res.headers["x-graphrt-balance"],
        BALANCE.to_string().as_str()
    );
    let calls = r.billing.wait_for_calls(2).await;
    assert!(calls[1].path.ends_with("/commit"));
    assert_eq!(r.billing.balance("user", "alice"), BALANCE - CHARGE);
    let data = sse_data(&res.body);
    let usage_chunk: serde_json::Value = serde_json::from_str(&data[data.len() - 2]).unwrap();
    assert_eq!(usage_chunk["x_graphrt"]["balance_micro"], BALANCE - CHARGE);
}

#[tokio::test]
async fn stream_dropped_halfway_charges_what_was_produced() {
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    let r = rig().await;
    r.mock.push(Script::Slow {
        pieces: vec!["abcdefgh".into(); 50],
        usage: usage(10, 1),
        gap: Duration::from_millis(20),
    });
    let req = post(
        &chat_request(json!({"stream": true, "max_tokens": 100})),
        &alice(),
    );
    let res = r.router.clone().oneshot(req).await.expect("answers");
    let mut body = res.into_body();
    for _ in 0..3 {
        let f = body.frame().await.expect("frame").expect("ok");
        assert!(f.is_data());
    }
    drop(body);

    let calls = r.billing.wait_for_calls(2).await;
    assert!(
        calls[1].path.ends_with("/commit"),
        "{:?}",
        calls.iter().map(|c| &c.path).collect::<Vec<_>>()
    );
    assert_eq!(calls[1].body["outcome"], "client_disconnected+estimated");
    assert_eq!(calls[1].body["primary"]["tokens"]["input"], 10);
    let output = calls[1].body["primary"]["tokens"]["output"]
        .as_i64()
        .unwrap();
    assert!(output >= 2, "at least the text of two pieces: {output}");
    let holds = r.billing.holds();
    assert_eq!(holds[0].status, HoldStatus::Committed);
    assert!(r.mock.was_cancelled());
    assert_eq!(
        r.billing.balance("user", "alice"),
        BALANCE - holds[0].charged
    );
    assert!(
        holds[0].charged < 116_000,
        "less than the hold: only what was produced"
    );
}

#[tokio::test]
async fn client_gone_before_the_first_token_is_charged_for_the_input() {
    use tower::ServiceExt;

    // Whether the hang up is seen before or after the first event is a race; both must charge.
    for _ in 0..20 {
        let r = rig().await;
        r.mock.push(Script::Reply {
            pieces: vec!["abcdefgh".into(); 50],
            usage: usage(0, 0),
            finish: FinishReason::Stop,
        });
        let req = post(
            &chat_request(json!({"stream": true, "max_tokens": 100})),
            &alice(),
        );
        let res = r.router.clone().oneshot(req).await.expect("answers");
        drop(res);

        let calls = r.billing.wait_for_calls(2).await;
        assert!(
            calls[1].path.ends_with("/commit"),
            "{:?}",
            calls.iter().map(|c| &c.path).collect::<Vec<_>>()
        );
        assert_eq!(calls[1].body["outcome"], "client_disconnected+estimated");
        assert!(
            calls[1].body["primary"]["tokens"]["input"]
                .as_i64()
                .unwrap()
                > 0
        );
        let holds = r.billing.holds();
        assert_eq!(holds[0].status, HoldStatus::Committed);
        assert!(holds[0].charged > 0, "the input is not free");
        assert_eq!(
            r.billing.balance("user", "alice"),
            BALANCE - holds[0].charged
        );
    }
}

#[tokio::test]
async fn stream_that_breaks_before_any_token_releases_the_hold() {
    let r = rig().await;
    // The router tries once more on the same provider before it gives up.
    for _ in 0..2 {
        r.mock.push(Script::FailMidStream {
            pieces: vec![],
            usage: None,
            failure: MockFailure::Unavailable,
        });
    }
    let res = send(
        &r.router,
        post(&chat_request(json!({"stream": true})), &alice()),
    )
    .await;
    assert!(res.body.contains("provider_unavailable"));
    let calls = r.billing.wait_for_calls(2).await;
    assert!(calls[1].path.ends_with("/release"));
    assert_eq!(r.billing.available("user", "alice"), BALANCE);
}

#[tokio::test]
async fn stream_that_breaks_after_tokens_commits_a_partial_charge() {
    let r = rig().await;
    r.mock.push(Script::FailMidStream {
        pieces: vec!["twelve chars".into()],
        usage: Some(usage(10, 0)),
        failure: MockFailure::Unavailable,
    });
    let res = send(
        &r.router,
        post(
            &chat_request(json!({"stream": true, "max_tokens": 100})),
            &alice(),
        ),
    )
    .await;
    assert!(res.body.contains("provider_unavailable"));
    let calls = r.billing.wait_for_calls(2).await;
    assert_eq!(calls[1].body["outcome"], "partial+estimated");
    assert_eq!(calls[1].body["primary"]["tokens"]["output"], 3);
    assert_eq!(
        r.billing.balance("user", "alice"),
        BALANCE - (10 * 1000 + 3 * 5000)
    );
}

#[tokio::test]
async fn estimated_usage_is_marked_in_the_outcome() {
    let r = rig().await;
    r.mock.push(Script::Reply {
        pieces: vec!["12345678".into()],
        usage: Usage::default(),
        finish: FinishReason::Stop,
    });
    let res = send(&r.router, post(&chat_request(json!({})), &alice())).await;
    assert_eq!(res.status, 200);
    let calls = r.billing.calls();
    assert_eq!(calls[1].body["outcome"], "ok+estimated");
    assert_eq!(calls[1].body["primary"]["tokens"]["output"], 2);
}
