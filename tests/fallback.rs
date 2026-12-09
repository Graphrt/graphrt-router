#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
//! A provider that is down must not take the service down. Two mock providers (`alpha` and
//! `beta`) with scripted failures, a billing fake over HTTP, and no paid call anywhere.

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use common::billing_fake::{FakeBilling, HoldStatus, SERVICE_TOKEN};
use common::*;
use graphrt_router::meter::{BillingMeter, BillingSettings};
use graphrt_router::provider::breaker::BreakerSettings;
use graphrt_router::provider::fallback::FallbackSettings;
use graphrt_router::provider::mock::{MockFailure, MockProvider, Script};
use graphrt_router::provider::{FinishReason, Registry, Usage};
use graphrt_router::routing::{Planner, RoutingStore};
use serde_json::{Value, json};

const BALANCE: i64 = 100_000_000;
const OPEN_FOR: Duration = Duration::from_millis(150);

fn fb_config() -> Value {
    let price = |p: &str, i: u64, o: u64| json!({"provider": p, "input_usd_micro_per_mtok": i, "output_usd_micro_per_mtok": o});
    json!({
        "version": 1,
        "models": {
            "alpha-lite": price("alpha", 100_000, 500_000),
            "beta-lite": price("beta", 100_000, 400_000),
            "alpha-std": price("alpha", 2_000_000, 10_000_000),
            "beta-std": price("beta", 2_000_000, 12_000_000),
            "alpha-pro": price("alpha", 4_000_000, 20_000_000),
        },
        "tiers": {
            "lite": {"models": ["alpha-lite", "beta-lite"]},
            "standard": {"models": ["alpha-std", "beta-std"]},
            "pro": {"models": ["alpha-pro"]},
        },
        "rules": {"hints": {"extract": "lite", "code": "standard", "analyze": "pro"}},
    })
}

struct Rig {
    router: Router,
    alpha: MockProvider,
    beta: MockProvider,
    billing: FakeBilling,
}

async fn rig() -> Rig {
    rig_skip(Duration::from_secs(300)).await
}

async fn rig_skip(skip: Duration) -> Rig {
    let billing = FakeBilling::start().await;
    billing.set_balance("user", "alice", BALANCE);
    let mut s = BillingSettings::new(&billing.url, SERVICE_TOKEN);
    s.retry_delay = Duration::from_millis(5);
    let meter = BillingMeter::new(s).expect("client");
    let alpha = MockProvider::with_identity("alpha", "alpha-");
    let beta = MockProvider::with_identity("beta", "beta-");
    let registry = Registry::new()
        .with(Arc::new(alpha.clone()))
        .with(Arc::new(beta.clone()));
    let state = graphrt_router::app::AppState::new(registry, Arc::new(meter), &config(&[]))
        .with_resilience(
            BreakerSettings {
                failure_threshold: 3,
                window: Duration::from_secs(60),
                open_for: OPEN_FOR,
            },
            FallbackSettings {
                retry_delay: Duration::from_millis(1),
                first_token_timeout: Duration::from_millis(300),
                attempt_timeout: Duration::from_millis(400),
            },
        )
        .with_skip_slow_model(skip);
    let path = write_routing(&temp_dir(), &fb_config());
    let store = Arc::new(RoutingStore::from_file(path, state.registry()).expect("valid"));
    let router = graphrt_router::app::app(state.with_routing(Arc::new(Planner::new(store, None))));
    Rig {
        router,
        alpha,
        beta,
        billing,
    }
}

fn hint(h: &'static str) -> [(&'static str, &'static str); 2] {
    [("x-graphrt-user", "alice"), ("x-graphrt-task", h)]
}

async fn auto(r: &Rig, h: &'static str) -> Reply {
    send(&r.router, post(&auto_request(json!({})), &hint(h))).await
}

fn reply(input: u64, output: u64) -> Script {
    Script::Reply {
        pieces: vec!["from beta".into()],
        usage: Usage {
            input,
            output,
            ..Usage::default()
        },
        finish: FinishReason::Stop,
    }
}

fn blank() -> Script {
    Script::Reply {
        pieces: vec!["  ".into()],
        usage: Usage {
            input: 10,
            output: 1,
            ..Usage::default()
        },
        finish: FinishReason::Stop,
    }
}

// --- a provider that is down ------------------------------------------------------------

#[tokio::test]
async fn a_dead_provider_does_not_stop_the_service_and_billing_is_exact() {
    let r = rig().await;
    r.alpha.set_down(Some(MockFailure::Unavailable));
    r.beta.push(reply(40, 7));
    let res = auto(&r, "extract").await;
    assert_eq!(res.status, 200, "{}", res.body);
    let v = res.json();
    assert_eq!(v["model"], "beta-lite", "beta answered");
    assert_eq!(v["choices"][0]["message"]["content"], "from beta");
    assert_eq!(res.headers["x-graphrt-tier"], "lite");

    // One hold, one commit. Priced as the tier's own model (alpha-lite), with the tokens beta
    // reported, and billing is told who served it.
    let calls = r.billing.calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert_eq!(calls[0].body["estimate"]["provider"], "alpha");
    assert_eq!(calls[0].body["estimate"]["model"], "alpha-lite");
    let commit = &calls[1].body;
    assert_eq!(commit["primary"]["provider"], "alpha");
    assert_eq!(commit["primary"]["model"], "alpha-lite");
    assert_eq!(commit["primary"]["tokens"]["input"], 40);
    assert_eq!(commit["primary"]["tokens"]["output"], 7);
    assert_eq!(commit["route_tier"], "lite");
    assert_eq!(
        commit["served_by"],
        json!({"provider": "beta", "model": "beta-lite"})
    );
    assert_eq!(commit["outcome"], "ok");
    // 40 in and 7 out at the fake's rates (1,000 and 5,000 micro), charged once.
    assert_eq!(r.billing.balance("user", "alice"), BALANCE - 75_000);
    let holds = r.billing.holds();
    assert_eq!(holds.len(), 1);
    assert_eq!(holds[0].status, HoldStatus::Committed);
    assert_eq!(r.alpha.calls(), 2, "tried and retried once");
    assert_eq!(r.beta.calls(), 1);
}

#[tokio::test]
async fn the_answer_says_who_served_it_and_why_a_backup_did() {
    let r = rig().await;
    r.alpha.set_down(Some(MockFailure::Unavailable));
    r.beta.push(reply(40, 7));
    let res = auto(&r, "extract").await;
    assert_eq!(res.status, 200, "{}", res.body);
    let h = &res.headers;
    assert_eq!(h["x-graphrt-tier"], "lite");
    assert_eq!(h["x-graphrt-served-model"], "beta-lite");
    assert_eq!(h["x-graphrt-served-provider"], "beta");
    assert_eq!(h["x-graphrt-priced-model"], "alpha-lite");
    assert_eq!(h["x-graphrt-fallback"], "true");
    assert_eq!(
        h["x-graphrt-fallback-reason"],
        "alpha-lite:unavailable/upstream"
    );
    let x = &res.json()["x_graphrt"];
    assert_eq!(x["tier"], "lite");
    assert_eq!(x["served_model"], "beta-lite");
    assert_eq!(x["priced_model"], "alpha-lite");
    assert_eq!(x["fallback"], true);
    assert_eq!(x["fallback_reason"], "alpha-lite:unavailable/upstream");
}

// --- what a fallback costs the user: the cheaper of the tier's model and the one that answered ---

#[tokio::test]
async fn a_cheaper_backup_is_what_the_user_pays() {
    let r = rig().await;
    r.billing.set_model_rate("beta-lite", 50);
    r.alpha.set_down(Some(MockFailure::Unavailable));
    r.beta.push(reply(40, 7));
    let res = auto(&r, "extract").await;
    assert_eq!(res.status, 200, "{}", res.body);
    // The hold is for the tier's model: an upper bound.
    let calls = r.billing.calls();
    assert_eq!(calls[0].body["estimate"]["model"], "alpha-lite");
    // 40 in and 7 out is 75,000 at the tier's rate, half of it at the backup's.
    assert_eq!(r.billing.balance("user", "alice"), BALANCE - 37_500);
    // The answer says what it was priced as, and still what it was stamped with.
    assert_eq!(res.headers["x-graphrt-priced-model"], "beta-lite");
    assert_eq!(res.headers["x-graphrt-served-model"], "beta-lite");
    assert_eq!(res.headers["x-graphrt-fallback"], "true");
    let x = &res.json()["x_graphrt"];
    assert_eq!(x["priced_model"], "beta-lite");
    assert_eq!(x["tier_model"], "alpha-lite");
    assert_eq!(x["fallback"], true);
}

#[tokio::test]
async fn a_dearer_backup_is_priced_as_the_tier_and_the_difference_is_ours() {
    let r = rig().await;
    r.billing.set_model_rate("beta-lite", 200);
    r.alpha.set_down(Some(MockFailure::Unavailable));
    r.beta.push(reply(40, 7));
    let res = auto(&r, "extract").await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(r.billing.balance("user", "alice"), BALANCE - 75_000);
    assert_eq!(res.headers["x-graphrt-priced-model"], "alpha-lite");
    let x = &res.json()["x_graphrt"];
    assert_eq!(x["priced_model"], "alpha-lite");
    assert_eq!(x["served_model"], "beta-lite");
    assert_eq!(x["fallback"], true);
}

#[tokio::test]
async fn a_stream_header_is_the_ceiling_and_the_last_chunk_says_what_was_priced() {
    let r = rig().await;
    r.billing.set_model_rate("beta-lite", 50);
    r.alpha.set_down(Some(MockFailure::Unavailable));
    r.beta.push(reply(12, 3));
    let res = send(
        &r.router,
        post(
            &auto_request(json!({"stream": true, "stream_options": {"include_usage": true}})),
            &hint("extract"),
        ),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.body);
    // The header goes out before the answer is charged: it names the model the hold is for.
    assert_eq!(res.headers["x-graphrt-priced-model"], "alpha-lite");
    let usage_chunk = sse_data(&res.body)
        .iter()
        .filter_map(|d| serde_json::from_str::<Value>(d).ok())
        .find(|v| v.get("x_graphrt").is_some())
        .expect("a chunk with x_graphrt");
    assert_eq!(usage_chunk["x_graphrt"]["priced_model"], "beta-lite");
    assert_eq!(usage_chunk["x_graphrt"]["tier_model"], "alpha-lite");
    // A stream says how long the provider that answered took to its first token. It did not
    // reason, so there is no time for that.
    assert!(usage_chunk["x_graphrt"]["first_token_ms"].is_u64());
    assert!(
        usage_chunk["x_graphrt"]
            .get("thinking_started_ms")
            .is_none()
    );
    r.billing.wait_for_calls(2).await;
    // 12 in and 3 out is 27,000 at the tier's rate.
    assert_eq!(r.billing.balance("user", "alice"), BALANCE - 13_500);
}

#[tokio::test]
async fn no_fallback_means_no_fallback_headers() {
    let r = rig().await;
    let res = auto(&r, "extract").await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(res.headers["x-graphrt-served-model"], "alpha-lite");
    assert_eq!(res.headers["x-graphrt-priced-model"], "alpha-lite");
    assert!(res.headers.get("x-graphrt-fallback").is_none());
    assert!(res.headers.get("x-graphrt-fallback-reason").is_none());
    let x = &res.json()["x_graphrt"];
    assert_eq!(x["fallback"], false);
    assert!(x["fallback_reason"].is_null());
}

#[tokio::test]
async fn a_stream_says_it_too() {
    let r = rig().await;
    r.alpha.set_down(Some(MockFailure::Timeout));
    r.beta.push(reply(12, 3));
    let res = send(
        &r.router,
        post(
            &auto_request(json!({"stream": true, "stream_options": {"include_usage": true}})),
            &hint("extract"),
        ),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(res.headers["x-graphrt-fallback"], "true");
    assert_eq!(res.headers["x-graphrt-served-model"], "beta-lite");
    assert_eq!(r.alpha.calls(), 1, "a timeout is not retried");
    let usage_chunk = sse_data(&res.body)
        .iter()
        .filter_map(|d| serde_json::from_str::<Value>(d).ok())
        .find(|v| v.get("x_graphrt").is_some())
        .expect("a chunk with x_graphrt");
    assert_eq!(
        usage_chunk["x_graphrt"]["fallback_reason"],
        "alpha-lite:unavailable/timeout"
    );
    assert_eq!(usage_chunk["x_graphrt"]["served_model"], "beta-lite");
}

#[tokio::test]
async fn the_first_choice_serving_leaves_served_by_out() {
    let r = rig().await;
    let res = auto(&r, "extract").await;
    assert_eq!(res.status, 200);
    assert!(r.billing.calls()[1].body.get("served_by").is_none());
}

#[tokio::test]
async fn a_retry_that_works_does_not_fall_back() {
    let r = rig().await;
    r.alpha.push(Script::FailEarly(MockFailure::Unavailable));
    let res = auto(&r, "extract").await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(res.json()["model"], "alpha-lite");
    assert_eq!((r.alpha.calls(), r.beta.calls()), (2, 0));
    assert_eq!(r.billing.calls().len(), 2, "one hold, one commit");
}

#[tokio::test]
async fn every_provider_down_is_a_clean_502_with_the_hold_given_back() {
    let r = rig().await;
    r.alpha.set_down(Some(MockFailure::Unavailable));
    r.beta.set_down(Some(MockFailure::Unavailable));
    let res = auto(&r, "extract").await;
    assert_eq!(res.status, 502);
    assert_eq!(res.json()["error"]["code"], "provider_unavailable");
    assert_eq!(
        r.billing.balance("user", "alice"),
        BALANCE,
        "nothing charged"
    );
    let holds = r.billing.holds();
    assert_eq!(holds.len(), 1);
    assert_eq!(holds[0].status, HoldStatus::Released);
    assert!(
        r.billing
            .calls()
            .iter()
            .all(|c| !c.path.ends_with("/commit")),
        "nothing was committed"
    );
}

#[tokio::test]
async fn a_rejected_request_is_not_sent_to_another_provider() {
    let r = rig().await;
    r.alpha.push(Script::FailEarly(MockFailure::Rejected));
    let res = auto(&r, "extract").await;
    assert_eq!(res.status, 400);
    assert_eq!(res.json()["error"]["code"], "provider_rejected");
    assert_eq!((r.alpha.calls(), r.beta.calls()), (1, 0));
    assert_eq!(r.billing.holds()[0].status, HoldStatus::Released);
}

#[tokio::test]
async fn a_provider_without_a_key_is_skipped_and_never_paused() {
    let r = rig().await;
    r.alpha.set_down(Some(MockFailure::NotConfigured));
    for _ in 0..8 {
        let res = auto(&r, "extract").await;
        assert_eq!(res.status, 200, "{}", res.body);
        assert_eq!(res.json()["model"], "beta-lite");
    }
    // Still asked every time: a missing key is not a failing provider.
    assert_eq!(r.alpha.calls(), 8);
}

#[tokio::test]
async fn a_tier_with_one_provider_has_nowhere_to_go() {
    let r = rig().await;
    r.alpha.set_down(Some(MockFailure::Unavailable));
    let res = auto(&r, "analyze").await;
    assert_eq!(res.status, 502);
    assert_eq!(r.beta.calls(), 0);
}

// --- the breaker --------------------------------------------------------------------------

#[tokio::test]
async fn the_breaker_opens_skips_the_dead_provider_then_probes_and_closes() {
    let r = rig().await;
    r.alpha.set_down(Some(MockFailure::Unavailable));

    // The service stays up the whole time.
    for _ in 0..2 {
        assert_eq!(auto(&r, "extract").await.status, 200);
    }
    // Three failed calls in a row (two for the first request, one for the second) opened it,
    // so the second request's retry was never made.
    assert_eq!(r.alpha.calls(), 3);
    let calls_when_open = r.alpha.calls();
    for _ in 0..10 {
        let res = auto(&r, "extract").await;
        assert_eq!(res.status, 200, "{}", res.body);
        assert_eq!(res.json()["model"], "beta-lite");
    }
    assert_eq!(r.alpha.calls(), calls_when_open, "no call while it is open");

    // Cooldown over, provider back: one probe goes to it and it takes over again.
    tokio::time::sleep(OPEN_FOR + Duration::from_millis(60)).await;
    r.alpha.set_down(None);
    let res = auto(&r, "extract").await;
    assert_eq!(res.json()["model"], "alpha-lite", "the probe worked");
    for _ in 0..3 {
        assert_eq!(auto(&r, "extract").await.json()["model"], "alpha-lite");
    }

    // Every request was charged exactly once, whoever served it.
    let holds = r.billing.holds();
    assert_eq!(holds.len(), 16);
    assert!(holds.iter().all(|h| h.status == HoldStatus::Committed));
    let commits = r
        .billing
        .calls()
        .iter()
        .filter(|c| c.path.ends_with("/commit"))
        .count();
    assert_eq!(commits, 16);
}

#[tokio::test]
async fn a_failed_probe_opens_the_breaker_again() {
    let r = rig().await;
    r.alpha.set_down(Some(MockFailure::Unavailable));
    for _ in 0..2 {
        auto(&r, "extract").await;
    }
    tokio::time::sleep(OPEN_FOR + Duration::from_millis(60)).await;
    let before = r.alpha.calls();
    let res = auto(&r, "extract").await;
    assert_eq!(
        res.json()["model"],
        "beta-lite",
        "the probe failed, beta answered"
    );
    assert_eq!(r.alpha.calls(), before + 1, "exactly one probe");
    let res = auto(&r, "extract").await;
    assert_eq!(res.status, 200);
    assert_eq!(r.alpha.calls(), before + 1, "open again");
}

#[tokio::test]
async fn a_named_model_has_no_fallback_but_the_breaker_still_spares_a_dead_provider() {
    let r = rig().await;
    r.alpha.set_down(Some(MockFailure::Unavailable));
    let named = |h: &[(&str, &str)]| post(&chat_request(json!({"model": "alpha-lite"})), h);
    let h = [("x-graphrt-user", "alice")];
    let res = send(&r.router, named(&h)).await;
    assert_eq!(res.status, 502);
    assert_eq!(
        r.beta.calls(),
        0,
        "a model that was asked for by name is not swapped"
    );
    let res = send(&r.router, named(&h)).await;
    assert_eq!(res.status, 502);
    // Three failed calls: the breaker is open and the answer is quick, with a wait to retry.
    let calls = r.alpha.calls();
    let res = send(&r.router, named(&h)).await;
    assert_eq!(res.status, 503, "{}", res.body);
    assert_eq!(res.json()["error"]["code"], "provider_unavailable");
    assert!(res.headers.contains_key("retry-after"));
    assert_eq!(r.alpha.calls(), calls);
}

#[tokio::test]
async fn a_bad_own_key_never_pauses_the_provider_for_everyone_else() {
    let r = rig().await;
    r.alpha.set_down(Some(MockFailure::Auth));
    for _ in 0..8 {
        let res = send(
            &r.router,
            post(
                &chat_request(json!({"model": "alpha-lite"})),
                &[("x-graphrt-provider-key", "sk-bad")],
            ),
        )
        .await;
        assert_eq!(res.status, 401);
    }
    r.alpha.set_down(None);
    let res = auto(&r, "extract").await;
    assert_eq!(
        res.json()["model"],
        "alpha-lite",
        "alpha is still in service"
    );
}

// --- streams --------------------------------------------------------------------------------

#[tokio::test]
async fn a_stream_whose_provider_fails_before_the_first_token_moves_to_the_next() {
    let r = rig().await;
    r.alpha.set_down(Some(MockFailure::Unavailable));
    r.beta.push(reply(12, 3));
    let res = send(
        &r.router,
        post(&auto_request(json!({"stream": true})), &hint("extract")),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.body);
    let text: String = sse_data(&res.body)
        .iter()
        .filter_map(|d| serde_json::from_str::<Value>(d).ok())
        .filter_map(|v| {
            v["choices"][0]["delta"]["content"]
                .as_str()
                .map(str::to_owned)
        })
        .collect();
    assert_eq!(text, "from beta");
    let calls = r.billing.wait_for_calls(2).await;
    assert_eq!(calls[1].body["primary"]["model"], "alpha-lite");
    assert_eq!(calls[1].body["served_by"]["provider"], "beta");
    assert_eq!(calls[1].body["primary"]["tokens"]["input"], 12);
    assert_eq!(calls[1].body["outcome"], "ok");
}

#[tokio::test]
async fn a_stream_that_breaks_after_its_first_token_is_not_continued_elsewhere() {
    let r = rig().await;
    r.alpha.push(Script::FailMidStream {
        pieces: vec!["Hel".into()],
        usage: Some(Usage {
            input: 9,
            ..Usage::default()
        }),
        failure: MockFailure::Unavailable,
    });
    let res = send(
        &r.router,
        post(&auto_request(json!({"stream": true})), &hint("extract")),
    )
    .await;
    assert_eq!(res.status, 200);
    assert!(res.body.contains("Hel"));
    assert!(res.body.contains("provider_unavailable"), "{}", res.body);
    assert!(res.body.contains("[DONE]"));
    assert_eq!(r.beta.calls(), 0, "no other model joins the sentence");
    let calls = r.billing.wait_for_calls(2).await;
    assert!(
        calls[1].body["outcome"]
            .as_str()
            .unwrap()
            .starts_with("partial")
    );
    assert!(calls[1].body.get("served_by").is_none());
}

// --- with escalation ----------------------------------------------------------------------

#[tokio::test]
async fn an_escalated_attempt_falls_back_inside_its_own_tier_and_is_billed_as_that_tier() {
    let r = rig().await;
    // Alpha answers the cheap attempt with a blank, then is down for the standard one (the
    // second call is the retry of the first).
    r.alpha.push(blank());
    r.alpha.push(Script::FailEarly(MockFailure::Unavailable));
    r.alpha.push(Script::FailEarly(MockFailure::Unavailable));
    let res = auto(&r, "extract").await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(res.headers["x-graphrt-escalated"], "true");
    assert_eq!(res.headers["x-graphrt-tier"], "standard");
    assert_eq!(res.json()["model"], "beta-std");
    let calls = r.billing.calls();
    assert_eq!(calls.len(), 4, "{calls:?}");
    assert_eq!(calls[2].body["estimate"]["model"], "alpha-std");
    assert_eq!(calls[3].body["primary"]["model"], "alpha-std");
    assert_eq!(calls[3].body["route_tier"], "standard");
    assert_eq!(calls[3].body["served_by"]["model"], "beta-std");
    assert!(
        r.billing
            .holds()
            .iter()
            .all(|h| h.status == HoldStatus::Committed)
    );
}

#[tokio::test]
async fn a_call_that_takes_longer_than_the_attempt_timeout_goes_to_the_next_provider() {
    let r = rig().await;
    for _ in 0..2 {
        r.alpha.push(Script::Slow {
            pieces: vec!["late".into()],
            usage: Usage::default(),
            gap: Duration::from_secs(10),
        });
    }
    let started = std::time::Instant::now();
    let res = auto(&r, "extract").await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(res.json()["model"], "beta-lite");
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(r.billing.holds()[0].status, HoldStatus::Committed);
}

// --- a slow model is left alone for the conversation --------------------------------------

fn talk(session: &'static str) -> [(&'static str, &'static str); 3] {
    [
        ("x-graphrt-user", "alice"),
        ("x-graphrt-task", "extract"),
        ("x-graphrt-session", session),
    ]
}

async fn say(r: &Rig, session: &'static str) -> Reply {
    send(&r.router, post(&auto_request(json!({})), &talk(session))).await
}

#[tokio::test]
async fn a_model_that_timed_out_is_left_alone_for_the_conversation_and_billing_stays_the_cheaper() {
    let r = rig().await;
    r.alpha.set_down(Some(MockFailure::Timeout));
    r.beta.push(reply(40, 7));
    let first = say(&r, "s1").await;
    assert_eq!(first.status, 200, "{}", first.body);
    assert_eq!(first.json()["model"], "beta-lite");
    assert_eq!(r.alpha.calls(), 1, "the first call paid for the timeout");

    // The next call of the same conversation goes straight to beta: alpha is not called.
    r.beta.push(reply(40, 7));
    let second = say(&r, "s1").await;
    assert_eq!(second.status, 200, "{}", second.body);
    assert_eq!(second.json()["model"], "beta-lite");
    assert_eq!(r.alpha.calls(), 1, "alpha was left alone");
    assert_eq!(second.headers["x-graphrt-fallback"], "true");
    assert_eq!(
        second.headers["x-graphrt-fallback-reason"],
        "alpha-lite:skipped/slow_recently"
    );
    // Priced as before: held as the tier's model, billing prices the cheaper of the two (the
    // same rule as for any fallback, see the tests above) and is told who served it.
    let calls = r.billing.calls();
    let commit = &calls[calls.len() - 1].body;
    assert_eq!(commit["primary"]["model"], "alpha-lite");
    assert_eq!(commit["served_by"]["model"], "beta-lite");

    // Another conversation is not told about it.
    r.beta.push(reply(40, 7));
    let other = say(&r, "s2").await;
    assert_eq!(other.status, 200, "{}", other.body);
    assert_eq!(
        r.alpha.calls(),
        2,
        "alpha is tried for a conversation that has no memory of it"
    );
}

#[tokio::test]
async fn a_model_left_alone_is_tried_again_when_the_time_is_up() {
    let r = rig_skip(Duration::from_millis(400)).await;
    r.alpha.set_down(Some(MockFailure::Timeout));
    r.beta.push(reply(40, 7));
    assert_eq!(say(&r, "s1").await.status, 200);
    r.beta.push(reply(40, 7));
    assert_eq!(say(&r, "s1").await.status, 200);
    assert_eq!(r.alpha.calls(), 1);

    tokio::time::sleep(Duration::from_millis(500)).await;
    r.alpha.set_down(None);
    r.alpha.push(reply(40, 7));
    let back = say(&r, "s1").await;
    assert_eq!(back.status, 200, "{}", back.body);
    assert_eq!(r.alpha.calls(), 2, "alpha is tried again");
    assert_eq!(back.json()["model"], "alpha-lite");
    assert!(back.headers.get("x-graphrt-fallback").is_none());
}

#[tokio::test]
async fn a_model_left_alone_still_answers_when_nothing_before_it_does() {
    let r = rig().await;
    r.alpha.set_down(Some(MockFailure::Timeout));
    r.beta.push(reply(40, 7));
    assert_eq!(say(&r, "s1").await.status, 200);
    // Now beta is down and alpha is back: alpha is the last resort and is used.
    r.beta.set_down(Some(MockFailure::Unavailable));
    r.alpha.set_down(None);
    r.alpha.push(reply(40, 7));
    let res = say(&r, "s1").await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(res.json()["model"], "alpha-lite");
    assert!(
        res.headers.get("x-graphrt-fallback").is_none(),
        "alpha answered, so it is not passed over"
    );
}

#[tokio::test]
async fn zero_turns_it_off_and_a_plain_failure_does_not_start_it() {
    let r = rig_skip(Duration::ZERO).await;
    r.alpha.set_down(Some(MockFailure::Timeout));
    for _ in 0..2 {
        r.beta.push(reply(40, 7));
        assert_eq!(say(&r, "s1").await.status, 200);
    }
    assert_eq!(r.alpha.calls(), 2, "off: alpha is tried every time");

    // A 503 is not a timeout: alpha is still tried at every call (the breaker handles that).
    let r = rig().await;
    r.alpha.set_down(Some(MockFailure::Unavailable));
    for _ in 0..2 {
        r.beta.push(reply(40, 7));
        assert_eq!(say(&r, "s1").await.status, 200);
    }
    assert!(r.alpha.calls() >= 2);
}
