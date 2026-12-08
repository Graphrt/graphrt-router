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

/// Tokens a scorer spent at a paid service. Billed as an auxiliary line of the commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScorerCost {
    pub provider: &'static str,
    pub model: String,
    pub input_tokens: u64,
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
