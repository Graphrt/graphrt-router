#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
//! `/v1/estimate`, `/v1/savings/plan` and `/v1/savings/recommend` over the HTTP surface. They are
//! read only: no hold is made and no model is called, which the tests check on the meter.

mod common;

use axum::body::Body;
use axum::http::Request;
use common::jev_fake::{FakeJev, JevMode};
use common::*;
use serde_json::{Value, json};

fn call(path: &str, body: &Value, token: Option<&str>) -> Request<Body> {
    let mut req = Request::builder()
        .method("POST")
        .uri(path)
        .header("content-type", "application/json");
    if let Some(t) = token {
        req = req.header("authorization", format!("Bearer {t}"));
    }
    req.body(Body::from(body.to_string())).expect("request")
}

fn model_line(seq: u64, node: &str, model: &str, answer: &str, usage: (u64, u64)) -> String {
    json!({
        "seq": seq, "kind": "model", "node": node, "target": "mock",
        "input": {"model": model, "max_tokens": 300,
                  "messages": [{"role": "user", "content": [{"type": "text", "text": "prompt"}]}]},
        "output": {"deltas": [
            {"text": answer},
            {"usage": {"prompt_tokens": usage.0, "completion_tokens": usage.1, "total_tokens": usage.0 + usage.1}},
            {"finish": "stop"}
        ]}
    })
    .to_string()
}

fn recording(lines: &[String]) -> String {
    std::iter::once(r#"{"graphrt_recording":1,"created_by":"graphrt 0.12.1"}"#.to_owned())
        .chain(lines.iter().cloned())
        .collect::<Vec<_>>()
        .join("\n")
}

const TOTAL: &str = r#"{"total": 1250.5, "currency": "IDR"}"#;

fn original() -> String {
    recording(&[
        model_line(1, "extract", "mock-pro", TOTAL, (900, 30)),
        model_line(
            2,
            "write",
            "mock-pro",
            "Dear Rina, order 123 shipped with DHL to Jakarta.",
            (1200, 80),
        ),
    ])
}

#[tokio::test]
async fn estimate_from_declared_calls_is_in_rupiah_and_dollars_with_a_range() {
    let meter = TestMeter::new();
    let rig = routed(meter.clone(), &routing_json(1), None);
    let body = json!({"calls": [
        {"node": "summarize", "model": "mock-standard", "prompt_chars": 4000, "max_output_tokens": 500, "count": 2},
    ]});
    let res = send(&rig.router, call("/v1/estimate", &body, Some(TOKEN))).await;
    assert_eq!(res.status, 200, "{}", res.body);
    let v = res.json();
    assert_eq!(v["basis"], "declared");
    // Billing's rate of 2026-12-07 with its 5% buffer: 18407.152006 x 1.05.
    assert_eq!(v["idr_per_usd_micro"], 19_327_509_607_u64);
    let total = &v["total"];
    let (low, exp, high) = (
        total["low"]["idr"].as_u64().unwrap(),
        total["expected"]["idr"].as_u64().unwrap(),
        total["high"]["idr"].as_u64().unwrap(),
    );
    assert!(0 < low && low < exp && exp < high, "{total}");
    assert!(total["high"]["usd_micro"].as_u64().unwrap() > 0);
    assert_eq!(v["calls"][0]["count"], 2);
    assert_eq!(v["calls"][0]["source"], "prompt_size");
    // Nothing was held or charged.
    assert!(meter.events().is_empty());
}

#[tokio::test]
async fn estimate_from_a_recording_can_be_priced_as_another_model() {
    let rig = routed(TestMeter::new(), &routing_json(1), None);
    let real = send(
        &rig.router,
        call(
            "/v1/estimate",
            &json!({"recording": original()}),
            Some(TOKEN),
        ),
    )
    .await;
    assert_eq!(real.status, 200, "{}", real.body);
    assert_eq!(real.json()["basis"], "recording");
    assert_eq!(real.json()["calls"][1]["source"], "recorded_usage");
    let cheap = send(
        &rig.router,
        call(
            "/v1/estimate",
            &json!({"recording": original(), "model": "mock-lite"}),
            Some(TOKEN),
        ),
    )
    .await;
    let (a, b) = (
        real.json()["total"]["expected"]["idr"].as_u64().unwrap(),
        cheap.json()["total"]["expected"]["idr"].as_u64().unwrap(),
    );
    assert!(b * 10 < a, "{b} vs {a}");
}

#[tokio::test]
async fn estimate_errors_are_clear_and_never_echo_the_recording() {
    let rig = routed(TestMeter::new(), &routing_json(1), None);
    let unknown = send(
        &rig.router,
        call(
            "/v1/estimate",
            &json!({"calls": [{"model": "nope", "input_tokens": 1}]}),
            Some(TOKEN),
        ),
    )
    .await;
    assert_eq!(unknown.status, 422);
    assert_eq!(unknown.json()["error"]["code"], "model_not_priced");
    let broken = send(
        &rig.router,
        call(
            "/v1/estimate",
            &json!({"recording": "{\"graphrt_recording\":1}\nsecret prompt text"}),
            Some(TOKEN),
        ),
    )
    .await;
    assert_eq!(broken.status, 400);
    assert_eq!(broken.json()["error"]["code"], "invalid_recording");
    assert!(!broken.body.contains("secret prompt"));
    let neither = send(&rig.router, call("/v1/estimate", &json!({}), Some(TOKEN))).await;
    assert_eq!(neither.status, 400);
    assert_eq!(neither.json()["error"]["code"], "invalid_estimate_request");
}

#[tokio::test]
async fn the_calls_need_a_token() {
    let rig = routed(TestMeter::new(), &routing_json(1), None);
    for path in ["/v1/estimate", "/v1/savings/plan", "/v1/savings/recommend"] {
        let res = send(&rig.router, call(path, &json!({}), None)).await;
        assert_eq!(res.status, 401, "{path}");
    }
}

#[tokio::test]
async fn without_routing_there_is_no_price_table() {
    let (router, _mock) = mock_router(TestMeter::new());
    let res = send(
        &router,
        call(
            "/v1/estimate",
            &json!({"calls": [{"model": "mock-small", "input_tokens": 1}]}),
            Some(TOKEN),
        ),
    )
    .await;
    assert_eq!(res.status, 503);
    assert_eq!(res.json()["error"]["code"], "pricing_unavailable");
}

#[tokio::test]
async fn a_recording_over_the_chat_body_limit_is_accepted() {
    let rig = routed(TestMeter::new(), &routing_json(1), None);
    // The default body limit is 2 MiB; a recording is allowed to be bigger.
    let filler = "x".repeat(3 * 1024 * 1024);
    let big = recording(&[model_line(1, "n", "mock-pro", &filler, (1000, 1000))]);
    let res = send(
        &rig.router,
        call("/v1/estimate", &json!({"recording": big}), Some(TOKEN)),
    )
    .await;
    assert_eq!(res.status, 200, "{}", &res.body[..res.body.len().min(300)]);
}

#[tokio::test]
async fn plan_then_recommend_gives_a_switch_with_the_routing_rule() {
    let meter = TestMeter::new();
    let rig = routed(meter.clone(), &routing_json(1), None);

    // 1. What is worth trying, and what the test costs, before anything runs.
    let planned = send(
        &rig.router,
        call(
            "/v1/savings/plan",
            &json!({"recording": original(), "max_test_cost_idr": 10_000}),
            Some(TOKEN),
        ),
    )
    .await;
    assert_eq!(planned.status, 200, "{}", planned.body);
    let plan = planned.json();
    assert_eq!(plan["model_calls"], 2);
    assert_eq!(plan["budget_idr"], 10_000);
    let selected: Vec<&str> = plan["selected"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(selected.contains(&"mock-lite"), "{plan}");
    assert!(plan["test_cost"]["high"]["idr"].as_u64().unwrap() <= 10_000);

    // 2. The runtime replayed the recording on mock-lite (here: written by hand).
    let mut lines = vec![
        model_line(1, "extract", "mock-pro", TOTAL, (900, 30)),
        model_line(
            2,
            "write",
            "mock-pro",
            "Dear Rina, order 123 shipped with DHL to Jakarta.",
            (1200, 80),
        ),
    ];
    lines.push(model_line(
        3,
        "extract",
        "mock-lite",
        r#"{"currency":"IDR","total":1250.50}"#,
        (900, 30),
    ));
    lines.push(model_line(
        4,
        "write",
        "mock-lite",
        "Order is on its way.",
        (1200, 20),
    ));
    let advice = send(
        &rig.router,
        call(
            "/v1/savings/recommend",
            &json!({"original": original(), "candidates": [{"model": "mock-lite", "recording": recording(&lines)}]}),
            Some(TOKEN),
        ),
    )
    .await;
    assert_eq!(advice.status, 200, "{}", advice.body);
    let v = advice.json();
    let node = |name: &str| {
        v["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|n| n["node"] == name)
            .cloned()
            .unwrap()
    };
    let extract = node("extract");
    assert_eq!(extract["action"], "switch");
    assert!(extract["saving_per_run"]["idr"].as_u64().unwrap() > 0);
    assert_eq!(extract["apply"]["node_model"], "mock-lite");
    assert_eq!(extract["apply"]["routing_rule"]["tier"], "lite");
    assert_eq!(
        extract["apply"]["routing_rule"]["config_patch"],
        json!({
            "version": 2,
            "rules": {"hints": {"extract": "lite"}},
            "jev": {"hint_bias": {"extract": {"lite": 0.25}}},
        })
    );
    // The reply lost the name, the city and the id: keep the original model.
    let write = node("write");
    assert_eq!(write["action"], "keep");
    assert_eq!(write["results"][0]["verdict"], "different");
    assert_eq!(v["saving_per_run"], extract["saving_per_run"]);

    // Nothing of this touched a wallet.
    assert!(meter.events().is_empty());
}

#[tokio::test]
async fn the_patch_the_advice_gives_is_a_valid_routing_change() {
    // Applying it means publishing the config with the hint added and a higher version.
    let rig = routed(TestMeter::new(), &routing_json(1), None);
    let mut cfg = routing_json(2);
    cfg["rules"]["hints"]["write"] = json!("lite");
    cfg["jev"] = json!({"hint_bias": {"write": {"lite": 0.25}}});
    std::fs::write(&rig.path, cfg.to_string()).expect("write config");
    assert!(matches!(
        rig.store.reload(),
        graphrt_router::routing::config::Reload::Applied { .. }
    ));
    let res = send(
        &rig.router,
        post(
            &auto_request(json!({})),
            &[("x-graphrt-user", "alice"), ("x-graphrt-task", "write")],
        ),
    )
    .await;
    assert_eq!(
        res.headers
            .get("x-graphrt-tier")
            .and_then(|v| v.to_str().ok()),
        Some("lite")
    );
}

#[tokio::test]
async fn the_bias_the_advice_gives_leans_jevs_weights_and_jev_still_decides() {
    let jev = FakeJev::start(JevMode::Answer {
        weights: [0.35, 0.5, 0.15],
        confidence: 0.9,
    })
    .await;
    let mut cfg = routing_json(1);
    cfg["jev"] = json!({"hint_bias": {"extract": {"lite": 0.25}}});
    let rig = routed(
        TestMeter::new(),
        &cfg,
        Some(jev_scorer(&jev.url, 2_000, 2_000)),
    );
    let ask = |task: &'static str| {
        post(
            &auto_request(json!({})),
            &[("x-graphrt-user", "alice"), ("x-graphrt-task", task)],
        )
    };
    // Jev alone leans standard; with the nudge for `extract` it is lite. Another task is as before.
    let nudged = send(&rig.router, ask("extract")).await;
    assert_eq!(nudged.headers["x-graphrt-tier"], "lite", "{}", nudged.body);
    let plain = send(&rig.router, ask("code")).await;
    assert_eq!(plain.headers["x-graphrt-tier"], "standard");
    // A clear Jev answer is not overruled by the nudge.
    jev.set(JevMode::Answer {
        weights: [0.0, 0.2, 0.8],
        confidence: 0.9,
    });
    let clear = send(&rig.router, ask("extract")).await;
    assert_eq!(clear.headers["x-graphrt-tier"], "pro");
}

#[tokio::test]
async fn a_doubtful_answer_gets_a_judge_plan_then_a_verdict_settles_it() {
    let rig = routed(TestMeter::new(), &routing_json(1), None);
    let original = recording(&[model_line(
        1,
        "write",
        "mock-pro",
        "Dear Rina, your order 123 has shipped with DHL and will reach Jakarta soon.",
        (1200, 80),
    )]);
    let mut lines = vec![model_line(
        1,
        "write",
        "mock-pro",
        "Dear Rina, your order 123 has shipped with DHL and will reach Jakarta soon.",
        (1200, 80),
    )];
    lines.push(model_line(
        2,
        "write",
        "mock-lite",
        "Dear Rina, order 123 shipped by courier DHL; arrives soon in town.",
        (1200, 40),
    ));
    let candidates = json!([{"model": "mock-lite", "recording": recording(&lines)}]);

    // Without `judge`: a keep, and nothing about judging.
    let plain = send(
        &rig.router,
        call(
            "/v1/savings/recommend",
            &json!({"original": original, "candidates": candidates}),
            Some(TOKEN),
        ),
    )
    .await;
    assert_eq!(plain.status, 200, "{}", plain.body);
    assert!(plain.json().get("judge").is_none());
    assert_eq!(plain.json()["nodes"][0]["action"], "keep");
    assert_eq!(
        plain.json()["nodes"][0]["results"][0]["verdict"],
        "uncertain"
    );

    // With `judge`: the prompt and its cost, before anything is called.
    let asked = send(
        &rig.router,
        call(
            "/v1/savings/recommend",
            &json!({"original": original, "candidates": candidates, "judge": {"max_cost_idr": 1000}}),
            Some(TOKEN),
        ),
    )
    .await;
    let plan = asked.json()["judge"].clone();
    assert_eq!(plan["model"], "mock-lite");
    assert_eq!(plan["pairs"].as_array().unwrap().len(), 1);
    assert!(plan["cost"]["high"]["idr"].as_u64().unwrap() <= 1000);
    assert!(
        plan["pairs"][0]["prompt"]
            .as_str()
            .unwrap()
            .contains("<answer_b>")
    );
    let id = plan["pairs"][0]["id"].as_str().unwrap().to_owned();

    // The verdict from the judge turns it into a switch, marked as judged.
    let settled = send(
        &rig.router,
        call(
            "/v1/savings/recommend",
            &json!({"original": original, "candidates": candidates, "judge": {"max_cost_idr": 1000},
                    "judgements": [{"id": id, "same": true, "reason": "same facts"}]}),
            Some(TOKEN),
        ),
    )
    .await;
    let node = &settled.json()["nodes"][0];
    assert_eq!(node["action"], "switch", "{}", settled.body);
    assert_eq!(node["results"][0]["judged"], true);
    assert!(settled.json().get("judge").is_none());

    // An unknown judge model is refused.
    let bad = send(
        &rig.router,
        call(
            "/v1/savings/recommend",
            &json!({"original": original, "candidates": candidates, "judge": {"model": "nope"}}),
            Some(TOKEN),
        ),
    )
    .await;
    assert_eq!(bad.status, 400);
}
