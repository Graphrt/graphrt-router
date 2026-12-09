#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
//! Amazon Bedrock's OpenAI compatible endpoint against a fake. No real call is made: what is
//! checked is that the call is signed as the task role (never with a key of the caller), what
//! the body looks like, and that the model works as a backup of a hosted tier.

mod common;

use std::sync::Arc;

use axum::Router;
use common::http_fake::*;
use common::*;
use graphrt_router::app::{AppState, app};
use graphrt_router::meter::NoopMeter;
use graphrt_router::provider::aws::{AwsCredentials, AwsKeys, TaskRole};
use graphrt_router::provider::mock::{MockFailure, MockProvider};
use graphrt_router::provider::openai::OpenAiProvider;
use graphrt_router::provider::{Registry, Usage};
use graphrt_router::routing::{Planner, RoutingStore};
use serde_json::{Value, json};

const MODEL: &str = "bedrock/qwen.qwen3-235b-a22b-2507-v1:0";
const REGION: &str = "ap-southeast-3";

fn fixed() -> AwsCredentials {
    AwsCredentials::fixed(AwsKeys {
        access_key_id: "ASIAROLEKEY".into(),
        secret_access_key: "role-secret-never-sent".into(),
        session_token: Some("role-session-token".into()),
    })
}

fn bedrock(url: &str, credentials: Option<AwsCredentials>) -> Arc<OpenAiProvider> {
    Arc::new(OpenAiProvider::bedrock(REGION, credentials, Some(url.to_owned())).unwrap())
}

fn router_for(url: &str, credentials: Option<AwsCredentials>) -> Router {
    router_with(
        Registry::new().with(bedrock(url, credentials)),
        Arc::new(NoopMeter),
        &config(&[]),
    )
}

fn ask(extra: Value) -> Value {
    let mut b = json!({"model": MODEL, "messages": [{"role": "user", "content": "hello"}]});
    for (k, v) in extra.as_object().unwrap() {
        b[k] = v.clone();
    }
    b
}

fn completion() -> Value {
    json!({
        "id": "chatcmpl-1", "model": "qwen.qwen3-235b-a22b-2507-v1:0",
        "choices": [{"index": 0, "finish_reason": "stop",
            "message": {"role": "assistant", "content": "Halo"}}],
        "usage": {"prompt_tokens": 12, "completion_tokens": 5}
    })
}

#[tokio::test]
async fn the_call_is_signed_as_the_role_and_asks_bedrock_for_the_model_id() {
    let (url, fake) = start(Answer::Json(completion())).await;
    let router = router_for(&url, Some(fixed()));
    let req = ask(json!({
        "max_tokens": 20000, "temperature": 0.2, "seed": 7,
        "tools": [{"type": "function", "function": {"name": "lookup",
            "parameters": {"type": "object", "properties": {"q": {"type": "string"}}}}}],
        "tool_choice": "auto", "parallel_tool_calls": false
    }));
    let r = send(&router, post(&req, &[])).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["choices"][0]["message"]["content"], "Halo");

    let (uri, headers, sent) = fake.last();
    assert_eq!(uri, "/openai/v1/chat/completions");
    let auth = headers["authorization"].to_str().unwrap();
    assert!(
        auth.starts_with("AWS4-HMAC-SHA256 Credential=ASIAROLEKEY/"),
        "{auth}"
    );
    assert!(
        auth.contains("/ap-southeast-3/bedrock/aws4_request"),
        "{auth}"
    );
    assert!(
        auth.contains("SignedHeaders=host;x-amz-date;x-amz-security-token"),
        "{auth}"
    );
    assert!(!auth.contains("role-secret"), "the secret is never sent");
    assert_eq!(headers["x-amz-security-token"], "role-session-token");
    assert_eq!(headers["x-amz-date"].len(), 16);
    assert_eq!(headers["content-type"], "application/json");

    assert_eq!(sent["model"], "qwen.qwen3-235b-a22b-2507-v1:0");
    assert_eq!(sent["max_tokens"], 8000, "capped at what the model gives");
    assert!(sent.get("max_completion_tokens").is_none());
    assert!(sent.get("seed").is_none() && sent.get("parallel_tool_calls").is_none());
    assert_eq!(sent["tools"][0]["function"]["name"], "lookup");
    assert_eq!(sent["tool_choice"], "auto");
    let t = sent["temperature"].as_f64().unwrap();
    assert!((t - 0.2).abs() < 1e-6);
}

#[tokio::test]
async fn a_callers_own_key_never_rides_on_the_role() {
    let (url, fake) = start(Answer::Json(completion())).await;
    let router = router_for(&url, Some(fixed()));
    let r = send(
        &router,
        post(&ask(json!({})), &[("x-graphrt-provider-key", "sk-mine")]),
    )
    .await;
    assert_eq!(r.status, 400, "{}", r.body);
    assert_eq!(r.json()["error"]["code"], "provider_rejected");
    assert_eq!(fake.count(), 0, "Bedrock was not called");
}

#[tokio::test]
async fn outside_a_task_there_is_no_role_and_the_provider_is_not_configured() {
    let (url, fake) = start(Answer::Json(completion())).await;
    let router = router_for(&url, None);
    let r = send(&router, post(&ask(json!({})), &[])).await;
    assert_eq!(r.status, 503, "{}", r.body);
    assert_eq!(r.json()["error"]["code"], "provider_not_configured");
    assert_eq!(fake.count(), 0);
}

#[tokio::test]
async fn the_role_credentials_are_read_from_the_task_endpoint_and_kept_for_a_while() {
    let (creds_url, creds) = start(Answer::Json(json!({
        "AccessKeyId": "ASIAFROMTASK", "SecretAccessKey": "s3cr3t", "Token": "tok",
        "Expiration": "2026-12-09T12:00:00Z"
    })))
    .await;
    let (url, fake) = start(Answer::Json(completion())).await;
    let role = TaskRole {
        url: format!("{creds_url}/v2/credentials/abc"),
        token: None,
    };
    let router = router_for(&url, Some(AwsCredentials::task_role(role)));
    for _ in 0..2 {
        let r = send(&router, post(&ask(json!({})), &[])).await;
        assert_eq!(r.status, 200, "{}", r.body);
    }
    assert_eq!(creds.count(), 1, "asked once, then remembered");
    assert_eq!(creds.last().0, "/v2/credentials/abc");
    let headers = fake.last().1;
    let auth = headers["authorization"].to_str().unwrap();
    assert!(auth.contains("Credential=ASIAFROMTASK/"), "{auth}");
    assert_eq!(headers["x-amz-security-token"], "tok");

    // An endpoint that gives nothing is the provider being unavailable, not a broken request.
    let (bad_url, _bad) = start(Answer::Status(500, json!({}), None)).await;
    let role = TaskRole {
        url: bad_url,
        token: None,
    };
    let router = router_for(&url, Some(AwsCredentials::task_role(role)));
    let r = send(&router, post(&ask(json!({})), &[])).await;
    assert_eq!(r.status, 502, "{}", r.body);
    assert_eq!(r.json()["error"]["code"], "provider_unavailable");
}

#[tokio::test]
async fn a_stream_with_a_tool_call_comes_through_with_its_usage() {
    let chunks = sse_lines(&[
        json!({"choices": [{"index": 0, "delta": {"role": "assistant", "content": ""}}]}),
        json!({"choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "id": "call_1",
            "type": "function", "function": {"name": "lookup", "arguments": ""}}]}}]}),
        json!({"choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0,
            "function": {"arguments": "{\"q\":\"x\"}"}}]}}]}),
        json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
        json!({"choices": [], "usage": {"prompt_tokens": 40, "completion_tokens": 9}}),
    ]) + "data: [DONE]\n\n";
    let (url, fake) = start(Answer::Sse(chunks, 41)).await;
    let meter = TestMeter::new();
    let router = router_with(
        Registry::new().with(bedrock(&url, Some(fixed()))),
        meter.clone(),
        &config(&[]),
    );
    let req = ask(json!({
        "stream": true, "stream_options": {"include_usage": true},
        "tools": [{"type": "function", "function": {"name": "lookup", "parameters": {"type": "object"}}}]
    }));
    let r = send(&router, post(&req, &[("x-graphrt-user", "alice")])).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let events: Vec<Value> = sse_data(&r.body)
        .iter()
        .filter_map(|d| serde_json::from_str::<Value>(d).ok())
        .collect();
    let name = events
        .iter()
        .find_map(|v| v["choices"][0]["delta"]["tool_calls"][0]["function"]["name"].as_str());
    assert_eq!(name, Some("lookup"));
    let args: String = events
        .iter()
        .filter_map(|v| v["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"].as_str())
        .collect();
    assert_eq!(args, "{\"q\":\"x\"}");
    assert!(
        events
            .iter()
            .any(|v| v["choices"][0]["finish_reason"] == "tool_calls")
    );
    assert_eq!(fake.last().2["stream"], true);
    meter.wait_for(2).await;
    let commits = meter.commits.lock().unwrap();
    assert_eq!(
        commits[0].usage,
        Usage {
            input: 40,
            output: 9,
            ..Usage::default()
        }
    );
}

#[tokio::test]
async fn aws_errors_keep_their_meaning() {
    let (url, fake) = start(Answer::Status(
        403,
        json!({"message": "User is not authorized to perform: bedrock:InvokeModel"}),
        None,
    ))
    .await;
    let router = router_for(&url, Some(fixed()));
    let r = send(&router, post(&ask(json!({})), &[])).await;
    assert_eq!(r.status, 502, "{}", r.body);
    assert_eq!(r.json()["error"]["code"], "provider_auth_failed");
    assert!(!r.body.contains("InvokeModel"), "{}", r.body);

    fake.set(Answer::Status(
        429,
        json!({"message": "Too many requests, please wait before trying again."}),
        None,
    ));
    let r = send(&router, post(&ask(json!({})), &[])).await;
    assert_eq!(r.status, 429, "{}", r.body);

    fake.set(Answer::Status(
        400,
        json!({"error": {"message": "max_tokens is too large", "type": "invalid_request_error"}}),
        None,
    ));
    let r = send(&router, post(&ask(json!({})), &[])).await;
    assert_eq!(r.status, 400, "{}", r.body);
    let message = r.json()["error"]["message"].as_str().unwrap().to_owned();
    assert!(message.contains("max_tokens is too large"), "{message}");
}

/// Not run by `cargo test`: asks the real Bedrock for a model that does not exist, to see that
/// AWS accepts the signature (an unknown model is refused after the signature is checked, and
/// no model runs). `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN` in the
/// environment: `cargo test --test bedrock -- --ignored --nocapture`.
#[tokio::test]
#[ignore = "talks to AWS"]
async fn aws_accepts_the_signature() {
    let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    let keys = AwsKeys {
        access_key_id: var("AWS_ACCESS_KEY_ID").expect("AWS_ACCESS_KEY_ID"),
        secret_access_key: var("AWS_SECRET_ACCESS_KEY").expect("AWS_SECRET_ACCESS_KEY"),
        session_token: var("AWS_SESSION_TOKEN"),
    };
    let provider =
        OpenAiProvider::bedrock(REGION, Some(AwsCredentials::fixed(keys)), None).unwrap();
    let router = router_with(
        Registry::new().with(Arc::new(provider)),
        Arc::new(NoopMeter),
        &config(&[]),
    );
    let mut req = ask(json!({"max_tokens": 1}));
    req["model"] = json!("bedrock/graphrt.no-such-model-v1:0");
    let r = send(&router, post(&req, &[])).await;
    println!("{} {}", r.status, r.body);
    assert!(
        !r.body.contains("provider_auth_failed"),
        "AWS refused the signature or the caller: {}",
        r.body
    );
}

/// The hosted shape: the tier's own model first, the Bedrock model as its backup.
fn tier_config() -> Value {
    let price = |p: &str, i: u64, o: u64| json!({"provider": p, "input_usd_micro_per_mtok": i, "output_usd_micro_per_mtok": o});
    json!({
        "version": 1,
        "models": {
            "mock-lite": price("mock", 300_000, 2_500_000),
            MODEL: price("bedrock", 230_000, 910_000),
            "mock-standard": price("mock", 2_000_000, 10_000_000),
            "mock-pro": price("mock", 4_000_000, 20_000_000),
        },
        "tiers": {
            "lite": {"models": ["mock-lite", MODEL]},
            "standard": {"models": ["mock-standard"]},
            "pro": {"models": ["mock-pro"]},
        },
        "rules": {"hints": {"extract": "lite"}},
    })
}

#[tokio::test]
async fn as_a_backup_of_the_lite_tier_it_answers_when_the_first_model_is_down() {
    let (url, fake) = start(Answer::Json(completion())).await;
    let mock = MockProvider::new();
    mock.set_down(Some(MockFailure::Unavailable));
    let registry = Registry::new()
        .with(Arc::new(mock))
        .with(bedrock(&url, Some(fixed())));
    let meter = TestMeter::new();
    let state = AppState::new(registry, meter.clone(), &config(&[]));
    let path = write_routing(&temp_dir(), &tier_config());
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
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["choices"][0]["message"]["content"], "Halo");
    assert_eq!(r.headers["x-graphrt-tier"], "lite");
    assert_eq!(r.headers["x-graphrt-served-provider"], "bedrock");
    assert_eq!(r.headers["x-graphrt-served-model"], MODEL);
    assert_eq!(r.headers["x-graphrt-priced-model"], "mock-lite");
    assert_eq!(fake.last().2["model"], "qwen.qwen3-235b-a22b-2507-v1:0");
    // Held as the tier's own model; the commit carries what Bedrock reported.
    let commits = meter.commits.lock().unwrap();
    assert_eq!((commits[0].usage.input, commits[0].usage.output), (12, 5));
}

#[test]
fn the_region_comes_from_the_environment_and_the_role_from_what_ecs_sets() {
    assert!(config(&[]).bedrock.is_none());
    let cfg = config(&[
        ("BEDROCK_REGION", "ap-southeast-3"),
        (
            "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
            "/v2/credentials/abc",
        ),
    ]);
    let b = cfg.bedrock.as_ref().unwrap();
    assert_eq!(b.region, "ap-southeast-3");
    assert_eq!(
        b.task_role.as_ref().unwrap().url,
        "http://169.254.170.2/v2/credentials/abc"
    );
    assert!(
        config(&[("BEDROCK_REGION", "ap-southeast-3")])
            .bedrock
            .unwrap()
            .task_role
            .is_none()
    );
    let bad = graphrt_router::config::Config::from_lookup(|k| match k {
        "ROUTER_INSECURE_NO_AUTH" => Some("1".into()),
        "BEDROCK_REGION" => Some("evil.example/x".into()),
        _ => None,
    });
    assert!(bad.is_err());
    // It is the router's own account: not a provider a person stores a key for.
    assert!(!graphrt_router::byok::PROVIDERS.contains(&"bedrock"));
}
