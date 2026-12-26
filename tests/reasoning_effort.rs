#![allow(clippy::expect_used, clippy::unwrap_used)]
//! `reasoning_effort` of the request reaches every provider in that provider's own words, for a
//! named model, a routed one and a caller's own key, and is left out where a model would refuse
//! it. Each provider is a fake of its API: no real call is made.

mod common;

use std::sync::Arc;

use axum::Router;
use common::http_fake::*;
use common::*;
use graphrt_router::app::{AppState, app};
use graphrt_router::meter::NoopMeter;
use graphrt_router::provider::anthropic::AnthropicProvider;
use graphrt_router::provider::aws::{AwsCredentials, AwsKeys};
use graphrt_router::provider::gemini::GeminiProvider;
use graphrt_router::provider::openai::OpenAiProvider;
use graphrt_router::provider::{Provider, Registry};
use graphrt_router::routing::{Planner, RoutingStore};
use serde_json::{Value, json};

fn router_of(provider: Arc<dyn Provider>) -> Router {
    router_with(
        Registry::new().with(provider),
        Arc::new(NoopMeter),
        &config(&[]),
    )
}

fn ask(model: &str, effort: Option<&str>) -> Value {
    let mut b = json!({"model": model, "messages": [{"role": "user", "content": "hello"}]});
    if let Some(e) = effort {
        b["reasoning_effort"] = json!(e);
    }
    b
}

fn claude_answer() -> Value {
    json!({
        "id": "m", "type": "message", "role": "assistant", "model": "claude-opus-5-5",
        "content": [{"type": "text", "text": "ok"}], "stop_reason": "end_turn",
        "usage": {"input_tokens": 5, "output_tokens": 3}
    })
}

fn openai_answer() -> Value {
    json!({
        "id": "c", "model": "m",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 5, "completion_tokens": 3}
    })
}

/// What the provider was sent for this request.
async fn sent(router: &Router, fake: &HttpFake, body: &Value, headers: &[(&str, &str)]) -> Value {
    let r = send(router, post(body, headers)).await;
    assert_eq!(r.status, 200, "{}", r.body);
    fake.last().2
}

#[tokio::test]
async fn claude_gets_it_as_output_config_effort() {
    let (url, fake) = start(Answer::Json(claude_answer())).await;
    let router = router_of(Arc::new(
        AnthropicProvider::new(&url, Some("k".into())).unwrap(),
    ));
    // Claude has no level under low. Only `none` on a model that can stop thinking turns it
    // off (next test); everywhere else it is the effort alone, as before.
    for (asked, said) in [
        ("none", "low"),
        ("minimal", "low"),
        ("low", "low"),
        ("medium", "medium"),
        ("high", "high"),
    ] {
        for model in ["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5"] {
            let body = sent(&router, &fake, &ask(model, Some(asked)), &[]).await;
            assert_eq!(body["output_config"]["effort"], said, "{model} {asked}");
            // The OpenAI name of the field is not Claude's.
            assert!(body.get("reasoning_effort").is_none());
            let off = asked == "none" && model == "claude-haiku-5-5";
            assert_eq!(
                body.get("thinking").is_some(),
                off,
                "{model} {asked}: {body}"
            );
        }
    }
    // Not asked for: the model's own default, nothing is sent.
    for model in ["claude-opus-5-5", "claude-haiku-5-5"] {
        let body = sent(&router, &fake, &ask(model, None), &[]).await;
        assert!(body.get("output_config").is_none(), "{body}");
        assert!(body.get("thinking").is_none(), "{body}");
    }
    // A model from before the setting would answer 400 to it.
    for old in ["claude-haiku-4-5", "claude-sonnet-4-5", "claude-opus-4-1"] {
        let body = sent(&router, &fake, &ask(old, Some("low")), &[]).await;
        assert!(body.get("output_config").is_none(), "{old}: {body}");
    }
}

/// `none` turns thinking off on the models that take `thinking: {"type": "disabled"}` (the
/// thinking types table of the Claude docs, read 2026-12-26), at `low` effort, which those
/// models allow it at. A model that always thinks would answer 400 to the field, so it gets
/// the `low` effort alone, as before. `minimal` does not turn thinking off anywhere.
#[tokio::test]
async fn none_turns_thinking_off_where_the_model_allows_it() {
    let (url, fake) = start(Answer::Json(claude_answer())).await;
    let router = router_of(Arc::new(
        AnthropicProvider::new(&url, Some("k".into())).unwrap(),
    ));
    for model in [
        "claude-haiku-5-5",
        "claude-haiku-5-5-20261101",
        "claude-opus-5",
        "claude-sonnet-5",
    ] {
        let body = sent(&router, &fake, &ask(model, Some("none")), &[]).await;
        assert_eq!(body["thinking"], json!({"type": "disabled"}), "{model}");
        assert_eq!(body["output_config"]["effort"], "low", "{model}");
        let body = sent(&router, &fake, &ask(model, Some("minimal")), &[]).await;
        assert!(body.get("thinking").is_none(), "{model} minimal: {body}");
        assert_eq!(body["output_config"]["effort"], "low", "{model}");
    }
    for model in [
        "claude-opus-5-6",
        "claude-opus-5-5",
        "claude-sonnet-5-6",
        "claude-sonnet-5-5",
        "claude-fable-5-2",
        "claude-fable-5-1",
        "claude-fable-5",
        "claude-mythos-5-2",
        // A Haiku the table does not name yet: not guessed.
        "claude-haiku-5-6",
    ] {
        let body = sent(&router, &fake, &ask(model, Some("none")), &[]).await;
        assert!(body.get("thinking").is_none(), "{model}: {body}");
        assert_eq!(body["output_config"]["effort"], "low", "{model}");
    }
    // The 4.x models do not think unless asked; nothing about thinking is sent to them.
    for model in ["claude-haiku-4-5", "claude-sonnet-4-6", "claude-opus-4-8"] {
        let body = sent(&router, &fake, &ask(model, Some("none")), &[]).await;
        assert!(body.get("thinking").is_none(), "{model}: {body}");
    }
}

#[tokio::test]
async fn a_callers_own_key_carries_it_too() {
    let (url, fake) = start(Answer::Json(claude_answer())).await;
    let router = router_of(Arc::new(AnthropicProvider::new(&url, None).unwrap()));
    let body = sent(
        &router,
        &fake,
        &ask("claude-sonnet-5-5", Some("low")),
        &[("x-graphrt-provider-key", "sk-ant-own")],
    )
    .await;
    assert_eq!(body["output_config"]["effort"], "low");
    assert_eq!(fake.last().1["x-api-key"], "sk-ant-own");
}

#[tokio::test]
async fn a_routed_request_carries_it_to_the_model_of_its_tier() {
    let (url, fake) = start(Answer::Json(claude_answer())).await;
    let registry = Registry::new().with(Arc::new(
        AnthropicProvider::new(&url, Some("k".into())).unwrap(),
    ));
    let state = AppState::new(registry, TestMeter::new(), &config(&[]));
    let price = |i: u64, o: u64| json!({"provider": "anthropic", "input_usd_micro_per_mtok": i, "output_usd_micro_per_mtok": o});
    let cfg = json!({
        "version": 1,
        "models": {
            "claude-haiku-5-5": price(100_000, 500_000),
            "claude-sonnet-5-5": price(2_000_000, 10_000_000),
            "claude-opus-5-5": price(4_000_000, 20_000_000),
        },
        "tiers": {
            "lite": {"models": ["claude-haiku-5-5"]},
            "standard": {"models": ["claude-sonnet-5-5"]},
            "pro": {"models": ["claude-opus-5-5"]},
        },
        "rules": {"hints": {"draft": "pro"}},
    });
    let path = write_routing(&temp_dir(), &cfg);
    let store = Arc::new(RoutingStore::from_file(&path, state.registry()).expect("valid"));
    let router = app(state.with_routing(Arc::new(Planner::new(store, None))));
    let body = sent(
        &router,
        &fake,
        &auto_request(json!({"reasoning_effort": "low"})),
        &[("x-graphrt-user", "alice"), ("x-graphrt-task", "draft")],
    )
    .await;
    assert_eq!(body["model"], "claude-opus-5-5");
    assert_eq!(body["output_config"]["effort"], "low");
}

#[tokio::test]
async fn openai_and_azure_get_it_under_its_own_name_for_reasoning_models_only() {
    let (url, fake) = start(Answer::Json(openai_answer())).await;
    let openai = router_of(Arc::new(
        OpenAiProvider::new(&url, Some("sk".into())).unwrap(),
    ));
    let body = sent(&openai, &fake, &ask("gpt-5.4-mini", Some("low")), &[]).await;
    assert_eq!(body["reasoning_effort"], "low");
    let body = sent(&openai, &fake, &ask("gpt-4o-mini", Some("low")), &[]).await;
    assert!(body.get("reasoning_effort").is_none(), "{body}");

    let azure = router_of(Arc::new(
        OpenAiProvider::azure(&url, Some("az".into()), "2025-04-01-preview").unwrap(),
    ));
    let body = sent(
        &azure,
        &fake,
        &ask("azure/gpt-5.4-mini", Some("medium")),
        &[],
    )
    .await;
    assert_eq!(body["reasoning_effort"], "medium");
    let body = sent(&azure, &fake, &ask("azure/gpt-5.4-mini", None), &[]).await;
    assert!(body.get("reasoning_effort").is_none(), "{body}");
}

#[tokio::test]
async fn gemini_gets_it_as_thinking_level() {
    let answer = json!({
        "candidates": [{"content": {"parts": [{"text": "ok"}]}, "finishReason": "STOP"}],
        "usageMetadata": {"promptTokenCount": 5, "candidatesTokenCount": 3}
    });
    let (url, fake) = start(Answer::Json(answer)).await;
    let router = router_of(Arc::new(
        GeminiProvider::new(&url, Some("g".into())).unwrap(),
    ));
    for (asked, said) in [("low", "low"), ("medium", "medium"), ("high", "high")] {
        let mut req = ask("gemini-3.1-pro-preview", Some(asked));
        req["max_tokens"] = json!(32_000);
        let body = sent(&router, &fake, &req, &[]).await;
        assert_eq!(
            body["generationConfig"]["thinkingConfig"]["thinkingLevel"], said,
            "{asked}"
        );
    }
    // Gemini 2.5 has no thinking level and would refuse the field.
    let body = sent(
        &router,
        &fake,
        &ask("gemini-2.5-flash-lite", Some("low")),
        &[],
    )
    .await;
    assert!(
        body["generationConfig"].get("thinkingConfig").is_none(),
        "{body}"
    );
}

#[tokio::test]
async fn bedrock_is_not_sent_it_and_still_answers() {
    let (url, fake) = start(Answer::Json(openai_answer())).await;
    let credentials = AwsCredentials::fixed(AwsKeys {
        access_key_id: "ASIAROLEKEY".into(),
        secret_access_key: "role-secret".into(),
        session_token: None,
    });
    let router = router_of(Arc::new(
        OpenAiProvider::bedrock("ap-southeast-3", Some(credentials), Some(url.clone())).unwrap(),
    ));
    let body = sent(
        &router,
        &fake,
        &ask("bedrock/qwen.qwen3-235b-a22b-2507-v1:0", Some("low")),
        &[],
    )
    .await;
    // The open weight models there have no such setting: an unknown field would be a 400 and
    // a backup that could have answered would fail.
    assert!(body.get("reasoning_effort").is_none(), "{body}");
    assert!(body.get("output_config").is_none(), "{body}");
}

/// The config that ships: `x-graphrt-pin-tier: lite` reaches Gemini 3.5 Flash-Lite, and
/// `reasoning_effort: none` is its lowest thinking level, `minimal` (item 373).
#[tokio::test]
async fn the_shipped_lite_tier_is_flash_lite_and_none_thinks_minimal() {
    let answer = json!({
        "candidates": [{"content": {"parts": [{"text": "ok"}]}, "finishReason": "STOP"}],
        "usageMetadata": {"promptTokenCount": 5, "candidatesTokenCount": 3}
    });
    let (url, fake) = start(Answer::Json(answer)).await;
    let registry = Registry::new()
        .with(Arc::new(
            GeminiProvider::new(&url, Some("g".into())).unwrap(),
        ))
        .with(Arc::new(
            AnthropicProvider::new("http://unused", None).unwrap(),
        ))
        .with(Arc::new(
            OpenAiProvider::new("http://unused", None).unwrap(),
        ));
    let state = AppState::new(registry, TestMeter::new(), &config(&[]));
    let shipped: Value =
        serde_json::from_str(include_str!("../config/routing.default.json")).unwrap();
    let path = write_routing(&temp_dir(), &shipped);
    let store = Arc::new(RoutingStore::from_file(&path, state.registry()).expect("valid"));
    let router = app(state.with_routing(Arc::new(Planner::new(store, None))));
    let r = send(
        &router,
        post(
            &auto_request(json!({"reasoning_effort": "none"})),
            &[("x-graphrt-user", "alice"), ("x-graphrt-pin-tier", "lite")],
        ),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.headers["x-graphrt-tier"], "lite");
    assert_eq!(r.headers["x-graphrt-served-model"], "gemini-3.5-flash-lite");
    let (path, _, body) = fake.last();
    assert!(path.contains("gemini-3.5-flash-lite"), "{path}");
    assert_eq!(
        body["generationConfig"]["thinkingConfig"]["thinkingLevel"],
        "minimal"
    );

    // Gemini 3.8 Flash by name: its lowest level is low (Vertex AI refuses minimal for it).
    let r = send(
        &router,
        post(
            &ask("gemini-3.8-flash", Some("none")),
            &[("x-graphrt-user", "alice")],
        ),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        fake.last().2["generationConfig"]["thinkingConfig"]["thinkingLevel"],
        "low"
    );
}
