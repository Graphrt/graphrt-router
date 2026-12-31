#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
//! What follows a forced tool on `graphrt-auto` once Claude is left out: no second paid call to
//! the model that just answered, Gemini call ids that carry a long thought signature, and a
//! history from Claude sent to Gemini. Fake providers only, no real model.

mod common;

use std::sync::Arc;

use axum::Router;
use common::fake::{Answer, Fake, start_fake};
use common::http_fake::{self, HttpFake};
use common::*;
use graphrt_router::app::{AppState, app};
use graphrt_router::meter::{Meter, NoopMeter};
use graphrt_router::provider::anthropic::AnthropicProvider;
use graphrt_router::provider::gemini::GeminiProvider;
use graphrt_router::provider::mock::{MockFailure, MockProvider, Script};
use graphrt_router::provider::openai::OpenAiProvider;
use graphrt_router::provider::{FinishReason, Registry, Usage};
use graphrt_router::routing::{Planner, RoutingStore};
use serde_json::{Value, json};

fn tools() -> Value {
    json!([
        {"type": "function", "function": {"name": "lookup", "parameters": {"type": "object", "properties": {"q": {"type": "string"}}}}},
        {"type": "function", "function": {"name": "clock", "parameters": {"type": "object"}}}
    ])
}

// --- no escalation to the model that just answered ------------------------------------------

fn price(provider: &str, i: u64, o: u64) -> Value {
    json!({"provider": provider, "input_usd_micro_per_mtok": i, "output_usd_micro_per_mtok": o})
}

/// The live tiers in shape: standard and pro differ only in their Claude model, then the same
/// two backups (`mock-a` stands for Gemini 3.1 Pro, `alt-b` for the Azure model).
fn live_tiers(pro_backups: &[&str]) -> Value {
    let mut pro = vec![json!("claude-opus-5-5")];
    pro.extend(pro_backups.iter().map(|m| json!(m)));
    json!({
        "version": 1,
        "models": {
            "mock-lite": price("mock", 300_000, 2_500_000),
            "claude-sonnet-5-5": price("anthropic", 2_000_000, 10_000_000),
            "mock-a": price("mock", 2_000_000, 10_000_000),
            "alt-b": price("alt", 750_000, 4_500_000),
            "claude-opus-5-5": price("anthropic", 4_000_000, 20_000_000),
        },
        "tiers": {
            "lite": {"models": ["mock-lite"]},
            "standard": {"models": ["claude-sonnet-5-5", "mock-a", "alt-b"]},
            "pro": {"models": pro},
        },
        "rules": {"hints": {"extract": "lite", "code": "standard", "analyze": "pro"}},
    })
}

struct Rig {
    router: Router,
    claude: Fake,
    mock: MockProvider,
    alt: MockProvider,
}

fn blank_claude() -> Value {
    json!({"id": "msg_1", "type": "message", "role": "assistant", "model": "claude-x",
        "content": [{"type": "text", "text": ""}], "stop_reason": "end_turn",
        "usage": {"input_tokens": 5, "output_tokens": 1}})
}

fn blank() -> Script {
    Script::Reply {
        pieces: vec![String::new()],
        usage: Usage {
            input: 20,
            output: 1,
            ..Usage::default()
        },
        finish: FinishReason::Length,
    }
}

async fn rig(meter: Arc<dyn Meter>, cfg: &Value) -> Rig {
    let (url, claude) = start_fake(Answer::Json(blank_claude())).await;
    let mock = MockProvider::new();
    let alt = MockProvider::with_identity("alt", "alt-");
    let registry = Registry::new()
        .with(Arc::new(
            AnthropicProvider::new(&url, Some("sk-configured".into())).unwrap(),
        ))
        .with(Arc::new(mock.clone()))
        .with(Arc::new(alt.clone()));
    let state = AppState::new(registry, meter, &config(&[]));
    let path = write_routing(&temp_dir(), cfg);
    let store = Arc::new(RoutingStore::from_file(&path, state.registry()).expect("config valid"));
    Rig {
        router: app(state.with_routing(Arc::new(Planner::new(store, None)))),
        claude,
        mock,
        alt,
    }
}

fn forced_auto() -> Value {
    auto_request(json!({"tools": tools(), "tool_choice": "required", "max_tokens": 200}))
}

const CODE: [(&str, &str); 2] = [("x-graphrt-user", "alice"), ("x-graphrt-task", "code")];

fn holds(meter: &TestMeter) -> Vec<String> {
    meter
        .events()
        .into_iter()
        .filter_map(|e| match e {
            Event::Reserve { model, .. } => Some(model),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn an_empty_answer_is_not_redone_on_the_same_model_one_tier_up() {
    let meter = TestMeter::new();
    let r = rig(meter.clone(), &live_tiers(&["mock-a", "alt-b"])).await;
    r.mock.push(blank());
    let res = send(&r.router, post(&forced_auto(), &CODE)).await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(res.headers["x-graphrt-tier"], "standard");
    assert!(res.headers.get("x-graphrt-escalated").is_none());
    assert_eq!(r.mock.calls(), 1, "one call");
    assert_eq!(holds(&meter), vec!["mock-a"], "one hold");
    meter.wait_for(2).await;
    assert_eq!(meter.commits.lock().unwrap().len(), 1, "one commit");
}

#[tokio::test]
async fn after_a_fallback_inside_the_tier_the_model_that_answered_is_not_asked_again() {
    // The live order: standard and pro have the same backups, mock-a then alt-b. mock-a is down,
    // alt-b answers with nothing. One tier up mock-a is tried again (a different model), but
    // alt-b, which just answered, is not asked or charged a second time.
    let meter = TestMeter::new();
    let r = rig(meter.clone(), &live_tiers(&["mock-a", "alt-b"])).await;
    r.mock.set_down(Some(MockFailure::Unavailable));
    r.alt.push(blank());
    let res = send(&r.router, post(&forced_auto(), &CODE)).await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(res.headers["x-graphrt-tier"], "standard");
    assert!(res.headers.get("x-graphrt-escalated").is_none());
    assert_eq!(r.alt.calls(), 1, "one call to the model that answered");
    let events = meter.wait_for(4).await;
    assert_eq!(meter.commits.lock().unwrap().len(), 1, "one commit");
    let releases = events
        .iter()
        .filter(|e| matches!(e, Event::Release))
        .count();
    assert_eq!(releases, 1, "the second hold is released: {events:?}");
}

#[tokio::test]
async fn without_a_forced_tool_the_backup_that_answered_is_not_charged_twice_either() {
    // Claude is down in both tiers and mock-a (Gemini) answers with nothing. The redo one tier up
    // goes to Opus, then alt-b, never to mock-a again.
    let meter = TestMeter::new();
    let r = rig(meter.clone(), &live_tiers(&["mock-a", "alt-b"])).await;
    *r.claude.answer.lock().unwrap() = Answer::Status(
        503,
        json!({"type": "error", "error": {"type": "overloaded_error", "message": "busy"}}),
        None,
    );
    r.mock.push(blank());
    let body = auto_request(json!({"tools": tools(), "max_tokens": 200}));
    let res = send(&r.router, post(&body, &CODE)).await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(r.mock.calls(), 1, "mock-a is asked once");
    assert_eq!(r.alt.calls(), 1, "the redo goes to the next model");
    meter.wait_for(4).await;
    let commits = meter.commits.lock().unwrap().clone();
    let served: Vec<String> = commits
        .iter()
        .map(|c| {
            c.served_by
                .as_ref()
                .map_or(c.model.clone(), |s| s.model.clone())
        })
        .collect();
    assert_eq!(served, vec!["mock-a", "alt-b"], "mock-a is charged once");
}

#[tokio::test]
async fn without_a_forced_tool_sonnet_still_escalates_to_opus() {
    let meter = TestMeter::new();
    let r = rig(meter.clone(), &live_tiers(&["mock-a", "alt-b"])).await;
    let body = auto_request(json!({"tools": tools(), "max_tokens": 200}));
    let res = send(&r.router, post(&body, &CODE)).await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(res.headers["x-graphrt-escalated"], "true");
    let models: Vec<Value> = r
        .claude
        .seen
        .lock()
        .unwrap()
        .iter()
        .map(|(_, b)| b["model"].clone())
        .collect();
    assert_eq!(
        models,
        vec![json!("claude-sonnet-5-5"), json!("claude-opus-5-5")]
    );
    assert_eq!(holds(&meter).len(), 2);
}

// --- Gemini call ids with a long thought signature ------------------------------------------

/// About as long as the signatures Gemini 3.1 Pro sends.
fn signature(tag: char) -> String {
    let mut s: String = std::iter::repeat_n("Cq0BAb4+9vu/", 66).collect();
    s.push(tag);
    s.push_str("==");
    s
}

fn gemini_calls() -> Value {
    json!({"responseId": "r", "modelVersion": "gemini-3.1-pro-preview",
        "candidates": [{"content": {"role": "model", "parts": [
            {"functionCall": {"name": "lookup", "args": {"q": "a"}}, "thoughtSignature": signature('x')},
            {"functionCall": {"name": "clock", "args": {}}, "thoughtSignature": signature('y')}
        ]}, "finishReason": "STOP"}],
        "usageMetadata": {"promptTokenCount": 30, "candidatesTokenCount": 3}})
}

fn gemini_text() -> Value {
    json!({"responseId": "r", "modelVersion": "gemini-3.1-pro-preview",
        "candidates": [{"content": {"role": "model", "parts": [{"text": "done"}]}, "finishReason": "STOP"}],
        "usageMetadata": {"promptTokenCount": 30, "candidatesTokenCount": 3}})
}

fn claude_text() -> Value {
    json!({"id": "msg_1", "type": "message", "role": "assistant", "model": "claude-haiku-5-5",
        "content": [{"type": "text", "text": "done"}], "stop_reason": "end_turn",
        "usage": {"input_tokens": 5, "output_tokens": 1}})
}

fn azure_text() -> Value {
    json!({"id": "c", "model": "gpt", "choices": [{"index": 0,
        "message": {"role": "assistant", "content": "done"}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 5, "completion_tokens": 1}})
}

struct Three {
    router: Router,
    gemini: HttpFake,
    claude: Fake,
    azure: HttpFake,
}

async fn three() -> Three {
    let (g_url, gemini) = http_fake::start(http_fake::Answer::Json(gemini_calls())).await;
    let (c_url, claude) = start_fake(Answer::Json(claude_text())).await;
    let (a_url, azure) = http_fake::start(http_fake::Answer::Json(azure_text())).await;
    let registry = Registry::new()
        .with(Arc::new(
            GeminiProvider::new(g_url, Some("g".into())).unwrap(),
        ))
        .with(Arc::new(
            AnthropicProvider::new(&c_url, Some("k".into())).unwrap(),
        ))
        .with(Arc::new(
            OpenAiProvider::azure(&a_url, Some("k".into()), "2024-10-21").unwrap(),
        ));
    Three {
        router: router_with(registry, Arc::new(NoopMeter), &config(&[])),
        gemini,
        claude,
        azure,
    }
}

fn ask(model: &str, messages: Value, choice: Value) -> Value {
    json!({"model": model, "messages": messages, "tools": tools(), "tool_choice": choice})
}

/// The first answer (two calls with long signatures) and the history that sends both results back.
async fn history(t: &Three) -> (Vec<String>, Value) {
    let first = vec![json!({"role": "user", "content": "look it up"})];
    let res = send(
        &t.router,
        post(
            &ask("gemini-3.1-pro-preview", json!(first), json!("required")),
            &[],
        ),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.body);
    let msg = res.json()["choices"][0]["message"].clone();
    let ids: Vec<String> = msg["tool_calls"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ids.len(), 2);
    assert!(
        ids.iter().all(|id| id.len() > 800),
        "the signature rides in the id"
    );
    let mut messages = first;
    messages.push(msg);
    messages.push(json!({"role": "tool", "tool_call_id": ids[0], "content": "{\"a\": 1}"}));
    messages.push(json!({"role": "tool", "tool_call_id": ids[1], "content": "noon"}));
    (ids, json!(messages))
}

#[tokio::test]
async fn a_long_signature_goes_back_to_gemini_with_auto_and_with_required() {
    let t = three().await;
    let (_, messages) = history(&t).await;
    t.gemini.set(http_fake::Answer::Json(gemini_text()));
    for choice in [json!("auto"), json!("required")] {
        let res = send(
            &t.router,
            post(
                &ask("gemini-3.1-pro-preview", messages.clone(), choice.clone()),
                &[],
            ),
        )
        .await;
        assert_eq!(res.status, 200, "{choice}: {}", res.body);
        let sent = t.gemini.last().2;
        let parts = &sent["contents"][1]["parts"];
        assert_eq!(
            parts[0]["thoughtSignature"],
            json!(signature('x')),
            "{choice}"
        );
        assert_eq!(
            parts[1]["thoughtSignature"],
            json!(signature('y')),
            "{choice}"
        );
    }
}

#[tokio::test]
async fn a_long_signature_id_goes_to_claude_short_and_matching() {
    let t = three().await;
    let (_, messages) = history(&t).await;
    for choice in [json!("auto"), json!("required")] {
        let res = send(
            &t.router,
            post(
                &ask("claude-haiku-5-5", messages.clone(), choice.clone()),
                &[],
            ),
        )
        .await;
        assert_eq!(res.status, 200, "{choice}: {}", res.body);
        let sent = t.claude.seen.lock().unwrap().last().unwrap().1.clone();
        let calls = sent["messages"][1]["content"].as_array().unwrap().clone();
        let results = sent["messages"][2]["content"].as_array().unwrap().clone();
        for i in 0..2 {
            let id = calls[i]["id"].as_str().unwrap();
            assert!(id.len() <= 64, "{id}");
            assert_eq!(results[i]["tool_use_id"].as_str().unwrap(), id);
        }
        assert_ne!(calls[0]["id"], calls[1]["id"]);
    }
}

#[tokio::test]
async fn a_long_signature_id_goes_to_azure_short_and_matching() {
    let t = three().await;
    let (_, messages) = history(&t).await;
    for choice in [json!("auto"), json!("required")] {
        let res = send(
            &t.router,
            post(
                &ask("azure/gpt-mini", messages.clone(), choice.clone()),
                &[],
            ),
        )
        .await;
        assert_eq!(res.status, 200, "{choice}: {}", res.body);
        let sent = t.azure.last().2;
        let m = sent["messages"].as_array().unwrap();
        let calls = m[1]["tool_calls"].as_array().unwrap();
        for i in 0..2 {
            let id = calls[i]["id"].as_str().unwrap();
            assert!(id.len() <= 40, "{id}");
            assert_eq!(m[2 + i]["tool_call_id"].as_str().unwrap(), id);
        }
        assert_ne!(calls[0]["id"], calls[1]["id"]);
    }
}

// --- a history from Claude sent to Gemini 3 --------------------------------------------------

/// Two steps: one Claude made (no signature), then one with a real Gemini signature.
fn claude_history() -> Value {
    json!([
        {"role": "user", "content": "look it up"},
        {"role": "assistant", "content": null, "tool_calls": [
            {"id": "toolu_01A", "type": "function", "function": {"name": "lookup", "arguments": "{\"q\":\"a\"}"}},
            {"id": "toolu_01B", "type": "function", "function": {"name": "clock", "arguments": "{}"}}]},
        {"role": "tool", "tool_call_id": "toolu_01A", "content": "{\"a\": 1}"},
        {"role": "tool", "tool_call_id": "toolu_01B", "content": "noon"},
        {"role": "assistant", "content": null, "tool_calls": [
            {"id": "gm_0123.REAL==", "type": "function", "function": {"name": "lookup", "arguments": "{\"q\":\"b\"}"}}]},
        {"role": "tool", "tool_call_id": "gm_0123.REAL==", "content": "{\"b\": 2}"}
    ])
}

#[tokio::test]
async fn a_claude_call_in_the_history_gets_googles_value_for_another_models_call_on_gemini_3() {
    let t = three().await;
    t.gemini.set(http_fake::Answer::Json(gemini_calls()));
    for choice in [json!("required"), json!("auto")] {
        let res = send(
            &t.router,
            post(
                &ask("gemini-3.1-pro-preview", claude_history(), choice.clone()),
                &[],
            ),
        )
        .await;
        assert_eq!(res.status, 200, "{choice}: {}", res.body);
        let sent = t.gemini.last().2;
        let claude_step = &sent["contents"][1]["parts"];
        assert_eq!(
            claude_step[0]["thoughtSignature"], "skip_thought_signature_validator",
            "the first call of the message"
        );
        assert!(
            claude_step[1].get("thoughtSignature").is_none(),
            "only the first call"
        );
        assert_eq!(
            sent["contents"][3]["parts"][0]["thoughtSignature"], "REAL==",
            "a real signature is never replaced"
        );
    }
}

#[tokio::test]
async fn a_gemini_model_before_3_gets_no_made_up_signature() {
    let t = three().await;
    t.gemini.set(http_fake::Answer::Json(gemini_text()));
    let res = send(
        &t.router,
        post(
            &ask("gemini-2.5-flash", claude_history(), json!("required")),
            &[],
        ),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.body);
    let sent = t.gemini.last().2;
    assert!(
        sent["contents"][1]["parts"][0]
            .get("thoughtSignature")
            .is_none()
    );
}
