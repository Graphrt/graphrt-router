#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
//! `POST /v1/messages` (Claude Code) end to end against a fake Anthropic and the fake billing:
//! who pays (own key, hosted BYOK, credit only for the allowed wallets, never one for another),
//! the passthrough (body, `anthropic-beta`, the stream and Anthropic's errors as they came), the
//! credit rules, holds and commits, sticky platform keys, and errors in Anthropic's shape. No
//! real provider and no paid model anywhere.

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, Request};
use axum::response::Response;
use common::billing_fake::{FakeBilling, HoldStatus, SERVICE_TOKEN};
use common::*;
use graphrt_router::app::{AppState, app};
use graphrt_router::auth::{AccountVerifier, AuthError, Identity};
use graphrt_router::meter::{BillingMeter, BillingSettings};
use graphrt_router::platform_keys::KeySet;
use graphrt_router::provider::Registry;
use graphrt_router::provider::anthropic::AnthropicProvider;
use graphrt_router::routing::{Planner, RoutingStore};
use serde_json::{Value, json};

const USER_KEY: &str = "sk-ant-api03-USERS-OWN-KEY-9f3a";
const ROUTER_KEY: &str = "sk-ant-api03-ROUTERS-KEY-0000";
const CANARY: &str = "CANARY-PROMPT-7d1e";

// --- a fake Anthropic that keeps every request as it came ---------------------------------

#[derive(Clone)]
enum Upstream {
    Json(u16, Value),
    Sse(String),
}

#[derive(Clone, Debug)]
struct Seen {
    headers: HeaderMap,
    query: Option<String>,
    body: Bytes,
}

#[derive(Clone)]
struct Anthropic {
    answer: Arc<Mutex<Upstream>>,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Anthropic {
    fn set(&self, a: Upstream) {
        *self.answer.lock().unwrap() = a;
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

async fn anthropic_route(
    State(a): State<Anthropic>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    a.seen.lock().unwrap().push(Seen {
        headers,
        query,
        body,
    });
    match a.answer.lock().unwrap().clone() {
        Upstream::Json(status, v) => Response::builder()
            .status(status)
            .header("content-type", "application/json")
            .header("request-id", "req_upstream_1")
            .header("anthropic-ratelimit-requests-limit", "4000")
            .body(Body::from(v.to_string()))
            .unwrap(),
        Upstream::Sse(text) => {
            let chunks: Vec<Result<Vec<u8>, std::io::Error>> =
                text.as_bytes().chunks(7).map(|c| Ok(c.to_vec())).collect();
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(futures_util::stream::iter(chunks)))
                .unwrap()
        }
    }
}

async fn start_anthropic() -> (String, Anthropic) {
    let a = Anthropic {
        answer: Arc::new(Mutex::new(Upstream::Json(200, message()))),
        seen: Arc::new(Mutex::new(Vec::new())),
    };
    let app = Router::new()
        .route("/v1/messages", axum::routing::post(anthropic_route))
        .with_state(a.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, a)
}

fn message() -> Value {
    json!({
        "id": "msg_01", "type": "message", "role": "assistant", "model": "claude-haiku-5-5",
        "content": [{"type": "text", "text": "Halo"}], "stop_reason": "end_turn",
        "usage": {"input_tokens": 25, "output_tokens": 9, "cache_read_input_tokens": 1000,
                  "cache_creation_input_tokens": 300}
    })
}

fn stream_text() -> String {
    let ev = |name: &str, data: Value| format!("event: {name}\ndata: {data}\n\n");
    [
        ev(
            "message_start",
            json!({"type": "message_start", "message": {"id": "msg_02", "type": "message",
            "role": "assistant", "model": "claude-sonnet-5-5", "content": [],
            "usage": {"input_tokens": 12, "output_tokens": 1, "cache_read_input_tokens": 5000,
                      "cache_creation_input_tokens": 700}}}),
        ),
        ev(
            "content_block_start",
            json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
        ),
        ev("ping", json!({"type": "ping"})),
        ev(
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "signature_delta", "signature": "c2ln"}}),
        ),
        ev(
            "content_block_stop",
            json!({"type": "content_block_stop", "index": 0}),
        ),
        ev(
            "content_block_start",
            json!({"type": "content_block_start", "index": 1,
            "content_block": {"type": "text", "text": ""}}),
        ),
        ev(
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 1,
            "delta": {"type": "text_delta", "text": "Halo dunia"}}),
        ),
        ev(
            "content_block_stop",
            json!({"type": "content_block_stop", "index": 1}),
        ),
        ev(
            "message_delta",
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"},
            "usage": {"output_tokens": 42}}),
        ),
        ev("message_stop", json!({"type": "message_stop"})),
    ]
    .concat()
}

// --- people -------------------------------------------------------------------------------

#[derive(Default)]
struct Collab {
    people: Mutex<HashMap<String, Identity>>,
    calls: Mutex<u32>,
}

#[async_trait]
impl AccountVerifier for Collab {
    async fn verify(&self, token: &str) -> Result<Identity, AuthError> {
        *self.calls.lock().unwrap() += 1;
        self.people
            .lock()
            .unwrap()
            .get(token)
            .cloned()
            .ok_or(AuthError::Unauthorized("token_rejected"))
    }
}

struct Rig {
    router: Router,
    state: AppState,
    billing: FakeBilling,
    anthropic: Anthropic,
    collab: Arc<Collab>,
}

/// alice is in byok mode with an Anthropic key; bob pays with credit and is allowed to; carol pays
/// with credit and is not.
async fn rig(extra: &[(&str, &str)]) -> Rig {
    let billing = FakeBilling::start().await;
    let collab = Arc::new(Collab::default());
    for name in ["alice", "bob", "carol"] {
        collab.people.lock().unwrap().insert(
            name.to_owned(),
            Identity {
                account_id: format!("acct_{name}"),
                roles: HashMap::new(),
                expires_at: i64::MAX,
                team_scope: None,
            },
        );
        billing.set_balance("user", &format!("acct_{name}"), 1_000_000_000_000);
    }
    let (url, anthropic) = start_anthropic().await;
    let mut settings = BillingSettings::new(&billing.url, SERVICE_TOKEN);
    settings.retry_delay = std::time::Duration::from_millis(5);
    let meter = Arc::new(BillingMeter::new(settings).unwrap());
    let mut env = vec![
        ("ANTHROPIC_BASE_URL", url.as_str()),
        ("ANTHROPIC_API_KEY", ROUTER_KEY),
        ("ROUTER_MESSAGES_CREDIT_ALLOW", "acct:acct_bob"),
    ];
    env.extend_from_slice(extra);
    // The console's BYOK calls need the routing catalog; chat completions are not used here.
    let registry = Registry::new()
        .with(Arc::new(
            AnthropicProvider::new(&url, Some(ROUTER_KEY.into())).unwrap(),
        ))
        .with(Arc::new(
            graphrt_router::provider::openai::OpenAiProvider::new("http://127.0.0.1:9", None)
                .unwrap(),
        ));
    let state = AppState::new(registry, meter, &config(&env)).with_accounts(collab.clone());
    let p = |i: u64, o: u64| json!({"provider": "anthropic", "input_usd_micro_per_mtok": i, "output_usd_micro_per_mtok": o});
    let routing = json!({
        "version": 1,
        "models": {"claude-haiku-5-5": p(100_000, 500_000), "claude-sonnet-5-5": p(2_000_000, 10_000_000),
                   "gpt-4o-mini": {"provider": "openai", "input_usd_micro_per_mtok": 150_000, "output_usd_micro_per_mtok": 600_000}},
        "tiers": {"lite": {"models": ["claude-haiku-5-5"]}, "standard": {"models": ["claude-sonnet-5-5"]},
                  "pro": {"models": ["claude-sonnet-5-5"]}},
        "rules": {"hints": {"extract": "lite"}},
    });
    let path = write_routing(&temp_dir(), &routing);
    let store = Arc::new(RoutingStore::from_file(&path, state.registry()).unwrap());
    let state = state.with_routing(Arc::new(Planner::new(store, None)));
    let r = Rig {
        router: app(state.clone()),
        state,
        billing,
        anthropic,
        collab,
    };
    let put = call(
        &r,
        "/v1/byok/keys/anthropic",
        "alice",
        &[],
        Some(json!({"api_key": USER_KEY, "label": "main"})),
        "PUT",
    )
    .await;
    assert_eq!(put.status, 200, "{}", put.body);
    let set = call(
        &r,
        "/v1/byok/settings",
        "alice",
        &[],
        Some(json!({"mode": "byok", "pool": {"lite": ["claude-haiku-5-5"]}})),
        "PUT",
    )
    .await;
    assert_eq!(set.status, 200, "{}", set.body);
    r
}

async fn call(
    r: &Rig,
    uri: &str,
    token: &str,
    headers: &[(&str, &str)],
    body: Option<Value>,
    method: &str,
) -> common::Reply {
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"));
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    let req = match body {
        Some(v) => b
            .header("content-type", "application/json")
            .body(Body::from(v.to_string())),
        None => b.body(Body::empty()),
    }
    .unwrap();
    send(&r.router, req).await
}

/// A Claude Code request: the body as a raw string, so byte for byte forwarding can be checked.
async fn messages(r: &Rig, token: &str, headers: &[(&str, &str)], raw: &str) -> common::Reply {
    let mut b = Request::builder()
        .method("POST")
        .uri("/v1/messages?beta=true")
        .header("content-type", "application/json")
        .header("anthropic-version", "2023-06-01")
        .header(
            "anthropic-beta",
            "claude-code-20250219,interleaved-thinking-2025-05-14",
        )
        .header(
            "x-claude-code-session-id",
            "5f1c2b9e-0000-4000-8000-000000000001",
        );
    if !token.is_empty() {
        b = b.header("authorization", format!("Bearer {token}"));
    }
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    send(&r.router, b.body(Body::from(raw.to_owned())).unwrap()).await
}

/// Key order and spacing that a re-serialization would change.
fn raw_request(model: &str, stream: bool, extra: &str) -> String {
    format!(
        r#"{{"model": "{model}",  "max_tokens": 64000, "stream": {stream}{extra},
"system": [{{"type":"text","text":"x-anthropic-billing-header: cc_version=2.1"}},{{"type":"text","text":"You are Claude Code","cache_control":{{"type":"ephemeral","ttl":"1h"}}}}],
"messages": [{{"role":"user","content":[{{"type":"text","text":"{CANARY} fix the bug"}}]}}],
"thinking": {{"type":"adaptive"}}, "zeta_unknown_field": {{"b":1,"a":2}}}}"#
    )
}

fn assert_anthropic_error(reply: &common::Reply, status: u16, kind: &str, code: &str) {
    assert_eq!(reply.status.as_u16(), status, "{}", reply.body);
    let v = reply.json();
    assert_eq!(v["type"], "error", "{v}");
    assert_eq!(v["error"]["type"], kind, "{v}");
    assert_eq!(v["error"]["code"], code, "{v}");
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with(&format!("{code}: ")),
        "{v}"
    );
}

// --- who pays ------------------------------------------------------------------------------

#[tokio::test]
async fn hosted_byok_passes_the_request_on_as_it_came_with_the_stored_key() {
    let r = rig(&[]).await;
    let raw = raw_request("claude-haiku-5-5", false, r#", "speed": "fast""#);
    let reply = messages(&r, "alice", &[], &raw).await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    // The answer as Anthropic sent it, and only the headers Claude Code reads.
    assert_eq!(reply.json(), message());
    assert_eq!(reply.headers["x-graphrt-byok"], "true");
    assert_eq!(reply.headers["request-id"], "req_upstream_1");
    assert!(
        reply
            .headers
            .get("anthropic-ratelimit-requests-limit")
            .is_none()
    );
    assert!(reply.headers.get("x-request-id").is_some());

    let seen = r.anthropic.seen();
    assert_eq!(seen.len(), 1);
    let s = &seen[0];
    // Byte for byte: Claude Code's body, fields the router does not know and the 1 hour cache
    // and fast mode included (the person pays Anthropic for them).
    assert_eq!(s.body, Bytes::from(raw));
    assert_eq!(s.query.as_deref(), Some("beta=true"));
    assert_eq!(s.headers["x-api-key"], USER_KEY);
    assert_eq!(s.headers["anthropic-version"], "2023-06-01");
    assert_eq!(
        s.headers["anthropic-beta"],
        "claude-code-20250219,interleaved-thinking-2025-05-14"
    );
    // The caller's own token and the Claude Code headers stay here.
    assert!(s.headers.get("authorization").is_none());
    assert!(s.headers.get("x-claude-code-session-id").is_none());

    // No hold; the route fee report says it came from Claude Code.
    assert!(r.billing.holds().is_empty());
    let usage = r.billing.wait_for_byok_usage(1).await;
    assert_eq!(usage.len(), 1);
    let report = &usage[0].1;
    assert_eq!(report["source"], "claude_code");
    assert_eq!(report["model"], "claude-haiku-5-5");
    assert_eq!(report["tokens_cache_read"], 1000);
    assert_eq!(report["tokens_cache_write"], 300);
}

#[tokio::test]
async fn a_grt_key_of_a_byok_wallet_works_like_its_owner() {
    let r = rig(&[]).await;
    let made = call(
        &r,
        "/v1/keys",
        "alice",
        &[],
        Some(json!({"label": "claude code"})),
        "POST",
    )
    .await;
    assert_eq!(made.status, 201, "{}", made.body);
    let key = made.json()["key"].as_str().unwrap().to_owned();
    let reply = messages(&r, &key, &[], &raw_request("claude-haiku-5-5", false, "")).await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(r.anthropic.seen()[0].headers["x-api-key"], USER_KEY);
}

#[tokio::test]
async fn an_own_key_in_the_header_is_used_and_nothing_is_charged() {
    let r = rig(&[]).await;
    let reply = messages(
        &r,
        "carol",
        &[("x-graphrt-provider-key", "sk-ant-api03-CAROLS-KEY")],
        &raw_request("claude-opus-5-6", false, ""),
    )
    .await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(
        r.anthropic.seen()[0].headers["x-api-key"],
        "sk-ant-api03-CAROLS-KEY"
    );
    assert!(r.billing.holds().is_empty());
}

#[tokio::test]
async fn credit_is_refused_to_a_wallet_that_is_not_allowed_and_nothing_goes_upstream() {
    let r = rig(&[]).await;
    let reply = messages(&r, "carol", &[], &raw_request("claude-haiku-5-5", true, "")).await;
    assert_anthropic_error(
        &reply,
        403,
        "permission_error",
        "messages_credit_not_enabled",
    );
    assert!(
        reply.json()["error"]["message"]
            .as_str()
            .unwrap()
            .contains("BYOK")
    );
    assert!(r.anthropic.seen().is_empty());
    assert!(r.billing.holds().is_empty());
}

#[tokio::test]
async fn with_no_allowed_wallet_nobody_pays_with_credit() {
    let r = rig(&[("ROUTER_MESSAGES_CREDIT_ALLOW", "")]).await;
    let reply = messages(&r, "bob", &[], &raw_request("claude-haiku-5-5", false, "")).await;
    assert_anthropic_error(
        &reply,
        403,
        "permission_error",
        "messages_credit_not_enabled",
    );
    assert!(r.anthropic.seen().is_empty());
}

#[tokio::test]
async fn a_byok_wallet_without_an_anthropic_key_is_refused_not_charged() {
    let r = rig(&[("ROUTER_MESSAGES_CREDIT_ALLOW", "acct:acct_alice")]).await;
    let gone = call(&r, "/v1/byok/keys/anthropic", "alice", &[], None, "DELETE").await;
    assert!(gone.status.is_success(), "{}", gone.body);
    // Removing the last key put alice back in credit mode, so store a key of another provider
    // and switch to byok again: now the wallet is byok with no Anthropic key.
    let put = call(
        &r,
        "/v1/byok/keys/openai",
        "alice",
        &[],
        Some(json!({"api_key": "sk-proj-ALICE-OPENAI-0000000000"})),
        "PUT",
    )
    .await;
    assert_eq!(put.status, 200, "{}", put.body);
    let set = call(
        &r,
        "/v1/byok/settings",
        "alice",
        &[],
        Some(json!({"mode": "byok", "pool": {"lite": ["gpt-4o-mini"]}})),
        "PUT",
    )
    .await;
    assert_eq!(set.status, 200, "{}", set.body);
    let reply = messages(
        &r,
        "alice",
        &[],
        &raw_request("claude-haiku-5-5", false, ""),
    )
    .await;
    assert_anthropic_error(&reply, 400, "invalid_request_error", "byok_key_missing");
    assert!(r.anthropic.seen().is_empty());
    assert!(r.billing.holds().is_empty(), "never falls back to credit");
}

// --- credit -------------------------------------------------------------------------------

#[tokio::test]
async fn credit_holds_streams_the_bytes_as_they_came_and_commits_the_reported_usage() {
    let r = rig(&[]).await;
    r.anthropic.set(Upstream::Sse(stream_text()));
    let reply = messages(&r, "bob", &[], &raw_request("claude-sonnet-5-5", true, "")).await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(reply.headers["content-type"], "text/event-stream");
    assert_eq!(reply.body, stream_text(), "the events go on unchanged");
    assert!(reply.headers.get("x-graphrt-byok").is_none());

    let s = &r.anthropic.seen()[0];
    assert_eq!(s.headers["x-api-key"], ROUTER_KEY);
    let sent: Value = serde_json::from_slice(&s.body).unwrap();
    // Capped to the router's limit, the 5 minute cache instead of the 1 hour one, the rest kept.
    assert_eq!(sent["max_tokens"], 32_000);
    assert_eq!(
        sent["system"][1]["cache_control"],
        json!({"type": "ephemeral"})
    );
    assert_eq!(
        sent["system"][0]["text"],
        "x-anthropic-billing-header: cc_version=2.1"
    );
    assert_eq!(sent["zeta_unknown_field"], json!({"b": 1, "a": 2}));
    assert_eq!(sent["thinking"], json!({"type": "adaptive"}));

    let calls = r.billing.wait_for_calls(2).await;
    let hold = calls.iter().find(|c| c.path == "/v1/holds").unwrap();
    assert_eq!(hold.body["source"], "claude_code");
    assert_eq!(hold.body["estimate"]["model"], "claude-sonnet-5-5");
    assert_eq!(hold.body["estimate"]["max_output_tokens"], 32_000);
    for _ in 0..200 {
        if r.billing
            .holds()
            .iter()
            .any(|h| h.status == HoldStatus::Committed)
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let commit = r
        .billing
        .calls()
        .into_iter()
        .find(|c| c.path.ends_with("/commit"))
        .expect("a commit");
    let tokens = &commit.body["primary"]["tokens"];
    assert_eq!(tokens["input"], 12);
    assert_eq!(tokens["output"], 42);
    assert_eq!(tokens["cache_read"], 5000);
    assert_eq!(tokens["cache_write"], 700);
    assert_eq!(commit.body["outcome"], "ok");
}

#[tokio::test]
async fn credit_refuses_what_billing_cannot_price_before_any_hold() {
    let r = rig(&[]).await;
    for (extra, code) in [
        (r#", "speed": "fast""#, "unsupported_parameter"),
        (r#", "inference_geo": "us""#, "unsupported_parameter"),
        (
            r#", "tools": [{"type": "web_search_20260318", "name": "web_search"}]"#,
            "unsupported_tool",
        ),
    ] {
        let reply = messages(
            &r,
            "bob",
            &[],
            &raw_request("claude-haiku-5-5", false, extra),
        )
        .await;
        assert_anthropic_error(&reply, 400, "invalid_request_error", code);
    }
    assert!(r.anthropic.seen().is_empty());
    assert!(r.billing.holds().is_empty());
}

#[tokio::test]
async fn no_credit_is_a_402_claude_code_does_not_retry() {
    let r = rig(&[]).await;
    r.billing.set_balance("user", "acct_bob", 0);
    let reply = messages(&r, "bob", &[], &raw_request("claude-sonnet-5-5", false, "")).await;
    assert_anthropic_error(&reply, 402, "billing_error", "insufficient_credit");
    assert_eq!(reply.headers["x-should-retry"], "false");
    assert!(reply.json()["request_id"].as_str().is_some());
    assert!(r.anthropic.seen().is_empty());
}

#[tokio::test]
async fn a_small_balance_gets_a_lower_max_tokens_instead_of_a_confirmation() {
    let r = rig(&[]).await;
    let full = messages(&r, "bob", &[], &raw_request("claude-sonnet-5-5", false, "")).await;
    assert_eq!(full.status, 200, "{}", full.body);
    let full_hold = r.billing.holds()[0].amount;
    // Room for about a third of the full hold: no confirm_required, a smaller hold.
    r.billing.set_balance("user", "acct_bob", full_hold / 3);
    let reply = messages(&r, "bob", &[], &raw_request("claude-sonnet-5-5", false, "")).await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    let granted: u64 = reply.headers["x-graphrt-max-tokens"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(granted < 32_000, "{granted}");
    assert_eq!(reply.headers["x-graphrt-max-tokens-limited-by"], "balance");
    let sent: Value = serde_json::from_slice(&r.anthropic.seen()[1].body).unwrap();
    assert_eq!(sent["max_tokens"], granted);
}

#[tokio::test]
async fn anthropics_refusal_of_the_request_goes_back_unchanged_and_the_hold_is_released() {
    let r = rig(&[]).await;
    let too_long = json!({"type": "error", "error": {"type": "invalid_request_error",
        "message": "prompt is too long: 1000001 tokens > 1000000 maximum"}, "request_id": "req_x"});
    r.anthropic.set(Upstream::Json(400, too_long.clone()));
    let reply = messages(&r, "bob", &[], &raw_request("claude-haiku-5-5", false, "")).await;
    assert_eq!(reply.status, 400);
    assert_eq!(
        reply.json(),
        too_long,
        "Claude Code reads this wording to compact"
    );
    for _ in 0..100 {
        if r.billing
            .holds()
            .iter()
            .all(|h| h.status == HoldStatus::Released)
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        r.billing
            .holds()
            .iter()
            .all(|h| h.status == HoldStatus::Released)
    );
}

#[tokio::test]
async fn the_routers_own_key_being_refused_is_not_shown_as_the_callers_fault() {
    let r = rig(&[]).await;
    r.anthropic.set(Upstream::Json(
        401,
        json!({"type": "error", "error": {"type": "authentication_error", "message": "invalid x-api-key"}}),
    ));
    let reply = messages(&r, "bob", &[], &raw_request("claude-haiku-5-5", false, "")).await;
    assert_anthropic_error(&reply, 502, "api_error", "provider_unavailable");
    r.anthropic.set(Upstream::Json(
        429,
        json!({"type": "error", "error": {"type": "rate_limit_error", "message": "slow down"}}),
    ));
    let reply = messages(&r, "bob", &[], &raw_request("claude-haiku-5-5", false, "")).await;
    assert_anthropic_error(&reply, 429, "rate_limit_error", "provider_rate_limited");
    assert!(reply.headers.get("retry-after").is_some());
    // A throttle is retried by Claude Code: no x-should-retry: false on it.
    assert!(reply.headers.get("x-should-retry").is_none());
}

#[tokio::test]
async fn a_byok_callers_key_refused_by_anthropic_is_passed_on_as_it_came() {
    let r = rig(&[]).await;
    let refused = json!({"type": "error", "error": {"type": "authentication_error", "message": "invalid x-api-key"}});
    r.anthropic.set(Upstream::Json(401, refused.clone()));
    let reply = messages(
        &r,
        "alice",
        &[],
        &raw_request("claude-haiku-5-5", false, ""),
    )
    .await;
    assert_eq!(reply.status, 401);
    assert_eq!(reply.json(), refused);
    assert!(r.billing.holds().is_empty(), "no credit in its place");
}

#[tokio::test]
async fn one_claude_code_session_keeps_one_platform_key() {
    let r = rig(&[]).await;
    let key = |id: &str| {
        json!({"id": id, "provider": "anthropic", "label": id, "weight": 100,
               "api_key": format!("sk-ant-api03-PLATFORM-{id}-000000"), "endpoint": null,
               "workspace_id": format!("wrkspc_{id}")})
    };
    r.state.health().keys().install(
        KeySet::from_json(
            &json!({"revision": "r1", "keys": [key("k1"), key("k2"), key("k3"), key("k4")]}),
        )
        .unwrap(),
    );
    for _ in 0..6 {
        let reply = messages(&r, "bob", &[], &raw_request("claude-haiku-5-5", false, "")).await;
        assert_eq!(reply.status, 200, "{}", reply.body);
    }
    let used: Vec<(String, String)> = r
        .anthropic
        .seen()
        .iter()
        .map(|s| {
            (
                s.headers["x-api-key"].to_str().unwrap().to_owned(),
                s.headers["anthropic-workspace-id"]
                    .to_str()
                    .unwrap()
                    .to_owned(),
            )
        })
        .collect();
    assert!(used.iter().all(|u| *u == used[0]), "{used:?}");
    assert!(used[0].0.starts_with("sk-ant-api03-PLATFORM-"));
}

// --- the door ------------------------------------------------------------------------------

#[tokio::test]
async fn an_anthropic_or_claude_ai_credential_is_refused_and_never_sent_anywhere() {
    let r = rig(&[]).await;
    let before = *r.collab.calls.lock().unwrap();
    for token in ["sk-ant-oat01-CLAUDE-AI-LOGIN", "sk-ant-api03-SOMEONES-KEY"] {
        let reply = messages(&r, token, &[], &raw_request("claude-haiku-5-5", false, "")).await;
        assert_anthropic_error(
            &reply,
            401,
            "authentication_error",
            "anthropic_credential_refused",
        );
    }
    let mut b = Request::builder()
        .method("POST")
        .uri("/v1/messages")
        .header("x-api-key", "sk-ant-api03-VIA-API-KEY");
    b = b.header("content-type", "application/json");
    let reply = send(
        &r.router,
        b.body(Body::from(raw_request("claude-haiku-5-5", false, "")))
            .unwrap(),
    )
    .await;
    assert_anthropic_error(
        &reply,
        401,
        "authentication_error",
        "anthropic_credential_refused",
    );
    assert_eq!(
        *r.collab.calls.lock().unwrap(),
        before,
        "not even collab saw them"
    );
    assert!(r.anthropic.seen().is_empty());
}

#[tokio::test]
async fn a_missing_token_and_a_grt_key_in_x_api_key_are_told_apart() {
    let r = rig(&[]).await;
    let reply = messages(&r, "", &[], &raw_request("claude-haiku-5-5", false, "")).await;
    assert_anthropic_error(&reply, 401, "authentication_error", "invalid_token");
    let reply = messages(
        &r,
        "",
        &[("x-api-key", "grt_0000")],
        &raw_request("claude-haiku-5-5", false, ""),
    )
    .await;
    assert_anthropic_error(&reply, 401, "authentication_error", "invalid_token");
    assert!(
        reply.json()["error"]["message"]
            .as_str()
            .unwrap()
            .contains("ANTHROPIC_AUTH_TOKEN")
    );
}

#[tokio::test]
async fn only_claude_models_and_no_token_counting_yet() {
    let r = rig(&[]).await;
    let reply = messages(&r, "alice", &[], &raw_request("gpt-5.6-terra", false, "")).await;
    assert_anthropic_error(&reply, 404, "not_found_error", "model_not_found");
    let reply = call(
        &r,
        "/v1/messages/count_tokens",
        "alice",
        &[],
        Some(json!({"model": "claude-haiku-5-5", "messages": []})),
        "POST",
    )
    .await;
    assert_anthropic_error(&reply, 404, "not_found_error", "count_tokens_not_available");
    let reply = messages(&r, "alice", &[], "{not json").await;
    assert_anthropic_error(&reply, 400, "invalid_request_error", "invalid_body");
    assert!(r.anthropic.seen().is_empty());
}

#[tokio::test]
async fn chat_completions_keeps_its_own_error_shape() {
    let r = rig(&[]).await;
    let reply = call(
        &r,
        "/v1/chat/completions",
        "carol",
        &[],
        Some(json!({"model": "nope", "messages": [{"role": "user", "content": "hi"}]})),
        "POST",
    )
    .await;
    assert_eq!(reply.status, 404);
    assert!(reply.json().get("type").is_none(), "{}", reply.body);
}

// --- limits per API key ----------------------------------------------------------------------

/// A `grt_` key of `who`: its id and its secret.
async fn key_of(r: &Rig, who: &str) -> (String, String) {
    let made = call(
        r,
        "/v1/keys",
        who,
        &[],
        Some(json!({"label": "claude code"})),
        "POST",
    )
    .await;
    assert_eq!(made.status, 201, "{}", made.body);
    let v = made.json();
    (
        v["id"].as_str().unwrap().to_owned(),
        v["key"].as_str().unwrap().to_owned(),
    )
}

const C: i64 = 1_000_000;

#[tokio::test]
async fn a_key_and_a_run_are_named_on_the_credit_hold_and_on_the_byok_report() {
    let r = rig(&[]).await;
    let run = [("x-graphrt-run-id", "run_7")];
    let (bob_id, bob_key) = key_of(&r, "bob").await;
    let reply = messages(
        &r,
        &bob_key,
        &run,
        &raw_request("claude-haiku-5-5", false, ""),
    )
    .await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(
        r.billing.holds()[0].api_key_id.as_deref(),
        Some(bob_id.as_str())
    );
    let hold = r
        .billing
        .calls()
        .into_iter()
        .find(|c| c.path == "/v1/holds")
        .expect("a hold was asked");
    assert_eq!(hold.body["run_id"], "run_7");
    let (alice_id, alice_key) = key_of(&r, "alice").await;
    let reply = messages(
        &r,
        &alice_key,
        &run,
        &raw_request("claude-haiku-5-5", false, ""),
    )
    .await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    let usage = r.billing.wait_for_byok_usage(1).await;
    assert_eq!(usage[0].1["api_key_id"], alice_id.as_str());
    assert_eq!(usage[0].1["run_id"], "run_7");
}

#[tokio::test]
async fn a_used_up_key_limit_stops_credit_with_a_429_claude_code_does_not_retry() {
    let r = rig(&[]).await;
    let (id, key) = key_of(&r, "bob").await;
    r.billing.set_key_daily_limit(&id, Some(C), C);
    let reply = messages(&r, &key, &[], &raw_request("claude-haiku-5-5", true, "")).await;
    assert_anthropic_error(&reply, 429, "billing_error", "key_limit_exceeded");
    let e = &reply.json()["error"];
    assert_eq!(e["reason"], "used_up");
    assert_eq!(e["period"], "daily");
    assert_eq!(reply.headers["x-should-retry"], "false");
    assert!(reply.headers.get("retry-after").is_some());
    assert!(r.anthropic.seen().is_empty());
    assert!(r.billing.holds().is_empty());
}

#[tokio::test]
async fn a_used_up_key_limit_stops_byok_too_before_anthropic_is_called() {
    let r = rig(&[]).await;
    let (id, key) = key_of(&r, "alice").await;
    r.billing.set_key_daily_limit(&id, Some(C), C);
    let reply = messages(&r, &key, &[], &raw_request("claude-haiku-5-5", false, "")).await;
    assert_anthropic_error(&reply, 429, "billing_error", "key_limit_exceeded");
    assert_eq!(reply.headers["x-should-retry"], "false");
    assert!(r.anthropic.seen().is_empty());
    // The same key with the caller's own key in the header: stopped as well.
    let reply = messages(
        &r,
        &key,
        &[("x-graphrt-provider-key", "sk-ant-api03-ALICE-OTHER")],
        &raw_request("claude-haiku-5-5", false, ""),
    )
    .await;
    assert_anthropic_error(&reply, 429, "billing_error", "key_limit_exceeded");
    assert!(r.anthropic.seen().is_empty());
}

// --- sampling fields the model refuses -----------------------------------------------------

#[tokio::test]
async fn sampling_fields_a_claude_refuses_are_left_out_and_the_rest_goes_on_as_it_came() {
    let r = rig(&[]).await;
    let own = [("x-graphrt-provider-key", "sk-ant-api03-CAROLS-KEY")];
    // Claude 4.7 and later: temperature, top_p and top_k are all left out.
    let raw = raw_request(
        "claude-opus-5-5",
        false,
        r#", "temperature": 0.3, "top_p": 0.9, "top_k": 40"#,
    );
    let reply = messages(&r, "carol", &own, &raw).await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    let sent: Value = serde_json::from_slice(&r.anthropic.seen()[0].body).unwrap();
    for field in ["temperature", "top_p", "top_k"] {
        assert!(sent.get(field).is_none(), "{field} left out: {sent}");
    }
    let came: Value = serde_json::from_str(&raw).unwrap();
    let mut rest = came.clone();
    for field in ["temperature", "top_p", "top_k"] {
        rest.as_object_mut().unwrap().remove(field);
    }
    assert_eq!(sent, rest, "everything else goes on unchanged");
    // Each value keeps its bytes: the key order and spacing inside the system blocks and the
    // unknown field are as they came.
    let body = String::from_utf8(r.anthropic.seen()[0].body.to_vec()).unwrap();
    assert!(body.contains(r#"{"b":1,"a":2}"#), "{body}");
    assert!(
        body.contains(r#"{"type":"text","text":"You are Claude Code","cache_control":{"type":"ephemeral","ttl":"1h"}}"#),
        "{body}"
    );

    // A model that takes them gets the body byte for byte.
    let raw = raw_request(
        "claude-sonnet-4-5",
        true,
        r#", "temperature": 0.3, "top_k": 40"#,
    );
    let reply = messages(&r, "carol", &own, &raw).await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(r.anthropic.seen()[1].body, Bytes::from(raw));

    // Claude 4.5 and 4.6 take one of temperature and top_p: top_p goes, top_k stays.
    let raw = raw_request(
        "claude-sonnet-4-5",
        false,
        r#", "temperature": 0.3, "top_p": 0.9, "top_k": 40"#,
    );
    let reply = messages(&r, "carol", &own, &raw).await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    let sent: Value = serde_json::from_slice(&r.anthropic.seen()[2].body).unwrap();
    assert_eq!(sent["temperature"], json!(0.3));
    assert!(sent.get("top_p").is_none(), "{sent}");
    assert_eq!(sent["top_k"], json!(40));
}

#[tokio::test]
async fn sampling_fields_are_left_out_on_credit_and_hosted_byok_too() {
    let r = rig(&[]).await;
    // Hosted BYOK (alice) and credit (bob, allowed).
    for (who, n) in [("alice", 0), ("bob", 1)] {
        let raw = raw_request(
            "claude-sonnet-5-5",
            false,
            r#", "temperature": 0, "top_p": 1"#,
        );
        let reply = messages(&r, who, &[], &raw).await;
        assert_eq!(reply.status, 200, "{who}: {}", reply.body);
        let sent: Value = serde_json::from_slice(&r.anthropic.seen()[n].body).unwrap();
        assert!(sent.get("temperature").is_none(), "{who}: {sent}");
        assert!(sent.get("top_p").is_none(), "{who}: {sent}");
    }
}
