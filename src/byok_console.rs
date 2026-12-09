//! The console calls for BYOK: store or remove a provider key, choose the mode and the models,
//! read the dashboard totals. Same rule as API keys: only a signed in person. A service token or
//! an API key is refused, so a leaked `grt_` key cannot read or replace the provider keys.
//!
//! Billing keeps the keys (encrypted). What goes back to the browser is the provider, a label and
//! the last 4 characters. A key is never returned, not even once.

use axum::Json;
use axum::http::{HeaderMap, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::{Caller, TeamRole};
use crate::byok::{self, ByokCache, CatalogEntry, PROVIDERS, Pool};
use crate::console::{console_error, person};
use crate::error::ApiError;
use crate::meter::{ByokWho, ConsoleError, Meter};

const MAX_LABEL_CHARS: usize = 80;

fn not_available() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "server_error",
        "byok_not_configured",
        "your own keys are not available on this router",
    )
}

/// Billing says it has no master key (BYOK off): answered as BYOK being off, not as an outage.
fn failed(e: &ConsoleError) -> ApiError {
    match e {
        ConsoleError::NotConfigured => not_available(),
        other => console_error(other),
    }
}

/// What a person asks for in the console: their own setup, or the one of a team they belong to
/// (`x-graphrt-team`, or the team a scoped token is bound to). The role comes from collab, not
/// from the request. Billing checks it again from the person's token before it stores or reads
/// anything of a team; this is the quick refusal in front of it and the source of `can_manage`.
pub(crate) struct Scope<'a> {
    pub who: ByokWho<'a>,
    pub role: Option<TeamRole>,
}

impl Scope<'_> {
    /// Only the owner of a team (or the person, on their own setup) changes keys, mode and pool.
    fn may_manage(&self) -> bool {
        self.who.team_id.is_none() || self.role == Some(TeamRole::Owner)
    }

    /// Usage of a team carries its money: operators and owners, not viewers.
    fn may_read_usage(&self) -> bool {
        self.who.team_id.is_none() || self.role.is_some_and(|r| r >= TeamRole::Operator)
    }
}

pub(crate) fn scope<'a>(caller: &'a Caller, headers: &'a HeaderMap) -> Result<Scope<'a>, ApiError> {
    let who = person(caller)?;
    let proof = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .unwrap_or_default();
    let team = crate::wallet::account_team(who, headers)?;
    let role = match team {
        None => None,
        Some(t) => Some(
            who.role_in(t)
                .ok_or_else(|| console_error(&ConsoleError::NotFound))?,
        ),
    };
    Ok(Scope {
        who: ByokWho {
            account_id: &who.account_id,
            team_id: team,
            proof,
        },
        role,
    })
}

fn forbidden_role() -> ApiError {
    ApiError::new(
        StatusCode::FORBIDDEN,
        "permission_error",
        "forbidden_role",
        "only the owner of the team can change its keys, mode and models",
    )
}

fn usage_forbidden() -> ApiError {
    ApiError::new(
        StatusCode::FORBIDDEN,
        "permission_error",
        "forbidden_role",
        "a viewer of the team does not see its usage",
    )
}

fn is_provider(p: &str) -> bool {
    PROVIDERS.contains(&p)
}

/// `GET /v1/byok`: the mode, the pool, the stored keys (last 4 only) and the models on offer.
pub(crate) async fn overview(
    meter: &dyn Meter,
    caller: &Caller,
    headers: &HeaderMap,
    catalog: &[CatalogEntry],
) -> Result<Json<Value>, ApiError> {
    let scope = scope(caller, headers)?;
    if catalog.is_empty() {
        return Err(not_available());
    }
    let (settings, keys) =
        tokio::join!(meter.byok_settings(&scope.who), meter.byok_keys(&scope.who));
    let settings = settings.map_err(|e| failed(&e))?;
    let keys = keys.map_err(|e| failed(&e))?;
    Ok(Json(json!({
        "mode": settings["mode"],
        "pool": settings["pool"],
        "keys": keys["keys"],
        "providers": PROVIDERS,
        "catalog": catalog,
        "team_id": scope.who.team_id,
        "role": scope.role.map(TeamRole::as_str),
        "can_manage": scope.may_manage(),
    })))
}

#[derive(Deserialize)]
pub(crate) struct KeyBody {
    api_key: String,
    #[serde(default)]
    label: Option<String>,
    /// Azure only: the address of the resource.
    #[serde(default)]
    endpoint: Option<String>,
    /// Anthropic only: the workspace of a key that is not scoped to one.
    #[serde(default)]
    workspace_id: Option<String>,
}

// A body with a key in it must never print, whatever logs a rejected request.
impl std::fmt::Debug for KeyBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("KeyBody(..)")
    }
}

/// `PUT /v1/byok/keys/{provider}`: store (or replace) the key of a provider.
pub(crate) async fn put_key(
    meter: &dyn Meter,
    cache: &ByokCache,
    caller: &Caller,
    headers: &HeaderMap,
    provider: &str,
    body: KeyBody,
) -> Result<Json<Value>, ApiError> {
    let scope = scope(caller, headers)?;
    if !scope.may_manage() {
        return Err(forbidden_role());
    }
    if !is_provider(provider) {
        return Err(ApiError::invalid_request(
            "unknown_provider",
            "that provider is not supported",
        ));
    }
    let key = byok::check_key(provider, &body.api_key)
        .map_err(|why| ApiError::invalid_request("invalid_provider_key", why))?;
    let endpoint = match (
        provider,
        body.endpoint
            .as_deref()
            .map(str::trim)
            .filter(|e| !e.is_empty()),
    ) {
        ("azure", Some(raw)) => Some(
            byok::azure_endpoint(raw)
                .map_err(|why| ApiError::invalid_request("invalid_endpoint", why))?,
        ),
        ("azure", None) => {
            return Err(ApiError::invalid_request(
                "invalid_endpoint",
                "Azure OpenAI needs the address of your resource",
            ));
        }
        (_, Some(_)) => {
            return Err(ApiError::invalid_request(
                "invalid_endpoint",
                "only Azure OpenAI takes an address",
            ));
        }
        (_, None) => None,
    };
    let workspace = body
        .workspace_id
        .as_deref()
        .map(str::trim)
        .filter(|w| !w.is_empty());
    if let Some(w) = workspace
        && (provider != "anthropic" || !byok::valid_workspace_id(w))
    {
        return Err(ApiError::invalid_request(
            "invalid_workspace",
            "only an Anthropic key takes a workspace id, 1 to 64 letters, digits, hyphens or underscores",
        ));
    }
    let label = body
        .label
        .as_deref()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .unwrap_or(provider);
    if label.chars().count() > MAX_LABEL_CHARS {
        return Err(ApiError::invalid_request(
            "invalid_label",
            "label must be 1 to 80 characters",
        ));
    }
    let info = meter
        .byok_put_key(
            &scope.who,
            provider,
            label,
            &key,
            endpoint.as_deref(),
            workspace,
        )
        .await
        .map_err(|e| failed(&e))?;
    cache.forget(&scope.who);
    Ok(Json(info))
}

/// `DELETE /v1/byok/keys/{provider}`: remove a stored key for good.
pub(crate) async fn delete_key(
    meter: &dyn Meter,
    cache: &ByokCache,
    caller: &Caller,
    headers: &HeaderMap,
    provider: &str,
) -> Result<StatusCode, ApiError> {
    let scope = scope(caller, headers)?;
    if !scope.may_manage() {
        return Err(forbidden_role());
    }
    if !is_provider(provider) {
        return Err(console_error(&ConsoleError::NotFound));
    }
    meter
        .byok_delete_key(&scope.who, provider)
        .await
        .map_err(|e| failed(&e))?;
    cache.forget(&scope.who);
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
pub(crate) struct SettingsBody {
    mode: String,
    #[serde(default)]
    pool: Pool,
}

/// `PUT /v1/byok/settings`: the mode and the models the router may use.
pub(crate) async fn put_settings(
    meter: &dyn Meter,
    cache: &ByokCache,
    caller: &Caller,
    headers: &HeaderMap,
    catalog: &[CatalogEntry],
    body: SettingsBody,
) -> Result<Json<Value>, ApiError> {
    let scope = scope(caller, headers)?;
    if !scope.may_manage() {
        return Err(forbidden_role());
    }
    if catalog.is_empty() {
        return Err(not_available());
    }
    if body.mode != "credit" && body.mode != "byok" {
        return Err(ApiError::invalid_request(
            "invalid_mode",
            "mode is credit or byok",
        ));
    }
    let pool = byok::check_pool(&body.pool, catalog)
        .map_err(|why| ApiError::invalid_request("invalid_pool", why))?;
    if body.mode == "byok" {
        // Every model chosen needs the key of its provider, so a request never meets a model it cannot call.
        let stored = meter.byok_keys(&scope.who).await.map_err(|e| failed(&e))?;
        let have: Vec<&str> = stored["keys"]
            .as_array()
            .map(|a| a.iter().filter_map(|k| k["provider"].as_str()).collect())
            .unwrap_or_default();
        for model in pool.values().flatten() {
            let provider = byok::provider_in_catalog(model, catalog).unwrap_or_default();
            if !have.contains(&provider.as_str()) {
                return Err(ApiError::invalid_request(
                    "byok_key_missing",
                    format!("add your {provider} key first, the model {model} needs it"),
                ));
            }
        }
    }
    let saved = meter
        .byok_put_settings(&scope.who, &body.mode, &json!(pool))
        .await
        .map_err(|e| failed(&e))?;
    cache.forget(&scope.who);
    Ok(Json(saved))
}

#[derive(Debug, Deserialize)]
pub(crate) struct SummaryQuery {
    #[serde(default)]
    pub days: Option<u32>,
}

/// `GET /v1/usage/summary`: the totals the dashboard draws.
pub(crate) async fn summary(
    meter: &dyn Meter,
    caller: &Caller,
    headers: &HeaderMap,
    query: SummaryQuery,
) -> Result<Json<Value>, ApiError> {
    let scope = scope(caller, headers)?;
    if !scope.may_read_usage() {
        return Err(usage_forbidden());
    }
    let days = query.days.unwrap_or(30);
    if !(1..=90).contains(&days) {
        return Err(ApiError::invalid_request(
            "invalid_query",
            "days is 1 to 90",
        ));
    }
    Ok(Json(
        meter
            .usage_summary(&scope.who, days)
            .await
            .map_err(|e| console_error(&e))?,
    ))
}

/// Puts what collab says of each member (`name`, `email`) on the `members` of a team's summary.
/// A member collab did not tell about gets `null` for both, so the console falls back to the id.
pub(crate) fn label_members(
    summary: &mut Value,
    labels: &std::collections::HashMap<String, crate::auth::MemberLabel>,
) {
    let Some(members) = summary.get_mut("members").and_then(Value::as_array_mut) else {
        return;
    };
    for member in members {
        let label = member
            .get("actor")
            .and_then(Value::as_str)
            .and_then(|actor| labels.get(actor));
        if let Some(row) = member.as_object_mut() {
            row.insert("name".into(), json!(label.and_then(|l| l.name.as_deref())));
            row.insert(
                "email".into(),
                json!(label.and_then(|l| l.email.as_deref())),
            );
        }
    }
}

/// The team a summary is about, when it is a team's and has members to name.
pub(crate) fn team_with_members<'a>(
    caller: &'a Caller,
    headers: &'a HeaderMap,
    summary: &Value,
) -> Option<&'a str> {
    let has_members = summary
        .get("members")
        .and_then(Value::as_array)
        .is_some_and(|m| !m.is_empty());
    if !has_members {
        return None;
    }
    scope(caller, headers).ok()?.who.team_id
}

/// `GET /v1/teams`: the teams the signed in person belongs to, with their role, for the
/// context picker of the console. Only what collab says; nothing is asked of billing.
pub(crate) fn teams(
    caller: &Caller,
    names: &std::collections::HashMap<String, String>,
) -> Result<Json<Value>, ApiError> {
    let who = person(caller)?;
    let mut list: Vec<(&String, &TeamRole)> = who.roles.iter().collect();
    list.sort_by(|a, b| a.0.cmp(b.0));
    let teams: Vec<Value> = list
        .into_iter()
        .map(|(id, role)| {
            json!({
                "team_id": id,
                "name": names.get(id.as_str()),
                "role": role.as_str(),
                "can_manage": *role == TeamRole::Owner,
                "can_use": *role >= TeamRole::Operator,
            })
        })
        .collect();
    Ok(Json(
        json!({ "account_id": who.account_id, "teams": teams }),
    ))
}
