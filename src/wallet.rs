//! `GET /v1/wallet`: the balance of the caller, in one call, for the app to show.
//!
//! The router keeps no money. It asks the meter (billing) for the wallets of the caller
//! and says nothing about anybody else's:
//!
//! - an **account** caller always gets its own personal wallet. A team wallet is added when
//!   the token is scoped to a workspace (`ws` claim) or the request names one with
//!   `x-graphrt-team`, and only if the account is a member of it. A viewer sees the team balance
//!   (but cannot call models: `can_use` is false). An API key of a team gets the team wallet
//!   only, never the personal wallet of the member who made it;
//! - a **service** caller gets what it names in `x-graphrt-user` and `x-graphrt-team`. It is
//!   trusted to name them, as for a model call, and it has no role to report.

use axum::Json;
use axum::http::{HeaderMap, StatusCode};
use serde_json::{Value, json};

use crate::auth::{Caller, Identity, TeamRole};
use crate::error::ApiError;
use crate::meter::{Meter, MeterError, OwnerKind, TrialInfo, WalletInfo};

fn billing_error(err: &MeterError) -> ApiError {
    match err {
        MeterError::Unavailable => ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "billing_unavailable",
            "the credit service is not available right now",
        ),
        _ => ApiError::new(
            StatusCode::BAD_GATEWAY,
            "server_error",
            "billing_error",
            "the credit service could not answer",
        ),
    }
}

fn trial_json(t: &TrialInfo) -> Value {
    json!({ "status": t.status, "expires_at": t.expires_at })
}

fn wallet_json(w: &WalletInfo) -> Value {
    let mut v = json!({
        "wallet_id": w.wallet_id,
        "available_micro": w.available_micro,
        "paid_micro": w.paid_micro,
        "trial_micro": w.trial_micro,
        "held_micro": w.held_micro,
    });
    if let Some(obj) = v.as_object_mut() {
        if let Some(t) = &w.trial {
            obj.insert("trial".into(), trial_json(t));
        }
        if let Some(low) = w.low_balance {
            obj.insert("low_balance".into(), json!(low));
        }
    }
    v
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
}

fn bad_id(v: &str) -> bool {
    v.len() > 128 || !v.bytes().all(|b| b.is_ascii_graphic())
}

/// The team an account caller asks about: the scope of its token, or the header. Both
/// naming different teams is a mistake, not a guess.
pub(crate) fn account_team<'a>(
    who: &'a Identity,
    headers: &'a HeaderMap,
) -> Result<Option<&'a str>, ApiError> {
    let named = header(headers, crate::app::HEADER_TEAM);
    match (who.team_scope.as_deref(), named) {
        (Some(a), Some(b)) if a != b => Err(ApiError::invalid_request(
            "ambiguous_team",
            "the token is scoped to another team than x-graphrt-team",
        )),
        (scope, named) => Ok(scope.or(named)),
    }
}

pub(crate) async fn wallet(
    meter: &dyn Meter,
    caller: &Caller,
    headers: &HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let (account_id, personal_ref, team, role) = match caller {
        Caller::Account(who) | Caller::Key(who) => {
            let team = account_team(who, headers)?;
            let role = match team {
                None => None,
                Some(t) => Some(who.role_in(t).ok_or_else(|| {
                    // Not a member: the same answer as for a team that does not exist.
                    ApiError::new(
                        StatusCode::NOT_FOUND,
                        "invalid_request_error",
                        "team_not_found",
                        "team not found",
                    )
                })?),
            };
            // A key of a team is the team's: it does not read the personal wallet of the member
            // who made it.
            let team_key = matches!(caller, Caller::Key(k) if k.team_scope.is_some());
            (
                Some(who.account_id.clone()),
                (!team_key).then(|| who.account_id.clone()),
                team.map(str::to_owned),
                role,
            )
        }
        Caller::Service => {
            let user = header(headers, crate::app::HEADER_USER).map(str::to_owned);
            let team = header(headers, crate::app::HEADER_TEAM).map(str::to_owned);
            if user.is_none() && team.is_none() {
                return Err(ApiError::invalid_request(
                    "owner_required",
                    "send x-graphrt-user or x-graphrt-team",
                ));
            }
            (None, user, team, None)
        }
    };
    for id in [personal_ref.as_deref(), team.as_deref()]
        .into_iter()
        .flatten()
    {
        if bad_id(id) {
            return Err(ApiError::invalid_request(
                "invalid_owner",
                "owner ids must be printable ascii of at most 128 characters",
            ));
        }
    }

    let personal = match &personal_ref {
        Some(id) => Some(
            meter
                .wallet(OwnerKind::User, id)
                .await
                .map_err(|e| billing_error(&e))?,
        ),
        None => None,
    };
    let team_view = match &team {
        Some(id) => {
            let w = meter
                .wallet(OwnerKind::Team, id)
                .await
                .map_err(|e| billing_error(&e))?;
            Some(json!({
                "team_id": id,
                "role": role.map(TeamRole::as_str),
                // Only an account's role is known; a service caller gets no claim either way.
                "can_use": role.map(|r| r >= TeamRole::Operator),
                "can_top_up": role.map(|r| r == TeamRole::Owner),
                "wallet": wallet_json(&w),
            }))
        }
        None => None,
    };
    Ok(Json(json!({
        "account_id": account_id,
        "personal": personal.as_ref().map(wallet_json),
        "team": team_view,
    })))
}
