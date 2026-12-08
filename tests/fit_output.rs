#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
//! A request whose full hold the wallet cannot cover can be held with a lower `max_tokens`
//! instead of being refused, when the client asks for it (`x-graphrt-fit-output: balance`) or
//! the deployment made it the default. The billing fake prices a hold as (input + output) * 1000
//! micro, a straight line like the real one.

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use common::billing_fake::{FakeBilling, SERVICE_TOKEN};
use common::*;
use graphrt_router::meter::{BillingMeter, BillingSettings};
use graphrt_router::provider::mock::{MockProvider, Script};
use graphrt_router::provider::{FinishReason, Registry, Usage};
use serde_json::json;

struct Rig {
    router: Router,
    mock: MockProvider,
    billing: FakeBilling,
}

/// A wallet of `balance` micro. The confirmation is off unless `extra` says otherwise.
async fn rig(balance: i64, extra: &[(&str, &str)]) -> Rig {
    let billing = FakeBilling::start().await;
    billing.set_balance("user", "alice", balance);
    let mut s = BillingSettings::new(&billing.url, SERVICE_TOKEN);
    s.retry_delay = Duration::from_millis(5);
    s.timeout = Duration::from_secs(2);
    let meter = BillingMeter::new(s).expect("client builds");
    let mock = MockProvider::new();
    let registry = Registry::new().with(Arc::new(mock.clone()));
    let mut env = vec![
        ("ROUTER_CONFIRM_THRESHOLD_PCT", "100"),
        ("ROUTER_FIT_OUTPUT_MIN_TOKENS", "1"),
    ];
    env.extend_from_slice(extra);
    let router = router_with(registry, Arc::new(meter), &config(&env));
    Rig {
        router,
        mock,
        billing,
    }
}

fn reply() -> Script {
    Script::Reply {
        pieces: vec!["hello".into()],
        usage: Usage {
            input: 10,
            output: 5,
            ..Usage::default()
        },
        finish: FinishReason::Stop,
    }
}

const ALICE: (&str, &str) = ("x-graphrt-user", "alice");
const FIT: (&str, &str) = ("x-graphrt-fit-output", "balance");

// The input of "hello there" is held as 16 tokens. 100 output tokens: (16 + 100) * 1000 = 116,000.

#[tokio::test]
async fn without_the_ask_a_hold_the_wallet_cannot_cover_is_refused_as_before() {
    let r = rig(50_000, &[]).await;
    let res = send(
        &r.router,
        post(&chat_request(json!({"max_tokens": 100})), &[ALICE]),
    )
    .await;
    assert_eq!(res.status, 402, "{}", res.body);
    assert_eq!(res.json()["error"]["code"], "insufficient_credit");
    assert_eq!(r.billing.calls().len(), 1, "one hold asked, no second try");
    assert_eq!(r.mock.calls(), 0);
    assert!(!res.headers.contains_key("x-graphrt-max-tokens"));
}

#[tokio::test]
async fn with_the_ask_the_request_is_held_and_run_with_a_limit_that_fits() {
    let r = rig(50_000, &[]).await;
    r.mock.push(reply());
    let res = send(
        &r.router,
        post(&chat_request(json!({"max_tokens": 100})), &[ALICE, FIT]),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.body);
    let granted: u64 = res.headers["x-graphrt-max-tokens"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        (30..=33).contains(&granted),
        "49,000 of room for 16 input tokens is 33 output tokens at most: {granted}"
    );
    assert_eq!(res.headers["x-graphrt-max-tokens-asked"], "100");
    assert_eq!(res.headers["x-graphrt-max-tokens-limited-by"], "balance");
    // The model was called with what was held, not with what was asked.
    assert_eq!(r.mock.last_request().unwrap().max_tokens, granted);
    // Holds: the full one was refused, so the calls are: refused, refused, held, commit.
    let calls = r.billing.calls();
    let holds: Vec<_> = calls
        .iter()
        .filter(|c| c.path.ends_with("/v1/holds"))
        .collect();
    assert!(holds.len() >= 2 && holds.len() <= 4, "{}", holds.len());
    assert!(holds[0].key.starts_with("hold:req_") && !holds[0].key.contains(":fit"));
    assert!(holds[1].key.ends_with(":fit1"), "{}", holds[1].key);
    let rid = holds[0].key.trim_start_matches("hold:");
    assert!(
        holds.iter().all(|h| h.key.contains(rid)),
        "one request id on every try"
    );
    let last = holds.last().unwrap();
    assert_eq!(last.body["estimate"]["max_output_tokens"], granted);
    assert!(calls.last().unwrap().path.ends_with("/commit"));
    // The wallet pays for what was used (10 in, 5 out: 35,000) and never goes under zero.
    assert_eq!(r.billing.balance("user", "alice"), 50_000 - 35_000);
    assert!(r.billing.available("user", "alice") >= 0);
}

#[tokio::test]
async fn a_stream_says_it_too_and_the_json_body_names_the_numbers() {
    let r = rig(50_000, &[]).await;
    r.mock.push(reply());
    let res = send(
        &r.router,
        post(
            &chat_request(json!({"max_tokens": 100, "stream": true})),
            &[ALICE, FIT],
        ),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(res.headers["x-graphrt-max-tokens-asked"], "100");
    assert_eq!(res.headers["x-graphrt-max-tokens-limited-by"], "balance");
    assert!(r.mock.last_request().unwrap().max_tokens < 100);
}

#[tokio::test]
async fn a_request_that_fits_is_not_touched_and_says_nothing() {
    let r = rig(50_000, &[]).await;
    r.mock.push(reply());
    let res = send(
        &r.router,
        post(&chat_request(json!({"max_tokens": 20})), &[ALICE, FIT]),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert!(!res.headers.contains_key("x-graphrt-max-tokens"));
    assert_eq!(r.mock.last_request().unwrap().max_tokens, 20);
    assert_eq!(r.billing.calls().len(), 2, "one hold, one commit");
}

#[tokio::test]
async fn the_deployment_can_make_it_the_default_and_a_client_can_still_say_none() {
    let r = rig(50_000, &[("ROUTER_FIT_OUTPUT_DEFAULT", "1")]).await;
    r.mock.push(reply());
    let fitted = send(
        &r.router,
        post(&chat_request(json!({"max_tokens": 100})), &[ALICE]),
    )
    .await;
    assert_eq!(fitted.status, 200, "{}", fitted.body);
    assert!(fitted.headers.contains_key("x-graphrt-max-tokens"));
    let refused = send(
        &r.router,
        post(
            &chat_request(json!({"max_tokens": 100})),
            &[ALICE, ("x-graphrt-fit-output", "none")],
        ),
    )
    .await;
    assert_eq!(refused.status, 402, "{}", refused.body);
}

#[tokio::test]
async fn the_per_request_limit_of_the_free_credit_fits_too() {
    let r = rig(10_000_000, &[]).await;
    r.billing.set_trial_limit(100_000);
    r.mock.push(reply());
    let res = send(
        &r.router,
        post(&chat_request(json!({"max_tokens": 1000})), &[ALICE, FIT]),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(
        res.headers["x-graphrt-max-tokens-limited-by"],
        "trial_limit"
    );
    let granted: u64 = res.headers["x-graphrt-max-tokens"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((78..=82).contains(&granted), "{granted}");
}

#[tokio::test]
async fn nothing_worth_sending_still_ends_as_the_refusal_it_was() {
    // The wallet holds the input and 20 output tokens; the default minimum is 1,024.
    let r = rig(36_000, &[("ROUTER_FIT_OUTPUT_MIN_TOKENS", "1024")]).await;
    let res = send(
        &r.router,
        post(&chat_request(json!({"max_tokens": 4000})), &[ALICE, FIT]),
    )
    .await;
    assert_eq!(res.status, 402, "{}", res.body);
    assert_eq!(res.json()["error"]["code"], "insufficient_credit");
    assert_eq!(r.mock.calls(), 0);
    // Whatever was asked of billing, nothing stays held.
    assert_eq!(r.billing.available("user", "alice"), 36_000);
}

#[tokio::test]
async fn the_confirmation_says_what_the_request_will_be_cut_to() {
    // The fitted hold is nearly all of the wallet, so the usual confirmation applies, and the 402
    // says the limit so the person agrees to the request that will really run.
    let r = rig(50_000, &[("ROUTER_CONFIRM_THRESHOLD_PCT", "25")]).await;
    let body = chat_request(json!({"max_tokens": 100}));
    let first = send(&r.router, post(&body, &[ALICE, FIT])).await;
    assert_eq!(first.status, 402, "{}", first.body);
    let e = &first.json()["error"];
    assert_eq!(e["code"], "confirm_required");
    assert_eq!(e["max_tokens_asked"], 100);
    assert!(e["max_tokens_granted"].as_u64().unwrap() <= 33);
    let token = e["confirm_token"].as_str().unwrap().to_owned();
    r.mock.push(reply());
    let ok = send(
        &r.router,
        post(&body, &[ALICE, FIT, ("x-graphrt-confirm", &token)]),
    )
    .await;
    assert_eq!(ok.status, 200, "{}", ok.body);
    assert_eq!(ok.headers["x-graphrt-max-tokens-asked"], "100");
    assert_eq!(r.billing.available("user", "alice"), 15_000);
}
