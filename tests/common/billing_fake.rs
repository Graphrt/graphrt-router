//! An in-memory billing service that follows `docs/billing-contract.openapi.yaml`, for tests.
//! It is test code only: the router repo never imports billing.

#![allow(dead_code, clippy::expect_used, clippy::unwrap_used)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::Router;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::{Value, json};

pub const SERVICE_TOKEN: &str = "billing-service-token";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldStatus {
    Open,
    Committed,
    Released,
    Expired,
}

#[derive(Debug, Clone)]
pub struct Hold {
    pub owner: (String, String),
    pub amount: i64,
    pub status: HoldStatus,
    pub charged: i64,
    pub outcome: String,
}

#[derive(Debug, Clone)]
pub struct Call {
    pub path: String,
    pub key: String,
    pub body: Value,
}

struct Failure {
    path_contains: &'static str,
    remaining: u32,
    status: u16,
    /// Do the work first and then lose the answer (a timeout after the write).
    apply_first: bool,
}

#[derive(Default)]
struct State_ {
    wallets: HashMap<(String, String), i64>,
    holds: HashMap<String, Hold>,
    replies: HashMap<String, (u16, Value)>,
    calls: Vec<Call>,
    failures: Vec<Failure>,
    trial_limit_micro: Option<i64>,
    next_id: u64,
    /// owner ref -> (status, expires_at)
    trials: HashMap<String, (String, Option<String>)>,
    low_balance: HashMap<String, bool>,
}

#[derive(Clone)]
pub struct FakeBilling {
    inner: Arc<Mutex<State_>>,
    pub url: String,
}

impl FakeBilling {
    pub async fn start() -> Self {
        let inner = Arc::new(Mutex::new(State_::default()));
        let app = Router::new()
            .route("/v1/wallets", post(ensure_wallet))
            .route("/v1/holds", post(create_hold))
            .route("/v1/holds/{id}/commit", post(commit))
            .route("/v1/holds/{id}/release", post(release))
            .with_state(inner.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self { inner, url }
    }

    /// A fake that was never started: a router wired to something else can still own one.
    pub fn unstarted() -> Self {
        Self {
            inner: Arc::new(Mutex::new(State_::default())),
            url: String::new(),
        }
    }

    pub fn set_balance(&self, kind: &str, owner: &str, micro: i64) {
        self.inner
            .lock()
            .unwrap()
            .wallets
            .insert((kind.to_owned(), owner.to_owned()), micro);
    }

    /// What `POST /v1/wallets` reports as the trial of a personal wallet.
    pub fn set_trial(&self, owner: &str, status: &str, expires_at: Option<&str>) {
        self.inner.lock().unwrap().trials.insert(
            owner.to_owned(),
            (status.to_owned(), expires_at.map(str::to_owned)),
        );
    }

    pub fn set_low_balance(&self, team: &str, low: bool) {
        self.inner
            .lock()
            .unwrap()
            .low_balance
            .insert(team.to_owned(), low);
    }

    pub fn set_trial_limit(&self, micro: i64) {
        self.inner.lock().unwrap().trial_limit_micro = Some(micro);
    }

    /// Balance, minus open holds.
    pub fn available(&self, kind: &str, owner: &str) -> i64 {
        let s = self.inner.lock().unwrap();
        available(&s, &(kind.to_owned(), owner.to_owned()))
    }

    pub fn balance(&self, kind: &str, owner: &str) -> i64 {
        *self
            .inner
            .lock()
            .unwrap()
            .wallets
            .get(&(kind.to_owned(), owner.to_owned()))
            .unwrap_or(&0)
    }

    pub fn holds(&self) -> Vec<Hold> {
        let mut v: Vec<(String, Hold)> = self
            .inner
            .lock()
            .unwrap()
            .holds
            .iter()
            .map(|(k, h)| (k.clone(), h.clone()))
            .collect();
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v.into_iter().map(|(_, h)| h).collect()
    }

    pub fn calls(&self) -> Vec<Call> {
        self.inner.lock().unwrap().calls.clone()
    }

    /// The maintenance sweep: every hold still open expires and gives its credit back.
    pub fn expire_open_holds(&self) {
        for h in self.inner.lock().unwrap().holds.values_mut() {
            if h.status == HoldStatus::Open {
                h.status = HoldStatus::Expired;
            }
        }
    }

    pub fn fail(&self, path_contains: &'static str, times: u32, status: u16, apply_first: bool) {
        self.inner.lock().unwrap().failures.push(Failure {
            path_contains,
            remaining: times,
            status,
            apply_first,
        });
    }

    pub async fn wait_for_calls(&self, n: usize) -> Vec<Call> {
        for _ in 0..300 {
            let c = self.calls();
            if c.len() >= n {
                return c;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        self.calls()
    }
}

fn available(s: &State_, owner: &(String, String)) -> i64 {
    let held: i64 = s
        .holds
        .values()
        .filter(|h| &h.owner == owner && h.status == HoldStatus::Open)
        .map(|h| h.amount)
        .sum();
    s.wallets.get(owner).copied().unwrap_or(0) - held
}

fn err(status: u16, code: &str, extra: Value) -> (u16, Value) {
    let mut e = json!({ "code": code, "message": code });
    if let (Some(o), Some(x)) = (e.as_object_mut(), extra.as_object()) {
        for (k, v) in x {
            o.insert(k.clone(), v.clone());
        }
    }
    (status, json!({ "error": e }))
}

fn respond((status, body): (u16, Value)) -> Response {
    (StatusCode::from_u16(status).unwrap(), Json(body)).into_response()
}

/// Shared prelude: auth, key, call log, replay, failure injection.
fn prelude(
    s: &mut State_,
    headers: &HeaderMap,
    path: &str,
    body: &Value,
) -> Result<String, Response> {
    let bearer = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if bearer != format!("Bearer {SERVICE_TOKEN}") {
        return Err(respond(err(401, "unauthorized", json!({}))));
    }
    let Some(key) = headers.get("idempotency-key").and_then(|v| v.to_str().ok()) else {
        return Err(respond(err(400, "idempotency_key_required", json!({}))));
    };
    let key = key.to_owned();
    s.calls.push(Call {
        path: path.to_owned(),
        key: key.clone(),
        body: body.clone(),
    });
    Ok(key)
}

async fn ensure_wallet(
    State(st): State<Arc<Mutex<State_>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let mut s = st.lock().unwrap();
    if let Err(r) = prelude(&mut s, &headers, "/v1/wallets", &body) {
        return r;
    }
    if let Some((status, _)) = take_failure(&mut s, "/v1/wallets") {
        return respond(err(status, "internal_error", json!({})));
    }
    let kind = body["owner_kind"].as_str().unwrap_or("").to_owned();
    let owner = body["owner_ref"].as_str().unwrap_or("").to_owned();
    let key = (kind.clone(), owner.clone());
    let total = s.wallets.get(&key).copied().unwrap_or(0);
    let avail = available(&s, &key);
    let mut v = json!({
        "wallet_id": format!("wal-{kind}-{owner}"),
        "owner_kind": kind,
        "owner_ref": owner,
        "balance": {
            "wallet_id": format!("wal-{kind}-{owner}"),
            "trial_micro": 0, "paid_micro": total, "held_micro": total - avail,
            "available_micro": avail, "trial_expires_at": null,
        },
    });
    if let Some(o) = v.as_object_mut() {
        if kind == "user" {
            let (status, exp) = s
                .trials
                .get(&owner)
                .cloned()
                .unwrap_or_else(|| ("unclaimed".into(), None));
            o.insert(
                "trial".into(),
                json!({ "status": status, "expires_at": exp }),
            );
        } else {
            let low = s.low_balance.get(&owner).copied().unwrap_or(false);
            o.insert("low_balance".into(), json!(low));
        }
    }
    respond((200, v))
}

fn take_failure(s: &mut State_, path: &str) -> Option<(u16, bool)> {
    let f = s
        .failures
        .iter_mut()
        .find(|f| path.contains(f.path_contains) && f.remaining > 0)?;
    f.remaining -= 1;
    Some((f.status, f.apply_first))
}

async fn create_hold(
    State(st): State<Arc<Mutex<State_>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let mut s = st.lock().unwrap();
    let key = match prelude(&mut s, &headers, "/v1/holds", &body) {
        Ok(k) => k,
        Err(r) => return r,
    };
    let failure = take_failure(&mut s, "/v1/holds");
    if let Some((status, false)) = failure {
        return respond(err(status, "internal_error", json!({})));
    }
    let reply = hold_logic(&mut s, &key, &body);
    if let Some((status, true)) = failure {
        return respond(err(status, "internal_error", json!({})));
    }
    respond(reply)
}

fn hold_logic(s: &mut State_, key: &str, body: &Value) -> (u16, Value) {
    let scoped = format!("hold:{key}");
    if let Some(r) = s.replies.get(&scoped) {
        return r.clone();
    }
    let kind = body["owner_kind"].as_str().unwrap_or("");
    let owner = body["owner_ref"].as_str().unwrap_or("");
    if kind == "team" && body["actor_account_id"].as_str().is_none_or(str::is_empty) {
        return err(400, "actor_required", json!({}));
    }
    if body["estimate"]["model"] == "mock-unpriced" {
        return err(422, "model_not_priced", json!({}));
    }
    let input = body["estimate"]["input_tokens"].as_i64().unwrap_or(0);
    let out = body["estimate"]["max_output_tokens"].as_i64().unwrap_or(0);
    let amount = (input + out) * 1000;
    let wallet = (kind.to_owned(), owner.to_owned());
    if let Some(limit) = s.trial_limit_micro
        && amount > limit
    {
        return err(
            402,
            "trial_hold_limit_exceeded",
            json!({"requested_micro": amount, "limit_micro": limit, "resumable": false}),
        );
    }
    let avail = available(s, &wallet);
    if amount > avail {
        return err(
            402,
            "insufficient_credit",
            json!({"requested_micro": amount, "available_micro": avail, "resumable": true}),
        );
    }
    s.next_id += 1;
    let id = format!("00000000-0000-0000-0000-{:012}", s.next_id);
    s.holds.insert(
        id.clone(),
        Hold {
            owner: wallet.clone(),
            amount,
            status: HoldStatus::Open,
            charged: 0,
            outcome: String::new(),
        },
    );
    let reply = (
        201,
        json!({
            "hold_id": id, "wallet_id": id, "held_micro": amount,
            "expires_at": "2026-12-07T12:15:00Z", "price_book_version": 1,
            "available_micro": available(s, &wallet),
        }),
    );
    s.replies.insert(scoped, reply.clone());
    reply
}

async fn commit(
    State(st): State<Arc<Mutex<State_>>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let mut s = st.lock().unwrap();
    let path = format!("/v1/holds/{id}/commit");
    let key = match prelude(&mut s, &headers, &path, &body) {
        Ok(k) => k,
        Err(r) => return r,
    };
    let failure = take_failure(&mut s, "commit");
    if let Some((status, false)) = failure {
        return respond(err(status, "internal_error", json!({})));
    }
    let reply = commit_logic(&mut s, &key, &id, &body);
    if let Some((status, true)) = failure {
        return respond(err(status, "internal_error", json!({})));
    }
    respond(reply)
}

fn commit_logic(s: &mut State_, key: &str, id: &str, body: &Value) -> (u16, Value) {
    let scoped = format!("commit:{key}");
    if let Some(r) = s.replies.get(&scoped) {
        return r.clone();
    }
    let Some(hold) = s.holds.get(id).cloned() else {
        return err(404, "hold_not_found", json!({}));
    };
    if hold.status != HoldStatus::Open {
        return err(409, "hold_not_open", json!({}));
    }
    // A helper line for a model with no price refuses the whole commit, like the real billing.
    if let Some(aux) = body["auxiliary"].as_array()
        && aux.iter().any(|l| l["model"] == "jev-unpriced")
    {
        return err(422, "model_not_priced", json!({}));
    }
    let t = &body["primary"]["tokens"];
    let n = |f: &str| t[f].as_i64().unwrap_or(0);
    let charge = n("input") * 1000
        + n("output") * 5000
        + n("cache_read") * 100
        + n("cache_write") * 1250
        + n("reasoning") * 5000;
    let charged = charge.min(hold.amount);
    if let Some(h) = s.holds.get_mut(id) {
        h.status = HoldStatus::Committed;
        h.charged = charged;
        h.outcome = body["outcome"].as_str().unwrap_or("").to_owned();
    }
    *s.wallets.entry(hold.owner.clone()).or_insert(0) -= charged;
    let reply = (
        200,
        json!({
            "hold_id": id, "wallet_id": id, "charged_micro": charged, "collected_micro": charged,
            "shortfall_micro": charge - charged, "released_micro": hold.amount - charged,
            "available_micro": available(s, &hold.owner),
        }),
    );
    s.replies.insert(scoped, reply.clone());
    reply
}

async fn release(
    State(st): State<Arc<Mutex<State_>>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let mut s = st.lock().unwrap();
    let path = format!("/v1/holds/{id}/release");
    if let Err(r) = prelude(&mut s, &headers, &path, &Value::Null) {
        return r;
    }
    if let Some((status, _)) = take_failure(&mut s, "release") {
        return respond(err(status, "internal_error", json!({})));
    }
    let Some(hold) = s.holds.get_mut(&id) else {
        return respond(err(404, "hold_not_found", json!({})));
    };
    match hold.status {
        HoldStatus::Open | HoldStatus::Released => {
            hold.status = HoldStatus::Released;
            respond((200, json!({"hold_id": id, "status": "released"})))
        }
        _ => respond(err(409, "hold_not_open", json!({}))),
    }
}
