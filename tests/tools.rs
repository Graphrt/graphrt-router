#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
//! Tool calls in the OpenAI shape, through each provider, streamed and not. The shapes the
//! requests have are the ones graphrt-llm sends (tools with `type: function`, assistant
//! `content: null` with `tool_calls`, `role: tool` messages with `tool_call_id`, `stream_options`).
//! No call leaves the process: providers are fakes.

mod common;

use std::sync::Arc;

use common::*;
use graphrt_router::meter::NoopMeter;
use graphrt_router::provider::anthropic::AnthropicProvider;
use graphrt_router::provider::gemini::GeminiProvider;
use graphrt_router::provider::mock::Script;
use graphrt_router::provider::openai::OpenAiProvider;
use graphrt_router::provider::{FinishReason, Registry, ToolCall, Usage};
use serde_json::{Value, json};

fn tools() -> Value {
    json!([
        {"type": "function", "function": {
            "name": "get_weather", "description": "Weather of a city",
            "parameters": {"type": "object", "$schema": "http://json-schema.org/draft-07/schema#",
                "properties": {"city": {"type": "string"}}, "required": ["city"],
                "additionalProperties": false}}},
        {"type": "function", "function": {"name": "clock", "description": "Time", "parameters": {"type": "object", "properties": {}}}}
    ])
}

/// A conversation in which the model called two tools in parallel and both answered.
fn history() -> Value {
    json!([
        {"role": "system", "content": "be brief"},
        {"role": "user", "content": "weather in Jakarta and the time?"},
        {"role": "assistant", "content": null, "tool_calls": [
            {"id": "call_a", "type": "function", "function": {"name": "get_weather", "arguments": "{\"city\":\"Jakarta\"}"}},
            {"id": "call_b", "type": "function", "function": {"name": "clock", "arguments": "{}"}}
        ]},
        {"role": "tool", "tool_call_id": "call_a", "content": "sunny, 31C"},
        {"role": "tool", "tool_call_id": "call_b", "content": "noon"}
    ])
}

fn body(model: &str, extra: Value) -> Value {
    let mut b = json!({"model": model, "messages": history(), "tools": tools()});
    for (k, v) in extra.as_object().unwrap() {
        b[k] = v.clone();
    }
    b
}

fn deltas(body: &str) -> Vec<Value> {
    sse_data(body)
        .iter()
        .filter_map(|d| serde_json::from_str::<Value>(d).ok())
        .collect()
}

/// Rebuild the calls of a stream the way a client does: by index, concatenating arguments.
fn assembled(chunks: &[Value]) -> Vec<(u64, String, String, String)> {
    let mut calls: Vec<(u64, String, String, String)> = Vec::new();
    for c in chunks {
        let Some(list) = c["choices"][0]["delta"]["tool_calls"].as_array() else {
            continue;
        };
        for t in list {
            let idx = t["index"].as_u64().expect("every piece has an index");
            let pos = calls.iter().position(|x| x.0 == idx).unwrap_or_else(|| {
                calls.push((idx, String::new(), String::new(), String::new()));
                calls.len() - 1
            });
            if let Some(id) = t["id"].as_str() {
                calls[pos].1 = id.to_owned();
            }
            if let Some(n) = t["function"]["name"].as_str() {
                calls[pos].2 = n.to_owned();
            }
            calls[pos]
                .3
                .push_str(t["function"]["arguments"].as_str().unwrap_or(""));
        }
    }
    calls
}

fn finish_reasons(chunks: &[Value]) -> Vec<String> {
    chunks
        .iter()
        .filter_map(|c| c["choices"][0]["finish_reason"].as_str().map(str::to_owned))
        .collect()
}

// ------------------------------------------------------------------------ Anthropic

mod anthropic {
    use super::*;
    use common::fake::{Answer, claude, sse, start_fake};

    fn router(url: &str, meter: Arc<dyn graphrt_router::meter::Meter>) -> axum::Router {
        let p = AnthropicProvider::new(url, Some("k".into())).unwrap();
        router_with(Registry::new().with(Arc::new(p)), meter, &config(&[]))
    }

    #[tokio::test]
    async fn the_request_becomes_tool_use_and_tool_result_blocks() {
        let reply = json!({"id": "m", "model": "claude-haiku-5-5", "content": [{"type": "text", "text": "It is sunny at noon."}],
            "stop_reason": "end_turn", "usage": {"input_tokens": 50, "output_tokens": 7}});
        let (url, fake) = start_fake(Answer::Json(reply)).await;
        let r = send(
            &router(&url, Arc::new(NoopMeter)),
            post(
                &body(
                    "claude-haiku-5-5",
                    json!({
                    "tool_choice": {"type": "function", "function": {"name": "clock"}},
                    "parallel_tool_calls": false}),
                ),
                &[],
            ),
        )
        .await;
        assert_eq!(r.status, 200, "{}", r.body);
        assert_eq!(
            r.json()["choices"][0]["message"]["content"],
            "It is sunny at noon."
        );
        assert!(
            r.json()["choices"][0]["message"]
                .get("tool_calls")
                .is_none()
        );

        let sent = &fake.seen.lock().unwrap()[0].1;
        assert_eq!(sent["tools"][0]["name"], "get_weather");
        assert_eq!(sent["tools"][0]["description"], "Weather of a city");
        assert_eq!(
            sent["tools"][0]["input_schema"]["required"],
            json!(["city"])
        );
        assert_eq!(
            sent["tool_choice"],
            json!({"type": "tool", "name": "clock", "disable_parallel_tool_use": true})
        );
        assert_eq!(sent["system"], "be brief");
        assert_eq!(
            sent["messages"],
            json!([
                {"role": "user", "content": "weather in Jakarta and the time?"},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "call_a", "name": "get_weather", "input": {"city": "Jakarta"}},
                    {"type": "tool_use", "id": "call_b", "name": "clock", "input": {}}
                ]},
                // Both parallel answers are in ONE user turn.
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "call_a", "content": "sunny, 31C"},
                    {"type": "tool_result", "tool_use_id": "call_b", "content": "noon"}
                ]}
            ])
        );
    }

    #[tokio::test]
    async fn text_after_the_results_follows_them_and_odd_ids_are_made_valid_on_both_sides() {
        let reply = json!({"id": "m", "model": "x", "content": [{"type": "text", "text": "ok"}],
            "stop_reason": "end_turn", "usage": {"input_tokens": 1, "output_tokens": 1}});
        let (url, fake) = start_fake(Answer::Json(reply)).await;
        // An id that came from Gemini (letters, a dot and base64 characters).
        let msgs = json!([
            {"role": "user", "content": "q"},
            {"role": "assistant", "tool_calls": [{"id": "gm_ab12.c2ln+/=", "function": {"name": "clock", "arguments": "{}"}}]},
            {"role": "tool", "tool_call_id": "gm_ab12.c2ln+/=", "content": "noon"},
            {"role": "user", "content": "thanks"}
        ]);
        let mut b = body("claude-haiku-5-5", json!({}));
        b["messages"] = msgs;
        let r = send(&router(&url, Arc::new(NoopMeter)), post(&b, &[])).await;
        assert_eq!(r.status, 200, "{}", r.body);
        let sent = &fake.seen.lock().unwrap()[0].1;
        let call_id = sent["messages"][1]["content"][0]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            call_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        );
        assert_eq!(
            sent["messages"][2]["content"][0]["tool_use_id"],
            call_id.as_str()
        );
        assert_eq!(
            sent["messages"][2]["content"][1],
            json!({"type": "text", "text": "thanks"})
        );
    }

    #[tokio::test]
    async fn parallel_tool_use_comes_back_as_tool_calls_with_usage_billed() {
        let reply = json!({"id": "m", "model": "claude-haiku-5-5",
            "content": [
                {"type": "text", "text": "Let me check."},
                {"type": "tool_use", "id": "toolu_1", "name": "get_weather", "input": {"city": "Bandung"}},
                {"type": "tool_use", "id": "toolu_2", "name": "clock", "input": {}}],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 120, "output_tokens": 35, "cache_read_input_tokens": 10}});
        let (url, _fake) = start_fake(Answer::Json(reply)).await;
        let meter = TestMeter::new();
        let r = send(
            &router(&url, meter.clone()),
            post(
                &body("claude-haiku-5-5", json!({})),
                &[("x-graphrt-user", "alice")],
            ),
        )
        .await;
        assert_eq!(r.status, 200, "{}", r.body);
        let v = r.json();
        let msg = &v["choices"][0]["message"];
        assert_eq!(v["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(msg["content"], "Let me check.");
        assert_eq!(msg["tool_calls"][0]["id"], "toolu_1");
        assert_eq!(msg["tool_calls"][0]["type"], "function");
        assert_eq!(msg["tool_calls"][0]["function"]["name"], "get_weather");
        // Arguments are a JSON string, as in the OpenAI shape.
        let args: Value = serde_json::from_str(
            msg["tool_calls"][0]["function"]["arguments"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(args, json!({"city": "Bandung"}));
        assert_eq!(msg["tool_calls"][1]["function"]["arguments"], "{}");
        // Billing got the real usage of the answer, and the hold counted the tool text.
        let events = meter.events();
        assert!(matches!(&events[0], Event::Reserve { input_tokens, .. } if *input_tokens > 100));
        assert!(
            matches!(
                events.last(),
                Some(Event::Commit {
                    outcome: "ok",
                    usage: Usage {
                        input: 120,
                        output: 35,
                        cache_read: 10,
                        ..
                    },
                    estimated: false
                })
            ),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn a_streamed_call_arrives_with_dense_indexes_and_arguments_in_pieces() {
        let events = [
            (
                "message_start",
                json!({"type": "message_start", "message": {"usage": {"input_tokens": 90, "output_tokens": 1}}}),
            ),
            (
                "content_block_start",
                json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
            ),
            (
                "content_block_delta",
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Checking"}}),
            ),
            (
                "content_block_stop",
                json!({"type": "content_block_stop", "index": 0}),
            ),
            (
                "content_block_start",
                json!({"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": "toolu_1", "name": "get_weather", "input": {}}}),
            ),
            (
                "content_block_delta",
                json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": "{\"ci"}}),
            ),
            (
                "content_block_delta",
                json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": "ty\":\"Solo\"}"}}),
            ),
            (
                "content_block_stop",
                json!({"type": "content_block_stop", "index": 1}),
            ),
            (
                "content_block_start",
                json!({"type": "content_block_start", "index": 2, "content_block": {"type": "tool_use", "id": "toolu_2", "name": "clock", "input": {}}}),
            ),
            (
                "content_block_stop",
                json!({"type": "content_block_stop", "index": 2}),
            ),
            (
                "message_delta",
                json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 41}}),
            ),
            ("message_stop", json!({"type": "message_stop"})),
        ];
        for size in [7, 4096] {
            let (url, _fake) = start_fake(Answer::Sse(sse(&events), size)).await;
            let meter = TestMeter::new();
            let req = body(
                "claude-haiku-5-5",
                json!({"stream": true, "stream_options": {"include_usage": true}}),
            );
            let r = send(
                &router(&url, meter.clone()),
                post(&req, &[("x-graphrt-user", "alice")]),
            )
            .await;
            assert_eq!(r.status, 200, "{}", r.body);
            let chunks = deltas(&r.body);
            let calls = assembled(&chunks);
            assert_eq!(calls.len(), 2, "{calls:?}");
            assert_eq!(
                (calls[0].0, calls[0].1.as_str(), calls[0].2.as_str()),
                (0, "toolu_1", "get_weather")
            );
            assert_eq!(calls[0].3, "{\"city\":\"Solo\"}");
            // The call that streamed no arguments at all still ends with valid JSON.
            assert_eq!(
                (calls[1].0, calls[1].1.as_str(), calls[1].3.as_str()),
                (1, "toolu_2", "{}")
            );
            assert_eq!(finish_reasons(&chunks), vec!["tool_calls"]);
            let text: String = chunks
                .iter()
                .filter_map(|c| c["choices"][0]["delta"]["content"].as_str())
                .collect();
            assert_eq!(text, "Checking");
            assert_eq!(chunks.last().unwrap()["usage"]["completion_tokens"], 41);
            assert!(r.body.trim_end().ends_with("data: [DONE]"));
            let ev = meter.wait_for(2).await;
            assert!(
                matches!(
                    ev.last(),
                    Some(Event::Commit {
                        outcome: "ok",
                        usage: Usage {
                            input: 90,
                            output: 41,
                            ..
                        },
                        estimated: false
                    })
                ),
                "{ev:?}"
            );
        }
    }

    #[tokio::test]
    async fn tool_choice_variants_map_to_anthropics() {
        let reply = json!({"id": "m", "model": "x", "content": [{"type": "text", "text": "ok"}],
            "stop_reason": "end_turn", "usage": {"input_tokens": 1, "output_tokens": 1}});
        let (url, fake) = start_fake(Answer::Json(reply)).await;
        let router = router(&url, Arc::new(NoopMeter));
        for (choice, parallel, expected) in [
            (json!("none"), None, Some(json!({"type": "none"}))),
            (json!("required"), None, Some(json!({"type": "any"}))),
            (json!("auto"), None, None),
            (
                json!("auto"),
                Some(false),
                Some(json!({"type": "auto", "disable_parallel_tool_use": true})),
            ),
        ] {
            let mut extra = json!({"tool_choice": choice});
            if let Some(p) = parallel {
                extra["parallel_tool_calls"] = json!(p);
            }
            let r = send(&router, post(&body("claude-haiku-5-5", extra), &[])).await;
            assert_eq!(r.status, 200, "{}", r.body);
            let sent = fake.seen.lock().unwrap().last().unwrap().1.clone();
            assert_eq!(sent.get("tool_choice").cloned(), expected, "{choice}");
        }
        let _ = claude(json!({}));
    }
}

// ------------------------------------------------------------------------ OpenAI

mod openai {
    use super::*;
    use common::http_fake::{Answer, sse_lines, start};

    fn router(url: &str, meter: Arc<dyn graphrt_router::meter::Meter>) -> axum::Router {
        let p = OpenAiProvider::new(url, Some("k".into())).unwrap();
        router_with(Registry::new().with(Arc::new(p)), meter, &config(&[]))
    }

    #[tokio::test]
    async fn the_request_keeps_the_openai_shape_tool_messages_stay_separate() {
        let reply = json!({"id": "c", "model": "gpt-4o-mini", "choices": [{"index": 0,
            "message": {"role": "assistant", "content": "Sunny."}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 40, "completion_tokens": 3}});
        let (url, fake) = start(Answer::Json(reply)).await;
        let mut b = body(
            "gpt-4o-mini",
            json!({"tool_choice": "required", "parallel_tool_calls": false}),
        );
        b["messages"]
            .as_array_mut()
            .unwrap()
            .push(json!({"role": "user", "content": "thanks"}));
        let r = send(&router(&url, Arc::new(NoopMeter)), post(&b, &[])).await;
        assert_eq!(r.status, 200, "{}", r.body);
        let sent = fake.last().2;
        assert_eq!(sent["tools"][0]["type"], "function");
        assert_eq!(sent["tools"][0]["function"]["name"], "get_weather");
        assert_eq!(sent["tool_choice"], "required");
        assert_eq!(sent["parallel_tool_calls"], false);
        assert_eq!(
            sent["messages"],
            json!([
                {"role": "system", "content": "be brief"},
                {"role": "user", "content": "weather in Jakarta and the time?"},
                {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "call_a", "type": "function", "function": {"name": "get_weather", "arguments": "{\"city\":\"Jakarta\"}"}},
                    {"id": "call_b", "type": "function", "function": {"name": "clock", "arguments": "{}"}}]},
                {"role": "tool", "tool_call_id": "call_a", "content": "sunny, 31C"},
                {"role": "tool", "tool_call_id": "call_b", "content": "noon"},
                {"role": "user", "content": "thanks"}
            ])
        );
    }

    #[tokio::test]
    async fn tool_calls_come_back_and_none_means_content_null() {
        let reply = json!({"id": "c", "model": "gpt-4o-mini", "choices": [{"index": 0,
            "message": {"role": "assistant", "content": null, "tool_calls": [
                {"id": "call_1", "type": "function", "function": {"name": "clock", "arguments": "{}"}},
                {"id": "call_2", "type": "function", "function": {"name": "get_weather", "arguments": "{\"city\":\"Medan\"}"}}]},
            "finish_reason": "tool_calls"}],
            "usage": {"prompt_tokens": 100, "completion_tokens": 20}});
        let (url, _fake) = start(Answer::Json(reply)).await;
        let meter = TestMeter::new();
        let r = send(
            &router(&url, meter.clone()),
            post(
                &body("gpt-4o-mini", json!({})),
                &[("x-graphrt-user", "alice")],
            ),
        )
        .await;
        assert_eq!(r.status, 200, "{}", r.body);
        let v = r.json();
        assert!(v["choices"][0]["message"]["content"].is_null());
        assert_eq!(v["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(
            v["choices"][0]["message"]["tool_calls"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            v["choices"][0]["message"]["tool_calls"][1]["function"]["arguments"],
            "{\"city\":\"Medan\"}"
        );
        let ev = meter.events();
        assert!(
            matches!(
                ev.last(),
                Some(Event::Commit {
                    usage: Usage {
                        input: 100,
                        output: 20,
                        ..
                    },
                    estimated: false,
                    ..
                })
            ),
            "{ev:?}"
        );
    }

    #[tokio::test]
    async fn streamed_calls_with_and_without_an_index_are_rebuilt() {
        for with_index in [true, false] {
            let idx = |i: u64| if with_index { json!(i) } else { Value::Null };
            let piece = |index: Value, id: Option<&str>, name: Option<&str>, args: &str| {
                let mut call = json!({"function": {"arguments": args}});
                if !index.is_null() {
                    call["index"] = index;
                }
                if let Some(id) = id {
                    call["id"] = json!(id);
                    call["type"] = json!("function");
                }
                if let Some(n) = name {
                    call["function"]["name"] = json!(n);
                }
                json!({"choices": [{"delta": {"tool_calls": [call]}, "finish_reason": null}]})
            };
            let sse = sse_lines(&[
                json!({"choices": [{"delta": {"role": "assistant", "content": null}, "finish_reason": null}]}),
                piece(idx(0), Some("call_1"), Some("get_weather"), ""),
                piece(idx(0), None, None, "{\"city\":"),
                piece(idx(0), None, None, "\"Bali\"}"),
                piece(idx(1), Some("call_2"), Some("clock"), ""),
                json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
                json!({"choices": [], "usage": {"prompt_tokens": 60, "completion_tokens": 25}}),
            ]) + "data: [DONE]\n\n";
            let (url, fake) = start(Answer::Sse(sse, 23)).await;
            let meter = TestMeter::new();
            let req = body(
                "gpt-4o-mini",
                json!({"stream": true, "stream_options": {"include_usage": true}}),
            );
            let r = send(
                &router(&url, meter.clone()),
                post(&req, &[("x-graphrt-user", "alice")]),
            )
            .await;
            assert_eq!(r.status, 200, "{}", r.body);
            assert_eq!(fake.last().2["stream"], true);
            let chunks = deltas(&r.body);
            let calls = assembled(&chunks);
            assert_eq!(calls.len(), 2, "with_index={with_index}: {calls:?}");
            assert_eq!(
                (
                    calls[0].1.as_str(),
                    calls[0].2.as_str(),
                    calls[0].3.as_str()
                ),
                ("call_1", "get_weather", "{\"city\":\"Bali\"}")
            );
            assert_eq!((calls[1].1.as_str(), calls[1].3.as_str()), ("call_2", "{}"));
            assert_eq!(finish_reasons(&chunks), vec!["tool_calls"]);
            let ev = meter.wait_for(2).await;
            assert!(
                matches!(
                    ev.last(),
                    Some(Event::Commit {
                        outcome: "ok",
                        usage: Usage {
                            input: 60,
                            output: 25,
                            ..
                        },
                        estimated: false
                    })
                ),
                "{ev:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_server_that_says_stop_after_streaming_calls_still_ends_on_tool_calls() {
        let sse = sse_lines(&[
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "c1", "function": {"name": "clock", "arguments": "{}"}}]}, "finish_reason": null}]}),
            json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}),
        ]) + "data: [DONE]\n\n";
        let (url, _fake) = start(Answer::Sse(sse, 64)).await;
        let r = send(
            &router(&url, Arc::new(NoopMeter)),
            post(&body("gpt-4o-mini", json!({"stream": true})), &[]),
        )
        .await;
        assert_eq!(finish_reasons(&deltas(&r.body)), vec!["tool_calls"]);
    }
}

// ------------------------------------------------------------------------ Gemini

mod gemini {
    use super::*;
    use common::http_fake::{Answer, sse_lines, start};

    fn router(url: &str, meter: Arc<dyn graphrt_router::meter::Meter>) -> axum::Router {
        let p = GeminiProvider::new(url, Some("g".into())).unwrap();
        router_with(Registry::new().with(Arc::new(p)), meter, &config(&[]))
    }

    #[tokio::test]
    async fn the_request_has_function_declarations_responses_and_returns_the_signature() {
        let reply = json!({"responseId": "r", "modelVersion": "gemini-x",
            "candidates": [{"content": {"parts": [{"text": "Sunny."}]}, "finishReason": "STOP"}],
            "usageMetadata": {"promptTokenCount": 30, "candidatesTokenCount": 3}});
        let (url, fake) = start(Answer::Json(reply)).await;
        // The id of a call Gemini made earlier, with its signature after the dot.
        let msgs = json!([
            {"role": "user", "content": "weather?"},
            {"role": "assistant", "content": null, "tool_calls": [
                {"id": "gm_0123.SIG==", "type": "function", "function": {"name": "get_weather", "arguments": "{\"city\":\"Jakarta\"}"}},
                {"id": "gm_4567", "type": "function", "function": {"name": "clock", "arguments": "{}"}}]},
            {"role": "tool", "tool_call_id": "gm_0123.SIG==", "content": "{\"temp\": 31}"},
            {"role": "tool", "tool_call_id": "gm_4567", "content": "noon"}
        ]);
        let mut b = body(
            "gemini-3.5-flash-lite",
            json!({"tool_choice": {"type": "function", "function": {"name": "clock"}}}),
        );
        b["messages"] = msgs;
        let r = send(&router(&url, Arc::new(NoopMeter)), post(&b, &[])).await;
        assert_eq!(r.status, 200, "{}", r.body);
        let sent = fake.last().2;
        let decls = &sent["tools"][0]["functionDeclarations"];
        assert_eq!(decls[0]["name"], "get_weather");
        // Keys Gemini refuses are gone, the rest of the schema stays.
        assert!(decls[0]["parameters"].get("$schema").is_none());
        assert!(decls[0]["parameters"].get("additionalProperties").is_none());
        assert_eq!(decls[0]["parameters"]["required"], json!(["city"]));
        // A tool without arguments has no `parameters`.
        assert!(decls[1].get("parameters").is_none());
        assert_eq!(
            sent["toolConfig"],
            json!({"functionCallingConfig": {"mode": "ANY", "allowedFunctionNames": ["clock"]}})
        );
        assert_eq!(
            sent["contents"],
            json!([
                {"role": "user", "parts": [{"text": "weather?"}]},
                {"role": "model", "parts": [
                    {"functionCall": {"name": "get_weather", "args": {"city": "Jakarta"}}, "thoughtSignature": "SIG=="},
                    {"functionCall": {"name": "clock", "args": {}}}]},
                {"role": "user", "parts": [
                    {"functionResponse": {"name": "get_weather", "response": {"temp": 31}}},
                    {"functionResponse": {"name": "clock", "response": {"result": "noon"}}}]}
            ])
        );
    }

    #[tokio::test]
    async fn function_calls_get_ids_with_the_signature_and_finish_as_tool_calls() {
        let reply = json!({"responseId": "r", "modelVersion": "gemini-x",
            "candidates": [{"content": {"parts": [
                {"text": "On it."},
                {"functionCall": {"name": "get_weather", "args": {"city": "Surabaya"}}, "thoughtSignature": "abc123"},
                {"functionCall": {"name": "clock"}}]}, "finishReason": "STOP"}],
            "usageMetadata": {"promptTokenCount": 80, "candidatesTokenCount": 12, "thoughtsTokenCount": 5}});
        let (url, _fake) = start(Answer::Json(reply)).await;
        let meter = TestMeter::new();
        let r = send(
            &router(&url, meter.clone()),
            post(
                &body("gemini-3.5-flash-lite", json!({})),
                &[("x-graphrt-user", "alice")],
            ),
        )
        .await;
        assert_eq!(r.status, 200, "{}", r.body);
        let v = r.json();
        let calls = v["choices"][0]["message"]["tool_calls"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(v["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(v["choices"][0]["message"]["content"], "On it.");
        assert_eq!(calls.len(), 2);
        let first = calls[0]["id"].as_str().unwrap();
        assert!(
            first.starts_with("gm_") && first.ends_with(".abc123"),
            "{first}"
        );
        assert!(!calls[1]["id"].as_str().unwrap().contains('.'));
        assert_ne!(first, calls[1]["id"].as_str().unwrap());
        assert_eq!(calls[0]["function"]["arguments"], "{\"city\":\"Surabaya\"}");
        assert_eq!(calls[1]["function"]["arguments"], "{}");
        let ev = meter.events();
        assert!(
            matches!(
                ev.last(),
                Some(Event::Commit {
                    usage: Usage {
                        input: 80,
                        output: 12,
                        reasoning: 5,
                        ..
                    },
                    estimated: false,
                    ..
                })
            ),
            "{ev:?}"
        );
    }

    #[tokio::test]
    async fn streamed_function_calls_arrive_whole_with_dense_indexes() {
        let sse = sse_lines(&[
            json!({"candidates": [{"content": {"parts": [{"text": "Hm "}]}}]}),
            json!({"candidates": [{"content": {"parts": [
                {"functionCall": {"name": "get_weather", "args": {"city": "Kupang"}}, "thoughtSignature": "sig9"}]}}]}),
            json!({"candidates": [{"content": {"parts": [{"functionCall": {"name": "clock", "args": {}}}]}, "finishReason": "STOP"}],
                "usageMetadata": {"promptTokenCount": 44, "candidatesTokenCount": 9}}),
        ]);
        let (url, fake) = start(Answer::Sse(sse, 31)).await;
        let meter = TestMeter::new();
        let req = body(
            "gemini-3.5-flash-lite",
            json!({"stream": true, "stream_options": {"include_usage": true}}),
        );
        let r = send(
            &router(&url, meter.clone()),
            post(&req, &[("x-graphrt-user", "alice")]),
        )
        .await;
        assert_eq!(r.status, 200, "{}", r.body);
        assert!(fake.last().0.contains("streamGenerateContent"));
        let chunks = deltas(&r.body);
        let calls = assembled(&chunks);
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert!(calls[0].1.ends_with(".sig9"));
        assert_eq!(
            (calls[0].2.as_str(), calls[0].3.as_str()),
            ("get_weather", "{\"city\":\"Kupang\"}")
        );
        assert_eq!(
            (calls[1].0, calls[1].2.as_str(), calls[1].3.as_str()),
            (1, "clock", "{}")
        );
        assert_eq!(finish_reasons(&chunks), vec!["tool_calls"]);
        let ev = meter.wait_for(2).await;
        assert!(
            matches!(
                ev.last(),
                Some(Event::Commit {
                    outcome: "ok",
                    usage: Usage {
                        input: 44,
                        output: 9,
                        ..
                    },
                    estimated: false
                })
            ),
            "{ev:?}"
        );
    }
}

// ------------------------------------------------------------------------ mock provider

#[tokio::test]
async fn a_mock_streams_a_call_bit_by_bit_and_billing_gets_one_commit() {
    let meter = TestMeter::new();
    let (router, mock) = mock_router(meter.clone());
    mock.push(Script::ToolCalls {
        text: Vec::new(),
        calls: vec![ToolCall {
            id: "call_1".into(),
            name: "get_weather".into(),
            arguments: "{\"city\":\"Jakarta\",\"unit\":\"c\"}".into(),
        }],
        chunk: 5,
        usage: Usage {
            input: 70,
            output: 18,
            ..Usage::default()
        },
        fail_after: None,
    });
    let req = body(
        "mock-small",
        json!({"stream": true, "stream_options": {"include_usage": true}}),
    );
    let r = send(&router, post(&req, &[("x-graphrt-user", "alice")])).await;
    let chunks = deltas(&r.body);
    let pieces = chunks
        .iter()
        .filter(|c| c["choices"][0]["delta"]["tool_calls"].is_array())
        .count();
    assert!(
        pieces > 3,
        "arguments arrive in several pieces, got {pieces}"
    );
    let calls = assembled(&chunks);
    assert_eq!(calls[0].3, "{\"city\":\"Jakarta\",\"unit\":\"c\"}");
    // The provider saw what the client sent, normalized.
    let seen = mock.last_request().expect("request");
    assert_eq!(seen.tools.len(), 2);
    assert_eq!(seen.messages[1].tool_calls.len(), 2);
    assert_eq!(seen.messages[2].tool_results.len(), 2);
    let ev = meter.wait_for(2).await;
    assert_eq!(
        ev.iter()
            .filter(|e| matches!(e, Event::Commit { .. }))
            .count(),
        1
    );
    assert!(matches!(
        ev.last(),
        Some(Event::Commit {
            usage: Usage {
                input: 70,
                output: 18,
                ..
            },
            ..
        })
    ));
}

#[tokio::test]
async fn a_stream_cut_in_the_middle_of_a_call_is_charged_for_what_was_sent() {
    use graphrt_router::provider::mock::{MockFailure, Script as S};
    let meter = TestMeter::new();
    let (router, mock) = mock_router(meter.clone());
    // The provider reports no usage before it breaks, so the router's own count of what it
    // delivered (the call's name and arguments) is the floor of the charge.
    mock.push(S::ToolCalls {
        text: Vec::new(),
        calls: vec![ToolCall {
            id: "call_1".into(),
            name: "write_file".into(),
            arguments: format!("{{\"text\":\"{}\"}}", "x".repeat(400)),
        }],
        chunk: 50,
        usage: Usage::default(),
        fail_after: Some(MockFailure::Unavailable),
    });
    let r = send(
        &router,
        post(
            &body("mock-small", json!({"stream": true})),
            &[("x-graphrt-user", "alice")],
        ),
    )
    .await;
    assert_eq!(r.status, 200);
    assert!(
        r.body.contains("\"error\""),
        "the client is told the stream broke: {}",
        r.body
    );
    let ev = meter.wait_for(2).await;
    assert!(
        matches!(ev.last(), Some(Event::Commit { outcome: "partial", estimated: true, usage: Usage { output, .. } }) if *output >= 100),
        "{ev:?}"
    );
}

#[tokio::test]
async fn escalation_does_not_redo_an_answer_that_is_a_tool_call() {
    use graphrt_router::provider::mock::Script as S;
    let rig = routed(TestMeter::new(), &routing_json(1), None);
    // The cheap model answers with no text, only a call: a whole answer, not a failure.
    rig.mock.push(S::ToolCalls {
        text: Vec::new(),
        calls: vec![ToolCall {
            id: "call_1".into(),
            name: "clock".into(),
            arguments: "{}".into(),
        }],
        chunk: 8,
        usage: Usage {
            input: 10,
            output: 4,
            ..Usage::default()
        },
        fail_after: None,
    });
    let mut req = auto_request(json!({}));
    req["tools"] = tools();
    let r = send(
        &rig.router,
        post(
            &req,
            &[("x-graphrt-user", "alice"), ("x-graphrt-task", "extract")],
        ),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.headers.get("x-graphrt-escalated").is_none());
    assert_eq!(r.json()["choices"][0]["finish_reason"], "tool_calls");
    assert_eq!(rig.mock.calls(), 1, "the tool call was asked for once");
}

#[tokio::test]
async fn escalation_of_an_empty_answer_with_tools_still_happens_once_without_repeating_old_calls() {
    use graphrt_router::provider::mock::Script as S;
    let rig = routed(TestMeter::new(), &routing_json(1), None);
    rig.mock.push(S::Reply {
        pieces: vec!["  ".into()],
        usage: Usage {
            input: 10,
            output: 1,
            ..Usage::default()
        },
        finish: FinishReason::Stop,
    });
    let mut req = auto_request(json!({}));
    req["tools"] = tools();
    req["messages"] = history();
    let r = send(
        &rig.router,
        post(
            &req,
            &[("x-graphrt-user", "alice"), ("x-graphrt-task", "extract")],
        ),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.headers["x-graphrt-escalated"], "true");
    assert_eq!(rig.mock.calls(), 2);
    // The retry carries the very same conversation: the tool calls made earlier are history
    // the client already ran, they are sent again as history and never as new calls.
    let seen = rig.mock.last_request().expect("request");
    assert_eq!(seen.messages[1].tool_calls.len(), 2);
    assert_eq!(seen.messages[2].tool_results.len(), 2);
    assert!(
        r.json()["choices"][0]["message"]
            .get("tool_calls")
            .is_none()
    );
}

#[tokio::test]
async fn bad_tool_input_is_a_400_before_any_provider_call() {
    let (router, mock) = mock_router(Arc::new(NoopMeter));
    let cases = [
        (
            json!({"tools": [{"type": "function", "function": {"name": "bad name"}}]}),
            "invalid_tools",
        ),
        (json!({"tool_choice": "maybe"}), "invalid_tool_choice"),
        (
            json!({"messages": [{"role": "user", "content": "x"}, {"role": "tool", "tool_call_id": "nope", "content": "r"}]}),
            "invalid_tool_message",
        ),
    ];
    for (extra, code) in cases {
        let r = send(&router, post(&body("mock-small", extra), &[])).await;
        assert_eq!(r.status, 400, "{}", r.body);
        assert_eq!(r.json()["error"]["code"], code);
    }
    assert_eq!(mock.calls(), 0);
}
