#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
//! The sampling fields and a forced tool choice on the Claude models that refuse them, against a
//! fake Anthropic and the mock provider. Claude 4.7 and later take no `temperature`, `top_p` or
//! `top_k` other than their defaults, and Opus and Sonnet 5.5 and 5.6, Fable and Mythos 5.1 and
//! 5.2 refuse a forced tool. The router leaves the fields out, routes a forced tool to a model
//! that takes it, and answers a named model that refuses it with a clear 400. No real model.

mod common;

use std::sync::Arc;

use axum::Router;
use common::fake::{Answer, Fake, claude, router_for, sse, start_fake};
use common::*;
use graphrt_router::app::{AppState, app};
use graphrt_router::meter::Meter;
use graphrt_router::provider::Registry;
use graphrt_router::provider::anthropic::AnthropicProvider;
use graphrt_router::provider::mock::{MockFailure, MockProvider};
use graphrt_router::routing::{Planner, RoutingStore};
use serde_json::{Value, json};

fn message_reply() -> Value {
    json!({
        "id": "msg_01", "type": "message", "role": "assistant", "model": "claude-x",
        "content": [{"type": "text", "text": "ok"}],
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 5, "output_tokens": 2}
    })
}

fn stream_events() -> String {
    sse(&[
        (
            "message_start",
            json!({"type": "message_start", "message": {"id": "msg_1", "model": "claude-x",
                "usage": {"input_tokens": 5, "output_tokens": 1}}}),
        ),
        (
            "content_block_start",
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        ),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "ok"}}),
        ),
        (
            "content_block_stop",
            json!({"type": "content_block_stop", "index": 0}),
        ),
        (
            "message_delta",
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 2}}),
        ),
        ("message_stop", json!({"type": "message_stop"})),
    ])
}

fn sent(fake: &Fake) -> Vec<Value> {
    fake.seen
        .lock()
        .unwrap()
        .iter()
        .map(|(_, v)| v.clone())
        .collect()
}

fn last_sent(fake: &Fake) -> Value {
    sent(fake).last().cloned().expect("anthropic was called")
}

fn sampling_of(v: &Value) -> (Option<Value>, Option<Value>, Option<Value>) {
    (
        v.get("temperature").cloned(),
        v.get("top_p").cloned(),
        v.get("top_k").cloned(),
    )
}

/// A router with only Anthropic behind it, named models only.
async fn claude_router() -> (Router, Fake) {
    let (url, fake) = start_fake(Answer::Json(message_reply())).await;
    (router_for(&url, Some("sk-configured")), fake)
}

// --- temperature and top_p on a named Claude model -----------------------------------------

#[tokio::test]
async fn temperature_and_top_p_are_left_out_alone_and_together_for_claude_4_7_and_later() {
    let (router, fake) = claude_router().await;
    for model in [
        "claude-opus-5-5",
        "claude-sonnet-5-5",
        "claude-haiku-5-5",
        "claude-opus-5-6",
        "claude-sonnet-5-6",
        "claude-fable-5-2",
        "claude-mythos-5-1",
        "claude-mythos-preview",
        "claude-opus-4-7",
        "claude-opus-4-8",
        "claude-opus-5",
    ] {
        for extra in [
            json!({"temperature": 0.2}),
            json!({"top_p": 0.9}),
            json!({"temperature": 0.2, "top_p": 0.9}),
            json!({"temperature": 1, "top_p": 0.99}),
        ] {
            let mut body = claude(extra.clone());
            body["model"] = json!(model);
            let r = send(&router, post(&body, &[])).await;
            assert_eq!(r.status, 200, "{model} {extra}: {}", r.body);
            let s = last_sent(&fake);
            assert_eq!(s["model"], model);
            assert_eq!(sampling_of(&s), (None, None, None), "{model} {extra}");
        }
    }
}

#[tokio::test]
async fn a_newer_claude_the_router_does_not_know_is_treated_as_refusing() {
    let (router, fake) = claude_router().await;
    for model in [
        "claude-opus-6",
        "claude-sonnet-5-7",
        "claude-haiku-6-1",
        "claude-fable-6",
        "claude-nova-1",
    ] {
        let mut body = claude(json!({"temperature": 0.3, "top_p": 0.5}));
        body["model"] = json!(model);
        let r = send(&router, post(&body, &[])).await;
        assert_eq!(r.status, 200, "{model}: {}", r.body);
        assert_eq!(
            sampling_of(&last_sent(&fake)),
            (None, None, None),
            "{model}"
        );
    }
}

#[tokio::test]
async fn older_claude_models_keep_what_they_accept() {
    let (router, fake) = claude_router().await;
    // Claude 3 and 4.0 to 4.1 take both.
    for model in [
        "claude-3-5-haiku-20241022",
        "claude-sonnet-4-20250514",
        "claude-opus-4-1",
    ] {
        let mut body = claude(json!({"temperature": 0.25, "top_p": 0.5}));
        body["model"] = json!(model);
        let r = send(&router, post(&body, &[])).await;
        assert_eq!(r.status, 200, "{model}: {}", r.body);
        assert_eq!(
            sampling_of(&last_sent(&fake)),
            (Some(json!(0.25)), Some(json!(0.5)), None),
            "{model}"
        );
    }
    // Claude 4.5 and 4.6 take one of them, never both: the temperature is kept.
    for model in [
        "claude-sonnet-4-5",
        "claude-sonnet-4-5-20250929",
        "claude-haiku-4-5",
        "claude-opus-4-5-20251101",
        "claude-opus-4-6",
        "claude-sonnet-4-6",
    ] {
        for (extra, expected) in [
            (
                json!({"temperature": 0.25}),
                (Some(json!(0.25)), None, None),
            ),
            (json!({"top_p": 0.5}), (None, Some(json!(0.5)), None)),
            (
                json!({"temperature": 0.25, "top_p": 0.5}),
                (Some(json!(0.25)), None, None),
            ),
        ] {
            let mut body = claude(extra.clone());
            body["model"] = json!(model);
            let r = send(&router, post(&body, &[])).await;
            assert_eq!(r.status, 200, "{model} {extra}: {}", r.body);
            assert_eq!(sampling_of(&last_sent(&fake)), expected, "{model} {extra}");
        }
    }
}

#[tokio::test]
async fn a_stream_and_an_own_key_leave_them_out_too() {
    let (url, fake) = start_fake(Answer::Sse(stream_events(), 64)).await;
    let router = router_for(&url, Some("sk-configured"));
    let body = claude(json!({
        "model": "claude-sonnet-5-5", "stream": true, "temperature": 0.1, "top_p": 0.2
    }));
    let r = send(&router, post(&body, &[])).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.body.contains("[DONE]"), "{}", r.body);
    assert_eq!(sampling_of(&last_sent(&fake)), (None, None, None));

    let r = send(
        &router,
        post(&body, &[("x-graphrt-provider-key", "sk-ant-own")]),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let seen = fake.seen.lock().unwrap().last().cloned().unwrap();
    assert_eq!(seen.0["x-api-key"], "sk-ant-own");
    assert_eq!(sampling_of(&seen.1), (None, None, None));
}

// --- a forced tool on a named Claude model ---------------------------------------------------

fn tools() -> Value {
    json!([{"type": "function", "function": {"name": "lookup", "description": "Look it up",
        "parameters": {"type": "object", "properties": {"q": {"type": "string"}}}}}])
}

fn named_choice() -> Value {
    json!({"type": "function", "function": {"name": "lookup"}})
}

#[tokio::test]
async fn a_named_claude_that_refuses_a_forced_tool_is_a_clear_400_and_is_never_called() {
    let (router, fake) = claude_router().await;
    for model in [
        "claude-opus-5-5",
        "claude-opus-5-6",
        "claude-sonnet-5-5",
        "claude-sonnet-5-6",
        "claude-fable-5-1",
        "claude-fable-5-2",
        "claude-mythos-5-1",
        "claude-mythos-5-2",
    ] {
        for choice in [json!("required"), named_choice()] {
            for (stream, headers) in [
                (false, vec![]),
                (true, vec![]),
                (false, vec![("x-graphrt-provider-key", "sk-ant-own")]),
            ] {
                let body = claude(json!({
                    "model": model, "tools": tools(), "tool_choice": choice, "stream": stream
                }));
                let r = send(&router, post(&body, &headers)).await;
                assert_eq!(r.status, 400, "{model} {choice}: {}", r.body);
                let v = r.json();
                assert_eq!(v["error"]["code"], "unsupported_tool_choice", "{v}");
                assert_eq!(v["error"]["type"], "invalid_request_error", "{v}");
                let msg = v["error"]["message"].as_str().unwrap();
                assert!(msg.contains(model), "{msg}");
                assert!(msg.contains("auto"), "says what to do instead: {msg}");
            }
        }
    }
    assert!(
        sent(&fake).is_empty(),
        "the model is never swapped or called"
    );
}

#[tokio::test]
async fn a_named_claude_that_takes_a_forced_tool_gets_it_as_asked() {
    let (router, fake) = claude_router().await;
    for model in ["claude-haiku-5-5", "claude-opus-5", "claude-sonnet-4-6"] {
        for (choice, expected) in [
            (json!("required"), json!({"type": "any"})),
            (named_choice(), json!({"type": "tool", "name": "lookup"})),
        ] {
            let body = claude(json!({"model": model, "tools": tools(), "tool_choice": choice}));
            let r = send(&router, post(&body, &[])).await;
            assert_eq!(r.status, 200, "{model}: {}", r.body);
            let s = last_sent(&fake);
            assert_eq!(s["model"], model);
            assert_eq!(s["tool_choice"], expected, "{model}");
        }
    }
    // auto and none are fine on every model.
    for choice in ["auto", "none"] {
        let body =
            claude(json!({"model": "claude-sonnet-5-5", "tools": tools(), "tool_choice": choice}));
        let r = send(&router, post(&body, &[])).await;
        assert_eq!(r.status, 200, "{choice}: {}", r.body);
    }
}

// --- graphrt-auto ----------------------------------------------------------------------------

fn price(provider: &str, i: u64, o: u64) -> Value {
    json!({"provider": provider, "input_usd_micro_per_mtok": i, "output_usd_micro_per_mtok": o})
}

/// The built in tiers in shape: lite starts with a model that is not Claude, standard with Claude
/// Sonnet 5.5 and a backup, pro has Claude Opus 5.5 only.
fn routing() -> Value {
    json!({
        "version": 1,
        "models": {
            "mock-lite": price("mock", 300_000, 2_500_000),
            "claude-haiku-5-5": price("anthropic", 100_000, 500_000),
            "claude-sonnet-5-5": price("anthropic", 2_000_000, 10_000_000),
            "mock-standard": price("mock", 2_000_000, 12_000_000),
            "claude-opus-5-5": price("anthropic", 4_000_000, 20_000_000),
        },
        "tiers": {
            "lite": {"models": ["mock-lite", "claude-haiku-5-5"]},
            "standard": {"models": ["claude-sonnet-5-5", "mock-standard", "claude-haiku-5-5"]},
            "pro": {"models": ["claude-opus-5-5"]},
        },
        "rules": {"hints": {"extract": "lite", "code": "standard", "analyze": "pro"}},
    })
}

struct Rig {
    router: Router,
    fake: Fake,
    mock: MockProvider,
}

async fn routed_rig(meter: Arc<dyn Meter>, cfg: &Value, answer: Answer) -> Rig {
    let (url, fake) = start_fake(answer).await;
    let mock = MockProvider::new();
    let registry = Registry::new()
        .with(Arc::new(
            AnthropicProvider::new(&url, Some("sk-configured".into())).unwrap(),
        ))
        .with(Arc::new(mock.clone()));
    let state = AppState::new(registry, meter, &config(&[]));
    let path = write_routing(&temp_dir(), cfg);
    let store = Arc::new(RoutingStore::from_file(&path, state.registry()).expect("config valid"));
    let planner = Planner::new(store, None);
    Rig {
        router: app(state.with_routing(Arc::new(planner))),
        fake,
        mock,
    }
}

fn task(h: &'static str) -> [(&'static str, &'static str); 2] {
    [("x-graphrt-user", "alice"), ("x-graphrt-task", h)]
}

fn reserved(meter: &TestMeter) -> Vec<String> {
    meter
        .events()
        .into_iter()
        .filter_map(|e| match e {
            Event::Reserve { model, .. } => Some(model),
            _ => None,
        })
        .collect()
}

fn forced(choice: Value, extra: Value) -> Value {
    let mut body = auto_request(json!({"tools": tools(), "tool_choice": choice}));
    if let (Some(b), Some(e)) = (body.as_object_mut(), extra.as_object()) {
        for (k, v) in e {
            b.insert(k.clone(), v.clone());
        }
    }
    body
}

#[tokio::test]
async fn graphrt_auto_leaves_the_sampling_fields_out_for_the_claude_it_picks() {
    let meter = TestMeter::new();
    let rig = routed_rig(meter.clone(), &routing(), Answer::Json(message_reply())).await;
    let body = auto_request(json!({"temperature": 0.2, "top_p": 0.9}));
    let r = send(&rig.router, post(&body, &task("code"))).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.headers["x-graphrt-tier"], "standard");
    let s = last_sent(&rig.fake);
    assert_eq!(s["model"], "claude-sonnet-5-5");
    assert_eq!(sampling_of(&s), (None, None, None));
}

#[tokio::test]
async fn without_a_forced_tool_the_tier_keeps_its_first_model() {
    let meter = TestMeter::new();
    let rig = routed_rig(meter.clone(), &routing(), Answer::Json(message_reply())).await;
    for choice in [json!("auto"), json!("none")] {
        let r = send(&rig.router, post(&forced(choice, json!({})), &task("code"))).await;
        assert_eq!(r.status, 200, "{}", r.body);
        assert_eq!(last_sent(&rig.fake)["model"], "claude-sonnet-5-5");
    }
    assert_eq!(rig.mock.calls(), 0);
}

#[tokio::test]
async fn a_forced_tool_in_standard_goes_to_the_next_model_of_the_tier_and_is_held_and_priced_as_it()
{
    for choice in [json!("required"), named_choice()] {
        let meter = TestMeter::new();
        let rig = routed_rig(meter.clone(), &routing(), Answer::Json(message_reply())).await;
        let r = send(
            &rig.router,
            post(&forced(choice.clone(), json!({})), &task("code")),
        )
        .await;
        assert_eq!(r.status, 200, "{choice}: {}", r.body);
        assert_eq!(r.headers["x-graphrt-tier"], "standard");
        assert!(
            sent(&rig.fake).is_empty(),
            "Claude Sonnet 5.5 is never asked"
        );
        assert_eq!(rig.mock.calls(), 1);
        assert_eq!(reserved(&meter), vec!["mock-standard"]);
        meter.wait_for(2).await;
        let commits = meter.commits.lock().unwrap().clone();
        assert_eq!(commits.len(), 1);
        assert_eq!(
            commits[0].model, "mock-standard",
            "priced as the model that answered"
        );
        assert_eq!(commits[0].route_tier, Some("standard"));
        let v = r.json();
        assert_eq!(v["model"], "mock-standard");
    }
}

#[tokio::test]
async fn a_forced_tool_streamed_goes_to_a_model_that_takes_it() {
    let meter = TestMeter::new();
    let rig = routed_rig(meter.clone(), &routing(), Answer::Sse(stream_events(), 64)).await;
    let r = send(
        &rig.router,
        post(
            &forced(json!("required"), json!({"stream": true})),
            &task("code"),
        ),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.body.contains("[DONE]"), "{}", r.body);
    assert!(sent(&rig.fake).is_empty());
    assert_eq!(rig.mock.calls(), 1);
    assert_eq!(reserved(&meter), vec!["mock-standard"]);
}

#[tokio::test]
async fn a_forced_tool_in_lite_keeps_lite_and_its_claude_backup_takes_it() {
    let meter = TestMeter::new();
    let rig = routed_rig(meter.clone(), &routing(), Answer::Json(message_reply())).await;
    // The first model of lite is down: Claude Haiku 5.5 takes a forced tool and answers.
    rig.mock.set_down(Some(MockFailure::Unavailable));
    let r = send(
        &rig.router,
        post(&forced(json!("required"), json!({})), &task("extract")),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.headers["x-graphrt-tier"], "lite");
    let s = last_sent(&rig.fake);
    assert_eq!(s["model"], "claude-haiku-5-5");
    assert_eq!(s["tool_choice"], json!({"type": "any"}));
}

#[tokio::test]
async fn a_fallback_in_the_middle_of_the_chain_skips_the_claude_that_refuses() {
    let meter = TestMeter::new();
    let rig = routed_rig(meter.clone(), &routing(), Answer::Json(message_reply())).await;
    // standard is Sonnet 5.5 (refuses), the mock (down), then Haiku 5.5 (takes it).
    rig.mock.set_down(Some(MockFailure::Unavailable));
    let r = send(
        &rig.router,
        post(&forced(json!("required"), json!({})), &task("code")),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.headers["x-graphrt-tier"], "standard");
    let models: Vec<Value> = sent(&rig.fake).iter().map(|s| s["model"].clone()).collect();
    assert_eq!(
        models,
        vec![json!("claude-haiku-5-5")],
        "Sonnet 5.5 is never asked"
    );
    // Held as the first model that takes the tool, never as Sonnet 5.5.
    assert_eq!(reserved(&meter), vec!["mock-standard"]);
    meter.wait_for(2).await;
    let commits = meter.commits.lock().unwrap().clone();
    let served = commits[0]
        .served_by
        .as_ref()
        .expect("a fallback names who served");
    assert_eq!(served.model, "claude-haiku-5-5");
}

#[tokio::test]
async fn a_tier_with_no_model_that_takes_a_forced_tool_is_served_by_the_nearest_tier_that_has_one()
{
    let meter = TestMeter::new();
    let rig = routed_rig(meter.clone(), &routing(), Answer::Json(message_reply())).await;
    // pro has Claude Opus 5.5 only and nothing above it: standard serves, with its own model.
    let r = send(
        &rig.router,
        post(&forced(json!("required"), json!({})), &task("analyze")),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.headers["x-graphrt-tier"], "standard");
    assert!(sent(&rig.fake).is_empty(), "Claude Opus 5.5 is never asked");
    assert_eq!(reserved(&meter), vec!["mock-standard"]);
    meter.wait_for(2).await;
    assert_eq!(meter.commits.lock().unwrap()[0].model, "mock-standard");
    assert_eq!(
        meter.commits.lock().unwrap()[0].route_tier,
        Some("standard")
    );

    // The same request without a forced tool still goes to pro.
    let r = send(
        &rig.router,
        post(&forced(json!("auto"), json!({})), &task("analyze")),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.headers["x-graphrt-tier"], "pro");
    assert_eq!(last_sent(&rig.fake)["model"], "claude-opus-5-5");
}

#[tokio::test]
async fn when_no_model_of_any_tier_takes_a_forced_tool_the_answer_is_a_clear_400() {
    let cfg = json!({
        "version": 1,
        "models": {
            "claude-sonnet-5-5": price("anthropic", 2_000_000, 10_000_000),
            "claude-opus-5-5": price("anthropic", 4_000_000, 20_000_000),
        },
        "tiers": {
            "lite": {"models": ["claude-sonnet-5-5"]},
            "standard": {"models": ["claude-sonnet-5-5"]},
            "pro": {"models": ["claude-opus-5-5"]},
        },
        "rules": {"hints": {"code": "standard"}},
    });
    let meter = TestMeter::new();
    let rig = routed_rig(meter.clone(), &cfg, Answer::Json(message_reply())).await;
    let r = send(
        &rig.router,
        post(&forced(json!("required"), json!({})), &task("code")),
    )
    .await;
    assert_eq!(r.status, 400, "{}", r.body);
    let v = r.json();
    assert_eq!(v["error"]["code"], "unsupported_tool_choice", "{v}");
    assert!(
        v["error"]["message"].as_str().unwrap().contains("auto"),
        "{v}"
    );
    assert!(sent(&rig.fake).is_empty());
    assert!(reserved(&meter).is_empty(), "nothing is held");
}

#[tokio::test]
async fn escalation_after_a_forced_tool_also_skips_the_claude_that_refuses() {
    // lite answers with bad JSON, so the request is redone one tier up: standard, where
    // Sonnet 5.5 refuses a forced tool and the mock takes it.
    let meter = TestMeter::new();
    let rig = routed_rig(meter.clone(), &routing(), Answer::Json(message_reply())).await;
    rig.mock
        .push(graphrt_router::provider::mock::Script::Reply {
            pieces: vec!["not json".into()],
            usage: graphrt_router::provider::Usage {
                input: 10,
                output: 2,
                ..Default::default()
            },
            finish: graphrt_router::provider::FinishReason::Stop,
        });
    let body = forced(
        json!("required"),
        json!({"response_format": {"type": "json_object"}}),
    );
    let r = send(&rig.router, post(&body, &task("extract"))).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(sent(&rig.fake).is_empty(), "Sonnet 5.5 is never asked");
    assert_eq!(reserved(&meter), vec!["mock-lite", "mock-standard"]);
}
