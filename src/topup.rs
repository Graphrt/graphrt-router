//! `POST /v1/topups` and `GET /v1/topups/{id}`: topping up the credit of a wallet.
//!
//! The router moves no money and keeps no state. It works out who is asking (the account
//! comes from collab, never from a header; a service token has no account and cannot top up),
//! checks that the account may top that wallet up (a personal wallet is its own, a team wallet
//! only by the team's owner), and passes the request to billing with the service token. Billing
//! talks to the payment gateway, applies the amount rules (minimum, fees) and keeps the top up.
//!
//! The `Idempotency-Key` header is required and is passed to billing, which makes the same key
//! return the same top up and never a second payment.

use axum::Json;
use axum::http::{HeaderMap, StatusCode};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::auth::{Caller, Identity, TeamRole};
use crate::error::ApiError;
use crate::meter::{Meter, OwnerKind, TopupError, TopupInfo, TopupRequest, TopupWallet};

const MAX_KEY_LEN: usize = 200;
const MAX_CHANNEL_LEN: usize = 64;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum WalletChoice {
    Personal,
    Team,
}

#[derive(Debug, Deserialize)]
pub(crate) struct TopupBody {
    wallet: WalletChoice,
    /// Only for a team wallet.
    #[serde(default)]
    team_id: Option<String>,
    /// Whole rupiah, which is also the credit that arrives. Billing holds the minimum.
    amount_idr: i64,
    /// Left out: one hosted page where the payer picks the channel.
    #[serde(default)]
    channel_code: Option<String>,
}

fn account(caller: &Caller) -> Result<&Identity, ApiError> {
    match caller {
        Caller::Account(who) => Ok(who),
        // A service token names no account, so there is nobody to credit or to audit.
        Caller::Service | Caller::Key(_) => Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "invalid_token",
            "top up needs a signed in account token, not a service token or an API key",
        )),
    }
}

fn invalid(message: &'static str) -> ApiError {
    ApiError::invalid_request("invalid_request", message)
}

fn team_not_found() -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "invalid_request_error",
        "team_not_found",
        "team not found",
    )
}

fn topup_not_found() -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "invalid_request_error",
        "topup_not_found",
        "top up not found",
    )
}

fn owner_required() -> ApiError {
    ApiError::new(
        StatusCode::FORBIDDEN,
        "invalid_request_error",
        "owner_required",
        "only the owner of the team can top up its credit",
    )
}

fn plain_id(v: &str, max: usize) -> bool {
    !v.is_empty() && v.len() <= max && v.bytes().all(|b| b.is_ascii_graphic())
}

fn idempotency_key(headers: &HeaderMap) -> Result<String, ApiError> {
    let key = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or_default();
    if plain_id(key, MAX_KEY_LEN) {
        Ok(key.to_owned())
    } else {
        Err(invalid(
            "send an Idempotency-Key header (1 to 200 printable characters)",
        ))
    }
}

/// What a failed call to billing means to the client.
fn topup_error(err: &TopupError) -> ApiError {
    match err {
        TopupError::NotConfigured => ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "payments_not_configured",
            "top up is not available right now",
        ),
        TopupError::Refused {
            status: 409,
            message,
            ..
        } => ApiError::new(
            StatusCode::CONFLICT,
            "invalid_request_error",
            "idempotency_conflict",
            message.clone(),
        ),
        TopupError::Refused {
            code,
            message,
            open_topups,
            ..
        } => {
            let e = ApiError::invalid_request("invalid_request", message.clone())
                .with_extra("reason", json!(code));
            if code == "too_many_open_topups" {
                // Billing lists the caller's own unpaid pages (it counts them per account), so the
                // client can offer to pay one. Only the fields of `OpenTopup` go on.
                let pages: Vec<Value> = open_topups
                    .iter()
                    .map(|t| {
                        json!({
                            "topup_id": t.topup_id,
                            "amount_idr": t.amount_idr,
                            "expires_at": t.expires_at,
                            "payment_url": t.payment_url,
                        })
                    })
                    .collect();
                e.with_extra("details", json!({ "open_topups": pages }))
            } else {
                e
            }
        }
        TopupError::Forbidden => owner_required(),
        TopupError::NotFound => topup_not_found(),
        TopupError::RateLimited {
            retry_after_secs,
            code,
        } => ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limit_error",
            "rate_limit_exceeded",
            "too many top up requests, try again shortly",
        )
        .with_retry_after(Some(*retry_after_secs))
        // Billing's word, so a client tells pages asked for too fast (`topup_rate_limited`) from
        // status reads (`rate_limited`).
        .with_extra("reason", json!(code)),
        TopupError::Gateway(502) => ApiError::new(
            StatusCode::BAD_GATEWAY,
            "server_error",
            "payment_gateway_rejected",
            "the payment service could not create this payment, try again or pick another method",
        ),
        TopupError::Gateway(_) => ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "payment_gateway_unavailable",
            "the payment service is busy right now, try again in a moment",
        )
        .with_retry_after(Some(5)),
        TopupError::Unavailable => ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "billing_error",
            "billing_unavailable",
            "the credit service is not available right now",
        )
        .with_retry_after(Some(5)),
        TopupError::Rejected(_) => ApiError::new(
            StatusCode::BAD_GATEWAY,
            "server_error",
            "billing_error",
            "the credit service could not answer",
        ),
    }
}

/// The answer to a client. `actions` and `channel_code` only when the client named a channel:
/// without one the page is the whole answer.
fn view(info: &TopupInfo, with_channel: bool) -> Value {
    let mut out = Map::new();
    out.insert("topup_id".into(), json!(info.topup_id));
    out.insert("status".into(), json!(info.status));
    out.insert("amount_idr".into(), json!(info.amount_idr));
    out.insert("fee_idr".into(), json!(info.fee_idr));
    out.insert("total_idr".into(), json!(info.total_idr));
    out.insert("expires_at".into(), json!(info.expires_at));
    out.insert("payment_url".into(), json!(info.payment_url));
    if let Some(paid_at) = &info.paid_at {
        out.insert("paid_at".into(), json!(paid_at));
    }
    // What the payer paid and how, once paid, `null` before (and from a billing before BorderPay). Only
    // for whoever may read this top up (its account, or the owner of its team): `status` checks that.
    out.insert("customer_paid_idr".into(), json!(info.customer_paid_idr));
    out.insert("gateway_fee_idr".into(), json!(info.gateway_fee_idr));
    out.insert("fee_borne_by".into(), json!(info.fee_borne_by));
    out.insert("payment_method".into(), json!(info.payment_method));
    out.insert("test_mode".into(), json!(info.test_mode));
    if with_channel {
        out.insert("channel_code".into(), json!(info.channel_code));
        out.insert("actions".into(), info.actions.clone());
    }
    Value::Object(out)
}

/// The channel is told apart from the hosted page by its code, which billing stores.
fn named_channel(info: &TopupInfo) -> bool {
    info.channel_code
        .as_deref()
        .is_some_and(|c| c != "PAYMENT_SESSION")
}

pub(crate) async fn create(
    meter: &dyn Meter,
    caller: &Caller,
    headers: &HeaderMap,
    body: TopupBody,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let who = account(caller)?;
    let key = idempotency_key(headers)?;
    if body.amount_idr <= 0 {
        return Err(invalid(
            "amount_idr must be a positive whole number of rupiah",
        ));
    }
    let channel_code = match body.channel_code.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(c) if plain_id(c, MAX_CHANNEL_LEN) => Some(c.to_owned()),
        Some(_) => return Err(invalid("channel_code is not valid")),
    };
    let (wallet, team_role) = match (body.wallet, body.team_id.as_deref().map(str::trim)) {
        (WalletChoice::Personal, None) => (TopupWallet::Personal, None),
        (WalletChoice::Personal, Some(_)) => {
            return Err(invalid("team_id is only for a team wallet"));
        }
        (WalletChoice::Team, None | Some("")) => {
            return Err(invalid("team_id is required for a team wallet"));
        }
        (WalletChoice::Team, Some(team)) => {
            if !plain_id(team, 128) {
                return Err(invalid("team_id is not valid"));
            }
            if who.team_scope.as_deref().is_some_and(|scope| scope != team) {
                return Err(ApiError::invalid_request(
                    "ambiguous_team",
                    "the token is scoped to another team than team_id",
                ));
            }
            // Roles are collab's word, not the request's. A stranger sees what a team that
            // does not exist would show.
            let role = who.role_in(team).ok_or_else(team_not_found)?;
            if role < TeamRole::Owner {
                tracing::warn!(account = %crate::log::loggable_id(&who.account_id), %team, "top up of a team wallet refused: not the owner");
                return Err(owner_required());
            }
            (TopupWallet::Team(team.to_owned()), Some(role))
        }
    };
    let asked = channel_code.is_some();
    let info = meter
        .start_topup(&TopupRequest {
            account_id: who.account_id.clone(),
            wallet,
            team_role,
            amount_idr: body.amount_idr,
            channel_code,
            idempotency_key: key,
        })
        .await
        .map_err(|e| {
            // Not found from a start is the team, never a top up.
            match e {
                TopupError::NotFound => team_not_found(),
                other => topup_error(&other),
            }
        })?;
    Ok((StatusCode::CREATED, Json(view(&info, asked))))
}

pub(crate) async fn status(
    meter: &dyn Meter,
    caller: &Caller,
    id: &str,
) -> Result<Json<Value>, ApiError> {
    let who = account(caller)?;
    // The id goes into billing's path: only a real id gets there.
    let id = Uuid::parse_str(id).map_err(|_| topup_not_found())?;
    let info = meter
        .topup(&id.to_string())
        .await
        .map_err(|e| topup_error(&e))?;
    let mine = info.account_id == who.account_id;
    let owner_of_team =
        info.owner_kind == OwnerKind::Team && who.role_in(&info.owner_ref) == Some(TeamRole::Owner);
    if !(mine || owner_of_team) {
        // The same answer as for an id that does not exist.
        return Err(topup_not_found());
    }
    Ok(Json(view(&info, named_channel(&info))))
}
