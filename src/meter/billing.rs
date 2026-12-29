//! `BillingMeter`: a thin HTTP client for a billing service that implements
//! `docs/billing-contract.openapi.yaml`. No price, margin or rate lives here.

use std::time::Duration;

use async_trait::async_trait;
use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};

use super::{
    ByokWho, CommitRequest, ConsoleError, KeyLimitReached, KeyLimitRefusal, KeyOwner, Meter,
    MeterError, OpenTopup, OwnerKind, PricedAs, Reservation, ReserveRequest, Settlement,
    TopupError, TopupInfo, TopupRequest, TopupWallet, TrialClaim, TrialInfo, WalletInfo,
};
use crate::provider::Usage;

#[derive(Debug, Clone)]
pub struct BillingSettings {
    /// Base URL of the billing service, no trailing path.
    pub base_url: String,
    pub service_token: String,
    /// How long a hold lives when nobody settles it. Longer than the longest stream.
    pub hold_ttl_secs: i64,
    /// Tries per call (first try included) for network errors and 5xx.
    pub attempts: u32,
    /// Wait before the second try. It doubles for each further try.
    pub retry_delay: Duration,
    /// Time limit for one HTTP call.
    pub timeout: Duration,
}

impl BillingSettings {
    pub fn new(base_url: impl Into<String>, service_token: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            service_token: service_token.into(),
            hold_ttl_secs: 900,
            attempts: 3,
            retry_delay: Duration::from_millis(100),
            timeout: Duration::from_secs(10),
        }
    }
}

pub struct BillingMeter {
    http: Client,
    settings: BillingSettings,
}

/// What one HTTP exchange came to.
enum Answer {
    Ok(Value),
    /// The call reached billing and billing said no.
    Refused {
        status: StatusCode,
        body: Value,
    },
    /// Network error, timeout or 5xx. Worth another try.
    Transient,
}

impl BillingMeter {
    pub fn new(settings: BillingSettings) -> Result<Self, reqwest::Error> {
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .timeout(settings.timeout)
            .build()?;
        Ok(Self { http, settings })
    }

    async fn once(&self, path: &str, key: &str, body: Option<&Value>) -> Answer {
        let url = format!("{}{}", self.settings.base_url, path);
        let mut req = self
            .http
            .request(Method::POST, url)
            .bearer_auth(&self.settings.service_token)
            .header("idempotency-key", key);
        if let Some(body) = body {
            req = req.json(body);
        } else {
            req = req.header("content-type", "application/json").body("{}");
        }
        let Ok(res) = req.send().await else {
            return Answer::Transient;
        };
        let status = res.status();
        if status.is_server_error() {
            return Answer::Transient;
        }
        // An unreadable body from a 2xx is treated as empty and fails later where it matters.
        let body: Value = res.json().await.unwrap_or(Value::Null);
        if status.is_success() {
            Answer::Ok(body)
        } else {
            Answer::Refused { status, body }
        }
    }

    /// POST with retries. Every write carries an idempotency key, so a retry after a lost
    /// answer replays the first result instead of charging twice.
    async fn call(&self, path: &str, key: &str, body: Option<&Value>) -> Result<Value, Refusal> {
        let mut delay = self.settings.retry_delay;
        for attempt in 1..=self.settings.attempts.max(1) {
            match self.once(path, key, body).await {
                Answer::Ok(v) => return Ok(v),
                Answer::Refused { status, body } => return Err(Refusal::Refused { status, body }),
                Answer::Transient => {
                    if attempt < self.settings.attempts {
                        tokio::time::sleep(delay).await;
                        delay = delay.saturating_mul(2);
                    }
                }
            }
        }
        Err(Refusal::Unavailable)
    }
}

/// What billing said to a top up call: the status, the body and `Retry-After`.
struct Exchange {
    status: StatusCode,
    body: Value,
    retry_after_secs: Option<u64>,
}

impl BillingMeter {
    /// One top up call. Unlike the hold calls a 5xx is not retried blindly: billing's 503 can
    /// say `payments_not_configured` or that the gateway is busy, and the caller needs to hear
    /// which. Only a lost connection is tried again (the idempotency key makes it safe).
    async fn exchange(
        &self,
        method: Method,
        path: &str,
        key: Option<&str>,
        body: Option<&Value>,
    ) -> Result<Exchange, TopupError> {
        let mut delay = self.settings.retry_delay;
        for attempt in 1..=self.settings.attempts.max(1) {
            let mut req = self
                .http
                .request(method.clone(), format!("{}{path}", self.settings.base_url))
                .bearer_auth(&self.settings.service_token);
            if let Some(key) = key {
                req = req.header("idempotency-key", key);
            }
            if let Some(body) = body {
                req = req.json(body);
            }
            match req.send().await {
                Ok(res) => {
                    let status = res.status();
                    let retry_after_secs = res
                        .headers()
                        .get(reqwest::header::RETRY_AFTER)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.trim().parse().ok());
                    let body = res.json().await.unwrap_or(Value::Null);
                    return Ok(Exchange {
                        status,
                        body,
                        retry_after_secs,
                    });
                }
                Err(_) if attempt < self.settings.attempts => {
                    tokio::time::sleep(delay).await;
                    delay = delay.saturating_mul(2);
                }
                Err(_) => {}
            }
        }
        Err(TopupError::Unavailable)
    }
}

/// How a failed answer of the console calls reads to the caller.
fn console_failure(x: &Exchange) -> ConsoleError {
    let code = error_code(&x.body);
    let message = x.body["error"]["message"].as_str().unwrap_or_default();
    match x.status.as_u16() {
        404 => ConsoleError::NotFound,
        429 => ConsoleError::RateLimited {
            retry_after_secs: x.retry_after_secs.unwrap_or(1).max(1),
        },
        status @ (400 | 401 | 402 | 403 | 409 | 422) => ConsoleError::Refused {
            status,
            code: code.to_owned(),
            message: message.to_owned(),
        },
        // A billing without the setting that feature needs (BYOK master key): not "down".
        503 if code == "not_configured" => ConsoleError::NotConfigured,
        500..=599 => ConsoleError::Unavailable,
        status => ConsoleError::Rejected(format!("{status} {code}")),
    }
}

impl BillingMeter {
    /// A call of the console endpoints. `bearer` is the service token, except for the trial
    /// claim, where billing wants the account's own token. A call that is not safe to repeat
    /// (`retry` false) is tried once: a lost answer must not make a second key.
    async fn console_exchange(
        &self,
        method: Method,
        path: &str,
        bearer: &str,
        headers: &[(&str, &str)],
        body: Option<&Value>,
        retry: bool,
    ) -> Result<Exchange, ConsoleError> {
        let attempts = if retry {
            self.settings.attempts.max(1)
        } else {
            1
        };
        let mut delay = self.settings.retry_delay;
        for attempt in 1..=attempts {
            let mut req = self
                .http
                .request(method.clone(), format!("{}{path}", self.settings.base_url))
                .bearer_auth(bearer);
            for (name, value) in headers {
                req = req.header(*name, *value);
            }
            if let Some(body) = body {
                req = req.json(body);
            }
            match req.send().await {
                Ok(res) => {
                    let status = res.status();
                    let retry_after_secs = res
                        .headers()
                        .get(reqwest::header::RETRY_AFTER)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.trim().parse().ok());
                    let body = if status == StatusCode::NO_CONTENT {
                        Value::Null
                    } else {
                        res.json().await.unwrap_or(Value::Null)
                    };
                    return Ok(Exchange {
                        status,
                        body,
                        retry_after_secs,
                    });
                }
                Err(_) if attempt < attempts => {
                    tokio::time::sleep(delay).await;
                    delay = delay.saturating_mul(2);
                }
                Err(_) => {}
            }
        }
        Err(ConsoleError::Unavailable)
    }

    /// A BYOK console call. For a team the person's own credential goes along, so billing
    /// checks the role itself instead of believing the router.
    async fn byok_json(
        &self,
        method: Method,
        path: String,
        who: &ByokWho<'_>,
        body: Option<Value>,
    ) -> Result<Value, ConsoleError> {
        self.owner_json(method, path, who, body, true).await
    }

    /// A console call about an account or a team (see [`Self::byok_json`]). `retry` false for a
    /// call that must not happen twice.
    async fn owner_json(
        &self,
        method: Method,
        path: String,
        who: &ByokWho<'_>,
        body: Option<Value>,
        retry: bool,
    ) -> Result<Value, ConsoleError> {
        let token = self.settings.service_token.clone();
        let headers: Vec<(&str, &str)> = if who.team_id.is_some() {
            vec![("x-graphrt-proof", who.proof)]
        } else {
            Vec::new()
        };
        let x = self
            .console_exchange(method, &path, &token, &headers, body.as_ref(), retry)
            .await?;
        if x.status.is_success() {
            Ok(x.body)
        } else {
            Err(console_failure(&x))
        }
    }

    async fn service_json(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        retry: bool,
    ) -> Result<Value, ConsoleError> {
        let token = self.settings.service_token.clone();
        let x = self
            .console_exchange(method, path, &token, &[], body, retry)
            .await?;
        if x.status.is_success() {
            Ok(x.body)
        } else {
            Err(console_failure(&x))
        }
    }
}

/// `account_id` and, for a team, `team_id`, merged into the fields of a BYOK call.
fn owner_body(who: &ByokWho<'_>, mut fields: Value) -> Value {
    fields["account_id"] = json!(who.account_id);
    if let Some(team) = who.team_id {
        fields["team_id"] = json!(team);
    }
    fields
}

fn owner_query(who: &ByokWho<'_>) -> String {
    let mut q = format!("account_id={}", encode(who.account_id));
    if let Some(team) = who.team_id {
        q.push_str(&format!("&team_id={}", encode(team)));
    }
    q
}

fn topup_failure(x: &Exchange) -> TopupError {
    let code = error_code(&x.body);
    let message = x.body["error"]["message"].as_str().unwrap_or_default();
    match (x.status.as_u16(), code) {
        (_, "payments_not_configured") => TopupError::NotConfigured,
        (400 | 409, _) => TopupError::Refused {
            status: x.status.as_u16(),
            code: code.to_owned(),
            message: message.to_owned(),
            open_topups: if code == "too_many_open_topups" {
                open_topups(&x.body["error"]["open_topups"])
            } else {
                Vec::new()
            },
        },
        (403, "forbidden_role") => TopupError::Forbidden,
        (404, _) => TopupError::NotFound,
        (429, _) => TopupError::RateLimited {
            retry_after_secs: x.retry_after_secs.unwrap_or(1).max(1),
            code: code.to_owned(),
        },
        (502 | 503, c) if c.starts_with("payment_gateway_") => {
            TopupError::Gateway(x.status.as_u16())
        }
        (500..=599, _) => TopupError::Unavailable,
        (status, code) => TopupError::Rejected(format!("{status} {code}")),
    }
}

/// Most pages a list of open pages carries on: billing allows 3 per account.
const MAX_OPEN_TOPUPS: usize = 10;

/// The unpaid pages billing lists with `too_many_open_topups` (flattened into `error`, its
/// `details`). Only the four fields that let the caller pay one, each checked: a page that does not
/// read as one is left out, a link that is not `https` is dropped. Nothing else of billing's goes on.
fn open_topups(v: &Value) -> Vec<OpenTopup> {
    let Some(list) = v.as_array() else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|t| {
            let topup_id = t["topup_id"].as_str()?;
            uuid::Uuid::parse_str(topup_id).ok()?;
            Some(OpenTopup {
                topup_id: topup_id.to_owned(),
                amount_idr: t["amount_idr"].as_i64().filter(|a| *a > 0)?,
                expires_at: t["expires_at"]
                    .as_str()
                    .filter(|e| e.len() <= 64)?
                    .to_owned(),
                payment_url: t["payment_url"]
                    .as_str()
                    .filter(|u| u.starts_with("https://") && u.len() <= 2048)
                    .map(str::to_owned),
            })
        })
        .take(MAX_OPEN_TOPUPS)
        .collect()
}

/// A short word of billing's (`customer`, `qris`): letters, digits and `_`, at most 32. Anything else is
/// read as absent rather than passed on.
fn word(v: &Value) -> Option<String> {
    v.as_str()
        .filter(|w| {
            !w.is_empty()
                && w.len() <= 32
                && w.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
        .map(str::to_owned)
}

fn topup_info(v: &Value) -> Result<TopupInfo, TopupError> {
    let bad = || TopupError::Rejected("unreadable top up".into());
    let text = |f: &str| v[f].as_str().map(str::to_owned);
    let owner_kind = match v["owner_kind"].as_str() {
        Some("user") => OwnerKind::User,
        Some("team") => OwnerKind::Team,
        _ => return Err(bad()),
    };
    Ok(TopupInfo {
        topup_id: text("topup_id").ok_or_else(bad)?,
        status: text("status").ok_or_else(bad)?,
        amount_idr: v["amount_idr"].as_i64().ok_or_else(bad)?,
        fee_idr: v["fee_idr"].as_i64().ok_or_else(bad)?,
        total_idr: v["total_idr"].as_i64().ok_or_else(bad)?,
        expires_at: text("expires_at").ok_or_else(bad)?,
        paid_at: text("paid_at"),
        payment_url: text("payment_url"),
        channel_code: text("channel_code"),
        actions: v["actions"].clone(),
        account_id: text("account_id").ok_or_else(bad)?,
        owner_kind,
        owner_ref: text("owner_ref").ok_or_else(bad)?,
        // A billing from before BorderPay (0.1.15 and older) sends none of these: absent, and not a test.
        customer_paid_idr: v["customer_paid_idr"].as_i64(),
        gateway_fee_idr: v["gateway_fee_idr"].as_i64(),
        fee_borne_by: word(&v["fee_borne_by"]).filter(|w| w == "customer" || w == "merchant"),
        payment_method: word(&v["payment_method"]),
        test_mode: v["test_mode"].as_bool() == Some(true),
    })
}

/// Who a key speaks for, from the answer of `keys/verify`. For a key of a team billing names
/// the team (`team_id`) and the member who made it (`created_by`), and puts the team wallet in
/// `account_id`. Anything else that is not a plain account is no owner at all.
fn key_owner(v: &Value) -> Option<KeyOwner> {
    let text = |f: &str| v[f].as_str().filter(|t| !t.is_empty()).map(str::to_owned);
    let key_id = text("key_id")?;
    let limit_reached = limit_reached(&v["limit_reached"]);
    // Only an explicit `true`: a billing from before the field answers without it.
    let has_limit = v["has_limit"].as_bool() == Some(true);
    match text("team_id") {
        Some(team) => Some(KeyOwner {
            account_id: text("created_by")?,
            key_id,
            team_id: Some(team),
            limit_reached,
            has_limit,
        }),
        None => {
            let account_id = text("account_id")?;
            (!account_id.starts_with("team:")).then_some(KeyOwner {
                account_id,
                key_id,
                team_id: None,
                limit_reached,
                has_limit,
            })
        }
    }
}

/// `limit_reached` of `keys/verify`. Anything unreadable is no limit reached: the hold of a
/// credit request is still checked by billing itself.
fn limit_reached(v: &Value) -> Option<KeyLimitReached> {
    Some(KeyLimitReached {
        period: v["period"].as_str()?.to_owned(),
        used_micro: v["used_micro"].as_i64()?,
        limit_micro: v["limit_micro"].as_i64()?,
        resets_at: v["resets_at"].as_str()?.to_owned(),
    })
}

/// A hold refused for a limit of its API key (429 `key_limit_exceeded` or `key_limit_held`).
fn key_limit(code: &'static str, e: &Value) -> MeterError {
    let text = |f: &str| e[f].as_str().unwrap_or_default().to_owned();
    let fallback = if code == "key_limit_held" { 5 } else { 60 };
    MeterError::KeyLimit(Box::new(KeyLimitRefusal {
        code,
        period: text("period"),
        reason: text("reason"),
        requested_micro: int(e, "requested_micro"),
        used_micro: int(e, "used_micro"),
        held_micro: int(e, "held_micro"),
        limit_micro: int(e, "limit_micro"),
        available_micro: int(e, "available_micro"),
        resets_at: text("resets_at"),
        retry_after_secs: e["retry_after_secs"].as_u64().unwrap_or(fallback).max(1),
    }))
}

enum Refusal {
    Refused { status: StatusCode, body: Value },
    Unavailable,
}

/// The header billing reads the client address from (`BILLING_CLIENT_IP_HEADER` there).
const CLIENT_IP_HEADER: &str = "x-client-ip";

/// Percent-encode a value for a query string or a path segment.
fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn error_code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or("unknown")
}

/// A platform key id as the commit takes it (billing's `docs/platform-key-usage.md`): a UUID,
/// sent in its usual form. Billing refuses anything else with `invalid_body` and does not apply
/// the commit, so an id that is not one (it did not come from billing) is left out instead.
fn key_id(id: &str) -> Option<String> {
    uuid::Uuid::parse_str(id)
        .ok()
        .map(|u| u.hyphenated().to_string())
}

fn line(provider: &str, model: &str, u: Usage) -> Value {
    json!({
        "provider": provider,
        "model": model,
        "tokens": {
            "input": u.input,
            "output": u.output,
            "cache_read": u.cache_read,
            "cache_write": u.cache_write,
            "reasoning": u.reasoning,
        },
    })
}

fn int(v: &Value, field: &str) -> i64 {
    v[field].as_i64().unwrap_or(0)
}

/// Translate a refusal of `POST /v1/holds`.
fn reserve_refusal(status: StatusCode, body: &Value) -> MeterError {
    let e = &body["error"];
    match (status, error_code(body)) {
        (StatusCode::PAYMENT_REQUIRED, "insufficient_credit") => MeterError::InsufficientCredit {
            requested_micro: int(e, "requested_micro"),
            available_micro: int(e, "available_micro"),
            resumable: e["resumable"].as_bool().unwrap_or(true),
        },
        (StatusCode::PAYMENT_REQUIRED, "trial_hold_limit_exceeded") => MeterError::TrialLimit {
            requested_micro: int(e, "requested_micro"),
            limit_micro: int(e, "limit_micro"),
        },
        (StatusCode::PAYMENT_REQUIRED, "member_cap_exceeded") => MeterError::MemberCap {
            requested_micro: int(e, "requested_micro"),
            used_micro: int(e, "used_micro"),
            cap_micro: int(e, "cap_micro"),
        },
        (StatusCode::TOO_MANY_REQUESTS, "key_limit_exceeded") => key_limit("key_limit_exceeded", e),
        (StatusCode::TOO_MANY_REQUESTS, "key_limit_held") => key_limit("key_limit_held", e),
        (StatusCode::UNPROCESSABLE_ENTITY, "model_not_priced") => MeterError::ModelNotPriced,
        (StatusCode::FORBIDDEN, "wallet_frozen") => MeterError::WalletFrozen,
        // The hold of this request id was already used: nothing may run on it.
        (StatusCode::CONFLICT, "hold_not_open") => MeterError::HoldClosed,
        (_, code) => MeterError::Rejected(format!("{} {code}", status.as_u16())),
    }
}

fn closed_or_rejected(status: StatusCode, body: &Value) -> MeterError {
    match (status, error_code(body)) {
        (StatusCode::CONFLICT, "hold_not_open") | (StatusCode::NOT_FOUND, "hold_not_found") => {
            MeterError::HoldClosed
        }
        (_, code) => MeterError::Rejected(format!("{} {code}", status.as_u16())),
    }
}

#[async_trait]
impl Meter for BillingMeter {
    fn charges(&self) -> bool {
        true
    }

    async fn reserve(&self, req: &ReserveRequest) -> Result<Reservation, MeterError> {
        let p = &req.principal;
        let mut body = json!({
            "owner_kind": p.kind.as_str(),
            "owner_ref": p.owner_ref,
            "actor_account_id": p.actor,
            "request_id": req.request_id,
            "ttl_seconds": self.settings.hold_ttl_secs,
            "estimate": {
                "provider": req.provider,
                "model": req.model,
                "input_tokens": req.input_tokens,
                "max_output_tokens": req.max_output_tokens,
            },
        });
        if let Some(obj) = body.as_object_mut() {
            if p.kind == OwnerKind::Team {
                obj.insert("context_team_id".into(), json!(p.owner_ref));
            }
            if let Some(run) = &req.run_id {
                obj.insert("run_id".into(), json!(run));
            }
            if let Some(source) = req.source {
                obj.insert("source".into(), json!(source.as_str()));
            }
            // Only an id billing gave (a UUID); anything else is left out, as for platform keys.
            if let Some(id) = req.api_key_id.as_deref().and_then(key_id) {
                obj.insert("api_key_id".into(), json!(id));
            }
        }
        let key = match req.attempt {
            0 => format!("hold:{}", req.request_id),
            n => format!("hold:{}:fit{n}", req.request_id),
        };
        match self.call("/v1/holds", &key, Some(&body)).await {
            Ok(v) => {
                let hold_id = v["hold_id"]
                    .as_str()
                    .ok_or_else(|| MeterError::Rejected("hold without id".into()))?
                    .to_owned();
                Ok(Reservation {
                    hold_id: Some(hold_id),
                    request_id: req.request_id.clone(),
                    held_micro: int(&v, "held_micro"),
                    available_after_micro: v["available_micro"].as_i64(),
                })
            }
            Err(Refusal::Refused { status, body }) => Err(reserve_refusal(status, &body)),
            Err(Refusal::Unavailable) => Err(MeterError::Unavailable),
        }
    }

    async fn commit(
        &self,
        reservation: &Reservation,
        commit: &CommitRequest,
    ) -> Result<Settlement, MeterError> {
        let Some(hold_id) = &reservation.hold_id else {
            return Ok(Settlement::default());
        };
        let u = commit.usage;
        let outcome = if commit.usage_estimated {
            format!("{}+estimated", commit.outcome)
        } else {
            commit.outcome.to_owned()
        };
        let mut body = json!({
            "primary": line(&commit.provider, &commit.model, u),
            "outcome": outcome,
        });
        if let Some(obj) = body.as_object_mut() {
            if let Some(tier) = commit.route_tier {
                obj.insert("route_tier".into(), json!(tier));
            }
            if let Some(by) = &commit.served_by {
                obj.insert(
                    "served_by".into(),
                    json!({ "provider": by.provider, "model": by.model }),
                );
            }
            if let Some(id) = commit.platform_key_id.as_deref().and_then(key_id) {
                obj.insert("platform_key_id".into(), json!(id));
            }
        }
        let path = format!("/v1/holds/{hold_id}/commit");
        let key = format!("commit:{}", reservation.request_id);
        let answer = self.call(&path, &key, Some(&body)).await;
        match answer {
            Ok(v) => Ok(Settlement {
                available_micro: v["available_micro"].as_i64(),
                charged_micro: v["charged_micro"].as_i64(),
                priced: match (v["priced_provider"].as_str(), v["priced_model"].as_str()) {
                    (Some(provider), Some(model)) => Some(PricedAs {
                        provider: provider.to_owned(),
                        model: model.to_owned(),
                    }),
                    _ => None,
                },
            }),
            Err(Refusal::Refused { status, body }) => Err(closed_or_rejected(status, &body)),
            Err(Refusal::Unavailable) => Err(MeterError::Unavailable),
        }
    }

    async fn wallet(&self, kind: OwnerKind, owner_ref: &str) -> Result<WalletInfo, MeterError> {
        let body = json!({ "owner_kind": kind.as_str(), "owner_ref": owner_ref });
        // Billing does not use the key for this call: asking for a wallet is safe to repeat.
        let key = format!("wallet:{}:{owner_ref}", kind.as_str());
        match self.call("/v1/wallets", &key, Some(&body)).await {
            Ok(v) => {
                let b = &v["balance"];
                Ok(WalletInfo {
                    wallet_id: v["wallet_id"].as_str().unwrap_or_default().to_owned(),
                    available_micro: int(b, "available_micro"),
                    paid_micro: int(b, "paid_micro"),
                    trial_micro: int(b, "trial_micro"),
                    held_micro: int(b, "held_micro"),
                    trial: v["trial"]["status"].as_str().map(|status| TrialInfo {
                        status: status.to_owned(),
                        expires_at: v["trial"]["expires_at"].as_str().map(str::to_owned),
                    }),
                    low_balance: v["low_balance"].as_bool(),
                })
            }
            Err(Refusal::Refused { status, body }) => Err(MeterError::Rejected(format!(
                "{} {}",
                status.as_u16(),
                error_code(&body)
            ))),
            Err(Refusal::Unavailable) => Err(MeterError::Unavailable),
        }
    }

    async fn start_topup(&self, req: &TopupRequest) -> Result<TopupInfo, TopupError> {
        let mut body = json!({
            "account_id": req.account_id,
            "amount_idr": req.amount_idr,
        });
        if let Some(obj) = body.as_object_mut() {
            match &req.wallet {
                TopupWallet::Personal => {
                    obj.insert("wallet".into(), json!("personal"));
                }
                TopupWallet::Team(team) => {
                    obj.insert("wallet".into(), json!("team"));
                    obj.insert("team_id".into(), json!(team));
                    if let Some(role) = req.team_role {
                        obj.insert("team_role".into(), json!(role.as_str()));
                    }
                }
            }
            if let Some(channel) = &req.channel_code {
                obj.insert("channel_code".into(), json!(channel));
            }
        }
        let x = self
            .exchange(
                Method::POST,
                "/v1/service/topups",
                Some(&req.idempotency_key),
                Some(&body),
            )
            .await?;
        if x.status.is_success() {
            topup_info(&x.body)
        } else {
            Err(topup_failure(&x))
        }
    }

    async fn topup(&self, topup_id: &str) -> Result<TopupInfo, TopupError> {
        let x = self
            .exchange(
                Method::GET,
                &format!("/v1/service/topups/{topup_id}"),
                None,
                None,
            )
            .await?;
        if x.status.is_success() {
            topup_info(&x.body)
        } else {
            Err(topup_failure(&x))
        }
    }

    async fn verify_key(&self, key: &str) -> Result<Option<KeyOwner>, ConsoleError> {
        match self
            .service_json(
                Method::POST,
                "/v1/service/keys/verify",
                Some(&json!({ "key": key })),
                true,
            )
            .await
        {
            Ok(v) => key_owner(&v)
                .map(Some)
                .ok_or_else(|| ConsoleError::Rejected("unreadable key owner".into())),
            Err(ConsoleError::NotFound) => Ok(None),
            Err(other) => Err(other),
        }
    }

    async fn create_key(&self, who: &ByokWho<'_>, label: &str) -> Result<Value, ConsoleError> {
        // Tried once: a lost answer must not make a second key.
        self.owner_json(
            Method::POST,
            "/v1/service/keys".to_owned(),
            who,
            Some(owner_body(who, json!({ "label": label }))),
            false,
        )
        .await
    }

    async fn list_keys(&self, who: &ByokWho<'_>) -> Result<Value, ConsoleError> {
        self.owner_json(
            Method::GET,
            format!("/v1/service/keys?{}", owner_query(who)),
            who,
            None,
            true,
        )
        .await
    }

    async fn revoke_key(&self, who: &ByokWho<'_>, key_id: &str) -> Result<(), ConsoleError> {
        self.owner_json(
            Method::DELETE,
            format!("/v1/service/keys/{}?{}", encode(key_id), owner_query(who)),
            who,
            None,
            true,
        )
        .await
        .map(|_| ())
    }

    async fn set_key_limits(
        &self,
        who: &ByokWho<'_>,
        key_id: &str,
        limits: &Value,
    ) -> Result<Value, ConsoleError> {
        // A PUT of the same limits again is the same result, so it may be retried.
        self.owner_json(
            Method::PUT,
            format!("/v1/service/keys/{}/limits", encode(key_id)),
            who,
            Some(owner_body(who, limits.clone())),
            true,
        )
        .await
    }

    async fn usage(
        &self,
        account_id: &str,
        before: Option<i64>,
        limit: Option<u32>,
    ) -> Result<Value, ConsoleError> {
        let mut path = format!("/v1/service/usage?account_id={}", encode(account_id));
        if let Some(before) = before {
            path.push_str(&format!("&before={before}"));
        }
        if let Some(limit) = limit {
            path.push_str(&format!("&limit={limit}"));
        }
        self.service_json(Method::GET, &path, None, true).await
    }

    async fn priced_models(&self) -> Result<Vec<String>, ConsoleError> {
        let book = self
            .service_json(Method::GET, "/v1/price-book", None, true)
            .await?;
        let mut models: Vec<String> = book["models"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| m["model"].as_str().map(str::to_owned))
            .collect();
        models.sort();
        models.dedup();
        Ok(models)
    }

    async fn byok_resolve(&self, who: &ByokWho<'_>) -> Result<Value, ConsoleError> {
        let token = self.settings.service_token.clone();
        // The proof travels in a header that is never logged.
        let x = self
            .console_exchange(
                Method::POST,
                "/v1/service/byok/resolve",
                &token,
                &[("x-graphrt-proof", who.proof)],
                Some(&owner_body(who, json!({}))),
                true,
            )
            .await?;
        if x.status.is_success() {
            Ok(x.body)
        } else {
            Err(console_failure(&x))
        }
    }

    async fn byok_record(
        &self,
        who: &ByokWho<'_>,
        usage: &Value,
        key: &str,
    ) -> Result<Value, ConsoleError> {
        let body = owner_body(who, usage.clone());
        let token = self.settings.service_token.clone();
        // Like a commit, a 5xx is sent again with the same idempotency key (billing records it
        // once): billing answers 503 `wallet_busy` when one wallet has too many requests at once,
        // and the request this records already ran. A billing without BYOK (`not_configured`)
        // is not tried again.
        let mut delay = self.settings.retry_delay;
        let attempts = self.settings.attempts.max(1);
        let mut attempt = 1;
        loop {
            let x = self
                .console_exchange(
                    Method::POST,
                    "/v1/service/byok/usage",
                    &token,
                    &[("idempotency-key", key)],
                    Some(&body),
                    // The idempotency key makes a repeat charge once.
                    true,
                )
                .await?;
            if x.status.is_success() {
                return Ok(x.body);
            }
            let again = x.status.is_server_error() && error_code(&x.body) != "not_configured";
            if !again || attempt >= attempts {
                return Err(console_failure(&x));
            }
            tokio::time::sleep(delay).await;
            delay = delay.saturating_mul(2);
            attempt += 1;
        }
    }

    async fn byok_put_key(
        &self,
        who: &ByokWho<'_>,
        provider: &str,
        label: &str,
        api_key: &str,
        endpoint: Option<&str>,
        workspace_id: Option<&str>,
    ) -> Result<Value, ConsoleError> {
        self.byok_json(
            Method::PUT,
            "/v1/service/byok/keys".to_owned(),
            who,
            Some(owner_body(
                who,
                json!({
                    "provider": provider, "label": label,
                    "api_key": api_key, "endpoint": endpoint, "workspace_id": workspace_id,
                }),
            )),
        )
        .await
    }

    async fn byok_keys(&self, who: &ByokWho<'_>) -> Result<Value, ConsoleError> {
        self.byok_json(
            Method::GET,
            format!("/v1/service/byok/keys?{}", owner_query(who)),
            who,
            None,
        )
        .await
    }

    async fn byok_delete_key(&self, who: &ByokWho<'_>, provider: &str) -> Result<(), ConsoleError> {
        self.byok_json(
            Method::DELETE,
            format!(
                "/v1/service/byok/keys/{}?{}",
                encode(provider),
                owner_query(who)
            ),
            who,
            None,
        )
        .await
        .map(|_| ())
    }

    async fn byok_settings(&self, who: &ByokWho<'_>) -> Result<Value, ConsoleError> {
        self.byok_json(
            Method::GET,
            format!("/v1/service/byok/settings?{}", owner_query(who)),
            who,
            None,
        )
        .await
    }

    async fn byok_put_settings(
        &self,
        who: &ByokWho<'_>,
        mode: &str,
        pool: &Value,
    ) -> Result<Value, ConsoleError> {
        self.byok_json(
            Method::PUT,
            "/v1/service/byok/settings".to_owned(),
            who,
            Some(owner_body(who, json!({ "mode": mode, "pool": pool }))),
        )
        .await
    }

    async fn usage_summary(&self, who: &ByokWho<'_>, days: u32) -> Result<Value, ConsoleError> {
        self.byok_json(
            Method::GET,
            format!("/v1/service/usage/summary?{}&days={days}", owner_query(who)),
            who,
            None,
        )
        .await
    }

    async fn claim_trial(&self, claim: &TrialClaim) -> Result<Value, ConsoleError> {
        let mut headers = vec![("idempotency-key", claim.idempotency_key.as_str())];
        if let Some(ip) = &claim.client_ip {
            headers.push((CLIENT_IP_HEADER, ip.as_str()));
        }
        let x = self
            .console_exchange(
                Method::POST,
                "/v1/trial/claim",
                &claim.account_token,
                &headers,
                Some(&json!({ "device_id": claim.device_id })),
                // The idempotency key makes a repeat safe.
                true,
            )
            .await?;
        if x.status.is_success() {
            Ok(x.body)
        } else {
            Err(console_failure(&x))
        }
    }

    async fn release(&self, reservation: &Reservation) -> Result<(), MeterError> {
        let Some(hold_id) = &reservation.hold_id else {
            return Ok(());
        };
        let key = format!("release:{}", reservation.request_id);
        match self
            .call(&format!("/v1/holds/{hold_id}/release"), &key, None)
            .await
        {
            Ok(_) => Ok(()),
            Err(Refusal::Refused { status, body }) => Err(closed_or_rejected(status, &body)),
            Err(Refusal::Unavailable) => Err(MeterError::Unavailable),
        }
    }
}
