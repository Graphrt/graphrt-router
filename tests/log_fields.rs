#![allow(clippy::expect_used, clippy::unwrap_used)]
//! RTR-01: the request line says where a request came from (`source`), how it was paid
//! (`paid_with`), which `grt_` key and agent run it belongs to, and what status the caller got.
//! The owner of a request on the caller's own provider key is named with `ROUTER_LOG_BYOK_OWNER`
//! on, on every path (chat with a key in the header, chat with the key stored in the console,
//! `/v1/messages`). Off, such a line names its owner only where it did before the switch: a
//! team or user a service names on chat, and the wallet of the BYOK report on a `/v1/messages`
//! request on the stored key once its payer is worked out. Off, no line paid with the caller's
//! own key (or whose payer is not known yet) carries an id that leads to the owner (`api_key_id`,
//! `run_id`), whether it names the owner or not. A request on credit names its owner and carries
//! them whatever the switch says. The run goes to billing with the BYOK report either way. Own test binary on purpose:
//! the capturing subscriber is thread local.

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::billing_fake::{FakeBilling, SERVICE_TOKEN};
use common::fake::{Answer, start_fake};
use common::*;
use graphrt_router::app::{AppState, app};
use graphrt_router::auth::{AccountVerifier, AuthError, Identity};
use graphrt_router::meter::{BillingMeter, BillingSettings};
use graphrt_router::provider::Registry;
use graphrt_router::provider::anthropic::AnthropicProvider;
use graphrt_router::routing::{Planner, RoutingStore};
use serde_json::{Value, json};

/// Everything written, and how far the test has read it.
#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>, Arc<Mutex<usize>>);

impl std::io::Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
    type Writer = Capture;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

impl Capture {
    /// The `request done` lines written since the last call.
    fn request_lines(&self) -> Vec<Value> {
        let all = self.0.lock().unwrap().clone();
        let mut read = self.1.lock().unwrap();
        let new = all[*read..].to_vec();
        *read = all.len();
        String::from_utf8(new)
            .unwrap()
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|v| v["fields"]["message"] == "request done")
            .map(|v| v["fields"].clone())
            .collect()
    }

    fn one_line(&self) -> Value {
        let lines = self.request_lines();
        assert_eq!(lines.len(), 1, "{lines:#?}");
        lines.into_iter().next().unwrap()
    }
}

/// `alice` and `bob` sign in through collab.
struct People;

#[async_trait]
impl AccountVerifier for People {
    async fn verify(&self, token: &str) -> Result<Identity, AuthError> {
        match token {
            "alice" | "bob" => Ok(Identity {
                account_id: format!("acct_{token}"),
                roles: HashMap::new(),
                expires_at: i64::MAX,
                team_scope: None,
            }),
            _ => Err(AuthError::Unauthorized("token_rejected")),
        }
    }
}

const ROUTER_KEY: &str = "sk-ant-ROUTERS-KEY-0000";
const STORED_KEY: &str = "sk-ant-STORED-KEY-CANARY-9f3a";
const HEADER_KEY: &str = "sk-ant-HEADER-KEY-CANARY-4b2e";
const PROMPT: &str = "PROMPT-CANARY-77aa";

struct Rig {
    router: Router,
    billing: FakeBilling,
}

async fn rig(log_byok_owner: bool) -> Rig {
    let billing = FakeBilling::start().await;
    for who in ["acct_alice", "acct_bob"] {
        billing.set_balance("user", who, 1_000_000_000_000);
    }
    let reply = json!({
        "id": "msg_01", "type": "message", "role": "assistant", "model": "claude-haiku-5-5",
        "content": [{"type": "text", "text": "Halo"}], "stop_reason": "end_turn",
        "usage": {"input_tokens": 25, "output_tokens": 9}
    });
    let (url, _anthropic) = start_fake(Answer::Json(reply)).await;
    let provider = AnthropicProvider::new(url.clone(), Some(ROUTER_KEY.to_owned())).unwrap();
    let mut settings = BillingSettings::new(&billing.url, SERVICE_TOKEN);
    settings.retry_delay = std::time::Duration::from_millis(5);
    let switch = if log_byok_owner { "1" } else { "0" };
    let state = AppState::new(
        Registry::new().with(Arc::new(provider)),
        Arc::new(BillingMeter::new(settings).unwrap()),
        &config(&[
            ("ANTHROPIC_BASE_URL", &url),
            ("ROUTER_LOG_BYOK_OWNER", switch),
        ]),
    )
    .with_accounts(Arc::new(People));
    // The console offers the models of the routing config, so the pool can name them.
    let price = json!({"provider": "anthropic", "input_usd_micro_per_mtok": 100_000, "output_usd_micro_per_mtok": 500_000});
    let routing = json!({
        "version": 1,
        "models": {"claude-haiku-5-5": price},
        "tiers": {
            "lite": {"models": ["claude-haiku-5-5"]},
            "standard": {"models": ["claude-haiku-5-5"]},
            "pro": {"models": ["claude-haiku-5-5"]},
        },
        "rules": {"hints": {}},
    });
    let path = write_routing(&temp_dir(), &routing);
    let store = Arc::new(RoutingStore::from_file(&path, state.registry()).unwrap());
    let planner = Planner::new(store, None);
    Rig {
        router: app(state.with_routing(Arc::new(planner))),
        billing,
    }
}

async fn call(r: &Rig, uri: &str, token: &str, extra: &[(&str, &str)], body: Value) -> StatusCode {
    use tower::ServiceExt;
    let mut b = Request::builder()
        .method("POST")
        .uri(uri)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json");
    for (k, v) in extra {
        b = b.header(*k, *v);
    }
    let res = r
        .router
        .clone()
        .oneshot(b.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = res.status();
    let _ = http_body_util::BodyExt::collect(res.into_body()).await;
    status
}

fn chat(model: &str) -> Value {
    json!({"model": model, "max_tokens": 50, "messages": [{"role": "user", "content": PROMPT}]})
}

/// Alice stores her Anthropic key in the console and switches to byok.
async fn alice_byok(r: &Rig) {
    use tower::ServiceExt;
    for (uri, body) in [
        (
            "/v1/byok/keys/anthropic",
            json!({"api_key": STORED_KEY, "label": "main"}),
        ),
        (
            "/v1/byok/settings",
            json!({"mode": "byok", "pool": {"lite": ["claude-haiku-5-5"]}}),
        ),
    ] {
        let req = Request::builder()
            .method("PUT")
            .uri(uri)
            .header("authorization", "Bearer alice")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let res = r.router.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), 200, "{uri}");
    }
}

fn absent(line: &Value, fields: &[&str]) {
    for f in fields {
        assert!(line.get(*f).is_none(), "{f} is in the line: {line:#}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn the_new_fields_and_the_byok_owner_switch() {
    let capture = Capture::default();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(capture.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    for switch in [false, true] {
        let r = rig(switch).await;
        alice_byok(&r).await;
        capture.request_lines();

        // On credit, from a Studio server: the owner, the run, the source, as before the switch.
        let run = [
            ("x-graphrt-user", "acct_bob"),
            ("x-graphrt-run-id", "run_credit"),
        ];
        let status = call(
            &r,
            "/v1/chat/completions",
            TOKEN,
            &run,
            chat("claude-haiku-5-5"),
        )
        .await;
        assert_eq!(status, 200);
        let line = capture.one_line();
        assert_eq!(line["owner"], "acct_bob");
        assert_eq!(line["source"], "studio");
        assert_eq!(line["paid_with"], "credit");
        assert_eq!(line["byok"], false);
        assert_eq!(line["run_id"], "run_credit");
        assert_eq!(line["http_status"], 200);

        // A model nobody serves: the owner the door checked is named now, with the 404.
        let status = call(
            &r,
            "/v1/chat/completions",
            TOKEN,
            &run,
            chat("no-such-model"),
        )
        .await;
        assert_eq!(status, 404);
        let line = capture.one_line();
        assert_eq!(line["error_code"], "model_not_found");
        // The name the caller typed is free text: not written.
        assert_eq!(line["model"], "not_served");
        assert!(!line.to_string().contains("no-such-model"), "{line:#}");
        assert_eq!(line["owner"], "acct_bob");
        assert_eq!(line["http_status"], 404);
        assert_eq!(line["source"], "studio");
        assert_eq!(line["paid_with"], "credit");

        // Bob's own key in the header, from the Desktop app.
        let own = [
            ("x-graphrt-provider-key", HEADER_KEY),
            ("x-graphrt-run-id", "run_header"),
        ];
        let status = call(
            &r,
            "/v1/chat/completions",
            "bob",
            &own,
            chat("claude-haiku-5-5"),
        )
        .await;
        assert_eq!(status, 200);
        let line = capture.one_line();
        assert_eq!(line["byok"], true);
        assert_eq!(line["paid_with"], "header_key");
        assert_eq!(line["source"], "desktop");
        assert_eq!(line["http_status"], 200);
        if switch {
            assert_eq!(line["owner"], "acct_bob");
            assert_eq!(line["actor"], "acct_bob");
            assert_eq!(line["run_id"], "run_header");
        } else {
            absent(&line, &["owner", "actor", "run_id", "api_key_id"]);
        }

        // A service names the user and sends the user's own key: the user is named whatever the
        // switch says (as before it existed), the run only with the switch on.
        let named = [
            ("x-graphrt-user", "acct_bob"),
            ("x-graphrt-provider-key", HEADER_KEY),
            ("x-graphrt-run-id", "run_named"),
        ];
        let status = call(
            &r,
            "/v1/chat/completions",
            TOKEN,
            &named,
            chat("claude-haiku-5-5"),
        )
        .await;
        assert_eq!(status, 200);
        let line = capture.one_line();
        assert_eq!(line["paid_with"], "header_key");
        assert_eq!(line["owner"], "acct_bob", "{line:#}");
        if switch {
            assert_eq!(line["run_id"], "run_named");
        } else {
            absent(&line, &["run_id", "api_key_id"]);
        }

        // Alice's key stored in the console.
        let status = call(
            &r,
            "/v1/chat/completions",
            "alice",
            &[("x-graphrt-run-id", "run_hosted")],
            chat("claude-haiku-5-5"),
        )
        .await;
        assert_eq!(status, 200);
        let line = capture.one_line();
        assert_eq!(line["byok"], true);
        assert_eq!(line["paid_with"], "stored_key");
        if switch {
            assert_eq!(line["owner"], "acct_alice");
            assert_eq!(line["run_id"], "run_hosted");
        } else {
            absent(&line, &["owner", "actor", "run_id", "api_key_id"]);
        }
        // Billing gets the run whatever the switch says, and the same source as the line (R-1).
        let reports = r.billing.wait_for_byok_usage(1).await;
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].1["run_id"], "run_hosted");
        assert_eq!(reports[0].1["source"], line["source"]);
        assert_eq!(line["source"], "desktop");

        // Claude Code with its own key in the header.
        let status = call(
            &r,
            "/v1/messages",
            "bob",
            &[("x-graphrt-provider-key", HEADER_KEY)],
            chat("claude-haiku-5-5"),
        )
        .await;
        assert_eq!(status, 200);
        let line = capture.one_line();
        assert_eq!(line["byok"], true);
        assert_eq!(line["paid_with"], "header_key");
        assert_eq!(line["source"], "claude_code");
        assert_eq!(line["http_status"], 200);
        if switch {
            assert_eq!(line["owner"], "acct_bob");
        } else {
            absent(&line, &["owner", "actor"]);
        }

        // A model `/v1/messages` does not serve, with the key in the header: refused before the
        // payer is worked out, still a BYOK line.
        let status = call(
            &r,
            "/v1/messages",
            "bob",
            &[("x-graphrt-provider-key", HEADER_KEY)],
            chat("gpt-5"),
        )
        .await;
        assert_eq!(status, 404);
        let line = capture.one_line();
        assert_eq!(line["error_code"], "model_not_found");
        // The name the caller typed is free text: not written.
        assert_eq!(line["model"], "not_served");
        assert!(!line.to_string().contains("gpt-5"), "{line:#}");
        assert_eq!(line["byok"], true);
        assert_eq!(line["paid_with"], "header_key");
        assert_eq!(line["http_status"], 404);
        assert_eq!(line.get("owner").is_some(), switch, "{line:#}");
    }

    // No prompt and no key in any line, whatever the switch said.
    let all = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    assert!(all.contains("request done"));
    for canary in [PROMPT, STORED_KEY, HEADER_KEY, ROUTER_KEY] {
        assert!(!all.contains(canary), "the log holds {canary}");
    }
}

/// A request with a body, as `who`.
async fn send_as(r: &Rig, method: &str, uri: &str, who: &str, body: Value) -> (StatusCode, Value) {
    use tower::ServiceExt;
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {who}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = r.router.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = http_body_util::BodyExt::collect(res.into_body())
        .await
        .unwrap()
        .to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// Claude Code with a `grt_` key of Alice's byok wallet (key stored in the console), no key in
/// the header: the switch off and on, answered and refused before and after the payer is known.
#[tokio::test(flavor = "current_thread")]
async fn claude_code_on_a_grt_key_of_a_byok_wallet() {
    let capture = Capture::default();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(capture.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    for switch in [false, true] {
        let r = rig(switch).await;
        alice_byok(&r).await;
        let (status, made) = send_as(
            &r,
            "POST",
            "/v1/keys",
            "alice",
            json!({"label": "claude code"}),
        )
        .await;
        assert_eq!(status, 201, "{made}");
        let key_id = made["id"].as_str().unwrap().to_owned();
        let key = made["key"].as_str().unwrap().to_owned();
        let run = [("x-graphrt-run-id", "run_cc")];
        capture.request_lines();

        // Answered on the stored key: the wallet of the BYOK report is named whatever the
        // switch says, as it was before the switch existed. Its key and run are on the line only
        // with the switch on; billing gets them on the report either way.
        let status = call(&r, "/v1/messages", &key, &run, chat("claude-haiku-5-5")).await;
        assert_eq!(status, 200);
        let line = capture.one_line();
        assert_eq!(line["owner"], "acct_alice", "{line:#}");
        assert_eq!(line["actor"], "acct_alice");
        assert_eq!(line["byok"], true);
        assert_eq!(line["paid_with"], "stored_key");
        assert_eq!(line["source"], "claude_code");
        if switch {
            assert_eq!(line["api_key_id"], key_id.as_str());
            assert_eq!(line["run_id"], "run_cc");
        } else {
            absent(&line, &["api_key_id", "run_id"]);
        }
        let reports = r.billing.wait_for_byok_usage(1).await;
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].1["run_id"], "run_cc");
        assert_eq!(reports[0].1["api_key_id"], key_id.as_str());

        // The same key on chat, with the key stored in the console.
        let status = call(
            &r,
            "/v1/chat/completions",
            &key,
            &run,
            chat("claude-haiku-5-5"),
        )
        .await;
        assert_eq!(status, 200);
        let line = capture.one_line();
        assert_eq!(line["paid_with"], "stored_key");
        if switch {
            assert_eq!(line["owner"], "acct_alice", "{line:#}");
            assert_eq!(line["api_key_id"], key_id.as_str());
            assert_eq!(line["run_id"], "run_cc");
        } else {
            absent(&line, &["owner", "actor", "api_key_id", "run_id"]);
        }
        let reports = r.billing.wait_for_byok_usage(2).await;
        assert_eq!(reports[1].1["run_id"], "run_cc");
        assert_eq!(reports[1].1["api_key_id"], key_id.as_str());

        // A refused line names Alice, her key and her run with the switch on, nothing of hers off.
        let owner_only_when_on = |line: &Value| {
            if switch {
                assert_eq!(line["owner"], "acct_alice", "{line:#}");
                assert_eq!(line["actor"], "acct_alice");
                assert_eq!(line["api_key_id"], key_id.as_str());
                assert_eq!(line["run_id"], "run_cc");
            } else {
                absent(line, &["owner", "actor", "api_key_id", "run_id"]);
            }
        };

        // Not a Claude model: refused before the payer is known.
        let status = call(&r, "/v1/messages", &key, &run, chat("gpt-5")).await;
        assert_eq!(status, 404);
        let line = capture.one_line();
        assert_eq!(line["error_code"], "model_not_found");
        // The name the caller typed is free text: not written.
        assert_eq!(line["model"], "not_served");
        assert!(!line.to_string().contains("gpt-5"), "{line:#}");
        assert_eq!(line["byok"], false);
        absent(&line, &["paid_with"]);
        owner_only_when_on(&line);

        // The route fee is not covered: the payer is known, the wallet's stored key.
        // What billing said is remembered for a few seconds; a setting saved here clears it.
        r.billing.set_route_fee(1_000, false);
        alice_byok(&r).await;
        let status = call(&r, "/v1/messages", &key, &run, chat("claude-haiku-5-5")).await;
        assert_eq!(status, 402);
        let line = capture.one_line();
        assert_eq!(line["error_code"], "insufficient_credit");
        assert_eq!(line["byok"], true);
        assert_eq!(line["paid_with"], "stored_key");
        owner_only_when_on(&line);
        r.billing.set_route_fee(0, true);
        alice_byok(&r).await;

        // The wallet is in byok mode with no Anthropic key.
        let (status, _) = send_as(
            &r,
            "PUT",
            "/v1/byok/keys/openai",
            "alice",
            json!({"api_key": "sk-proj-ALICE-OPENAI-0000000000"}),
        )
        .await;
        assert_eq!(status, 200);
        let (status, _) =
            send_as(&r, "DELETE", "/v1/byok/keys/anthropic", "alice", json!({})).await;
        assert!(status.is_success(), "{status}");
        let (status, body) = send_as(
            &r,
            "PUT",
            "/v1/byok/settings",
            "alice",
            json!({"mode": "byok"}),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        capture.request_lines();
        let status = call(&r, "/v1/messages", &key, &run, chat("claude-haiku-5-5")).await;
        assert_eq!(status, 400);
        let line = capture.one_line();
        assert_eq!(line["error_code"], "byok_key_missing");
        assert_eq!(line["byok"], true);
        assert_eq!(line["paid_with"], "stored_key");
        owner_only_when_on(&line);
    }

    let all = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    for canary in [PROMPT, STORED_KEY, ROUTER_KEY] {
        assert!(!all.contains(canary), "the log holds {canary}");
    }
}
