//! `POST /v1/messages`: the Anthropic Messages API, for Claude Code (`docs/claude-code.md`).
//!
//! Claude Code expects a gateway to pass its requests on as they are: the body, `anthropic-beta`
//! and `anthropic-version` unchanged, the event stream as Anthropic sends it, and the error
//! bodies of Anthropic untouched (it reads their wording to recover). So this endpoint does not
//! go through the chat completions flow. It reads only what it needs from the body (the model,
//! `max_tokens`, `stream`, the fields billing cannot price) and forwards the rest. The one change
//! on every path: `temperature`, `top_p` and `top_k` are left out where the model refuses them
//! (Claude 4.7 and later, see `provider/claude.rs`).
//!
//! Who pays, in this order, and never silently another way:
//!
//! 1. `x-graphrt-provider-key`: the caller's own Anthropic key for this call. Nothing is charged.
//! 2. Hosted BYOK: the wallet is in `byok` mode and has an Anthropic key stored in the console.
//!    The key is used, the route fee is charged as for any BYOK request. A wallet in `byok` mode
//!    without an Anthropic key is refused (`byok_key_missing`), it is never charged credit.
//! 3. Credit, only for the wallets in `ROUTER_MESSAGES_CREDIT_ALLOW` (empty by default: internal
//!    tests only, until Anthropic answers about reselling). Everybody else is refused with
//!    `messages_credit_not_enabled`, which says how to use their own key. On this path the fields
//!    billing cannot charge yet are refused (fast mode, `inference_geo`, server tools priced per
//!    use), a 1 hour cache is asked as the 5 minute one, `max_tokens` is capped, `confirm_required`
//!    is not asked (Claude Code cannot answer it) and a hold that does not fit is lowered.
//!
//! The router's own keys are picked per Claude Code session (`x-claude-code-session-id`), so a
//! session keeps one Anthropic workspace: prompt caches are kept per workspace.
//!
//! The caller's token never goes upstream: the request to Anthropic is built new, with the key
//! chosen above in `x-api-key`. Nothing of the prompt or the answer is logged.

use std::convert::Infallible;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Extension, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::app::{self, AppState, BoundTeam, Settler, header_str, valid_id};
use crate::auth::Caller;
use crate::config::{Config, CreditWallet};
use crate::error::ApiError;
use crate::estimate;
use crate::fit::{self, OutputFit, Probe};
use crate::log::{PaidWith, RequestLog};
use crate::meter::{
    ByokWho, Meter, MeterError, OwnerKind, Principal, Reservation, ReserveRequest, UsageSource,
};
use crate::platform_keys::KeyPick;
use crate::provider::claude;
use crate::provider::sse::SseDecoder;
use crate::provider::{ProviderError, Usage};

/// The provider id in holds, commits and the log.
const PROVIDER: &str = "anthropic";
/// Sent when the client sends none.
const DEFAULT_VERSION: &str = crate::provider::claude::API_VERSION;
/// The Claude Code session, as it names itself on every request.
const HEADER_SESSION: &str = "x-claude-code-session-id";
/// An answer that is not streamed has this long to arrive.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(600);
/// The largest answer body read whole (an answer that is not streamed, or an error).
const MAX_ANSWER_BYTES: usize = 32 * 1024 * 1024;
/// Platform keys tried for one request before giving up.
const MAX_KEY_TRIES: usize = 4;
/// Tokens a picture can cost at most on the Claude models (the largest pictures of the newest).
const IMAGE_TOKENS: u64 = 4_800;

/// Where Anthropic is, the router's own key for it, and who may pay with credit.
pub struct Upstream {
    http: reqwest::Client,
    base_url: String,
    env_key: Option<String>,
    env_workspace: Option<String>,
    credit_allow: Vec<CreditWallet>,
}

impl Upstream {
    #[must_use]
    pub fn from_config(config: &Config) -> Self {
        // Building a client only fails without a TLS backend, which the build always has; the
        // default client is the same thing without the connect timeout.
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .build()
            .unwrap_or_default();
        Self {
            http,
            base_url: config.anthropic_base_url.trim_end_matches('/').to_owned(),
            env_key: config.anthropic_api_key.clone(),
            env_workspace: config.anthropic_workspace_id.clone(),
            credit_allow: config.messages_credit_allow.clone(),
        }
    }

    fn credit_allowed(&self, p: &Principal) -> bool {
        self.credit_allow.iter().any(|w| match (w, p.kind) {
            (CreditWallet::Account(id), OwnerKind::User) => *id == p.owner_ref,
            (CreditWallet::Team(id), OwnerKind::Team) => *id == p.owner_ref,
            _ => false,
        })
    }
}

/// The routes, with the router's token check in front and every error in Anthropic's shape.
pub fn routes(state: AppState) -> Router<AppState> {
    Router::new()
        .route("/messages", post(messages))
        .route("/messages/count_tokens", post(count_tokens))
        .route_layer(middleware::from_fn_with_state(state.clone(), app::guard))
        // Before the token check: an Anthropic credential is refused here and never sent on.
        .route_layer(middleware::from_fn_with_state(state, foreign_credentials))
        .layer(middleware::from_fn(anthropic_errors))
}

/// Token counting is not served yet. Claude Code then counts from characters by itself.
async fn count_tokens() -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "not_found_error",
        "count_tokens_not_available",
        "token counting is not available on this router",
    )
}

/// Claude Code sends whatever credential it has. One of Anthropic's (an API key or a claude.ai
/// login, both `sk-ant-...`) must not be passed to anybody: refused at once, with what to do.
/// Counted with the other refusals at the door (`refusals.rs`).
async fn foreign_credentials(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let bearer = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim);
    let api_key = req
        .headers()
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim);
    if bearer.is_some_and(|t| t.starts_with("sk-ant-"))
        || api_key.is_some_and(|t| t.starts_with("sk-ant-"))
    {
        state.note_refusal("anthropic_credential_refused");
        return ApiError::new(
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "anthropic_credential_refused",
            "this is an Anthropic or claude.ai credential, which the router does not take; set ANTHROPIC_AUTH_TOKEN to a Graphrt key (grt_...) and store your Anthropic key in the console (BYOK)",
        )
        .into_response();
    }
    if bearer.is_none() && api_key.is_some() {
        state.note_refusal("invalid_token");
        return ApiError::new(
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "invalid_token",
            "send the Graphrt key as a bearer token: set ANTHROPIC_AUTH_TOKEN, not ANTHROPIC_API_KEY",
        )
        .into_response();
    }
    next.run(req).await
}

/// Marks an answer that came from Anthropic as it was: [`anthropic_errors`] leaves it alone.
#[derive(Clone, Copy)]
struct FromUpstream;

/// The router's own errors in the shape of Anthropic's: `{"type": "error", "error": {"type",
/// "message", ...}, "request_id"}`. The code word stays first in the message and as
/// `error.code`, like on every other route. Errors about credit carry `x-should-retry: false`, so
/// Claude Code shows them at once instead of retrying (a 429 for a spending limit is not a
/// throttle).
async fn anthropic_errors(req: Request, next: Next) -> Response {
    let res = next.run(req).await;
    if res.status().is_success() || res.extensions().get::<FromUpstream>().is_some() {
        return res;
    }
    let (mut parts, body) = res.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 64 * 1024).await else {
        return (parts.status, "").into_response();
    };
    let mut v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    if !v.get("error").is_some_and(Value::is_object) {
        // Not one of the router's errors (a body that was too large, a route the framework
        // answered): said in the same shape.
        let reason = parts.status.canonical_reason().unwrap_or("error");
        v = json!({"error": {"type": "", "message": reason.to_ascii_lowercase()}});
    }
    let Some(error) = v.get_mut("error").and_then(Value::as_object_mut) else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    let original = error
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let kind = anthropic_type(parts.status, &original);
    error.insert("type".into(), json!(kind));
    let request_id = parts
        .headers
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let mut out = json!({"type": "error", "error": Value::Object(error.clone())});
    if let (Some(id), Some(obj)) = (request_id, out.as_object_mut()) {
        obj.insert("request_id".into(), json!(id));
    }
    if kind == "billing_error" {
        parts.headers.insert(
            HeaderName::from_static("x-should-retry"),
            HeaderValue::from_static("false"),
        );
    }
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    Response::from_parts(parts, Body::from(out.to_string()))
}

/// Anthropic's error type for a status, keeping `billing_error` where the router said so (a
/// frozen wallet is a 403, a spending limit of a key a 429).
fn anthropic_type(status: StatusCode, original: &str) -> &'static str {
    match status.as_u16() {
        402 => "billing_error",
        403 | 429 if original == "billing_error" => "billing_error",
        400 | 422 => "invalid_request_error",
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        413 => "request_too_large",
        429 => "rate_limit_error",
        529 => "overloaded_error",
        504 => "timeout_error",
        _ => "api_error",
    }
}

/// How a request is paid.
enum Payer {
    /// The caller's own key, sent with this call: nothing is charged or recorded.
    OwnKey(String),
    /// The key stored in the console, the route fee is charged.
    Hosted {
        key: String,
        workspace: Option<String>,
        account_id: String,
        team_id: Option<String>,
    },
    /// The router's own key and the wallet's credit (or nobody, with `NoopMeter`).
    Credit,
}

impl Payer {
    fn byok(&self) -> bool {
        !matches!(self, Payer::Credit)
    }
}

/// What the request log needs, filled in as the request goes.
struct Facts {
    request_id: String,
    model: String,
    stream: bool,
    byok: bool,
    principal: Option<Principal>,
    /// Who the line names when `principal` is not set: with `ROUTER_LOG_BYOK_OWNER` on, the
    /// owner as the door checked it (most requests here are on the caller's own key).
    log_owner: Option<Principal>,
    /// `None` until the payer is known.
    paid_with: Option<PaidWith>,
    api_key_id: Option<String>,
    /// `x-graphrt-run-id`, when it is a valid id: on the line, the hold and the BYOK report.
    run_id: Option<String>,
    /// `ROUTER_LOG_BYOK_OWNER`.
    byok_owner_logged: bool,
    started: Instant,
    platform_key: Option<String>,
}

impl Facts {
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
            provider: PROVIDER,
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
            reasoning_effort: None,
            first_token_ms: None,
            thinking_started_ms: None,
            request_first_token_ms: None,
            route: None,
            platform_key: self.platform_key.as_deref(),
            source: Some(UsageSource::ClaudeCode.as_str()),
            paid_with: self.paid_with,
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

async fn messages(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    bound: Option<Extension<BoundTeam>>,
    used_key: Option<Extension<crate::key_limit::UsedKey>>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    let request_id = app::request_id();
    let mut res = match run(
        &state,
        &caller,
        bound.map(|b| b.0),
        used_key.map(|Extension(k)| k),
        &headers,
        &uri,
        body,
        &request_id,
    )
    .await
    {
        Ok(r) => r,
        Err(e) => e.into_response(),
    };
    if let Ok(v) = HeaderValue::from_str(&request_id) {
        res.headers_mut()
            .insert(HeaderName::from_static("x-request-id"), v);
    }
    res
}

/// The body as it came without the sampling fields that `request` (the parsed body after
/// [`claude::strip_sampling`]) no longer has. Every value is kept as its raw bytes, so the
/// schemas, tool inputs and messages reach Anthropic exactly as sent. Only the order of the top
/// level fields can change, which changes nothing for the model.
fn without_refused_sampling(body: &[u8], request: &Value) -> Option<Bytes> {
    let mut raw: std::collections::BTreeMap<String, Box<serde_json::value::RawValue>> =
        serde_json::from_slice(body).ok()?;
    for field in ["temperature", "top_p", "top_k"] {
        if request.get(field).is_none() {
            raw.remove(field);
        }
    }
    serde_json::to_vec(&raw).ok().map(Bytes::from)
}

fn bad(code: &'static str, message: impl Into<String>) -> ApiError {
    ApiError::invalid_request(code, message)
}

#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
async fn run(
    state: &AppState,
    caller: &Caller,
    bound: Option<BoundTeam>,
    used_key: Option<crate::key_limit::UsedKey>,
    headers: &HeaderMap,
    uri: &Uri,
    body: Bytes,
    request_id: &str,
) -> Result<Response, ApiError> {
    let started = Instant::now();
    // The text of a JSON error can quote the input, so it is not echoed.
    let mut request: Value = serde_json::from_slice(&body)
        .map_err(|_| bad("invalid_body", "the request body is not valid JSON"))?;
    let Some(obj) = request.as_object() else {
        return Err(bad(
            "invalid_body",
            "the request body must be a JSON object",
        ));
    };
    let model = obj
        .get("model")
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty() && valid_id(m))
        .ok_or_else(|| bad("invalid_model", "model is required"))?
        .to_owned();
    let stream = obj.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let header_key = header_str(headers, app::HEADER_PROVIDER_KEY).is_some();
    let mut facts = Facts {
        request_id: request_id.to_owned(),
        model: model.clone(),
        stream,
        // A key in the header is the caller's own, before anything else is known.
        byok: header_key,
        principal: None,
        log_owner: state
            .log_byok_owner()
            .then(|| app::known_owner(headers, caller))
            .flatten(),
        paid_with: header_key.then_some(PaidWith::HeaderKey),
        api_key_id: used_key.as_ref().map(|k| k.id.clone()),
        run_id: header_str(headers, app::HEADER_RUN)
            .filter(|v| valid_id(v))
            .map(str::to_owned),
        byok_owner_logged: state.log_byok_owner(),
        started,
        platform_key: None,
    };
    if !model.starts_with("claude-") {
        crate::log::MODEL_NOT_SERVED.clone_into(&mut facts.model);
        return Err(facts.fail(ApiError::new(
            StatusCode::NOT_FOUND,
            "not_found_error",
            "model_not_found",
            "only Claude models are served on /v1/messages; other models are on /v1/chat/completions",
        )));
    }
    let session = header_str(headers, HEADER_SESSION)
        .filter(|s| valid_id(s))
        .map(str::to_owned);
    // The sampling fields this model refuses with this API version are left out, as on chat
    // completions (`provider/claude.rs`). Only then is the body written anew: one that needs
    // nothing goes on byte for byte.
    let version = header_str(headers, "anthropic-version").unwrap_or(DEFAULT_VERSION);
    let rule = claude::sampling_for(&model, version);
    let stripped = request
        .as_object_mut()
        .is_some_and(|o| claude::strip_sampling(o, rule));

    let payer = payer(state, caller, bound.as_ref(), headers, &mut facts)
        .await
        .map_err(|e| facts.fail(e))?;
    facts.byok = payer.byok();
    facts.paid_with = Some(match &payer {
        Payer::OwnKey(_) => PaidWith::HeaderKey,
        Payer::Hosted { .. } => PaidWith::StoredKey,
        Payer::Credit => PaidWith::Credit,
    });
    let meter = state.meter();
    let limits = state.limits();
    let upstream = state.messages();
    // A request on the caller's own Anthropic key holds nothing, so billing never sees it before
    // it runs: a `grt_` key whose limit is used up is stopped here, from what `keys/verify` said,
    // as on chat. A request on credit is checked by billing on its hold.
    if payer.byok()
        && let Some(reached) = used_key.as_ref().and_then(|k| k.limit_reached.as_ref())
    {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
        return Err(facts.fail(crate::key_limit::reached_error(
            reached,
            now,
            limits.console_url.as_deref(),
        )));
    }
    let api_key_id = used_key.map(|k| k.id);

    // The body that goes upstream: as it came for a caller who pays Anthropic, made fit for what
    // billing can charge on credit.
    let mut held: Option<(Reservation, Option<OutputFit>)> = None;
    let mut forward = if stripped {
        without_refused_sampling(&body, &request).ok_or_else(|| facts.fail(ApiError::internal()))?
    } else {
        body
    };
    if let Payer::Credit = payer {
        let charged = meter.charges();
        let principal = app::principal(headers, caller, charged).map_err(|e| facts.fail(e))?;
        facts.principal.clone_from(&principal);
        if let Some(p) = &principal
            && !upstream.credit_allowed(p)
        {
            return Err(facts.fail(ApiError::new(
                StatusCode::FORBIDDEN,
                "permission_error",
                "messages_credit_not_enabled",
                "Claude Code through Graphrt works with your own Anthropic key only: store it in the console (BYOK, console.graphrt.com) and switch the wallet to byok mode",
            )));
        }
        let asked =
            credit_rules(&mut request, limits.max_output_tokens).map_err(|e| facts.fail(e))?;
        if let Some(p) = principal {
            let input = hold_input_tokens(&request);
            let (reservation, fit) = hold(
                meter,
                &p,
                request_id,
                &model,
                input,
                asked,
                limits.min_fit_output_tokens,
                api_key_id.clone(),
                facts.run_id.clone(),
            )
            .await
            .map_err(|e| facts.fail(app::meter_error(&e, limits.console_url.as_deref())))?;
            if let Some(f) = &fit
                && let Some(obj) = request.as_object_mut()
            {
                obj.insert("max_tokens".into(), json!(f.granted));
            }
            held = Some((reservation, fit));
        }
        forward = Bytes::from(
            serde_json::to_vec(&request).map_err(|_| facts.fail(ApiError::internal()))?,
        );
    } else if let Payer::Hosted {
        account_id,
        team_id,
        ..
    } = &payer
    {
        // Shown in the log as the wallet of the BYOK report.
        facts.principal = Some(Principal {
            kind: if team_id.is_some() {
                OwnerKind::Team
            } else {
                OwnerKind::User
            },
            owner_ref: team_id.clone().unwrap_or_else(|| account_id.clone()),
            actor: account_id.clone(),
        });
    }

    let call = Call {
        upstream,
        headers,
        query: uri.query(),
        body: forward,
        stream,
    };
    let answer = match send(state, &payer, &call, session.as_deref(), &mut facts).await {
        Ok(a) => a,
        Err(e) => {
            if let Some((r, _)) = &held {
                release(meter, r).await;
            }
            return Err(facts.fail(e));
        }
    };
    let res = match answer {
        Answer::Refused(res) => {
            if let Some((r, _)) = &held {
                release(meter, r).await;
            }
            let status = res.status().as_u16();
            facts.log(
                "error",
                Some(&format!("upstream_{status}")),
                Usage::default(),
                false,
                status,
            );
            return Ok(res);
        }
        Answer::Ok(res) => res,
    };

    let settle = Settle {
        settler: held.as_ref().map(|(r, _)| Settler {
            meter: std::sync::Arc::clone(meter),
            reservation: r.clone(),
            provider: PROVIDER.to_owned(),
            model: model.clone(),
            request_id: request_id.to_owned(),
            owner: facts.principal.as_ref().map(|p| p.owner_ref.clone()),
            actor: facts.principal.as_ref().map(|p| p.actor.clone()),
            route_tier: None,
            served_by: None,
            platform_key_id: facts.platform_key.clone(),
            run_cover: None,
            retry_delays: limits.commit_retry_delays.clone(),
        }),
        report: match &payer {
            Payer::Hosted {
                account_id,
                team_id,
                ..
            } => Some(Report {
                meter: std::sync::Arc::clone(meter),
                account_id: account_id.clone(),
                team_id: team_id.clone(),
                api_key_id: api_key_id.clone(),
            }),
            _ => None,
        },
        facts,
        input_estimate: hold_input_tokens(&request),
    };
    let fit = held.and_then(|(_, f)| f);
    let mut out = if stream {
        pump(res, settle, Duration::from_secs(limits.max_stream_secs))
    } else {
        whole(res, settle).await
    };
    let h = out.headers_mut();
    if payer.byok() {
        h.insert(
            HeaderName::from_static("x-graphrt-byok"),
            HeaderValue::from_static("true"),
        );
    }
    if let Some(f) = fit {
        for (name, value) in [
            (app::HEADER_MAX_TOKENS, f.granted.to_string()),
            (app::HEADER_MAX_TOKENS_ASKED, f.asked.to_string()),
            (app::HEADER_MAX_TOKENS_LIMITED_BY, f.limited_by.to_owned()),
        ] {
            if let Ok(v) = HeaderValue::from_str(&value) {
                h.insert(HeaderName::from_static(name), v);
            }
        }
    }
    Ok(out)
}

/// Who pays this request (see the module comment). Never falls from a BYOK setup to credit.
/// As soon as billing says the wallet is in `byok` mode, `facts` says so too, so a refusal after
/// that (route fee not covered, no Anthropic key) is logged as the own key request it is.
async fn payer(
    state: &AppState,
    caller: &Caller,
    bound: Option<&BoundTeam>,
    headers: &HeaderMap,
    facts: &mut Facts,
) -> Result<Payer, ApiError> {
    if let Some(key) = header_str(headers, app::HEADER_PROVIDER_KEY) {
        return Ok(Payer::OwnKey(key.to_owned()));
    }
    let Some(res) = app::hosted_byok(state, caller, bound, headers, false).await? else {
        return Ok(Payer::Credit);
    };
    facts.byok = true;
    facts.paid_with = Some(PaidWith::StoredKey);
    if !res.can_pay_route {
        return Err(ApiError::new(
            StatusCode::PAYMENT_REQUIRED,
            "billing_error",
            "insufficient_credit",
            "not enough credit for the route fee of this request",
        )
        .with_extra("resumable", json!(true))
        .with_extra("requested_micro", json!(res.route_fee_micro)));
    }
    let Some(stored) = res.key_for(PROVIDER) else {
        return Err(bad(
            "byok_key_missing",
            "the wallet is in byok mode but has no Anthropic key: store one in the console (BYOK)",
        ));
    };
    // The member who made the request and the team that pays the route fee, as for chat.
    let principal = app::principal(headers, caller, false)?;
    let account_id = principal
        .as_ref()
        .map_or_else(|| app::caller_account(caller), |p| p.actor.clone());
    let team_id = principal
        .filter(|p| p.kind == OwnerKind::Team)
        .map(|p| p.owner_ref);
    Ok(Payer::Hosted {
        key: stored.api_key.clone(),
        workspace: stored.workspace_id.clone(),
        account_id,
        team_id,
    })
}

/// What billing cannot charge yet is refused on credit, and the rest is made to fit:
/// - `speed` other than `standard` (fast mode is billed at a higher rate);
/// - `inference_geo` other than `global` (billed at a higher rate);
/// - server tools billed per use or per container hour (web search, code execution, the advisor,
///   which runs another model), and `container`;
/// - a cache `ttl` other than the 5 minute one is dropped, so the 5 minute cache is written (the
///   price book has its price; the 1 hour one costs twice the input);
/// - `max_tokens` above the router's limit is lowered to it.
///
/// Returns the `max_tokens` to hold for.
fn credit_rules(request: &mut Value, max_output_tokens: u64) -> Result<u64, ApiError> {
    let Some(obj) = request.as_object_mut() else {
        return Err(bad(
            "invalid_body",
            "the request body must be a JSON object",
        ));
    };
    let unpriced = |what: &str| {
        bad(
            "unsupported_parameter",
            format!(
                "{what} is not available with Graphrt credit yet; it works with your own Anthropic key (BYOK)"
            ),
        )
    };
    if let Some(speed) = obj.get("speed").filter(|v| !v.is_null())
        && speed.as_str() != Some("standard")
    {
        return Err(unpriced("speed (fast mode)"));
    }
    if let Some(geo) = obj.get("inference_geo").filter(|v| !v.is_null())
        && geo.as_str() != Some("global")
    {
        return Err(unpriced("inference_geo"));
    }
    if obj.get("container").is_some_and(|v| !v.is_null()) {
        return Err(unpriced("container"));
    }
    if let Some(tools) = obj.get("tools").and_then(Value::as_array) {
        for tool in tools {
            let kind = tool.get("type").and_then(Value::as_str).unwrap_or("");
            if ["web_search_", "code_execution_", "advisor_"]
                .iter()
                .any(|p| kind.starts_with(p))
            {
                // Claude Code recognizes a tool type named after `Input tag` and goes on without it.
                return Err(bad(
                    "unsupported_tool",
                    format!(
                        "Input tag '{kind}' is not available with Graphrt credit yet; it works with your own Anthropic key (BYOK)"
                    ),
                ));
            }
        }
    }
    let asked = obj
        .get("max_tokens")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)
        .ok_or_else(|| {
            bad(
                "invalid_max_tokens",
                "max_tokens is required and must be a positive integer",
            )
        })?;
    let granted = asked.min(max_output_tokens);
    if granted < asked {
        obj.insert("max_tokens".into(), json!(granted));
    }
    drop_long_ttl(request);
    Ok(granted)
}

/// Removes every `cache_control.ttl` that is not `5m`, wherever it is.
fn drop_long_ttl(v: &mut Value) {
    match v {
        Value::Object(map) => {
            if let Some(Value::Object(cc)) = map.get_mut("cache_control")
                && cc.get("ttl").is_some_and(|t| t.as_str() != Some("5m"))
            {
                cc.remove("ttl");
            }
            for (_, child) in map.iter_mut() {
                drop_long_ttl(child);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(drop_long_ttl),
        _ => {}
    }
}

/// The hold's input estimate: characters of everything the model reads, pictures and documents
/// at what they can cost, then the margins of [`estimate::hold_tokens`].
fn hold_input_tokens(request: &Value) -> u64 {
    let mut chars: u64 = 0;
    let mut other: u64 = 3;
    for part in ["system", "messages", "tools"] {
        if let Some(v) = request.get(part) {
            count(v, &mut chars, &mut other);
        }
    }
    estimate::hold_tokens(chars, other)
}

fn count(v: &Value, chars: &mut u64, other: &mut u64) {
    match v {
        Value::String(s) => *chars = chars.saturating_add(len(s)),
        Value::Array(items) => items.iter().for_each(|i| count(i, chars, other)),
        Value::Object(map) => {
            match map.get("type").and_then(Value::as_str) {
                Some("image") => {
                    *other = other.saturating_add(IMAGE_TOKENS);
                    return;
                }
                // A PDF: its pages are read as text and as pictures. A page is a few tens of
                // kilobytes, so a tenth of its bytes is a generous count.
                Some("document") => {
                    let data = map
                        .get("source")
                        .and_then(|s| s.get("data"))
                        .and_then(Value::as_str)
                        .map_or(0, len);
                    *other = other
                        .saturating_add(IMAGE_TOKENS)
                        .saturating_add(data.saturating_mul(3) / 40);
                    if map
                        .get("source")
                        .and_then(|s| s.get("type"))
                        .and_then(Value::as_str)
                        != Some("text")
                    {
                        return;
                    }
                }
                Some("message") | None => *other = other.saturating_add(4),
                _ => {}
            }
            for (k, child) in map {
                // Signatures and redacted reasoning are opaque and not read as text.
                if k == "signature" || k == "data" || k == "cache_control" {
                    continue;
                }
                *chars = chars.saturating_add(len(k));
                count(child, chars, other);
            }
        }
        Value::Number(_) | Value::Bool(_) | Value::Null => {}
    }
}

fn len(s: &str) -> u64 {
    u64::try_from(s.chars().count()).unwrap_or(u64::MAX)
}

/// The hold, lowered to fit the wallet when the full one is refused (always on here: Claude Code
/// cannot answer a refusal, and a shorter answer goes on in its next turn).
#[allow(clippy::too_many_arguments)]
async fn hold(
    meter: &std::sync::Arc<dyn Meter>,
    principal: &Principal,
    request_id: &str,
    model: &str,
    input_tokens: u64,
    asked: u64,
    min_tokens: u64,
    api_key_id: Option<String>,
    run_id: Option<String>,
) -> Result<(Reservation, Option<OutputFit>), MeterError> {
    let reserve = |max_tokens: u64, attempt: u8| ReserveRequest {
        principal: principal.clone(),
        request_id: request_id.to_owned(),
        run_id: run_id.clone(),
        provider: PROVIDER.to_owned(),
        model: model.to_owned(),
        input_tokens,
        max_output_tokens: max_tokens,
        attempt,
        source: Some(UsageSource::ClaudeCode),
        api_key_id: api_key_id.clone(),
    };
    let mut err = match meter.reserve(&reserve(asked, 0)).await {
        Ok(r) => return Ok((r, None)),
        Err(e) => e,
    };
    let mut probes = Vec::new();
    let mut tokens = asked;
    for attempt in 1..=fit::MAX_RETRIES {
        let (requested, room, limited_by) = match &err {
            MeterError::InsufficientCredit {
                requested_micro,
                available_micro,
                ..
            } => (*requested_micro, *available_micro, "balance"),
            MeterError::TrialLimit {
                requested_micro,
                limit_micro,
            } => (*requested_micro, *limit_micro, "trial_limit"),
            _ => break,
        };
        probes.push(Probe {
            max_tokens: tokens,
            requested_micro: requested,
        });
        let Some(next) = fit::next_limit(&probes, room, min_tokens) else {
            break;
        };
        tokens = next;
        let attempt = u8::try_from(attempt).unwrap_or(u8::MAX);
        match meter.reserve(&reserve(next, attempt)).await {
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
    Err(err)
}

async fn release(meter: &std::sync::Arc<dyn Meter>, r: &Reservation) {
    if let Err(err) = meter.release(r).await {
        tracing::error!(
            request_id = %r.request_id,
            error = %err,
            "release failed, the hold will expire"
        );
    }
}

/// The parts of the request that go to Anthropic.
struct Call<'a> {
    upstream: &'a Upstream,
    headers: &'a HeaderMap,
    query: Option<&'a str>,
    body: Bytes,
    stream: bool,
}

enum Answer {
    /// A 2xx from Anthropic, body not read yet.
    Ok(reqwest::Response),
    /// Anthropic's refusal, passed on as it came (status, body and the headers that matter).
    Refused(Response),
}

/// Call Anthropic with the key of the payer. With the router's own keys, a key that is refused,
/// rate limited or out of credit is paused and the next key of the session is tried; what the
/// caller got wrong goes back to the caller as Anthropic said it.
async fn send(
    state: &AppState,
    payer: &Payer,
    call: &Call<'_>,
    session: Option<&str>,
    facts: &mut Facts,
) -> Result<Answer, ApiError> {
    match payer {
        Payer::OwnKey(key) => attempt(call, key, None).await.map(|(a, _)| a),
        Payer::Hosted { key, workspace, .. } => attempt(call, key, workspace.as_deref())
            .await
            .map(|(a, _)| a),
        Payer::Credit => {
            let health = state.health();
            let ring = health.keys();
            let mut failed: Vec<String> = Vec::new();
            for _ in 0..MAX_KEY_TRIES {
                match ring.pick_sticky(PROVIDER, &failed, session) {
                    KeyPick::Env => {
                        let Some(key) = &call.upstream.env_key else {
                            return Err(ApiError::new(
                                StatusCode::SERVICE_UNAVAILABLE,
                                "server_error",
                                "provider_not_configured",
                                "the provider is not configured on this router",
                            ));
                        };
                        let (answer, problem) =
                            attempt(call, key, call.upstream.env_workspace.as_deref()).await?;
                        return match problem {
                            Some(p) => Err(router_key_error(&p)),
                            None => Ok(answer),
                        };
                    }
                    KeyPick::Exhausted { retry_after } => {
                        return Err(ApiError::new(
                            StatusCode::SERVICE_UNAVAILABLE,
                            "server_error",
                            "provider_unavailable",
                            "the provider failed repeatedly and is paused for a moment, try again shortly",
                        )
                        .with_retry_after(Some(retry_after.as_secs().max(1))));
                    }
                    KeyPick::Key(lease) => {
                        let creds = lease.credentials();
                        let key_id = lease.key().id.clone();
                        let Some(key) = creds.api_key.as_deref() else {
                            return Err(ApiError::internal());
                        };
                        let (answer, problem) =
                            match attempt(call, key, creds.workspace_id.as_deref()).await {
                                Ok(x) => x,
                                Err(e) => {
                                    // Not the key's fault (the connection): it stays as it is.
                                    drop(lease);
                                    return Err(e);
                                }
                            };
                        match problem {
                            Some(p) => {
                                lease.failure(&p);
                                failed.push(key_id);
                            }
                            None => {
                                lease.success();
                                facts.platform_key = Some(key_id);
                                return Ok(answer);
                            }
                        }
                    }
                }
            }
            Err(ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "provider_unavailable",
                "the provider is unavailable, try again shortly",
            )
            .with_retry_after(Some(5)))
        }
    }
}

/// The router's own key failed in a way that is the router's, not the caller's.
fn router_key_error(p: &ProviderError) -> ApiError {
    match p {
        ProviderError::RateLimited { retry_after_secs } => ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limit_error",
            "provider_rate_limited",
            "the provider is rate limiting requests",
        )
        .with_retry_after(Some(retry_after_secs.unwrap_or(5).max(1))),
        _ => ApiError::new(
            StatusCode::BAD_GATEWAY,
            "server_error",
            "provider_unavailable",
            "the provider is unavailable",
        ),
    }
}

/// One call. `Ok((answer, Some(problem)))` when Anthropic said the key cannot be used (refused,
/// rate limited, out of credit, wrong workspace): the caller of a platform key tries another one.
async fn attempt(
    call: &Call<'_>,
    key: &str,
    workspace: Option<&str>,
) -> Result<(Answer, Option<ProviderError>), ApiError> {
    let mut url = format!("{}/v1/messages", call.upstream.base_url);
    // Claude Code asks `?beta=true`; only that is passed on.
    if call.query == Some("beta=true") {
        url.push_str("?beta=true");
    }
    let version = header_str(call.headers, "anthropic-version").unwrap_or(DEFAULT_VERSION);
    let mut builder = call
        .upstream
        .http
        .post(url)
        .header("x-api-key", key)
        .header("anthropic-version", version)
        .header(header::CONTENT_TYPE, "application/json")
        .body(call.body.clone());
    // Every `anthropic-beta` value, as sent: the set changes with each Claude Code release.
    for beta in call.headers.get_all("anthropic-beta") {
        builder = builder.header("anthropic-beta", beta.clone());
    }
    if let Some(ws) = workspace.filter(|w| !w.is_empty()) {
        builder = builder.header("anthropic-workspace-id", ws);
    }
    if !call.stream {
        builder = builder.timeout(ANSWER_TIMEOUT);
    }
    let res = builder.send().await.map_err(|e| {
        tracing::warn!(
            target: "graphrt_router::provider",
            provider = PROVIDER,
            timeout = e.is_timeout(),
            "the provider could not be reached"
        );
        ApiError::new(
            StatusCode::BAD_GATEWAY,
            "server_error",
            "provider_unavailable",
            "the provider could not be reached",
        )
    })?;
    if res.status().is_success() {
        return Ok((Answer::Ok(res), None));
    }
    let status = res.status();
    let kept = kept_headers(res.headers());
    let retry_after = res
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    let bytes = read_capped(res).await;
    let parsed: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    // Facts only: the status and Anthropic's error type. Not the message, which can quote the request.
    tracing::warn!(
        target: "graphrt_router::provider",
        provider = PROVIDER,
        status = status.as_u16(),
        error_type = parsed["error"]["type"].as_str().unwrap_or("unknown"),
        retry_after_secs = retry_after,
        "provider answered with an error"
    );
    let message = parsed["error"]["message"].as_str().unwrap_or("").to_owned();
    let problem = match crate::provider::anthropic::classify_error(status, retry_after, message) {
        p @ (ProviderError::Auth
        | ProviderError::RateLimited { .. }
        | ProviderError::Unavailable("billing" | "key_config")) => Some(p),
        _ => None,
    };
    let mut out = Response::new(Body::from(bytes));
    *out.status_mut() = status;
    *out.headers_mut() = kept;
    out.extensions_mut().insert(FromUpstream);
    Ok((Answer::Refused(out), problem))
}

/// The answer headers Claude Code reads, and nothing else of Anthropic's (no rate limit or
/// organization details of the router's account).
fn kept_headers(from: &reqwest::header::HeaderMap) -> HeaderMap {
    let mut out = HeaderMap::new();
    for name in [
        "content-type",
        "retry-after",
        "x-should-retry",
        "request-id",
    ] {
        if let Some(v) = from.get(name)
            && let (Ok(n), Ok(v)) = (
                HeaderName::from_bytes(name.as_bytes()),
                HeaderValue::from_bytes(v.as_bytes()),
            )
        {
            out.insert(n, v);
        }
    }
    out
}

async fn read_capped(res: reqwest::Response) -> Bytes {
    let mut out = Vec::new();
    let mut body = res.bytes_stream();
    while let Some(Ok(chunk)) = body.next().await {
        out.extend_from_slice(&chunk);
        if out.len() > MAX_ANSWER_BYTES {
            break;
        }
    }
    Bytes::from(out)
}

/// The usage Anthropic reports, in the router's terms, and what billing cannot price yet.
#[derive(Debug, Default, Clone, Copy)]
struct Reported {
    usage: Usage,
    cache_write_1h: u64,
    web_searches: u64,
}

fn reported(u: &Value) -> Reported {
    let n = |v: &Value| v.as_u64().unwrap_or(0);
    Reported {
        usage: Usage {
            input: n(&u["input_tokens"]),
            output: n(&u["output_tokens"]),
            cache_read: n(&u["cache_read_input_tokens"]),
            cache_write: n(&u["cache_creation_input_tokens"]),
            // Anthropic folds thinking into the output and reports no separate count.
            reasoning: 0,
        },
        cache_write_1h: n(&u["cache_creation"]["ephemeral_1h_input_tokens"]),
        web_searches: n(&u["server_tool_use"]["web_search_requests"]),
    }
}

/// How a request is settled once Anthropic answered.
struct Settle {
    /// Credit: the hold to commit.
    settler: Option<Settler>,
    /// Hosted BYOK: the answered request to report (the route fee).
    report: Option<Report>,
    facts: Facts,
    /// For an answer that came without usage.
    input_estimate: u64,
}

impl Settle {
    /// `status` is what the caller got (Anthropic's, passed on).
    async fn done(
        self,
        rep: Reported,
        outcome: &'static str,
        estimated: bool,
        error: Option<&str>,
        status: StatusCode,
    ) {
        if self.settler.is_some() && (rep.cache_write_1h > 0 || rep.web_searches > 0) {
            // Should not happen: credit refuses both. Said so billing can be checked by hand.
            tracing::warn!(
                target: "graphrt_router::billing",
                request_id = %self.facts.request_id,
                cache_write_1h_tokens = rep.cache_write_1h,
                web_search_requests = rep.web_searches,
                "answer used what billing cannot price"
            );
        }
        if let Some(s) = &self.settler {
            s.commit(rep.usage, outcome, estimated).await;
        }
        if let Some(r) = &self.report {
            r.send(&self.facts, rep.usage, outcome, estimated);
        }
        self.facts
            .log(outcome, error, rep.usage, estimated, status.as_u16());
    }

    async fn nothing(self, error: &str, status: StatusCode) {
        if let Some(s) = &self.settler {
            s.release().await;
        }
        self.facts.log(
            "error",
            Some(error),
            Usage::default(),
            false,
            status.as_u16(),
        );
    }
}

/// Reports an answered hosted BYOK request to billing, the same report chat completions sends.
struct Report {
    meter: std::sync::Arc<dyn Meter>,
    account_id: String,
    team_id: Option<String>,
    /// The `grt_` key the request came with, for usage per key.
    api_key_id: Option<String>,
}

impl Report {
    fn send(&self, facts: &Facts, usage: Usage, outcome: &str, estimated: bool) {
        let outcome = if estimated {
            format!("{outcome}+estimated")
        } else {
            outcome.to_owned()
        };
        let body = json!({
            "request_id": facts.request_id,
            "provider": PROVIDER,
            "model": facts.model,
            "route_tier": Value::Null,
            "tokens_in": usage.input,
            "tokens_out": usage.output,
            "tokens_cache_read": usage.cache_read,
            "tokens_cache_write": usage.cache_write,
            "tokens_reasoning": usage.reasoning,
            "outcome": outcome,
            "source": UsageSource::ClaudeCode.as_str(),
            "api_key_id": self.api_key_id,
            // The agent run, kept on the usage record (billing 0.1.10), as on chat.
            "run_id": facts.run_id,
        });
        let key = app::byok_key(&facts.request_id);
        let meter = std::sync::Arc::clone(&self.meter);
        let account = self.account_id.clone();
        let team = self.team_id.clone();
        let request_id = facts.request_id.clone();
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

/// An answer that is not streamed: read whole, settled, passed on as it came.
async fn whole(res: reqwest::Response, settle: Settle) -> Response {
    let status = res.status();
    let headers = kept_headers(res.headers());
    let bytes = match tokio::time::timeout(ANSWER_TIMEOUT, res.bytes()).await {
        Ok(Ok(b)) => b,
        _ => {
            settle
                .nothing("provider_unavailable", StatusCode::BAD_GATEWAY)
                .await;
            return ApiError::new(
                StatusCode::BAD_GATEWAY,
                "server_error",
                "provider_unavailable",
                "the provider broke off the answer",
            )
            .into_response();
        }
    };
    let parsed: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    let mut rep = reported(&parsed["usage"]);
    let estimated = rep.usage.is_empty();
    if estimated {
        rep.usage.input = settle.input_estimate;
        rep.usage.output = estimate::text_tokens(len(&parsed["content"].to_string()));
    }
    settle.done(rep, "ok", estimated, None, status).await;
    let mut out = Response::new(Body::from(bytes));
    *out.status_mut() = status;
    *out.headers_mut() = headers;
    out.extensions_mut().insert(FromUpstream);
    out
}

/// How a stream ended.
enum End {
    /// `message_stop` came.
    Finished,
    /// Anthropic ended the body without `message_stop`, or broke it off.
    Truncated,
    ClientGone,
    TimedOut,
}

/// A streamed answer: Anthropic's bytes go to the client as they come, and the usage is read on
/// the side. Settled when it ends however it ends; a client that hangs up cancels the upstream
/// call at once and is charged what was used.
fn pump(res: reqwest::Response, settle: Settle, max_stream: Duration) -> Response {
    let status = res.status();
    let headers = kept_headers(res.headers());
    let (tx, rx) = mpsc::channel::<Result<Bytes, Infallible>>(32);
    tokio::spawn(async move {
        let mut upstream = res.bytes_stream();
        let mut decoder = SseDecoder::new();
        let mut rep = Reported::default();
        let mut delivered_chars: u64 = 0;
        let mut stopped = false;
        let deadline = tokio::time::sleep(max_stream);
        tokio::pin!(deadline);
        let end = loop {
            tokio::select! {
                () = &mut deadline => break End::TimedOut,
                () = tx.closed() => break End::ClientGone,
                item = upstream.next() => match item {
                    None => break if stopped { End::Finished } else { End::Truncated },
                    Some(Err(_)) => break End::Truncated,
                    Some(Ok(chunk)) => {
                        // A line too long to read is still passed on; only the count misses it.
                        for ev in decoder.push(&chunk).unwrap_or_default() {
                            track(&ev.event, &ev.data, &mut rep, &mut delivered_chars, &mut stopped);
                        }
                        if tx.send(Ok(chunk)).await.is_err() {
                            break End::ClientGone;
                        }
                    }
                },
            }
        };
        drop(upstream);
        drop(tx);
        let (outcome, error) = match end {
            End::Finished => ("ok", None),
            End::ClientGone => ("client_disconnected", None),
            End::TimedOut => ("partial", Some("stream_timeout")),
            End::Truncated => ("partial", Some("stream_truncated")),
        };
        // Anthropic's numbers win; where the stream broke before its report, the router's own
        // count of what it delivered is the floor.
        let mut estimated = false;
        if !stopped {
            let own = estimate::text_tokens(delivered_chars);
            if rep.usage.output < own {
                rep.usage.output = own;
                estimated = true;
            }
            if rep.usage.input == 0 && rep.usage.cache_read == 0 && rep.usage.cache_write == 0 {
                rep.usage.input = settle.input_estimate;
                estimated = true;
            }
        }
        if !stopped
            && delivered_chars == 0
            && rep.usage.output == 0
            && matches!(end, End::ClientGone)
        {
            settle.nothing("client_disconnected", status).await;
        } else {
            settle.done(rep, outcome, estimated, error, status).await;
        }
    });
    let mut out = Response::new(Body::from_stream(ReceiverStream { rx }));
    *out.status_mut() = status;
    *out.headers_mut() = headers;
    out.extensions_mut().insert(FromUpstream);
    out
}

/// One event of the stream: the usage and how much text went out.
fn track(
    event: &Option<String>,
    data: &str,
    rep: &mut Reported,
    delivered: &mut u64,
    stopped: &mut bool,
) {
    let Ok(v) = serde_json::from_str::<Value>(data) else {
        return;
    };
    let kind = event
        .as_deref()
        .or_else(|| v["type"].as_str())
        .unwrap_or("");
    match kind {
        "message_start" => merge(rep, reported(&v["message"]["usage"])),
        "message_delta" => merge(rep, reported(&v["usage"])),
        "message_stop" => *stopped = true,
        "content_block_delta" => {
            let d = &v["delta"];
            for field in ["text", "partial_json", "thinking"] {
                if let Some(s) = d[field].as_str() {
                    *delivered = delivered.saturating_add(len(s));
                }
            }
        }
        _ => {}
    }
}

/// A later report is cumulative; a field it leaves at zero keeps the earlier value.
fn merge(into: &mut Reported, newer: Reported) {
    into.usage = into.usage.merged(newer.usage);
    into.cache_write_1h = into.cache_write_1h.max(newer.cache_write_1h);
    into.web_searches = into.web_searches.max(newer.web_searches);
}

struct ReceiverStream {
    rx: mpsc::Receiver<Result<Bytes, Infallible>>,
}

impl futures_util::Stream for ReceiverStream {
    type Item = Result<Bytes, Infallible>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn credit_refuses_what_billing_cannot_price() {
        for (field, value) in [
            ("speed", json!("fast")),
            ("inference_geo", json!("us")),
            ("container", json!({"id": "c"})),
        ] {
            let mut r = json!({"model": "claude-haiku-5-5", "max_tokens": 10, field: value});
            let err = credit_rules(&mut r, 32_000).unwrap_err();
            assert_eq!(err.code(), "unsupported_parameter", "{field}");
        }
        for kind in [
            "web_search_20260318",
            "code_execution_20260521",
            "advisor_20260301",
        ] {
            let mut r =
                json!({"model": "m", "max_tokens": 10, "tools": [{"type": kind, "name": "x"}]});
            let err = credit_rules(&mut r, 32_000).unwrap_err();
            assert_eq!(err.code(), "unsupported_tool");
            assert!(
                err.body()["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains(&format!("Input tag '{kind}'"))
            );
        }
        let mut ok = json!({"model": "m", "max_tokens": 10, "speed": "standard", "inference_geo": "global",
            "tools": [{"name": "Bash", "input_schema": {}}, {"type": "web_fetch_20260318", "name": "f"}]});
        assert_eq!(credit_rules(&mut ok, 32_000).unwrap(), 10);
    }

    #[test]
    fn credit_caps_max_tokens_and_asks_the_five_minute_cache() {
        let mut r = json!({
            "model": "m", "max_tokens": 64_000,
            "cache_control": {"type": "ephemeral", "ttl": "1h"},
            "system": [{"type": "text", "text": "s", "cache_control": {"type": "ephemeral", "ttl": "1h"}}],
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "a", "cache_control": {"type": "ephemeral", "ttl": "5m"}}]}]
        });
        assert_eq!(credit_rules(&mut r, 32_000).unwrap(), 32_000);
        assert_eq!(r["max_tokens"], 32_000);
        assert_eq!(r["cache_control"], json!({"type": "ephemeral"}));
        assert_eq!(
            r["system"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert_eq!(r["messages"][0]["content"][0]["cache_control"]["ttl"], "5m");
        let mut none = json!({"model": "m"});
        assert_eq!(
            credit_rules(&mut none, 1).unwrap_err().code(),
            "invalid_max_tokens"
        );
    }

    #[test]
    fn the_hold_counts_text_pictures_and_documents_but_not_signatures() {
        let text = hold_input_tokens(
            &json!({"messages": [{"role": "user", "content": "x".repeat(10_000)}]}),
        );
        assert!(text >= 6_000, "{text}");
        let signed = hold_input_tokens(&json!({"messages": [{"role": "assistant", "content": [
            {"type": "thinking", "thinking": "", "signature": "s".repeat(100_000)}]}]}));
        assert!(signed < 1_000, "{signed}");
        let picture = hold_input_tokens(&json!({"messages": [{"role": "user", "content": [
            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "A".repeat(1_000_000)}}]}]}));
        assert!((IMAGE_TOKENS..20_000).contains(&picture), "{picture}");
        let pdf = hold_input_tokens(&json!({"messages": [{"role": "user", "content": [
            {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": "A".repeat(400_000)}}]}]}));
        assert!(pdf > 30_000, "{pdf}");
    }

    #[test]
    fn errors_get_anthropic_types() {
        assert_eq!(
            anthropic_type(StatusCode::PAYMENT_REQUIRED, "billing_error"),
            "billing_error"
        );
        assert_eq!(
            anthropic_type(StatusCode::TOO_MANY_REQUESTS, "billing_error"),
            "billing_error"
        );
        assert_eq!(
            anthropic_type(StatusCode::TOO_MANY_REQUESTS, "rate_limit_error"),
            "rate_limit_error"
        );
        assert_eq!(
            anthropic_type(StatusCode::FORBIDDEN, "permission_error"),
            "permission_error"
        );
        assert_eq!(
            anthropic_type(StatusCode::NOT_FOUND, "invalid_request_error"),
            "not_found_error"
        );
        assert_eq!(
            anthropic_type(StatusCode::BAD_GATEWAY, "server_error"),
            "api_error"
        );
        assert_eq!(
            anthropic_type(StatusCode::SERVICE_UNAVAILABLE, "billing_error"),
            "api_error"
        );
    }
}
