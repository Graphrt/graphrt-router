//! The calls the Graphrt console makes for a signed in person: API keys, the usage list and the
//! trial claim. The router keeps no state of its own here. It works out who is asking (the
//! account comes from collab; an API key or a service token cannot manage keys, so a leaked
//! key cannot mint more keys) and asks billing, which owns keys and usage.
//!
//! [`KeyCache`] is the other half: a model call with `Authorization: Bearer grt_...` is checked
//! with billing, and the answer is remembered for a few seconds so a busy key does not call
//! billing on every request. A revoked key therefore stops working within `KEY_TTL`.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use axum::Json;
use axum::http::{HeaderMap, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::time::Instant;

use crate::auth::{Caller, Identity};
use crate::error::ApiError;
use crate::meter::{ConsoleError, KeyOwner, Meter, TrialClaim};

/// How long a good answer about a key is remembered.
pub const KEY_TTL: Duration = Duration::from_secs(15);
/// How long an unknown key is remembered, so guessing does not reach billing every time.
const UNKNOWN_KEY_TTL: Duration = Duration::from_secs(5);
const MAX_CACHED: usize = 10_000;
const MAX_LABEL_CHARS: usize = 80;
const MAX_KEY_LEN: usize = 200;

/// Whether a bearer token has the shape of an API key (`grt_` and 64 hex characters).
#[must_use]
pub fn looks_like_api_key(token: &str) -> bool {
    token
        .strip_prefix("grt_")
        .is_some_and(|rest| rest.len() == 64 && rest.bytes().all(|b| b.is_ascii_hexdigit()))
}

type Slot = (Instant, Option<KeyOwner>);

/// Remembers who a key belongs to. Only a hash of the key is kept in memory.
#[derive(Default)]
pub struct KeyCache {
    entries: Mutex<HashMap<[u8; 32], Slot>>,
}

impl KeyCache {
    fn lookup(&self, id: &[u8; 32]) -> Option<Option<KeyOwner>> {
        let mut map = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        match map.get(id) {
            Some((until, owner)) if *until > Instant::now() => Some(owner.clone()),
            Some(_) => {
                map.remove(id);
                None
            }
            None => None,
        }
    }

    fn store(&self, id: [u8; 32], owner: Option<KeyOwner>) {
        let life = if owner.is_some() {
            KEY_TTL
        } else {
            UNKNOWN_KEY_TTL
        };
        let mut map = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if map.len() >= MAX_CACHED {
            let now = Instant::now();
            map.retain(|_, (until, _)| *until > now);
            if map.len() >= MAX_CACHED {
                // Still full of live entries: start over rather than grow without bound.
                map.clear();
            }
        }
        map.insert(id, (Instant::now() + life, owner));
    }

    /// The owner of `key`, or `None` when billing does not know it (or it was revoked).
    /// An error is never cached: billing being down is not an answer.
    pub async fn verify(
        &self,
        meter: &dyn Meter,
        key: &str,
    ) -> Result<Option<KeyOwner>, ConsoleError> {
        let id: [u8; 32] = Sha256::digest(key.as_bytes()).into();
        if let Some(hit) = self.lookup(&id) {
            return Ok(hit);
        }
        let owner = meter.verify_key(key).await?;
        self.store(id, owner.clone());
        Ok(owner)
    }

    /// Forget a key now (after the owner revoked it through this router).
    pub fn forget_all(&self) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }
}

/// What a failed billing call means to the console.
pub(crate) fn console_error(err: &ConsoleError) -> ApiError {
    match err {
        ConsoleError::NotConfigured => ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "console_not_configured",
            "accounts are not available on this router",
        ),
        ConsoleError::Refused {
            status,
            code,
            message,
        } => ApiError::new(
            StatusCode::from_u16(*status).unwrap_or(StatusCode::BAD_REQUEST),
            if *status == 429 || *status == 402 {
                "rate_limit_error"
            } else {
                "invalid_request_error"
            },
            "request_refused",
            message.clone(),
        )
        .with_extra("reason", json!(code)),
        ConsoleError::NotFound => ApiError::new(
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            "not_found",
            "not found",
        ),
        ConsoleError::RateLimited { retry_after_secs } => ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limit_error",
            "rate_limit_exceeded",
            "too many requests, try again shortly",
        )
        .with_retry_after(Some(*retry_after_secs)),
        ConsoleError::Unavailable => ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "billing_error",
            "billing_unavailable",
            "the credit service is not available right now",
        )
        .with_retry_after(Some(5)),
        ConsoleError::Rejected(_) => ApiError::new(
            StatusCode::BAD_GATEWAY,
            "server_error",
            "billing_error",
            "the credit service could not answer",
        ),
    }
}

/// Only a person signed in with a collab token manages keys. A service token names no
/// account, and an API key must not be able to create or revoke keys.
pub(crate) fn person(caller: &Caller) -> Result<&Identity, ApiError> {
    match caller {
        Caller::Account(who) => Ok(who),
        Caller::Service | Caller::Key(_) => Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "invalid_token",
            "this needs a signed in account token, not a service token or an API key",
        )),
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct KeyBody {
    label: String,
}

pub(crate) async fn create_key(
    meter: &dyn Meter,
    caller: &Caller,
    body: KeyBody,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let who = person(caller)?;
    let label = body.label.trim();
    if label.is_empty() || label.chars().count() > MAX_LABEL_CHARS {
        return Err(ApiError::invalid_request(
            "invalid_label",
            "label must be 1 to 80 characters",
        ));
    }
    let made = meter
        .create_key(&who.account_id, label)
        .await
        .map_err(|e| console_error(&e))?;
    Ok((StatusCode::CREATED, Json(made)))
}

pub(crate) async fn list_keys(meter: &dyn Meter, caller: &Caller) -> Result<Json<Value>, ApiError> {
    let who = person(caller)?;
    Ok(Json(
        meter
            .list_keys(&who.account_id)
            .await
            .map_err(|e| console_error(&e))?,
    ))
}

pub(crate) async fn revoke_key(
    meter: &dyn Meter,
    cache: &KeyCache,
    caller: &Caller,
    key_id: &str,
) -> Result<StatusCode, ApiError> {
    let who = person(caller)?;
    // An id that is not a UUID cannot be a key of ours; billing would only say 404.
    if uuid::Uuid::parse_str(key_id).is_err() {
        return Err(console_error(&ConsoleError::NotFound));
    }
    meter
        .revoke_key(&who.account_id, key_id)
        .await
        .map_err(|e| console_error(&e))?;
    // This process stops accepting the key at once; others within `KEY_TTL`.
    cache.forget_all();
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
pub(crate) struct UsageQuery {
    #[serde(default)]
    pub before: Option<i64>,
    #[serde(default)]
    pub limit: Option<u32>,
}

pub(crate) async fn usage(
    meter: &dyn Meter,
    caller: &Caller,
    query: UsageQuery,
) -> Result<Json<Value>, ApiError> {
    let who = person(caller)?;
    if query.before.is_some_and(|b| b < 1) || query.limit.is_some_and(|l| l == 0 || l > 200) {
        return Err(ApiError::invalid_request(
            "invalid_query",
            "before must be positive and limit 1 to 200",
        ));
    }
    Ok(Json(
        meter
            .usage(&who.account_id, query.before, query.limit)
            .await
            .map_err(|e| console_error(&e))?,
    ))
}

#[derive(Debug, Deserialize)]
pub(crate) struct ClaimBody {
    device_id: String,
}

fn plain(v: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&v.len()) && v.bytes().all(|b| b.is_ascii_graphic())
}

pub(crate) async fn claim_trial(
    meter: &dyn Meter,
    caller: &Caller,
    headers: &HeaderMap,
    client_ip: String,
    body: ClaimBody,
) -> Result<Json<Value>, ApiError> {
    person(caller)?;
    let key = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or_default();
    if !plain(key, 1, MAX_KEY_LEN) {
        return Err(ApiError::invalid_request(
            "invalid_request",
            "send an Idempotency-Key header (1 to 200 printable characters)",
        ));
    }
    if !plain(&body.device_id, 16, 128) {
        return Err(ApiError::invalid_request(
            "invalid_device_id",
            "device_id must be 16 to 128 printable characters",
        ));
    }
    // The token was accepted by the guard, so it is there. Billing checks it again.
    let token = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or_else(ApiError::unauthorized)?;
    let claim = TrialClaim {
        account_token: token.to_owned(),
        idempotency_key: key.to_owned(),
        client_ip: Some(client_ip).filter(|ip| ip != "unknown"),
        device_id: body.device_id,
    };
    Ok(Json(
        meter
            .claim_trial(&claim)
            .await
            .map_err(|e| console_error(&e))?,
    ))
}

#[cfg(test)]
mod tests {
    use super::looks_like_api_key;

    #[test]
    fn only_grt_and_64_hex_is_a_key() {
        assert!(looks_like_api_key(&format!("grt_{}", "a1".repeat(32))));
        assert!(!looks_like_api_key("grt_short"));
        assert!(!looks_like_api_key(&format!("grt_{}", "z".repeat(64))));
        assert!(!looks_like_api_key(&format!("gca1.{}", "a".repeat(64))));
        assert!(!looks_like_api_key(""));
    }
}
