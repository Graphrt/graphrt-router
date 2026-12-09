#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
//! The OpenAI compatible vendors (DeepSeek, Qwen, Moonshot, Zhipu, MiniMax) against a fake of
//! their APIs. No real call is made: what is checked is the address, the key, the body each
//! vendor is sent, how its usage and its errors are read, and that these models are served with
//! a caller's own key (header or stored) while the router has none.

mod common;

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::Request;
use common::billing_fake::{FakeBilling, SERVICE_TOKEN};
use common::http_fake::*;
use common::*;
use graphrt_router::app::{AppState, app};
use graphrt_router::auth::{AccountVerifier, AuthError, Identity};
use graphrt_router::meter::{BillingMeter, BillingSettings, NoopMeter};
use graphrt_router::provider::compat::{VENDORS, vendor};
use graphrt_router::provider::mock::{MockProvider, Script};
use graphrt_router::provider::openai::OpenAiProvider;
use graphrt_router::provider::{FinishReason, Registry, Usage};
use graphrt_router::routing::{Planner, RoutingStore};
use serde_json::{Value, json};

fn provider(id: &str, url: &str, key: Option<&str>) -> Arc<OpenAiProvider> {
    let v = vendor(id).unwrap();
    Arc::new(
        OpenAiProvider::compatible(v, Some(format!("{url}/base")), key.map(str::to_owned)).unwrap(),
    )
}

fn router_for(id: &str, url: &str, key: Option<&str>) -> Router {
    router_with(
        Registry::new().with(provider(id, url, key)),
        Arc::new(NoopMeter),
        &config(&[]),
    )
}

fn ask(model: &str, extra: Value) -> Value {
    let mut b = json!({"model": model, "messages": [{"role": "user", "content": "hello"}]});
    for (k, v) in extra.as_object().unwrap() {
        b[k] = v.clone();
    }
    b
}

fn completion(model: &str, usage: Value) -> Value {
    json!({
        "id": "cmpl-1", "model": model,
        "choices": [{"index": 0, "finish_reason": "stop",
            "message": {"role": "assistant", "content": "Halo", "reasoning_content": "thinking"}}],
        "usage": usage
    })
}

const MODELS: [(&str, &str); 5] = [
    ("deepseek", "deepseek-flash"),
    ("qwen", "qwen4-max"),
    ("moonshot", "kimi-k3.1-pro"),
    ("zhipu", "glm-5.4"),
    ("minimax", "MiniMax-M4"),
];

#[tokio::test]
async fn every_vendor_is_called_at_its_own_path_with_the_key_and_the_model() {
    for (id, model) in MODELS {
        let usage = json!({"prompt_tokens": 9, "completion_tokens": 4});
        let (url, fake) = start(Answer::Json(completion(model, usage))).await;
        let router = router_for(id, &url, Some("sk-router"));
        let r = send(
            &router,
            post(
                &ask(model, json!({"max_tokens": 33, "temperature": 0.2})),
                &[],
            ),
        )
        .await;
        assert_eq!(r.status, 200, "{id}: {}", r.body);
        let v = r.json();
        assert_eq!(v["choices"][0]["message"]["content"], "Halo", "{id}");
        assert!(
            !r.body.contains("thinking"),
            "{id}: reasoning text is not passed on"
        );
        let (uri, headers, sent) = fake.last();
        assert_eq!(uri, "/base/chat/completions", "{id}");
        assert_eq!(headers["authorization"], "Bearer sk-router", "{id}");
        assert_eq!(sent["model"], model, "{id}");
        let limit = match id {
            "moonshot" | "minimax" => "max_completion_tokens",
            _ => "max_tokens",
        };
        assert_eq!(sent[limit], 33, "{id}");
        assert_eq!(
            sent.get("temperature").is_some(),
            !matches!(id, "moonshot" | "minimax"),
            "{id}"
        );
    }
}

#[tokio::test]
async fn the_default_address_of_each_vendor_is_its_international_one() {
    let hosts: Vec<&str> = VENDORS.iter().map(|v| v.base_url).collect();
    assert_eq!(
        hosts,
        [
            "https://api.deepseek.com",
            "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
            "https://api.moonshot.ai/v1",
            "https://api.z.ai/api/paas/v4",
            "https://api.minimax.io/v1",
        ]
    );
}

async fn billed(id: &str, model: &str, usage: Value) -> Usage {
    let (url, _fake) = start(Answer::Json(completion(model, usage))).await;
    let meter = TestMeter::new();
    let router = router_with(
        Registry::new().with(provider(id, &url, Some("k"))),
        meter.clone(),
        &config(&[]),
    );
    let r = send(
        &router,
        post(&ask(model, json!({})), &[("x-graphrt-user", "alice")]),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let commits = meter.commits.lock().unwrap();
    commits[0].usage
}

#[tokio::test]
async fn cache_and_reasoning_tokens_are_billed_once_whatever_the_vendor_calls_them() {
    // DeepSeek: its own cache names next to the OpenAI ones.
    let d = billed(
        "deepseek",
        "deepseek-flash",
        json!({
            "prompt_tokens": 1000, "completion_tokens": 300,
            "prompt_tokens_details": {"cached_tokens": 400},
            "prompt_cache_hit_tokens": 400, "prompt_cache_miss_tokens": 600,
            "completion_tokens_details": {"reasoning_tokens": 120}
        }),
    )
    .await;
    assert_eq!(
        d,
        Usage {
            input: 600,
            output: 180,
            cache_read: 400,
            cache_write: 0,
            reasoning: 120
        }
    );
    // A server that only sends DeepSeek's own name.
    let d = billed(
        "deepseek",
        "deepseek-flash",
        json!({"prompt_tokens": 1000, "completion_tokens": 10, "prompt_cache_hit_tokens": 250}),
    )
    .await;
    assert_eq!((d.input, d.cache_read), (750, 250));

    // Kimi: cache reads and cache writes are both inside prompt_tokens.
    let k = billed(
        "moonshot",
        "kimi-k3.1-pro",
        json!({
            "prompt_tokens": 373, "completion_tokens": 93,
            "completion_tokens_details": {"reasoning_tokens": 71},
            "prompt_tokens_details": {"cached_tokens": 100, "cache_write_tokens": 200}
        }),
    )
    .await;
    assert_eq!(
        k,
        Usage {
            input: 73,
            output: 22,
            cache_read: 100,
            cache_write: 200,
            reasoning: 71
        }
    );
    assert_eq!(k.input + k.cache_read + k.cache_write, 373);

    // Model Studio: an explicit cache says what it wrote under another name.
    let q = billed(
        "qwen",
        "qwen4-max",
        json!({
            "prompt_tokens": 2000, "completion_tokens": 50,
            "prompt_tokens_details": {"cached_tokens": 0, "cache_creation_input_tokens": 1500}
        }),
    )
    .await;
    assert_eq!((q.input, q.cache_read, q.cache_write), (500, 0, 1500));

    // Z.ai and MiniMax: the OpenAI shape.
    let z = billed(
        "zhipu",
        "glm-5.4",
        json!({"prompt_tokens": 172, "completion_tokens": 312,
            "prompt_tokens_details": {"cached_tokens": 159}}),
    )
    .await;
    assert_eq!((z.input, z.cache_read, z.output), (13, 159, 312));
}

#[tokio::test]
async fn a_stream_with_reasoning_delivers_only_the_answer_and_its_usage() {
    let chunks = sse_lines(&[
        json!({"choices": [{"index": 0, "delta": {"role": "assistant", "reasoning_content": "let me"}}]}),
        json!({"choices": [{"index": 0, "delta": {"reasoning_content": " think"}}]}),
        json!({"choices": [{"index": 0, "delta": {"content": "Ha"}}]}),
        json!({"choices": [{"index": 0, "delta": {"content": "lo"}, "finish_reason": "stop"}]}),
        json!({"choices": [], "usage": {"prompt_tokens": 90, "completion_tokens": 30,
            "completion_tokens_details": {"reasoning_tokens": 20},
            "prompt_tokens_details": {"cached_tokens": 40, "cache_write_tokens": 10}}}),
    ]) + "data: [DONE]\n\n";
    let (url, fake) = start(Answer::Sse(chunks, 37)).await;
    let meter = TestMeter::new();
    let router = router_with(
        Registry::new().with(provider("moonshot", &url, Some("k"))),
        meter.clone(),
        &config(&[]),
    );
    let req = ask(
        "kimi-k3.1-pro",
        json!({"stream": true, "stream_options": {"include_usage": true}}),
    );
    let r = send(&router, post(&req, &[("x-graphrt-user", "alice")])).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let text: String = sse_data(&r.body)
        .iter()
        .filter_map(|d| serde_json::from_str::<Value>(d).ok())
        .filter_map(|v| {
            v["choices"][0]["delta"]["content"]
                .as_str()
                .map(str::to_owned)
        })
        .collect();
    assert_eq!(text, "Halo");
    assert!(!r.body.contains("think"), "{}", r.body);
    let sent = fake.last().2;
    assert_eq!(sent["stream"], true);
    assert_eq!(sent["stream_options"], json!({"include_usage": true}));
    meter.wait_for(2).await;
    let commits = meter.commits.lock().unwrap();
    assert_eq!(
        commits[0].usage,
        Usage {
            input: 40,
            output: 10,
            cache_read: 40,
            cache_write: 10,
            reasoning: 20
        }
    );
}

#[tokio::test]
async fn tool_calls_come_back_and_deepseek_is_asked_not_to_think_with_tools() {
    let (url, fake) = start(Answer::Json(json!({
        "id": "c", "model": "deepseek-v4-pro",
        "choices": [{"index": 0, "finish_reason": "tool_calls", "message": {
            "role": "assistant", "content": "",
            "tool_calls": [{"id": "call_1", "type": "function",
                "function": {"name": "lookup", "arguments": "{\"q\":\"x\"}"}}]}}],
        "usage": {"prompt_tokens": 5, "completion_tokens": 2}
    })))
    .await;
    let router = router_for("deepseek", &url, Some("k"));
    let req = ask(
        "deepseek-v4-pro",
        json!({
            "tools": [{"type": "function", "function": {"name": "lookup",
                "parameters": {"type": "object", "properties": {"q": {"type": "string"}}}}}],
            "tool_choice": "required", "reasoning_effort": "high"
        }),
    );
    let r = send(&router, post(&req, &[])).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let v = r.json();
    assert_eq!(v["choices"][0]["finish_reason"], "tool_calls");
    assert_eq!(
        v["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
        "lookup"
    );
    let sent = fake.last().2;
    assert_eq!(sent["thinking"], json!({"type": "disabled"}));
    assert_eq!(sent["tool_choice"], "required");
    assert_eq!(sent["tools"][0]["function"]["name"], "lookup");
}

#[tokio::test]
async fn a_picture_goes_to_a_model_that_reads_them_and_is_refused_for_one_that_does_not() {
    let usage = json!({"prompt_tokens": 9, "completion_tokens": 4});
    let (url, fake) = start(Answer::Json(completion("deepseek-flash", usage))).await;
    let router = router_for("deepseek", &url, Some("k"));
    let picture = |model: &str| {
        json!({"model": model, "messages": [{"role": "user", "content": [
            {"type": "text", "text": "what is this"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBORw0KGgo=", "detail": "auto"}}
        ]}]})
    };
    let r = send(&router, post(&picture("deepseek-flash"), &[])).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let part = &fake.last().2["messages"][0]["content"][1];
    assert_eq!(part["type"], "image_url");
    assert!(part["image_url"].get("detail").is_none(), "{part}");
    let r = send(&router, post(&picture("deepseek-v4-pro"), &[])).await;
    assert_eq!(r.status, 400, "{}", r.body);
    assert_eq!(r.json()["error"]["code"], "model_no_vision");
    assert_eq!(fake.count(), 1, "the text only model was never called");
}

/// What each vendor answers when the account of the key has no credit left.
fn out_of_credit(id: &str) -> Answer {
    match id {
        "deepseek" => Answer::Status(
            402,
            json!({"error": {"message": "Insufficient Balance", "type": "unknown_error"}}),
            None,
        ),
        "qwen" => Answer::Status(
            400,
            json!({"error": {"code": "Arrearage", "type": "Arrearage",
                "message": "Access denied, please make sure your account is in good standing."}}),
            None,
        ),
        "moonshot" => Answer::Status(
            429,
            json!({"error": {"type": "exceeded_current_quota_error",
                "message": "Account balance is insufficient or the account has been disabled"}}),
            None,
        ),
        "zhipu" => Answer::Status(
            429,
            json!({"error": {"code": "1113",
                "message": "Insufficient balance or no resource package. Please recharge."}}),
            None,
        ),
        _ => Answer::Json(
            json!({"base_resp": {"status_code": 1008, "status_msg": "insufficient balance"}}),
        ),
    }
}

#[tokio::test]
async fn an_own_key_out_of_credit_is_told_to_its_owner_for_every_vendor() {
    for (id, model) in MODELS {
        let (url, fake) = start(out_of_credit(id)).await;
        let router = router_for(id, &url, None);
        let r = send(
            &router,
            post(
                &ask(model, json!({})),
                &[("x-graphrt-provider-key", "sk-mine")],
            ),
        )
        .await;
        assert_eq!(r.status, 402, "{id}: {}", r.body);
        assert_eq!(
            r.json()["error"]["code"],
            "provider_key_out_of_credit",
            "{id}"
        );
        assert_eq!(fake.last().1["authorization"], "Bearer sk-mine", "{id}");
        // The vendor's billing text stays with the router.
        assert!(
            !r.body.to_lowercase().contains("balance"),
            "{id}: {}",
            r.body
        );
    }
}

/// A routing config whose lite tier is a compatible vendor first and the mock second.
fn tier_config(first: &str, provider: &str) -> Value {
    let price = |p: &str, i: u64, o: u64| json!({"provider": p, "input_usd_micro_per_mtok": i, "output_usd_micro_per_mtok": o});
    json!({
        "version": 1,
        "models": {
            first: price(provider, 100_000, 400_000),
            "mock-lite": price("mock", 100_000, 400_000),
            "mock-standard": price("mock", 2_000_000, 10_000_000),
            "mock-pro": price("mock", 4_000_000, 20_000_000),
        },
        "tiers": {
            "lite": {"models": [first, "mock-lite"]},
            "standard": {"models": ["mock-standard"]},
            "pro": {"models": ["mock-pro"]},
        },
        "rules": {"hints": {"extract": "lite"}},
    })
}

#[tokio::test]
async fn a_hosted_key_out_of_credit_is_the_provider_unavailable_and_the_backup_answers() {
    for (id, model) in MODELS {
        let (url, fake) = start(out_of_credit(id)).await;
        let mock = MockProvider::new();
        mock.push(Script::Reply {
            pieces: vec!["from the backup".into()],
            usage: Usage {
                input: 10,
                output: 3,
                ..Usage::default()
            },
            finish: FinishReason::Stop,
        });
        let registry = Registry::new()
            .with(provider(id, &url, Some("sk-router")))
            .with(Arc::new(mock.clone()));
        let state = AppState::new(registry, TestMeter::new(), &config(&[]));
        let path = write_routing(&temp_dir(), &tier_config(model, id));
        let store = Arc::new(RoutingStore::from_file(&path, state.registry()).expect("valid"));
        let router = app(state.with_routing(Arc::new(Planner::new(store, None))));
        let r = send(
            &router,
            post(
                &auto_request(json!({})),
                &[("x-graphrt-user", "alice"), ("x-graphrt-task", "extract")],
            ),
        )
        .await;
        assert_eq!(r.status, 200, "{id}: {}", r.body);
        assert_eq!(
            r.json()["choices"][0]["message"]["content"],
            "from the backup",
            "{id}"
        );
        assert_eq!(r.headers["x-graphrt-served-provider"], "mock", "{id}");
        assert_eq!(
            r.headers["x-graphrt-fallback-reason"],
            format!("{model}:unavailable/billing"),
            "{id}"
        );
        assert!(fake.count() >= 1, "{id}");
    }
}

#[tokio::test]
async fn a_rate_limit_and_a_bad_key_keep_their_meaning() {
    let (url, fake) = start(Answer::Status(
        429,
        json!({"error": {"type": "rate_limit_reached_error", "message": "RPM limit reached"}}),
        Some("7"),
    ))
    .await;
    let router = router_for("moonshot", &url, None);
    let own = [("x-graphrt-provider-key", "sk-mine")];
    let r = send(&router, post(&ask("kimi-k3", json!({})), &own)).await;
    assert_eq!(r.status, 429, "{}", r.body);
    assert_eq!(r.json()["error"]["code"], "provider_rate_limited");
    assert_eq!(r.headers["retry-after"], "7");

    fake.set(Answer::Status(
        401,
        json!({"error": {"type": "invalid_authentication_error", "message": "Invalid Authentication"}}),
        None,
    ));
    let r = send(&router, post(&ask("kimi-k3", json!({})), &own)).await;
    assert_eq!(r.status, 401, "{}", r.body);
    assert_eq!(r.json()["error"]["code"], "invalid_provider_key");
}

#[tokio::test]
async fn without_a_key_of_its_own_the_router_serves_these_models_to_own_keys_only() {
    let usage = json!({"prompt_tokens": 9, "completion_tokens": 4});
    let (url, fake) = start(Answer::Json(completion("qwen4-max", usage))).await;
    let meter = TestMeter::new();
    let router = router_with(
        Registry::new().with(provider("qwen", &url, None)),
        meter.clone(),
        &config(&[]),
    );
    // On credit: refused before billing is asked for a hold and before any call.
    let r = send(
        &router,
        post(&ask("qwen4-max", json!({})), &[("x-graphrt-user", "alice")]),
    )
    .await;
    assert_eq!(r.status, 400, "{}", r.body);
    assert_eq!(r.json()["error"]["code"], "model_byok_only");
    assert_eq!(fake.count(), 0);
    assert!(meter.events().is_empty(), "no hold was asked");
    // With the caller's key: served, and nothing is charged.
    let r = send(
        &router,
        post(
            &ask("qwen4-max", json!({})),
            &[("x-graphrt-provider-key", "sk-mine")],
        ),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(fake.last().1["authorization"], "Bearer sk-mine");
    assert!(meter.events().is_empty());
}

#[tokio::test]
async fn the_models_are_listed_as_byok_only_and_a_disabled_vendor_is_gone() {
    let cfg = config(&[("ROUTER_DISABLE_PROVIDERS", "minimax")]);
    assert_eq!(cfg.compat.len(), 4);
    let state = graphrt_router::build_state(&cfg).expect("state");
    let router = app(state);
    let req = Request::builder()
        .uri("/v1/models")
        .header("authorization", format!("Bearer {TOKEN}"))
        .body(Body::empty())
        .unwrap();
    let r = send(&router, req).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let list = r.json();
    let entry = |id: &str| {
        list["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == id)
            .cloned()
    };
    let flash = entry("deepseek-flash").expect("listed");
    assert_eq!(flash["byok_only"], true);
    assert_eq!(flash["vision"], true);
    assert_eq!(entry("deepseek-v4-pro").unwrap()["vision"], false);
    assert_eq!(entry("kimi-k3.1-pro").unwrap()["byok_only"], true);
    assert_eq!(entry("glm-5.4").unwrap()["byok_only"], true);
    assert_eq!(entry("qwen4-max").unwrap()["byok_only"], true);
    assert!(entry("MiniMax-M4").is_none(), "switched off");
    assert_eq!(entry("graphrt-auto").unwrap()["byok_only"], false);
    // A disabled vendor's model is not served at all.
    let r = send(
        &router,
        post(
            &ask("MiniMax-M4", json!({})),
            &[("x-graphrt-provider-key", "sk-mine")],
        ),
    )
    .await;
    assert_eq!(r.status, 404, "{}", r.body);
}

#[test]
fn the_router_key_and_address_of_a_vendor_come_from_its_own_variables() {
    let cfg = config(&[
        ("DEEPSEEK_API_KEY", "sk-ds"),
        (
            "DASHSCOPE_BASE_URL",
            "https://ws-1.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1",
        ),
        ("MOONSHOT_API_KEY", "  "),
    ]);
    let of = |id: &str| cfg.compat.iter().find(|c| c.vendor.id == id).unwrap();
    assert_eq!(of("deepseek").api_key.as_deref(), Some("sk-ds"));
    assert!(of("deepseek").base_url.is_none());
    assert!(of("qwen").base_url.as_deref().unwrap().contains("maas"));
    assert!(of("moonshot").api_key.is_none());
    assert!(
        !format!("{cfg:?}").contains("sk-ds"),
        "a key is never printed"
    );
    let bad = graphrt_router::config::Config::from_lookup(|k| match k {
        "ROUTER_INSECURE_NO_AUTH" => Some("1".into()),
        "ROUTER_DISABLE_PROVIDERS" => Some("deepseek,openai".into()),
        _ => None,
    });
    assert!(bad.is_err(), "only these vendors can be switched off");
}

// ------------------------------------------------------------------ hosted BYOK (stored keys)

struct Collab;

#[async_trait]
impl AccountVerifier for Collab {
    async fn verify(&self, token: &str) -> Result<Identity, AuthError> {
        if token != "alice" {
            return Err(AuthError::Unauthorized("token_rejected"));
        }
        Ok(Identity {
            account_id: "acct_alice".into(),
            roles: HashMap::new(),
            expires_at: i64::MAX,
            team_scope: None,
        })
    }

    async fn workspace_names(&self, _token: &str, _ids: &[String]) -> HashMap<String, String> {
        HashMap::new()
    }
}

async fn console(router: &Router, method: &str, uri: &str, body: Option<Value>) -> Reply {
    let b = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", "Bearer alice")
        .header("content-type", "application/json");
    let req = match body {
        Some(v) => b.body(Body::from(v.to_string())),
        None => b.body(Body::empty()),
    }
    .unwrap();
    send(router, req).await
}

#[tokio::test]
async fn a_stored_vendor_key_serves_the_persons_own_models_and_takes_no_credit() {
    let billing = FakeBilling::start().await;
    billing.set_balance("user", "acct_alice", 1_000_000_000_000);
    let usage = json!({"prompt_tokens": 25, "completion_tokens": 9});
    let (url, deepseek) = start(Answer::Json(completion("deepseek-flash", usage))).await;
    let mock = MockProvider::new();
    let registry = Registry::new()
        .with(Arc::new(mock))
        .with(provider("deepseek", &url, None));
    let mut settings = BillingSettings::new(&billing.url, SERVICE_TOKEN);
    settings.retry_delay = std::time::Duration::from_millis(5);
    let meter = Arc::new(BillingMeter::new(settings).unwrap());
    let state = AppState::new(registry, meter, &config(&[])).with_accounts(Arc::new(Collab));
    // The hosted routing config has no vendor model in it, as in production.
    let path = write_routing(&temp_dir(), &routing_json(1));
    let store = Arc::new(RoutingStore::from_file(&path, state.registry()).unwrap());
    let router = app(state.with_routing(Arc::new(Planner::new(store, None))));

    // The console offers the vendor and its models, in no tier.
    let seen = console(&router, "GET", "/v1/byok", None).await;
    assert_eq!(seen.status, 200, "{}", seen.body);
    let v = seen.json();
    assert!(
        v["providers"]
            .as_array()
            .unwrap()
            .contains(&json!("deepseek"))
    );
    let offered = v["catalog"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["model"] == "deepseek-flash")
        .cloned()
        .expect("offered");
    assert_eq!(offered["provider"], "deepseek");
    assert_eq!(offered["tier"], Value::Null);
    assert!(
        !v["catalog"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["provider"] == "qwen"),
        "a vendor this router does not serve is not offered"
    );

    // A model needs its vendor's key before the mode can be byok.
    let early = console(
        &router,
        "PUT",
        "/v1/byok/settings",
        Some(json!({"mode": "byok", "pool": {"lite": ["deepseek-flash"]}})),
    )
    .await;
    assert_eq!(early.status, 400, "{}", early.body);
    assert_eq!(early.json()["error"]["code"], "byok_key_missing");

    let put = console(
        &router,
        "PUT",
        "/v1/byok/keys/deepseek",
        Some(json!({"api_key": "sk-ds-ALICE-OWN-KEY-77aa"})),
    )
    .await;
    assert_eq!(put.status, 200, "{}", put.body);
    // A name newer than the catalog is accepted for a vendor, a made up one is not.
    let set = console(
        &router,
        "PUT",
        "/v1/byok/settings",
        Some(json!({"mode": "byok", "pool": {
            "lite": ["deepseek-flash"], "standard": ["deepseek-v5-pro"]}})),
    )
    .await;
    assert_eq!(set.status, 200, "{}", set.body);
    let junk = console(
        &router,
        "PUT",
        "/v1/byok/settings",
        Some(json!({"mode": "byok", "pool": {"lite": ["made-up-model"]}})),
    )
    .await;
    assert_eq!(junk.status, 400, "{}", junk.body);

    // The routed model, a lite task: the person's list decides, their key is used.
    let routed = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("authorization", "Bearer alice")
        .header("content-type", "application/json")
        .header("x-graphrt-task", "extract")
        .body(Body::from(auto_request(json!({})).to_string()))
        .unwrap();
    let r = send(&router, routed).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.headers["x-graphrt-byok"], "true");
    assert_eq!(r.json()["choices"][0]["message"]["content"], "Halo");
    let (uri, headers, sent) = deepseek.last();
    assert_eq!(uri, "/base/chat/completions");
    assert_eq!(headers["authorization"], "Bearer sk-ds-ALICE-OWN-KEY-77aa");
    assert_eq!(sent["model"], "deepseek-flash");
    let holds = billing
        .calls()
        .iter()
        .filter(|c| c.path.contains("/holds"))
        .count();
    assert_eq!(holds, 0, "no hold, no token credit");
    let used = billing.wait_for_byok_usage(1).await;
    assert_eq!(used[0].1["provider"], "deepseek");
    assert_eq!(used[0].1["model"], "deepseek-flash");
}
