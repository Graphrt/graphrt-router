#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
//! Routing by tier: the rule scorer, Jev (a mock server), the fall back when Jev fails, the one
//! escalation and the limits billing keeps. No test calls Jev or a paid model.

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use common::billing_fake::{FakeBilling, HoldStatus, SERVICE_TOKEN};
use common::jev_fake::{FakeJev, JevMode};
use common::*;
use graphrt_router::meter::{BillingMeter, BillingSettings, NoopMeter};
use graphrt_router::provider::mock::{MockFailure, Script};
use graphrt_router::provider::{FinishReason, Usage};
use graphrt_router::routing::config::Reload;
use serde_json::json;

const BALANCE: i64 = 100_000_000;

fn hint(h: &'static str) -> [(&'static str, &'static str); 2] {
    [("x-graphrt-user", "alice"), ("x-graphrt-task", h)]
}

fn reserved_models(meter: &TestMeter) -> Vec<String> {
    meter
        .events()
        .into_iter()
        .filter_map(|e| match e {
            Event::Reserve { model, .. } => Some(model),
            _ => None,
        })
        .collect()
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

struct Billed {
    rig: RoutedRig,
    billing: FakeBilling,
}

async fn billed(
    cfg: &serde_json::Value,
    hosted: Option<Arc<dyn graphrt_router::routing::Scorer>>,
) -> Billed {
    let billing = FakeBilling::start().await;
    billing.set_balance("user", "alice", BALANCE);
    let mut s = BillingSettings::new(&billing.url, SERVICE_TOKEN);
    s.retry_delay = Duration::from_millis(5);
    let meter = BillingMeter::new(s).expect("client");
    Billed {
        rig: routed(Arc::new(meter), cfg, hosted),
        billing,
    }
}

// --- which requests are routed --------------------------------------------------------

#[tokio::test]
async fn a_named_model_is_never_routed() {
    let meter = TestMeter::new();
    let rig = routed(meter.clone(), &routing_json(1), None);
    let res = send(
        &rig.router,
        post(
            &chat_request(json!({"model": "mock-small"})),
            &hint("analyze"),
        ),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(reserved_models(&meter), vec!["mock-small"]);
    assert!(res.headers.get("x-graphrt-tier").is_none());
    assert!(meter.commits.lock().unwrap()[0].route_tier.is_none());
}

#[tokio::test]
async fn the_routed_model_is_not_served_without_routing() {
    let (router, _mock) = mock_router(NoopMeter.into_arc());
    let res = send(&router, post(&auto_request(json!({})), &[])).await;
    assert_eq!(res.status, 404);
    assert_eq!(res.json()["error"]["code"], "model_not_found");
}

trait IntoArc {
    fn into_arc(self) -> Arc<dyn graphrt_router::meter::Meter>;
}

impl IntoArc for NoopMeter {
    fn into_arc(self) -> Arc<dyn graphrt_router::meter::Meter> {
        Arc::new(self)
    }
}

#[tokio::test]
async fn the_routed_model_cannot_be_used_with_a_provider_key() {
    let rig = routed(TestMeter::new(), &routing_json(1), None);
    let res = send(
        &rig.router,
        post(
            &auto_request(json!({})),
            &[("x-graphrt-provider-key", "sk-mine")],
        ),
    )
    .await;
    assert_eq!(res.status, 400);
    assert_eq!(res.json()["error"]["code"], "routing_needs_credit");
    assert_eq!(rig.mock.calls(), 0);
}

#[tokio::test]
async fn routing_works_without_a_meter_too() {
    let rig = routed(Arc::new(NoopMeter), &routing_json(1), None);
    let res = send(
        &rig.router,
        post(&auto_request(json!({})), &[("x-graphrt-task", "analyze")]),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(res.headers["x-graphrt-tier"], "pro");
}

// --- the rule scorer ------------------------------------------------------------------

#[tokio::test]
async fn rules_pick_the_tier_and_the_hold_and_commit_follow_it() {
    let meter = TestMeter::new();
    let rig = routed(meter.clone(), &routing_json(1), None);
    for (h, tier, model) in [
        ("extract", "lite", "mock-lite"),
        ("code", "standard", "mock-standard"),
        ("analyze", "pro", "mock-pro"),
    ] {
        let res = send(&rig.router, post(&auto_request(json!({})), &hint(h))).await;
        assert_eq!(res.status, 200, "{}", res.body);
        assert_eq!(res.headers["x-graphrt-tier"], tier);
        assert_eq!(res.json()["model"], model);
    }
    assert_eq!(
        reserved_models(&meter),
        vec!["mock-lite", "mock-standard", "mock-pro"]
    );
    let commits = meter.commits.lock().unwrap();
    let tiers: Vec<_> = commits.iter().map(|c| c.route_tier).collect();
    assert_eq!(tiers, vec![Some("lite"), Some("standard"), Some("pro")]);
    assert!(
        commits.iter().all(|c| c.auxiliary.is_empty()),
        "no jev, no helper line"
    );
}

#[tokio::test]
async fn keywords_and_input_size_route_when_there_is_no_hint() {
    let meter = TestMeter::new();
    let rig = routed(meter.clone(), &routing_json(1), None);
    let body = auto_request(json!({"messages": [{"role": "user", "content": "Translate this"}]}));
    let res = send(&rig.router, post(&body, &[("x-graphrt-user", "alice")])).await;
    assert_eq!(res.headers["x-graphrt-tier"], "lite");
    // A lite hint with a big input goes to standard.
    let big = "word ".repeat(10_000);
    let body = auto_request(json!({"messages": [{"role": "user", "content": big}]}));
    let res = send(&rig.router, post(&body, &hint("extract"))).await;
    assert_eq!(res.headers["x-graphrt-tier"], "standard");
}

// --- Jev --------------------------------------------------------------------------------

#[tokio::test]
async fn jev_decides_and_is_billed_as_a_helper_line() {
    let jev = FakeJev::start(JevMode::Answer {
        weights: [0.1, 0.1, 0.8],
        confidence: 0.9,
    })
    .await;
    let meter = TestMeter::new();
    let rig = routed(
        meter.clone(),
        &routing_json(1),
        Some(jev_scorer(&jev.url, 2_000, 2_000)),
    );
    let res = send(
        &rig.router,
        post(&auto_request(json!({})), &hint("extract")),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(
        res.headers["x-graphrt-tier"], "pro",
        "jev overrides the hint"
    );
    assert_eq!(
        jev.auth(),
        vec![format!("Bearer {}", common::jev_fake::JEV_KEY)]
    );
    let commits = meter.commits.lock().unwrap();
    let aux = &commits[0].auxiliary;
    assert_eq!(aux.len(), 1);
    assert_eq!(
        (
            aux[0].provider.as_str(),
            aux[0].model.as_str(),
            aux[0].usage.input
        ),
        ("typesafe", "jev-1.14.0", 120)
    );
}

#[tokio::test]
async fn jev_gets_only_the_hint_the_sizes_and_the_start_of_the_last_user_message() {
    let jev = FakeJev::start(JevMode::Answer {
        weights: [1.0, 0.0, 0.0],
        confidence: 0.9,
    })
    .await;
    let rig = routed(
        TestMeter::new(),
        &routing_json(1),
        Some(jev_scorer(&jev.url, 2_000, 10)),
    );
    let body = auto_request(json!({"messages": [
        {"role": "system", "content": "SYSTEM-CANARY"},
        {"role": "user", "content": "EARLIER-CANARY"},
        {"role": "assistant", "content": "ANSWER-CANARY"},
        {"role": "user", "content": "0123456789-TAIL-CANARY"},
    ]}));
    let res = send(&rig.router, post(&body, &hint("extract"))).await;
    assert_eq!(res.status, 200, "{}", res.body);
    let sent = jev.bodies();
    assert_eq!(sent.len(), 1);
    let text = sent[0].to_string();
    for canary in [
        "SYSTEM-CANARY",
        "EARLIER-CANARY",
        "ANSWER-CANARY",
        "TAIL-CANARY",
    ] {
        assert!(!text.contains(canary), "{canary} was sent to jev: {text}");
    }
    let state = &sent[0]["state"];
    assert_eq!(state["prompt_excerpt"], "0123456789");
    assert_eq!(state["task_hint"], "extract");
    assert_eq!(state["conversation_turns"], 3);
    assert_eq!(state["has_system_prompt"], true);
}

#[tokio::test]
async fn jev_can_be_told_to_send_no_prompt_text_at_all() {
    let jev = FakeJev::start(JevMode::Answer {
        weights: [1.0, 0.0, 0.0],
        confidence: 0.9,
    })
    .await;
    let rig = routed(
        TestMeter::new(),
        &routing_json(1),
        Some(jev_scorer(&jev.url, 2_000, 0)),
    );
    send(
        &rig.router,
        post(&auto_request(json!({})), &hint("extract")),
    )
    .await;
    assert!(jev.bodies()[0]["state"].get("prompt_excerpt").is_none());
}

#[tokio::test]
async fn low_confidence_goes_up_one_tier_and_at_the_floor_it_stays() {
    let jev = FakeJev::start(JevMode::Answer {
        weights: [0.8, 0.1, 0.1],
        confidence: 0.59,
    })
    .await;
    let rig = routed(
        TestMeter::new(),
        &routing_json(1),
        Some(jev_scorer(&jev.url, 2_000, 100)),
    );
    let res = send(
        &rig.router,
        post(&auto_request(json!({})), &hint("extract")),
    )
    .await;
    assert_eq!(res.headers["x-graphrt-tier"], "standard");
    jev.set(JevMode::Answer {
        weights: [0.8, 0.1, 0.1],
        confidence: 0.6,
    });
    // Another conversation: the first one would keep its tier (see the stickiness tests).
    let res = send(
        &rig.router,
        post(
            &auto_request(json!({})),
            &[
                ("x-graphrt-user", "alice"),
                ("x-graphrt-task", "extract"),
                ("x-graphrt-session", "second"),
            ],
        ),
    )
    .await;
    assert_eq!(res.headers["x-graphrt-tier"], "lite");
}

#[tokio::test]
async fn jev_failing_never_fails_the_request_and_the_rules_answer() {
    let cases = [
        JevMode::Status(500),
        JevMode::Status(503),
        JevMode::Status(429),
        JevMode::Status(529),
        JevMode::Status(402),
        JevMode::Status(401),
        JevMode::Status(400),
        JevMode::Garbage,
        JevMode::Slow(Duration::from_secs(5)),
    ];
    for mode in cases {
        let jev = FakeJev::start(mode).await;
        let meter = TestMeter::new();
        let rig = routed(
            meter.clone(),
            &routing_json(1),
            Some(jev_scorer(&jev.url, 150, 100)),
        );
        let started = std::time::Instant::now();
        let res = send(
            &rig.router,
            post(&auto_request(json!({})), &hint("extract")),
        )
        .await;
        assert_eq!(res.status, 200, "{}", res.body);
        assert_eq!(res.headers["x-graphrt-tier"], "lite", "the hint decided");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "waited for a slow jev"
        );
        assert_eq!(jev.bodies().len(), 1, "jev was asked once");
        assert!(meter.commits.lock().unwrap()[0].auxiliary.is_empty());
    }
}

#[tokio::test]
async fn an_unreachable_jev_also_falls_back() {
    let rig = routed(
        TestMeter::new(),
        &routing_json(1),
        Some(jev_scorer("http://127.0.0.1:1", 150, 100)),
    );
    let res = send(
        &rig.router,
        post(&auto_request(json!({})), &hint("analyze")),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(res.headers["x-graphrt-tier"], "pro");
}

// --- escalation -------------------------------------------------------------------------

#[tokio::test]
async fn a_failed_check_redoes_the_answer_one_tier_up_with_its_own_hold_and_commit() {
    let jev = FakeJev::start(JevMode::Answer {
        weights: [0.9, 0.05, 0.05],
        confidence: 0.9,
    })
    .await;
    let b = billed(&routing_json(1), Some(jev_scorer(&jev.url, 2_000, 100))).await;
    b.rig.mock.push(blank());
    let res = send(
        &b.rig.router,
        post(&auto_request(json!({})), &hint("extract")),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(res.headers["x-graphrt-tier"], "standard");
    assert_eq!(res.headers["x-graphrt-escalated"], "true");
    assert_eq!(res.json()["choices"][0]["message"]["content"], "mock reply");
    assert_eq!(b.rig.mock.calls(), 2);

    let calls = b.billing.calls();
    assert_eq!(calls.len(), 4, "hold, commit, hold, commit: {calls:?}");
    assert_eq!(calls[0].body["estimate"]["model"], "mock-lite");
    assert_eq!(calls[1].body["primary"]["model"], "mock-lite");
    assert_eq!(calls[1].body["route_tier"], "lite");
    // The cheap attempt is charged for what it used, with the scorer as a helper line.
    assert_eq!(calls[1].body["primary"]["tokens"]["input"], 10);
    assert_eq!(calls[1].body["auxiliary"][0]["provider"], "typesafe");
    assert_eq!(calls[1].body["auxiliary"][0]["tokens"]["input"], 120);
    assert!(calls[2].key.ends_with(":esc"), "{}", calls[2].key);
    assert_eq!(calls[2].body["estimate"]["model"], "mock-standard");
    assert_eq!(calls[3].body["primary"]["model"], "mock-standard");
    assert_eq!(calls[3].body["route_tier"], "standard");
    assert!(
        calls[3].body.get("auxiliary").is_none(),
        "the scorer is billed once"
    );
    // 10 in + 1 out, then 3 in + 2 out, at the fake's rates.
    assert_eq!(
        b.billing.balance("user", "alice"),
        BALANCE - (15_000 + 13_000)
    );
    assert!(
        b.billing
            .holds()
            .iter()
            .all(|h| h.status == HoldStatus::Committed)
    );
}

#[tokio::test]
async fn escalation_happens_once_even_when_the_second_answer_is_bad_too() {
    let b = billed(&routing_json(1), None).await;
    b.rig.mock.push(blank());
    b.rig.mock.push(blank());
    let res = send(
        &b.rig.router,
        post(&auto_request(json!({})), &hint("extract")),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(b.rig.mock.calls(), 2, "no third try");
    assert_eq!(res.headers["x-graphrt-tier"], "standard");
}

#[tokio::test]
async fn a_refusal_and_bad_json_escalate_too_and_a_good_answer_does_not() {
    let refusal = Script::Reply {
        pieces: vec!["I cannot help with that".into()],
        usage: Usage {
            input: 5,
            output: 5,
            ..Usage::default()
        },
        finish: FinishReason::ContentFilter,
    };
    let not_json = Script::Reply {
        pieces: vec!["sure! here you go".into()],
        usage: Usage {
            input: 5,
            output: 5,
            ..Usage::default()
        },
        finish: FinishReason::Stop,
    };
    let rig = routed(TestMeter::new(), &routing_json(1), None);
    rig.mock.push(refusal);
    let res = send(
        &rig.router,
        post(&auto_request(json!({})), &hint("extract")),
    )
    .await;
    assert_eq!(res.headers["x-graphrt-escalated"], "true");

    rig.mock.push(not_json);
    let body = auto_request(json!({"response_format": {"type": "json_object"}}));
    let res = send(&rig.router, post(&body, &hint("extract"))).await;
    assert_eq!(res.headers["x-graphrt-escalated"], "true");

    let calls = rig.mock.calls();
    let res = send(
        &rig.router,
        post(&auto_request(json!({})), &hint("extract")),
    )
    .await;
    assert!(res.headers.get("x-graphrt-escalated").is_none());
    assert_eq!(rig.mock.calls(), calls + 1);
}

#[tokio::test]
async fn pro_has_nowhere_to_go_and_neither_do_streams_or_a_disabled_config() {
    let rig = routed(TestMeter::new(), &routing_json(1), None);
    rig.mock.push(blank());
    let res = send(
        &rig.router,
        post(&auto_request(json!({})), &hint("analyze")),
    )
    .await;
    assert_eq!(res.status, 200);
    assert_eq!(rig.mock.calls(), 1);

    // Tokens already went out on a stream, so there is nothing to redo.
    rig.mock.push(blank());
    let res = send(
        &rig.router,
        post(&auto_request(json!({"stream": true})), &hint("extract")),
    )
    .await;
    assert_eq!(res.status, 200);
    assert_eq!(res.headers["x-graphrt-tier"], "lite");
    assert_eq!(rig.mock.calls(), 2);

    let mut cfg = routing_json(1);
    cfg["escalation"] = json!({"enabled": false});
    let rig = routed(TestMeter::new(), &cfg, None);
    rig.mock.push(blank());
    send(
        &rig.router,
        post(&auto_request(json!({})), &hint("extract")),
    )
    .await;
    assert_eq!(rig.mock.calls(), 1);
}

#[tokio::test]
async fn when_the_higher_tier_fails_the_first_answer_is_delivered_and_its_hold_released() {
    let b = billed(&routing_json(1), None).await;
    b.rig.mock.push(blank());
    // The second call is tried again once before it counts as failed.
    b.rig.mock.push(Script::FailEarly(MockFailure::Unavailable));
    b.rig.mock.push(Script::FailEarly(MockFailure::Unavailable));
    let res = send(
        &b.rig.router,
        post(&auto_request(json!({})), &hint("extract")),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(res.headers["x-graphrt-tier"], "lite");
    assert!(res.headers.get("x-graphrt-escalated").is_none());
    let holds = b.billing.holds();
    assert_eq!(holds.len(), 2);
    assert_eq!(
        holds
            .iter()
            .filter(|h| h.status == HoldStatus::Committed)
            .count(),
        1
    );
    assert_eq!(
        holds
            .iter()
            .filter(|h| h.status == HoldStatus::Released)
            .count(),
        1
    );
    assert_eq!(b.billing.balance("user", "alice"), BALANCE - 15_000);
}

#[tokio::test]
async fn escalation_respects_the_wallet_and_does_not_fail_the_request() {
    let b = billed(&routing_json(1), None).await;
    // Room for the first hold (4,107,000) and its small charge, not for a second hold.
    b.billing.set_balance("user", "alice", 4_120_000);
    b.rig.mock.push(blank());
    // The first hold is nearly the whole balance, so the client has to confirm it.
    let mut h = hint("extract").to_vec();
    h.push(("x-graphrt-confirm", "true"));
    let res = send(&b.rig.router, post(&auto_request(json!({})), &h)).await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert!(res.headers.get("x-graphrt-escalated").is_none());
    assert_eq!(b.rig.mock.calls(), 1);
    assert_eq!(b.billing.balance("user", "alice"), 4_120_000 - 15_000);
}

#[tokio::test]
async fn escalation_does_not_spend_past_the_confirm_threshold_unasked() {
    // The first hold is small, the second is more than a quarter of what is left.
    let meter = EscalationMeter::new();
    let rig = routed(meter.clone(), &routing_json(1), None);
    rig.mock.push(blank());
    let res = send(
        &rig.router,
        post(&auto_request(json!({})), &hint("extract")),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(rig.mock.calls(), 1, "the higher tier was not called");
    assert_eq!(meter.releases(), 1, "its hold was given back");
}

/// Holds 1 unit for the first call and 60 percent of the balance for the second.
struct EscalationMeter {
    inner: Arc<TestMeter>,
    reserves: std::sync::Mutex<u32>,
}

impl EscalationMeter {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: TestMeter::with(1_000, 99_999_000),
            reserves: std::sync::Mutex::new(0),
        })
    }

    fn releases(&self) -> usize {
        self.inner
            .events()
            .iter()
            .filter(|e| matches!(e, Event::Release))
            .count()
    }
}

#[async_trait::async_trait]
impl graphrt_router::meter::Meter for EscalationMeter {
    fn charges(&self) -> bool {
        true
    }

    async fn reserve(
        &self,
        req: &graphrt_router::meter::ReserveRequest,
    ) -> Result<graphrt_router::meter::Reservation, graphrt_router::meter::MeterError> {
        let n = {
            let mut g = self.reserves.lock().unwrap();
            *g += 1;
            *g
        };
        let mut r = self.inner.reserve(req).await?;
        if n > 1 {
            r.held_micro = 60_000_000;
            r.available_after_micro = Some(40_000_000);
        }
        Ok(r)
    }

    async fn commit(
        &self,
        r: &graphrt_router::meter::Reservation,
        c: &graphrt_router::meter::CommitRequest,
    ) -> Result<graphrt_router::meter::Settlement, graphrt_router::meter::MeterError> {
        self.inner.commit(r, c).await
    }

    async fn release(
        &self,
        r: &graphrt_router::meter::Reservation,
    ) -> Result<(), graphrt_router::meter::MeterError> {
        self.inner.release(r).await
    }
}

// --- limits billing keeps ---------------------------------------------------------------

#[tokio::test]
async fn the_trial_limit_still_applies_to_a_routed_request() {
    let b = billed(&routing_json(1), None).await;
    b.billing.set_trial_limit(1_000);
    let res = send(
        &b.rig.router,
        post(&auto_request(json!({})), &hint("extract")),
    )
    .await;
    assert_eq!(res.status, 402);
    assert_eq!(res.json()["error"]["code"], "trial_hold_limit_exceeded");
    assert_eq!(b.rig.mock.calls(), 0);
}

#[tokio::test]
async fn confirm_required_still_applies_to_a_routed_request() {
    let meter = TestMeter::with(60_000_000, 40_000_000);
    let rig = routed(meter.clone(), &routing_json(1), None);
    let res = send(
        &rig.router,
        post(&auto_request(json!({})), &hint("analyze")),
    )
    .await;
    assert_eq!(res.status, 402);
    assert_eq!(res.json()["error"]["code"], "confirm_required");
    assert_eq!(rig.mock.calls(), 0);
    let mut h = hint("analyze").to_vec();
    h.push(("x-graphrt-confirm", "true"));
    let res = send(&rig.router, post(&auto_request(json!({})), &h)).await;
    assert_eq!(res.status, 200, "{}", res.body);
}

#[tokio::test]
async fn too_little_credit_is_a_402_and_nothing_is_called() {
    let b = billed(&routing_json(1), None).await;
    b.billing.set_balance("user", "alice", 10);
    let res = send(
        &b.rig.router,
        post(&auto_request(json!({})), &hint("extract")),
    )
    .await;
    assert_eq!(res.status, 402);
    assert_eq!(res.json()["error"]["code"], "insufficient_credit");
    assert_eq!(b.rig.mock.calls(), 0);
}

#[tokio::test]
async fn a_scorer_line_billing_cannot_price_is_dropped_and_the_real_charge_still_lands() {
    let jev = FakeJev::start(JevMode::Answer {
        weights: [1.0, 0.0, 0.0],
        confidence: 0.9,
    })
    .await;
    jev.set_model("jev-unpriced");
    let b = billed(&routing_json(1), Some(jev_scorer(&jev.url, 2_000, 100))).await;
    b.rig.mock.push(Script::Reply {
        pieces: vec!["ok".into()],
        usage: Usage {
            input: 10,
            output: 5,
            ..Usage::default()
        },
        finish: FinishReason::Stop,
    });
    let res = send(
        &b.rig.router,
        post(&auto_request(json!({})), &hint("extract")),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.body);
    let calls = b.billing.calls();
    assert_eq!(
        calls.len(),
        3,
        "hold, commit refused, commit again: {calls:?}"
    );
    assert!(calls[1].body.get("auxiliary").is_some());
    assert!(calls[2].body.get("auxiliary").is_none());
    assert!(calls[2].key.ends_with(":noaux"));
    assert_eq!(b.billing.balance("user", "alice"), BALANCE - 35_000);
}

// --- configuration without a deploy ---------------------------------------------------

async fn tier_model(router: &Router, h: &'static str) -> String {
    let res = send(router, post(&auto_request(json!({})), &hint(h))).await;
    assert_eq!(res.status, 200, "{}", res.body);
    res.json()["model"].as_str().unwrap_or("").to_owned()
}

#[tokio::test]
async fn a_new_valid_config_is_picked_up_without_a_restart() {
    let rig = routed(TestMeter::new(), &routing_json(1), None);
    assert_eq!(tier_model(&rig.router, "extract").await, "mock-lite");
    assert_eq!(rig.store.reload(), Reload::Unchanged);

    let mut v2 = routing_json(2);
    v2["tiers"]["lite"] = json!({"models": ["mock-lite-2"]});
    std::fs::write(&rig.path, v2.to_string()).unwrap();
    assert_eq!(rig.store.reload(), Reload::Applied { version: 2 });
    assert_eq!(tier_model(&rig.router, "extract").await, "mock-lite-2");
}

#[tokio::test]
async fn a_bad_config_is_refused_and_the_running_one_stays() {
    let rig = routed(TestMeter::new(), &routing_json(1), None);
    let bad: Vec<(&str, serde_json::Value)> = vec![
        ("model without a price", {
            let mut v = routing_json(2);
            v["tiers"]["lite"] = json!({"models": ["mock-ghost"]});
            v
        }),
        ("provider that does not serve it", {
            let mut v = routing_json(3);
            v["models"]["mock-lite"]["provider"] = json!("anthropic");
            v
        }),
        ("lite dearer than standard", {
            let mut v = routing_json(4);
            v["models"]["mock-lite"]["input_usd_micro_per_mtok"] = json!(9_000_000);
            v["models"]["mock-lite"]["output_usd_micro_per_mtok"] = json!(9_000_000);
            v
        }),
        ("a field nobody knows", {
            let mut v = routing_json(5);
            v["surprise"] = json!(true);
            v
        }),
        ("a version that does not grow", routing_json(1)),
    ];
    let mut applied_nothing = 0;
    for (name, cfg) in bad {
        std::fs::write(&rig.path, cfg.to_string()).unwrap();
        match rig.store.reload() {
            Reload::Rejected { .. } => applied_nothing += 1,
            other => panic!("{name} was not refused: {other:?}"),
        }
        assert_eq!(rig.store.current().version, 1, "{name}");
        assert_eq!(tier_model(&rig.router, "extract").await, "mock-lite");
    }
    assert_eq!(applied_nothing, 5);
    std::fs::write(&rig.path, "{ not json").unwrap();
    assert!(matches!(rig.store.reload(), Reload::Rejected { .. }));
    assert_eq!(rig.store.current().version, 1);
}

#[tokio::test]
async fn a_router_does_not_start_on_a_broken_config() {
    let mock = graphrt_router::provider::mock::MockProvider::new();
    let registry = Arc::new(graphrt_router::provider::Registry::new().with(Arc::new(mock)));
    let mut v = routing_json(1);
    v["tiers"]["pro"] = json!({"models": []});
    let path = write_routing(&temp_dir(), &v);
    let err = graphrt_router::routing::RoutingStore::from_file(&path, registry)
        .err()
        .expect("refused");
    assert!(err.to_string().contains("tier pro has no model"), "{err}");
}

// --- retries with the same Idempotency-Key ----------------------------------------------

#[tokio::test]
async fn a_retry_with_the_same_key_keeps_the_first_tier_even_if_jev_changes_its_mind() {
    let jev = FakeJev::start(JevMode::Answer {
        weights: [0.9, 0.05, 0.05],
        confidence: 0.9,
    })
    .await;
    let b = billed(&routing_json(1), Some(jev_scorer(&jev.url, 2_000, 100))).await;
    let mut h = hint("extract").to_vec();
    h.push(("idempotency-key", "retry-me-1"));
    let first = send(&b.rig.router, post(&auto_request(json!({})), &h)).await;
    assert_eq!(first.status, 200, "{}", first.body);
    assert_eq!(first.headers["x-graphrt-tier"], "lite");

    jev.set(JevMode::Answer {
        weights: [0.0, 0.0, 1.0],
        confidence: 0.9,
    });
    let again = send(&b.rig.router, post(&auto_request(json!({})), &h)).await;
    assert_eq!(again.status, 200, "no 409 from billing: {}", again.body);
    assert_eq!(again.headers["x-graphrt-tier"], "lite");
    assert_eq!(
        jev.bodies().len(),
        1,
        "jev is not asked again for the same key"
    );
    // The tier is remembered, the billing key is not: the retry is a new request with its own
    // hold, and it pays for its own answer.
    assert_eq!(b.billing.holds().len(), 2);

    // Another key, or none, is decided afresh.
    let mut other = hint("extract").to_vec();
    other.push(("idempotency-key", "retry-me-2"));
    let r = send(&b.rig.router, post(&auto_request(json!({})), &other)).await;
    assert_eq!(r.headers["x-graphrt-tier"], "pro");
    let r = send(
        &b.rig.router,
        post(&auto_request(json!({})), &hint("extract")),
    )
    .await;
    assert_eq!(r.headers["x-graphrt-tier"], "pro");
}

#[tokio::test]
async fn a_client_can_pin_the_tier_and_the_task_hint_does_not_override_it() {
    fn post(
        body: &serde_json::Value,
        extra: &[(&str, &str)],
    ) -> axum::http::Request<axum::body::Body> {
        let mut h = vec![("x-graphrt-user", "alice")];
        h.extend_from_slice(extra);
        crate::common::post(body, &h)
    }
    let rig = routed(TestMeter::new(), &routing_json(1), None);
    for (pin, tier) in [("pro", "pro"), ("LITE", "lite"), ("standard", "standard")] {
        let res = send(
            &rig.router,
            post(
                &auto_request(json!({})),
                &[("x-graphrt-task", "extract"), ("x-graphrt-pin-tier", pin)],
            ),
        )
        .await;
        assert_eq!(res.status, 200, "{}", res.body);
        assert_eq!(res.headers["x-graphrt-tier"], tier);
        assert_eq!(
            res.headers["x-graphrt-priced-model"],
            res.headers["x-graphrt-served-model"]
        );
    }
    // A word that is not a tier is ignored: the hint decides as usual.
    let res = send(
        &rig.router,
        post(
            &auto_request(json!({})),
            &[
                ("x-graphrt-task", "extract"),
                ("x-graphrt-pin-tier", "ultra"),
            ],
        ),
    )
    .await;
    assert_eq!(res.headers["x-graphrt-tier"], "lite");
}
