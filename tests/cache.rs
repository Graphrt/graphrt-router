#![allow(clippy::expect_used, clippy::unwrap_used)]

//! Prompt caching on the Anthropic route: breakpoints the client sets are forwarded, the router
//! adds its own (tools and system prompt) only when the client set none and the prefix is long
//! enough, and the cache tokens of the answer reach the client and the meter.

mod common;

use std::sync::Arc;

use common::fake::*;
use common::*;
use graphrt_router::provider::Usage;
use graphrt_router::provider::{Registry, anthropic::AnthropicProvider};
use serde_json::{Value, json};

fn reply(read: u64, write: u64) -> Value {
    json!({
        "id": "msg_01", "type": "message", "role": "assistant", "model": "claude-haiku-5-5",
        "content": [{"type": "text", "text": "ok"}],
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 20, "output_tokens": 5,
                  "cache_read_input_tokens": read, "cache_creation_input_tokens": write}
    })
}

/// About 6000 estimated tokens, above the default minimum of 4096.
fn long_text() -> String {
    "Kamu adalah builder Graphrt Desktop. ".repeat(500)
}

fn tool(name: &str) -> Value {
    json!({"type": "function", "function": {
        "name": name, "description": "does a thing",
        "parameters": {"type": "object", "properties": {"x": {"type": "string"}}}}})
}

/// A tool definition of about 5000 estimated tokens.
fn big_tool(name: &str) -> Value {
    let mut t = tool(name);
    t["function"]["parameters"]["properties"]["x"]["description"] =
        json!("uraian panjang ".repeat(1000));
    t
}

async fn sent_body(body: Value) -> Value {
    let (url, fake) = start_fake(Answer::Json(reply(0, 0))).await;
    let router = router_for(&url, Some("sk"));
    let r = send(&router, post(&body, &[])).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let seen = fake.seen.lock().unwrap();
    seen[0].1.clone()
}

fn marked(v: &Value) -> bool {
    v.get("cache_control") == Some(&json!({"type": "ephemeral"}))
}

#[tokio::test]
async fn long_system_and_tools_get_automatic_breakpoints() {
    let sent = sent_body(claude(json!({
        "messages": [
            {"role": "system", "content": long_text()},
            {"role": "user", "content": "halo"}
        ],
        "tools": [big_tool("a"), big_tool("b")]
    })))
    .await;
    let system = sent["system"].as_array().expect("system as blocks");
    assert_eq!(system.len(), 1);
    assert_eq!(system[0]["text"], long_text());
    assert!(marked(&system[0]));
    let tools = sent["tools"].as_array().unwrap();
    assert!(!marked(&tools[0]), "only the last tool carries the mark");
    assert!(marked(&tools[1]));
    // The conversation itself is left alone.
    assert_eq!(
        sent["messages"],
        json!([{"role": "user", "content": "halo"}])
    );
}

#[tokio::test]
async fn a_short_prompt_is_left_alone() {
    let sent = sent_body(claude(json!({
        "messages": [
            {"role": "system", "content": "be brief"},
            {"role": "user", "content": "halo"}
        ],
        "tools": [tool("a")]
    })))
    .await;
    assert_eq!(sent["system"], "be brief");
    assert!(!marked(&sent["tools"][0]));
}

#[tokio::test]
async fn the_clients_own_breakpoints_are_forwarded_and_no_others_are_added() {
    let sent = sent_body(claude(json!({
        "messages": [
            {"role": "system", "content": [
                {"type": "text", "text": long_text()},
                {"type": "text", "text": "aturan tambahan", "cache_control": {"type": "ephemeral", "ttl": "1h"}}
            ]},
            {"role": "user", "content": [
                {"type": "text", "text": "dokumen", "cache_control": {"type": "ephemeral"}},
                {"type": "text", "text": "pertanyaan"}
            ]}
        ],
        "tools": [tool("a")]
    })))
    .await;
    let system = sent["system"].as_array().unwrap();
    assert_eq!(system.len(), 1);
    assert_eq!(system[0]["text"], format!("{}aturan tambahan", long_text()));
    // The ttl is dropped: only the 5 minute kind, which the price book can bill, is sent.
    assert_eq!(system[0]["cache_control"], json!({"type": "ephemeral"}));
    assert!(
        !marked(&sent["tools"][0]),
        "the client chose its own, so no automatic ones"
    );
    let content = sent["messages"][0]["content"].as_array().unwrap();
    assert_eq!(content.len(), 1);
    assert_eq!(content[0]["text"], "dokumenpertanyaan");
    assert!(marked(&content[0]));
}

#[tokio::test]
async fn a_breakpoint_in_the_middle_of_the_system_prompt_splits_it() {
    let sent = sent_body(claude(json!({
        "messages": [
            {"role": "system", "content": "tetap", "cache_control": {"type": "ephemeral"}},
            {"role": "system", "content": "berubah"},
            {"role": "user", "content": "halo"}
        ]
    })))
    .await;
    let system = sent["system"].as_array().unwrap();
    assert_eq!(system.len(), 2);
    assert_eq!(system[0]["text"], "tetap");
    assert!(marked(&system[0]));
    assert_eq!(system[1]["text"], "berubah");
    assert!(!marked(&system[1]));
}

#[tokio::test]
async fn tool_level_cache_control_and_tool_results_are_forwarded() {
    let mut t = tool("a");
    t["cache_control"] = json!({"type": "ephemeral"});
    let sent = sent_body(claude(json!({
        "messages": [
            {"role": "user", "content": "halo"},
            {"role": "assistant", "content": null, "tool_calls": [
                {"id": "c1", "type": "function", "function": {"name": "a", "arguments": "{}"}}]},
            {"role": "tool", "tool_call_id": "c1", "content": "hasil", "cache_control": {"type": "ephemeral"}}
        ],
        "tools": [t, tool("b")]
    })))
    .await;
    assert!(marked(&sent["tools"][0]));
    assert!(!marked(&sent["tools"][1]));
    let last = sent["messages"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(last["role"], "user");
    assert_eq!(last["content"][0]["type"], "tool_result");
    assert!(marked(&last["content"][0]));
}

#[tokio::test]
async fn more_than_four_breakpoints_keep_the_latest_four() {
    let mut messages = vec![json!({"role": "system", "content": "s"})];
    for i in 0..6 {
        messages.push(json!({"role": if i % 2 == 0 { "user" } else { "assistant" },
            "content": [{"type": "text", "text": format!("m{i}"), "cache_control": {"type": "ephemeral"}}]}));
    }
    messages.push(json!({"role": "user", "content": "akhir"}));
    let sent = sent_body(claude(json!({ "messages": messages }))).await;
    let marks = sent["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| {
            m["content"]
                .as_array()
                .is_some_and(|c| c.iter().any(marked))
        })
        .count();
    assert_eq!(marks, 4);
    assert!(
        marked(&sent["messages"][5]["content"][0]) || marked(&sent["messages"][4]["content"][0])
    );
}

#[tokio::test]
async fn a_bad_cache_control_is_a_clear_400() {
    let (url, fake) = start_fake(Answer::Json(reply(0, 0))).await;
    let router = router_for(&url, Some("sk"));
    let body = claude(json!({"messages": [{"role": "user", "content": [
        {"type": "text", "text": "x", "cache_control": {"type": "forever"}}]}]}));
    let r = send(&router, post(&body, &[])).await;
    assert_eq!(r.status, 400);
    assert_eq!(r.json()["error"]["code"], "invalid_cache_control");
    assert!(fake.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn automatic_breakpoints_can_be_turned_off() {
    let (url, fake) = start_fake(Answer::Json(reply(0, 0))).await;
    let provider = AnthropicProvider::new(&url, Some("sk".into()))
        .unwrap()
        .with_cache_policy(graphrt_router::provider::anthropic::CachePolicy {
            auto: false,
            min_tokens: 4096,
        });
    let router = router_with(
        Registry::new().with(Arc::new(provider)),
        Arc::new(graphrt_router::meter::NoopMeter),
        &config(&[]),
    );
    let body = claude(json!({"messages": [
        {"role": "system", "content": long_text()}, {"role": "user", "content": "halo"}]}));
    let r = send(&router, post(&body, &[])).await;
    assert_eq!(r.status, 200);
    assert!(fake.seen.lock().unwrap()[0].1["system"].is_string());
}

#[tokio::test]
async fn cache_tokens_reach_the_client_and_the_meter() {
    let (url, _fake) = start_fake(Answer::Json(reply(1_500, 300))).await;
    let provider = AnthropicProvider::new(&url, Some("sk".into())).unwrap();
    let meter = TestMeter::new();
    let router = router_with(
        Registry::new().with(Arc::new(provider)),
        meter.clone(),
        &config(&[]),
    );
    let r = send(
        &router,
        post(&claude(json!({})), &[("x-graphrt-user", "u1")]),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let u = &r.json()["usage"];
    assert_eq!(u["prompt_tokens"], 1_820);
    assert_eq!(u["prompt_tokens_details"]["cached_tokens"], 1_500);
    assert_eq!(u["prompt_tokens_details"]["cache_write_tokens"], 300);
    assert_eq!(u["cache_write_tokens"], 300);
    let commits = meter.commits.lock().unwrap();
    assert_eq!(
        commits[0].usage,
        Usage {
            input: 20,
            output: 5,
            cache_read: 1_500,
            cache_write: 300,
            reasoning: 0
        }
    );
}
