//! HTTP surface: routes, token check, and the chat completions flow.
//!
//! One request goes: check token -> validate -> pick provider -> reserve with the meter ->
//! call the provider -> commit real usage (or release when nothing was produced).

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::rejection::JsonRejection;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Extension, FromRequest, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use bytes::Bytes;
use futures_util::StreamExt;
use serde::de::DeserializeOwned;
use serde_json::json;
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::auth::{AccountVerifier, AuthError, Caller, TeamRole};
use crate::byok::{self, Mode as ByokMode};
use crate::config::{Config, Limits};
use crate::confirm::{self, Confirmer, RunCover, RunKey};
use crate::error::ApiError;
use crate::estimate;
use crate::fit::{self, OutputFit, Probe};
use crate::log::{PaidWith, RequestLog, RouteInfo};
use crate::meter::{
    ByokWho, CommitRequest, Meter, MeterError, OwnerKind, Principal, Reservation, ReserveRequest,
    ServedBy, Settlement, UsageSource,
};
use crate::normalize::normalize;
use crate::openai::{
    AssistantMessage, ChatChunk, ChatCompletion, ChatRequest, Choice, ChunkChoice, ChunkDelta,
    FunctionChunk, FunctionOut, ToolCallChunk, ToolCallOut, UsageBody,
};
use crate::provider::breaker::{BreakerSettings, CircuitBreaker, Health};
use crate::provider::fallback::{self, Candidate, FallbackSettings, Served, is_provider_failure};
use crate::provider::{
    Credentials, EventStream, FinishReason, ForcedTool, NormalizedRequest, NormalizedResponse,
    ProviderError, Registry, Role, StreamEvent, Usage,
};
use crate::ratelimit::RateLimiter;
use crate::routing::check::simple_check;
use crate::routing::config::valid_hint;
use crate::routing::jev::MAX_EXCERPT_CHARS;
use crate::routing::planner::{RoutePlan, Target};
use crate::routing::{PlanOptions, Tier};
use crate::routing::{Planner, RouteContext};
use crate::shutdown::Drain;

pub const HEADER_TEAM: &str = "x-graphrt-team";
pub const HEADER_USER: &str = "x-graphrt-user";
pub const HEADER_ACTOR: &str = "x-graphrt-actor";
pub const HEADER_RUN: &str = "x-graphrt-run-id";
pub const HEADER_CONFIRM: &str = "x-graphrt-confirm";
/// In an answer: this run was confirmed once and its later expensive calls are not asked again.
/// The value is the seconds the confirmation still has.
pub const HEADER_RUN_CONFIRMED: &str = "x-graphrt-run-confirmed";
pub const HEADER_PROVIDER_KEY: &str = "x-graphrt-provider-key";
pub const HEADER_BALANCE: &str = "x-graphrt-balance";
/// What kind of step this is (`extract`, `summarize`, `analyze`...). Only used to route.
pub const HEADER_TASK: &str = "x-graphrt-task";
/// A client that knows what kind of work it sends can name the tier (`lite`, `standard`, `pro`).
/// The scorer is not asked then.
pub const HEADER_PIN_TIER: &str = "x-graphrt-pin-tier";
/// Names the conversation for tier stickiness. Without it the router derives one.
pub const HEADER_SESSION: &str = "x-graphrt-session";
/// A client that would rather have a shorter answer than a refusal for lack of balance:
/// `balance` asks for `max_tokens` to be lowered to what the wallet can hold when the hold of the
/// full `max_tokens` is refused (`none` refuses that, whatever the deployment default). See `fit.rs`.
pub const HEADER_FIT_OUTPUT: &str = "x-graphrt-fit-output";
/// In an answer: the `max_tokens` the request was held and run with, when that is lower than asked.
pub const HEADER_MAX_TOKENS: &str = "x-graphrt-max-tokens";
/// In an answer: the `max_tokens` the client asked for, when it was lowered.
pub const HEADER_MAX_TOKENS_ASKED: &str = "x-graphrt-max-tokens-asked";
/// In an answer: why `max_tokens` was lowered (`balance` or `trial_limit`).
pub const HEADER_MAX_TOKENS_LIMITED_BY: &str = "x-graphrt-max-tokens-limited-by";
/// The tier that served a routed request.
pub const HEADER_TIER: &str = "x-graphrt-tier";
/// The model that really answered (it can differ from the tier's first model after a fallback).
pub const HEADER_SERVED_MODEL: &str = "x-graphrt-served-model";
pub const HEADER_SERVED_PROVIDER: &str = "x-graphrt-served-provider";
/// The model the request is priced as: the first model of the tier it was stamped with.
pub const HEADER_PRICED_MODEL: &str = "x-graphrt-priced-model";
/// `true` when a backup answered instead of the first model of the tier.
pub const HEADER_FALLBACK: &str = "x-graphrt-fallback";
/// Why the models before the one that answered were passed over, e.g.
/// `claude-sonnet-5-5:unavailable/timeout`, comma separated.
pub const HEADER_FALLBACK_REASON: &str = "x-graphrt-fallback-reason";
/// Present and `true` when a failed first answer was redone one tier up.
pub const HEADER_ESCALATED: &str = "x-graphrt-escalated";
const MAX_ID_LEN: usize = 128;

/// The priced model names and when they were read.
type ModelsCache = Option<(std::time::Instant, Vec<String>)>;

#[derive(Clone)]
pub struct AppState {
    registry: Arc<Registry>,
    meter: Arc<dyn Meter>,
    limits: Arc<Limits>,
    tokens: Arc<Vec<crate::config::ServiceToken>>,
    insecure_no_auth: bool,
    planner: Option<Arc<Planner>>,
    health: Arc<Health>,
    fallback: FallbackSettings,
    verifier: Option<Arc<dyn AccountVerifier>>,
    confirmer: Arc<Confirmer>,
    account_limit: Arc<RateLimiter>,
    team_limit: Arc<RateLimiter>,
    ip_limit: Arc<RateLimiter>,
    client_ip_header: Option<Arc<str>>,
    key_cache: Arc<crate::console::KeyCache>,
    byok_cache: Arc<crate::byok::ByokCache>,
    cors_origins: Arc<Vec<String>>,
    drain: Drain,
    models_cache: Arc<tokio::sync::Mutex<ModelsCache>>,
    /// `/v1/messages`: where Anthropic is and who may pay it with credit.
    messages: Arc<crate::messages::Upstream>,
    /// Refusals that have no request line of their own, written once a minute (`refusals.rs`).
    refusals: Arc<crate::refusals::RefusalTally>,
    /// `ROUTER_LOG_BYOK_OWNER`: name the owner of every request paid with the caller's own key.
    log_byok_owner: bool,
    /// `ROUTER_IP_EXEMPT_KEYS`: key ids let past the per address limit (see [`ip_exempt`]).
    ip_exempt_keys: Arc<std::collections::HashSet<String>>,
}

impl AppState {
    pub fn new(registry: Registry, meter: Arc<dyn Meter>, config: &Config) -> Self {
        Self {
            registry: Arc::new(registry),
            meter,
            limits: Arc::new(config.limits.clone()),
            tokens: Arc::new(config.service_tokens.clone()),
            insecure_no_auth: config.insecure_no_auth,
            planner: None,
            health: Arc::new(Health::default()),
            fallback: FallbackSettings::default(),
            verifier: None,
            confirmer: Arc::new(
                Confirmer::new(
                    config.confirm.secret.as_deref(),
                    Duration::from_secs(config.confirm.ttl_secs),
                    config.confirm.require_token,
                )
                .with_runs(
                    Duration::from_secs(config.confirm.run_ttl_secs),
                    config.confirm.run_cap_pct,
                ),
            ),
            account_limit: Arc::new(RateLimiter::new(
                config.rate.account_per_min,
                config.rate.account_burst,
            )),
            team_limit: Arc::new(RateLimiter::new(
                config.rate.team_per_min,
                config.rate.team_burst,
            )),
            ip_limit: Arc::new(RateLimiter::new(
                config.rate.ip_per_min,
                config.rate.ip_burst,
            )),
            client_ip_header: config.client_ip_header.as_deref().map(Arc::from),
            key_cache: Arc::new(crate::console::KeyCache::default()),
            byok_cache: Arc::new(crate::byok::ByokCache::default()),
            cors_origins: Arc::new(config.cors_origins.clone()),
            models_cache: Arc::new(tokio::sync::Mutex::new(None)),
            drain: Drain::default(),
            messages: Arc::new(crate::messages::Upstream::from_config(config)),
            refusals: Arc::new(crate::refusals::RefusalTally::new(config.log_byok_owner)),
            log_byok_owner: config.log_byok_owner,
            ip_exempt_keys: Arc::new(config.ip_exempt_keys.iter().cloned().collect()),
        }
    }

    /// The refusals counted for the summary line (`refusals.rs`).
    pub fn refusals(&self) -> Arc<crate::refusals::RefusalTally> {
        Arc::clone(&self.refusals)
    }

    pub(crate) fn log_byok_owner(&self) -> bool {
        self.log_byok_owner
    }

    pub(crate) fn note_refusal(&self, code: &'static str) {
        self.refusals.note(code, None);
    }

    pub(crate) fn meter(&self) -> &Arc<dyn Meter> {
        &self.meter
    }

    pub(crate) fn limits(&self) -> &Limits {
        &self.limits
    }

    pub(crate) fn messages(&self) -> &Arc<crate::messages::Upstream> {
        &self.messages
    }

    /// The flag the server sets on SIGTERM; `/healthz` answers 503 once it is set.
    pub fn drain(&self) -> Drain {
        self.drain.clone()
    }

    /// Accept account (collab) tokens, confirmed by this verifier.
    #[must_use]
    pub fn with_accounts(mut self, verifier: Arc<dyn AccountVerifier>) -> Self {
        self.verifier = Some(verifier);
        self
    }

    /// Circuit breaker and fallback settings (the defaults are fine for most).
    #[must_use]
    pub fn with_resilience(mut self, breaker: BreakerSettings, fallback: FallbackSettings) -> Self {
        self.health = Arc::new(Health::new(breaker));
        self.fallback = fallback;
        self
    }

    /// How long a model that missed its first token is left alone for that conversation (zero: never).
    #[must_use]
    pub fn with_skip_slow_model(self, skip_for: Duration) -> Self {
        self.health.set_skip_for(skip_for);
        self
    }

    /// Serve the virtual model of the planner (`graphrt-auto` by default).
    #[must_use]
    pub fn with_routing(mut self, planner: Arc<Planner>) -> Self {
        self.planner = Some(planner);
        self
    }

    pub fn registry(&self) -> Arc<Registry> {
        Arc::clone(&self.registry)
    }

    /// The breakers of the providers, as the fallback sees them.
    pub fn health(&self) -> Arc<Health> {
        Arc::clone(&self.health)
    }

    pub fn routing_store(&self) -> Option<&Arc<crate::routing::RoutingStore>> {
        self.planner.as_ref().map(|p| p.store())
    }
}

pub fn app(state: AppState) -> Router {
    let limit = state.limits.max_body_bytes;
    let v1 = Router::new()
        .route("/chat/completions", post(chat_completions))
        .route("/models", get(list_models))
        .route("/wallet", get(wallet_balance))
        .route("/topups", post(create_topup))
        .route("/topups/{id}", get(topup_status))
        .route("/keys", get(list_keys).post(create_key))
        .route("/keys/{id}", axum::routing::delete(revoke_key))
        .route("/keys/{id}/limits", axum::routing::put(set_key_limits))
        .route("/usage", get(usage))
        .route("/usage/summary", get(usage_summary))
        .route("/teams", get(my_teams))
        .route("/byok", get(byok_overview))
        .route(
            "/byok/keys/{provider}",
            axum::routing::put(byok_put_key).delete(byok_delete_key),
        )
        .route("/byok/settings", axum::routing::put(byok_put_settings))
        .route("/trial/claim", post(claim_trial))
        .merge(crate::savings::http::routes())
        .route_layer(middleware::from_fn_with_state(state.clone(), guard))
        // Its own token check and its own error shape (the Anthropic one), see `messages.rs`.
        .merge(crate::messages::routes(state.clone()));
    Router::new()
        .route("/healthz", get(healthz))
        .nest("/v1", v1)
        .layer(DefaultBodyLimit::max(limit))
        // Outermost, so a browser's preflight (which has no token) is answered before the guard.
        .layer(middleware::from_fn_with_state(state.clone(), cors))
        .with_state(state)
}

/// 200 while serving, 503 once draining, so a new edge task does not move DNS to a task that is about to stop.
async fn healthz(State(state): State<AppState>) -> (StatusCode, &'static str) {
    if state.drain.is_draining() {
        (StatusCode::SERVICE_UNAVAILABLE, "draining")
    } else {
        (StatusCode::OK, "ok")
    }
}

/// Equal without stopping at the first difference.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= usize::from(x ^ y);
    }
    diff == 0
}

/// The address a request comes from: the edge's header when configured, else the peer.
fn client_ip(state: &AppState, req: &Request) -> String {
    if let Some(name) = &state.client_ip_header {
        return req
            .headers()
            .get(name.as_ref())
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(',').next())
            .map_or_else(|| "unknown".to_owned(), |v| v.trim().to_owned());
    }
    req.extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map_or_else(|| "unknown".to_owned(), |c| c.0.ip().to_string())
}

fn rate_limited(wait: Duration) -> ApiError {
    let secs = wait.as_secs().max(1);
    ApiError::new(
        StatusCode::TOO_MANY_REQUESTS,
        "rate_limit_error",
        "rate_limit_exceeded",
        "too many requests, slow down and try again shortly",
    )
    .with_retry_after(Some(secs))
}

fn auth_error(err: AuthError) -> ApiError {
    match err {
        AuthError::Unauthorized(reason) => ApiError::new(
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "invalid_token",
            format!("the account token is not accepted ({reason}); sign in again"),
        ),
        // Fail closed: when collab cannot confirm the token nobody gets in.
        AuthError::Unavailable => ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "identity_unavailable",
            "the sign in service cannot confirm your account right now, try again shortly",
        ),
    }
}

/// The team a service token is bound to (`team:<ws_id>=...`), set by the guard. A request with
/// it may use that team's own provider keys; a token that is bound to no team may not.
#[derive(Debug, Clone)]
pub(crate) struct BoundTeam(pub(crate) String);

/// A token labeled `team:<ws_id>=...` may only spend that team's wallet: it must name that
/// team, and it may not name a user (the personal wallet) or another team.
fn check_team_bound(team: &str, headers: &HeaderMap) -> Result<(), ApiError> {
    let forbidden = |code: &'static str, message: &'static str| {
        ApiError::new(StatusCode::FORBIDDEN, "permission_error", code, message)
    };
    if header_str(headers, HEADER_USER).is_some() {
        return Err(forbidden(
            "token_bound_to_team",
            "this token is bound to a team wallet and cannot use a personal wallet (x-graphrt-user)",
        ));
    }
    match header_str(headers, HEADER_TEAM) {
        None => Err(forbidden(
            "team_required",
            "this token is bound to a team: send x-graphrt-team with that team",
        )),
        Some(named) if named != team => Err(forbidden(
            "team_mismatch",
            "this token is bound to another team than x-graphrt-team",
        )),
        Some(_) => Ok(()),
    }
}

/// A request turned away by the guard, and its owner when the guard already knew it.
struct Refused {
    error: ApiError,
    owner: Option<String>,
}

/// Boxed, so the `Ok` path of [`admit`] does not carry the size of an error.
impl From<ApiError> for Box<Refused> {
    fn from(error: ApiError) -> Self {
        Box::new(Refused { error, owner: None })
    }
}

impl Refused {
    /// A rate limit refusal of a known owner.
    fn of(owner: &str) -> impl FnOnce(Duration) -> Box<Self> + '_ {
        move |wait| {
            Box::new(Self {
                error: rate_limited(wait),
                owner: Some(owner.to_owned()),
            })
        }
    }
}

/// The guard in front of `/v1`: limit by address, then work out who is calling, then limit
/// by account (or by team for a service caller). A service token is checked first, then an
/// account token with collab. A refusal here has no request line: it is counted for the summary
/// written once a minute (`refusals.rs`), so a flood of them costs one line.
pub(crate) async fn guard(
    State(state): State<AppState>,
    mut req: Request,
    next: Next,
) -> Result<Response, ApiError> {
    match admit(&state, &mut req).await {
        Ok(()) => Ok(next.run(req).await),
        Err(refused) => {
            state
                .refusals
                .note(refused.error.code(), refused.owner.as_deref());
            Err(refused.error)
        }
    }
}

/// Whether `presented` is let past the per address limit (`ROUTER_IP_EXEMPT_KEYS`): an API key
/// whose id is in that list, that billing checked within the last `KEY_TTL` (only the cache is
/// read, so text sent from one address never makes the router ask billing), of a team, and with
/// a spending limit. Revoked, its limits taken off, or not a team's: the cache says so within
/// `KEY_TTL` and the address limit applies again.
fn ip_exempt(state: &AppState, presented: &str) -> bool {
    if state.ip_exempt_keys.is_empty() || !crate::console::looks_like_api_key(presented) {
        return false;
    }
    state.key_cache.cached(presented).is_some_and(|owner| {
        owner.team_id.is_some() && owner.has_limit && state.ip_exempt_keys.contains(&owner.key_id)
    })
}

/// What [`guard`] checks. `Ok` leaves the caller (and the rest) in the request's extensions.
async fn admit(state: &AppState, req: &mut Request) -> Result<(), Box<Refused>> {
    let presented = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .unwrap_or("")
        .to_owned();

    // Cheap and before anything else: junk from one address must not reach collab. Per
    // network, not per address: an IPv6 /64 is one client (F12). A key staff chose is let past
    // (see `ip_exempt`); its team's limit below still applies.
    let ip = client_ip(state, req);
    if !ip_exempt(state, &presented) {
        state
            .ip_limit
            .check(&crate::ratelimit::network_key(&ip))
            .map_err(rate_limited)?;
    }
    req.extensions_mut().insert(ClientAddr(ip));

    if state.insecure_no_auth {
        req.extensions_mut().insert(Caller::Service);
        return Ok(());
    }
    if presented.is_empty() {
        return Err(ApiError::unauthorized().into());
    }
    // Every entry is compared, so the time does not say which one matched.
    let mut service = false;
    let mut bound_team: Option<&str> = None;
    for entry in state.tokens.iter() {
        if constant_time_eq(entry.token.as_bytes(), presented.as_bytes()) {
            service = true;
            bound_team = bound_team.or(entry.team.as_deref());
        }
    }
    if service {
        if let Some(team) = bound_team {
            check_team_bound(team, req.headers())?;
        }
        // The service names who it speaks for; limit that principal, not the shared token.
        let named = header_str(req.headers(), HEADER_TEAM)
            .map(|t| (true, t))
            .or_else(|| header_str(req.headers(), HEADER_USER).map(|u| (false, u)));
        if let Some((is_team, owner)) = named {
            let (limiter, key) = if is_team {
                (&state.team_limit, format!("team:{owner}"))
            } else {
                (&state.account_limit, format!("acct:{owner}"))
            };
            limiter.check(&key).map_err(Refused::of(owner))?;
        }
        // A token bound to a team is proof for that team (billing checks the same entry).
        if let Some(team) = bound_team {
            let bound = BoundTeam(team.to_owned());
            req.extensions_mut().insert(bound);
        }
        req.extensions_mut().insert(Caller::Service);
        return Ok(());
    }
    if crate::console::looks_like_api_key(&presented) {
        let owner = state
            .key_cache
            .verify(state.meter.as_ref(), &presented)
            .await
            .map_err(|e| match e {
                // Billing cannot say: fail closed, never a pass.
                crate::meter::ConsoleError::NotConfigured => ApiError::unauthorized(),
                other => crate::console::console_error(&other),
            })?
            .ok_or_else(|| {
                ApiError::new(
                    StatusCode::UNAUTHORIZED,
                    "authentication_error",
                    "invalid_api_key",
                    "the API key is not valid or was revoked",
                )
            })?;
        // A key of a team is limited as the team, like its service token; a personal key as
        // the account.
        match &owner.team_id {
            Some(team) => state
                .team_limit
                .check(&format!("team:{team}"))
                .map_err(Refused::of(team)),
            None => state
                .account_limit
                .check(&format!("acct:{}", owner.account_id))
                .map_err(Refused::of(&owner.account_id)),
        }?;
        // A key of a team spends that team's wallet and no other: it is scoped to the team, as
        // an operator (it calls models, it tops nothing up), and its requests name the member
        // who made it. Billing checked the key; the team is not taken from any header.
        req.extensions_mut().insert(crate::key_limit::UsedKey {
            id: owner.key_id.clone(),
            limit_reached: owner.limit_reached.clone(),
        });
        let roles = owner
            .team_id
            .iter()
            .map(|team| (team.clone(), TeamRole::Operator))
            .collect();
        let identity = crate::auth::Identity {
            account_id: owner.account_id,
            roles,
            expires_at: i64::MAX,
            team_scope: owner.team_id,
        };
        req.extensions_mut().insert(Caller::Key(identity));
        return Ok(());
    }
    let Some(verifier) = &state.verifier else {
        return Err(ApiError::unauthorized().into());
    };
    let identity = verifier.verify(&presented).await.map_err(auth_error)?;
    state
        .account_limit
        .check(&format!("acct:{}", identity.account_id))
        .map_err(Refused::of(&identity.account_id))?;
    req.extensions_mut().insert(Caller::Account(identity));
    Ok(())
}

pub(crate) struct ApiJson<T>(pub(crate) T);

impl<S, T> FromRequest<S> for ApiJson<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(v)) => Ok(Self(v)),
            Err(rej) => Err(match &rej {
                JsonRejection::BytesRejection(_)
                    if rej.status() == StatusCode::PAYLOAD_TOO_LARGE =>
                {
                    ApiError::new(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "invalid_request_error",
                        "request_too_large",
                        "the request body is too large",
                    )
                }
                // The text of a JSON error can quote the input, so it is not echoed.
                _ => ApiError::invalid_request("invalid_body", "the request body is not valid"),
            }),
        }
    }
}

pub(crate) fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
}

pub(crate) fn valid_id(v: &str) -> bool {
    v.len() <= MAX_ID_LEN && v.bytes().all(|b| b.is_ascii_graphic())
}

/// The id every downstream call hangs off (and the billing keys with it). It is always made
/// here: a key the client picks must never become a billing key, or a client that repeats it
/// (many SDKs send a fixed one) would replay a spent hold and get answers nobody pays for.
/// The client's `Idempotency-Key` is only read where it cannot cost anything, see the planner.
pub(crate) fn request_id() -> String {
    format!("req_{}", Uuid::new_v4().simple())
}

/// Who is charged and who caused the request. A service names both in headers (it is
/// trusted to). An account caller is never believed about itself: the account id and the role
/// come from collab, a team header is only accepted for a team the account belongs to, and
/// only as operator or owner (a viewer does not call models).
pub(crate) fn principal(
    headers: &HeaderMap,
    caller: &Caller,
    meter_charges: bool,
) -> Result<Option<Principal>, ApiError> {
    match caller {
        Caller::Service => service_principal(headers, meter_charges),
        Caller::Account(who) | Caller::Key(who) => account_principal(headers, who, meter_charges),
    }
}

fn account_principal(
    headers: &HeaderMap,
    who: &crate::auth::Identity,
    meter_charges: bool,
) -> Result<Option<Principal>, ApiError> {
    // A token scoped to one team (`ws`) spends that team's credit and nothing else, the same
    // rule the wallet and top up apply.
    let team = crate::wallet::account_team(who, headers)?;
    let user = header_str(headers, HEADER_USER);
    if user.is_some_and(|u| u != who.account_id) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "permission_error",
            "owner_mismatch",
            "you can only spend your own credit",
        ));
    }
    if let Some(team) = team {
        if user.is_some() {
            return Err(ApiError::invalid_request(
                "ambiguous_owner",
                "send either x-graphrt-team or x-graphrt-user, not both",
            ));
        }
        return match who.role_in(team) {
            None => Err(ApiError::new(
                StatusCode::NOT_FOUND,
                "invalid_request_error",
                "team_not_found",
                "team not found",
            )),
            Some(TeamRole::Viewer) => Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "permission_error",
                "viewer_cannot_call_models",
                "a viewer of the team cannot use its credit; ask a team owner for the operator role",
            )),
            Some(_) => Ok(Some(Principal {
                kind: OwnerKind::Team,
                owner_ref: team.to_owned(),
                actor: who.account_id.clone(),
            })),
        };
    }
    if meter_charges {
        Ok(Some(Principal {
            kind: OwnerKind::User,
            owner_ref: who.account_id.clone(),
            actor: who.account_id.clone(),
        }))
    } else {
        Ok(None)
    }
}

/// Which product a request came from: a service token is a Studio server, a `grt_` key is an API
/// key, and a person's sign in is the console when a browser sent it (an `Origin` header, which a
/// browser always sets on a cross origin call) and the Desktop app otherwise.
fn usage_source(caller: &Caller, headers: &HeaderMap) -> UsageSource {
    match caller {
        Caller::Service => UsageSource::Studio,
        Caller::Key(_) => UsageSource::ApiKey,
        Caller::Account(_) if headers.contains_key(header::ORIGIN) => UsageSource::Console,
        Caller::Account(_) => UsageSource::Desktop,
    }
}

fn service_principal(
    headers: &HeaderMap,
    meter_charges: bool,
) -> Result<Option<Principal>, ApiError> {
    let team = header_str(headers, HEADER_TEAM);
    let user = header_str(headers, HEADER_USER);
    let actor = header_str(headers, HEADER_ACTOR);
    for v in [team, user, actor].into_iter().flatten() {
        if !valid_id(v) {
            return Err(ApiError::invalid_request(
                "invalid_owner",
                "owner and actor ids must be printable ascii of at most 128 characters",
            ));
        }
    }
    match (team, user) {
        (Some(_), Some(_)) => Err(ApiError::invalid_request(
            "ambiguous_owner",
            "send either x-graphrt-team or x-graphrt-user, not both",
        )),
        (Some(team), None) => {
            let actor = actor.ok_or_else(|| {
                ApiError::invalid_request(
                    "actor_required",
                    "a team request must name the member that caused it (x-graphrt-actor)",
                )
            })?;
            Ok(Some(Principal {
                kind: OwnerKind::Team,
                owner_ref: team.to_owned(),
                actor: actor.to_owned(),
            }))
        }
        (None, Some(user)) => Ok(Some(Principal {
            kind: OwnerKind::User,
            owner_ref: user.to_owned(),
            actor: actor.unwrap_or(user).to_owned(),
        })),
        (None, None) if meter_charges => Err(ApiError::invalid_request(
            "owner_required",
            "send x-graphrt-team (with x-graphrt-actor) or x-graphrt-user, or your own provider key",
        )),
        (None, None) => Ok(None),
    }
}

pub(crate) fn meter_error(err: &MeterError, console_url: Option<&str>) -> ApiError {
    match err {
        MeterError::KeyLimit(r) => crate::key_limit::refusal_error(r, console_url),
        MeterError::MemberCap {
            requested_micro,
            used_micro,
            cap_micro,
        } => ApiError::new(
            StatusCode::PAYMENT_REQUIRED,
            "billing_error",
            "member_cap_exceeded",
            "this member reached the monthly limit the team owner set",
        )
        .with_extra("resumable", json!(false))
        .with_extra("requested_micro", json!(requested_micro))
        .with_extra("used_micro", json!(used_micro))
        .with_extra("cap_micro", json!(cap_micro)),
        MeterError::InsufficientCredit {
            requested_micro,
            available_micro,
            resumable,
        } => ApiError::new(
            StatusCode::PAYMENT_REQUIRED,
            "billing_error",
            "insufficient_credit",
            "not enough credit for this request",
        )
        .with_extra("resumable", json!(resumable))
        .with_extra("requested_micro", json!(requested_micro))
        .with_extra("available_micro", json!(available_micro)),
        MeterError::TrialLimit {
            requested_micro,
            limit_micro,
        } => ApiError::new(
            StatusCode::PAYMENT_REQUIRED,
            "billing_error",
            "trial_hold_limit_exceeded",
            "this request is larger than the per request limit of the free credit; shorten the input, pick a smaller model or top up",
        )
        .with_extra("resumable", json!(false))
        .with_extra("requested_micro", json!(requested_micro))
        .with_extra("limit_micro", json!(limit_micro)),
        MeterError::ModelNotPriced => ApiError::new(
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            "model_not_available",
            "the model is not available with credit",
        ),
        MeterError::WalletFrozen => ApiError::new(
            StatusCode::FORBIDDEN,
            "billing_error",
            "wallet_frozen",
            "the wallet is frozen",
        ),
        MeterError::Unavailable => ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "billing_error",
            "billing_unavailable",
            "billing is unavailable, so requests with credit are paused; try again in a moment",
        )
        .with_retry_after(Some(5)),
        MeterError::HoldClosed | MeterError::Rejected(_) => ApiError::new(
            StatusCode::BAD_GATEWAY,
            "billing_error",
            "billing_error",
            "billing could not process the request",
        ),
    }
}

fn provider_error(err: &ProviderError, byok: bool) -> ApiError {
    match err {
        ProviderError::Rejected { status, message } => {
            let status = match *status {
                404 => StatusCode::NOT_FOUND,
                413 => StatusCode::PAYLOAD_TOO_LARGE,
                422 => StatusCode::UNPROCESSABLE_ENTITY,
                _ => StatusCode::BAD_REQUEST,
            };
            ApiError::new(
                status,
                "invalid_request_error",
                "provider_rejected",
                message.clone(),
            )
        }
        ProviderError::Auth if byok => ApiError::new(
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "invalid_provider_key",
            "the provider refused the api key you sent",
        ),
        ProviderError::Auth => ApiError::new(
            StatusCode::BAD_GATEWAY,
            "server_error",
            "provider_auth_failed",
            "the router could not authenticate to the provider",
        ),
        ProviderError::RateLimited { retry_after_secs } => ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limit_error",
            "provider_rate_limited",
            "the provider is rate limiting requests",
        )
        .with_retry_after(*retry_after_secs),
        // The caller's own key has no credit at its provider: theirs to fix, so they are told.
        ProviderError::Unavailable("billing") if byok => ApiError::new(
            StatusCode::PAYMENT_REQUIRED,
            "billing_error",
            "provider_key_out_of_credit",
            "the provider says the account of the api key you sent has no credit or billing left",
        ),
        // The caller's own key is not set up for the call (an Anthropic workspace it does not
        // belong to): theirs to fix, so they are told.
        ProviderError::Unavailable("key_config") if byok => ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "provider_key_misconfigured",
            "the provider says the api key you sent is not set up for this call (check its workspace)",
        ),
        ProviderError::Unavailable(_) => ApiError::new(
            StatusCode::BAD_GATEWAY,
            "server_error",
            "provider_unavailable",
            "the provider is unavailable",
        ),
        ProviderError::Protocol => ApiError::new(
            StatusCode::BAD_GATEWAY,
            "server_error",
            "provider_protocol_error",
            "the provider sent an answer the router could not read",
        ),
        ProviderError::NotConfigured => ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "provider_not_configured",
            "the provider is not configured on this router",
        ),
        ProviderError::CircuitOpen { retry_after_secs } => ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "provider_unavailable",
            "the provider failed repeatedly and is paused for a moment, try again shortly",
        )
        .with_retry_after(Some(*retry_after_secs)),
    }
}

/// Settles a reservation exactly once. A commit billing cannot take right now (down, 5xx, a
/// deploy) is not dropped: it goes on in the background with the same idempotency key, and
/// the hold is released only when every try is used up. Each lost commit leaves one
/// structured `commit_failed` log line with everything needed to charge it by hand
/// (`scripts/reconcile-commits.py`).
pub(crate) struct Settler {
    pub(crate) meter: Arc<dyn Meter>,
    pub(crate) reservation: Reservation,
    pub(crate) provider: String,
    pub(crate) model: String,
    pub(crate) request_id: String,
    /// Wallet owner and the account that caused the request, for the `commit_failed` line.
    pub(crate) owner: Option<String>,
    pub(crate) actor: Option<String>,
    pub(crate) route_tier: Option<&'static str>,
    /// Who really answered, when it was not the model the request is stamped with.
    pub(crate) served_by: Option<ServedBy>,
    /// The id of the platform key the call that answered used, when it came from billing.
    pub(crate) platform_key_id: Option<String>,
    /// The run allowance this call was counted against, settled with the call.
    pub(crate) run_cover: Option<(Arc<Confirmer>, RunCover)>,
    /// Waits between the background tries of a commit billing could not take.
    pub(crate) retry_delays: Vec<Duration>,
}

/// A commit that billing did not take on the first round, kept until it is charged or given up.
struct LostCommit {
    meter: Arc<dyn Meter>,
    reservation: Reservation,
    commit: CommitRequest,
    owner: Option<String>,
    actor: Option<String>,
    retry_delays: Vec<Duration>,
}

impl LostCommit {
    /// Tries again after each delay. The meter re-sends the same idempotency key, so a commit
    /// that billing applied while its answer was lost is replayed, never charged twice.
    async fn run(self, first_error: MeterError) {
        let mut error = first_error;
        let mut tries: u32 = 1;
        for delay in &self.retry_delays {
            if !matches!(error, MeterError::Unavailable) {
                break;
            }
            tokio::time::sleep(*delay).await;
            tries += 1;
            match self.meter.commit(&self.reservation, &self.commit).await {
                Ok(_) => {
                    tracing::info!(
                        target: "graphrt_router::billing",
                        event = "commit_recovered",
                        request_id = %self.reservation.request_id,
                        tries,
                        "commit went through on a retry"
                    );
                    return;
                }
                Err(e) => error = e,
            }
        }
        self.give_up(&error, tries).await;
    }

    /// Billing never took the commit. Say so in a form a script can read, then free the credit.
    async fn give_up(&self, error: &MeterError, tries: u32) {
        let c = &self.commit;
        tracing::error!(
            target: "graphrt_router::billing",
            event = "commit_failed",
            request_id = %self.reservation.request_id,
            hold_id = self.reservation.hold_id.as_deref(),
            owner = self.owner.as_deref().map(crate::log::loggable_id).as_deref(),
            actor = self.actor.as_deref().map(crate::log::loggable_id).as_deref(),
            provider = %c.provider,
            model = %c.model,
            input_tokens = c.usage.input,
            output_tokens = c.usage.output,
            cache_read_tokens = c.usage.cache_read,
            cache_write_tokens = c.usage.cache_write,
            reasoning_tokens = c.usage.reasoning,
            outcome = c.outcome,
            usage_estimated = c.usage_estimated,
            tries,
            reason = %error,
            "commit failed for good, the answer was not charged"
        );
        // A hold that billing already closed has nothing left to release.
        if matches!(error, MeterError::HoldClosed) {
            return;
        }
        if let Err(err) = self.meter.release(&self.reservation).await {
            tracing::error!(
                target: "graphrt_router::billing",
                event = "release_failed",
                request_id = %self.reservation.request_id,
                error = %err,
                "release failed, the hold will expire"
            );
        }
    }
}

impl Settler {
    pub(crate) async fn commit(
        &self,
        usage: Usage,
        outcome: &'static str,
        estimated: bool,
    ) -> Option<Settlement> {
        let commit = CommitRequest {
            provider: self.provider.clone(),
            model: self.model.clone(),
            usage,
            route_tier: self.route_tier,
            served_by: self.served_by.clone(),
            outcome,
            usage_estimated: estimated,
            platform_key_id: self.platform_key_id.clone(),
        };
        match self.meter.commit(&self.reservation, &commit).await {
            Ok(s) => {
                if let Some((confirmer, cover)) = &self.run_cover {
                    confirmer.settle_run(cover, s.charged_micro);
                }
                Some(s)
            }
            Err(err) => {
                // The caller must not wait on a billing that is down: the answer goes now and
                // the commit goes on without it.
                let lost = LostCommit {
                    meter: Arc::clone(&self.meter),
                    reservation: self.reservation.clone(),
                    commit,
                    owner: self.owner.clone(),
                    actor: self.actor.clone(),
                    retry_delays: self.retry_delays.clone(),
                };
                tokio::spawn(lost.run(err));
                None
            }
        }
    }

    /// A fallback provider answered. Billing is told who did and prices the cheaper of the
    /// tier's own model and the one that answered, with the real tokens. The hold was made for
    /// the tier's model, so the charge never goes past it.
    fn note_served(&mut self, served: &Served) {
        self.served_by = served.is_fallback().then(|| ServedBy {
            provider: served.provider.to_owned(),
            model: served.model.clone(),
        });
        // The key of the provider that answered (after a failover between keys, the one that
        // answered, not one that was refused).
        self.platform_key_id.clone_from(&served.key_id);
    }

    pub(crate) async fn release(&self) {
        if let Some((confirmer, cover)) = &self.run_cover {
            confirmer.release_run(cover);
        }
        if let Err(err) = self.meter.release(&self.reservation).await {
            tracing::error!(
                request_id = %self.request_id,
                error = %err,
                "release failed, the hold will expire"
            );
        }
    }
}

struct Ctx {
    request_id: String,
    provider_id: &'static str,
    model: String,
    principal: Option<Principal>,
    byok: bool,
    stream: bool,
    include_usage: bool,
    started: Instant,
    route: Option<RouteInfo>,
    /// Who answered a routed request and what was passed over, for headers and the body.
    served: Option<ServedFacts>,
    /// Set when `max_tokens` was lowered to fit the wallet.
    fit: Option<OutputFit>,
    /// A stream's first token: how long the provider that answered took to it, and how long
    /// the request had been here by then (the providers passed over before are in that one).
    first_token: Option<(fallback::FirstToken, Duration)>,
    /// `reasoning_effort` as the caller sent it (checked to be one of the five words).
    reasoning_effort: Option<String>,
    /// Which product the request came from, told to billing (`usage_source`).
    source: Option<UsageSource>,
    /// The id of the platform key that served the request, when one did.
    platform_key: Option<String>,
    /// The id of the caller's `grt_` key, told to billing so it counts the request for that key.
    api_key_id: Option<String>,
    /// Who the log line names when `principal` (the owner billing is told) is not set: the
    /// owner of a request on credit as the door checked it, before the principal is worked out,
    /// and, with `ROUTER_LOG_BYOK_OWNER`, the owner of a request on the caller's own key.
    log_owner: Option<Principal>,
    paid_with: PaidWith,
    /// `x-graphrt-run-id`, when it is a valid id.
    run_id: Option<String>,
    /// `ROUTER_LOG_BYOK_OWNER`.
    byok_owner_logged: bool,
}

/// What a client may be told about how a routed request was served.
#[derive(Debug, Clone)]
struct ServedFacts {
    tier: &'static str,
    /// The model the request is stamped with (the first of the tier), the one the hold is for.
    tier_model: String,
    /// The model the charge is priced as. Until billing says otherwise it is the tier's model;
    /// after a fallback billing prices the cheaper of the two.
    priced_model: String,
    served_model: String,
    served_provider: &'static str,
    skipped: Vec<fallback::Skipped>,
    escalated: bool,
    /// `max_tokens` was lowered to fit the wallet.
    output_limit: Option<OutputFit>,
    /// Set for a stream: how long the provider that answered took to its first token.
    first_token: Option<fallback::FirstToken>,
}

impl ServedFacts {
    fn is_fallback(&self) -> bool {
        !self.skipped.is_empty() && self.served_model != self.tier_model
    }

    /// `model:reason` or `model:reason/detail`, comma separated.
    fn reason_text(&self) -> String {
        self.skipped
            .iter()
            .map(|k| {
                if k.detail.is_empty() {
                    format!("{}:{}", k.model, k.reason)
                } else {
                    format!("{}:{}/{}", k.model, k.reason, k.detail)
                }
            })
            .collect::<Vec<_>>()
            .join(",")
    }

    fn json(&self) -> serde_json::Value {
        let mut v = json!({
            "tier": self.tier,
            "served_model": self.served_model,
            "served_provider": self.served_provider,
            "priced_model": self.priced_model,
            "tier_model": self.tier_model,
            "fallback": self.is_fallback(),
            "fallback_reason": self.is_fallback().then(|| self.reason_text()),
            "escalated": self.escalated,
        });
        if let (Some(t), Some(obj)) = (&self.first_token, v.as_object_mut()) {
            obj.insert("first_token_ms".into(), json!(t.first_token_ms));
            if let Some(began) = t.thinking_started_ms {
                obj.insert("thinking_started_ms".into(), json!(began));
            }
        }
        if let (Some(fit), Some(obj)) = (&self.output_limit, v.as_object_mut()) {
            obj.insert(
                "max_tokens".into(),
                json!({"asked": fit.asked, "granted": fit.granted, "limited_by": fit.limited_by}),
            );
        }
        v
    }

    fn set_headers(&self, res: &mut Response) {
        set_header(res, HEADER_SERVED_MODEL, &self.served_model);
        set_header(res, HEADER_SERVED_PROVIDER, self.served_provider);
        set_header(res, HEADER_PRICED_MODEL, &self.priced_model);
        if self.is_fallback() {
            set_header(res, HEADER_FALLBACK, "true");
            set_header(res, HEADER_FALLBACK_REASON, &self.reason_text());
        }
    }
}

impl Ctx {
    fn log(
        &self,
        outcome: &str,
        error_code: Option<&str>,
        usage: Usage,
        estimated: bool,
        http_status: u16,
    ) {
        let named = self.principal.as_ref().or(self.log_owner.as_ref());
        RequestLog {
            request_id: &self.request_id,
            provider: self.provider_id,
            model: &self.model,
            owner: named.map(|p| p.owner_ref.as_str()),
            actor: named.map(|p| p.actor.as_str()),
            stream: self.stream,
            byok: self.byok,
            outcome,
            error_code,
            usage,
            usage_estimated: estimated,
            latency: self.started.elapsed(),
            reasoning_effort: self.reasoning_effort.as_deref(),
            first_token_ms: self.first_token.map(|(t, _)| t.first_token_ms),
            thinking_started_ms: self.first_token.and_then(|(t, _)| t.thinking_started_ms),
            request_first_token_ms: self
                .first_token
                .map(|(_, waited)| u64::try_from(waited.as_millis()).unwrap_or(u64::MAX)),
            route: self.route.as_ref(),
            platform_key: self.platform_key.as_deref(),
            source: self.source.map(UsageSource::as_str),
            paid_with: Some(self.paid_with),
            api_key_id: self.api_key_id.as_deref(),
            run_id: self.run_id.as_deref(),
            http_status,
            byok_owner_logged: self.byok_owner_logged,
        }
        .emit();
    }

    fn fail(&self, err: ApiError) -> ApiError {
        self.log(
            "error",
            Some(err.code()),
            Usage::default(),
            false,
            err.status().as_u16(),
        );
        err
    }
}

/// The owner and actor of a request as the door checked them, whether or not billing is told:
/// what [`principal`] says for a charged request. `None` when the caller names nobody valid.
pub(crate) fn known_owner(headers: &HeaderMap, caller: &Caller) -> Option<Principal> {
    principal(headers, caller, true).ok().flatten()
}

/// Log and header facts about who answered.
fn note_served(ctx: &mut Ctx, served: &Served, priced_model: &str) {
    ctx.provider_id = served.provider;
    ctx.model.clone_from(&served.model);
    ctx.platform_key.clone_from(&served.key_id);
    // A stream comes back from the fallback with its first token in hand, so now is when the
    // caller stops waiting for it.
    ctx.first_token = served.first_token.map(|t| (t, ctx.started.elapsed()));
    if let Some(info) = ctx.route.as_mut() {
        info.fallback_hops = served.index;
        let facts = ServedFacts {
            tier: info.tier,
            tier_model: priced_model.to_owned(),
            priced_model: priced_model.to_owned(),
            served_model: served.model.clone(),
            served_provider: served.provider,
            skipped: served.skipped.clone(),
            escalated: false,
            output_limit: ctx.fit.clone(),
            first_token: served.first_token,
        };
        info.passed_over = (!served.skipped.is_empty()).then(|| facts.reason_text());
        ctx.served = Some(facts);
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn set_header(res: &mut Response, name: &'static str, value: &str) {
    if let Ok(v) = HeaderValue::from_str(value) {
        res.headers_mut().insert(HeaderName::from_static(name), v);
    }
}

/// The task hint of the request, when the header holds a plausible one.
fn task_hint(headers: &HeaderMap) -> Option<String> {
    header_str(headers, HEADER_TASK)
        .map(str::to_ascii_lowercase)
        .filter(|h| valid_hint(h))
}

/// Identifies the conversation of a routed request, for tier stickiness: the caller's own
/// `x-graphrt-session` if it sent one, else the system prompt and first user message, which
/// stay the same while a conversation grows, plus the task hint. Scoped to the wallet owner and hashed, so no
/// prompt text is kept and nobody can land in another caller's conversation.
fn session_key(
    headers: &HeaderMap,
    norm: &NormalizedRequest,
    principal: Option<&Principal>,
) -> Option<String> {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(
        principal
            .map_or("anonymous", |p| p.owner_ref.as_str())
            .as_bytes(),
    );
    h.update([0]);
    match header_str(headers, HEADER_SESSION).filter(|v| valid_id(v)) {
        Some(id) => {
            h.update(b"header");
            h.update(id.as_bytes());
        }
        None => {
            let first = norm
                .messages
                .iter()
                .find(|m| m.role == Role::User && !m.text.is_empty())?;
            h.update(b"derived");
            // A different kind of work (the task hint) is a different conversation.
            h.update(task_hint(headers).unwrap_or_default().as_bytes());
            h.update([0]);
            h.update(norm.system.as_deref().unwrap_or_default().as_bytes());
            h.update([0]);
            h.update(first.text.as_bytes());
        }
    }
    Some(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// What the scorer may see of a request. The prompt text in it is cut to its first
/// characters (`head`), and only the last user message counts.
fn route_context(headers: &HeaderMap, norm: &NormalizedRequest, wants_json: bool) -> RouteContext {
    let head: String = norm
        .messages
        .iter()
        .rev()
        .find(|m| m.role == Role::User && !m.text.is_empty())
        .map(|m| m.text.chars().take(MAX_EXCERPT_CHARS).collect())
        .unwrap_or_default();
    RouteContext {
        hint: task_hint(headers),
        input_tokens: estimate::input_tokens(norm),
        wants_json,
        has_system: norm.system.is_some(),
        turns: norm.messages.len(),
        head,
    }
}

fn route_info(plan: &RoutePlan) -> RouteInfo {
    RouteInfo {
        tier: plan.target.tier.as_str(),
        scored_by: plan.scored_by,
        fallback_reason: plan.fallback_reason,
        raised_for_confidence: plan.raised_for_confidence,
        hint_bias: plan.bias_applied,
        capped_by_cost: plan.capped_by_cost,
        escalation: None,
        config_version: plan.config_version,
        scorer_input_tokens: plan.scorer_cost.as_ref().map_or(0, |c| c.input_tokens),
        weight_lite: plan.weights.lite,
        weight_standard: plan.weights.standard,
        weight_pro: plan.weights.pro,
        confidence: plan.confidence,
        fallback_hops: 0,
        passed_over: None,
        sticky: plan.sticky,
    }
}

/// What a routed request carries from the plan to the task that runs it.
struct Route {
    wants_json: bool,
    /// Where one failed answer is redone, with the providers that can serve it.
    escalation: Option<(Target, Vec<Candidate>)>,
}

/// The models of a tier that this router can serve, in order.
fn candidates(registry: &Registry, target: &Target) -> Vec<Candidate> {
    std::iter::once(&target.model)
        .chain(&target.fallbacks)
        .filter_map(|model| {
            registry.resolve(model).map(|provider| Candidate {
                model: model.clone(),
                provider,
                creds: None,
            })
        })
        .collect()
}

/// `GET /v1/wallet`: the caller's balance (and its team's), asked of the meter.
async fn wallet_balance(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    crate::wallet::wallet(state.meter.as_ref(), &caller, &headers).await
}

/// `POST /v1/topups`: start a top up for the account (see `topup.rs`).
async fn create_topup(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    headers: HeaderMap,
    ApiJson(body): ApiJson<crate::topup::TopupBody>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    crate::topup::create(state.meter.as_ref(), &caller, &headers, body).await
}

/// `GET /v1/topups/{id}`: where a top up stands.
async fn topup_status(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    crate::topup::status(state.meter.as_ref(), &caller, &id).await
}

/// `POST /v1/keys`: make an API key for the signed in account (see `console.rs`).
async fn create_key(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    headers: HeaderMap,
    ApiJson(body): ApiJson<crate::console::KeyBody>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    crate::console::create_key(state.meter.as_ref(), &caller, &headers, body).await
}

/// `GET /v1/keys`: the keys of the account (or of the team named), never their secrets.
async fn list_keys(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    let Json(mut list) = crate::console::list_keys(state.meter.as_ref(), &caller, &headers).await?;
    // A team's keys say who made them. The names come from collab, with the person's own
    // token, and are only labels: without them the list is the same, with nulls.
    if let (Some(team), Some(verifier), Some(token)) = (
        list["team_id"].as_str().map(str::to_owned),
        &state.verifier,
        bearer_token(&headers),
    ) {
        let labels = verifier.workspace_members(token, &team).await;
        crate::console::label_makers(&mut list, &labels);
    }
    Ok(Json(list))
}

/// `DELETE /v1/keys/{id}`: revoke a key of the account (or of the team named).
async fn revoke_key(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<StatusCode, ApiError> {
    crate::console::revoke_key(
        state.meter.as_ref(),
        &state.key_cache,
        &caller,
        &headers,
        &id,
    )
    .await
}

/// `PUT /v1/keys/{id}/limits`: the daily, weekly and monthly limit of a key (see `console.rs`).
async fn set_key_limits(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
    ApiJson(body): ApiJson<crate::console::LimitsBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    crate::console::set_key_limits(
        state.meter.as_ref(),
        &state.key_cache,
        &caller,
        &headers,
        &id,
        body,
    )
    .await
}

/// How long the price book is remembered before billing is asked again.
const MODELS_TTL: Duration = Duration::from_secs(60);

/// `GET /v1/models`: the models a client may ask for. A model is listed when billing has a
/// price for it and a provider of this router serves it, plus the virtual model of the
/// planner. The OpenAI list shape, so SDKs that pick a model from it work.
async fn list_models(State(state): State<AppState>) -> Result<Json<serde_json::Value>, ApiError> {
    let priced = {
        let mut cache = state.models_cache.lock().await;
        match cache.as_ref() {
            Some((at, models)) if at.elapsed() < MODELS_TTL => models.clone(),
            _ => {
                let models = match state.meter.priced_models().await {
                    Ok(m) => m,
                    // No billing (local run): only what the router itself can name.
                    Err(crate::meter::ConsoleError::NotConfigured) => Vec::new(),
                    Err(e) => return Err(crate::console::console_error(&e)),
                };
                *cache = Some((std::time::Instant::now(), models.clone()));
                models
            }
        }
    };
    let mut ids: Vec<String> = priced
        .into_iter()
        .filter(|m| state.registry.resolve(m).is_some())
        .collect();
    if let Some(planner) = &state.planner {
        ids.push(planner.auto_model());
    }
    // The models of the OpenAI compatible vendors are listed without a price too: they are
    // served with the caller's own key (`byok_only`) until billing prices them.
    let byok_only: Vec<&str> = crate::provider::compat::VENDORS
        .iter()
        .flat_map(|v| v.models.iter().map(|m| m.id))
        .filter(|id| state.registry.resolve(id).is_some() && !ids.iter().any(|p| p == id))
        .collect();
    ids.extend(byok_only.iter().map(|id| (*id).to_owned()));
    ids.sort();
    ids.dedup();
    let auto = state.planner.as_ref().map(|p| p.auto_model());
    let routing = state.planner.as_ref().map(|p| p.store().current());
    let data: Vec<serde_json::Value> = ids
        .into_iter()
        .map(|id| {
            // graphrt-auto routes a request with pictures to a model that reads them.
            let vision = auto.as_deref() == Some(id.as_str())
                || routing
                    .as_ref()
                    .and_then(|c| c.models.get(&id))
                    .and_then(|m| m.vision)
                    .or_else(|| {
                        state
                            .registry
                            .resolve(&id)
                            .map(|p| p.images(&id) != crate::provider::ImageSupport::None)
                    })
                    .unwrap_or(false);
            let input: &[&str] = if vision {
                &["text", "image"]
            } else {
                &["text"]
            };
            serde_json::json!({
                "id": id, "object": "model", "created": 0, "owned_by": "graphrt",
                "vision": vision, "input_modalities": input,
                "byok_only": byok_only.contains(&id.as_str()),
            })
        })
        .collect();
    Ok(Json(serde_json::json!({ "object": "list", "data": data })))
}

/// `GET /v1/usage`: what the account's personal wallet used, request by request.
async fn usage(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    axum::extract::Query(query): axum::extract::Query<crate::console::UsageQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    crate::console::usage(state.meter.as_ref(), &caller, query).await
}

/// The models a person may choose from, taken from the routing config that is running.
fn byok_catalog(state: &AppState) -> Vec<crate::byok::CatalogEntry> {
    state
        .planner
        .as_ref()
        .map(|p| {
            crate::byok::catalog_with_vendors(&p.store().current(), &|m| {
                state.registry.resolve(m).is_some()
            })
        })
        .unwrap_or_default()
}

/// `GET /v1/usage/summary`: totals per day and per model for the dashboard.
async fn usage_summary(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<crate::byok_console::SummaryQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let Json(mut summary) =
        crate::byok_console::summary(state.meter.as_ref(), &caller, &headers, query).await?;
    // A team's summary names its members. The names come from collab, with the person's own
    // token, and are only labels: without them the summary is the same, with nulls.
    if let (Some(team), Some(verifier), Some(token)) = (
        crate::byok_console::team_with_members(&caller, &headers, &summary),
        &state.verifier,
        bearer_token(&headers),
    ) {
        let labels = verifier.workspace_members(token, team).await;
        crate::byok_console::label_members(&mut summary, &labels);
    }
    Ok(Json(summary))
}

/// The bearer token of a request, if any.
fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|t| !t.is_empty())
}

/// `GET /v1/teams`: the teams of the signed in person and their role, for the console.
async fn my_teams(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    let mut names = std::collections::HashMap::new();
    if let (Caller::Account(who), Some(verifier), Some(token)) =
        (&caller, &state.verifier, bearer_token(&headers))
    {
        let ids: Vec<String> = who.roles.keys().cloned().collect();
        names = verifier.workspace_names(token, &ids).await;
    }
    crate::byok_console::teams(&caller, &names)
}

/// `GET /v1/byok`: mode, model pool, stored keys (last 4 only) and the models on offer.
async fn byok_overview(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    crate::byok_console::overview(
        state.meter.as_ref(),
        &caller,
        &headers,
        &byok_catalog(&state),
    )
    .await
}

/// `PUT /v1/byok/keys/{provider}`: store the key of a provider (see `byok_console.rs`).
async fn byok_put_key(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    headers: HeaderMap,
    axum::extract::Path(provider): axum::extract::Path<String>,
    ApiJson(body): ApiJson<crate::byok_console::KeyBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    crate::byok_console::put_key(
        state.meter.as_ref(),
        &state.byok_cache,
        &caller,
        &headers,
        &provider,
        body,
    )
    .await
}

/// `DELETE /v1/byok/keys/{provider}`: remove a stored key.
async fn byok_delete_key(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    headers: HeaderMap,
    axum::extract::Path(provider): axum::extract::Path<String>,
) -> Result<StatusCode, ApiError> {
    crate::byok_console::delete_key(
        state.meter.as_ref(),
        &state.byok_cache,
        &caller,
        &headers,
        &provider,
    )
    .await
}

/// `PUT /v1/byok/settings`: the mode and the models the router may use.
async fn byok_put_settings(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    headers: HeaderMap,
    ApiJson(body): ApiJson<crate::byok_console::SettingsBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    crate::byok_console::put_settings(
        state.meter.as_ref(),
        &state.byok_cache,
        &caller,
        &headers,
        &byok_catalog(&state),
        body,
    )
    .await
}

/// `POST /v1/trial/claim`: claim the free trial credit (billing decides, see `console.rs`).
async fn claim_trial(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Extension(ClientAddr(ip)): Extension<ClientAddr>,
    headers: HeaderMap,
    ApiJson(body): ApiJson<crate::console::ClaimBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    crate::console::claim_trial(state.meter.as_ref(), &caller, &headers, ip, body).await
}

/// The address of the request, worked out by the guard.
#[derive(Debug, Clone)]
struct ClientAddr(String);

/// CORS for the browser console. Only the exact origins in `ROUTER_CORS_ORIGINS` get headers;
/// any other origin gets none, and the browser then refuses to read the answer. Tokens travel
/// in the `Authorization` header, never in cookies, so no credentials mode is needed.
async fn cors(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .filter(|o| state.cors_origins.iter().any(|allowed| allowed == o))
        .map(str::to_owned);
    let Some(origin) = origin else {
        return next.run(req).await;
    };
    let preflight = req.method() == axum::http::Method::OPTIONS
        && req
            .headers()
            .contains_key(header::ACCESS_CONTROL_REQUEST_METHOD);
    let mut res = if preflight {
        let mut res = Response::new(axum::body::Body::empty());
        *res.status_mut() = StatusCode::NO_CONTENT;
        let h = res.headers_mut();
        h.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            header::HeaderValue::from_static("GET, POST, PUT, DELETE, OPTIONS"),
        );
        h.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            header::HeaderValue::from_static(
                "authorization, content-type, idempotency-key, x-graphrt-team",
            ),
        );
        h.insert(
            header::ACCESS_CONTROL_MAX_AGE,
            header::HeaderValue::from_static("600"),
        );
        res
    } else {
        next.run(req).await
    };
    if let Ok(value) = header::HeaderValue::from_str(&origin) {
        let h = res.headers_mut();
        h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
        h.append(header::VARY, header::HeaderValue::from_static("Origin"));
        h.insert(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            header::HeaderValue::from_static("retry-after"),
        );
    }
    res
}

async fn chat_completions(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    bound: Option<Extension<BoundTeam>>,
    used_key: Option<Extension<crate::key_limit::UsedKey>>,
    headers: HeaderMap,
    ApiJson(req): ApiJson<ChatRequest>,
) -> Result<Response, ApiError> {
    let started = Instant::now();
    let used_key = used_key.map(|Extension(k)| k);
    let request_id = request_id();
    let stream = req.stream;
    let include_usage = req.stream_options.as_ref().is_some_and(|o| o.include_usage);
    let model = req.model.clone();
    let wants_json = req.wants_json();
    let byok_key = header_str(&headers, HEADER_PROVIDER_KEY).map(str::to_owned);
    let own_key = byok_key.is_some();
    let run_id = header_str(&headers, HEADER_RUN)
        .filter(|v| valid_id(v))
        .map(str::to_owned);
    // These refusals come before the request has a line: they are counted for the summary of
    // refusals instead (`refusals.rs`), with the owner only when `ROUTER_LOG_BYOK_OWNER` is on.
    let refused_early = |err: ApiError| {
        let owner = state
            .log_byok_owner()
            .then(|| known_owner(&headers, &caller))
            .flatten();
        state
            .refusals
            .note(err.code(), owner.as_ref().map(|p| p.owner_ref.as_str()));
        err
    };
    // An account in `byok` mode uses the provider keys it stored in the console.
    let hosted = hosted_byok(
        &state,
        &caller,
        bound.as_ref().map(|b| &b.0),
        &headers,
        own_key,
    )
    .await
    .map_err(refused_early)?;
    if let Some(res) = &hosted
        && !res.can_pay_route
    {
        return Err(refused_early(
            ApiError::new(
                StatusCode::PAYMENT_REQUIRED,
                "billing_error",
                "insufficient_credit",
                "not enough credit for the route fee of this request",
            )
            .with_extra("resumable", json!(true))
            .with_extra("requested_micro", json!(res.route_fee_micro)),
        ));
    }
    let byok = own_key || hosted.is_some();
    let paid_with = PaidWith::of(own_key, hosted.is_some());
    // A request on a provider key of the caller's own holds nothing, so billing never sees it
    // before it runs: a key whose limit is used up is stopped here, from what `keys/verify` said.
    // A request on credit is checked by billing on its hold, exactly.
    if byok && let Some(reached) = used_key.as_ref().and_then(|k| k.limit_reached.as_ref()) {
        return Err(refused_early(crate::key_limit::reached_error(
            reached,
            i64::try_from(now_secs()).unwrap_or(i64::MAX),
            state.limits.console_url.as_deref(),
        )));
    }
    let source = usage_source(&caller, &headers);
    // Who the line names. On credit: the owner the hold will be for. On the caller's own key:
    // nobody unless `ROUTER_LOG_BYOK_OWNER` is on (the payer billing is told, worked out below,
    // is still named where it was before).
    let log_owner = if !byok {
        principal(&headers, &caller, state.meter.charges())
            .ok()
            .flatten()
    } else if state.log_byok_owner() {
        known_owner(&headers, &caller)
    } else {
        None
    };

    // A request that names a real model is never routed. Only the virtual model is.
    let planner = state
        .planner
        .as_ref()
        .filter(|p| p.is_auto(&model))
        .map(Arc::clone);
    let named = if planner.is_some() {
        None
    } else {
        match state.registry.resolve(&model) {
            Some(provider) => Some(Candidate {
                model: model.clone(),
                provider,
                creds: None,
            }),
            None => {
                let e = ApiError::new(
                    StatusCode::NOT_FOUND,
                    "invalid_request_error",
                    "model_not_found",
                    "the model does not exist or is not served by this router",
                );
                RequestLog {
                    request_id: &request_id,
                    provider: "none",
                    model: crate::log::MODEL_NOT_SERVED,
                    owner: log_owner.as_ref().map(|p| p.owner_ref.as_str()),
                    actor: log_owner.as_ref().map(|p| p.actor.as_str()),
                    stream,
                    byok,
                    outcome: "error",
                    error_code: Some(e.code()),
                    usage: Usage::default(),
                    usage_estimated: false,
                    latency: started.elapsed(),
                    reasoning_effort: None,
                    first_token_ms: None,
                    thinking_started_ms: None,
                    request_first_token_ms: None,
                    route: None,
                    platform_key: None,
                    source: Some(source.as_str()),
                    paid_with: Some(paid_with),
                    api_key_id: used_key.as_ref().map(|k| k.id.as_str()),
                    run_id: run_id.as_deref(),
                    http_status: e.status().as_u16(),
                    byok_owner_logged: state.log_byok_owner(),
                }
                .emit();
                return Err(e);
            }
        }
    };
    let mut ctx = Ctx {
        request_id,
        provider_id: named.as_ref().map_or("router", |c| c.provider.id()),
        model,
        principal: None,
        byok,
        stream,
        include_usage,
        started,
        route: None,
        served: None,
        fit: None,
        first_token: None,
        reasoning_effort: None,
        source: Some(source),
        platform_key: None,
        api_key_id: used_key.map(|k| k.id),
        log_owner,
        paid_with,
        run_id,
        byok_owner_logged: state.log_byok_owner(),
    };

    if planner.is_some() && own_key {
        return Err(ctx.fail(ApiError::invalid_request(
            "routing_needs_credit",
            "the routed model cannot be used with your own provider key; name the model you want",
        )));
    }

    // A vendor the router holds no key for (neither in its environment nor from billing) serves a
    // caller's own key only. Said here, before any hold is asked of billing, so such a model can
    // never be sold as hosted by accident.
    if !byok
        && let Some(only) = &named
        && !only.provider.configured()
        && !state.health.keys().has_keys(only.provider.id())
        && crate::provider::compat::vendor(only.provider.id()).is_some()
    {
        return Err(ctx.fail(ApiError::invalid_request(
            "model_byok_only",
            "this model is served with your own provider key only: store the key in the console (BYOK) or send it in x-graphrt-provider-key",
        )));
    }

    // A request with its own provider key is not charged, so it needs no owner.
    let charged = state.meter.charges() && !byok;
    let principal = principal(&headers, &caller, charged).map_err(|e| ctx.fail(e))?;
    ctx.principal.clone_from(&principal);
    let mut norm = normalize(req, &state.limits).map_err(|e| ctx.fail(e))?;
    ctx.reasoning_effort.clone_from(&norm.reasoning_effort);
    // What a confirmation is for: the request as the client sent it, before routing picks a model.
    let fingerprint = confirm::fingerprint(&norm);

    let has_images = norm.images().next().is_some();
    let forces_tool = norm.forces_tool();
    // A named model is never swapped for another. One that refuses a forced tool is answered
    // here, before any hold or call, with what to do instead.
    if forces_tool
        && let Some(only) = &named
        && only.provider.forced_tool(&only.model) == ForcedTool::Refuses
    {
        return Err(ctx.fail(forced_tool_refused(&only.model)));
    }
    // Whether a model takes the forced tool of this request (always yes without one).
    let takes_tool = |m: &str| {
        state
            .registry
            .resolve(m)
            .is_some_and(|p| norm.tool_choice_served_by(&*p, m))
    };
    let mut skip_scope: Option<String> = None;
    let (chain, route) = match (named, planner) {
        (Some(only), _) => {
            match &hosted {
                None => (vec![only], None),
                Some(res) => {
                    let steps = byok::chain_for_model(res, &only.model, &|m| provider_id_of(&state.registry, m))
                    .ok_or_else(|| {
                        ctx.fail(ApiError::new(
                            StatusCode::NOT_FOUND,
                            "invalid_request_error",
                            "model_not_in_pool",
                            "this model is not in your list or has no key; choose it in the console",
                        ))
                    })?;
                    (byok_candidates(&state.registry, res, &steps), None)
                }
            }
        }
        (None, Some(planner)) => {
            let rc = route_context(&headers, &norm, wants_json);
            // Only a key the client chose: a generated one never comes back.
            let client_key = header_str(&headers, "idempotency-key").filter(|k| valid_id(k));
            let serves = |m: &str| {
                state
                    .registry
                    .resolve(m)
                    .is_some_and(|p| norm.served_by(&*p, m))
            };
            let session = session_key(&headers, &norm, principal.as_ref());
            skip_scope.clone_from(&session);
            let pin = header_str(&headers, HEADER_PIN_TIER)
                .map(str::to_ascii_lowercase)
                .and_then(|t| Tier::ALL.into_iter().find(|x| x.as_str() == t));
            let mut plan = planner
                .plan_with(
                    &rc,
                    norm.max_tokens,
                    has_images.then_some(&serves as &(dyn Fn(&str) -> bool + Sync)),
                    PlanOptions {
                        key: client_key,
                        session: session.as_deref(),
                        pin,
                        // Hosted BYOK serves from the person's own list, which is filtered
                        // below. The router's tiers must not move the tier for it.
                        forced_tool: (forces_tool && hosted.is_none())
                            .then_some(&takes_tool as &(dyn Fn(&str) -> bool + Sync)),
                    },
                )
                .await
                .map_err(|_| {
                    ctx.fail(if forces_tool {
                        no_forced_tool_model(has_images)
                    } else if has_images {
                        no_vision(&norm, &norm.model)
                    } else {
                        ApiError::internal()
                    })
                })?;
            let (chain, escalation) = match &hosted {
                None => {
                    let chain = candidates(&state.registry, &plan.target);
                    let esc = plan.escalate_to.clone().and_then(|t| {
                        let chain = candidates(&state.registry, &t);
                        chain
                            .first()
                            .is_some_and(|c| c.model == t.model)
                            .then_some((t, chain))
                    });
                    (chain, esc)
                }
                Some(res) => {
                    // The scorer picked a tier; the person's own list decides which models serve it.
                    // A model that refuses the forced tool of the request counts as not served,
                    // so the tier is served by the next model, or by the nearest tier, as above.
                    let any = |m: &str| provider_id_of(&state.registry, m);
                    let of = |m: &str| any(m).filter(|_| takes_tool(m));
                    let (tier, steps) = byok::chain_for_tier(res, plan.target.tier, &of)
                        .ok_or_else(|| {
                            ctx.fail(
                                if byok::chain_for_tier(res, plan.target.tier, &any).is_some() {
                                    no_forced_tool_model(has_images)
                                } else {
                                    ApiError::invalid_request(
                                        "byok_no_model",
                                        "none of the models you chose has a key; open the console and check your models",
                                    )
                                },
                            )
                        })?;
                    plan.target = Target {
                        tier,
                        model: steps[0].model.clone(),
                        fallbacks: steps.iter().skip(1).map(|s| s.model.clone()).collect(),
                    };
                    // One step up from the tier that really answers, when the person listed models there.
                    plan.escalate_to = None;
                    let mut esc = None;
                    if plan.scored_by != "replay"
                        && let Some(up) = tier.up()
                        && let Some(up_steps) = res
                            .pool
                            .get(up.as_str())
                            .map(|models| byok::chain_for_pool(res, models, &of))
                            .filter(|s| !s.is_empty())
                    {
                        let t = Target {
                            tier: up,
                            model: up_steps[0].model.clone(),
                            fallbacks: up_steps.iter().skip(1).map(|s| s.model.clone()).collect(),
                        };
                        esc = Some((t, byok_candidates(&state.registry, res, &up_steps)));
                    }
                    (byok_candidates(&state.registry, res, &steps), esc)
                }
            };
            // The first one has to be the tier's own model: it is what the request is priced as.
            let Some(first) = chain.first().filter(|c| c.model == plan.target.model) else {
                return Err(ctx.fail(ApiError::internal()));
            };
            // The scorer is ours to pay, never the person's: it is recorded, not charged.
            if let Some(cost) = &plan.scorer_cost {
                crate::routing::note_absorbed_helper(&ctx.request_id, cost);
            }
            if let Some(reason) = plan.fallback_reason {
                tracing::warn!(
                    target: "graphrt_router::routing",
                    request_id = %ctx.request_id,
                    reason,
                    "hosted scorer failed, the rules answered"
                );
            }
            norm.model.clone_from(&plan.target.model);
            ctx.provider_id = first.provider.id();
            ctx.model.clone_from(&plan.target.model);
            ctx.route = Some(route_info(&plan));
            (
                chain,
                Some(Route {
                    wants_json,
                    escalation,
                }),
            )
        }
        (None, None) => return Err(ctx.fail(ApiError::internal())),
    };
    // Whatever way the chain was made, a model that cannot read the pictures is not in it. When
    // that takes away the model the request is priced as, the request is refused with a clear
    // error instead of failing at the provider.
    let mut chain = chain;
    if has_images {
        let first = chain.first().map(|c| c.model.clone());
        chain.retain(|c| norm.served_by(&*c.provider, &c.model));
        if chain.first().map(|c| &c.model) != first.as_ref() || chain.is_empty() {
            return Err(ctx.fail(no_vision(&norm, &norm.model)));
        }
    }
    // In hosted BYOK a named model is served by its own provider with the person's key; the
    // model of a named request is the one the person asked for.
    if hosted.is_some()
        && let Some(first) = chain.first()
    {
        norm.model.clone_from(&first.model);
        ctx.provider_id = first.provider.id();
    }
    let creds = Credentials {
        api_key: byok_key,
        endpoint: None,
        workspace_id: None,
    };

    // The member (the actor of a team request, the account otherwise) and the team wallet that
    // pays the route fee of a hosted BYOK request.
    let report = hosted.is_some().then(|| ByokReport {
        meter: Arc::clone(&state.meter),
        account_id: principal
            .as_ref()
            .map_or_else(|| caller_account(&caller), |p| p.actor.clone()),
        team_id: principal
            .as_ref()
            .filter(|p| p.kind == OwnerKind::Team)
            .map(|p| p.owner_ref.clone()),
    });

    let job_run_id = ctx.run_id.clone();
    // The rest runs in its own task. A client that hangs up drops this handler, and the
    // reservation must still be settled, so nothing after the reserve may be cancelled with it.
    let job = tokio::spawn(execute(
        Arc::clone(&state.meter),
        Arc::clone(&state.limits),
        chain,
        norm,
        creds,
        ctx,
        Job {
            principal,
            run_id: job_run_id,
            skip_scope,
            fit_output: match header_str(&headers, HEADER_FIT_OUTPUT)
                .map(str::to_ascii_lowercase)
                .as_deref()
            {
                Some("balance") => true,
                Some("none") => false,
                _ => state.limits.fit_output_default,
            },
            confirm: ConfirmCtx {
                header: header_str(&headers, HEADER_CONFIRM).map(str::to_owned),
                fingerprint,
                confirmer: Arc::clone(&state.confirmer),
                accepted: std::sync::atomic::AtomicBool::new(false),
                run_left: Mutex::new(None),
            },
            route,
            health: (!byok).then(|| Arc::clone(&state.health)),
            fallback: state.fallback,
            report,
        },
    ));
    job.await.map_err(|_| ApiError::internal())?
}

/// What it takes to decide whether an expensive request is confirmed.
struct ConfirmCtx {
    /// `x-graphrt-confirm` as the client sent it.
    header: Option<String>,
    /// Of the request as sent, for binding a token to it.
    fingerprint: String,
    confirmer: Arc<Confirmer>,
    /// Set once a confirmation was accepted: it covers the escalation of the same request too.
    accepted: std::sync::atomic::AtomicBool,
    /// Seconds left of the run's confirmation, when this call was covered by it.
    run_left: Mutex<Option<u64>>,
}

impl ConfirmCtx {
    fn note_run(&self, secs: u64) {
        *self.run_left.lock().unwrap_or_else(PoisonError::into_inner) = Some(secs);
    }

    fn run_left(&self) -> Option<u64> {
        *self.run_left.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// What the handler hands to the task that owns the request from the reserve on.
struct Job {
    principal: Option<Principal>,
    run_id: Option<String>,
    /// A hold the wallet cannot cover is asked again with a lower `max_tokens` (`fit.rs`).
    fit_output: bool,
    /// The conversation of a routed request: a model that was too slow for it is left alone for a while.
    skip_scope: Option<String>,
    confirm: ConfirmCtx,
    route: Option<Route>,
    /// Circuit breakers. Not used for a request with its own key: that key failing says
    /// nothing about the provider.
    health: Option<Arc<Health>>,
    fallback: FallbackSettings,
    /// Hosted BYOK: tell billing the request was answered, so it is recorded and the route fee charged.
    report: Option<ByokReport>,
}

/// Reports an answered hosted BYOK request to billing. It runs on its own task so the answer
/// is not held up, and a failure is logged: the person already has the answer.
#[derive(Clone)]
struct ByokReport {
    meter: Arc<dyn Meter>,
    /// The person who made the request (the member, for a team).
    account_id: String,
    /// The team wallet that pays the route fee.
    team_id: Option<String>,
}

impl ByokReport {
    fn send(&self, ctx: &Ctx, tier: Option<&str>, usage: Usage, outcome: &str, estimated: bool) {
        let outcome = if estimated {
            format!("{outcome}+estimated")
        } else {
            outcome.to_owned()
        };
        let body = json!({
            "request_id": ctx.request_id,
            "provider": ctx.provider_id,
            "model": ctx.model,
            "route_tier": tier,
            "tokens_in": usage.input,
            "tokens_out": usage.output,
            "tokens_cache_read": usage.cache_read,
            "tokens_cache_write": usage.cache_write,
            "tokens_reasoning": usage.reasoning,
            "outcome": outcome,
            "source": ctx.source.map(UsageSource::as_str),
            "api_key_id": ctx.api_key_id,
            // The agent run, kept on the usage record (billing 0.1.10, BIL-01).
            "run_id": ctx.run_id,
        });
        let key = byok_key(&ctx.request_id);
        let meter = Arc::clone(&self.meter);
        let account = self.account_id.clone();
        let team = self.team_id.clone();
        let request_id = ctx.request_id.clone();
        tokio::spawn(async move {
            let who = ByokWho {
                account_id: &account,
                team_id: team.as_deref(),
                proof: "",
            };
            if let Err(err) = meter.byok_record(&who, &body, &key).await {
                tracing::error!(%request_id, error = %err, "byok request not recorded, no route fee charged");
            }
        });
    }
}

/// The idempotency key of the report of a request. Billing takes at most 128 characters.
pub(crate) fn byok_key(request_id: &str) -> String {
    use sha2::{Digest, Sha256};
    if request_id.len() <= 100 {
        return format!("byok:{request_id}");
    }
    let digest = Sha256::digest(request_id.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("byok:{hex}")
}

pub(crate) fn caller_account(caller: &Caller) -> String {
    match caller {
        Caller::Account(who) | Caller::Key(who) => who.account_id.clone(),
        Caller::Service => String::new(),
    }
}

/// The provider id of the adapter that serves a model.
/// 400 for a request with pictures that no chosen model can read.
fn no_vision(norm: &NormalizedRequest, model: &str) -> ApiError {
    let (_, url) = norm.image_kinds();
    let why = if url {
        "does not take this kind of image (it reads inline data URLs only, or none at all)"
    } else {
        "does not read images"
    };
    ApiError::invalid_request(
        "model_no_vision",
        format!(
            "the model {model} {why}; name a model that reads images (see the vision flag of GET /v1/models){}",
            if url {
                ", or send the pictures as data URLs"
            } else {
                ""
            }
        ),
    )
}

/// A named model that refuses a forced tool choice. It is never swapped for another.
fn forced_tool_refused(model: &str) -> ApiError {
    ApiError::invalid_request(
        "unsupported_tool_choice",
        format!(
            "the model {model} does not take a forced tool_choice (required or a named function); send tool_choice auto and ask for the tool in the prompt, or name a model that takes it, such as claude-haiku-5-5, or use graphrt-auto, which picks one"
        ),
    )
}

/// `graphrt-auto` with a forced tool choice that no model of any tier takes.
fn no_forced_tool_model(has_images: bool) -> ApiError {
    let what = if has_images {
        "takes both the pictures and a forced tool_choice (required or a named function)"
    } else {
        "takes a forced tool_choice (required or a named function)"
    };
    ApiError::invalid_request(
        "unsupported_tool_choice",
        format!(
            "no model of the routing {what}; send tool_choice auto and ask for the tool in the prompt, or name a model that takes it"
        ),
    )
}

fn provider_id_of(registry: &Registry, model: &str) -> Option<String> {
    registry.resolve(model).map(|p| p.id().to_owned())
}

/// The candidates of a BYOK chain: each carries the key of its own provider.
fn byok_candidates(
    registry: &Registry,
    res: &byok::Resolution,
    steps: &[byok::Step],
) -> Vec<Candidate> {
    steps
        .iter()
        .filter_map(|step| {
            Some(Candidate {
                model: step.model.clone(),
                provider: registry.resolve(&step.model)?,
                creds: byok::credentials_for(res, step),
            })
        })
        .collect()
}

/// What billing says about the BYOK setup behind the request, when it may use it:
/// - a person (or their API key) on their own wallet, not bringing a key in the header;
/// - a team, for one of its own API keys, for a member who is operator or owner (the role is checked here first, so a viewer
///   keeps their usual refusal), or for a service holding the token bound to that team (Studio).
///   A service token that is bound to no team never uses a team's keys.
///
/// Billing without BYOK counts as no BYOK. Billing failing is an error: the request would need it anyway.
pub(crate) async fn hosted_byok(
    state: &AppState,
    caller: &Caller,
    bound: Option<&BoundTeam>,
    headers: &HeaderMap,
    own_key: bool,
) -> Result<Option<Arc<byok::Resolution>>, ApiError> {
    if own_key || !state.meter.charges() {
        return Ok(None);
    }
    // What the person showed us (collab token, API key or the team's token): billing checks it
    // names this account (or team) before it returns any key, so a stolen service token of
    // billing alone cannot read stored keys.
    let proof = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .unwrap_or_default();
    let (account_id, team_id): (String, Option<String>) = match caller {
        Caller::Service => {
            let (Some(BoundTeam(team)), Some(actor)) = (
                bound,
                header_str(headers, HEADER_ACTOR).filter(|a| valid_id(a)),
            ) else {
                return Ok(None);
            };
            // The guard already made sure x-graphrt-team names this team.
            (actor.to_owned(), Some(team.clone()))
        }
        Caller::Account(who) => match crate::wallet::account_team(who, headers)? {
            Some(team) => {
                // Not a member, or a viewer: the same refusal as for any model call.
                account_principal(headers, who, true)?;
                (who.account_id.clone(), Some(team.to_owned()))
            }
            None => (who.account_id.clone(), None),
        },
        Caller::Key(who) => match who.team_scope.as_deref() {
            // A key of a team uses the team's setup; the key itself is the proof billing checks.
            // Naming another team with it is refused here, as for any model call.
            Some(team) => {
                account_principal(headers, who, true)?;
                (who.account_id.clone(), Some(team.to_owned()))
            }
            None => {
                if header_str(headers, HEADER_TEAM).is_some() {
                    return Ok(None);
                }
                (who.account_id.clone(), None)
            }
        },
    };
    // Naming somebody else's wallet is refused later, by the owner check. Nothing is asked of
    // billing for such a request.
    if team_id.is_none() && header_str(headers, HEADER_USER).is_some_and(|u| u != account_id) {
        return Ok(None);
    }
    let who = ByokWho {
        account_id: &account_id,
        team_id: team_id.as_deref(),
        proof,
    };
    match state.byok_cache.resolve(state.meter.as_ref(), &who).await {
        Ok(res) if res.mode == ByokMode::Byok => Ok(Some(res)),
        // A billing that has no BYOK (not configured, or an older version without the call, 404)
        // means every account is in credit mode, so a deploy of the router before billing is safe.
        Ok(_)
        | Err(crate::meter::ConsoleError::NotConfigured | crate::meter::ConsoleError::NotFound) => {
            Ok(None)
        }
        Err(err) => Err(crate::console::console_error(&err)),
    }
}

/// The usage to charge for a finished answer, and whether it is the router's own count.
fn answer_usage(resp: &NormalizedResponse, norm: &NormalizedRequest) -> (Usage, bool) {
    if resp.usage.is_empty() {
        (
            Usage {
                input: estimate::input_tokens(norm),
                output: estimate::text_tokens(
                    chars(&resp.text).saturating_add(call_chars(&resp.tool_calls)),
                ),
                ..Usage::default()
            },
            true,
        )
    } else {
        (resp.usage, false)
    }
}

/// Characters of the tool calls of an answer, for the router's own token count.
fn call_chars(calls: &[crate::provider::ToolCall]) -> u64 {
    calls
        .iter()
        .map(|c| chars(&c.name).saturating_add(chars(&c.arguments)))
        .fold(0, u64::saturating_add)
}

/// A reservation made for one call, with what it takes to settle it.
async fn reserve(
    meter: &Arc<dyn Meter>,
    ctx: &Ctx,
    principal: Option<&Principal>,
    run_id: Option<&str>,
    request_id: String,
    provider: &'static str,
    norm: &NormalizedRequest,
) -> Result<Reservation, MeterError> {
    reserve_attempt(meter, ctx, principal, run_id, request_id, provider, norm, 0).await
}

/// [`reserve`] for the `attempt`th hold of the request (0 is the first, see `fit.rs`).
#[allow(clippy::too_many_arguments)]
async fn reserve_attempt(
    meter: &Arc<dyn Meter>,
    ctx: &Ctx,
    principal: Option<&Principal>,
    run_id: Option<&str>,
    request_id: String,
    provider: &'static str,
    norm: &NormalizedRequest,
    attempt: u8,
) -> Result<Reservation, MeterError> {
    meter
        .reserve(&ReserveRequest {
            principal: principal.cloned().unwrap_or_else(|| Principal {
                kind: OwnerKind::User,
                owner_ref: "anonymous".into(),
                actor: "anonymous".into(),
            }),
            request_id,
            run_id: run_id.map(str::to_owned),
            provider: provider.to_owned(),
            model: norm.model.clone(),
            input_tokens: estimate::hold_input_tokens(norm),
            max_output_tokens: norm.max_tokens,
            attempt,
            source: ctx.source,
            api_key_id: ctx.api_key_id.clone(),
        })
        .await
        .inspect_err(|e| {
            tracing::debug!(request_id = %ctx.request_id, error = %e, "reserve refused");
        })
}

/// What a refused hold says about what would fit: the size it asked and what fits.
fn refusal_room(err: &MeterError) -> Option<(i64, i64, &'static str)> {
    match err {
        MeterError::InsufficientCredit {
            requested_micro,
            available_micro,
            ..
        } => Some((*requested_micro, *available_micro, "balance")),
        MeterError::TrialLimit {
            requested_micro,
            limit_micro,
        } => Some((*requested_micro, *limit_micro, "trial_limit")),
        // What is left of the key's limit right now. Used up leaves 0, which nothing fits.
        MeterError::KeyLimit(r) => Some((r.requested_micro, r.available_micro, "key_limit")),
        _ => None,
    }
}

/// [`reserve`], and when `fit` is set and billing refuses the hold for lack of room, the same
/// request held again with a lower `max_tokens` that fits (`fit.rs`), up to a few times. The
/// request is lowered in place, so the model is called with the limit that was held. A refusal
/// that no limit above `min_tokens` can fix is the original refusal of the last try.
#[allow(clippy::too_many_arguments)]
async fn reserve_fitting(
    meter: &Arc<dyn Meter>,
    ctx: &Ctx,
    principal: Option<&Principal>,
    run_id: Option<&str>,
    request_id: &str,
    provider: &'static str,
    norm: &mut NormalizedRequest,
    fit: bool,
    min_tokens: u64,
) -> Result<(Reservation, Option<OutputFit>), MeterError> {
    let asked = norm.max_tokens;
    let mut err = match reserve(
        meter,
        ctx,
        principal,
        run_id,
        request_id.to_owned(),
        provider,
        norm,
    )
    .await
    {
        Ok(r) => return Ok((r, None)),
        Err(e) if fit => e,
        Err(e) => return Err(e),
    };
    let mut probes = Vec::new();
    for attempt in 1..=fit::MAX_RETRIES {
        let Some((requested, room, limited_by)) = refusal_room(&err) else {
            break;
        };
        probes.push(Probe {
            max_tokens: norm.max_tokens,
            requested_micro: requested,
        });
        let Some(next) = fit::next_limit(&probes, room, min_tokens) else {
            break;
        };
        norm.max_tokens = next;
        let attempt = u8::try_from(attempt).unwrap_or(u8::MAX);
        match reserve_attempt(
            meter,
            ctx,
            principal,
            run_id,
            request_id.to_owned(),
            provider,
            norm,
            attempt,
        )
        .await
        {
            Ok(r) => {
                tracing::info!(
                    target: "graphrt_router::hold",
                    request_id = %request_id,
                    asked,
                    granted = next,
                    limited_by,
                    held_micro = r.held_micro,
                    "max_tokens lowered to fit the wallet"
                );
                return Ok((
                    r,
                    Some(OutputFit {
                        asked,
                        granted: next,
                        limited_by,
                    }),
                ));
            }
            Err(e) => err = e,
        }
    }
    norm.max_tokens = asked;
    Err(err)
}

/// An answer redone one tier up, already charged.
struct Redone {
    resp: NormalizedResponse,
    usage: Usage,
    estimated: bool,
    settlement: Option<Settlement>,
    served: Served,
}

/// Run the one escalation. It has a hold of its own, at the price of the higher tier, so the
/// cheap attempt that already ran is settled for what it used and the new one cannot go past
/// what the wallet allows. Anything that goes wrong here (no credit, a request that would need
/// confirming, the providers failing) leaves the first answer to be delivered as it is.
#[allow(clippy::too_many_arguments)]
async fn escalate(
    meter: &Arc<dyn Meter>,
    limits: &Limits,
    ctx: &Ctx,
    job: &Job,
    creds: &Credentials,
    norm: &NormalizedRequest,
    target: &Target,
    chain: &[Candidate],
) -> Option<Redone> {
    let first = chain.first()?;
    let mut norm2 = norm.clone();
    norm2.model.clone_from(&target.model);
    let rid = format!("{}:esc", ctx.request_id);
    let mut settler = if ctx.byok {
        None
    } else {
        let reservation = reserve(
            meter,
            ctx,
            job.principal.as_ref(),
            job.run_id.as_deref(),
            rid.clone(),
            first.provider.id(),
            &norm2,
        )
        .await
        .ok()?;
        let s = Settler {
            meter: Arc::clone(meter),
            reservation,
            provider: first.provider.id().to_owned(),
            model: target.model.clone(),
            request_id: rid.clone(),
            owner: job.principal.as_ref().map(|p| p.owner_ref.clone()),
            actor: job.principal.as_ref().map(|p| p.actor.clone()),
            route_tier: Some(target.tier.as_str()),
            served_by: None,
            platform_key_id: None,
            run_cover: None,
            retry_delays: limits.commit_retry_delays.clone(),
        };
        let mut s = s;
        match needs_confirmation(&s.reservation, limits, job, None) {
            Ok(cover) => s.run_cover = cover.map(|c| (Arc::clone(&job.confirm.confirmer), c)),
            Err(_) => {
                s.release().await;
                return None;
            }
        }
        Some(s)
    };
    match fallback::chat_in(
        chain,
        &norm2,
        creds,
        job.health.as_deref(),
        job.skip_scope.as_deref(),
        Some(rid.as_str()),
        &job.fallback,
    )
    .await
    {
        Ok((resp, served)) => {
            let (usage, estimated) = answer_usage(&resp, &norm2);
            let settlement = match &mut settler {
                Some(s) => {
                    s.note_served(&served);
                    s.commit(usage, "ok", estimated).await
                }
                None => None,
            };
            Some(Redone {
                resp,
                usage,
                estimated,
                settlement,
                served,
            })
        }
        Err(_) => {
            if let Some(s) = &settler {
                s.release().await;
            }
            None
        }
    }
}

async fn execute(
    meter: Arc<dyn Meter>,
    limits: Arc<Limits>,
    chain: Vec<Candidate>,
    mut norm: NormalizedRequest,
    creds: Credentials,
    mut ctx: Ctx,
    job: Job,
) -> Result<Response, ApiError> {
    let byok = ctx.byok;
    let hosted_byok_request = job.report.is_some();
    let stream = ctx.stream;
    // The request is priced as its first model, whoever ends up serving it.
    let Some(primary) = chain.first() else {
        return Err(ctx.fail(ApiError::internal()));
    };
    let mut settler = if byok {
        None
    } else {
        let (reservation, fit) = reserve_fitting(
            &meter,
            &ctx,
            job.principal.as_ref(),
            job.run_id.as_deref(),
            &ctx.request_id,
            primary.provider.id(),
            &mut norm,
            job.fit_output,
            limits.min_fit_output_tokens,
        )
        .await
        .map_err(|e| ctx.fail(meter_error(&e, limits.console_url.as_deref())))?;
        ctx.fit = fit;
        let settler = Settler {
            meter: Arc::clone(&meter),
            reservation,
            provider: primary.provider.id().to_owned(),
            model: primary.model.clone(),
            request_id: ctx.request_id.clone(),
            owner: job.principal.as_ref().map(|p| p.owner_ref.clone()),
            actor: job.principal.as_ref().map(|p| p.actor.clone()),
            route_tier: ctx.route.as_ref().map(|r| r.tier),
            served_by: None,
            platform_key_id: None,
            run_cover: None,
            retry_delays: limits.commit_retry_delays.clone(),
        };
        let mut settler = settler;
        match needs_confirmation(&settler.reservation, &limits, &job, ctx.fit.as_ref()) {
            Ok(cover) => {
                settler.run_cover = cover.map(|c| (Arc::clone(&job.confirm.confirmer), c));
            }
            Err(err) => {
                settler.release().await;
                return Err(ctx.fail(err));
            }
        }
        Some(settler)
    };

    let balance_start = settler
        .as_ref()
        .and_then(|s| s.reservation.balance_before_micro());
    let run_left = job.confirm.run_left();
    let fit_note = ctx.fit.clone();

    let rid = ctx.request_id.clone();
    let mut served_tier = ctx.route.as_ref().map(|r| r.tier);
    let mut escalated = false;
    let mut served_facts: Option<ServedFacts> = None;
    let health = job.health.as_deref();
    let mut response = if stream {
        match fallback::chat_stream_in(
            &chain,
            &norm,
            &creds,
            health,
            job.skip_scope.as_deref(),
            Some(rid.as_str()),
            &job.fallback,
        )
        .await
        {
            Ok((events, served)) => {
                note_served(&mut ctx, &served, &primary.model);
                if let Some(s) = &mut settler {
                    s.note_served(&served);
                }
                served_facts.clone_from(&ctx.served);
                stream_response(
                    events,
                    norm,
                    settler,
                    ctx,
                    &limits,
                    served.breaker,
                    job.report,
                )
            }
            Err(err) => {
                if let Some(s) = &settler {
                    s.release().await;
                }
                return Err(ctx.fail(provider_error(&err, byok)));
            }
        }
    } else {
        match fallback::chat_in(
            &chain,
            &norm,
            &creds,
            health,
            job.skip_scope.as_deref(),
            Some(rid.as_str()),
            &job.fallback,
        )
        .await
        {
            Ok((first, served)) => {
                let (usage, estimated) = answer_usage(&first, &norm);
                let settlement = match &mut settler {
                    Some(s) => {
                        s.note_served(&served);
                        s.commit(usage, "ok", estimated).await
                    }
                    None => None,
                };
                note_served(&mut ctx, &served, &primary.model);
                let (mut resp, mut usage, mut estimated, mut settlement) =
                    (first, usage, estimated, settlement);

                // One step up, once, when a cheap answer fails the simple check.
                if let Some(route) = &job.route
                    && let Some((target, esc_chain)) = &route.escalation
                    // Never the model that just answered (after a fallback too): the tier above
                    // can start with the same model once a forced tool leaves Claude out, and the
                    // same call would only be paid twice.
                    && target.model != served.model
                    && let Some(failure) = simple_check(&resp, route.wants_json)
                    && let Some(redone) = escalate(
                        &meter,
                        &limits,
                        &ctx,
                        &job,
                        &creds,
                        &norm,
                        target,
                        // Nor any backup of the tier above that is that model: the two tiers
                        // can share their backups in the same order.
                        &esc_chain
                            .iter()
                            .filter(|c| c.model != served.model)
                            .cloned()
                            .collect::<Vec<_>>(),
                    )
                    .await
                {
                    resp = redone.resp;
                    usage = redone.usage;
                    estimated = redone.estimated;
                    settlement = redone.settlement;
                    escalated = true;
                    served_tier = Some(target.tier.as_str());
                    note_served(&mut ctx, &redone.served, &target.model);
                    if let Some(f) = ctx.served.as_mut() {
                        f.escalated = true;
                    }
                    if let Some(info) = ctx.route.as_mut() {
                        info.escalation = Some(failure.code());
                    }
                }

                // Billing says which model the charge was priced as (after a fallback, the
                // cheaper of the tier's model and the one that answered).
                if let Some(p) = settlement.as_ref().and_then(|s| s.priced.as_ref())
                    && let Some(f) = ctx.served.as_mut()
                {
                    f.priced_model.clone_from(&p.model);
                }
                served_facts.clone_from(&ctx.served);
                ctx.log("ok", None, usage, estimated, StatusCode::OK.as_u16());
                if let Some(report) = &job.report {
                    report.send(&ctx, served_tier, usage, "ok", estimated);
                }
                let body = ChatCompletion {
                    id: format!("chatcmpl-{}", Uuid::new_v4().simple()),
                    object: "chat.completion",
                    created: now_secs(),
                    model: resp.model,
                    choices: vec![Choice {
                        index: 0,
                        message: AssistantMessage {
                            role: "assistant",
                            // `null` when the answer is only tool calls, as OpenAI does.
                            content: if resp.text.is_empty() && !resp.tool_calls.is_empty() {
                                None
                            } else {
                                Some(resp.text)
                            },
                            tool_calls: resp
                                .tool_calls
                                .into_iter()
                                .map(|c| ToolCallOut {
                                    id: c.id,
                                    kind: "function",
                                    function: FunctionOut {
                                        name: c.name,
                                        arguments: c.arguments,
                                    },
                                })
                                .collect(),
                        },
                        finish_reason: resp.finish.as_openai(),
                    }],
                    usage: UsageBody::from(&usage),
                    x_graphrt: ctx.served.as_ref().map(ServedFacts::json),
                };
                let mut res = Json(body).into_response();
                if let Some(available) = settlement.and_then(|s| s.available_micro) {
                    set_header(&mut res, HEADER_BALANCE, &available.to_string());
                }
                res
            }
            Err(err) => {
                if let Some(s) = &settler {
                    s.release().await;
                }
                return Err(ctx.fail(provider_error(&err, byok)));
            }
        }
    };
    if stream && let Some(b) = balance_start {
        set_header(&mut response, HEADER_BALANCE, &b.to_string());
    }
    if let Some(tier) = served_tier {
        set_header(&mut response, HEADER_TIER, tier);
    }
    if let Some(facts) = &served_facts {
        facts.set_headers(&mut response);
    }
    if escalated {
        set_header(&mut response, HEADER_ESCALATED, "true");
    }
    if let Some(left) = run_left {
        set_header(&mut response, HEADER_RUN_CONFIRMED, &left.to_string());
    }
    if let Some(fit) = &fit_note {
        set_header(&mut response, HEADER_MAX_TOKENS, &fit.granted.to_string());
        set_header(
            &mut response,
            HEADER_MAX_TOKENS_ASKED,
            &fit.asked.to_string(),
        );
        set_header(&mut response, HEADER_MAX_TOKENS_LIMITED_BY, fit.limited_by);
    }
    if hosted_byok_request {
        set_header(&mut response, "x-graphrt-byok", "true");
    }
    set_header(&mut response, "x-request-id", &rid);
    Ok(response)
}

fn chars(text: &str) -> u64 {
    u64::try_from(text.chars().count()).unwrap_or(u64::MAX)
}

/// A request that could use a large part of the balance waits for a confirmation. The
/// confirmation is a token from the 402 of the same request, made for this actor (see
/// `confirm.rs`); a bare `true` still works unless tokens are required.
///
/// A client that names its run (`x-graphrt-run-id`) confirms once: a call confirmed with a token
/// opens an allowance for the run, and the later calls of that run (same wallet, same actor)
/// that fit in it are not asked. `Ok(Some(cover))` is a call counted against the allowance; the
/// settler gives it back when the call settles.
fn needs_confirmation(
    r: &Reservation,
    limits: &Limits,
    job: &Job,
    fit: Option<&OutputFit>,
) -> Result<Option<RunCover>, ApiError> {
    if limits.confirm_threshold_pct >= 100 || r.hold_id.is_none() {
        return Ok(None);
    }
    let Some(balance) = r.balance_before_micro() else {
        return Ok(None);
    };
    // held / balance > pct / 100, without floats.
    let over = i128::from(r.held_micro) * 100
        > i128::from(balance) * i128::from(limits.confirm_threshold_pct);
    if !over {
        return Ok(None);
    }
    let c = &job.confirm;
    if c.accepted.load(std::sync::atomic::Ordering::SeqCst) {
        return Ok(None);
    }
    let who = job.principal.clone().unwrap_or_else(|| Principal {
        kind: OwnerKind::User,
        owner_ref: "anonymous".into(),
        actor: "anonymous".into(),
    });
    // Only a caller that is someone (a wallet and an actor) and named its run has an allowance.
    let run = job
        .principal
        .as_ref()
        .zip(job.run_id.as_deref())
        .map(|(p, run_id)| RunKey::new(p, run_id));
    let mut run_refusal = None;
    if let Some(key) = run {
        match c.confirmer.cover_run(key, r.held_micro) {
            Ok(cover) => {
                c.note_run(cover.expires_in_secs);
                return Ok(Some(cover));
            }
            Err(why) => run_refusal = why,
        }
    }
    let mut rejected = None;
    if let Some(presented) = &c.header {
        match c.confirmer.check(presented, &who, &c.fingerprint) {
            Ok(()) => {
                c.accepted.store(true, std::sync::atomic::Ordering::SeqCst);
                // Only a real token opens the allowance: the bare word confirms anything for
                // anyone and says nothing about who confirmed.
                let cover = (presented != "true")
                    .then_some(run)
                    .flatten()
                    .and_then(|key| c.confirmer.open_run(key, balance, r.held_micro));
                if let Some(cover) = &cover {
                    c.note_run(cover.expires_in_secs);
                }
                return Ok(cover);
            }
            Err(why) => rejected = Some(why),
        }
    }
    let token = c.confirmer.issue(&who, &c.fingerprint);
    // The token is also the end of the message: a client that only keeps `error.message`
    // (the graphrt-llm client) still gets it. Format in docs/errors.md.
    let amounts = crate::confirm::Amounts::new(r.held_micro, balance);
    let prose = amounts.prose();
    let message = match &token {
        Some(t) => crate::confirm::message_with_token(&prose, t),
        None => prose,
    };
    let mut err = ApiError::new(
        StatusCode::PAYMENT_REQUIRED,
        "billing_error",
        "confirm_required",
        message,
    )
    .with_extra("estimate_micro", json!(r.held_micro))
    .with_extra("balance_micro", json!(balance))
    .with_extra("threshold_pct", json!(limits.confirm_threshold_pct))
    // Whole credits and rupiah for a person (1 credit = Rp 1). Optional for old clients.
    .with_extra("estimate_credits_max", json!(amounts.estimate_credits_max))
    .with_extra("estimate_idr_max", json!(amounts.estimate_credits_max))
    .with_extra("balance_credits", json!(amounts.balance_credits))
    .with_extra("balance_idr", json!(amounts.balance_credits));
    if let Some(token) = token {
        err = err.with_extra("confirm_token", json!(token)).with_extra(
            "confirm_expires_in_secs",
            json!(c.confirmer.ttl().as_secs()),
        );
    }
    if let Some(why) = rejected {
        err = err.with_extra("confirm_rejected", json!(why.code()));
    }
    // The request would run with a lower limit than the client asked: say so before it is confirmed.
    if let Some(fit) = fit {
        err = err
            .with_extra("max_tokens_granted", json!(fit.granted))
            .with_extra("max_tokens_asked", json!(fit.asked));
    }
    // Tell a client that named its run that this confirmation will cover the rest of the run, and
    // why an earlier one no longer does.
    if run.is_some() && c.confirmer.runs_on() {
        err = err.with_extra("run_confirm", json!(true));
    }
    if let Some(why) = run_refusal {
        err = err.with_extra("run_confirm_ended", json!(why.code()));
    }
    Err(err)
}

fn sse_data(value: &impl serde::Serialize) -> Bytes {
    let json = serde_json::to_string(value).unwrap_or_else(|_| "{}".to_owned());
    Bytes::from(format!("data: {json}\n\n"))
}

fn chunk(
    id: &str,
    model: &str,
    created: u64,
    delta: ChunkDelta,
    finish: Option<&'static str>,
) -> ChatChunk {
    ChatChunk {
        id: id.to_owned(),
        object: "chat.completion.chunk",
        created,
        model: model.to_owned(),
        choices: vec![ChunkChoice {
            index: 0,
            delta,
            finish_reason: finish,
        }],
        usage: None,
        x_graphrt: None,
    }
}

/// More calls than this in one answer are not tracked for the `{}` fix up. No model makes that many.
const MAX_STREAMED_CALLS: usize = 256;

/// How a stream ended, for settling.
enum End {
    Finished,
    Failed(ProviderError),
    TimedOut,
    ClientGone,
    Truncated,
}

fn stream_response(
    mut events: EventStream,
    norm: NormalizedRequest,
    settler: Option<Settler>,
    ctx: Ctx,
    limits: &Limits,
    breaker: Option<Arc<CircuitBreaker>>,
    report: Option<ByokReport>,
) -> Response {
    let (tx, mut rx) = mpsc::channel::<Result<Bytes, Infallible>>(32);
    let max_stream = Duration::from_secs(limits.max_stream_secs);
    let keepalive = Duration::from_secs(limits.keepalive_secs.max(1));
    tokio::spawn(async move {
        let id = format!("chatcmpl-{}", Uuid::new_v4().simple());
        let created = now_secs();
        let mut usage = Usage::default();
        let mut delivered_chars: u64 = 0;
        let mut finish: Option<FinishReason> = None;
        // Per tool call: did any argument text arrive? A call without any gets `{}` at the end,
        // because a client parses the arguments as JSON.
        let mut arguments_seen: Vec<bool> = Vec::new();

        let first = chunk(
            &id,
            &ctx.model,
            created,
            ChunkDelta {
                role: Some("assistant"),
                content: None,
                tool_calls: None,
            },
            None,
        );
        let end = if tx.send(Ok(sse_data(&first))).await.is_err() {
            End::ClientGone
        } else {
            let deadline = tokio::time::sleep(max_stream);
            tokio::pin!(deadline);
            let mut ticker = tokio::time::interval(keepalive);
            ticker.tick().await;
            loop {
                tokio::select! {
                    () = &mut deadline => break End::TimedOut,
                    () = tx.closed() => break End::ClientGone,
                    _ = ticker.tick() => {
                        if tx.send(Ok(Bytes::from_static(b": keepalive\n\n"))).await.is_err() {
                            break End::ClientGone;
                        }
                    }
                    item = events.next() => match item {
                        None => break if finish.is_some() { End::Finished } else { End::Truncated },
                        Some(Ok(StreamEvent::Delta(text))) => {
                            delivered_chars = delivered_chars.saturating_add(chars(&text));
                            let c = chunk(&id, &ctx.model, created, ChunkDelta { role: None, content: Some(text), tool_calls: None }, None);
                            if tx.send(Ok(sse_data(&c))).await.is_err() {
                                break End::ClientGone;
                            }
                        }
                        Some(Ok(StreamEvent::ToolCall(piece))) => {
                            delivered_chars = delivered_chars
                                .saturating_add(chars(&piece.arguments))
                                .saturating_add(piece.name.as_deref().map_or(0, chars));
                            let idx = usize::try_from(piece.index).unwrap_or(usize::MAX);
                            if idx < MAX_STREAMED_CALLS {
                                if arguments_seen.len() <= idx {
                                    arguments_seen.resize(idx + 1, false);
                                }
                                arguments_seen[idx] |= !piece.arguments.is_empty();
                            }
                            let delta = ChunkDelta {
                                role: None,
                                content: None,
                                tool_calls: Some(vec![ToolCallChunk {
                                    index: piece.index,
                                    kind: piece.id.is_some().then_some("function"),
                                    id: piece.id,
                                    function: FunctionChunk { name: piece.name, arguments: piece.arguments },
                                }]),
                            };
                            let c = chunk(&id, &ctx.model, created, delta, None);
                            if tx.send(Ok(sse_data(&c))).await.is_err() {
                                break End::ClientGone;
                            }
                        }
                        Some(Ok(StreamEvent::Usage(u))) => usage = usage.merged(u),
                        Some(Ok(StreamEvent::Finish(r))) => finish = Some(r),
                        // Reasoning has no text for the client; the keepalive covers the wait.
                        Some(Ok(StreamEvent::Thinking)) => {}
                        Some(Err(e)) => break End::Failed(e),
                    },
                }
            }
        };
        // Dropping the provider stream cancels the upstream call at once.
        drop(events);
        // A stream that breaks after its first token is not handed to another provider, but
        // the provider still failed.
        if let (End::Failed(e), Some(b)) = (&end, &breaker)
            && is_provider_failure(e)
        {
            b.note_failure();
        }

        let nothing_produced = delivered_chars == 0 && usage.is_empty();
        let (outcome, error_code, send_error): (
            &'static str,
            Option<&'static str>,
            Option<ApiError>,
        ) = match &end {
            End::Finished => ("ok", None, None),
            End::ClientGone => ("client_disconnected", None, None),
            End::TimedOut => (
                "partial",
                Some("stream_timeout"),
                Some(ApiError::new(
                    StatusCode::GATEWAY_TIMEOUT,
                    "server_error",
                    "stream_timeout",
                    "the stream ran too long",
                )),
            ),
            End::Truncated => (
                "partial",
                Some("stream_truncated"),
                Some(ApiError::new(
                    StatusCode::BAD_GATEWAY,
                    "server_error",
                    "stream_truncated",
                    "the provider ended the stream early",
                )),
            ),
            End::Failed(e) => {
                let api = provider_error(e, ctx.byok);
                ("partial", Some(api.code()), Some(api))
            }
        };

        // What to charge. Provider numbers win; where the stream broke before the provider
        // finished its report, the router's own count of what it delivered is the floor.
        let complete = matches!(end, End::Finished);
        let mut charge = usage;
        let mut estimated = false;
        if !complete {
            let own_output = estimate::text_tokens(delivered_chars);
            if charge.output < own_output {
                charge.output = own_output;
                estimated = true;
            }
            if charge.input == 0 {
                charge.input = estimate::input_tokens(&norm);
                estimated = true;
            }
        } else if charge.is_empty() {
            charge.input = estimate::input_tokens(&norm);
            charge.output = estimate::text_tokens(delivered_chars);
            estimated = true;
        }

        // `stream_response` only starts once a provider has answered with its first event, so
        // the provider has the input and bills it even if the client hangs up before a token.
        // That input is charged (estimated when the provider reported none). The hold is only
        // given back when the provider itself failed with nothing delivered.
        let release_hold = nothing_produced && !complete && !matches!(end, End::ClientGone);
        let mut settlement = None;
        if let Some(s) = &settler {
            if release_hold {
                s.release().await;
            } else {
                settlement = s.commit(charge, outcome, estimated).await;
            }
        }
        let logged_outcome = if release_hold { "error" } else { outcome };
        // The stream had started, so the caller got 200 whatever happened after.
        ctx.log(
            logged_outcome,
            error_code,
            charge,
            estimated,
            StatusCode::OK.as_u16(),
        );
        if let Some(report) = &report
            && !release_hold
        {
            report.send(
                &ctx,
                ctx.route.as_ref().map(|r| r.tier),
                charge,
                outcome,
                estimated,
            );
        }

        match (&end, send_error) {
            (_, Some(err)) => {
                let _ = tx.send(Ok(error_event(&err))).await;
                let _ = tx.send(Ok(Bytes::from_static(b"data: [DONE]\n\n"))).await;
            }
            (End::Finished, None) => {
                for (i, seen) in arguments_seen.iter().enumerate() {
                    if !seen {
                        let delta = ChunkDelta {
                            role: None,
                            content: None,
                            tool_calls: Some(vec![ToolCallChunk {
                                index: u32::try_from(i).unwrap_or(u32::MAX),
                                id: None,
                                kind: None,
                                function: FunctionChunk {
                                    name: None,
                                    arguments: "{}".into(),
                                },
                            }]),
                        };
                        let _ = tx
                            .send(Ok(sse_data(&chunk(&id, &ctx.model, created, delta, None))))
                            .await;
                    }
                }
                // A server that streamed calls but says "stop" still ended on tool calls.
                let finish = match finish {
                    Some(FinishReason::Stop) | None if !arguments_seen.is_empty() => {
                        Some(FinishReason::ToolCalls)
                    }
                    other => other,
                };
                let reason = finish.map(FinishReason::as_openai);
                let last = chunk(
                    &id,
                    &ctx.model,
                    created,
                    ChunkDelta::default(),
                    reason.or(Some("stop")),
                );
                let _ = tx.send(Ok(sse_data(&last))).await;
                if ctx.include_usage {
                    let mut u = ChatChunk {
                        id: id.clone(),
                        object: "chat.completion.chunk",
                        created,
                        model: ctx.model.clone(),
                        choices: Vec::new(),
                        usage: Some(UsageBody::from(&charge)),
                        x_graphrt: None,
                    };
                    let mut served = ctx.served.clone();
                    if let Some(p) = settlement.as_ref().and_then(|s| s.priced.as_ref())
                        && let Some(f) = served.as_mut()
                    {
                        f.priced_model.clone_from(&p.model);
                    }
                    let mut extra = served.as_ref().map_or_else(|| json!({}), ServedFacts::json);
                    if let Some(avail) = settlement.and_then(|s| s.available_micro)
                        && let Some(obj) = extra.as_object_mut()
                    {
                        obj.insert("balance_micro".into(), json!(avail));
                        obj.insert("request_id".into(), json!(ctx.request_id));
                    }
                    if extra.as_object().is_some_and(|o| !o.is_empty()) {
                        u.x_graphrt = Some(extra);
                    }
                    let _ = tx.send(Ok(sse_data(&u))).await;
                }
                let _ = tx.send(Ok(Bytes::from_static(b"data: [DONE]\n\n"))).await;
            }
            (_, None) => {}
        }
    });

    let body = Body::from_stream(futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx)));
    let mut res = Response::new(body);
    *res.status_mut() = StatusCode::OK;
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    h.insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    res
}

fn error_event(err: &ApiError) -> Bytes {
    sse_data(&err.body())
}
