#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
//! `CollabVerifier` against a stand in for collab: what it accepts, what it refuses, and that
//! not getting an answer is never a pass.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::get;
use base64::Engine as _;
use graphrt_router::auth::{AccountVerifier, AuthError, CachedVerifier, CollabVerifier, TeamRole};
use serde_json::{Value, json};

#[derive(Clone)]
struct Fake {
    hits: Arc<AtomicUsize>,
    mode: &'static str,
}

async fn me(State(f): State<Fake>, headers: HeaderMap) -> (StatusCode, Json<Value>) {
    f.hits.fetch_add(1, Ordering::SeqCst);
    let has_token = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("Bearer gca1."));
    match (f.mode, has_token) {
        (_, false) | ("reject", _) => (StatusCode::UNAUTHORIZED, Json(json!({}))),
        ("error", _) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({}))),
        ("garbage", _) => (StatusCode::OK, Json(json!({ "hello": "world" }))),
        ("slow", _) => {
            tokio::time::sleep(Duration::from_secs(5)).await;
            (StatusCode::OK, Json(json!({})))
        }
        _ => (
            StatusCode::OK,
            Json(json!({
                "account": { "id": "acct_1", "name": "A", "email": "a@example.com" },
                "workspaces": [
                    { "id": "ws_acme", "role": "owner" },
                    { "id": "ws_two", "role": "viewer" }
                ],
            })),
        ),
    }
}

/// The workspace as collab shows it to a member, with one member that has no usable label.
async fn workspace(State(f): State<Fake>) -> (StatusCode, Json<Value>) {
    f.hits.fetch_add(1, Ordering::SeqCst);
    if f.mode != "ok" {
        return (StatusCode::FORBIDDEN, Json(json!({})));
    }
    (
        StatusCode::OK,
        Json(json!({
            "id": "ws_acme", "name": "Acme", "role": "owner",
            "members_list": [
                { "id": "acct_ana", "name": " Ana \n Putri ", "email": "ana@insignia.id", "role": "owner" },
                { "id": "acct_budi", "name": "", "email": " budi@insignia.id ", "role": "operator" },
                { "id": "acct_blank", "name": null, "email": "not an email" },
                { "name": "No id" }
            ]
        })),
    )
}

async fn serve(mode: &'static str) -> (String, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route("/v1/me", get(me))
        .route("/v1/workspaces/ws_acme", get(workspace))
        .with_state(Fake {
            hits: hits.clone(),
            mode,
        });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, hits)
}

fn token(iat_offset: i64, lifetime: i64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let payload =
        json!({ "sub": "acct_1", "iat": now + iat_offset, "exp": now + iat_offset + lifetime });
    let p = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.to_string());
    format!("gca1.{p}.sig")
}

fn client(url: &str) -> CollabVerifier {
    CollabVerifier::new(url, Duration::from_millis(300), Duration::from_secs(900)).unwrap()
}

#[tokio::test]
async fn reads_the_account_and_roles_from_collab() {
    let (url, hits) = serve("ok").await;
    let id = client(&url).verify(&token(0, 600)).await.unwrap();
    assert_eq!(id.account_id, "acct_1");
    assert_eq!(id.role_in("ws_acme"), Some(TeamRole::Owner));
    assert_eq!(id.role_in("ws_two"), Some(TeamRole::Viewer));
    assert_eq!(id.role_in("ws_nope"), None);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn junk_expired_and_long_lived_tokens_never_reach_collab() {
    let (url, hits) = serve("ok").await;
    let c = client(&url);
    for bad in [
        String::new(),
        "garbage".to_owned(),
        "gca1.!!.x".to_owned(),
        token(-3_600, 600),
        token(0, 90_000),
    ] {
        assert!(
            matches!(c.verify(&bad).await, Err(AuthError::Unauthorized(_))),
            "{bad}"
        );
    }
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn refusal_is_unauthorized_and_every_other_failure_is_unavailable() {
    for (mode, expected) in [
        ("reject", AuthError::Unauthorized("token_rejected")),
        ("error", AuthError::Unavailable),
        ("garbage", AuthError::Unavailable),
        ("slow", AuthError::Unavailable),
    ] {
        let (url, _) = serve(mode).await;
        assert_eq!(
            client(&url).verify(&token(0, 600)).await.err(),
            Some(expected),
            "{mode}"
        );
    }
    assert_eq!(
        client("http://127.0.0.1:1")
            .verify(&token(0, 600))
            .await
            .err(),
        Some(AuthError::Unavailable)
    );
}

#[tokio::test]
async fn the_cache_spares_collab() {
    let (url, hits) = serve("ok").await;
    let cached = CachedVerifier::new(
        client(&url),
        Duration::from_secs(60),
        Duration::from_secs(5),
    );
    let t = token(0, 600);
    for _ in 0..5 {
        cached.verify(&t).await.unwrap();
    }
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let (url, hits) = serve("reject").await;
    let cached = CachedVerifier::new(
        client(&url),
        Duration::from_secs(60),
        Duration::from_secs(5),
    );
    for _ in 0..5 {
        assert!(cached.verify(&t).await.is_err());
    }
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn members_are_read_from_the_workspace_and_kept() {
    let (url, hits) = serve("ok").await;
    let cached = CachedVerifier::new(
        client(&url),
        Duration::from_secs(60),
        Duration::from_secs(5),
    );
    let t = token(0, 600);
    let members = cached.workspace_members(&t, "ws_acme").await;
    assert_eq!(members.len(), 2, "{members:?}");
    assert_eq!(members["acct_ana"].name.as_deref(), Some("Ana Putri"));
    assert_eq!(
        members["acct_ana"].email.as_deref(),
        Some("ana@insignia.id")
    );
    assert_eq!(members["acct_budi"].name, None);
    assert_eq!(
        members["acct_budi"].email.as_deref(),
        Some("budi@insignia.id")
    );
    for _ in 0..4 {
        assert_eq!(cached.workspace_members(&t, "ws_acme").await, members);
    }
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    // An id that is no path segment never reaches collab, and a refusal is no members.
    assert!(cached.workspace_members(&t, "../me").await.is_empty());
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let (url, _) = serve("reject").await;
    assert!(
        client(&url)
            .workspace_members(&t, "ws_acme")
            .await
            .is_empty()
    );
}
