#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
//! Hosted BYOK end to end, with no real provider: the person stores a key through the console
//! calls, picks models, and a model call goes to the provider with that key, takes no credit
//! and is reported to billing. Billing is the fake that follows the billing repo.

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use common::billing_fake::{FakeBilling, SERVICE_TOKEN};
use common::fake::{Answer, Fake, sse, start_fake};
use common::*;
use graphrt_router::app::{AppState, app};
use graphrt_router::auth::{AccountVerifier, AuthError, Identity, TeamRole};
use graphrt_router::meter::{BillingMeter, BillingSettings};
use graphrt_router::provider::Registry;
use graphrt_router::provider::anthropic::AnthropicProvider;
use graphrt_router::routing::{Planner, RoutingStore};
use serde_json::{Value, json};

const USER_KEY: &str = "sk-ant-USERS-OWN-KEY-9f3a";
const ROUTER_KEY: &str = "sk-ant-ROUTERS-KEY-0000";
const TEAM: &str = "ws_acme";
const TEAM_KEY: &str = "sk-ant-TEAMS-OWN-KEY-7c1d";
/// The token of the team's Studio server (`team:ws_acme=...`), and one of another team.
const STUDIO: &str = "studio-acme-token-0123456789abcdef";
const STUDIO_OTHER: &str = "studio-other-token-0123456789abcdef";

#[derive(Default)]
struct Collab {
    people: Mutex<HashMap<String, Identity>>,
}

#[async_trait]
impl AccountVerifier for Collab {
    async fn verify(&self, token: &str) -> Result<Identity, AuthError> {
        self.people
            .lock()
            .unwrap()
            .get(token)
            .cloned()
            .ok_or(AuthError::Unauthorized("token_rejected"))
    }

    /// Collab names a workspace only to a member of it.
    async fn workspace_names(&self, token: &str, ids: &[String]) -> HashMap<String, String> {
        let people = self.people.lock().unwrap();
        let Some(who) = people.get(token) else {
            return HashMap::new();
        };
        ids.iter()
            .filter(|id| who.role_in(id).is_some() && id.as_str() == TEAM)
            .map(|id| (id.clone(), "Acme Studio".to_string()))
            .collect()
    }

    /// Collab tells a member who the others are. Here it knows Olga, with a name and an email.
    async fn workspace_members(
        &self,
        token: &str,
        id: &str,
    ) -> HashMap<String, graphrt_router::auth::MemberLabel> {
        let people = self.people.lock().unwrap();
        let member = people
            .get(token)
            .is_some_and(|who| who.role_in(id).is_some());
        if !member || id != TEAM {
            return HashMap::new();
        }
        HashMap::from([(
            "acct_olga".to_string(),
            graphrt_router::auth::MemberLabel {
                name: Some("Olga Putri".into()),
                email: Some("olga@acme.test".into()),
            },
        )])
    }
}

struct Rig {
    router: Router,
    billing: FakeBilling,
    anthropic: Fake,
    gemini: common::http_fake::HttpFake,
}

fn routing() -> Value {
    let p = |i: u64, o: u64| json!({"provider": "anthropic", "input_usd_micro_per_mtok": i, "output_usd_micro_per_mtok": o});
    json!({
        "version": 1,
        "models": {
            "claude-haiku-5-5": p(100_000, 500_000),
            "claude-sonnet-5-5": p(2_000_000, 10_000_000),
            "claude-opus-5-5": p(4_000_000, 20_000_000),
        },
        "tiers": {
            "lite": {"models": ["claude-haiku-5-5"]},
            "standard": {"models": ["claude-sonnet-5-5"]},
            "pro": {"models": ["claude-opus-5-5"]},
        },
        "rules": {"hints": {"extract": "lite", "code": "standard", "analyze": "pro"}},
    })
}

fn reply() -> Value {
    json!({
        "id": "msg_01", "type": "message", "role": "assistant", "model": "claude-haiku-5-5",
        "content": [{"type": "text", "text": "Halo"}], "stop_reason": "end_turn",
        "usage": {"input_tokens": 25, "output_tokens": 9}
    })
}

async fn rig() -> Rig {
    rig_with(&routing()).await
}

async fn rig_with(routing: &Value) -> Rig {
    let billing = FakeBilling::start().await;
    let collab = Arc::new(Collab::default());
    for (token, account) in [("alice", "acct_alice"), ("bob", "acct_bob")] {
        collab.people.lock().unwrap().insert(
            token.to_owned(),
            Identity {
                account_id: account.to_owned(),
                roles: HashMap::new(),
                expires_at: i64::MAX,
                team_scope: None,
            },
        );
    }
    // The team ws_acme: olga owns it, omar operates, vera views, sam is a stranger. otto owns ws_other.
    for (token, account, roles) in [
        ("olga", "acct_olga", vec![(TEAM, TeamRole::Owner)]),
        ("omar", "acct_omar", vec![(TEAM, TeamRole::Operator)]),
        ("vera", "acct_vera", vec![(TEAM, TeamRole::Viewer)]),
        ("sam", "acct_sam", vec![]),
        ("otto", "acct_otto", vec![("ws_other", TeamRole::Owner)]),
    ] {
        collab.people.lock().unwrap().insert(
            token.to_owned(),
            Identity {
                account_id: account.to_owned(),
                roles: roles.into_iter().map(|(t, r)| (t.to_owned(), r)).collect(),
                expires_at: i64::MAX,
                team_scope: None,
            },
        );
    }
    billing.set_balance("team", TEAM, 1_000_000_000_000);
    billing.set_balance("user", "acct_olga", 1_000_000_000_000);
    billing.set_balance("user", "acct_alice", 1_000_000_000_000);
    billing.set_balance("user", "acct_bob", 1_000_000_000_000);
    let (url, anthropic) = start_fake(Answer::Json(reply())).await;
    let provider = AnthropicProvider::new(url, Some(ROUTER_KEY.to_owned())).unwrap();
    let (gemini_url, gemini) = common::http_fake::start(common::http_fake::Answer::Json(json!({
        "responseId": "r", "modelVersion": "gemini-x",
        "candidates": [{"content": {"role": "model", "parts": [
            {"functionCall": {"name": "lookup", "args": {}}, "thoughtSignature": "SIG=="}]},
            "finishReason": "STOP"}],
        "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 2}})))
    .await;
    let registry = Registry::new().with(Arc::new(provider)).with(Arc::new(
        graphrt_router::provider::gemini::GeminiProvider::new(gemini_url, None).unwrap(),
    ));
    let mut settings = BillingSettings::new(&billing.url, SERVICE_TOKEN);
    settings.retry_delay = std::time::Duration::from_millis(5);
    let meter = Arc::new(BillingMeter::new(settings).unwrap());
    let tokens = format!("{TOKEN},team:{TEAM}={STUDIO},team:ws_other={STUDIO_OTHER}");
    let state = AppState::new(
        registry,
        meter,
        &config(&[
            ("ROUTER_SERVICE_TOKENS", &tokens),
            ("ROUTER_CORS_ORIGINS", "https://console.graphrt.com"),
        ]),
    )
    .with_accounts(collab);
    let path = write_routing(&temp_dir(), routing);
    let store = Arc::new(RoutingStore::from_file(&path, state.registry()).unwrap());
    let planner = Planner::new(store, None);
    Rig {
        router: app(state.with_routing(Arc::new(planner))),
        billing,
        anthropic,
        gemini,
    }
}

struct Reply {
    status: StatusCode,
    body: Value,
    text: String,
    headers: HeaderMap,
}

async fn call(
    r: &Rig,
    method: &str,
    uri: &str,
    token: &str,
    extra: &[(&str, &str)],
    body: Option<Value>,
) -> Reply {
    use http_body_util::BodyExt;
    use tower::ServiceExt;
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"));
    for (k, v) in extra {
        b = b.header(*k, *v);
    }
    let req = match body {
        Some(v) => b
            .header("content-type", "application/json")
            .body(Body::from(v.to_string())),
        None => b.body(Body::empty()),
    }
    .unwrap();
    let res = r.router.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    Reply {
        status,
        body: serde_json::from_str(&text).unwrap_or(Value::Null),
        text,
        headers,
    }
}

fn hi(model: &str) -> Value {
    json!({"model": model, "messages": [{"role": "user", "content": "hi"}]})
}

/// Alice stores an Anthropic key, lists models per tier and switches to byok.
async fn alice_byok(r: &Rig) {
    let put = call(
        r,
        "PUT",
        "/v1/byok/keys/anthropic",
        "alice",
        &[],
        Some(json!({"api_key": USER_KEY, "label": "main"})),
    )
    .await;
    assert_eq!(put.status, 200, "{}", put.text);
    let set = call(
        r,
        "PUT",
        "/v1/byok/settings",
        "alice",
        &[],
        Some(json!({
            "mode": "byok",
            "pool": {"lite": ["claude-haiku-5-5"], "standard": ["claude-sonnet-5-5"]}
        })),
    )
    .await;
    assert_eq!(set.status, 200, "{}", set.text);
}

fn sent_keys(r: &Rig) -> Vec<String> {
    r.anthropic
        .seen
        .lock()
        .unwrap()
        .iter()
        .map(|(h, _)| h["x-api-key"].to_str().unwrap().to_owned())
        .collect()
}

fn hold_calls(r: &Rig) -> usize {
    r.billing
        .calls()
        .iter()
        .filter(|c| c.path.contains("/holds"))
        .count()
}

#[tokio::test]
async fn a_stored_key_is_never_shown_again_only_its_last_four() {
    let r = rig().await;
    alice_byok(&r).await;
    let list = call(&r, "GET", "/v1/byok", "alice", &[], None).await;
    assert_eq!(list.status, 200, "{}", list.text);
    assert_eq!(list.body["mode"], "byok");
    assert_eq!(list.body["keys"][0]["provider"], "anthropic");
    assert_eq!(list.body["keys"][0]["last4"], "9f3a");
    assert!(
        !list.text.contains("USERS-OWN-KEY"),
        "the key never comes back"
    );
    assert!(
        list.body["catalog"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["model"] == "claude-haiku-5-5")
    );
    // Another account sees none of it.
    let bob = call(&r, "GET", "/v1/byok", "bob", &[], None).await;
    assert_eq!(bob.body["keys"], json!([]));
    assert_eq!(bob.body["mode"], "credit");
}

#[tokio::test]
async fn a_routed_request_uses_the_persons_key_and_takes_no_credit() {
    let r = rig().await;
    alice_byok(&r).await;
    let res = call(
        &r,
        "POST",
        "/v1/chat/completions",
        "alice",
        &[("x-graphrt-task", "extract"), ("idempotency-key", "req-1")],
        Some(hi("graphrt-auto")),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.text);
    assert_eq!(res.body["choices"][0]["message"]["content"], "Halo");
    assert_eq!(res.headers["x-graphrt-tier"], "lite");
    assert_eq!(res.headers["x-graphrt-byok"], "true");
    assert!(res.headers.get("x-graphrt-balance").is_none());
    assert_eq!(
        sent_keys(&r),
        [USER_KEY],
        "the provider got the person's key, not the router's"
    );
    assert_eq!(hold_calls(&r), 0, "no hold, no token credit");
    let used = r.billing.wait_for_byok_usage(1).await;
    assert_eq!(used.len(), 1);
    assert!(
        used[0].0.starts_with("byok:req_"),
        "the report key is made by the router, not the client's: {}",
        used[0].0
    );
    let u = &used[0].1;
    assert_eq!(u["account_id"], "acct_alice");
    assert_eq!(
        (
            u["model"].as_str(),
            u["route_tier"].as_str(),
            u["tokens_in"].as_u64(),
            u["tokens_out"].as_u64()
        ),
        (Some("claude-haiku-5-5"), Some("lite"), Some(25), Some(9))
    );
    assert_eq!(u["outcome"], "ok");
    // A person's sign in without a browser `Origin`: the Desktop app.
    assert_eq!(u["source"], "desktop");
    assert!(!u.to_string().contains("USERS-OWN-KEY"));
}

#[tokio::test]
async fn the_tier_is_served_from_the_persons_pool_and_an_empty_tier_goes_to_the_nearest_one() {
    let r = rig().await;
    alice_byok(&r).await;
    // The scorer wants pro; the person listed none, so the nearest tier below serves it.
    let pro = call(
        &r,
        "POST",
        "/v1/chat/completions",
        "alice",
        &[("x-graphrt-task", "analyze")],
        Some(hi("graphrt-auto")),
    )
    .await;
    assert_eq!(pro.status, 200, "{}", pro.text);
    assert_eq!(pro.headers["x-graphrt-tier"], "standard");
    let sent = r.anthropic.seen.lock().unwrap().last().unwrap().1.clone();
    assert_eq!(sent["model"], "claude-sonnet-5-5");
}

#[tokio::test]
async fn a_named_model_must_be_in_the_pool() {
    let r = rig().await;
    alice_byok(&r).await;
    let ok = call(
        &r,
        "POST",
        "/v1/chat/completions",
        "alice",
        &[],
        Some(hi("claude-sonnet-5-5")),
    )
    .await;
    assert_eq!(ok.status, 200, "{}", ok.text);
    assert_eq!(sent_keys(&r), [USER_KEY]);
    let before = r.anthropic.seen.lock().unwrap().len();
    let no = call(
        &r,
        "POST",
        "/v1/chat/completions",
        "alice",
        &[],
        Some(hi("claude-opus-5-5")),
    )
    .await;
    assert_eq!(no.status, 404, "{}", no.text);
    assert_eq!(no.body["error"]["code"], "model_not_in_pool");
    assert_eq!(
        r.anthropic.seen.lock().unwrap().len(),
        before,
        "nothing reached the provider"
    );
    assert_eq!(hold_calls(&r), 0);
}

#[tokio::test]
async fn an_account_in_credit_mode_still_pays_with_credit_and_the_router_key() {
    let r = rig().await;
    alice_byok(&r).await;
    let res = call(
        &r,
        "POST",
        "/v1/chat/completions",
        "bob",
        &[],
        Some(hi("claude-haiku-5-5")),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.text);
    assert_eq!(sent_keys(&r), [ROUTER_KEY]);
    assert!(
        hold_calls(&r) >= 1,
        "a normal request is held and committed"
    );
    assert!(res.headers.get("x-graphrt-byok").is_none());
    assert!(r.billing.byok_usage().is_empty());
}

#[tokio::test]
async fn a_person_who_cannot_pay_the_route_fee_gets_402_before_any_provider_call() {
    let r = rig().await;
    alice_byok(&r).await;
    r.billing.set_route_fee(8_000_000, false);
    // The answer billing gave before is remembered for a few seconds; saving settings forgets it.
    alice_byok(&r).await;
    let res = call(
        &r,
        "POST",
        "/v1/chat/completions",
        "alice",
        &[],
        Some(hi("claude-haiku-5-5")),
    )
    .await;
    assert_eq!(res.status, 402, "{}", res.text);
    assert_eq!(res.body["error"]["code"], "insufficient_credit");
    assert_eq!(res.body["error"]["requested_micro"], 8_000_000);
    assert!(r.anthropic.seen.lock().unwrap().is_empty());
    assert!(r.billing.byok_usage().is_empty());
}

#[tokio::test]
async fn a_provider_that_refuses_the_key_is_the_persons_401_and_is_not_charged() {
    let r = rig().await;
    alice_byok(&r).await;
    *r.anthropic.answer.lock().unwrap() = Answer::Status(
        401,
        json!({"error": {"type": "authentication_error", "message": "invalid x-api-key"}}),
        None,
    );
    let res = call(
        &r,
        "POST",
        "/v1/chat/completions",
        "alice",
        &[],
        Some(hi("claude-haiku-5-5")),
    )
    .await;
    assert_eq!(res.status, 401, "{}", res.text);
    assert_eq!(res.body["error"]["code"], "invalid_provider_key");
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(r.billing.byok_usage().is_empty(), "no answer, no route fee");
}

#[tokio::test]
async fn a_stream_is_reported_when_it_ends() {
    let r = rig().await;
    alice_byok(&r).await;
    let events = vec![
        (
            "message_start",
            json!({"type": "message_start", "message": {"id": "msg_1", "model": "claude-haiku-5-5", "usage": {"input_tokens": 25, "output_tokens": 1}}}),
        ),
        (
            "content_block_start",
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        ),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Halo"}}),
        ),
        (
            "content_block_stop",
            json!({"type": "content_block_stop", "index": 0}),
        ),
        (
            "message_delta",
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 7}}),
        ),
        ("message_stop", json!({"type": "message_stop"})),
    ];
    *r.anthropic.answer.lock().unwrap() = Answer::Sse(sse(&events), 64);
    let mut body = hi("claude-haiku-5-5");
    body["stream"] = json!(true);
    let res = call(
        &r,
        "POST",
        "/v1/chat/completions",
        "alice",
        &[("idempotency-key", "stream-1")],
        Some(body),
    )
    .await;
    assert_eq!(res.status, 200);
    assert!(res.text.contains("Halo") && res.text.contains("[DONE]"));
    let used = r.billing.wait_for_byok_usage(1).await;
    assert_eq!(used.len(), 1, "reported once the stream ended");
    assert_eq!(
        (
            used[0].1["tokens_in"].as_u64(),
            used[0].1["tokens_out"].as_u64()
        ),
        (Some(25), Some(7))
    );
    assert_eq!(hold_calls(&r), 0);
}

#[tokio::test]
async fn only_a_signed_in_person_manages_keys_not_a_service_token_or_an_api_key() {
    let r = rig().await;
    for (m, uri, body) in [
        ("GET", "/v1/byok", None),
        (
            "PUT",
            "/v1/byok/keys/anthropic",
            Some(json!({"api_key": USER_KEY})),
        ),
        ("DELETE", "/v1/byok/keys/anthropic", None),
        ("PUT", "/v1/byok/settings", Some(json!({"mode": "credit"}))),
        ("GET", "/v1/usage/summary", None),
    ] {
        let res = call(&r, m, uri, TOKEN, &[], body).await;
        assert_eq!(res.status, 401, "{m} {uri}: {}", res.text);
    }
    let made = call(
        &r,
        "POST",
        "/v1/keys",
        "alice",
        &[],
        Some(json!({"label": "k"})),
    )
    .await;
    let grt = made.body["key"].as_str().unwrap().to_owned();
    let res = call(
        &r,
        "PUT",
        "/v1/byok/keys/anthropic",
        &grt,
        &[],
        Some(json!({"api_key": USER_KEY})),
    )
    .await;
    assert_eq!(
        res.status, 401,
        "a leaked grt_ key cannot replace provider keys: {}",
        res.text
    );
    assert!(r.billing.byok_keys_of("acct_alice").is_empty());
}

fn resolve_proofs(r: &Rig) -> Vec<String> {
    r.billing
        .calls()
        .iter()
        .filter(|c| c.path == "/v1/service/byok/resolve")
        .map(|c| c.key.clone())
        .collect()
}

#[tokio::test]
async fn billing_gets_the_persons_own_credential_with_every_key_resolution() {
    // F13: the service token alone is not enough to read stored keys; billing checks the person's
    // collab token (or `grt_` key) names the account.
    let r = rig().await;
    alice_byok(&r).await;
    let res = call(
        &r,
        "POST",
        "/v1/chat/completions",
        "alice",
        &[("idempotency-key", "req-p1")],
        Some(hi("claude-haiku-5-5")),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.text);
    assert_eq!(resolve_proofs(&r), ["alice"]);
    let made = call(
        &r,
        "POST",
        "/v1/keys",
        "alice",
        &[],
        Some(json!({"label": "k"})),
    )
    .await;
    let grt = made.body["key"].as_str().unwrap().to_owned();
    // The key's own request resolves under its own proof (another account's token is never sent).
    let res = call(
        &r,
        "POST",
        "/v1/chat/completions",
        &grt,
        &[("x-graphrt-user", "acct_bob")],
        Some(hi("claude-haiku-5-5")),
    )
    .await;
    assert_ne!(res.status, 200);
    assert!(
        resolve_proofs(&r).iter().all(|p| p == "alice" || *p == grt),
        "only the caller's credential is ever sent"
    );
}

#[tokio::test]
async fn an_api_key_uses_the_account_byok_setup() {
    let r = rig().await;
    alice_byok(&r).await;
    let made = call(
        &r,
        "POST",
        "/v1/keys",
        "alice",
        &[],
        Some(json!({"label": "k"})),
    )
    .await;
    let grt = made.body["key"].as_str().unwrap().to_owned();
    let res = call(
        &r,
        "POST",
        "/v1/chat/completions",
        &grt,
        &[],
        Some(hi("claude-haiku-5-5")),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.text);
    assert_eq!(sent_keys(&r), [USER_KEY]);
    assert_eq!(hold_calls(&r), 0);
}

#[tokio::test]
async fn bad_keys_models_and_addresses_are_refused_before_billing() {
    let r = rig().await;
    let put = |provider: &str, body: Value| {
        let uri = format!("/v1/byok/keys/{provider}");
        let r = &r;
        async move { call(r, "PUT", &uri, "alice", &[], Some(body)).await }
    };
    for (provider, body, code) in [
        ("mistral", json!({"api_key": USER_KEY}), "unknown_provider"),
        (
            "anthropic",
            json!({"api_key": "short"}),
            "invalid_provider_key",
        ),
        (
            "anthropic",
            json!({"api_key": "Bearer sk-ant-abcdefgh"}),
            "invalid_provider_key",
        ),
        (
            "anthropic",
            json!({"api_key": USER_KEY, "endpoint": "https://x.openai.azure.com"}),
            "invalid_endpoint",
        ),
        ("azure", json!({"api_key": USER_KEY}), "invalid_endpoint"),
        (
            "azure",
            json!({"api_key": USER_KEY, "endpoint": "https://169.254.169.254"}),
            "invalid_endpoint",
        ),
        (
            "azure",
            json!({"api_key": USER_KEY, "endpoint": "https://evil.example.com/x.openai.azure.com"}),
            "invalid_endpoint",
        ),
        (
            "anthropic",
            json!({"api_key": USER_KEY, "label": "x".repeat(81)}),
            "invalid_label",
        ),
    ] {
        let res = put(provider, body).await;
        assert_eq!(res.status, 400, "{provider}: {}", res.text);
        assert_eq!(res.body["error"]["code"], code, "{provider}");
    }
    assert!(
        r.billing.byok_keys_of("acct_alice").is_empty(),
        "nothing reached billing"
    );
    let ok = put(
        "azure",
        json!({"api_key": USER_KEY, "endpoint": "https://My-Res.openai.azure.com/"}),
    )
    .await;
    assert_eq!(ok.status, 200, "{}", ok.text);
    assert_eq!(
        r.billing.byok_keys_of("acct_alice")[0].2.as_deref(),
        Some("https://my-res.openai.azure.com")
    );
    // Models: unknown model, unknown tier, and byok without the key of the model's provider.
    for (mode, pool, code) in [
        ("byok", json!({"lite": ["gpt-9-secret"]}), "invalid_pool"),
        (
            "byok",
            json!({"ultra": ["claude-haiku-5-5"]}),
            "invalid_pool",
        ),
        (
            "byok",
            json!({"lite": ["claude-haiku-5-5"]}),
            "byok_key_missing",
        ),
        ("sometimes", json!({}), "invalid_mode"),
    ] {
        let res = call(
            &r,
            "PUT",
            "/v1/byok/settings",
            "alice",
            &[],
            Some(json!({"mode": mode, "pool": pool})),
        )
        .await;
        assert_eq!(res.status, 400, "{pool}: {}", res.text);
        assert_eq!(res.body["error"]["code"], code, "{pool}");
    }
}

#[tokio::test]
async fn deleting_a_key_and_the_summary() {
    let r = rig().await;
    alice_byok(&r).await;
    let gone = call(&r, "DELETE", "/v1/byok/keys/anthropic", "alice", &[], None).await;
    assert_eq!(gone.status, 204);
    let again = call(&r, "DELETE", "/v1/byok/keys/anthropic", "alice", &[], None).await;
    assert_eq!(again.status, 404);
    // Back to credit: a normal request is held again, and the router key is used.
    let res = call(
        &r,
        "POST",
        "/v1/chat/completions",
        "alice",
        &[],
        Some(hi("claude-haiku-5-5")),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.text);
    assert_eq!(sent_keys(&r), [ROUTER_KEY]);
    let sum = call(&r, "GET", "/v1/usage/summary?days=7", "alice", &[], None).await;
    assert_eq!(sum.status, 200, "{}", sum.text);
    assert_eq!(sum.body["days"].as_array().unwrap().len(), 7);
    let bad = call(&r, "GET", "/v1/usage/summary?days=0", "alice", &[], None).await;
    assert_eq!(bad.status, 400);
}

#[tokio::test]
async fn the_key_is_in_no_response() {
    let r = rig().await;
    alice_byok(&r).await;
    let mut seen = Vec::new();
    for (m, uri, body) in [
        ("GET", "/v1/byok", None),
        ("POST", "/v1/chat/completions", Some(hi("claude-haiku-5-5"))),
        (
            "PUT",
            "/v1/byok/keys/anthropic",
            Some(json!({"api_key": "x"})),
        ),
    ] {
        seen.push(call(&r, m, uri, "alice", &[], body).await.text);
    }
    assert!(seen.iter().all(|t| !t.contains("USERS-OWN-KEY")));
}

#[tokio::test]
async fn an_anthropic_key_that_is_not_scoped_sends_the_persons_workspace_and_only_theirs() {
    let r = rig().await;
    let put = call(
        &r,
        "PUT",
        "/v1/byok/keys/anthropic",
        "alice",
        &[],
        Some(json!({"api_key": USER_KEY, "workspace_id": "wrkspc_01Abc"})),
    )
    .await;
    assert_eq!(put.status, 200, "{}", put.text);
    assert_eq!(put.body["workspace_id"], "wrkspc_01Abc");
    let set = call(
        &r,
        "PUT",
        "/v1/byok/settings",
        "alice",
        &[],
        Some(json!({"mode": "byok", "pool": {"lite": ["claude-haiku-5-5"]}})),
    )
    .await;
    assert_eq!(set.status, 200, "{}", set.text);
    let res = call(
        &r,
        "POST",
        "/v1/chat/completions",
        "alice",
        &[],
        Some(hi("claude-haiku-5-5")),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.text);
    let seen = r.anthropic.seen.lock().unwrap();
    assert_eq!(seen[0].0["anthropic-workspace-id"], "wrkspc_01Abc");
    assert_eq!(seen[0].0["x-api-key"], USER_KEY);
}

#[tokio::test]
async fn a_workspace_id_is_refused_for_other_providers_and_when_it_is_not_plain() {
    let r = rig().await;
    for (provider, ws) in [
        ("openai", "wrkspc_01Abc"),
        ("anthropic", "has space"),
        ("anthropic", "a/b"),
    ] {
        let res = call(
            &r,
            "PUT",
            &format!("/v1/byok/keys/{provider}"),
            "alice",
            &[],
            Some(json!({"api_key": USER_KEY, "workspace_id": ws})),
        )
        .await;
        assert_eq!(res.status, 400, "{provider} {ws}: {}", res.text);
        assert_eq!(res.body["error"]["code"], "invalid_workspace");
    }
    assert!(r.billing.byok_keys_of("acct_alice").is_empty());
}

#[tokio::test]
async fn a_billing_without_the_byok_calls_leaves_every_account_in_credit_mode() {
    // The fake answers 404 to an unknown path, as an older billing does.
    let r = rig().await;
    r.billing.hide_byok();
    let res = call(
        &r,
        "POST",
        "/v1/chat/completions",
        "bob",
        &[],
        Some(hi("claude-haiku-5-5")),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.text);
    assert_eq!(sent_keys(&r), [ROUTER_KEY]);
    assert!(hold_calls(&r) >= 1);
}

// ---------------------------------------------------------------- team wallets

fn team(extra: &[(&'static str, &'static str)]) -> Vec<(&'static str, &'static str)> {
    let mut v = vec![("x-graphrt-team", TEAM)];
    v.extend_from_slice(extra);
    v
}

/// The owner of the team stores a key and chooses the models, through the console calls.
async fn team_byok(r: &Rig) {
    let put = call(
        r,
        "PUT",
        "/v1/byok/keys/anthropic",
        "olga",
        &team(&[]),
        Some(json!({"api_key": TEAM_KEY, "label": "team key"})),
    )
    .await;
    assert_eq!(put.status, 200, "{}", put.text);
    let set = call(
        r,
        "PUT",
        "/v1/byok/settings",
        "olga",
        &team(&[]),
        Some(json!({"mode": "byok", "pool": {"lite": ["claude-haiku-5-5"]}})),
    )
    .await;
    assert_eq!(set.status, 200, "{}", set.text);
}

#[tokio::test]
async fn only_the_owner_changes_the_team_setup_everyone_else_reads_it() {
    let r = rig().await;
    team_byok(&r).await;
    let key = || Some(json!({"api_key": "sk-ant-NOT-ALLOWED-0000", "label": "x"}));
    let settings = || Some(json!({"mode": "credit", "pool": {}}));
    for who in ["omar", "vera"] {
        let put = call(&r, "PUT", "/v1/byok/keys/anthropic", who, &team(&[]), key()).await;
        assert_eq!(put.status, 403, "{who} {}", put.text);
        assert_eq!(put.body["error"]["code"], "forbidden_role");
        let set = call(&r, "PUT", "/v1/byok/settings", who, &team(&[]), settings()).await;
        assert_eq!(set.status, 403, "{who}");
        let del = call(
            &r,
            "DELETE",
            "/v1/byok/keys/anthropic",
            who,
            &team(&[]),
            None,
        )
        .await;
        assert_eq!(del.status, 403, "{who}");
    }
    // A stranger does not even learn that the team exists.
    let put = call(
        &r,
        "PUT",
        "/v1/byok/keys/anthropic",
        "sam",
        &team(&[]),
        key(),
    )
    .await;
    assert_eq!(put.status, 404);
    let read = call(&r, "GET", "/v1/byok", "sam", &team(&[]), None).await;
    assert_eq!(read.status, 404);
    // The refused calls changed nothing: the team still has the owner's key and mode.
    assert_eq!(r.billing.byok_keys_of_team(TEAM).len(), 1);
    assert_eq!(r.billing.byok_keys_of_team(TEAM)[0].1, TEAM_KEY);
    // Members read the page, last 4 only, and are told they cannot manage it.
    for (who, manage) in [("olga", true), ("omar", false), ("vera", false)] {
        let page = call(&r, "GET", "/v1/byok", who, &team(&[]), None).await;
        assert_eq!(page.status, 200, "{who} {}", page.text);
        assert_eq!(page.body["mode"], "byok");
        assert_eq!(page.body["keys"][0]["last4"], "7c1d");
        assert_eq!(page.body["can_manage"], manage, "{who}");
        assert_eq!(page.body["team_id"], TEAM);
        assert!(!page.text.contains("TEAMS-OWN-KEY"));
    }
    // Their own page is their own: nothing of the team shows there.
    let mine = call(&r, "GET", "/v1/byok", "olga", &[], None).await;
    assert_eq!(mine.body["keys"], json!([]));
    assert_eq!(mine.body["mode"], "credit");
    assert_eq!(mine.body["can_manage"], true);
    // The owner's own token went along to billing, so billing could check the role itself.
    let sent: Vec<_> = r
        .billing
        .calls()
        .into_iter()
        .filter(|c| c.path == "/v1/service/byok/keys" || c.path == "/v1/service/byok/settings")
        .collect();
    assert!(!sent.is_empty() && sent.iter().all(|c| c.key == "olga"));
}

#[tokio::test]
async fn the_teams_server_token_uses_the_teams_key_and_the_member_is_recorded() {
    let r = rig().await;
    team_byok(&r).await;
    let res = call(
        &r,
        "POST",
        "/v1/chat/completions",
        STUDIO,
        &team(&[
            ("x-graphrt-actor", "acct_omar"),
            ("x-graphrt-task", "extract"),
        ]),
        Some(hi("graphrt-auto")),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.text);
    assert_eq!(res.headers["x-graphrt-byok"], "true");
    assert_eq!(
        sent_keys(&r),
        [TEAM_KEY],
        "the team's key, not the router's"
    );
    assert_eq!(hold_calls(&r), 0, "no hold on the team wallet");
    let used = r.billing.wait_for_byok_usage(1).await;
    assert_eq!(used[0].1["team_id"], TEAM);
    assert_eq!(
        used[0].1["account_id"], "acct_omar",
        "the member is the actor"
    );
    // Billing was shown the team's own token as proof, never a person's.
    let resolves: Vec<_> = r
        .billing
        .calls()
        .into_iter()
        .filter(|c| c.path == "/v1/service/byok/resolve")
        .collect();
    assert_eq!(resolves.len(), 1);
    assert_eq!(resolves[0].key, STUDIO);
    assert_eq!(resolves[0].body["team_id"], TEAM);
    assert!(!res.text.contains("TEAMS-OWN-KEY"));
}

#[tokio::test]
async fn a_token_bound_to_no_team_never_reads_a_teams_keys() {
    let r = rig().await;
    team_byok(&r).await;
    // The plain service token names the team and an actor, as before BYOK: it pays with credit.
    let res = call(
        &r,
        "POST",
        "/v1/chat/completions",
        TOKEN,
        &team(&[
            ("x-graphrt-actor", "acct_omar"),
            ("x-graphrt-task", "extract"),
        ]),
        Some(hi("graphrt-auto")),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.text);
    assert!(res.headers.get("x-graphrt-byok").is_none());
    assert_eq!(sent_keys(&r), [ROUTER_KEY]);
    assert!(hold_calls(&r) > 0);
    assert!(
        r.billing
            .calls()
            .iter()
            .all(|c| c.path != "/v1/service/byok/resolve")
    );
    // Another team's token cannot name this team at all.
    let other = call(
        &r,
        "POST",
        "/v1/chat/completions",
        STUDIO_OTHER,
        &team(&[("x-graphrt-actor", "acct_omar")]),
        Some(hi("graphrt-auto")),
    )
    .await;
    assert_eq!(other.status, 403);
    assert_eq!(sent_keys(&r).len(), 1);
}

#[tokio::test]
async fn an_operator_uses_the_team_key_a_viewer_and_a_stranger_do_not() {
    let r = rig().await;
    team_byok(&r).await;
    let ask = |who: &'static str| {
        let r = &r;
        async move {
            call(
                r,
                "POST",
                "/v1/chat/completions",
                who,
                &team(&[("x-graphrt-task", "extract")]),
                Some(hi("graphrt-auto")),
            )
            .await
        }
    };
    let owner = ask("olga").await;
    assert_eq!(owner.status, 200, "{}", owner.text);
    let operator = ask("omar").await;
    assert_eq!(operator.status, 200, "{}", operator.text);
    assert_eq!(operator.headers["x-graphrt-byok"], "true");
    let viewer = ask("vera").await;
    assert_eq!(viewer.status, 403);
    assert_eq!(viewer.body["error"]["code"], "viewer_cannot_call_models");
    let stranger = ask("sam").await;
    assert_eq!(stranger.status, 404);
    assert_eq!(sent_keys(&r), [TEAM_KEY, TEAM_KEY]);
    // Each member shows their own token as proof; the viewer and stranger never got that far.
    let proofs: Vec<String> = r
        .billing
        .calls()
        .into_iter()
        .filter(|c| c.path == "/v1/service/byok/resolve")
        .map(|c| c.key)
        .collect();
    assert!(!proofs.iter().any(|p| p == "vera" || p == "sam"));
    let used = r.billing.wait_for_byok_usage(2).await;
    let mut actors: Vec<_> = used
        .iter()
        .map(|u| u.1["account_id"].as_str().unwrap().to_owned())
        .collect();
    actors.sort();
    assert_eq!(actors, ["acct_olga", "acct_omar"]);
    // The owner's own, personal requests do not use the team's key.
    let own = call(
        &r,
        "POST",
        "/v1/chat/completions",
        "olga",
        &[("x-graphrt-task", "extract")],
        Some(hi("graphrt-auto")),
    )
    .await;
    assert_eq!(own.status, 200);
    assert!(own.headers.get("x-graphrt-byok").is_none());
}

#[tokio::test]
async fn teams_are_listed_with_the_role_and_the_usage_is_not_for_viewers() {
    let r = rig().await;
    let list = call(&r, "GET", "/v1/teams", "omar", &[], None).await;
    assert_eq!(list.status, 200, "{}", list.text);
    assert_eq!(
        list.body["teams"],
        json!([{"team_id": TEAM, "name": "Acme Studio", "role": "operator", "can_manage": false, "can_use": true}])
    );
    let none = call(&r, "GET", "/v1/teams", "sam", &[], None).await;
    assert_eq!(none.body["teams"], json!([]));
    // An API key or a service token has no teams of its own.
    assert_eq!(
        call(&r, "GET", "/v1/teams", TOKEN, &[], None).await.status,
        401
    );
    let op = call(
        &r,
        "GET",
        "/v1/usage/summary?days=3",
        "omar",
        &team(&[]),
        None,
    )
    .await;
    assert_eq!(op.status, 200, "{}", op.text);
    // Each member carries what collab says of them; one collab does not know keeps nulls.
    assert_eq!(
        op.body["members"],
        json!([
            {"actor": "acct_olga", "requests": 9, "byok_requests": 9, "tokens": 4000, "charged_micro": 0,
             "name": "Olga Putri", "email": "olga@acme.test"},
            {"actor": "acct_gone", "requests": 1, "byok_requests": 1, "tokens": 10, "charged_micro": 0,
             "name": null, "email": null},
        ])
    );
    // A person's own summary has no members and asks collab nothing.
    let own = call(&r, "GET", "/v1/usage/summary?days=3", "omar", &[], None).await;
    assert_eq!(own.status, 200, "{}", own.text);
    assert!(own.body["members"].is_null());
    let viewer = call(
        &r,
        "GET",
        "/v1/usage/summary?days=3",
        "vera",
        &team(&[]),
        None,
    )
    .await;
    assert_eq!(viewer.status, 403);
    let stranger = call(
        &r,
        "GET",
        "/v1/usage/summary?days=3",
        "sam",
        &team(&[]),
        None,
    )
    .await;
    assert_eq!(stranger.status, 404);
}

#[tokio::test]
async fn a_browser_may_send_the_team_header() {
    let r = rig().await;
    let res = call(
        &r,
        "OPTIONS",
        "/v1/byok",
        "olga",
        &[
            ("origin", "https://console.graphrt.com"),
            ("access-control-request-method", "PUT"),
        ],
        None,
    )
    .await;
    let allowed = res
        .headers
        .get("access-control-allow-headers")
        .map(|v| v.to_str().unwrap_or_default().to_owned())
        .unwrap_or_default();
    assert!(allowed.contains("x-graphrt-team"), "{allowed}");
}

// ---------------------------------------------------------------- API keys of a team

/// A member makes an API key of the team (`x-graphrt-team`). Returns the secret and the id.
async fn team_api_key(r: &Rig, who: &str, label: &str) -> (String, String) {
    let made = call(
        r,
        "POST",
        "/v1/keys",
        who,
        &team(&[]),
        Some(json!({ "label": label })),
    )
    .await;
    assert_eq!(made.status, 201, "{}", made.text);
    assert_eq!(made.body["account_id"], format!("team:{TEAM}"));
    (
        made.body["key"].as_str().unwrap().to_owned(),
        made.body["id"].as_str().unwrap().to_owned(),
    )
}

fn holds(r: &Rig) -> Vec<Value> {
    r.billing
        .calls()
        .into_iter()
        .filter(|c| c.path == "/v1/holds")
        .map(|c| c.body)
        .collect()
}

#[tokio::test]
async fn owner_and_operator_manage_the_teams_api_keys_a_viewer_reads_a_stranger_sees_no_team() {
    let r = rig().await;
    let (olga_secret, olga_key) = team_api_key(&r, "olga", "ci").await;
    let (_, omar_key) = team_api_key(&r, "omar", "server").await;
    // Billing was shown each person's own token, so it can check the role itself.
    let proofs: Vec<String> = r
        .billing
        .calls()
        .into_iter()
        .filter(|c| c.path == "/v1/service/keys")
        .map(|c| c.key)
        .collect();
    assert_eq!(proofs, ["olga", "omar"]);
    assert_eq!(
        r.billing.keys(),
        [
            (format!("team:{TEAM}"), Some("acct_olga".to_owned()), false),
            (format!("team:{TEAM}"), Some("acct_omar".to_owned()), false),
        ]
    );

    // A viewer makes and revokes nothing; the router refuses before billing hears of it.
    let before = r.billing.calls().len();
    let made = call(
        &r,
        "POST",
        "/v1/keys",
        "vera",
        &team(&[]),
        Some(json!({ "label": "mine" })),
    )
    .await;
    assert_eq!(made.status, 403, "{}", made.text);
    assert_eq!(made.body["error"]["code"], "forbidden_role");
    let revoked = call(
        &r,
        "DELETE",
        &format!("/v1/keys/{olga_key}"),
        "vera",
        &team(&[]),
        None,
    )
    .await;
    assert_eq!(revoked.status, 403);
    assert_eq!(revoked.body["error"]["code"], "forbidden_role");
    assert_eq!(r.billing.calls().len(), before);
    assert_eq!(r.billing.keys().len(), 2);

    // But a viewer reads the list: no secret, and told it is read only.
    let seen = call(&r, "GET", "/v1/keys", "vera", &team(&[]), None).await;
    assert_eq!(seen.status, 200, "{}", seen.text);
    assert_eq!(seen.body["team_id"], TEAM);
    assert_eq!(seen.body["role"], "viewer");
    assert_eq!(seen.body["can_manage"], false);
    let keys = seen.body["keys"].as_array().unwrap();
    assert_eq!(keys.len(), 2);
    assert!(!seen.text.contains(&olga_secret));
    // Who made each key, with the name collab has (Olga) or nulls (Omar, whom it does not tell about).
    let by = |maker: &str| {
        keys.iter()
            .find(|k| k["created_by"] == maker)
            .cloned()
            .unwrap()
    };
    assert_eq!(by("acct_olga")["created_by_name"], "Olga Putri");
    assert_eq!(by("acct_olga")["created_by_email"], "olga@acme.test");
    assert!(by("acct_omar")["created_by_name"].is_null());
    for who in ["olga", "omar"] {
        let page = call(&r, "GET", "/v1/keys", who, &team(&[]), None).await;
        assert_eq!(page.body["can_manage"], true, "{who}");
    }

    // Outside the team there is no team: a stranger, the owner of another team, and nobody's
    // API key manages anything.
    for who in ["sam", "otto"] {
        for (method, uri, body) in [
            ("GET", "/v1/keys".to_owned(), None),
            ("POST", "/v1/keys".to_owned(), Some(json!({ "label": "x" }))),
            ("DELETE", format!("/v1/keys/{olga_key}"), None),
        ] {
            let res = call(&r, method, &uri, who, &team(&[]), body).await;
            assert_eq!(res.status, 404, "{who} {method}: {}", res.text);
        }
    }
    let with_key = call(&r, "GET", "/v1/keys", &olga_secret, &team(&[]), None).await;
    assert_eq!(with_key.status, 401);
    assert_eq!(r.billing.keys().len(), 2);

    // The keys are the team's: the operator revokes the one the owner made.
    let gone = call(
        &r,
        "DELETE",
        &format!("/v1/keys/{olga_key}"),
        "omar",
        &team(&[]),
        None,
    )
    .await;
    assert_eq!(gone.status, 204, "{}", gone.text);
    assert!(r.billing.keys()[0].2, "revoked");

    // A person's own list is their own: no team key in it, and it stays theirs to manage.
    let mine = call(&r, "GET", "/v1/keys", "omar", &[], None).await;
    assert_eq!(mine.status, 200);
    assert_eq!(mine.body["keys"], json!([]));
    assert!(mine.body["team_id"].is_null());
    assert_eq!(mine.body["can_manage"], true);
    // And a team key cannot be revoked as a personal one.
    let as_own = call(
        &r,
        "DELETE",
        &format!("/v1/keys/{omar_key}"),
        "omar",
        &[],
        None,
    )
    .await;
    assert_eq!(as_own.status, 404);
    assert!(!r.billing.keys()[1].2);
}

#[tokio::test]
async fn a_team_key_spends_the_team_wallet_and_names_the_member_who_made_it() {
    let r = rig().await;
    let (key, id) = team_api_key(&r, "omar", "server").await;
    let team_before = r.billing.available("team", TEAM);

    // No header at all: the key says which wallet.
    let res = call(
        &r,
        "POST",
        "/v1/chat/completions",
        &key,
        &[],
        Some(hi("claude-haiku-5-5")),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.text);
    let held = holds(&r);
    assert_eq!(held.len(), 1);
    assert_eq!(held[0]["owner_kind"], "team");
    assert_eq!(held[0]["owner_ref"], TEAM);
    assert_eq!(held[0]["actor_account_id"], "acct_omar");
    assert!(
        r.billing.available("team", TEAM) < team_before,
        "the team paid"
    );
    assert_eq!(
        r.billing.balance("user", "acct_omar"),
        0,
        "the member who made the key paid nothing"
    );

    // Naming its own team is fine; another team, or a person, is refused before billing.
    let same = call(
        &r,
        "POST",
        "/v1/chat/completions",
        &key,
        &team(&[]),
        Some(hi("claude-haiku-5-5")),
    )
    .await;
    assert_eq!(same.status, 200, "{}", same.text);
    for (header, code) in [
        (("x-graphrt-team", "ws_other"), "ambiguous_team"),
        (("x-graphrt-user", "acct_omar"), "ambiguous_owner"),
    ] {
        let no = call(
            &r,
            "POST",
            "/v1/chat/completions",
            &key,
            &[header],
            Some(hi("claude-haiku-5-5")),
        )
        .await;
        assert_eq!(no.status, 400, "{}", no.text);
        assert_eq!(no.body["error"]["code"], code);
    }
    assert_eq!(holds(&r).len(), 2);

    // The key reads the team wallet, never the personal wallet of its maker.
    let wallet = call(&r, "GET", "/v1/wallet", &key, &[], None).await;
    assert_eq!(wallet.status, 200, "{}", wallet.text);
    assert!(wallet.body["personal"].is_null());
    assert_eq!(wallet.body["team"]["team_id"], TEAM);
    assert_eq!(wallet.body["team"]["can_top_up"], false);
    // It manages nothing and reads nobody's pages: no keys, no provider keys, no usage list.
    for (method, uri) in [
        ("GET", "/v1/keys"),
        ("POST", "/v1/keys"),
        ("GET", "/v1/byok"),
        ("GET", "/v1/usage"),
    ] {
        let no = call(&r, method, uri, &key, &[], Some(json!({ "label": "x" }))).await;
        assert_eq!(no.status, 401, "{method} {uri}: {}", no.text);
    }

    // Revoked by the owner, it stops at once on this router.
    let gone = call(
        &r,
        "DELETE",
        &format!("/v1/keys/{id}"),
        "olga",
        &team(&[]),
        None,
    )
    .await;
    assert_eq!(gone.status, 204);
    let after = call(
        &r,
        "POST",
        "/v1/chat/completions",
        &key,
        &[],
        Some(hi("claude-haiku-5-5")),
    )
    .await;
    assert_eq!(after.status, 401);
    assert_eq!(after.body["error"]["code"], "invalid_api_key");
}

#[tokio::test]
async fn a_team_key_uses_the_teams_provider_keys_and_the_route_fee_is_the_teams() {
    let r = rig().await;
    team_byok(&r).await;
    let (key, _) = team_api_key(&r, "omar", "server").await;
    let res = call(
        &r,
        "POST",
        "/v1/chat/completions",
        &key,
        &[("x-graphrt-task", "extract")],
        Some(hi("graphrt-auto")),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.text);
    assert_eq!(res.headers["x-graphrt-byok"], "true");
    assert_eq!(sent_keys(&r), [TEAM_KEY], "the team's provider key");
    assert_eq!(hold_calls(&r), 0, "no hold: the route fee only");
    // The route fee (the team's free requests first) is reported for the team, with the maker
    // of the key as the member.
    let used = r.billing.wait_for_byok_usage(1).await;
    assert_eq!(used[0].1["team_id"], TEAM);
    assert_eq!(used[0].1["account_id"], "acct_omar");
    // The proof billing was shown is the team key itself.
    let resolves: Vec<_> = r
        .billing
        .calls()
        .into_iter()
        .filter(|c| c.path == "/v1/service/byok/resolve")
        .collect();
    assert_eq!(resolves.len(), 1);
    assert_eq!(resolves[0].key, key);
    assert_eq!(resolves[0].body["team_id"], TEAM);
    assert_eq!(resolves[0].body["account_id"], "acct_omar");
    assert!(!res.text.contains("TEAMS-OWN-KEY"));
}

#[tokio::test]
async fn a_personal_key_is_what_it_was() {
    let r = rig().await;
    team_api_key(&r, "olga", "team").await;
    let made = call(
        &r,
        "POST",
        "/v1/keys",
        "olga",
        &[],
        Some(json!({ "label": "laptop" })),
    )
    .await;
    assert_eq!(made.status, 201, "{}", made.text);
    assert_eq!(made.body["account_id"], "acct_olga");
    let key = made.body["key"].as_str().unwrap().to_owned();
    let res = call(
        &r,
        "POST",
        "/v1/chat/completions",
        &key,
        &[],
        Some(hi("claude-haiku-5-5")),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.text);
    let held = holds(&r);
    assert_eq!(held[0]["owner_kind"], "user");
    assert_eq!(held[0]["owner_ref"], "acct_olga");
    // Even the owner's personal key has no team: the team wallet is not its to spend.
    let no = call(
        &r,
        "POST",
        "/v1/chat/completions",
        &key,
        &team(&[]),
        Some(hi("claude-haiku-5-5")),
    )
    .await;
    assert_eq!(no.status, 404, "{}", no.text);
    assert_eq!(holds(&r).len(), 1);
    let wallet = call(&r, "GET", "/v1/wallet", &key, &[], None).await;
    assert!(wallet.body["personal"].is_object());
    assert!(wallet.body["team"].is_null());
}

#[tokio::test]
async fn the_teams_limit_of_ten_keys_is_billings_and_is_relayed() {
    let r = rig().await;
    for n in 0..10 {
        let who = if n % 2 == 0 { "olga" } else { "omar" };
        team_api_key(&r, who, &format!("k{n}")).await;
    }
    let over = call(
        &r,
        "POST",
        "/v1/keys",
        "olga",
        &team(&[]),
        Some(json!({ "label": "eleven" })),
    )
    .await;
    assert_eq!(over.status, 400, "{}", over.text);
    // Olga's own keys are counted apart.
    let own = call(
        &r,
        "POST",
        "/v1/keys",
        "olga",
        &[],
        Some(json!({ "label": "laptop" })),
    )
    .await;
    assert_eq!(own.status, 201, "{}", own.text);
}

#[tokio::test]
async fn a_billing_without_team_keys_never_passes_a_personal_key_for_the_teams() {
    let r = rig().await;
    r.billing.forget_team_keys();
    let made = call(
        &r,
        "POST",
        "/v1/keys",
        "olga",
        &team(&[]),
        Some(json!({ "label": "ci" })),
    )
    .await;
    assert_eq!(made.status, 503, "{}", made.text);
    assert_eq!(made.body["error"]["code"], "team_keys_not_available");
    assert!(!made.text.contains("grt_"), "the secret is not handed out");
    // What that billing made was a personal key of Olga: it is revoked again.
    assert_eq!(r.billing.keys(), [("acct_olga".to_owned(), None, true)]);
    // And her own keys are not shown as the team's.
    let list = call(&r, "GET", "/v1/keys", "olga", &team(&[]), None).await;
    assert_eq!(list.status, 503, "{}", list.text);
}

/// Billing answers 503 `wallet_busy` when one wallet has too many requests at once (billing
/// 0.1.14). The BYOK record of a request that already ran is sent again with the same idempotency
/// key, as a commit is, and billing records it once.
#[tokio::test]
async fn a_byok_record_turned_away_with_503_is_sent_again_with_the_same_key() {
    for apply_first in [false, true] {
        let r = rig().await;
        alice_byok(&r).await;
        r.billing
            .fail("/v1/service/byok/usage", 2, 503, apply_first);
        let res = call(
            &r,
            "POST",
            "/v1/chat/completions",
            "alice",
            &[
                ("x-graphrt-task", "extract"),
                ("idempotency-key", "req-busy"),
            ],
            Some(hi("graphrt-auto")),
        )
        .await;
        assert_eq!(res.status, 200, "{}", res.text);
        let used = r.billing.wait_for_byok_usage(1).await;
        assert_eq!(used.len(), 1, "recorded once (apply_first {apply_first})");
        for _ in 0..50 {
            if r.billing.byok_usage_calls() >= 3 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(
            r.billing.byok_usage_calls(),
            3,
            "two 503 answers, then the third try (apply_first {apply_first})"
        );
    }
}

fn forced(model: &str) -> Value {
    json!({
        "model": model,
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [{"type": "function", "function": {"name": "lookup", "parameters": {"type": "object"}}}],
        "tool_choice": "required",
        "temperature": 0.2
    })
}

#[tokio::test]
async fn a_forced_tool_skips_the_persons_claude_that_refuses_it_for_the_nearest_tier_that_takes_it()
{
    let r = rig().await;
    alice_byok(&r).await;
    // standard is Sonnet 5.5 only, which refuses a forced tool. pro is not listed, so lite's
    // Haiku 5.5 serves.
    let res = call(
        &r,
        "POST",
        "/v1/chat/completions",
        "alice",
        &[("x-graphrt-task", "code")],
        Some(forced("graphrt-auto")),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.text);
    assert_eq!(res.headers["x-graphrt-tier"], "lite");
    let seen = r.anthropic.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].1["model"], "claude-haiku-5-5");
    assert_eq!(seen[0].1["tool_choice"], json!({"type": "any"}));
    assert!(seen[0].1.get("temperature").is_none());
    let used = r.billing.wait_for_byok_usage(1).await;
    assert_eq!(used[0].1["model"], "claude-haiku-5-5");
    assert_eq!(used[0].1["route_tier"], "lite");

    // Named, the model is never swapped: a clear 400 and no call.
    let res = call(
        &r,
        "POST",
        "/v1/chat/completions",
        "alice",
        &[],
        Some(forced("claude-sonnet-5-5")),
    )
    .await;
    assert_eq!(res.status, 400, "{}", res.text);
    assert_eq!(res.body["error"]["code"], "unsupported_tool_choice");
    assert_eq!(r.anthropic.seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_forced_tool_in_hosted_byok_follows_the_persons_tiers_not_the_routers() {
    // The router's pro tier has only Claude Opus 5.5, which refuses a forced tool. The person
    // put Claude Opus 4.8, which takes it, in their own pro list: pro stays pro.
    let p = |i: u64, o: u64| json!({"provider": "anthropic", "input_usd_micro_per_mtok": i, "output_usd_micro_per_mtok": o});
    let cfg = json!({
        "version": 1,
        "models": {
            "claude-haiku-5-5": p(100_000, 500_000),
            "claude-opus-4-8": p(100_000, 500_000),
            "claude-sonnet-5-5": p(2_000_000, 10_000_000),
            "claude-opus-5-5": p(4_000_000, 20_000_000),
        },
        "tiers": {
            "lite": {"models": ["claude-haiku-5-5", "claude-opus-4-8"]},
            "standard": {"models": ["claude-sonnet-5-5"]},
            "pro": {"models": ["claude-opus-5-5"]},
        },
        "rules": {"hints": {"extract": "lite", "code": "standard", "analyze": "pro"}},
    });
    let r = rig_with(&cfg).await;
    let put = call(
        &r,
        "PUT",
        "/v1/byok/keys/anthropic",
        "alice",
        &[],
        Some(json!({"api_key": USER_KEY, "label": "main"})),
    )
    .await;
    assert_eq!(put.status, 200, "{}", put.text);
    let set = call(
        &r,
        "PUT",
        "/v1/byok/settings",
        "alice",
        &[],
        Some(json!({"mode": "byok", "pool": {
            "lite": ["claude-haiku-5-5"], "standard": ["claude-sonnet-5-5"], "pro": ["claude-opus-4-8"]
        }})),
    )
    .await;
    assert_eq!(set.status, 200, "{}", set.text);
    let res = call(
        &r,
        "POST",
        "/v1/chat/completions",
        "alice",
        &[("x-graphrt-task", "analyze")],
        Some(forced("graphrt-auto")),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.text);
    assert_eq!(res.headers["x-graphrt-tier"], "pro");
    let seen = r.anthropic.seen.lock().unwrap().clone();
    assert_eq!(seen[0].1["model"], "claude-opus-4-8");
}

#[tokio::test]
async fn an_empty_byok_answer_is_not_redone_on_the_same_model_one_tier_up() {
    let r = rig().await;
    let put = call(
        &r,
        "PUT",
        "/v1/byok/keys/anthropic",
        "alice",
        &[],
        Some(json!({"api_key": USER_KEY, "label": "main"})),
    )
    .await;
    assert_eq!(put.status, 200, "{}", put.text);
    // With a forced tool both tiers come down to Haiku 5.5.
    let set = call(
        &r,
        "PUT",
        "/v1/byok/settings",
        "alice",
        &[],
        Some(json!({"mode": "byok", "pool": {
            "standard": ["claude-sonnet-5-5", "claude-haiku-5-5"],
            "pro": ["claude-opus-5-5", "claude-haiku-5-5"]
        }})),
    )
    .await;
    assert_eq!(set.status, 200, "{}", set.text);
    *r.anthropic.answer.lock().unwrap() = Answer::Json(json!({
        "id": "msg_01", "type": "message", "role": "assistant", "model": "claude-haiku-5-5",
        "content": [{"type": "text", "text": ""}], "stop_reason": "max_tokens",
        "usage": {"input_tokens": 25, "output_tokens": 9}
    }));
    let res = call(
        &r,
        "POST",
        "/v1/chat/completions",
        "alice",
        &[("x-graphrt-task", "code")],
        Some(forced("graphrt-auto")),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.text);
    assert_eq!(res.headers["x-graphrt-tier"], "standard");
    assert!(res.headers.get("x-graphrt-escalated").is_none());
    assert_eq!(r.anthropic.seen.lock().unwrap().len(), 1, "one call");
    assert_eq!(
        r.billing.wait_for_byok_usage(1).await.len(),
        1,
        "one record"
    );
}

#[tokio::test]
async fn a_forced_tool_with_json_output_goes_to_the_persons_gemini_without_the_json_settings() {
    let p = |provider: &str, i: u64, o: u64| json!({"provider": provider, "input_usd_micro_per_mtok": i, "output_usd_micro_per_mtok": o});
    let cfg = json!({
        "version": 1,
        "models": {
            "claude-haiku-5-5": p("anthropic", 100_000, 500_000),
            "claude-sonnet-5-5": p("anthropic", 2_000_000, 10_000_000),
            "gemini-3.1-pro-preview": p("gemini", 2_000_000, 12_000_000),
            "claude-opus-5-5": p("anthropic", 4_000_000, 20_000_000),
        },
        "tiers": {
            "lite": {"models": ["claude-haiku-5-5"]},
            "standard": {"models": ["claude-sonnet-5-5", "gemini-3.1-pro-preview"]},
            "pro": {"models": ["claude-opus-5-5"]},
        },
        "rules": {"hints": {"extract": "lite", "code": "standard", "analyze": "pro"}},
    });
    let r = rig_with(&cfg).await;
    let put = call(
        &r,
        "PUT",
        "/v1/byok/keys/gemini",
        "alice",
        &[],
        Some(json!({"api_key": "AIza-PERSONS-OWN-GOOGLE-KEY", "label": "main"})),
    )
    .await;
    assert_eq!(put.status, 200, "{}", put.text);
    let set = call(
        &r,
        "PUT",
        "/v1/byok/settings",
        "alice",
        &[],
        Some(json!({"mode": "byok", "pool": {"standard": ["gemini-3.1-pro-preview"]}})),
    )
    .await;
    assert_eq!(set.status, 200, "{}", set.text);
    for format in [
        json!({"type": "json_object"}),
        json!({"type": "json_schema", "json_schema": {"name": "r", "schema": {"type": "object"}}}),
    ] {
        let mut body = forced("graphrt-auto");
        body["response_format"] = format.clone();
        let res = call(
            &r,
            "POST",
            "/v1/chat/completions",
            "alice",
            &[("x-graphrt-task", "code")],
            Some(body),
        )
        .await;
        assert_eq!(res.status, 200, "{format}: {}", res.text);
        let (_, headers, sent) = r.gemini.last();
        assert_eq!(headers["x-goog-api-key"], "AIza-PERSONS-OWN-GOOGLE-KEY");
        assert_eq!(sent["toolConfig"]["functionCallingConfig"]["mode"], "ANY");
        assert!(
            sent["generationConfig"].get("responseMimeType").is_none(),
            "{sent}"
        );
        assert!(
            sent["generationConfig"].get("responseSchema").is_none(),
            "{sent}"
        );
    }
}
