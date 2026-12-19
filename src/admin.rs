//! The admin API (**preview**): read only facts of this router for the operator's internal
//! dashboard. Off unless `ROUTER_ADMIN_KEY` is set; then it listens on a port of its own
//! (`ROUTER_ADMIN_BIND`), apart from the public API, so it can be kept off the internet by the
//! network alone. The contract is `docs/admin-api.md`.
//!
//! **Signed requests** (`hmac-v1`, the scheme of the collaboration server's admin API). No bearer
//! token: every request is signed with the shared key and says when and for whom:
//!
//! ```text
//! x-admin-client:     <the client id, ROUTER_ADMIN_CLIENT, `hq` by default>
//! x-admin-timestamp:  <seconds since 1970>          (refused when more than 5 minutes off)
//! x-admin-actor:      <who at the operator asks, an email>
//! x-admin-request-id: <the caller's id of this request>
//! x-admin-reason:     <why, optional for reads; percent encoded UTF-8, signed as sent>
//! x-admin-signature:  hex(HMAC-SHA256(key, message))
//!
//! message = "v1\n" timestamp "\n" METHOD "\n" path-and-query "\n" actor "\n" request-id "\n"
//!           reason "\n" hex(SHA-256(body))
//! ```
//!
//! Two keys may be set at once (comma separated) while one replaces the other. Every call,
//! allowed or refused, is logged with its actor and request id. Answers never hold a key, a
//! token or the text of a prompt.

use std::net::SocketAddr;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;

use crate::app::AppState;
use crate::config::ConfigError;
use crate::provider::breaker::{BreakerState, BreakerStatus};

/// A signature older or newer than this many seconds is refused.
pub const MAX_SKEW_SECS: u64 = 300;
/// The shortest key, in bytes.
pub const MIN_KEY_BYTES: usize = 32;
/// Keys accepted at once: the current one and, while it is replaced, the next.
pub const MAX_KEYS: usize = 2;
/// The client id when `ROUTER_ADMIN_CLIENT` is not set.
pub const DEFAULT_CLIENT: &str = "hq";
/// Where the admin API listens when `ROUTER_ADMIN_BIND` is not set: loopback only. A deployment
/// that serves it to another host names an address on purpose.
pub const DEFAULT_BIND: &str = "127.0.0.1:8090";
/// The largest request body read (every route is a read today).
const MAX_BODY_BYTES: usize = 64 * 1024;

type HmacSha256 = Hmac<Sha256>;

/// The admin API's settings. The keys never show in `Debug`.
#[derive(Clone)]
pub struct AdminConfig {
    pub bind: SocketAddr,
    pub client: String,
    keys: Vec<String>,
}

impl std::fmt::Debug for AdminConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdminConfig")
            .field("bind", &self.bind)
            .field("client", &self.client)
            .field("keys", &self.keys.len())
            .finish()
    }
}

impl AdminConfig {
    /// `keys`: one or two, each at least [`MIN_KEY_BYTES`] long.
    pub fn new(bind: SocketAddr, client: &str, keys: &[&str]) -> Result<Self, ConfigError> {
        let invalid = |name: &'static str, reason: String| ConfigError::Invalid { name, reason };
        let client = client.trim();
        if client.is_empty() || client.len() > 32 || !client.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(invalid(
                "ROUTER_ADMIN_CLIENT",
                "1 to 32 printable characters".into(),
            ));
        }
        let keys: Vec<String> = keys
            .iter()
            .map(|k| k.trim().to_owned())
            .filter(|k| !k.is_empty())
            .collect();
        if keys.is_empty() || keys.len() > MAX_KEYS {
            return Err(invalid(
                "ROUTER_ADMIN_KEY",
                format!("1 to {MAX_KEYS} keys, comma separated"),
            ));
        }
        if keys.iter().any(|k| k.len() < MIN_KEY_BYTES) {
            return Err(invalid(
                "ROUTER_ADMIN_KEY",
                format!("each key needs at least {MIN_KEY_BYTES} characters"),
            ));
        }
        Ok(Self {
            bind,
            client: client.to_owned(),
            keys,
        })
    }

    /// From the environment. No key (unset or blank): `None`, and no listener is opened.
    pub(crate) fn from_lookup(
        get: &impl Fn(&str) -> Option<String>,
        public_bind: SocketAddr,
    ) -> Result<Option<Self>, ConfigError> {
        let Some(keys) = get("ROUTER_ADMIN_KEY").filter(|k| !k.trim().is_empty()) else {
            return Ok(None);
        };
        let bind: SocketAddr = get("ROUTER_ADMIN_BIND")
            .filter(|b| !b.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_BIND.into())
            .trim()
            .parse()
            .map_err(|_| ConfigError::Invalid {
                name: "ROUTER_ADMIN_BIND",
                reason: "expected host:port".into(),
            })?;
        if bind.port() == public_bind.port() && bind.port() != 0 {
            return Err(ConfigError::Invalid {
                name: "ROUTER_ADMIN_BIND",
                reason: "must be another port than ROUTER_BIND".into(),
            });
        }
        let client = get("ROUTER_ADMIN_CLIENT")
            .filter(|c| !c.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_CLIENT.into());
        let keys: Vec<&str> = keys.split(',').collect();
        Self::new(bind, &client, &keys).map(Some)
    }
}

/// The signed parts of a request, as its headers give them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Signed {
    pub client: String,
    pub timestamp: String,
    pub actor: String,
    pub request_id: String,
    /// As sent: percent encoded.
    pub reason: String,
    pub signature: String,
}

impl Signed {
    fn from_headers(headers: &HeaderMap) -> Self {
        let header = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_owned()
        };
        Self {
            client: header("x-admin-client"),
            timestamp: header("x-admin-timestamp"),
            actor: header("x-admin-actor"),
            request_id: header("x-admin-request-id"),
            reason: header("x-admin-reason"),
            signature: header("x-admin-signature"),
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if text.len() != 64 || !text.is_ascii() {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(text.get(at..at + 2)?, 16).ok())
        .collect()
}

/// The text a signature covers.
pub fn message(signed: &Signed, method: &str, path_and_query: &str, body: &[u8]) -> String {
    format!(
        "v1\n{}\n{}\n{}\n{}\n{}\n{}\n{}",
        signed.timestamp,
        method,
        path_and_query,
        signed.actor,
        signed.request_id,
        signed.reason,
        hex(&Sha256::digest(body))
    )
}

/// HMAC takes a key of any length, so this is never `None` in practice.
fn mac(key: &str, text: &str) -> Option<HmacSha256> {
    let mut mac = HmacSha256::new_from_slice(key.trim().as_bytes()).ok()?;
    mac.update(text.as_bytes());
    Some(mac)
}

/// The signature `key` gives a request (what a client computes).
pub fn sign(key: &str, signed: &Signed, method: &str, path_and_query: &str, body: &[u8]) -> String {
    mac(key, &message(signed, method, path_and_query, body))
        .map(|mac| hex(&mac.finalize().into_bytes()))
        .unwrap_or_default()
}

/// A reason as a person reads it. A broken escape, bytes that are not UTF-8 or a control
/// character give the text back as sent.
pub fn decode_reason(sent: &str) -> String {
    let bytes = sent.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while let Some(&byte) = bytes.get(at) {
        if byte == b'%' {
            let Some(decoded) = sent
                .get(at + 1..at + 3)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
            else {
                return sent.to_owned();
            };
            out.push(decoded);
            at += 3;
        } else {
            out.push(byte);
            at += 1;
        }
    }
    match String::from_utf8(out) {
        Ok(text) if !text.chars().any(char::is_control) => text,
        _ => sent.to_owned(),
    }
}

/// Why a request is not one of the admin client.
#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    /// A header is missing or not usable.
    Malformed(&'static str),
    /// Another client, a wrong signature or a timestamp too far off. One answer for all three.
    Unauthorized,
}

fn plain(text: &str, max: usize) -> bool {
    !text.is_empty() && text.len() <= max && text.bytes().all(|b| b.is_ascii_graphic())
}

/// Checks a request against the configured client and keys. `now_secs` is the router's clock.
pub fn verify(
    config: &AdminConfig,
    signed: &Signed,
    method: &str,
    path_and_query: &str,
    body: &[u8],
    now_secs: u64,
) -> Result<(), Refusal> {
    if !plain(&signed.client, 32) {
        return Err(Refusal::Malformed("x-admin-client is missing"));
    }
    if !plain(&signed.request_id, 128) {
        return Err(Refusal::Malformed(
            "x-admin-request-id is 1 to 128 printable characters",
        ));
    }
    let actor_ok = plain(&signed.actor, 200)
        && signed
            .actor
            .split_once('@')
            .is_some_and(|(a, b)| !a.is_empty() && b.contains('.'));
    if !actor_ok {
        return Err(Refusal::Malformed("x-admin-actor is the email of who asks"));
    }
    if signed.reason.len() > 1024 || signed.reason.bytes().any(|b| b.is_ascii_control()) {
        return Err(Refusal::Malformed(
            "x-admin-reason is at most 1024 characters",
        ));
    }
    let Ok(timestamp) = signed.timestamp.parse::<u64>() else {
        return Err(Refusal::Malformed(
            "x-admin-timestamp is seconds since 1970",
        ));
    };
    let Some(signature) = unhex(&signed.signature) else {
        return Err(Refusal::Malformed("x-admin-signature is 64 hex digits"));
    };
    // Every key is tried, in constant time each, so the time taken does not tell which matched.
    let text = message(signed, method, path_and_query, body);
    let mut good = false;
    for key in &config.keys {
        good |= mac(key, &text).is_some_and(|mac| mac.verify_slice(&signature).is_ok());
    }
    let fresh = now_secs.abs_diff(timestamp) <= MAX_SKEW_SECS;
    let ours = signed.client == config.client;
    if good && fresh && ours {
        Ok(())
    } else {
        Err(Refusal::Unauthorized)
    }
}

#[derive(Clone)]
struct AdminState {
    app: AppState,
    config: AdminConfig,
    started: SystemTime,
}

fn error(status: StatusCode, code: &'static str, message: &str) -> Response {
    (status, Json(json!({"code": code, "message": message}))).into_response()
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn unix_ms(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// The routes of the admin API, all under `/admin/v1`, all signed.
pub fn admin_app(app: AppState, config: &AdminConfig) -> Router {
    let state = AdminState {
        app,
        config: config.clone(),
        started: SystemTime::now(),
    };
    Router::new()
        .route("/admin/v1/health", get(health))
        .route("/admin/v1/summary", get(summary))
        .route("/admin/v1/resources/{kind}", get(resources))
        .fallback(|| async { error(StatusCode::NOT_FOUND, "not_found", "no such route") })
        // On the whole router, so an unsigned request learns nothing, not even which routes exist.
        .layer(middleware::from_fn_with_state(state.clone(), guard))
        .with_state(state)
}

async fn guard(State(state): State<AdminState>, req: Request, next: Next) -> Response {
    let (parts, body) = req.into_parts();
    let Ok(body) = axum::body::to_bytes(body, MAX_BODY_BYTES).await else {
        return error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "body_too_large",
            "the request body is too large",
        );
    };
    let signed = Signed::from_headers(&parts.headers);
    let method = parts.method.as_str();
    let path = parts
        .uri
        .path_and_query()
        .map_or_else(|| parts.uri.path(), |pq| pq.as_str());
    let verdict = verify(&state.config, &signed, method, path, &body, now_secs());
    let route = parts.uri.path().to_owned();
    match verdict {
        Ok(()) => {
            tracing::info!(
                target: "graphrt_router::admin",
                client = %signed.client,
                actor = %signed.actor,
                request_id = %signed.request_id,
                reason = %decode_reason(&signed.reason),
                method,
                route = %route,
                "admin call"
            );
            next.run(Request::from_parts(parts, Body::from(body))).await
        }
        Err(refusal) => {
            let (status, code, message) = match refusal {
                Refusal::Malformed(why) => (StatusCode::BAD_REQUEST, "malformed_request", why),
                Refusal::Unauthorized => (
                    StatusCode::UNAUTHORIZED,
                    "unauthorized",
                    "the signature is not accepted",
                ),
            };
            tracing::warn!(
                target: "graphrt_router::admin",
                code,
                method,
                route = %route,
                request_id = %signed.request_id,
                "admin call refused"
            );
            error(status, code, message)
        }
    }
}

/// `{ status, version, commit }`.
async fn health(State(state): State<AdminState>) -> Json<Value> {
    let status = if state.app.drain().is_draining() {
        "draining"
    } else {
        "ok"
    };
    Json(json!({
        "status": status,
        "version": env!("CARGO_PKG_VERSION"),
        "commit": crate::build_info::GIT_SHA,
    }))
}

fn state_name(state: BreakerState) -> &'static str {
    match state {
        BreakerState::Closed => "closed",
        BreakerState::Open => "open",
        BreakerState::HalfOpen => "half_open",
    }
}

/// Every provider: its id, whether the router has a key of its own for it (in its environment
/// or from billing), and its breaker.
fn provider_statuses(app: &AppState) -> Vec<(&'static str, bool, BreakerStatus)> {
    let health = app.health();
    app.registry()
        .providers()
        .into_iter()
        .map(|(id, has_key)| (id, has_key || health.keys().has_keys(id), health.status(id)))
        .collect()
}

/// The platform keys of a provider. Id, label, weight, the last four characters and the state
/// of its breaker; never the value.
fn key_items(app: &AppState, provider: &str) -> Vec<Value> {
    app.health()
        .keys()
        .statuses(provider)
        .into_iter()
        .map(|k| {
            json!({
                "id": k.id,
                "label": k.label,
                "weight": k.weight,
                "last4": k.last4,
                "state": k.state,
                "last_reason": k.last_reason,
                "failures_total": k.failures_total,
                "last_failure_at_ms": k.last_failure_at.map(unix_ms),
                "retry_after_secs": k.retry_after.map(|d| d.as_secs().max(1)),
            })
        })
        .collect()
}

/// The numbers of the dashboard's summary card, and when they were read.
async fn summary(State(state): State<AdminState>) -> Json<Value> {
    let statuses = provider_statuses(&state.app);
    let count = |keep: &dyn Fn(&(&'static str, bool, BreakerStatus)) -> bool| {
        statuses.iter().filter(|s| keep(s)).count()
    };
    let failures: u64 = statuses.iter().map(|(_, _, s)| s.failures_total).sum();
    let source = state.app.health().keys().source_status();
    Json(json!({
        "as_of_ms": unix_ms(SystemTime::now()),
        "started_at_ms": unix_ms(state.started),
        "metrics": {
            "providers": statuses.len(),
            "providers_paused": count(&|(_, _, s)| s.state != BreakerState::Closed),
            "providers_without_key": count(&|(_, has_key, _)| !has_key),
            "provider_failures": failures,
        },
        "platform_keys": {
            "revision": source.revision,
            "last_ok_at_ms": source.last_ok_at.map(unix_ms),
            "last_error": source.last_error,
            "last_error_at_ms": source.last_error_at.map(unix_ms),
        },
    }))
}

/// `{ items, next_cursor }`. One page: the list is short.
async fn resources(State(state): State<AdminState>, Path(kind): Path<String>) -> Response {
    if kind != "providers" {
        return error(
            StatusCode::NOT_FOUND,
            "unknown_resource",
            "the router lists `providers` only",
        );
    }
    let items: Vec<Value> = provider_statuses(&state.app)
        .into_iter()
        .map(|(id, has_key, s)| {
            json!({
                "id": id,
                "has_key": has_key,
                "key_source": state.app.health().keys().source_of(id).as_str(),
                "keys": key_items(&state.app, id),
                "state": state_name(s.state),
                "recent_failures": s.recent_failures,
                "failures_total": s.failures_total,
                "last_failure_at_ms": s.last_failure_at.map(unix_ms),
                "opened_at_ms": s.opened_at.map(unix_ms),
                "retry_after_secs": s.retry_after.map(|d| d.as_secs().max(1)),
            })
        })
        .collect();
    Json(json!({"items": items, "next_cursor": null})).into_response()
}

/// Opens the admin listener. A port that cannot be taken stops the router at start.
pub async fn bind(config: &AdminConfig) -> anyhow::Result<TcpListener> {
    TcpListener::bind(config.bind)
        .await
        .with_context(|| format!("could not listen for the admin API on {}", config.bind))
}

/// Serves the admin API until the task is dropped or the listener fails.
pub async fn serve(listener: TcpListener, app: Router) {
    if let Err(err) = axum::serve(listener, app).await {
        tracing::error!(target: "graphrt_router::admin", error = %err, "the admin API stopped");
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;

    const KEY: &str = "0123456789abcdef0123456789abcdef-test-key";
    const NEXT_KEY: &str = "fedcba9876543210fedcba9876543210-next-key";
    const NOW: u64 = 1_797_500_000;

    fn config(keys: &[&str]) -> AdminConfig {
        AdminConfig::new("127.0.0.1:8090".parse().unwrap(), "hq", keys).unwrap()
    }

    fn request(key: &str, path: &str) -> Signed {
        let mut signed = Signed {
            client: "hq".into(),
            timestamp: NOW.to_string(),
            actor: "ops@example.com".into(),
            request_id: "req-1".into(),
            reason: String::new(),
            signature: String::new(),
        };
        signed.signature = sign(key, &signed, "GET", path, b"");
        signed
    }

    fn check(
        signed: &Signed,
        method: &str,
        path: &str,
        body: &[u8],
        now: u64,
    ) -> Result<(), Refusal> {
        verify(&config(&[KEY]), signed, method, path, body, now)
    }

    #[test]
    fn a_signed_request_is_accepted_within_five_minutes() {
        let path = "/admin/v1/resources/providers?limit=10";
        let signed = request(KEY, path);
        assert_eq!(check(&signed, "GET", path, b"", NOW), Ok(()));
        assert_eq!(
            check(&signed, "GET", path, b"", NOW + MAX_SKEW_SECS),
            Ok(())
        );
        assert_eq!(
            check(&signed, "GET", path, b"", NOW - MAX_SKEW_SECS),
            Ok(())
        );
        assert_eq!(
            check(&signed, "GET", path, b"", NOW + MAX_SKEW_SECS + 1),
            Err(Refusal::Unauthorized)
        );
        assert_eq!(
            check(&signed, "GET", path, b"", NOW - MAX_SKEW_SECS - 1),
            Err(Refusal::Unauthorized)
        );
    }

    #[test]
    fn anything_changed_after_signing_is_refused() {
        let path = "/admin/v1/summary";
        let signed = request(KEY, path);
        assert_eq!(
            check(&signed, "POST", path, b"", NOW),
            Err(Refusal::Unauthorized)
        );
        assert_eq!(
            check(&signed, "GET", "/admin/v1/health", b"", NOW),
            Err(Refusal::Unauthorized)
        );
        assert_eq!(
            check(&signed, "GET", "/admin/v1/summary?x=1", b"", NOW),
            Err(Refusal::Unauthorized)
        );
        assert_eq!(
            check(&signed, "GET", path, b"{}", NOW),
            Err(Refusal::Unauthorized)
        );
        for change in [
            |s: &mut Signed| s.actor = "someone-else@example.com".into(),
            |s: &mut Signed| s.request_id = "req-2".into(),
            |s: &mut Signed| s.reason = "added%20later".into(),
            |s: &mut Signed| s.timestamp = (NOW + 1).to_string(),
            |s: &mut Signed| s.client = "other".into(),
        ] {
            let mut changed = signed.clone();
            change(&mut changed);
            assert_eq!(
                check(&changed, "GET", path, b"", NOW),
                Err(Refusal::Unauthorized)
            );
        }
    }

    #[test]
    fn another_client_id_is_refused_even_with_the_right_key() {
        let path = "/admin/v1/health";
        let mut signed = request(KEY, path);
        signed.client = "someone".into();
        signed.signature = sign(KEY, &signed, "GET", path, b"");
        assert_eq!(
            check(&signed, "GET", path, b"", NOW),
            Err(Refusal::Unauthorized)
        );
    }

    #[test]
    fn both_keys_work_while_one_replaces_the_other() {
        let path = "/admin/v1/health";
        let two = config(&[KEY, NEXT_KEY]);
        for key in [KEY, NEXT_KEY] {
            assert_eq!(
                verify(&two, &request(key, path), "GET", path, b"", NOW),
                Ok(())
            );
        }
        let old_only = config(&[KEY]);
        assert_eq!(
            verify(&old_only, &request(NEXT_KEY, path), "GET", path, b"", NOW),
            Err(Refusal::Unauthorized)
        );
    }

    #[test]
    fn headers_that_are_missing_or_unusable_are_malformed() {
        let path = "/admin/v1/health";
        let cases: [fn(&mut Signed); 7] = [
            |s| s.client = String::new(),
            |s| s.request_id = String::new(),
            |s| s.actor = "not an email".into(),
            |s| s.actor = String::new(),
            |s| s.timestamp = "yesterday".into(),
            |s| s.signature = "abc".into(),
            |s| s.reason = "line one\nline two".into(),
        ];
        for change in cases {
            let mut signed = request(KEY, path);
            change(&mut signed);
            assert!(
                matches!(
                    check(&signed, "GET", path, b"", NOW),
                    Err(Refusal::Malformed(_))
                ),
                "{signed:?}"
            );
        }
    }

    /// The vectors the collaboration server and HQ check too (`docs/admin-api.md`).
    #[test]
    fn the_signature_matches_the_published_vectors() {
        let key = "an-admin-key-of-at-least-32-characters-0001";
        let mut signed = Signed {
            client: "ops".into(),
            timestamp: "1797500000".into(),
            actor: "ops@operator.example".into(),
            request_id: "req-1".into(),
            reason: "weekly review".into(),
            signature: String::new(),
        };
        assert_eq!(
            sign(key, &signed, "GET", "/v1/admin/accounts?limit=2", b""),
            "ab88a2a5449470ca37cfe4a35628978033048f70a81babc0daaeafcbceaaff6b"
        );
        signed.request_id = "req-2".into();
        signed.reason = String::new();
        assert_eq!(
            sign(
                key,
                &signed,
                "POST",
                "/v1/admin/x",
                br#"{"status":"frozen"}"#
            ),
            "9912240ee709ea6eeeba0fc41e5ee8ceb9b58a0f2c185b0269311f17d3fc6ea1"
        );
    }

    #[test]
    fn keys_that_are_short_or_too_many_are_refused_and_never_printed() {
        let bind = "127.0.0.1:8090".parse().unwrap();
        assert!(AdminConfig::new(bind, "hq", &["too-short"]).is_err());
        assert!(AdminConfig::new(bind, "hq", &[]).is_err());
        assert!(AdminConfig::new(bind, "hq", &[KEY, NEXT_KEY, KEY]).is_err());
        assert!(AdminConfig::new(bind, "", &[KEY]).is_err());
        let text = format!("{:?}", config(&[KEY, NEXT_KEY]));
        assert!(!text.contains("0123456789"), "{text}");
        assert!(!text.contains("fedcba"), "{text}");
    }

    #[test]
    fn without_a_key_there_is_no_admin_api() {
        let public = "127.0.0.1:8080".parse().unwrap();
        let none = |pairs: &[(&str, &str)]| {
            let pairs: Vec<(String, String)> = pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect();
            AdminConfig::from_lookup(
                &|k: &str| pairs.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()),
                public,
            )
        };
        assert!(none(&[]).unwrap().is_none());
        assert!(
            none(&[("ROUTER_ADMIN_BIND", "0.0.0.0:8090")])
                .unwrap()
                .is_none()
        );
        assert!(none(&[("ROUTER_ADMIN_KEY", "  ")]).unwrap().is_none());
        let on = none(&[("ROUTER_ADMIN_KEY", KEY)]).unwrap().unwrap();
        assert_eq!(on.bind, DEFAULT_BIND.parse().unwrap());
        assert_eq!(on.client, DEFAULT_CLIENT);
        assert!(
            none(&[
                ("ROUTER_ADMIN_KEY", KEY),
                ("ROUTER_ADMIN_BIND", "0.0.0.0:8080")
            ])
            .is_err(),
            "the public port is refused"
        );
        let two = none(&[
            ("ROUTER_ADMIN_KEY", &format!("{KEY}, {NEXT_KEY}")),
            ("ROUTER_ADMIN_BIND", "0.0.0.0:8090"),
            ("ROUTER_ADMIN_CLIENT", "dashboard"),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(two.keys.len(), 2);
        assert_eq!(two.client, "dashboard");
    }

    #[test]
    fn reasons_are_decoded_for_the_log() {
        assert_eq!(decode_reason("weekly%20review"), "weekly review");
        assert_eq!(decode_reason("caf%C3%A9"), "café");
        for odd in ["100%", "%zz", "%ff%fe", "line%0Abreak"] {
            assert_eq!(decode_reason(odd), odd);
        }
    }
}
