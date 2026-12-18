#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
//! The admin API (`docs/admin-api.md`): signed reads of the router's own state for the
//! operator's dashboard. Mock providers only; no paid call anywhere.

mod common;

use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Body;
use axum::http::Request;
use common::*;
use graphrt_router::admin::{self, AdminConfig, Signed};
use graphrt_router::app::AppState;
use graphrt_router::provider::Registry;
use graphrt_router::provider::breaker::BreakerSettings;
use graphrt_router::provider::fallback::FallbackSettings;
use graphrt_router::provider::mock::{MockFailure, MockProvider};
use serde_json::{Value, json};

const KEY: &str = "0123456789abcdef0123456789abcdef-test-key";

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn signed_get(key: &str, path: &str, timestamp: u64) -> Request<Body> {
    let mut signed = Signed {
        client: "hq".into(),
        timestamp: timestamp.to_string(),
        actor: "ops@staff.example".into(),
        request_id: "req-1".into(),
        reason: String::new(),
        signature: String::new(),
    };
    signed.signature = admin::sign(key, &signed, "GET", path, b"");
    Request::builder()
        .method("GET")
        .uri(path)
        .header("x-admin-client", &signed.client)
        .header("x-admin-timestamp", &signed.timestamp)
        .header("x-admin-actor", &signed.actor)
        .header("x-admin-request-id", &signed.request_id)
        .header("x-admin-reason", &signed.reason)
        .header("x-admin-signature", &signed.signature)
        .body(Body::empty())
        .unwrap()
}

struct Rig {
    public: Router,
    admin: Router,
    alpha: MockProvider,
}

fn rig() -> Rig {
    let alpha = MockProvider::with_identity("alpha", "alpha-");
    let beta = MockProvider::with_identity("beta", "beta-");
    let registry = Registry::new()
        .with(Arc::new(alpha.clone()))
        .with(Arc::new(beta));
    let state = AppState::new(registry, TestMeter::new(), &config(&[])).with_resilience(
        BreakerSettings {
            failure_threshold: 2,
            window: Duration::from_secs(60),
            open_for: Duration::from_secs(60),
        },
        FallbackSettings {
            retry_delay: Duration::from_millis(1),
            first_token_timeout: Duration::from_millis(300),
            attempt_timeout: Duration::from_millis(400),
        },
    );
    let admin_config =
        AdminConfig::new("127.0.0.1:0".parse().unwrap(), "hq", &[KEY]).expect("admin config");
    Rig {
        admin: admin::admin_app(state.clone(), &admin_config),
        public: graphrt_router::app::app(state),
        alpha,
    }
}

async fn providers(admin: &Router) -> Vec<Value> {
    let res = send(
        admin,
        signed_get(KEY, "/admin/v1/resources/providers", now()),
    )
    .await;
    assert_eq!(res.status, 200, "{}", res.body);
    let v = res.json();
    assert!(v["next_cursor"].is_null());
    v["items"].as_array().expect("items").clone()
}

fn find<'a>(items: &'a [Value], id: &str) -> &'a Value {
    items
        .iter()
        .find(|p| p["id"] == id)
        .unwrap_or_else(|| panic!("{id} is listed: {items:?}"))
}

#[tokio::test]
async fn the_provider_state_changes_after_a_fake_provider_fails() {
    let r = rig();
    let before = providers(&r.admin).await;
    assert_eq!(before.len(), 2);
    let alpha = find(&before, "alpha");
    assert_eq!(alpha["state"], "closed");
    assert_eq!(alpha["failures_total"], 0);
    assert!(alpha["last_failure_at_ms"].is_null());
    assert_eq!(alpha["has_key"], true);

    r.alpha.set_down(Some(MockFailure::Unavailable));
    for _ in 0..2 {
        let res = send(
            &r.public,
            post(
                &chat_request(json!({"model": "alpha-small"})),
                &[("x-graphrt-user", "alice")],
            ),
        )
        .await;
        assert_ne!(res.status, 200, "alpha is down: {}", res.body);
    }

    let after = providers(&r.admin).await;
    let alpha = find(&after, "alpha");
    assert_eq!(alpha["state"], "open", "{alpha}");
    assert!(alpha["failures_total"].as_u64().unwrap() >= 2, "{alpha}");
    assert!(alpha["last_failure_at_ms"].as_u64().is_some(), "{alpha}");
    assert!(alpha["opened_at_ms"].as_u64().is_some(), "{alpha}");
    assert!(alpha["retry_after_secs"].as_u64().unwrap() >= 1, "{alpha}");
    assert_eq!(find(&after, "beta")["state"], "closed");

    let res = send(&r.admin, signed_get(KEY, "/admin/v1/summary", now())).await;
    assert_eq!(res.status, 200, "{}", res.body);
    let summary = res.json();
    assert_eq!(summary["metrics"]["providers"], 2);
    assert_eq!(summary["metrics"]["providers_paused"], 1);
    assert!(summary["as_of_ms"].as_u64().is_some());
}

#[tokio::test]
async fn health_names_the_version_and_the_commit() {
    let r = rig();
    let res = send(&r.admin, signed_get(KEY, "/admin/v1/health", now())).await;
    assert_eq!(res.status, 200, "{}", res.body);
    let v = res.json();
    assert_eq!(v["status"], "ok");
    assert_eq!(v["commit"], graphrt_router::build_info::GIT_SHA);
    assert!(v["version"].as_str().is_some());
}

#[tokio::test]
async fn a_request_without_a_good_signature_is_refused() {
    let r = rig();
    let unsigned = Request::builder()
        .uri("/admin/v1/health")
        .body(Body::empty())
        .unwrap();
    let res = send(&r.admin, unsigned).await;
    assert_eq!(res.status, 400, "{}", res.body);
    assert_eq!(res.json()["code"], "malformed_request");

    let wrong_key = signed_get(
        "another-key-another-key-another-key-0000",
        "/admin/v1/health",
        now(),
    );
    let res = send(&r.admin, wrong_key).await;
    assert_eq!(res.status, 401);
    assert_eq!(res.json()["code"], "unauthorized");

    let stale = signed_get(KEY, "/admin/v1/health", now() - admin::MAX_SKEW_SECS - 10);
    assert_eq!(send(&r.admin, stale).await.status, 401);

    // An unknown route is refused the same way before it is signed, and 404 once it is.
    let res = send(&r.admin, signed_get(KEY, "/admin/v1/teams/ws_1", now())).await;
    assert_eq!(res.status, 404);
    let res = send(&r.admin, signed_get(KEY, "/admin/v1/resources/keys", now())).await;
    assert_eq!(res.status, 404);
    assert_eq!(res.json()["code"], "unknown_resource");
}

#[tokio::test]
async fn the_public_port_does_not_serve_the_admin_routes() {
    let r = rig();
    let res = send(&r.public, signed_get(KEY, "/admin/v1/health", now())).await;
    assert_eq!(res.status, 404);
}

#[tokio::test]
async fn answers_hold_no_key() {
    let r = rig();
    for path in [
        "/admin/v1/health",
        "/admin/v1/summary",
        "/admin/v1/resources/providers",
    ] {
        let res = send(&r.admin, signed_get(KEY, path, now())).await;
        assert_eq!(res.status, 200);
        assert!(!res.body.contains(KEY), "{path}: {}", res.body);
        assert!(!res.body.contains("0123456789abcdef"), "{path}");
    }
}

// --- the real binary: without a key the admin port is never opened ----------------------------

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

struct RouterProcess(Child);

impl Drop for RouterProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn start_router(admin_port: u16, key: Option<&str>) -> (RouterProcess, u16) {
    let port = free_port();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_graphrt-router"));
    cmd.env_clear()
        .env("ROUTER_BIND", format!("127.0.0.1:{port}"))
        .env("ROUTER_INSECURE_NO_AUTH", "1")
        .env("ROUTER_ADMIN_BIND", format!("127.0.0.1:{admin_port}"))
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(key) = key {
        cmd.env("ROUTER_ADMIN_KEY", key);
    }
    let process = RouterProcess(cmd.spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(r) = reqwest::get(format!("http://127.0.0.1:{port}/healthz")).await
            && r.status() == 200
        {
            return (process, port);
        }
        assert!(Instant::now() < deadline, "router did not start");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn without_a_key_the_admin_listener_is_not_opened() {
    let admin_port = free_port();
    let (_router, _) = start_router(admin_port, None).await;
    let connect = tokio::net::TcpStream::connect(("127.0.0.1", admin_port)).await;
    assert!(connect.is_err(), "nothing listens on the admin port");
}

#[tokio::test]
async fn with_a_key_the_admin_listener_answers_signed_calls_only() {
    let admin_port = free_port();
    let (_router, _) = start_router(admin_port, Some(KEY)).await;
    let base = format!("http://127.0.0.1:{admin_port}");
    let client = reqwest::Client::new();
    let unsigned = client
        .get(format!("{base}/admin/v1/health"))
        .send()
        .await
        .unwrap();
    assert_eq!(unsigned.status(), 400);

    let path = "/admin/v1/health";
    let mut signed = Signed {
        client: "hq".into(),
        timestamp: now().to_string(),
        actor: "ops@staff.example".into(),
        request_id: "req-9".into(),
        reason: String::new(),
        signature: String::new(),
    };
    signed.signature = admin::sign(KEY, &signed, "GET", path, b"");
    let res = client
        .get(format!("{base}{path}"))
        .header("x-admin-client", &signed.client)
        .header("x-admin-timestamp", &signed.timestamp)
        .header("x-admin-actor", &signed.actor)
        .header("x-admin-request-id", &signed.request_id)
        .header("x-admin-reason", "")
        .header("x-admin-signature", &signed.signature)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    let v: Value = res.json().await.unwrap();
    assert_eq!(v["status"], "ok");
}
