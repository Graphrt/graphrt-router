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

// ---------------------------------------------------------------- the conversation

/// The messages as the provider sees them, with `cache_control` removed and a text given as a
/// string written as one text block, so two calls can be compared byte for byte.
fn plain_messages(sent: &Value) -> Vec<Value> {
    sent["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            let mut m = m.clone();
            if let Some(text) = m["content"].as_str().map(str::to_owned) {
                m["content"] = json!([{"type": "text", "text": text}]);
            }
            for b in m["content"].as_array_mut().unwrap() {
                b.as_object_mut().unwrap().remove("cache_control");
            }
            m
        })
        .collect()
}

/// Indices of the messages that carry a breakpoint.
fn marked_messages(sent: &Value) -> Vec<usize> {
    sent["messages"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
        .filter(|(_, m)| {
            m["content"]
                .as_array()
                .is_some_and(|c| c.iter().any(marked))
        })
        .map(|(i, _)| i)
        .collect()
}

fn turns(n: usize) -> Vec<Value> {
    // user, assistant, user, ... ending on a user message; `n` is the number of messages.
    (0..n)
        .map(|i| {
            if i % 2 == 0 {
                json!({"role": "user", "content": format!("pertanyaan {i}")})
            } else {
                json!({"role": "assistant", "content": format!("jawaban {i}")})
            }
        })
        .collect()
}

async fn sent_for(conversations: Vec<Vec<Value>>, system: &str) -> Vec<Value> {
    let (url, fake) = start_fake(Answer::Json(reply(0, 0))).await;
    let router = router_for(&url, Some("sk"));
    for mut messages in conversations {
        messages.insert(0, json!({"role": "system", "content": system}));
        let r = send(&router, post(&claude(json!({ "messages": messages })), &[])).await;
        assert_eq!(r.status, 200, "{}", r.body);
    }
    let seen = fake.seen.lock().unwrap();
    seen.iter().map(|(_, b)| b.clone()).collect()
}

#[tokio::test]
async fn a_growing_conversation_marks_the_last_message_and_the_one_the_last_call_marked() {
    let sent = sent_for(vec![turns(1), turns(3), turns(5), turns(7)], &long_text()).await;
    // First call: one message, only the system prompt is marked.
    assert!(marked_messages(&sent[0]).is_empty());
    assert!(sent[0]["system"].is_array());
    // From the second call on: the last message and the user message of the turn before.
    assert_eq!(marked_messages(&sent[1]), vec![0, 2]);
    assert_eq!(marked_messages(&sent[2]), vec![2, 4]);
    assert_eq!(marked_messages(&sent[3]), vec![4, 6]);
    // The earlier mark of a call is exactly where the call before put its last mark.
    for pair in sent.windows(2).skip(1) {
        let earlier = *marked_messages(&pair[0]).last().unwrap();
        assert_eq!(marked_messages(&pair[1])[0], earlier);
    }
    // Tools, system and two messages: never more than 4.
    for body in &sent {
        let count = marked_messages(body).len()
            + usize::from(body["system"][0]["cache_control"].is_object());
        assert!(count <= 4);
    }
}

#[tokio::test]
async fn each_call_starts_with_the_bytes_of_the_call_before() {
    let sent = sent_for(vec![turns(3), turns(5), turns(7)], &long_text()).await;
    for pair in sent.windows(2) {
        assert_eq!(pair[0]["system"], pair[1]["system"], "system must not move");
        assert_eq!(pair[0]["model"], pair[1]["model"]);
        let (a, b) = (plain_messages(&pair[0]), plain_messages(&pair[1]));
        assert_eq!(a[..], b[..a.len()], "the older messages are the same bytes");
        let (a, b) = (
            serde_json::to_string(&a).unwrap(),
            serde_json::to_string(&b).unwrap(),
        );
        assert!(
            b.starts_with(a.trim_end_matches(']')),
            "a byte prefix of the next call"
        );
    }
}

#[tokio::test]
async fn a_tool_loop_is_cached_turn_after_turn_with_the_same_bytes() {
    let call = |n: usize| {
        json!({"role": "assistant", "content": null, "tool_calls": [
            {"id": format!("c{n}"), "type": "function",
             "function": {"name": "a", "arguments": format!("{{\"z\": {n}, \"a\": \"x\"}}")}}]})
    };
    let result = |n: usize| json!({"role": "tool", "tool_call_id": format!("c{n}"), "content": format!("hasil {n}")});
    let mut first = vec![
        json!({"role": "user", "content": "kerjakan"}),
        call(1),
        result(1),
    ];
    let mut second = first.clone();
    second.extend([call(2), result(2)]);
    let sent = sent_for(vec![std::mem::take(&mut first), second], &long_text()).await;
    assert_eq!(marked_messages(&sent[0]), vec![0, 2]);
    assert_eq!(marked_messages(&sent[1]), vec![2, 4]);
    let last = &sent[1]["messages"][4]["content"][0];
    assert_eq!(last["type"], "tool_result");
    assert!(marked(last));
    let (a, b) = (plain_messages(&sent[0]), plain_messages(&sent[1]));
    assert_eq!(a[..], b[..a.len()]);
}

#[tokio::test]
async fn a_short_conversation_is_not_marked() {
    let sent = sent_for(vec![turns(5)], "be brief").await;
    assert!(marked_messages(&sent[0]).is_empty());
    assert_eq!(sent[0]["system"], "be brief");
}

#[tokio::test]
async fn a_client_that_marked_something_gets_no_rolling_breakpoint() {
    let mut messages = turns(5);
    messages[0] = json!({"role": "user", "content": [
        {"type": "text", "text": "dokumen", "cache_control": {"type": "ephemeral"}}]});
    let sent = sent_for(vec![messages], &long_text()).await;
    assert_eq!(marked_messages(&sent[0]), vec![0]);
    assert!(
        sent[0]["system"].is_string(),
        "the client chose its own marks, so none are added"
    );
}
