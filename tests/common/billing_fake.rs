//! An in-memory billing service that follows `docs/billing-contract.openapi.yaml`, for tests.
//! It is test code only: the router repo never imports billing.

#![allow(dead_code, clippy::expect_used, clippy::unwrap_used)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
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
    /// The `api_key_id` the hold was asked with.
    pub api_key_id: Option<String>,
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

/// A top up as the fake keeps it (the real one is in the billing repo).
#[derive(Debug, Clone)]
pub struct Topup {
    pub id: String,
    pub account_id: String,
    pub owner: (String, String),
    pub amount: i64,
    pub fee: i64,
    pub channel: String,
    pub status: String,
    pub request: Value,
}

/// What the fake payment gateway behind the fake billing does.
#[derive(Default)]
struct Gateway {
    /// Top up calls that reached the payment gateway (the mock Xendit): one per new top up.
    created: u32,
    /// The next create fails with this status (503 busy, 502 refused).
    fail_with: Option<u16>,
}

#[derive(Default)]
struct State_ {
    topups: HashMap<String, Topup>,
    /// `(account, key)` to topup id.
    topup_keys: HashMap<(String, String), String>,
    /// Payments are not set up at billing (no Xendit configured).
    payments_off: bool,
    topup_rate_limited: bool,
    /// The code of a top up refused for its rate (`rate_limited` when empty).
    topup_rate_code: String,
    /// Fields of a billing with BorderPay (0.1.16), merged into every top up it shows.
    topup_extra: Value,
    /// Answer every new top up with `too_many_open_topups` and these pages, as billing lists them.
    open_topups: Option<Value>,
    gateway: Gateway,
    wallets: HashMap<(String, String), i64>,
    /// Price of a model as a percent of the base rates of this fake (default 100).
    model_rates: HashMap<String, i64>,
    holds: HashMap<String, Hold>,
    replies: HashMap<String, (u16, Value)>,
    calls: Vec<Call>,
    failures: Vec<Failure>,
    trial_limit_micro: Option<i64>,
    next_id: u64,
    /// owner ref -> (status, expires_at)
    trials: HashMap<String, (String, Option<String>)>,
    low_balance: HashMap<String, bool>,
    keys: Vec<FakeKey>,
    usage_rows: Vec<Value>,
    verify_calls: u32,
    /// What the trial claim saw: bearer token, idempotency key, client address, body.
    claims: Vec<(String, String, Option<String>, Value)>,
    claim_answer: Option<(u16, Value)>,
    /// BYOK as billing keeps it, per account.
    byok: HashMap<String, FakeByok>,
    route_fee_micro: i64,
    can_pay_route: bool,
    /// Every `POST /v1/service/byok/usage`, retries included.
    byok_usage_calls: u32,
    /// What `POST /v1/service/byok/usage` was sent, once per idempotency key.
    byok_usage: Vec<(String, Value)>,
    byok_hidden: bool,
    /// A billing from before team keys: `team_id` is ignored on the key calls.
    team_keys_unknown: bool,
    /// Answer `keys/verify` as a billing from before `has_limit` did.
    verify_without_has_limit: bool,
}

/// provider, label, api key, endpoint, workspace id
type FakeProviderKey = (String, String, String, Option<String>, Option<String>);

#[derive(Debug, Clone, Default)]
struct FakeByok {
    mode: String,
    pool: Value,
    /// provider, label, api key, endpoint
    keys: Vec<FakeProviderKey>,
}

#[derive(Debug, Clone)]
struct FakeKey {
    id: String,
    /// The owner: the account, or `team:<id>`.
    account: String,
    /// The member who made a team key.
    created_by: Option<String>,
    label: String,
    secret: String,
    revoked: bool,
    /// The daily limit, micro credits (the fake keeps only the day; the real billing has three).
    daily_limit: Option<i64>,
    /// Charged today on this key.
    used: i64,
}

#[derive(Clone)]
pub struct FakeBilling {
    inner: Arc<Mutex<State_>>,
    pub url: String,
}

/// The plaintext key billing would give the router, for a test to look for it in answers.
pub type StoredKey = (String, String, Option<String>);

impl FakeBilling {
    pub async fn start() -> Self {
        let inner = Arc::new(Mutex::new(State_ {
            can_pay_route: true,
            ..State_::default()
        }));
        let app = Router::new()
            .route("/v1/service/byok/keys", put(byok_put_key).get(byok_keys))
            .route("/v1/service/byok/keys/{provider}", delete(byok_delete_key))
            .route(
                "/v1/service/byok/settings",
                get(byok_settings).put(byok_put_settings),
            )
            .route("/v1/service/byok/resolve", post(byok_resolve))
            .route("/v1/service/byok/usage", post(byok_usage))
            .route("/v1/service/usage/summary", get(usage_summary))
            .route("/v1/price-book", get(price_book))
            .route("/v1/wallets", post(ensure_wallet))
            .route("/v1/holds", post(create_hold))
            .route("/v1/holds/{id}/commit", post(commit))
            .route("/v1/holds/{id}/release", post(release))
            .route("/v1/service/topups", post(create_topup))
            .route("/v1/service/topups/{id}", get(read_topup))
            .route("/v1/service/keys", post(create_key).get(list_keys))
            .route("/v1/service/keys/verify", post(verify_key))
            .route("/v1/service/keys/{id}", delete(revoke_key))
            .route("/v1/service/keys/{id}/limits", put(set_key_limits))
            .route("/v1/service/usage", get(usage))
            .route("/v1/trial/claim", post(claim_trial))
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
            inner: Arc::new(Mutex::new(State_ {
                can_pay_route: true,
                ..State_::default()
            })),
            url: String::new(),
        }
    }

    /// What a model costs as a percent of the fake's base rates, so a fallback can be cheaper
    /// or dearer than the tier's own model.
    pub fn set_model_rate(&self, model: &str, pct: i64) {
        self.inner
            .lock()
            .unwrap()
            .model_rates
            .insert(model.to_owned(), pct);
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

    /// Billing without a payment gateway configured: top up answers 503 `payments_not_configured`.
    pub fn set_payments_off(&self, off: bool) {
        self.inner.lock().unwrap().payments_off = off;
    }

    /// Top ups answer as a billing with BorderPay does (`customer_paid_idr`, `test_mode` and the rest).
    pub fn set_topup_extra(&self, extra: Value) {
        self.inner.lock().unwrap().topup_extra = extra;
    }

    /// A new top up is refused with `too_many_open_topups`, listing `pages` (flattened into `error`).
    pub fn set_open_topups(&self, pages: Value) {
        self.inner.lock().unwrap().open_topups = Some(pages);
    }

    pub fn set_topup_rate_code(&self, code: &str) {
        self.inner.lock().unwrap().topup_rate_code = code.to_owned();
    }

    pub fn set_topup_rate_limited(&self, on: bool) {
        self.inner.lock().unwrap().topup_rate_limited = on;
    }

    /// The payment gateway answers the next top up with this status (503 busy, 502 refused).
    pub fn fail_gateway(&self, status: u16) {
        self.inner.lock().unwrap().gateway.fail_with = Some(status);
    }

    /// Payments created at the (fake) payment gateway.
    pub fn gateway_payments(&self) -> u32 {
        self.inner.lock().unwrap().gateway.created
    }

    pub fn topups(&self) -> Vec<Topup> {
        let mut v: Vec<Topup> = self
            .inner
            .lock()
            .unwrap()
            .topups
            .values()
            .cloned()
            .collect();
        v.sort_by(|a, b| a.id.cmp(&b.id));
        v
    }

    /// The payer paid at the gateway.
    pub fn pay_topup(&self, id: &str) {
        if let Some(t) = self.inner.lock().unwrap().topups.get_mut(id) {
            t.status = "paid".into();
        }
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

    /// Usage rows `GET /v1/service/usage` returns, newest first (each has an `id`).
    pub fn set_usage(&self, rows: Vec<Value>) {
        self.inner.lock().unwrap().usage_rows = rows;
    }

    /// How many times the router asked billing whether a key is good.
    pub fn verify_calls(&self) -> u32 {
        self.inner.lock().unwrap().verify_calls
    }

    pub fn claims(&self) -> Vec<(String, String, Option<String>, Value)> {
        self.inner.lock().unwrap().claims.clone()
    }

    /// The next trial claim gets this answer instead of the default 200.
    pub fn set_claim_answer(&self, status: u16, body: Value) {
        self.inner.lock().unwrap().claim_answer = Some((status, body));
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

    /// Behave like a billing from before BYOK: the resolve call is unknown (404).
    /// Behave like a billing that does not know team keys yet.
    pub fn forget_team_keys(&self) {
        self.inner.lock().unwrap().team_keys_unknown = true;
    }

    /// A key billing holds, made outside the console calls: `(id, secret)`. `team` makes it a
    /// key of that team, made by `account`.
    pub fn add_key(&self, account: &str, team: Option<&str>) -> (String, String) {
        let mut s = self.inner.lock().unwrap();
        s.next_id += 1;
        let key = FakeKey {
            id: format!("00000000-0000-4000-8000-{:012}", s.next_id),
            account: team.map_or_else(|| account.to_owned(), |t| format!("team:{t}")),
            created_by: team.map(|_| account.to_owned()),
            label: "added".into(),
            secret: format!("grt_{:064x}", s.next_id),
            revoked: false,
            daily_limit: None,
            used: 0,
        };
        let out = (key.id.clone(), key.secret.clone());
        s.keys.push(key);
        out
    }

    /// Revoke a key the way the console would.
    pub fn revoke(&self, key_id: &str) {
        let mut s = self.inner.lock().unwrap();
        if let Some(k) = s.keys.iter_mut().find(|k| k.id == key_id) {
            k.revoked = true;
        }
    }

    /// Behave like a billing whose `keys/verify` has no `has_limit` yet.
    pub fn forget_has_limit(&self) {
        self.inner.lock().unwrap().verify_without_has_limit = true;
    }

    /// Give the key a daily limit (micro credits) and what it already used today.
    pub fn set_key_daily_limit(&self, key_id: &str, limit: Option<i64>, used: i64) {
        let mut s = self.inner.lock().unwrap();
        if let Some(k) = s.keys.iter_mut().find(|k| k.id == key_id) {
            k.daily_limit = limit;
            k.used = used;
        }
    }

    /// Every key billing holds, revoked or not: `(owner, created_by, revoked)`.
    pub fn keys(&self) -> Vec<(String, Option<String>, bool)> {
        let s = self.inner.lock().unwrap();
        s.keys
            .iter()
            .map(|k| (k.account.clone(), k.created_by.clone(), k.revoked))
            .collect()
    }

    pub fn hide_byok(&self) {
        self.inner.lock().unwrap().byok_hidden = true;
    }

    /// What the route fee would be and whether the wallet can pay it.
    pub fn set_route_fee(&self, micro: i64, can_pay: bool) {
        let mut s = self.inner.lock().unwrap();
        s.route_fee_micro = micro;
        s.can_pay_route = can_pay;
    }

    /// The BYOK reports of answered requests: idempotency key and body.
    /// How many times `byok/usage` was called, retries included.
    pub fn byok_usage_calls(&self) -> u32 {
        self.inner.lock().unwrap().byok_usage_calls
    }

    pub fn byok_usage(&self) -> Vec<(String, Value)> {
        self.inner.lock().unwrap().byok_usage.clone()
    }

    pub async fn wait_for_byok_usage(&self, n: usize) -> Vec<(String, Value)> {
        for _ in 0..300 {
            let u = self.byok_usage();
            if u.len() >= n {
                return u;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        self.byok_usage()
    }

    /// Provider, key and address stored for an account.
    /// Same, for a team wallet.
    pub fn byok_keys_of_team(&self, team: &str) -> Vec<StoredKey> {
        self.byok_keys_of(&format!("team:{team}"))
    }

    pub fn byok_keys_of(&self, account: &str) -> Vec<StoredKey> {
        self.inner
            .lock()
            .unwrap()
            .byok
            .get(account)
            .map(|b| {
                b.keys
                    .iter()
                    .map(|k| (k.0.clone(), k.2.clone(), k.3.clone()))
                    .collect()
            })
            .unwrap_or_default()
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
    if let Some(r) = s.replies.get(&scoped).cloned() {
        // Like billing: a replay only returns a hold that is still open.
        let still_open = r.1["hold_id"]
            .as_str()
            .and_then(|id| s.holds.get(id))
            .is_some_and(|h| h.status == HoldStatus::Open);
        return if still_open {
            r
        } else {
            err(409, "hold_not_open", json!({}))
        };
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
    // A key limit, like billing's `docs/api-key-limits.md` (day only).
    let api_key_id = body["api_key_id"].as_str().map(str::to_owned);
    if let Some(id) = &api_key_id {
        let Some(k) = s.keys.iter().find(|k| &k.id == id).cloned() else {
            return err(400, "invalid_request", json!({}));
        };
        if let Some(limit) = k.daily_limit {
            let held: i64 = s
                .holds
                .values()
                .filter(|h| h.status == HoldStatus::Open && h.api_key_id.as_ref() == Some(id))
                .map(|h| h.amount)
                .sum();
            let left = limit - k.used;
            let reason = if left <= 0 {
                Some("used_up")
            } else if amount > left {
                Some("too_large")
            } else if amount > left - held {
                Some("held")
            } else {
                None
            };
            if let Some(reason) = reason {
                let (code, retry) = if reason == "held" {
                    ("key_limit_held", 5)
                } else {
                    ("key_limit_exceeded", 3600)
                };
                return err(
                    429,
                    code,
                    json!({
                        "period": "daily", "reason": reason, "requested_micro": amount,
                        "used_micro": k.used, "held_micro": held, "limit_micro": limit,
                        "available_micro": (left - held).max(0),
                        "resets_at": "2026-12-07T17:00:00Z", "retry_after_secs": retry,
                        "resumable": false,
                    }),
                );
            }
        }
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
            api_key_id,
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
    // Like the real billing (`platform-key-usage.md`): a key id that is not a UUID refuses the
    // commit, null or no field is "no key".
    match &body["platform_key_id"] {
        Value::Null => {}
        Value::String(id) if uuid::Uuid::parse_str(id).is_ok() => {}
        _ => return err(400, "invalid_body", json!({})),
    }
    // A helper line for a model with no price refuses the whole commit, like the real billing.
    if let Some(aux) = body["auxiliary"].as_array()
        && aux.iter().any(|l| l["model"] == "jev-unpriced")
    {
        return err(422, "model_not_priced", json!({}));
    }
    let t = &body["primary"]["tokens"];
    let n = |f: &str| t[f].as_i64().unwrap_or(0);
    let base = n("input") * 1000
        + n("output") * 5000
        + n("cache_read") * 100
        + n("cache_write") * 1250
        + n("reasoning") * 5000;
    // Like the real billing: after a fallback the cheaper of the tier's model and the one that
    // answered is priced, with the real tokens. A tie keeps the tier's model.
    let rate = |s: &State_, m: &str| s.model_rates.get(m).copied().unwrap_or(100);
    let primary = (
        body["primary"]["provider"]
            .as_str()
            .unwrap_or("")
            .to_owned(),
        body["primary"]["model"].as_str().unwrap_or("").to_owned(),
    );
    let mut priced = primary.clone();
    if let Some(by) = body["served_by"].as_object() {
        let served = (
            by["provider"].as_str().unwrap_or("").to_owned(),
            by["model"].as_str().unwrap_or("").to_owned(),
        );
        if rate(s, &served.1) < rate(s, &primary.1) {
            priced = served;
        }
    }
    let charge = base * rate(s, &priced.1) / 100;
    let charged = charge.min(hold.amount);
    if let Some(h) = s.holds.get_mut(id) {
        h.status = HoldStatus::Committed;
        h.charged = charged;
        h.outcome = body["outcome"].as_str().unwrap_or("").to_owned();
    }
    if let Some(id) = &hold.api_key_id
        && let Some(k) = s.keys.iter_mut().find(|k| &k.id == id)
    {
        k.used += charged;
    }
    *s.wallets.entry(hold.owner.clone()).or_insert(0) -= charged;
    let reply = (
        200,
        json!({
            "hold_id": id, "wallet_id": id, "charged_micro": charged, "collected_micro": charged,
            "shortfall_micro": charge - charged, "released_micro": hold.amount - charged,
            "available_micro": available(s, &hold.owner),
            "priced_provider": priced.0, "priced_model": priced.1,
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

fn with_extra(mut v: Value, extra: &Value) -> Value {
    if let (Some(o), Some(x)) = (v.as_object_mut(), extra.as_object()) {
        for (k, val) in x {
            o.insert(k.clone(), val.clone());
        }
    }
    v
}

fn topup_view(t: &Topup) -> Value {
    let hosted = t.channel == "PAYMENT_SESSION";
    let actions = match t.channel.as_str() {
        "PAYMENT_SESSION" => {
            json!([{ "descriptor": "WEB_URL", "value": format!("https://checkout.xendit.test/web/{}", t.id) }])
        }
        "QRIS" => json!([{ "descriptor": "QR_STRING", "value": "00020101021226MOCKQR" }]),
        _ => json!([{ "descriptor": "VIRTUAL_ACCOUNT_NUMBER", "value": "88081234567890" }]),
    };
    let mut v = json!({
        "topup_id": t.id,
        "wallet_id": format!("wal-{}-{}", t.owner.0, t.owner.1),
        "status": t.status,
        "channel_code": t.channel,
        "amount_idr": t.amount,
        "fee_idr": t.fee,
        "total_idr": t.amount + t.fee,
        "expires_at": "2026-12-08T13:00:00Z",
        "created_at": "2026-12-08T12:00:00Z",
        "paid_at": null,
        "actions": actions,
        "account_id": t.account_id,
        "owner_kind": t.owner.0,
        "owner_ref": t.owner.1,
    });
    if let Some(o) = v.as_object_mut() {
        if hosted {
            o.insert(
                "payment_url".into(),
                json!(format!("https://checkout.xendit.test/web/{}", t.id)),
            );
        }
        if t.status == "paid" {
            o.insert("paid_at".into(), json!("2026-12-08T12:05:00Z"));
        }
    }
    v
}

async fn create_topup(
    State(st): State<Arc<Mutex<State_>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let mut s = st.lock().unwrap();
    let key = match prelude(&mut s, &headers, "/v1/service/topups", &body) {
        Ok(k) => k,
        Err(r) => return r,
    };
    if s.payments_off {
        return respond(err(503, "payments_not_configured", json!({})));
    }
    if s.topup_rate_limited {
        let code = if s.topup_rate_code.is_empty() {
            "rate_limited".to_owned()
        } else {
            s.topup_rate_code.clone()
        };
        let mut res = respond(err(429, &code, json!({})));
        res.headers_mut()
            .insert("retry-after", "7".parse().unwrap());
        return res;
    }
    let account = body["account_id"].as_str().unwrap_or("").to_owned();
    let owner = match body["wallet"].as_str() {
        Some("personal") => ("user".to_owned(), account.clone()),
        Some("team") => {
            let team = body["team_id"].as_str().unwrap_or("").to_owned();
            match body["team_role"].as_str() {
                None => return respond(err(404, "team_not_found", json!({}))),
                Some("owner") => ("team".to_owned(), team),
                Some(_) => return respond(err(403, "forbidden_role", json!({}))),
            }
        }
        _ => return respond(err(400, "invalid_request", json!({}))),
    };
    let amount = body["amount_idr"].as_i64().unwrap_or(0);
    if let Some(pages) = s.open_topups.clone() {
        return respond(err(
            400,
            "too_many_open_topups",
            json!({ "open_topups": pages }),
        ));
    }
    if let Some(existing) = s.topup_keys.get(&(account.clone(), key.clone())).cloned() {
        let t = s.topups.get(&existing).cloned().unwrap();
        if t.request != body {
            return respond(err(409, "idempotency_conflict", json!({})));
        }
        return respond((201, topup_view(&t)));
    }
    if amount < 50_000 {
        let mut e = err(400, "amount_too_small", json!({}));
        e.1["error"]["message"] = json!("the minimum top up is Rp 50000");
        return respond(e);
    }
    if let Some(status) = s.gateway.fail_with.take() {
        let code = if status == 502 {
            "payment_gateway_rejected"
        } else {
            "payment_gateway_unavailable"
        };
        return respond(err(status, code, json!({})));
    }
    s.gateway.created += 1;
    s.next_id += 1;
    let id = format!("00000000-0000-0000-0000-{:012}", 9_000 + s.next_id);
    let channel = body["channel_code"]
        .as_str()
        .unwrap_or("PAYMENT_SESSION")
        .to_owned();
    let fee = if channel.ends_with("_VIRTUAL_ACCOUNT") {
        4_000
    } else {
        0
    };
    let t = Topup {
        id: id.clone(),
        account_id: account.clone(),
        owner,
        amount,
        fee,
        channel,
        status: "pending".into(),
        request: body,
    };
    s.topup_keys.insert((account, key), id.clone());
    let view = topup_view(&t);
    s.topups.insert(id, t);
    respond((201, view))
}

async fn read_topup(
    State(st): State<Arc<Mutex<State_>>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let mut s = st.lock().unwrap();
    // A read carries no idempotency key.
    let bearer = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if bearer != format!("Bearer {SERVICE_TOKEN}") {
        return respond(err(401, "unauthorized", json!({})));
    }
    s.calls.push(Call {
        path: format!("/v1/service/topups/{id}"),
        key: String::new(),
        body: Value::Null,
    });
    if s.payments_off {
        return respond(err(503, "payments_not_configured", json!({})));
    }
    match s.topups.get(&id) {
        Some(t) => respond((200, with_extra(topup_view(t), &s.topup_extra))),
        None => respond(err(404, "topup_not_found", json!({}))),
    }
}

// ---------------------------------------------------------------- console calls

fn service_ok(headers: &HeaderMap) -> bool {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|b| b == format!("Bearer {SERVICE_TOKEN}"))
}

fn key_view(k: &FakeKey) -> Value {
    let mut v = json!({
        "id": k.id,
        "account_id": k.account,
        "label": k.label,
        "prefix": k.secret.chars().take(12).collect::<String>(),
        "created_at": "2026-12-08T00:00:00Z",
        "revoked_at": if k.revoked { json!("2026-12-08T01:00:00Z") } else { Value::Null },
    });
    if let Some(maker) = &k.created_by {
        v["created_by"] = json!(maker);
    }
    v
}

/// The owner of the keys a call is about, and the member for a team. A billing that does not
/// know team keys reads the account only.
fn key_owner(s: &State_, account: &str, team: Option<&str>) -> (String, Option<String>) {
    match team.filter(|_| !s.team_keys_unknown) {
        Some(t) => (format!("team:{t}"), Some(account.to_owned())),
        None => (account.to_owned(), None),
    }
}

async fn create_key(
    State(st): State<Arc<Mutex<State_>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !service_ok(&headers) {
        return respond(err(401, "unauthorized", json!({})));
    }
    let mut s = st.lock().unwrap();
    if body["team_id"].is_string() {
        log_proof(&mut s, "/v1/service/keys", &headers, &body);
    }
    let (account, created_by) = key_owner(
        &s,
        body["account_id"].as_str().unwrap_or(""),
        body["team_id"].as_str(),
    );
    // Ten active keys per owner, as billing counts them.
    if s.keys
        .iter()
        .filter(|k| !k.revoked && k.account == account)
        .count()
        >= 10
    {
        return respond(err(400, "invalid_request", json!({})));
    }
    s.next_id += 1;
    let key = FakeKey {
        id: format!("00000000-0000-4000-8000-{:012}", s.next_id),
        account,
        created_by,
        label: body["label"].as_str().unwrap_or("").to_owned(),
        secret: format!("grt_{:064x}", s.next_id),
        revoked: false,
        daily_limit: None,
        used: 0,
    };
    let mut view = key_view(&key);
    view["key"] = json!(key.secret);
    s.keys.push(key);
    respond((201, view))
}

async fn list_keys(
    State(st): State<Arc<Mutex<State_>>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !service_ok(&headers) {
        return respond(err(401, "unauthorized", json!({})));
    }
    let s = st.lock().unwrap();
    let (account, _) = key_owner(
        &s,
        q.get("account_id").map_or("", String::as_str),
        q.get("team_id").map(String::as_str),
    );
    let keys: Vec<Value> = s
        .keys
        .iter()
        .rev()
        .filter(|k| k.account == account)
        .map(key_view)
        .collect();
    respond((200, json!({ "keys": keys })))
}

async fn verify_key(
    State(st): State<Arc<Mutex<State_>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !service_ok(&headers) {
        return respond(err(401, "unauthorized", json!({})));
    }
    let mut s = st.lock().unwrap();
    s.verify_calls += 1;
    let presented = body["key"].as_str().unwrap_or("");
    match s.keys.iter().find(|k| !k.revoked && k.secret == presented) {
        Some(k) => {
            let mut v = json!({ "account_id": k.account, "key_id": k.id });
            if !s.verify_without_has_limit {
                v["has_limit"] = json!(k.daily_limit.is_some());
            }
            if let Some(limit) = k.daily_limit.filter(|l| k.used >= *l) {
                v["limit_reached"] = json!({
                    "period": "daily", "used_micro": k.used, "limit_micro": limit,
                    "resets_at": "2026-12-07T17:00:00Z",
                });
            }
            if let (Some(team), Some(maker)) = (k.account.strip_prefix("team:"), &k.created_by) {
                v["team_id"] = json!(team);
                v["created_by"] = json!(maker);
            }
            respond((200, v))
        }
        None => respond(err(404, "invalid_key", json!({}))),
    }
}

async fn revoke_key(
    State(st): State<Arc<Mutex<State_>>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !service_ok(&headers) {
        return respond(err(401, "unauthorized", json!({})));
    }
    let mut s = st.lock().unwrap();
    if q.contains_key("team_id") {
        log_proof(&mut s, "/v1/service/keys/{id}", &headers, &json!(q));
    }
    let (account, _) = key_owner(
        &s,
        q.get("account_id").map_or("", String::as_str),
        q.get("team_id").map(String::as_str),
    );
    match s
        .keys
        .iter_mut()
        .find(|k| k.id == id && k.account == account)
    {
        Some(k) => {
            k.revoked = true;
            StatusCode::NO_CONTENT.into_response()
        }
        None => respond(err(404, "key_not_found", json!({}))),
    }
}

async fn set_key_limits(
    State(st): State<Arc<Mutex<State_>>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    if !service_ok(&headers) {
        return respond(err(401, "unauthorized", json!({})));
    }
    let mut s = st.lock().unwrap();
    log_proof(&mut s, "/v1/service/keys/{id}/limits", &headers, &body);
    let (account, _) = key_owner(
        &s,
        body["account_id"].as_str().unwrap_or(""),
        body["team_id"].as_str(),
    );
    match s
        .keys
        .iter_mut()
        .find(|k| k.id == id && k.account == account)
    {
        Some(k) => {
            k.daily_limit = body["daily_micro"].as_i64();
            let limits = json!({
                "daily_micro": body["daily_micro"], "weekly_micro": body["weekly_micro"],
                "monthly_micro": body["monthly_micro"],
            });
            respond((200, json!({ "key_id": id, "limits": limits })))
        }
        None => respond(err(404, "key_not_found", json!({}))),
    }
}

async fn usage(
    State(st): State<Arc<Mutex<State_>>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !service_ok(&headers) {
        return respond(err(401, "unauthorized", json!({})));
    }
    let s = st.lock().unwrap();
    let before = q
        .get("before")
        .and_then(|b| b.parse::<i64>().ok())
        .unwrap_or(i64::MAX);
    let limit = q
        .get("limit")
        .and_then(|l| l.parse::<usize>().ok())
        .unwrap_or(50);
    let rows: Vec<Value> = s
        .usage_rows
        .iter()
        .filter(|r| r["id"].as_i64().unwrap_or(0) < before)
        .take(limit)
        .cloned()
        .collect();
    let next = if rows.len() >= limit {
        rows.last().map(|r| r["id"].clone())
    } else {
        None
    };
    respond((200, json!({ "usage": rows, "next_before": next })))
}

async fn claim_trial(
    State(st): State<Arc<Mutex<State_>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let text = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    let bearer = text("authorization")
        .and_then(|b| b.strip_prefix("Bearer ").map(str::to_owned))
        .unwrap_or_default();
    let mut s = st.lock().unwrap();
    s.claims.push((
        bearer,
        text("idempotency-key").unwrap_or_default(),
        text("x-client-ip"),
        body,
    ));
    match s.claim_answer.clone() {
        Some(a) => respond(a),
        None => respond((200, json!({ "trial": { "status": "active" } }))),
    }
}

// ------------------------------------------------------------------------------ BYOK

/// Whose BYOK rows a call is about: the team when `team_id` is given, else the account.
fn byok_owner(account: &str, team: Option<&str>) -> String {
    match team {
        Some(t) => format!("team:{t}"),
        None => account.to_owned(),
    }
}

fn body_owner(body: &Value) -> String {
    byok_owner(
        body["account_id"].as_str().unwrap_or(""),
        body["team_id"].as_str(),
    )
}

fn query_owner(q: &HashMap<String, String>) -> String {
    byok_owner(
        q.get("account_id").map_or("", String::as_str),
        q.get("team_id").map(String::as_str),
    )
}

/// Remember a team management call with the proof the router sent.
fn log_proof(s: &mut State_, path: &str, headers: &HeaderMap, body: &Value) {
    s.calls.push(Call {
        path: path.into(),
        key: headers
            .get("x-graphrt-proof")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned(),
        body: body.clone(),
    });
}

fn last4(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    chars[chars.len().saturating_sub(4)..].iter().collect()
}

async fn byok_put_key(
    State(st): State<Arc<Mutex<State_>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !service_ok(&headers) {
        return respond(err(401, "unauthorized", json!({})));
    }
    let mut s = st.lock().unwrap();
    log_proof(&mut s, "/v1/service/byok/keys", &headers, &body);
    let account = body_owner(&body);
    let provider = body["provider"].as_str().unwrap_or("").to_owned();
    let api_key = body["api_key"].as_str().unwrap_or("").to_owned();
    let label = body["label"].as_str().unwrap_or("").to_owned();
    let endpoint = body["endpoint"].as_str().map(str::to_owned);
    let entry = s.byok.entry(account).or_default();
    entry.keys.retain(|k| k.0 != provider);
    entry.keys.push((
        provider.clone(),
        label.clone(),
        api_key.clone(),
        endpoint.clone(),
        body["workspace_id"].as_str().map(str::to_owned),
    ));
    respond((
        200,
        json!({"provider": provider, "label": label, "last4": last4(&api_key),
               "endpoint": endpoint, "workspace_id": body["workspace_id"], "updated_at": "2026-12-08T00:00:00Z"}),
    ))
}

fn key_infos(b: &FakeByok) -> Vec<Value> {
    b.keys
        .iter()
        .map(|k| {
            json!({"provider": k.0, "label": k.1, "last4": last4(&k.2), "endpoint": k.3,
                        "updated_at": "2026-12-08T00:00:00Z"})
        })
        .collect()
}

async fn byok_keys(
    State(st): State<Arc<Mutex<State_>>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !service_ok(&headers) {
        return respond(err(401, "unauthorized", json!({})));
    }
    let s = st.lock().unwrap();
    let keys = s
        .byok
        .get(&query_owner(&q))
        .map(key_infos)
        .unwrap_or_default();
    respond((200, json!({ "keys": keys })))
}

async fn byok_delete_key(
    State(st): State<Arc<Mutex<State_>>>,
    headers: HeaderMap,
    Path(provider): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !service_ok(&headers) {
        return respond(err(401, "unauthorized", json!({})));
    }
    let mut s = st.lock().unwrap();
    let account = query_owner(&q);
    let Some(b) = s.byok.get_mut(&account) else {
        return respond(err(404, "key_not_found", json!({})));
    };
    let before = b.keys.len();
    b.keys.retain(|k| k.0 != provider);
    if b.keys.len() == before {
        return respond(err(404, "key_not_found", json!({})));
    }
    if b.keys.is_empty() {
        b.mode = "credit".into();
    }
    (StatusCode::NO_CONTENT, ()).into_response()
}

async fn byok_settings(
    State(st): State<Arc<Mutex<State_>>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !service_ok(&headers) {
        return respond(err(401, "unauthorized", json!({})));
    }
    let s = st.lock().unwrap();
    let b = s.byok.get(&query_owner(&q)).cloned().unwrap_or_default();
    let mode = if b.mode.is_empty() { "credit" } else { &b.mode };
    let pool = if b.pool.is_null() {
        json!({})
    } else {
        b.pool.clone()
    };
    respond((200, json!({ "mode": mode, "pool": pool })))
}

async fn byok_put_settings(
    State(st): State<Arc<Mutex<State_>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !service_ok(&headers) {
        return respond(err(401, "unauthorized", json!({})));
    }
    let mut s = st.lock().unwrap();
    log_proof(&mut s, "/v1/service/byok/settings", &headers, &body);
    let account = body_owner(&body);
    let b = s.byok.entry(account).or_default();
    b.mode = body["mode"].as_str().unwrap_or("credit").to_owned();
    b.pool = body["pool"].clone();
    respond((200, json!({ "mode": b.mode, "pool": b.pool })))
}

async fn byok_resolve(
    State(st): State<Arc<Mutex<State_>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !service_ok(&headers) {
        return respond(err(401, "unauthorized", json!({})));
    }
    let mut s = st.lock().unwrap();
    if s.byok_hidden {
        return (StatusCode::NOT_FOUND, ()).into_response();
    }
    s.calls.push(Call {
        path: "/v1/service/byok/resolve".into(),
        // The proof header the router sent (the caller's own credential).
        key: headers
            .get("x-graphrt-proof")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned(),
        body: body.clone(),
    });
    let b = s.byok.get(&body_owner(&body)).cloned().unwrap_or_default();
    let byok_on = b.mode == "byok";
    let keys: Vec<Value> = if byok_on {
        b.keys
            .iter()
            .map(|k| json!({"provider": k.0, "api_key": k.2, "endpoint": k.3, "workspace_id": k.4}))
            .collect()
    } else {
        Vec::new()
    };
    respond((
        200,
        json!({
            "mode": if byok_on { "byok" } else { "credit" },
            "pool": if b.pool.is_null() { json!({}) } else { b.pool },
            "keys": keys,
            "route_fee_micro": s.route_fee_micro,
            "can_pay_route": s.can_pay_route,
        }),
    ))
}

async fn byok_usage(
    State(st): State<Arc<Mutex<State_>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !service_ok(&headers) {
        return respond(err(401, "unauthorized", json!({})));
    }
    let Some(key) = headers.get("idempotency-key").and_then(|v| v.to_str().ok()) else {
        return respond(err(400, "idempotency_key_required", json!({})));
    };
    let mut s = st.lock().unwrap();
    s.byok_usage_calls += 1;
    if let Some((status, apply_first)) = take_failure(&mut s, "/v1/service/byok/usage") {
        if apply_first && !s.byok_usage.iter().any(|(k, _)| k == key) {
            s.byok_usage.push((key.to_owned(), body));
        }
        // A 503 says what billing 0.1.14 says when one wallet has too many requests at once.
        let code = if status == 503 {
            "wallet_busy"
        } else {
            "internal_error"
        };
        return respond(err(status, code, json!({})));
    }
    if !s.byok_usage.iter().any(|(k, _)| k == key) {
        s.byok_usage.push((key.to_owned(), body));
    }
    let fee = s.route_fee_micro;
    respond((
        200,
        json!({"fee_micro": fee, "collected_micro": fee, "free_requests_left": null}),
    ))
}

/// The price book: two models the mock serves, and one no provider of the router serves.
async fn price_book(headers: HeaderMap) -> Response {
    if !service_ok(&headers) {
        return respond(err(401, "unauthorized", json!({})));
    }
    respond((
        200,
        json!({
            "version": 1, "effective_at": "2026-12-01T00:00:00Z",
            "models": [
                {"provider": "mock", "model": "mock-small", "tier": "small"},
                {"provider": "mock", "model": "mock-large", "tier": "large"},
                {"provider": "elsewhere", "model": "unserved-model", "tier": null}
            ]
        }),
    ))
}

async fn usage_summary(
    State(st): State<Arc<Mutex<State_>>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !service_ok(&headers) {
        return respond(err(401, "unauthorized", json!({})));
    }
    let _ = st;
    let days: usize = q.get("days").and_then(|d| d.parse().ok()).unwrap_or(30);
    // A team's summary names who used it; one of them is someone collab no longer knows.
    let members = q.get("team_id").map(|_| {
        json!([
            {"actor": "acct_olga", "requests": 9, "byok_requests": 9, "tokens": 4000, "charged_micro": 0},
            {"actor": "acct_gone", "requests": 1, "byok_requests": 1, "tokens": 10, "charged_micro": 0},
        ])
    });
    respond((
        200,
        json!({
            "members": members,
            "days": (0..days).map(|i| json!({"date": format!("2026-12-{:02}", i + 1), "requests": 0,
                "byok_requests": 0, "tokens": 0, "token_charged_micro": 0, "route_fee_micro": 0})).collect::<Vec<_>>(),
            "models": [],
            "today": {"requests": 0, "byok_requests": 0, "tokens": 0, "token_charged_micro": 0, "route_fee_micro": 0},
            "month": {"requests": 0, "byok_requests": 0, "tokens": 0, "token_charged_micro": 0, "route_fee_micro": 0},
            "free_requests_left": null,
            "route_fee_micro": 0,
            "free_requests_per_month": 0,
        }),
    ))
}
