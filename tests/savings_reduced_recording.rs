#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
//! The contract with Graphrt Desktop 0.4.14 and later: Desktop no longer posts whole run
//! recordings to `/v1/estimate`, `/v1/savings/plan` and `/v1/savings/recommend`, it posts a
//! reduced one. These tests prove that the full and the reduced form of the same recording get
//! the same answer, so a stricter reader of recordings cannot break Desktop, or change its
//! advice, without a test failing.
//!
//! The reduced form, per model call (`reduce_for_estimate`, `reduce_for_recommend` below):
//! - estimate and plan: `{"kind":"model","input":{"model":M,"max_tokens":N},
//!   "output":{"deltas":[{"usage":{"prompt_tokens":P,"completion_tokens":C}}]}}`, where P and C
//!   are the largest figures over the call's usage deltas. `max_tokens` is left out when the
//!   recording has none. A call without usage has `input.messages` with one string of filler as
//!   long (in characters) as the real text, and no deltas.
//! - recommend: the same, plus `node`, plus one delta with the joined answer text, plus the tool
//!   calls (`index`, `name`, joined `arguments`).

mod common;

use axum::body::Body;
use axum::http::Request;
use common::*;
use serde_json::{Map, Value, json};

// --- the full recording, as `graphrt run --record` writes it ---------------------------------

fn header() -> Value {
    json!({"graphrt_recording": 1, "created_by": "graphrt 2.1.1", "workflow": "orders", "started_at": "2026-12-28T09:00:00Z"})
}

fn text(t: &str) -> Value {
    json!({"text": t})
}

fn reasoning(t: &str) -> Value {
    json!({"reasoning": t})
}

fn usage(prompt: u64, completion: u64) -> Value {
    json!({"usage": {"prompt_tokens": prompt, "completion_tokens": completion,
                     "total_tokens": prompt + completion, "cache_read_tokens": 64, "cache_write_tokens": 0}})
}

fn tool_piece(index: u64, id: Option<&str>, name: Option<&str>, args: &str) -> Value {
    let mut t = Map::new();
    t.insert("index".into(), json!(index));
    if let Some(id) = id {
        t.insert("id".into(), json!(id));
    }
    if let Some(name) = name {
        t.insert("name".into(), json!(name));
    }
    t.insert("arguments".into(), json!(args));
    json!({ "tool_call": t })
}

fn finish() -> Value {
    json!({"finish": "stop"})
}

/// Prompt text with everything the character count must handle: roles, types and ids (not
/// counted), several parts, an image URL and characters of more than one byte.
fn messages(prompt: &str) -> Value {
    json!([
        {"role": "system", "content": "Kamu asisten toko. Jawab singkat, sopan — dan akurat. 🙂"},
        {"role": "user", "content": [
            {"type": "text", "text": prompt},
            {"type": "image_url", "image_url": {"url": "https://example.test/order-123.png"}}
        ]},
        {"role": "assistant", "content": null, "tool_calls": [
            {"id": "call_0", "type": "function", "function": {"name": "orders_search", "arguments": "{\"order_id\":\"123\"}"}}
        ]},
        {"role": "tool", "tool_call_id": "call_0", "content": "{\"status\":\"shipped\",\"city\":\"Jakarta\"}"}
    ])
}

fn tool_defs() -> Value {
    json!([{"type": "function", "function": {
        "name": "orders_search", "description": "Find an order by its id.",
        "parameters": {"type": "object", "properties": {"order_id": {"type": "string"}}}
    }}])
}

struct Call<'a> {
    node: Option<&'a str>,
    model: &'a str,
    max_tokens: Option<u64>,
    prompt: &'a str,
    tools: bool,
    deltas: Vec<Value>,
}

impl<'a> Call<'a> {
    fn new(node: &'a str, model: &'a str, deltas: Vec<Value>) -> Self {
        Self {
            node: Some(node),
            model,
            max_tokens: Some(400),
            prompt: "Ringkas status pesanan 123 untuk Bu Rina.",
            tools: false,
            deltas,
        }
    }
}

fn model_line(seq: u64, c: &Call<'_>) -> Value {
    let mut input = Map::new();
    input.insert("model".into(), json!(c.model));
    if let Some(m) = c.max_tokens {
        input.insert("max_tokens".into(), json!(m));
    }
    input.insert("temperature".into(), json!(0.2));
    input.insert("messages".into(), messages(c.prompt));
    if c.tools {
        input.insert("tools".into(), tool_defs());
    }
    let mut line = Map::new();
    line.insert("seq".into(), json!(seq));
    line.insert("kind".into(), json!("model"));
    if let Some(n) = c.node {
        line.insert("node".into(), json!(n));
    }
    line.insert("target".into(), json!("openai"));
    line.insert("ms".into(), json!(812));
    line.insert("input".into(), Value::Object(input));
    line.insert("output".into(), json!({ "deltas": c.deltas }));
    line.insert("cost_micros".into(), json!(1234));
    Value::Object(line)
}

/// Lines a run writes besides model calls; every reader skips them.
fn other_lines(seq: u64) -> Vec<Value> {
    vec![
        json!({"seq": seq, "kind": "node", "node": "lookup", "target": "http-request",
               "input": {"url": "https://shop.test/orders/123"}, "output": {"status": 200, "body": "Rina, Jakarta"}}),
        json!({"seq": seq + 1, "kind": "tool", "node": "agent", "target": "orders/search",
               "input": {"order_id": "123"}, "output": {"status": "shipped"}}),
        json!({"seq": seq + 2, "kind": "embedding", "node": "memory", "target": "openai",
               "input": {"model": "text-embedding-3-small", "input": ["Rina"]},
               "output": {"usage": {"prompt_tokens": 3}}}),
    ]
}

/// A full recording: the header, then the calls with other lines in between, numbered in order.
fn full(calls: &[Call<'_>]) -> Vec<Value> {
    let mut lines = vec![header()];
    let mut seq = 1;
    for (i, c) in calls.iter().enumerate() {
        if i % 2 == 0 {
            for l in other_lines(seq) {
                lines.push(l);
                seq += 1;
            }
        }
        lines.push(model_line(seq, c));
        seq += 1;
    }
    lines
}

/// A candidate recording: the original calls, then the calls replayed on the candidate model.
fn full_candidate(original: &[Call<'_>], replayed: &[Call<'_>]) -> Vec<Value> {
    let mut lines = full(original);
    // The header is line 0, so the next call's `seq` is the number of lines so far.
    let first = lines.len() as u64;
    lines.extend((first..).zip(replayed).map(|(seq, c)| model_line(seq, c)));
    lines
}

fn text_of(lines: &[Value]) -> String {
    lines
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

// --- the reduction Desktop does ---------------------------------------------------------------

/// Characters of every string in the prompt, except the labels `role`, `type` and `id`.
fn prompt_chars(v: Option<&Value>) -> usize {
    match v {
        Some(Value::String(s)) => s.chars().count(),
        Some(Value::Array(a)) => a.iter().map(|x| prompt_chars(Some(x))).sum(),
        Some(Value::Object(o)) => o
            .iter()
            .filter(|(k, _)| !matches!(k.as_str(), "role" | "type" | "id"))
            .map(|(_, x)| prompt_chars(Some(x)))
            .sum(),
        _ => 0,
    }
}

fn largest_usage(deltas: &[Value]) -> Option<(u64, u64)> {
    let figure = |u: &Value, k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
    deltas
        .iter()
        .filter_map(|d| d.get("usage"))
        .fold(None, |acc, u| {
            let (p, c) = acc.unwrap_or((0, 0));
            Some((
                p.max(figure(u, "prompt_tokens")),
                c.max(figure(u, "completion_tokens")),
            ))
        })
}

/// The reduced line for one full model line; `with_answer` adds what recommend needs.
fn reduce_line(line: &Value, with_answer: bool) -> Value {
    let input = &line["input"];
    let deltas = line
        .pointer("/output/deltas")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut small_input = Map::new();
    small_input.insert("model".into(), input["model"].clone());
    if let Some(m) = input.get("max_tokens").and_then(Value::as_u64) {
        small_input.insert("max_tokens".into(), json!(m));
    }
    let mut out = Vec::new();
    match largest_usage(&deltas) {
        Some((p, c)) => {
            out.push(json!({"usage": {"prompt_tokens": p, "completion_tokens": c}}));
        }
        None => {
            let chars = prompt_chars(input.get("messages")) + prompt_chars(input.get("tools"));
            small_input.insert("messages".into(), json!(["x".repeat(chars)]));
        }
    }
    let mut reduced = Map::new();
    reduced.insert("kind".into(), json!("model"));
    if with_answer {
        if let Some(n) = line.get("node") {
            reduced.insert("node".into(), n.clone());
        }
        let answer: String = deltas
            .iter()
            .filter_map(|d| d.get("text").and_then(Value::as_str))
            .collect();
        let mut extra = Vec::new();
        if !answer.is_empty() {
            extra.push(json!({ "text": answer }));
        }
        // Tool calls arrive in pieces; join them per index, in the order the index first came.
        let mut tools: Vec<(u64, String, String)> = Vec::new();
        for t in deltas.iter().filter_map(|d| d.get("tool_call")) {
            let index = t.get("index").and_then(Value::as_u64).unwrap_or(0);
            let slot = match tools.iter().position(|(i, _, _)| *i == index) {
                Some(p) => p,
                None => {
                    tools.push((index, String::new(), String::new()));
                    tools.len() - 1
                }
            };
            if let Some(n) = t.get("name").and_then(Value::as_str) {
                tools[slot].1.push_str(n);
            }
            if let Some(a) = t.get("arguments").and_then(Value::as_str) {
                tools[slot].2.push_str(a);
            }
        }
        for (index, name, arguments) in tools {
            extra
                .push(json!({"tool_call": {"index": index, "name": name, "arguments": arguments}}));
        }
        extra.extend(out);
        out = extra;
    }
    reduced.insert("input".into(), Value::Object(small_input));
    if !out.is_empty() {
        reduced.insert("output".into(), json!({ "deltas": out }));
    }
    Value::Object(reduced)
}

fn reduce(lines: &[Value], with_answer: bool) -> Vec<Value> {
    let mut small = vec![json!({"graphrt_recording": 1})];
    small.extend(
        lines
            .iter()
            .filter(|l| l.get("kind").and_then(Value::as_str) == Some("model"))
            .map(|l| reduce_line(l, with_answer)),
    );
    small
}

fn reduce_for_estimate(lines: &[Value]) -> Vec<Value> {
    reduce(lines, false)
}

fn reduce_for_recommend(lines: &[Value]) -> Vec<Value> {
    reduce(lines, true)
}

// --- the scenarios ----------------------------------------------------------------------------

const TOTAL: &str = r#"{"total": 1250.5, "currency": "IDR"}"#;
const LETTER: &str = "Dear Rina, order 123 shipped with DHL to Jakarta.";

struct Scenario {
    name: &'static str,
    original: Vec<Call<'static>>,
    /// Per candidate model: the calls it made when the run was replayed on it.
    candidates: Vec<(&'static str, Vec<Call<'static>>)>,
}

fn with_usage() -> Scenario {
    Scenario {
        name: "with usage",
        original: vec![
            Call::new(
                "extract",
                "mock-pro",
                vec![
                    reasoning("look for the total"),
                    text(TOTAL),
                    usage(900, 30),
                    finish(),
                ],
            ),
            Call::new(
                "write",
                "mock-pro",
                vec![text(LETTER), usage(1200, 80), finish()],
            ),
        ],
        candidates: vec![
            (
                "mock-lite",
                vec![
                    Call::new(
                        "extract",
                        "mock-lite",
                        vec![
                            text(r#"{"currency":"IDR","total":1250.50}"#),
                            usage(900, 30),
                        ],
                    ),
                    Call::new(
                        "write",
                        "mock-lite",
                        vec![text("Order is on its way."), usage(1200, 20)],
                    ),
                ],
            ),
            (
                "mock-standard",
                vec![
                    Call::new(
                        "extract",
                        "mock-standard",
                        vec![text(TOTAL), usage(900, 31)],
                    ),
                    Call::new(
                        "write",
                        "mock-standard",
                        vec![text(LETTER), usage(1200, 79)],
                    ),
                ],
            ),
        ],
    }
}

fn without_usage() -> Scenario {
    let mut no_limit = Call::new(
        "classify",
        "mock-standard",
        vec![text("shipping"), finish()],
    );
    no_limit.max_tokens = None;
    no_limit.prompt = "Golongkan pesan ini: «Paket saya di mana?» — tolong cepat 🙏";
    let mut with_tools = Call::new(
        "agent",
        "mock-pro",
        vec![
            tool_piece(
                0,
                Some("call_1"),
                Some("orders_search"),
                r#"{"order_id":"123"}"#,
            ),
            finish(),
        ],
    );
    with_tools.tools = true;
    with_tools.max_tokens = Some(900);
    let mut cand_limit = Call::new("classify", "mock-lite", vec![text("shipping")]);
    cand_limit.max_tokens = None;
    let mut cand_tools = Call::new(
        "agent",
        "mock-lite",
        vec![tool_piece(
            0,
            Some("c9"),
            Some("orders_search"),
            r#"{"order_id":"123"}"#,
        )],
    );
    cand_tools.tools = true;
    Scenario {
        name: "without usage (filler)",
        original: vec![no_limit, with_tools],
        candidates: vec![("mock-lite", vec![cand_limit, cand_tools])],
    }
}

fn several_usage_deltas() -> Scenario {
    // Running totals that grow, and a provider that sends the prompt figure first and the
    // completion figure last with a zero prompt (as Anthropic's stream does).
    let growing = vec![
        text("Order 123 "),
        usage(1500, 10),
        text("shipped."),
        usage(1500, 42),
        finish(),
    ];
    let split = vec![usage(2200, 1), text(LETTER), usage(0, 95), finish()];
    Scenario {
        name: "several usage deltas",
        original: vec![
            Call::new("summarize", "mock-pro", growing),
            Call::new("write", "mock-standard", split),
        ],
        candidates: vec![(
            "mock-lite",
            vec![
                Call::new(
                    "summarize",
                    "mock-lite",
                    vec![text("Order 123 shipped."), usage(1500, 5), usage(1500, 40)],
                ),
                Call::new(
                    "write",
                    "mock-lite",
                    vec![usage(2200, 1), text(LETTER), usage(0, 90)],
                ),
            ],
        )],
    }
}

fn loops() -> Scenario {
    // One node runs four times; two of its calls have no usage.
    let step = |i: u64, with_usage: bool| {
        let mut deltas = vec![text(if i % 2 == 0 {
            "continue"
        } else {
            "done: 3 items"
        })];
        if with_usage {
            deltas.push(usage(700 + i * 100, 12 + i));
        }
        Call::new("loop", "mock-standard", deltas)
    };
    let cand = |i: u64| {
        Call::new(
            "loop",
            "mock-lite",
            vec![
                text(if i % 2 == 0 {
                    "continue"
                } else {
                    "done: 3 items"
                }),
                usage(700 + i * 100, 12 + i),
            ],
        )
    };
    Scenario {
        name: "loops",
        original: vec![
            step(0, true),
            step(1, false),
            step(2, true),
            step(3, false),
            Call::new("write", "mock-pro", vec![text(LETTER), usage(1200, 80)]),
        ],
        candidates: vec![(
            "mock-lite",
            vec![
                cand(0),
                cand(1),
                cand(2),
                // The candidate's loop ran one step fewer: the node must stay `uncertain`.
                Call::new("write", "mock-lite", vec![text(LETTER), usage(1200, 75)]),
            ],
        )],
    }
}

fn tool_calls() -> Scenario {
    // Arguments come in pieces, two tools in one answer, a name in two pieces.
    let streamed = vec![
        text("Let me look."),
        tool_piece(0, Some("call_a"), Some("orders_"), r#"{"order"#),
        tool_piece(0, None, Some("search"), r#"_id":"#),
        tool_piece(1, Some("call_b"), Some("customers_get"), r#"{"name":"Ri"#),
        tool_piece(0, None, None, r#""123"}"#),
        tool_piece(1, None, None, r#"na"}"#),
        usage(1300, 60),
        finish(),
    ];
    let mut agent = Call::new("agent", "mock-pro", streamed);
    agent.tools = true;
    let mut lookup = Call::new(
        "lookup",
        "mock-pro",
        vec![
            tool_piece(0, Some("x"), Some("orders_search"), r#"{"order_id":"123"}"#),
            usage(800, 20),
        ],
    );
    lookup.tools = true;
    // The same tools with the same arguments: a switch.
    let mut same = Call::new(
        "agent",
        "mock-lite",
        vec![
            tool_piece(
                0,
                Some("q1"),
                Some("orders_search"),
                r#"{"order_id": "123"}"#,
            ),
            tool_piece(1, Some("q2"), Some("customers_get"), r#"{"name":"Rina"}"#),
            text("Let me look."),
            usage(1300, 55),
        ],
    );
    same.tools = true;
    // Another argument: a keep.
    let mut other = Call::new(
        "lookup",
        "mock-lite",
        vec![
            tool_piece(
                0,
                Some("q3"),
                Some("orders_search"),
                r#"{"order_id":"124"}"#,
            ),
            usage(800, 20),
        ],
    );
    other.tools = true;
    Scenario {
        name: "tool calls",
        original: vec![agent, lookup],
        candidates: vec![("mock-lite", vec![same, other])],
    }
}

fn scenarios() -> Vec<Scenario> {
    vec![
        with_usage(),
        without_usage(),
        several_usage_deltas(),
        loops(),
        tool_calls(),
    ]
}

// --- calling the router -----------------------------------------------------------------------

fn call(path: &str, body: &Value) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(path)
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {TOKEN}"))
        .body(Body::from(body.to_string()))
        .expect("request")
}

async fn ask(rig: &RoutedRig, path: &str, body: &Value) -> Value {
    let res = send(&rig.router, call(path, body)).await;
    assert_eq!(res.status, 200, "{path}: {}", res.body);
    res.json()
}

fn rig() -> RoutedRig {
    routed(TestMeter::new(), &routing_json(1), None)
}

/// The estimate without the row labels: the full form has node names, the reduced one has none.
fn without_labels(mut v: Value) -> Value {
    for c in v["calls"].as_array_mut().expect("calls") {
        c.as_object_mut().expect("call").remove("node");
    }
    v
}

// --- 1. the same answer from the full and the reduced form ------------------------------------

#[tokio::test]
async fn estimate_gives_the_same_amounts_for_the_full_and_the_reduced_recording() {
    let rig = rig();
    for s in scenarios() {
        let full_lines = full(&s.original);
        let small_lines = reduce_for_estimate(&full_lines);
        for model in [None, Some("mock-lite")] {
            let body = |rec: &[Value]| {
                let mut b = json!({ "recording": text_of(rec) });
                if let Some(m) = model {
                    b["model"] = json!(m);
                }
                b
            };
            let big = ask(&rig, "/v1/estimate", &body(&full_lines)).await;
            let small = ask(&rig, "/v1/estimate", &body(&small_lines)).await;
            assert_eq!(
                without_labels(big.clone()),
                without_labels(small.clone()),
                "{} (as {model:?})",
                s.name
            );
            // Desktop names the rows itself: the router answers call-<n> in the order sent.
            let labels: Vec<String> = small["calls"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| c["node"].as_str().unwrap().to_owned())
                .collect();
            let want: Vec<String> = (1..=s.original.len())
                .map(|i| format!("call-{i}"))
                .collect();
            assert_eq!(labels, want, "{}", s.name);
            assert!(
                big["total"]["expected"]["idr"].as_u64().unwrap() > 0,
                "{}",
                s.name
            );
        }
    }
}

#[tokio::test]
async fn plan_gives_the_same_plan_for_the_full_and_the_reduced_recording() {
    let rig = rig();
    for s in scenarios() {
        let full_lines = full(&s.original);
        let small_lines = reduce_for_estimate(&full_lines);
        for extra in [
            json!({}),
            json!({"max_test_cost_idr": 1_000_000, "max_candidates": 5}),
            json!({"max_test_cost_idr": 1, "models": ["mock-lite", "mock-lite-2"]}),
        ] {
            let body = |rec: &[Value]| {
                let mut b = extra.clone();
                b["recording"] = json!(text_of(rec));
                b
            };
            let big = ask(&rig, "/v1/savings/plan", &body(&full_lines)).await;
            let small = ask(&rig, "/v1/savings/plan", &body(&small_lines)).await;
            assert_eq!(big, small, "{} {extra}", s.name);
            assert_eq!(big["model_calls"], s.original.len(), "{}", s.name);
        }
    }
}

#[tokio::test]
async fn recommend_gives_the_same_advice_for_the_full_and_the_reduced_recordings() {
    let rig = rig();
    let mut actions = Vec::new();
    for s in scenarios() {
        let original = full(&s.original);
        let candidates: Vec<(&str, Vec<Value>)> = s
            .candidates
            .iter()
            .map(|(m, replayed)| (*m, full_candidate(&s.original, replayed)))
            .collect();
        let body = |shrink: bool, judge: bool| {
            let rec = |lines: &[Value]| {
                if shrink {
                    text_of(&reduce_for_recommend(lines))
                } else {
                    text_of(lines)
                }
            };
            let mut b = json!({
                "original": rec(&original),
                "candidates": candidates.iter()
                    .map(|(m, l)| json!({"model": m, "recording": rec(l)}))
                    .collect::<Vec<_>>(),
            });
            if judge {
                b["judge"] = json!({"max_cost_idr": 100_000});
            }
            b
        };
        for judge in [false, true] {
            let big = ask(&rig, "/v1/savings/recommend", &body(false, judge)).await;
            let small = ask(&rig, "/v1/savings/recommend", &body(true, judge)).await;
            assert_eq!(big, small, "{} (judge {judge})", s.name);
            for n in big["nodes"].as_array().unwrap() {
                actions.push(format!("{}:{}:{}", s.name, n["node"], n["action"]));
            }
        }
    }
    // The scenarios reach both answers, so equal advice is not equal by accident.
    let joined = actions.join(" ");
    assert!(joined.contains("\"switch\""), "{joined}");
    assert!(joined.contains("\"keep\""), "{joined}");
}

// --- the tests above would notice a wrong reduction -------------------------------------------

#[tokio::test]
async fn the_last_usage_figure_instead_of_the_largest_changes_the_estimate() {
    let rig = rig();
    let full_lines = full(&several_usage_deltas().original);
    let mut wrong = reduce_for_estimate(&full_lines);
    // `write` sends its prompt figure first and a zero prompt last.
    wrong[2]["output"]["deltas"] =
        json!([{"usage": {"prompt_tokens": 0, "completion_tokens": 95}}]);
    let right = ask(
        &rig,
        "/v1/estimate",
        &json!({"recording": text_of(&reduce_for_estimate(&full_lines))}),
    )
    .await;
    let bad = ask(&rig, "/v1/estimate", &json!({"recording": text_of(&wrong)})).await;
    assert_ne!(right["total"], bad["total"]);
}

#[tokio::test]
async fn leaving_out_the_tool_calls_changes_the_advice() {
    let rig = rig();
    let s = tool_calls();
    let strip = |lines: Vec<Value>| -> Vec<Value> {
        lines
            .into_iter()
            .map(|mut l| {
                if let Some(d) = l
                    .pointer_mut("/output/deltas")
                    .and_then(Value::as_array_mut)
                {
                    d.retain(|x| x.get("tool_call").is_none());
                }
                l
            })
            .collect()
    };
    let original = reduce_for_recommend(&full(&s.original));
    let (model, replayed) = &s.candidates[0];
    let cand = reduce_for_recommend(&full_candidate(&s.original, replayed));
    let body = |o: &[Value], c: &[Value]| json!({"original": text_of(o), "candidates": [{"model": model, "recording": text_of(c)}]});
    let right = ask(&rig, "/v1/savings/recommend", &body(&original, &cand)).await;
    let bad = ask(
        &rig,
        "/v1/savings/recommend",
        &body(&strip(original.clone()), &strip(cand.clone())),
    )
    .await;
    assert_ne!(right["nodes"], bad["nodes"]);
}

#[test]
fn the_reduced_recording_holds_no_prompt_and_for_estimate_no_answer() {
    for s in scenarios() {
        let full_lines = full(&s.original);
        let small = text_of(&reduce_for_estimate(&full_lines));
        for gone in [
            "Rina",
            "Jakarta",
            "order_id",
            "orders_search",
            "shipped",
            "1250",
        ] {
            assert!(!small.contains(gone), "{}: {gone} in {small}", s.name);
        }
        let for_advice = text_of(&reduce_for_recommend(&full_lines));
        for gone in [
            "Ringkas",
            "Kamu asisten",
            "example.test",
            "temperature",
            "cost_micros",
        ] {
            assert!(!for_advice.contains(gone), "{}: {gone}", s.name);
        }
    }
}

#[tokio::test]
async fn without_a_node_name_only_the_row_label_differs() {
    // A model call with no `node` is labelled `call-<seq>`. The full recording carries `seq`
    // (counting tool and node lines too), the reduced one does not, so the router numbers its
    // lines. The advice is the same; only the label (and the summary that names it) differs, so
    // Desktop must not match the answer to its steps by that label. Without node names the
    // candidate calls are labelled by their own `seq` and never pair with the original, in both
    // forms: every such node is `keep`, `uncertain`.
    let rig = rig();
    let mut s = with_usage();
    s.original.iter_mut().for_each(|c| c.node = None);
    for (_, replayed) in s.candidates.iter_mut() {
        replayed.iter_mut().for_each(|c| c.node = None);
    }
    let original = full(&s.original);
    let candidates: Vec<(&str, Vec<Value>)> = s
        .candidates
        .iter()
        .map(|(m, replayed)| (*m, full_candidate(&s.original, replayed)))
        .collect();
    let body = |shrink: bool| {
        let rec = |lines: &[Value]| {
            if shrink {
                text_of(&reduce_for_recommend(lines))
            } else {
                text_of(lines)
            }
        };
        json!({
            "original": rec(&original),
            "candidates": candidates.iter()
                .map(|(m, l)| json!({"model": m, "recording": rec(l)}))
                .collect::<Vec<_>>(),
        })
    };
    let unlabelled = |mut v: Value| {
        let labels: Vec<String> = v["nodes"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .map(|n| {
                let label = n["node"].as_str().unwrap().to_owned();
                n.as_object_mut().unwrap().remove("node");
                // The summary names the node too.
                let summary = n["summary"].as_str().unwrap().replace(&label, "<node>");
                n["summary"] = json!(summary);
                label
            })
            .collect();
        (v, labels)
    };
    let (big, big_labels) = unlabelled(ask(&rig, "/v1/savings/recommend", &body(false)).await);
    let (small, small_labels) = unlabelled(ask(&rig, "/v1/savings/recommend", &body(true)).await);
    assert_eq!(big, small);
    assert_eq!(big_labels, ["call-4", "call-5"]);
    assert_eq!(small_labels, ["call-1", "call-2"]);
}
