#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
//! A forced tool together with `response_format` on Gemini. Google refuses
//! `functionCallingConfig.mode` `ANY` when `responseMimeType` is not `text/plain`, so the router
//! leaves the JSON output settings out when the tool is forced: the answer is a tool call, not
//! text. The fake Gemini below refuses the pair the way Vertex does. No real model.

mod common;

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::Response;
use common::fake::{Answer, Fake, start_fake};
use common::http_fake::{self, HttpFake};
use common::*;
use graphrt_router::app::{AppState, app};
use graphrt_router::meter::Meter;
use graphrt_router::provider::Registry;
use graphrt_router::provider::anthropic::AnthropicProvider;
use graphrt_router::provider::gemini::GeminiProvider;
use graphrt_router::provider::openai::OpenAiProvider;
use graphrt_router::routing::{Planner, RoutingStore};
use serde_json::{Value, json};

/// What Vertex answered on 31 December 2026 to mode ANY with a JSON `response_mime_type`.
const GOOGLE_REFUSAL: &str = "Forced function calling (mode = ANY) is not supported when 'response_mime_type' is not set to 'text/plain'.Please set 'tool_config.function_calling_config.mode= AUTO' or set 'response_mime_type' to 'text/plain'.";

#[derive(Clone, Default)]
struct Gemini {
    seen: Arc<Mutex<Vec<(String, HeaderMap, Value)>>>,
    down: Arc<Mutex<bool>>,
}

impl Gemini {
    fn bodies(&self) -> Vec<Value> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.2.clone())
            .collect()
    }
    fn last(&self) -> (String, HeaderMap, Value) {
        self.seen
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("gemini was called")
    }
}

fn reply(status: StatusCode, content_type: &str, body: String) -> Response {
    Response::builder()
        .status(status)
        .header("content-type", content_type)
        .body(Body::from(body))
        .unwrap()
}

async fn gemini_route(
    State(g): State<Gemini>,
    uri: Uri,
    headers: HeaderMap,
    body: String,
) -> Response {
    let v: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    g.seen
        .lock()
        .unwrap()
        .push((uri.to_string(), headers, v.clone()));
    if *g.down.lock().unwrap() {
        return reply(
            StatusCode::SERVICE_UNAVAILABLE,
            "application/json",
            json!({"error": {"code": 503, "message": "unavailable", "status": "UNAVAILABLE"}})
                .to_string(),
        );
    }
    let mode = v["toolConfig"]["functionCallingConfig"]["mode"]
        .as_str()
        .unwrap_or("AUTO");
    let mime = v["generationConfig"]["responseMimeType"].as_str();
    if mode == "ANY" && mime.is_some_and(|m| m != "text/plain") {
        return reply(
            StatusCode::BAD_REQUEST,
            "application/json",
            json!({"error": {"code": 400, "message": GOOGLE_REFUSAL, "status": "INVALID_ARGUMENT"}}).to_string(),
        );
    }
    let parts = if mode == "ANY" {
        json!([{"functionCall": {"name": "record_city", "args": {"city": "Bandung"}}, "thoughtSignature": "SIG=="}])
    } else {
        json!([{"text": "{\"city\": \"Bandung\"}"}])
    };
    let answer = json!({"responseId": "r", "modelVersion": "gemini-x",
        "candidates": [{"content": {"role": "model", "parts": parts}, "finishReason": "STOP"}],
        "usageMetadata": {"promptTokenCount": 30, "candidatesTokenCount": 5}});
    if uri.to_string().contains("streamGenerateContent") {
        reply(
            StatusCode::OK,
            "text/event-stream",
            format!("data: {answer}\n\n"),
        )
    } else {
        reply(StatusCode::OK, "application/json", answer.to_string())
    }
}

async fn start_gemini() -> (String, Gemini) {
    let g = Gemini::default();
    let app = Router::new().fallback(gemini_route).with_state(g.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (url, g)
}

fn tools() -> Value {
    json!([
        {"type": "function", "function": {"name": "record_city", "parameters": {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]}}},
        {"type": "function", "function": {"name": "clock", "parameters": {"type": "object"}}}
    ])
}

fn json_schema() -> Value {
    json!({"type": "json_schema", "json_schema": {"name": "result", "schema": {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]}}})
}

fn formats() -> [Value; 2] {
    [json_schema(), json!({"type": "json_object"})]
}

fn forced_choices() -> [Value; 2] {
    [
        json!("required"),
        json!({"type": "function", "function": {"name": "record_city"}}),
    ]
}

fn ask(model: &str, choice: &Value, format: &Value, stream: bool) -> Value {
    json!({"model": model, "messages": [{"role": "user", "content": "I live in Bandung."}],
        "tools": tools(), "tool_choice": choice, "response_format": format, "stream": stream,
        "max_tokens": 600})
}

fn tool_calls(body: &str, stream: bool) -> Vec<String> {
    if stream {
        sse_data(body)
            .iter()
            .filter_map(|d| serde_json::from_str::<Value>(d).ok())
            .flat_map(|v| {
                v["choices"][0]["delta"]["tool_calls"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
            })
            .filter_map(|c| c["function"]["name"].as_str().map(str::to_owned))
            .collect()
    } else {
        let v: Value = serde_json::from_str(body).unwrap();
        v["choices"][0]["message"]["tool_calls"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .filter_map(|c| c["function"]["name"].as_str().map(str::to_owned))
            .collect()
    }
}

fn assert_no_json_output(sent: &Value) {
    let cfg = &sent["generationConfig"];
    assert!(cfg.get("responseMimeType").is_none(), "{sent}");
    assert!(cfg.get("responseSchema").is_none(), "{sent}");
    assert_eq!(sent["toolConfig"]["functionCallingConfig"]["mode"], "ANY");
}

// --- a Gemini model named directly ------------------------------------------------------------

#[tokio::test]
async fn a_forced_tool_with_json_output_on_a_named_gemini_is_a_tool_call_on_credit_and_own_key() {
    let (url, g) = start_gemini().await;
    let meter = TestMeter::new();
    let router = router_with(
        Registry::new().with(Arc::new(
            GeminiProvider::new(&url, Some("router-key".into())).unwrap(),
        )),
        meter.clone(),
        &config(&[]),
    );
    for model in [
        "gemini-3.1-pro-preview",
        "gemini-3.5-flash-lite",
        "gemini-3.8-flash",
    ] {
        for format in formats() {
            for choice in forced_choices() {
                for stream in [false, true] {
                    for own in [false, true] {
                        let headers: Vec<(&str, &str)> = if own {
                            vec![("x-graphrt-provider-key", "own-google-key")]
                        } else {
                            vec![("x-graphrt-user", "alice")]
                        };
                        let r = send(
                            &router,
                            post(&ask(model, &choice, &format, stream), &headers),
                        )
                        .await;
                        let what = format!("{model} {format} {choice} stream={stream} own={own}");
                        assert_eq!(r.status, 200, "{what}: {}", r.body);
                        assert_eq!(tool_calls(&r.body, stream), vec!["record_city"], "{what}");
                        let (_, h, sent) = g.last();
                        assert_no_json_output(&sent);
                        let key = if own { "own-google-key" } else { "router-key" };
                        assert_eq!(h["x-goog-api-key"], key, "{what}");
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn auto_and_none_keep_the_json_output_settings() {
    let (url, g) = start_gemini().await;
    let router = router_with(
        Registry::new().with(Arc::new(
            GeminiProvider::new(&url, Some("k".into())).unwrap(),
        )),
        TestMeter::new(),
        &config(&[]),
    );
    for choice in [json!("auto"), json!("none")] {
        let r = send(
            &router,
            post(
                &ask("gemini-3.1-pro-preview", &choice, &json_schema(), false),
                &[("x-graphrt-user", "alice")],
            ),
        )
        .await;
        assert_eq!(r.status, 200, "{choice}: {}", r.body);
        let sent = g.last().2;
        assert_eq!(
            sent["generationConfig"]["responseMimeType"],
            "application/json"
        );
        assert_eq!(
            sent["generationConfig"]["responseSchema"]["required"],
            json!(["city"])
        );
    }
    // Without tools too.
    let mut b = ask(
        "gemini-3.1-pro-preview",
        &json!("auto"),
        &json!({"type": "json_object"}),
        false,
    );
    b.as_object_mut().unwrap().remove("tools");
    b.as_object_mut().unwrap().remove("tool_choice");
    let r = send(&router, post(&b, &[("x-graphrt-user", "alice")])).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        g.last().2["generationConfig"]["responseMimeType"],
        "application/json"
    );
}

// --- graphrt-auto in every tier that reaches Gemini ----------------------------------------------

fn price(provider: &str, i: u64, o: u64) -> Value {
    json!({"provider": provider, "input_usd_micro_per_mtok": i, "output_usd_micro_per_mtok": o})
}

/// The live tiers in shape.
fn live() -> Value {
    json!({
        "version": 1,
        "models": {
            "gemini-3.5-flash-lite": price("gemini", 300_000, 2_500_000),
            "azure/gpt-nano": price("azure", 200_000, 1_250_000),
            "claude-sonnet-5-5": price("anthropic", 2_000_000, 10_000_000),
            "gemini-3.1-pro-preview": price("gemini", 2_000_000, 12_000_000),
            "azure/gpt-mini": price("azure", 750_000, 4_500_000),
            "claude-opus-5-5": price("anthropic", 4_000_000, 20_000_000),
        },
        "tiers": {
            "lite": {"models": ["gemini-3.5-flash-lite", "azure/gpt-nano"]},
            "standard": {"models": ["claude-sonnet-5-5", "gemini-3.1-pro-preview", "azure/gpt-mini"]},
            "pro": {"models": ["claude-opus-5-5", "gemini-3.1-pro-preview", "azure/gpt-mini"]},
        },
        "rules": {"hints": {"extract": "lite", "code": "standard", "analyze": "pro"}},
    })
}

struct Rig {
    router: Router,
    gemini: Gemini,
    claude: Fake,
    azure: HttpFake,
}

fn azure_answer() -> Value {
    json!({"id": "c", "model": "gpt", "choices": [{"index": 0, "message": {"role": "assistant",
        "content": null, "tool_calls": [{"id": "call_1", "type": "function",
        "function": {"name": "record_city", "arguments": "{\"city\":\"Bandung\"}"}}]},
        "finish_reason": "tool_calls"}], "usage": {"prompt_tokens": 5, "completion_tokens": 3}})
}

async fn rig(meter: Arc<dyn Meter>) -> Rig {
    let (g_url, gemini) = start_gemini().await;
    let (c_url, claude) = start_fake(Answer::Json(json!({}))).await;
    let (a_url, azure) = http_fake::start(http_fake::Answer::Json(azure_answer())).await;
    let registry = Registry::new()
        .with(Arc::new(
            GeminiProvider::new(&g_url, Some("g".into())).unwrap(),
        ))
        .with(Arc::new(
            AnthropicProvider::new(&c_url, Some("k".into())).unwrap(),
        ))
        .with(Arc::new(
            OpenAiProvider::azure(&a_url, Some("k".into()), "2024-10-21").unwrap(),
        ));
    let state = AppState::new(registry, meter, &config(&[]));
    let path = write_routing(&temp_dir(), &live());
    let store = Arc::new(RoutingStore::from_file(&path, state.registry()).expect("config valid"));
    Rig {
        router: app(state.with_routing(Arc::new(Planner::new(store, None)))),
        gemini,
        claude,
        azure,
    }
}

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
async fn graphrt_auto_answers_a_forced_tool_with_json_output_in_every_tier_with_one_call_and_one_charge()
 {
    for (task, tier, model) in [
        ("extract", "lite", "gemini-3.5-flash-lite"),
        ("code", "standard", "gemini-3.1-pro-preview"),
        ("analyze", "pro", "gemini-3.1-pro-preview"),
    ] {
        for format in formats() {
            for choice in forced_choices() {
                for stream in [false, true] {
                    let meter = TestMeter::new();
                    let r = rig(meter.clone()).await;
                    let res = send(
                        &r.router,
                        post(
                            &ask("graphrt-auto", &choice, &format, stream),
                            &[("x-graphrt-user", "alice"), ("x-graphrt-task", task)],
                        ),
                    )
                    .await;
                    let what = format!("{task} {format} {choice} stream={stream}");
                    assert_eq!(res.status, 200, "{what}: {}", res.body);
                    assert_eq!(res.headers["x-graphrt-tier"], tier, "{what}");
                    assert!(res.headers.get("x-graphrt-escalated").is_none(), "{what}");
                    assert_eq!(tool_calls(&res.body, stream), vec!["record_city"], "{what}");
                    let bodies = r.gemini.bodies();
                    assert_eq!(bodies.len(), 1, "one call: {what}");
                    assert!(r.gemini.last().0.contains(model), "{what}");
                    assert_no_json_output(&bodies[0]);
                    assert!(r.claude.seen.lock().unwrap().is_empty(), "{what}");
                    assert_eq!(r.azure.count(), 0, "{what}");
                    assert_eq!(holds(&meter), vec![model], "one hold: {what}");
                    meter.wait_for(2).await;
                    assert_eq!(meter.commits.lock().unwrap().len(), 1, "one commit: {what}");
                }
            }
        }
    }
}

#[tokio::test]
async fn when_gemini_fails_azure_still_gets_the_response_format_and_the_forced_tool() {
    let meter = TestMeter::new();
    let r = rig(meter.clone()).await;
    *r.gemini.down.lock().unwrap() = true;
    let res = send(
        &r.router,
        post(
            &ask("graphrt-auto", &json!("required"), &json_schema(), false),
            &[("x-graphrt-user", "alice"), ("x-graphrt-task", "code")],
        ),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.body);
    let sent = r.azure.last().2;
    assert_eq!(sent["response_format"]["type"], "json_schema");
    assert_eq!(sent["tool_choice"], "required");
    assert_eq!(holds(&meter), vec!["gemini-3.1-pro-preview"]);
}

#[tokio::test]
async fn a_plain_request_routes_and_is_held_as_before() {
    let meter = TestMeter::new();
    let r = rig(meter.clone()).await;
    let b = json!({"model": "graphrt-auto", "messages": [{"role": "user", "content": "hi"}],
        "response_format": {"type": "json_object"}});
    let res = send(
        &r.router,
        post(
            &b,
            &[("x-graphrt-user", "alice"), ("x-graphrt-task", "extract")],
        ),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.body);
    assert_eq!(res.headers["x-graphrt-tier"], "lite");
    assert_eq!(
        r.gemini.last().2["generationConfig"]["responseMimeType"],
        "application/json"
    );
    assert_eq!(holds(&meter), vec!["gemini-3.5-flash-lite"]);
}
