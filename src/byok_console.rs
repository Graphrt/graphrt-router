//! The console calls for BYOK: store or remove a provider key, choose the mode and the models,
//! read the dashboard totals. Same rule as API keys: only a signed in person. A service token or
//! an API key is refused, so a leaked `grt_` key cannot read or replace the provider keys.
//!
//! Billing keeps the keys (encrypted). What goes back to the browser is the provider, a label and
//! the last 4 characters. A key is never returned, not even once.

use axum::Json;
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::Caller;
use crate::byok::{self, ByokCache, CatalogEntry, PROVIDERS, Pool};
use crate::console::{console_error, person};
use crate::error::ApiError;
use crate::meter::{ConsoleError, Meter};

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

fn is_provider(p: &str) -> bool {
    PROVIDERS.contains(&p)
}

/// `GET /v1/byok`: the mode, the pool, the stored keys (last 4 only) and the models on offer.
pub(crate) async fn overview(
    meter: &dyn Meter,
    caller: &Caller,
    catalog: &[CatalogEntry],
) -> Result<Json<Value>, ApiError> {
    let who = person(caller)?;
    if catalog.is_empty() {
        return Err(not_available());
    }
    let (settings, keys) = tokio::join!(
        meter.byok_settings(&who.account_id),
        meter.byok_keys(&who.account_id)
    );
    let settings = settings.map_err(|e| failed(&e))?;
    let keys = keys.map_err(|e| failed(&e))?;
    Ok(Json(json!({
        "mode": settings["mode"],
        "pool": settings["pool"],
        "keys": keys["keys"],
        "providers": PROVIDERS,
        "catalog": catalog,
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
    provider: &str,
    body: KeyBody,
) -> Result<Json<Value>, ApiError> {
    let who = person(caller)?;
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
            &who.account_id,
            provider,
            label,
            &key,
            endpoint.as_deref(),
            workspace,
        )
        .await
        .map_err(|e| failed(&e))?;
    cache.forget(&who.account_id);
    Ok(Json(info))
}

/// `DELETE /v1/byok/keys/{provider}`: remove a stored key for good.
pub(crate) async fn delete_key(
    meter: &dyn Meter,
    cache: &ByokCache,
    caller: &Caller,
    provider: &str,
) -> Result<StatusCode, ApiError> {
    let who = person(caller)?;
    if !is_provider(provider) {
        return Err(console_error(&ConsoleError::NotFound));
    }
    meter
        .byok_delete_key(&who.account_id, provider)
        .await
        .map_err(|e| failed(&e))?;
    cache.forget(&who.account_id);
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
    catalog: &[CatalogEntry],
    body: SettingsBody,
) -> Result<Json<Value>, ApiError> {
    let who = person(caller)?;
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
        let stored = meter
            .byok_keys(&who.account_id)
            .await
            .map_err(|e| failed(&e))?;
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
        .byok_put_settings(&who.account_id, &body.mode, &json!(pool))
        .await
        .map_err(|e| failed(&e))?;
    cache.forget(&who.account_id);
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
    query: SummaryQuery,
) -> Result<Json<Value>, ApiError> {
    let who = person(caller)?;
    let days = query.days.unwrap_or(30);
    if !(1..=90).contains(&days) {
        return Err(ApiError::invalid_request(
            "invalid_query",
            "days is 1 to 90",
        ));
    }
    Ok(Json(
        meter
            .usage_summary(&who.account_id, days)
            .await
            .map_err(|e| console_error(&e))?,
    ))
}
