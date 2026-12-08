#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
//! Pictures (`image_url` content parts) through every provider adapter, against fakes of their
//! APIs. No real call is made. What a request with pictures must do: reach the provider in the
//! provider's own shape, be refused clearly when a model or a picture is not acceptable (before
//! any provider call), be held for what the pictures can cost, and never put a picture in a log.

mod common;

use std::sync::Arc;

use base64::Engine;
use common::billing_fake::FakeBilling;
use common::http_fake::{Answer, start};
use common::*;
use graphrt_router::meter::NoopMeter;
use graphrt_router::provider::anthropic::AnthropicProvider;
use graphrt_router::provider::gemini::GeminiProvider;
use graphrt_router::provider::openai::OpenAiProvider;
use graphrt_router::provider::{FinishReason, Registry, Usage};
use serde_json::{Value, json};

/// A 1x1 PNG.
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";

fn png_url() -> String {
    format!("data:image/png;base64,{PNG}")
}

fn image(url: &str) -> Value {
    json!({"type": "image_url", "image_url": {"url": url}})
}

/// What graphrt-llm sends after a tool answered with a screenshot: the call, the tool message,
/// then one user message with an intro text and the picture.
fn screenshot_conversation(model: &str) -> Value {
    json!({
        "model": model,
        "messages": [
            {"role": "user", "content": "look at the screen"},
            {"role": "assistant", "content": null, "tool_calls": [
                {"id": "c1", "type": "function", "function": {"name": "screenshot", "arguments": "{}"}}]},
            {"role": "tool", "tool_call_id": "c1", "content": "1280x800\n[1 image attached after the tool results]"},
            {"role": "user", "content": [
                {"type": "text", "text": "Images returned by tool `screenshot` (call c1):"},
                {"type": "image_url", "image_url": {"url": png_url(), "detail": "low"}},
                {"type": "text", "text": "and a second one:"},
                image("https://img.example.com/b.png?sig=abc")
            ]}
        ],
        "tools": [{"type": "function", "function": {"name": "screenshot", "parameters": {"type": "object", "properties": {}}}}]
    })
}

fn openai_reply() -> Value {
    json!({
        "id": "c", "model": "gpt-4o-mini",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "a cat"}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 37_000, "completion_tokens": 3}
    })
}

fn openai_router(url: &str, meter: Arc<dyn graphrt_router::meter::Meter>) -> axum::Router {
    let p = OpenAiProvider::new(url, Some("sk-test".into())).unwrap();
    router_with(Registry::new().with(Arc::new(p)), meter, &config(&[]))
}

fn claude_reply() -> Value {
    json!({
        "id": "m", "type": "message", "role": "assistant", "model": "claude-haiku-5-5",
        "content": [{"type": "text", "text": "a cat"}], "stop_reason": "end_turn",
        "usage": {"input_tokens": 1500, "output_tokens": 4}
    })
}

#[tokio::test]
async fn openai_gets_the_parts_as_sent_and_the_usage_counts_the_picture() {
    let (url, fake) = start(Answer::Json(openai_reply())).await;
    let router = openai_router(&url, Arc::new(NoopMeter));
    let r = send(&router, post(&screenshot_conversation("gpt-4o-mini"), &[])).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        r.json()["usage"]["prompt_tokens"],
        37_000,
        "the provider's count is passed on"
    );
    let (_, _, sent) = fake.last();
    let user = &sent["messages"][3];
    assert_eq!(sent["messages"][2]["role"], "tool");
    assert_eq!(
        user["content"],
        json!([
            {"type": "text", "text": "Images returned by tool `screenshot` (call c1):"},
            {"type": "image_url", "image_url": {"url": png_url(), "detail": "low"}},
            {"type": "text", "text": "and a second one:"},
            {"type": "image_url", "image_url": {"url": "https://img.example.com/b.png?sig=abc"}}
        ])
    );
}

#[tokio::test]
async fn a_user_message_of_only_a_picture_reaches_openai() {
    let (url, fake) = start(Answer::Json(openai_reply())).await;
    let router = openai_router(&url, Arc::new(NoopMeter));
    let body = json!({"model": "gpt-4o-mini", "messages": [{"role": "user", "content": [image(&png_url())]}]});
    let r = send(&router, post(&body, &[])).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let (_, _, sent) = fake.last();
    assert_eq!(sent["messages"][0]["content"][0]["type"], "image_url");
}

#[tokio::test]
async fn azure_gets_the_pictures_too() {
    let (url, fake) = start(Answer::Json(openai_reply())).await;
    let p = OpenAiProvider::azure(&url, Some("az".into()), "2025-01-01-preview").unwrap();
    let router = router_with(
        Registry::new().with(Arc::new(p)),
        Arc::new(NoopMeter),
        &config(&[]),
    );
    let r = send(
        &router,
        post(&screenshot_conversation("azure/my-deploy"), &[]),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let (uri, _, sent) = fake.last();
    assert!(uri.contains("/deployments/my-deploy/"), "{uri}");
    assert_eq!(sent["messages"][3]["content"][1]["type"], "image_url");
}

#[tokio::test]
async fn anthropic_gets_image_blocks_after_the_tool_results_in_order() {
    let (url, fake) = common::fake::start_fake(common::fake::Answer::Json(claude_reply())).await;
    let router = common::fake::router_for(&url, Some("k"));
    let r = send(
        &router,
        post(&screenshot_conversation("claude-haiku-5-5"), &[]),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["usage"]["prompt_tokens"], 1500);
    let seen = fake.seen.lock().unwrap();
    let sent = &seen[0].1;
    // The tool result and the picture of the tool are in one user turn.
    let turn = &sent["messages"][2];
    assert_eq!(turn["role"], "user");
    assert_eq!(
        turn["content"],
        json!([
            {"type": "tool_result", "tool_use_id": "c1", "content": "1280x800\n[1 image attached after the tool results]"},
            {"type": "text", "text": "Images returned by tool `screenshot` (call c1):"},
            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": PNG}},
            {"type": "text", "text": "and a second one:"},
            {"type": "image", "source": {"type": "url", "url": "https://img.example.com/b.png?sig=abc"}}
        ])
    );
}

fn gemini_reply() -> Value {
    json!({
        "candidates": [{"content": {"role": "model", "parts": [{"text": "a cat"}]}, "finishReason": "STOP"}],
        "usageMetadata": {"promptTokenCount": 1290, "candidatesTokenCount": 3}
    })
}

fn gemini_router(url: &str) -> axum::Router {
    let p = GeminiProvider::new(url, Some("g".into())).unwrap();
    router_with(
        Registry::new().with(Arc::new(p)),
        Arc::new(NoopMeter),
        &config(&[]),
    )
}

#[tokio::test]
async fn gemini_gets_inline_data_and_refuses_an_address_before_any_call() {
    let (url, fake) = start(Answer::Json(gemini_reply())).await;
    let router = gemini_router(&url);
    let body = json!({"model": "gemini-2.5-flash-lite", "messages": [{"role": "user", "content": [
        {"type": "text", "text": "what is this"}, image(&png_url()), {"type": "text", "text": "thanks"}]}]});
    let r = send(&router, post(&body, &[])).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["usage"]["prompt_tokens"], 1290);
    let (_, _, sent) = fake.last();
    assert_eq!(
        sent["contents"][0]["parts"],
        json!([
            {"text": "what is this"},
            {"inlineData": {"mimeType": "image/png", "data": PNG}},
            {"text": "thanks"}
        ])
    );

    let by_url = json!({"model": "gemini-2.5-flash-lite", "messages": [{"role": "user", "content": [
        image("https://img.example.com/b.png")]}]});
    let r = send(&router, post(&by_url, &[])).await;
    assert_eq!(r.status, 400, "{}", r.body);
    assert_eq!(r.json()["error"]["code"], "model_no_vision");
    assert_eq!(fake.count(), 1, "the refused request never reached Gemini");
}

#[tokio::test]
async fn a_text_only_model_is_refused_with_a_clear_400_and_no_provider_call() {
    let (url, fake) = start(Answer::Json(openai_reply())).await;
    let router = openai_router(&url, Arc::new(NoopMeter));
    for model in ["gpt-3.5-turbo", "gpt-4", "o1-mini", "gpt-4o-mini-tts"] {
        let body =
            json!({"model": model, "messages": [{"role": "user", "content": [image(&png_url())]}]});
        let r = send(&router, post(&body, &[])).await;
        assert_eq!(r.status, 400, "{model}: {}", r.body);
        let v = r.json();
        assert_eq!(v["error"]["code"], "model_no_vision", "{model}");
        assert!(v["error"]["message"].as_str().unwrap().contains(model));
    }
    assert_eq!(fake.count(), 0);
    // The same models still answer text.
    let r = send(
        &router,
        post(
            &json!({"model": "gpt-3.5-turbo", "messages": [{"role": "user", "content": "hi"}]}),
            &[],
        ),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);

    let (curl, cfake) = common::fake::start_fake(common::fake::Answer::Json(claude_reply())).await;
    let router = common::fake::router_for(&curl, Some("k"));
    let body = json!({"model": "claude-2.1", "messages": [{"role": "user", "content": [image(&png_url())]}]});
    let r = send(&router, post(&body, &[])).await;
    assert_eq!(r.json()["error"]["code"], "model_no_vision");
    assert!(cfake.seen.lock().unwrap().is_empty());
}

async fn refused_with(extra: &[(&str, &str)], content: Value) -> Value {
    let (url, fake) = start(Answer::Json(openai_reply())).await;
    let p = OpenAiProvider::new(&url, Some("sk-test".into())).unwrap();
    let router = router_with(
        Registry::new().with(Arc::new(p)),
        Arc::new(NoopMeter),
        &config(extra),
    );
    let body = json!({"model": "gpt-4o-mini", "messages": [{"role": "user", "content": content}]});
    let r = send(&router, post(&body, &[])).await;
    assert_eq!(r.status, 400, "{}", r.body);
    assert_eq!(fake.count(), 0, "nothing reached the provider");
    r.json()
}

#[tokio::test]
async fn bad_pictures_are_refused_before_any_provider_call() {
    let cases: Vec<(Value, &str)> = vec![
        (
            json!([image("http://img.example.com/a.png")]),
            "invalid_image",
        ),
        (
            json!([image("https://169.254.169.254/latest/meta-data/")]),
            "invalid_image",
        ),
        (json!([image("https://localhost/a.png")]), "invalid_image"),
        (json!([image("https://10.1.2.3/a.png")]), "invalid_image"),
        (json!([image("file:///etc/passwd")]), "invalid_image"),
        (
            json!([image("data:image/svg+xml;base64,PHN2Zz48L3N2Zz4=")]),
            "unsupported_image_type",
        ),
        (
            json!([image("data:text/html;base64,PGI+PC9iPg==")]),
            "unsupported_image_type",
        ),
        (
            json!([image("data:image/png;base64,AAAA")]),
            "invalid_image",
        ),
        (json!([{"type": "image_url"}]), "invalid_image"),
        (
            json!([{"type": "input_image", "image_url": "x"}]),
            "unsupported_content",
        ),
        (json!([{"type": "input_audio"}]), "unsupported_content"),
    ];
    for (content, code) in cases {
        let v = refused_with(&[], content.clone()).await;
        assert_eq!(v["error"]["code"], code, "{content}");
    }
}

#[tokio::test]
async fn size_and_count_limits_hold() {
    let v = refused_with(
        &[("ROUTER_MAX_IMAGE_BYTES", "50")],
        json!([image(&png_url())]),
    )
    .await;
    assert_eq!(v["error"]["code"], "image_too_large");

    let many = json!([image(&png_url()), image(&png_url()), image(&png_url())]);
    let v = refused_with(&[("ROUTER_MAX_IMAGES", "2")], many).await;
    assert_eq!(v["error"]["code"], "too_many_images");

    // The count is per request, over all messages.
    let (url, _fake) = start(Answer::Json(openai_reply())).await;
    let router = openai_router(&url, Arc::new(NoopMeter));
    let mut messages = Vec::new();
    for _ in 0..11 {
        messages.push(json!({"role": "user", "content": [image(&png_url())]}));
        messages.push(json!({"role": "assistant", "content": "ok"}));
    }
    messages.push(json!({"role": "user", "content": "last"}));
    let r = send(
        &router,
        post(&json!({"model": "gpt-4o-mini", "messages": messages}), &[]),
    )
    .await;
    assert_eq!(r.status, 400);
    assert_eq!(r.json()["error"]["code"], "too_many_images");
}

#[tokio::test]
async fn a_picture_in_a_system_or_assistant_message_is_refused() {
    let (url, _f) = start(Answer::Json(openai_reply())).await;
    let router = openai_router(&url, Arc::new(NoopMeter));
    for role in ["system", "assistant"] {
        let body = json!({"model": "gpt-4o-mini", "messages": [
            {"role": "user", "content": "hi"},
            {"role": role, "content": [image(&png_url())]},
            {"role": "user", "content": "again"}]});
        let r = send(&router, post(&body, &[])).await;
        assert_eq!(r.status, 400, "{role}");
        assert_eq!(r.json()["error"]["code"], "unsupported_content");
    }
}

#[tokio::test]
async fn jpeg_gif_and_webp_pass_and_a_lying_type_does_not() {
    let enc = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
    let jpeg = enc(&[0xff, 0xd8, 0xff, 0xe0, 0, 0x10, b'J', b'F', b'I', b'F', 0]);
    let gif = enc(b"GIF89a\x01\x00\x01\x00\x00\x00\x00;");
    let webp = enc(b"RIFF\x1a\x00\x00\x00WEBPVP8 ");
    let (url, _f) = start(Answer::Json(openai_reply())).await;
    let router = openai_router(&url, Arc::new(NoopMeter));
    for (mime, data) in [
        ("image/jpeg", &jpeg),
        ("image/gif", &gif),
        ("image/webp", &webp),
    ] {
        let body = json!({"model": "gpt-4o-mini", "messages": [{"role": "user", "content": [image(&format!("data:{mime};base64,{data}"))]}]});
        let r = send(&router, post(&body, &[])).await;
        assert_eq!(r.status, 200, "{mime}: {}", r.body);
    }
    let body = json!({"model": "gpt-4o-mini", "messages": [{"role": "user", "content": [image(&format!("data:image/webp;base64,{jpeg}"))]}]});
    let r = send(&router, post(&body, &[])).await;
    assert_eq!(r.status, 400);
}

#[tokio::test]
async fn the_hold_covers_what_the_pictures_can_cost_per_provider() {
    let reserved = |meter: &TestMeter| match meter.events().first() {
        Some(Event::Reserve { input_tokens, .. }) => *input_tokens,
        other => panic!("no reserve: {other:?}"),
    };
    let text_only =
        |model: &str| json!({"model": model, "messages": [{"role": "user", "content": "hi"}]});
    let with_pic = |model: &str| {
        json!({"model": model, "messages": [{"role": "user", "content": [
        {"type": "text", "text": "hi"}, image(&png_url())]}]})
    };
    let alice = [("x-graphrt-user", "alice")];

    // OpenAI mini: a 1280x800 screenshot is about 36.8 thousand tokens there.
    let (url, _f) = start(Answer::Json(openai_reply())).await;
    for (model, floor) in [("gpt-4o-mini", 36_835), ("gpt-4.1", 1_445)] {
        let meter = TestMeter::new();
        let router = openai_router(&url, meter.clone());
        send(&router, post(&text_only(model), &alice)).await;
        let plain = reserved(&meter);
        let meter = TestMeter::new();
        let router = openai_router(&url, meter.clone());
        let r = send(&router, post(&with_pic(model), &alice)).await;
        assert_eq!(r.status, 200, "{}", r.body);
        assert!(
            reserved(&meter) >= plain + floor,
            "{model}: {} vs {plain}",
            reserved(&meter)
        );
    }

    // Claude: 1280 * 800 / 750 = 1,366 tokens at least.
    let (curl, _cf) = common::fake::start_fake(common::fake::Answer::Json(claude_reply())).await;
    let meter = TestMeter::new();
    let p = AnthropicProvider::new(&curl, Some("k".into())).unwrap();
    let router = router_with(
        Registry::new().with(Arc::new(p)),
        meter.clone(),
        &config(&[]),
    );
    let r = send(&router, post(&with_pic("claude-haiku-5-5"), &alice)).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(reserved(&meter) >= 1_366 + 7);

    // Gemini: 258 tokens per 768 pixel tile, 1120 on the newest models.
    let (gurl, _gf) = start(Answer::Json(gemini_reply())).await;
    let meter = TestMeter::new();
    let p = GeminiProvider::new(&gurl, Some("g".into())).unwrap();
    let router = router_with(
        Registry::new().with(Arc::new(p)),
        meter.clone(),
        &config(&[]),
    );
    let r = send(&router, post(&with_pic("gemini-2.5-flash-lite"), &alice)).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(reserved(&meter) >= 1_120);
}

#[tokio::test]
async fn the_charge_is_the_usage_the_provider_reported_picture_included() {
    let meter = TestMeter::new();
    let (url, _f) = start(Answer::Json(openai_reply())).await;
    let router = openai_router(&url, meter.clone());
    let r = send(
        &router,
        post(
            &screenshot_conversation("gpt-4o-mini"),
            &[("x-graphrt-user", "alice")],
        ),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let events = meter.wait_for(2).await;
    match &events[1] {
        Event::Commit {
            usage, estimated, ..
        } => {
            assert_eq!(
                usage.input, 37_000,
                "prompt_tokens of the provider, pictures counted"
            );
            assert!(!estimated);
        }
        other => panic!("{other:?}"),
    }
}

// --- routing -------------------------------------------------------------------------------

fn mock_reply() -> graphrt_router::provider::mock::Script {
    graphrt_router::provider::mock::Script::Reply {
        pieces: vec!["ok".into()],
        usage: Usage {
            input: 10,
            output: 1,
            ..Usage::default()
        },
        finish: FinishReason::Stop,
    }
}

fn routing_with(lite: &[&str], standard: &[&str], pro: &[&str]) -> Value {
    let price = json!({"provider": "mock", "input_usd_micro_per_mtok": 100_000, "output_usd_micro_per_mtok": 500_000});
    let mut models = serde_json::Map::new();
    for m in lite.iter().chain(standard).chain(pro) {
        models.insert((*m).to_owned(), price.clone());
    }
    json!({
        "version": 1, "models": models,
        "tiers": {"lite": {"models": lite}, "standard": {"models": standard}, "pro": {"models": pro}},
        "rules": {"hints": {"extract": "lite"}},
    })
}

fn auto_with_picture() -> Value {
    auto_request(json!({"messages": [{"role": "user", "content": [
        {"type": "text", "text": "what is on the screen"}, image(&png_url())]}]}))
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

#[tokio::test]
async fn auto_skips_models_that_cannot_read_pictures_and_only_for_requests_with_pictures() {
    let cfg = routing_with(&["mock-novision-a", "mock-b"], &["mock-std"], &["mock-pro"]);
    let meter = TestMeter::new();
    let rig = routed(meter.clone(), &cfg, None);
    rig.mock.push(mock_reply());
    rig.mock.push(mock_reply());
    let hint = [("x-graphrt-user", "alice"), ("x-graphrt-task", "extract")];
    // Text only: the first model of the tier, as ever.
    let r = send(&rig.router, post(&auto_request(json!({})), &hint)).await;
    assert_eq!(r.status, 200, "{}", r.body);
    // With a picture: the first model that reads it.
    let r = send(&rig.router, post(&auto_with_picture(), &hint)).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(reserved_models(&meter), ["mock-novision-a", "mock-b"]);
    assert_eq!(r.json()["model"].as_str().unwrap_or("mock-b"), "mock-b");
}

#[tokio::test]
async fn auto_moves_to_the_nearest_tier_that_has_a_model_with_vision() {
    let cfg = routing_with(&["mock-novision-a"], &["mock-novision-s"], &["mock-pro"]);
    let meter = TestMeter::new();
    let rig = routed(meter.clone(), &cfg, None);
    rig.mock.push(mock_reply());
    let hint = [("x-graphrt-user", "alice"), ("x-graphrt-task", "extract")];
    let r = send(&rig.router, post(&auto_with_picture(), &hint)).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(reserved_models(&meter), ["mock-pro"]);
}

#[tokio::test]
async fn auto_with_no_model_that_reads_pictures_is_a_clear_400() {
    let cfg = routing_with(
        &["mock-novision-a"],
        &["mock-novision-s"],
        &["mock-novision-p"],
    );
    let meter = TestMeter::new();
    let rig = routed(meter.clone(), &cfg, None);
    let r = send(
        &rig.router,
        post(&auto_with_picture(), &[("x-graphrt-user", "alice")]),
    )
    .await;
    assert_eq!(r.status, 400, "{}", r.body);
    assert_eq!(r.json()["error"]["code"], "model_no_vision");
    assert_eq!(rig.mock.calls(), 0);
    assert!(meter.events().is_empty(), "nothing was held");
    // Text still works.
    rig.mock.push(mock_reply());
    let r = send(
        &rig.router,
        post(&auto_request(json!({})), &[("x-graphrt-user", "alice")]),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
}

#[tokio::test]
async fn the_config_can_say_a_model_reads_pictures_or_not() {
    let mut cfg = routing_with(&["mock-a", "mock-b"], &["mock-std"], &["mock-pro"]);
    cfg["models"]["mock-a"]["vision"] = json!(false);
    let meter = TestMeter::new();
    let rig = routed(meter.clone(), &cfg, None);
    rig.mock.push(mock_reply());
    let hint = [("x-graphrt-user", "alice"), ("x-graphrt-task", "extract")];
    let r = send(&rig.router, post(&auto_with_picture(), &hint)).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(reserved_models(&meter), ["mock-b"]);
}

#[tokio::test]
async fn a_named_text_only_model_is_refused() {
    let (router, mock) = mock_router(Arc::new(NoopMeter));
    let body = json!({"model": "mock-novision", "messages": [{"role": "user", "content": [image(&png_url())]}]});
    let r = send(&router, post(&body, &[])).await;
    assert_eq!(r.status, 400, "{}", r.body);
    assert_eq!(r.json()["error"]["code"], "model_no_vision");
    assert_eq!(mock.calls(), 0);
    // An address on a model that takes inline data only.
    let body = json!({"model": "mock-inline", "messages": [{"role": "user", "content": [image("https://img.example.com/a.png")]}]});
    let r = send(&router, post(&body, &[])).await;
    assert_eq!(r.json()["error"]["code"], "model_no_vision");
    assert!(
        r.json()["error"]["message"]
            .as_str()
            .unwrap()
            .contains("data URL")
    );
}

// --- /v1/models ----------------------------------------------------------------------------

#[tokio::test]
async fn models_say_which_ones_read_pictures() {
    use common::billing_fake::SERVICE_TOKEN;
    use graphrt_router::meter::{BillingMeter, BillingSettings};
    let billing = FakeBilling::start().await;
    let meter = BillingMeter::new(BillingSettings::new(&billing.url, SERVICE_TOKEN)).unwrap();
    let mut cfg = routing_with(&["mock-large"], &["mock-small"], &["mock-pro"]);
    cfg["models"]["mock-small"]["vision"] = json!(false);
    let rig = routed(Arc::new(meter), &cfg, None);
    let req = axum::http::Request::builder()
        .uri("/v1/models")
        .header("authorization", format!("Bearer {TOKEN}"))
        .body(axum::body::Body::empty())
        .unwrap();
    let r = send(&rig.router, req).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let v = r.json();
    let by_id = |id: &str| {
        v["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == id)
            .unwrap_or_else(|| panic!("{id} in {v}"))
            .clone()
    };
    assert_eq!(by_id("mock-large")["vision"], true);
    assert_eq!(
        by_id("mock-large")["input_modalities"],
        json!(["text", "image"])
    );
    assert_eq!(by_id("mock-small")["vision"], false);
    assert_eq!(by_id("mock-small")["input_modalities"], json!(["text"]));
    assert_eq!(by_id("graphrt-auto")["vision"], true);
}
