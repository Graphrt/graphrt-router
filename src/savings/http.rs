//! The HTTP side of [`super`]: three read-only calls under `/v1`, behind the same token guard
//! as the rest. They hold no credit and call no provider.

use axum::Json;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::StatusCode;
use axum::routing::post;
use serde::Serialize;

use super::advise::{self, AdviseError, PlanRequest, RecommendRequest};
use super::cost::{CostError, Pricer};
use super::quote::{self, EstimateRequest, QuoteError};
use super::recording::RecordingError;
use crate::app::{ApiJson, AppState};
use crate::error::ApiError;
use crate::routing::RoutingConfig;

/// Recordings are bigger than chat requests: they carry whole prompts and answers.
pub const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/estimate", post(estimate))
        .route("/savings/plan", post(plan))
        .route("/savings/recommend", post(recommend))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
}

fn config(state: &AppState) -> Result<std::sync::Arc<RoutingConfig>, ApiError> {
    state.routing_store().map(|s| s.current()).ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "pricing_unavailable",
            "this router has no routing configuration, so it has no prices to estimate with",
        )
    })
}

async fn estimate(
    State(state): State<AppState>,
    ApiJson(req): ApiJson<EstimateRequest>,
) -> Result<Json<impl Serialize>, ApiError> {
    let cfg = config(&state)?;
    quote::estimate(&Pricer::new(&cfg), &req)
        .map(Json)
        .map_err(quote_error)
}

async fn plan(
    State(state): State<AppState>,
    ApiJson(req): ApiJson<PlanRequest>,
) -> Result<Json<impl Serialize>, ApiError> {
    let cfg = config(&state)?;
    advise::plan(&cfg, &req).map(Json).map_err(advise_error)
}

async fn recommend(
    State(state): State<AppState>,
    ApiJson(req): ApiJson<RecommendRequest>,
) -> Result<Json<impl Serialize>, ApiError> {
    let cfg = config(&state)?;
    advise::recommend(&cfg, &req)
        .map(Json)
        .map_err(advise_error)
}

fn cost_error(e: &CostError) -> ApiError {
    match e {
        CostError::NotPriced(model) => ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_request_error",
            "model_not_priced",
            format!("model {model} has no price in the routing configuration"),
        ),
        CostError::NoSellPrice => ApiError::internal(),
    }
}

fn recording_error(e: &RecordingError) -> ApiError {
    // The messages name a line number or a version, never the content of the file.
    ApiError::invalid_request("invalid_recording", e.to_string())
}

fn quote_error(e: QuoteError) -> ApiError {
    match &e {
        QuoteError::Cost(c) => cost_error(c),
        QuoteError::Recording(r) => recording_error(r),
        _ => ApiError::invalid_request("invalid_estimate_request", e.to_string()),
    }
}

fn advise_error(e: AdviseError) -> ApiError {
    match &e {
        AdviseError::Cost(c) => cost_error(c),
        AdviseError::Recording(r) => recording_error(r),
        _ => ApiError::invalid_request("invalid_savings_request", e.to_string()),
    }
}
