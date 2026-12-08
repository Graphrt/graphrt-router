//! Model routing by tier.
//!
//! A request that names the virtual model (`graphrt-auto` by default) is given a tier
//! (`lite`, `standard` or `pro`) by a [`Scorer`]. The scorer only weighs the tiers, this code
//! decides: confidence floor, cost ceiling, one escalation. A request that names a real model
//! is never routed.
//!
//! Two scorers: [`JevScorer`] (hosted, optional) and [`RuleScorer`] (offline, always there).
//! Whatever goes wrong with the first, the second answers, so scoring never fails a request.

use std::fmt;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub mod check;
pub mod config;
pub mod jev;
pub mod planner;
pub mod rules;

pub use config::{RoutingConfig, RoutingStore};
pub use jev::{JevScorer, JevSettings};
pub use planner::{PlanOptions, Planner, RoutePlan};
pub use rules::RuleScorer;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    Lite,
    Standard,
    Pro,
}

impl Tier {
    pub const ALL: [Tier; 3] = [Tier::Lite, Tier::Standard, Tier::Pro];

    pub fn as_str(self) -> &'static str {
        match self {
            Tier::Lite => "lite",
            Tier::Standard => "standard",
            Tier::Pro => "pro",
        }
    }

    /// The next tier up, if there is one.
    pub fn up(self) -> Option<Tier> {
        match self {
            Tier::Lite => Some(Tier::Standard),
            Tier::Standard => Some(Tier::Pro),
            Tier::Pro => None,
        }
    }

    /// The next tier down, if there is one.
    pub fn down(self) -> Option<Tier> {
        match self {
            Tier::Lite => None,
            Tier::Standard => Some(Tier::Lite),
            Tier::Pro => Some(Tier::Standard),
        }
    }
}

impl fmt::Display for Tier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What a scorer may look at. `head` is the start of the last user message and is the only
/// piece of prompt text in here. The `Debug` output shows sizes only.
pub struct RouteContext {
    /// Task hint from the agent (`x-graphrt-task`), lower case.
    pub hint: Option<String>,
    /// The router's own estimate of the input size.
    pub input_tokens: u64,
    /// The client asked for JSON output.
    pub wants_json: bool,
    pub has_system: bool,
    pub turns: usize,
    /// Start of the last user message, cut to a few thousand characters.
    pub head: String,
}

impl fmt::Debug for RouteContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RouteContext")
            .field("hint", &self.hint)
            .field("input_tokens", &self.input_tokens)
            .field("wants_json", &self.wants_json)
            .field("head_chars", &self.head.chars().count())
            .finish_non_exhaustive()
    }
}

/// How much each tier suits the request. A bigger number is a better fit.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TierWeights {
    pub lite: f64,
    pub standard: f64,
    pub pro: f64,
}

impl TierWeights {
    pub fn get(&self, tier: Tier) -> f64 {
        match tier {
            Tier::Lite => self.lite,
            Tier::Standard => self.standard,
            Tier::Pro => self.pro,
        }
    }

    /// The tier with the highest weight. A tie goes to the cheaper tier.
    pub fn best(&self) -> Tier {
        let mut best = Tier::Lite;
        for tier in Tier::ALL {
            if self.get(tier) > self.get(best) {
                best = tier;
            }
        }
        best
    }
}

/// Tokens a scorer spent at a paid service. The person is **never** charged for them: routing
/// is ours to pay. They are only recorded (see [`note_absorbed_helper`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScorerCost {
    pub provider: &'static str,
    pub model: String,
    pub input_tokens: u64,
}

/// What Jev costs us per million input tokens, in micro USD (the plan counts $0.042). Only used
/// to make the internal figure; nothing is sold with it. Update it when TypeSafe changes its price.
pub const JEV_USD_MICRO_PER_MTOK: u64 = 42_000;

static ABSORBED_USD_MICRO: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Micro USD the helpers of this process cost us since it started, for the log line.
pub fn absorbed_usd_micro() -> u64 {
    ABSORBED_USD_MICRO.load(std::sync::atomic::Ordering::Relaxed)
}

/// What a helper call costs us, rounded up, in micro USD.
pub fn helper_cost_usd_micro(input_tokens: u64) -> u64 {
    input_tokens
        .saturating_mul(JEV_USD_MICRO_PER_MTOK)
        .div_ceil(1_000_000)
}

/// Record a helper call that Graphrt pays for (the hosted scorer). It leaves one structured log
/// line (`event=helper_cost_absorbed`) with the tokens and the cost in micro USD, plus the running
/// total of this process, so what we carry for routing can be added up from the logs. Never sent
/// to billing and never part of any charge.
pub fn note_absorbed_helper(request_id: &str, cost: &ScorerCost) {
    if cost.input_tokens == 0 {
        return;
    }
    let usd_micro = helper_cost_usd_micro(cost.input_tokens);
    let total = ABSORBED_USD_MICRO
        .fetch_add(usd_micro, std::sync::atomic::Ordering::Relaxed)
        .saturating_add(usd_micro);
    tracing::info!(
        target: "graphrt_router::routing",
        event = "helper_cost_absorbed",
        request_id,
        provider = cost.provider,
        model = %cost.model,
        input_tokens = cost.input_tokens,
        cost_usd_micro = usd_micro,
        process_total_usd_micro = total,
        "routing helper paid by Graphrt, not charged to the user"
    );
}

#[derive(Debug, Clone)]
pub struct TierScore {
    pub weights: TierWeights,
    /// 0 to 1. Rules are always sure of themselves, so they report 1.
    pub confidence: f64,
    pub cost: Option<ScorerCost>,
}

#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
pub enum ScorerError {
    #[error("scorer timed out")]
    Timeout,
    #[error("scorer is rate limited")]
    RateLimited,
    #[error("scorer quota is used up")]
    QuotaExceeded,
    #[error("scorer is overloaded")]
    Overloaded,
    #[error("scorer refused the key")]
    Unauthorized,
    #[error("scorer is unreachable")]
    Unavailable,
    #[error("scorer rejected the request")]
    Rejected,
    #[error("scorer sent an unreadable answer")]
    BadResponse,
}

impl ScorerError {
    /// Short code for logs.
    pub fn code(self) -> &'static str {
        match self {
            ScorerError::Timeout => "timeout",
            ScorerError::RateLimited => "rate_limited",
            ScorerError::QuotaExceeded => "quota_exceeded",
            ScorerError::Overloaded => "overloaded",
            ScorerError::Unauthorized => "unauthorized",
            ScorerError::Unavailable => "unavailable",
            ScorerError::Rejected => "rejected",
            ScorerError::BadResponse => "bad_response",
        }
    }
}

#[async_trait]
pub trait Scorer: Send + Sync {
    fn name(&self) -> &'static str;

    async fn score(
        &self,
        ctx: &RouteContext,
        config: &RoutingConfig,
    ) -> Result<TierScore, ScorerError>;
}
