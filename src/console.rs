//! The calls the Graphrt console makes for a signed in person: API keys (their own, or those of
//! a team they belong to), the usage list and the trial claim. The router keeps no state of its own here. It works out who is asking (the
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

use crate::auth::{Caller, Identity, TeamRole};
use crate::error::ApiError;
use crate::meter::{ByokWho, ConsoleError, KeyOwner, Meter, TrialClaim};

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

    /// What is remembered about `key`, without asking billing: `None` when nothing fresh is.
    pub fn cached(&self, key: &str) -> Option<KeyOwner> {
        let id: [u8; 32] = Sha256::digest(key.as_bytes()).into();
        self.lookup(&id).flatten()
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

/// Whose keys a console call is about, and whether the person may change them. Their own keys,
/// or the keys of a team they belong to (`x-graphrt-team`, or the team a scoped token is bound
/// to). A key of a team spends the team's credit, so an operator or the owner makes and revokes
/// them; a viewer reads the list, like the team's provider keys. The role comes from collab, and
/// billing checks it again from the person's own token before it does anything for a team.
struct KeyScope<'a> {
    who: ByokWho<'a>,
    role: Option<TeamRole>,
}

impl KeyScope<'_> {
    fn may_manage(&self) -> bool {
        self.who.team_id.is_none() || self.role.is_some_and(|r| r >= TeamRole::Operator)
    }

    fn need_manage(&self) -> Result<(), ApiError> {
        if self.may_manage() {
            return Ok(());
        }
        Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "permission_error",
            "forbidden_role",
            "only an operator or the owner of the team can make or revoke its API keys",
        ))
    }

    /// Who sets the daily, weekly and monthly limits: a person for their own keys, only the owner
    /// for a team's (billing checks it again).
    fn may_set_limits(&self) -> bool {
        self.who.team_id.is_none() || self.role == Some(TeamRole::Owner)
    }

    /// The owner billing must name on every key of this scope.
    fn owner(&self) -> String {
        match self.who.team_id {
            Some(team) => format!("team:{team}"),
            None => self.who.account_id.to_owned(),
        }
    }
}

fn key_scope<'a>(caller: &'a Caller, headers: &'a HeaderMap) -> Result<KeyScope<'a>, ApiError> {
    let crate::byok_console::Scope { who, role } = crate::byok_console::scope(caller, headers)?;
    Ok(KeyScope { who, role })
}

/// A billing that does not know team keys ignores `team_id` and answers with the person's own
/// keys. That must never pass for the team's: said as the feature being off.
fn team_keys_unavailable() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "server_error",
        "team_keys_not_available",
        "API keys of a team are not available on this router yet",
    )
    .with_retry_after(Some(60))
}

pub(crate) async fn create_key(
    meter: &dyn Meter,
    caller: &Caller,
    headers: &HeaderMap,
    body: KeyBody,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let scope = key_scope(caller, headers)?;
    scope.need_manage()?;
    let label = body.label.trim();
    if label.is_empty() || label.chars().count() > MAX_LABEL_CHARS {
        return Err(ApiError::invalid_request(
            "invalid_label",
            "label must be 1 to 80 characters",
        ));
    }
    let made = meter
        .create_key(&scope.who, label)
        .await
        .map_err(|e| console_error(&e))?;
    if scope.who.team_id.is_some() && made["account_id"].as_str() != Some(&scope.owner()) {
        // The key that was made is a personal one: take it back before anybody sees it.
        let own = ByokWho::personal(scope.who.account_id, "");
        if let Some(id) = made["id"].as_str()
            && let Err(err) = meter.revoke_key(&own, id).await
        {
            tracing::error!(error = %err, "a key made by a billing without team keys was not revoked");
        }
        return Err(team_keys_unavailable());
    }
    Ok((StatusCode::CREATED, Json(made)))
}

/// `GET /v1/keys`: the keys, and who is looking (`team_id`, `role`, `can_manage`), so the
/// console knows whether to offer the buttons.
pub(crate) async fn list_keys(
    meter: &dyn Meter,
    caller: &Caller,
    headers: &HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let scope = key_scope(caller, headers)?;
    let mut list = meter
        .list_keys(&scope.who)
        .await
        .map_err(|e| console_error(&e))?;
    if scope.who.team_id.is_some() {
        let owner = scope.owner();
        let all_of_team = list["keys"].as_array().is_some_and(|keys| {
            keys.iter()
                .all(|k| k["account_id"].as_str() == Some(&owner))
        });
        if !all_of_team {
            return Err(team_keys_unavailable());
        }
    }
    if let Some(obj) = list.as_object_mut() {
        obj.insert("team_id".into(), json!(scope.who.team_id));
        obj.insert("role".into(), json!(scope.role.map(TeamRole::as_str)));
        obj.insert("can_manage".into(), json!(scope.may_manage()));
        obj.insert("can_set_limits".into(), json!(scope.may_set_limits()));
    }
    Ok(Json(list))
}

/// Puts what collab says of the member who made each team key (`created_by_name`,
/// `created_by_email`) on the list. Labels only: a member collab does not tell about gets `null`.
pub(crate) fn label_makers(list: &mut Value, labels: &HashMap<String, crate::auth::MemberLabel>) {
    let Some(keys) = list.get_mut("keys").and_then(Value::as_array_mut) else {
        return;
    };
    for key in keys {
        let label = key
            .get("created_by")
            .and_then(Value::as_str)
            .and_then(|maker| labels.get(maker));
        if let Some(row) = key.as_object_mut() {
            row.insert(
                "created_by_name".into(),
                json!(label.and_then(|l| l.name.as_deref())),
            );
            row.insert(
                "created_by_email".into(),
                json!(label.and_then(|l| l.email.as_deref())),
            );
        }
    }
}

pub(crate) async fn revoke_key(
    meter: &dyn Meter,
    cache: &KeyCache,
    caller: &Caller,
    headers: &HeaderMap,
    key_id: &str,
) -> Result<StatusCode, ApiError> {
    let scope = key_scope(caller, headers)?;
    scope.need_manage()?;
    // An id that is not a UUID cannot be a key of ours; billing would only say 404.
    if uuid::Uuid::parse_str(key_id).is_err() {
        return Err(console_error(&ConsoleError::NotFound));
    }
    meter
        .revoke_key(&scope.who, key_id)
        .await
        .map_err(|e| console_error(&e))?;
    // This process stops accepting the key at once; others within `KEY_TTL`.
    cache.forget_all();
    Ok(StatusCode::NO_CONTENT)
}

/// The three limits of a key, in micro credits, each `null` for none. A field the router does
/// not know is refused, so a misspelt limit never clears the others.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LimitsBody {
    #[serde(default)]
    daily_micro: Option<i64>,
    #[serde(default)]
    weekly_micro: Option<i64>,
    #[serde(default)]
    monthly_micro: Option<i64>,
}

/// Highest limit one period may have (10^9 credits), the same as billing's.
const MAX_LIMIT_MICRO: i64 = 1_000_000_000_000_000;

/// `PUT /v1/keys/{id}/limits`: replace the daily, weekly and monthly limit of a key. A person sets
/// those of their own keys; for a key of a team only its owner, which billing checks again from
/// the person's own token. This router forgets the keys it knows, so a key stopped by a limit
/// starts again at once when the limit is raised.
pub(crate) async fn set_key_limits(
    meter: &dyn Meter,
    cache: &KeyCache,
    caller: &Caller,
    headers: &HeaderMap,
    key_id: &str,
    body: LimitsBody,
) -> Result<Json<Value>, ApiError> {
    let scope = key_scope(caller, headers)?;
    if !scope.may_set_limits() {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "permission_error",
            "forbidden_role",
            "only the owner of the team can set the limits of its API keys",
        ));
    }
    if uuid::Uuid::parse_str(key_id).is_err() {
        return Err(console_error(&ConsoleError::NotFound));
    }
    for v in [body.daily_micro, body.weekly_micro, body.monthly_micro]
        .into_iter()
        .flatten()
    {
        if !(1..=MAX_LIMIT_MICRO).contains(&v) {
            return Err(ApiError::invalid_request(
                "invalid_limit",
                "a limit is a positive number of micro credits (at most 10^15), or null for none",
            ));
        }
    }
    let limits = json!({
        "daily_micro": body.daily_micro,
        "weekly_micro": body.weekly_micro,
        "monthly_micro": body.monthly_micro,
    });
    let set = meter
        .set_key_limits(&scope.who, key_id, &limits)
        .await
        .map_err(|e| console_error(&e))?;
    cache.forget_all();
    Ok(Json(set))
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
