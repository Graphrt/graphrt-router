//! Turns a score into a plan: which tier, which model, and whether one escalation is allowed.
//!
//! The scorer only weighs the tiers. The rules that keep a request safe are here, in our own
//! code: the confidence floor, the cost ceiling and the single step up.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::config::{Needs, RoutingConfig};
use super::{RouteContext, RuleScorer, Scorer, ScorerCost, Tier, TierScore, TierWeights};
use crate::routing::RoutingStore;

/// The model one tier would use, with the tier that picked it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub tier: Tier,
    pub model: String,
    /// Models to try, in order, when the provider of `model` cannot answer. The request is
    /// still priced as `model`.
    pub fallbacks: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct RoutePlan {
    pub target: Target,
    /// Where one escalation goes when the first answer fails the simple check.
    pub escalate_to: Option<Target>,
    /// `jev` or `rules`: the scorer whose weights were used.
    pub scored_by: &'static str,
    /// Why the hosted scorer was not used, when it was asked and failed.
    pub fallback_reason: Option<&'static str>,
    pub weights: TierWeights,
    pub confidence: f64,
    /// Confidence was below the floor, so the tier went up one.
    pub raised_for_confidence: bool,
    /// The cost ceiling pushed the tier down.
    pub capped_by_cost: bool,
    pub config_version: u64,
    /// Tokens the scorer spent at a paid service, to be billed with the request.
    pub scorer_cost: Option<ScorerCost>,
    /// Jev's weights were nudged by `jev.hint_bias` for the request's task hint.
    pub bias_applied: bool,
    /// What the conversation memory did: `new` (first request seen), `held` (kept the earlier
    /// tier), `promoted` (the scorer was clearly for a higher tier) or `pinned` (the client
    /// named the tier). Absent when the request had no session or stickiness is off.
    pub sticky: Option<&'static str>,
}

/// What the caller adds to a plan request besides the prompt facts.
#[derive(Clone, Copy, Default)]
pub struct PlanOptions<'a> {
    /// The client's `Idempotency-Key` (see [`Planner::plan`]).
    pub key: Option<&'a str>,
    /// Identifies the conversation: already scoped to the caller, never raw prompt text.
    pub session: Option<&'a str>,
    /// The tier the client asked for (`x-graphrt-pin-tier`). The scorer is not asked.
    pub pin: Option<Tier>,
    /// The request forces a tool call: whether a model takes that. Only such models are chosen,
    /// first among the tier's own models, else in the nearest tier that has one, up first, as for
    /// pictures. The tier a conversation is held at is the one chosen without it, so one request
    /// with a forced tool does not move the whole conversation.
    pub forced_tool: Option<&'a (dyn Fn(&str) -> bool + Sync)>,
}

impl std::fmt::Debug for PlanOptions<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlanOptions")
            .field("key", &self.key)
            .field("session", &self.session)
            .field("pin", &self.pin)
            .field("forced_tool", &self.forced_tool.is_some())
            .finish()
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the routing config has no model for tier {0}")]
pub struct NoModel(pub Tier);

/// How long the tier chosen for a client `Idempotency-Key` is remembered.
const DECISION_TTL: Duration = Duration::from_secs(3600);
/// Most keys remembered at once. When full, new keys are simply not remembered.
const DECISION_MAX: usize = 10_000;

pub struct Planner {
    store: Arc<RoutingStore>,
    rules: RuleScorer,
    hosted: Option<Arc<dyn Scorer>>,
    /// The tier first chosen for an idempotency key. A client that retries with the same key
    /// gets the same tier, whatever the scorer would say now, so the hold billing already knows
    /// is not contradicted (that would be a 409).
    decisions: Mutex<HashMap<String, (Instant, Tier)>>,
    /// The tier a conversation is on, with when it was last seen (see `StickinessConfig`).
    sessions: Mutex<HashMap<String, (Instant, Tier)>>,
}

impl Planner {
    pub fn new(store: Arc<RoutingStore>, hosted: Option<Arc<dyn Scorer>>) -> Self {
        Self {
            store,
            rules: RuleScorer,
            hosted,
            decisions: Mutex::new(HashMap::new()),
            sessions: Mutex::new(HashMap::new()),
        }
    }

    pub fn store(&self) -> &Arc<RoutingStore> {
        &self.store
    }

    /// The name of the virtual model (`graphrt-auto` by default).
    pub fn auto_model(&self) -> String {
        self.store.current().auto_model.clone()
    }

    /// True when the model name asks for routing.
    pub fn is_auto(&self, model: &str) -> bool {
        self.store.current().auto_model == model
    }

    /// Never fails because of a scorer: a hosted scorer that errs is replaced by the rules.
    ///
    /// `key` is the client's `Idempotency-Key`, if it sent one. A key seen before gets the tier
    /// it got the first time and the scorer is not asked again.
    pub async fn plan(
        &self,
        ctx: &RouteContext,
        max_output_tokens: u64,
        key: Option<&str>,
    ) -> Result<RoutePlan, NoModel> {
        self.plan_for(ctx, max_output_tokens, key, None).await
    }

    /// [`Planner::plan`] for a request with pictures: `serves` says whether a model can take
    /// them, and only such models are chosen. A tier with none is skipped for the nearest one
    /// that has one (up first), so a request with a screenshot never goes to a text only model.
    pub async fn plan_for(
        &self,
        ctx: &RouteContext,
        max_output_tokens: u64,
        key: Option<&str>,
        serves: Option<&(dyn Fn(&str) -> bool + Sync)>,
    ) -> Result<RoutePlan, NoModel> {
        let opts = PlanOptions {
            key,
            ..PlanOptions::default()
        };
        self.plan_with(ctx, max_output_tokens, serves, opts).await
    }

    /// [`Planner::plan_for`] with a conversation id and a tier the client may have pinned.
    pub async fn plan_with(
        &self,
        ctx: &RouteContext,
        max_output_tokens: u64,
        serves: Option<&(dyn Fn(&str) -> bool + Sync)>,
        opts: PlanOptions<'_>,
    ) -> Result<RoutePlan, NoModel> {
        let cfg = self.store.current();
        // Pictures decide the tier the conversation is held at. A forced tool only moves this
        // request (see `PlanOptions::forced_tool`).
        let held_needs = Needs {
            pictures: serves,
            forced_tool: None,
        };
        let needs = Needs {
            pictures: serves,
            forced_tool: opts.forced_tool,
        };
        let key = opts.key;
        let remembered = key.and_then(|k| self.remembered(k));
        let pinned = opts.pin.filter(|_| remembered.is_none());
        // Without the hosted scorer the rules are deterministic already (same hint, same tier).
        let sticky_on = cfg.stickiness.enabled
            && self.hosted.is_some()
            && pinned.is_none()
            && remembered.is_none();
        let session = opts.session.filter(|_| sticky_on);
        let held = session.and_then(|k| self.held(k, &cfg));
        let (mut score, scored_by, fallback_reason) = match &self.hosted {
            _ if remembered.is_some() || pinned.is_some() => (
                TierScore {
                    weights: TierWeights {
                        lite: 0.0,
                        standard: 0.0,
                        pro: 0.0,
                    },
                    confidence: 1.0,
                    cost: None,
                },
                if pinned.is_some() { "pinned" } else { "replay" },
                None,
            ),
            Some(hosted) => match hosted.score(ctx, &cfg).await {
                Ok(score) => (score, hosted.name(), None),
                Err(err) => (self.rules.score_now(ctx, &cfg), "rules", Some(err.code())),
            },
            None => (self.rules.score_now(ctx, &cfg), "rules", None),
        };

        // A nudge on Jev's weights for this task hint. Jev still decides; the confidence floor,
        // the cost ceiling and the escalation below apply as ever.
        let mut bias_applied = false;
        if scored_by == "jev"
            && remembered.is_none()
            && let Some(bias) = ctx.hint.as_ref().and_then(|h| cfg.jev.hint_bias.get(h))
        {
            score.weights = TierWeights {
                lite: score.weights.lite + bias.lite,
                standard: score.weights.standard + bias.standard,
                pro: score.weights.pro + bias.pro,
            };
            bias_applied = true;
        }

        let mut sticky = pinned.map(|_| "pinned");
        let mut tier = remembered
            .or(pinned)
            .unwrap_or_else(|| score.weights.best());
        if let Some(h) = held {
            // The conversation keeps its tier unless the scorer clearly wants a higher one.
            let clear = scored_by == "jev"
                && tier > h
                && score.weights.get(tier) >= cfg.stickiness.promote_weight
                && score.confidence >= cfg.jev.confidence_floor;
            if clear {
                sticky = Some("promoted");
            } else {
                tier = h;
                sticky = Some("held");
            }
        } else if session.is_some() {
            sticky = Some("new");
        }
        tier = nearest_serving(&cfg, tier, held_needs).ok_or(NoModel(tier))?;
        let mut raised = false;
        if scored_by == "jev"
            && sticky != Some("held")
            && sticky != Some("promoted")
            && score.confidence < cfg.jev.confidence_floor
            && let Some(up) = tier.up().and_then(|u| nearest_up(&cfg, u, held_needs))
        {
            tier = up;
            raised = true;
        }

        if let Some(k) = session {
            self.hold(k, tier, &cfg);
        }
        tier = nearest_serving(&cfg, tier, needs).ok_or(NoModel(tier))?;

        let mut capped = false;
        if let Some(ceiling) = cfg.max_request_cost_usd_micro {
            while let Some(down) = tier.down() {
                if worst_case(&cfg, tier, ctx.input_tokens, max_output_tokens, needs)? <= ceiling
                    || cfg.serving(down, needs).is_empty()
                {
                    break;
                }
                tier = down;
                capped = true;
            }
        }

        let escalate_to = if cfg.escalation.enabled && !capped {
            match tier.up() {
                Some(up)
                    if !cfg.serving(up, needs).is_empty()
                        && cfg.max_request_cost_usd_micro.is_none_or(|ceiling| {
                            worst_case(&cfg, up, ctx.input_tokens, max_output_tokens, needs)
                                .is_ok_and(|c| c <= ceiling)
                        }) =>
                {
                    Some(target(&cfg, up, needs)?)
                }
                _ => None,
            }
        } else {
            None
        };

        if let (Some(k), None) = (key, remembered) {
            self.remember(k, tier);
        }
        Ok(RoutePlan {
            target: target(&cfg, tier, needs)?,
            escalate_to,
            scored_by,
            fallback_reason,
            weights: score.weights,
            confidence: score.confidence,
            raised_for_confidence: raised,
            capped_by_cost: capped,
            config_version: cfg.version,
            scorer_cost: score.cost,
            bias_applied,
            sticky,
        })
    }
}

impl Planner {
    fn remembered(&self, key: &str) -> Option<Tier> {
        let map = self
            .decisions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        map.get(key)
            .filter(|(at, _)| at.elapsed() < DECISION_TTL)
            .map(|(_, tier)| *tier)
    }

    /// The tier a conversation is on, if it was seen within the time to live.
    fn held(&self, session: &str, cfg: &RoutingConfig) -> Option<Tier> {
        let ttl = Duration::from_secs(cfg.stickiness.ttl_secs);
        let map = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        map.get(session)
            .filter(|(at, _)| at.elapsed() < ttl)
            .map(|(_, tier)| *tier)
    }

    /// Notes the tier of a conversation and when it was seen. When the table is full, expired
    /// entries go first; if there is still no room a new conversation is simply not kept.
    fn hold(&self, session: &str, tier: Tier, cfg: &RoutingConfig) {
        let ttl = Duration::from_secs(cfg.stickiness.ttl_secs);
        let mut map = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        if map.len() >= DECISION_MAX && !map.contains_key(session) {
            map.retain(|_, (at, _)| at.elapsed() < ttl);
        }
        if map.len() < DECISION_MAX || map.contains_key(session) {
            map.insert(session.to_owned(), (Instant::now(), tier));
        }
    }

    fn remember(&self, key: &str, tier: Tier) {
        let mut map = self
            .decisions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if map.len() >= DECISION_MAX {
            map.retain(|_, (at, _)| at.elapsed() < DECISION_TTL);
        }
        if map.len() < DECISION_MAX {
            map.entry(key.to_owned()).or_insert((Instant::now(), tier));
        }
    }
}

/// The tier itself when it has a model that serves the request, else the nearest tier that
/// has one, up before down.
fn nearest_serving(cfg: &RoutingConfig, tier: Tier, needs: Needs<'_>) -> Option<Tier> {
    if !cfg.serving(tier, needs).is_empty() {
        return Some(tier);
    }
    nearest_up(cfg, tier, needs).or_else(|| {
        let mut t = tier;
        while let Some(down) = t.down() {
            if !cfg.serving(down, needs).is_empty() {
                return Some(down);
            }
            t = down;
        }
        None
    })
}

fn nearest_up(cfg: &RoutingConfig, mut tier: Tier, needs: Needs<'_>) -> Option<Tier> {
    loop {
        if !cfg.serving(tier, needs).is_empty() {
            return Some(tier);
        }
        tier = tier.up()?;
    }
}

fn target(cfg: &RoutingConfig, tier: Tier, needs: Needs<'_>) -> Result<Target, NoModel> {
    let models = cfg.serving(tier, needs);
    let (first, rest) = models.split_first().ok_or(NoModel(tier))?;
    Ok(Target {
        tier,
        model: first.0.to_owned(),
        fallbacks: rest.iter().map(|(n, _)| (*n).to_owned()).collect(),
    })
}

fn worst_case(
    cfg: &RoutingConfig,
    tier: Tier,
    input: u64,
    output: u64,
    needs: Needs<'_>,
) -> Result<u64, NoModel> {
    let models = cfg.serving(tier, needs);
    let (_, m) = models.first().ok_or(NoModel(tier))?;
    Ok(m.cost_usd_micro(input, output))
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;

    use super::*;
    use crate::provider::Registry;
    use crate::provider::anthropic::AnthropicProvider;
    use crate::routing::{ScorerError, TierScore};

    fn store(edit: impl FnOnce(&mut serde_json::Value)) -> Arc<RoutingStore> {
        let mut v: serde_json::Value =
            serde_json::from_str(include_str!("../../config/routing.default.json")).expect("json");
        edit(&mut v);
        let dir = std::env::temp_dir().join(format!("planner-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("routing.json");
        std::fs::write(&path, v.to_string()).expect("write");
        let registry = Registry::new()
            .with(Arc::new(
                AnthropicProvider::new("http://unused", None).expect("client"),
            ))
            .with(Arc::new(
                crate::provider::openai::OpenAiProvider::new("http://unused", None)
                    .expect("client"),
            ))
            .with(Arc::new(
                crate::provider::gemini::GeminiProvider::new("http://unused", None)
                    .expect("client"),
            ));
        Arc::new(RoutingStore::from_file(path, Arc::new(registry)).expect("valid config"))
    }

    struct Stub(Mutex<Option<Result<TierScore, ScorerError>>>);

    impl Stub {
        fn ok(weights: TierWeights, confidence: f64) -> Arc<dyn Scorer> {
            Arc::new(Self(Mutex::new(Some(Ok(TierScore {
                weights,
                confidence,
                cost: Some(ScorerCost {
                    provider: "typesafe",
                    model: "jev-test".into(),
                    input_tokens: 10,
                }),
            })))))
        }

        fn err(e: ScorerError) -> Arc<dyn Scorer> {
            Arc::new(Self(Mutex::new(Some(Err(e)))))
        }
    }

    #[async_trait]
    impl Scorer for Stub {
        fn name(&self) -> &'static str {
            "jev"
        }

        async fn score(
            &self,
            _: &RouteContext,
            _: &RoutingConfig,
        ) -> Result<TierScore, ScorerError> {
            self.0
                .lock()
                .expect("lock")
                .take()
                .unwrap_or(Err(ScorerError::Unavailable))
        }
    }

    fn ctx(hint: Option<&str>, input_tokens: u64) -> RouteContext {
        RouteContext {
            hint: hint.map(str::to_owned),
            input_tokens,
            wants_json: false,
            has_system: false,
            turns: 1,
            head: String::new(),
        }
    }

    fn w(lite: f64, standard: f64, pro: f64) -> TierWeights {
        TierWeights {
            lite,
            standard,
            pro,
        }
    }

    #[tokio::test]
    async fn rules_alone_route_by_hint_and_allow_one_step_up() {
        let p = Planner::new(store(|_| {}), None);
        let plan = p
            .plan(&ctx(Some("extract"), 100), 100, None)
            .await
            .expect("plan");
        assert_eq!(plan.target.tier, Tier::Lite);
        assert_eq!(plan.target.model, "gemini-3.5-flash-lite");
        assert_eq!(plan.target.fallbacks, vec!["claude-haiku-5-5"]);
        assert_eq!(plan.escalate_to.map(|t| t.tier), Some(Tier::Standard));
        assert_eq!((plan.scored_by, plan.fallback_reason), ("rules", None));
        let plan = p
            .plan(&ctx(Some("analyze"), 100), 100, None)
            .await
            .expect("plan");
        assert_eq!(plan.target.tier, Tier::Pro);
        assert!(plan.escalate_to.is_none(), "nothing above pro");
    }

    #[tokio::test]
    async fn jev_weights_pick_the_tier_and_its_cost_is_kept() {
        let p = Planner::new(store(|_| {}), Some(Stub::ok(w(0.1, 0.2, 0.7), 0.9)));
        let plan = p
            .plan(&ctx(Some("extract"), 100), 100, None)
            .await
            .expect("plan");
        assert_eq!(plan.target.tier, Tier::Pro, "jev, not the hint, decides");
        assert_eq!(plan.scored_by, "jev");
        assert_eq!(plan.scorer_cost.map(|c| c.input_tokens), Some(10));
    }

    #[tokio::test]
    async fn a_hint_bias_nudges_jevs_weights_but_jev_and_its_floor_still_decide() {
        let bias = |edit: &mut serde_json::Value| {
            edit["jev"] = serde_json::json!({"hint_bias": {"extract": {"lite": 0.3}}});
        };
        // Jev leans standard (0.5 vs 0.4); the nudge for this hint tips it to lite.
        let p = Planner::new(store(bias), Some(Stub::ok(w(0.4, 0.5, 0.1), 0.9)));
        let plan = p
            .plan(&ctx(Some("extract"), 100), 100, None)
            .await
            .expect("plan");
        assert_eq!((plan.target.tier, plan.bias_applied), (Tier::Lite, true));
        assert!((plan.weights.lite - 0.7).abs() < 1e-9);
        // Another hint, or none, is untouched.
        let p = Planner::new(store(bias), Some(Stub::ok(w(0.4, 0.5, 0.1), 0.9)));
        let plan = p
            .plan(&ctx(Some("code"), 100), 100, None)
            .await
            .expect("plan");
        assert_eq!(
            (plan.target.tier, plan.bias_applied),
            (Tier::Standard, false)
        );
        // A nudge does not beat a clear Jev answer.
        let p = Planner::new(store(bias), Some(Stub::ok(w(0.0, 0.1, 0.9), 0.9)));
        let plan = p
            .plan(&ctx(Some("extract"), 100), 100, None)
            .await
            .expect("plan");
        assert_eq!(plan.target.tier, Tier::Pro);
        // Jev unsure: the tier still goes up one from where the nudge put it.
        let p = Planner::new(store(bias), Some(Stub::ok(w(0.4, 0.5, 0.1), 0.2)));
        let plan = p
            .plan(&ctx(Some("extract"), 100), 100, None)
            .await
            .expect("plan");
        assert_eq!(
            (plan.target.tier, plan.raised_for_confidence),
            (Tier::Standard, true)
        );
        // The rules alone (no Jev) have their own hint rule and ignore the nudge.
        let p = Planner::new(store(bias), None);
        let plan = p
            .plan(&ctx(Some("extract"), 100), 100, None)
            .await
            .expect("plan");
        assert!(!plan.bias_applied);
    }

    #[test]
    fn a_bias_outside_the_range_or_for_a_bad_hint_is_refused() {
        let v = |edit: &dyn Fn(&mut serde_json::Value)| {
            let mut v: serde_json::Value =
                serde_json::from_str(include_str!("../../config/routing.default.json"))
                    .expect("json");
            edit(&mut v);
            RoutingConfig::parse(&v.to_string()).expect("parses")
        };
        let registry = {
            use crate::provider::Registry;
            Registry::new()
                .with(Arc::new(
                    AnthropicProvider::new("http://unused", None).expect("client"),
                ))
                .with(Arc::new(
                    crate::provider::openai::OpenAiProvider::new("http://unused", None)
                        .expect("client"),
                ))
                .with(Arc::new(
                    crate::provider::gemini::GeminiProvider::new("http://unused", None)
                        .expect("client"),
                ))
        };
        let too_big =
            v(&|c| c["jev"] = serde_json::json!({"hint_bias": {"extract": {"lite": 1.5}}}));
        assert!(too_big.validate(&registry).is_err());
        let bad_name =
            v(&|c| c["jev"] = serde_json::json!({"hint_bias": {"Bad Hint!": {"lite": 0.2}}}));
        assert!(bad_name.validate(&registry).is_err());
        let fine =
            v(&|c| c["jev"] = serde_json::json!({"hint_bias": {" Extract ": {"lite": 0.2}}}));
        assert!(fine.validate(&registry).is_ok());
        assert!(fine.jev.hint_bias.contains_key("extract"));
    }

    #[tokio::test]
    async fn low_confidence_goes_up_one_tier() {
        let p = Planner::new(store(|_| {}), Some(Stub::ok(w(0.6, 0.3, 0.1), 0.59)));
        let plan = p.plan(&ctx(None, 100), 100, None).await.expect("plan");
        assert_eq!(plan.target.tier, Tier::Standard);
        assert!(plan.raised_for_confidence);
        // At the floor it stays.
        let p = Planner::new(store(|_| {}), Some(Stub::ok(w(0.6, 0.3, 0.1), 0.6)));
        let plan = p.plan(&ctx(None, 100), 100, None).await.expect("plan");
        assert_eq!(plan.target.tier, Tier::Lite);
        // Pro cannot go up.
        let p = Planner::new(store(|_| {}), Some(Stub::ok(w(0.0, 0.1, 0.9), 0.1)));
        let plan = p.plan(&ctx(None, 100), 100, None).await.expect("plan");
        assert_eq!(plan.target.tier, Tier::Pro);
    }

    #[tokio::test]
    async fn every_scorer_failure_falls_back_to_rules_with_its_cause() {
        for e in [
            ScorerError::Timeout,
            ScorerError::RateLimited,
            ScorerError::QuotaExceeded,
            ScorerError::Overloaded,
            ScorerError::Unavailable,
            ScorerError::BadResponse,
        ] {
            let p = Planner::new(store(|_| {}), Some(Stub::err(e)));
            let plan = p
                .plan(&ctx(Some("extract"), 100), 100, None)
                .await
                .expect("plan");
            assert_eq!(plan.target.tier, Tier::Lite, "the rules answered");
            assert_eq!(
                (plan.scored_by, plan.fallback_reason),
                ("rules", Some(e.code()))
            );
            assert!(plan.scorer_cost.is_none(), "no jev line to bill");
        }
    }

    #[tokio::test]
    async fn the_cost_ceiling_steps_the_tier_down_and_blocks_escalation() {
        // Worst case at opus for 100k in and 8k out is $0.56 (560,000 micro USD), at sonnet
        // $0.28, at haiku $0.014.
        let cap = |c: u64| {
            move |v: &mut serde_json::Value| v["max_request_cost_usd_micro"] = serde_json::json!(c)
        };
        let big = ctx(Some("analyze"), 100_000);
        let p = Planner::new(store(cap(300_000)), None);
        let plan = p.plan(&big, 8_000, None).await.expect("plan");
        assert_eq!(plan.target.tier, Tier::Standard);
        assert!(plan.capped_by_cost);
        assert!(plan.escalate_to.is_none());
        let p = Planner::new(store(cap(100_000)), None);
        let plan = p.plan(&big, 8_000, None).await.expect("plan");
        assert_eq!(plan.target.tier, Tier::Lite, "down as far as it takes");
        // Room for the tier but not for its escalation.
        let p = Planner::new(store(cap(300_000)), None);
        let plan = p
            .plan(&ctx(Some("code"), 100_000), 8_000, None)
            .await
            .expect("plan");
        assert_eq!(plan.target.tier, Tier::Standard);
        assert!(plan.escalate_to.is_none(), "pro is above the ceiling");
    }

    #[tokio::test]
    async fn escalation_can_be_switched_off() {
        let p = Planner::new(
            store(|v| v["escalation"] = serde_json::json!({"enabled": false})),
            None,
        );
        let plan = p
            .plan(&ctx(Some("extract"), 10), 10, None)
            .await
            .expect("plan");
        assert!(plan.escalate_to.is_none());
    }

    /// Plans `n` requests of one conversation, each with the scorer answering the next weights.
    async fn conversation(
        edit: impl FnOnce(&mut serde_json::Value),
        answers: &[(TierWeights, f64)],
    ) -> Vec<RoutePlan> {
        struct Seq(Mutex<std::collections::VecDeque<(TierWeights, f64)>>);
        #[async_trait]
        impl Scorer for Seq {
            fn name(&self) -> &'static str {
                "jev"
            }
            async fn score(
                &self,
                _: &RouteContext,
                _: &RoutingConfig,
            ) -> Result<TierScore, ScorerError> {
                let (weights, confidence) = self
                    .0
                    .lock()
                    .expect("lock")
                    .pop_front()
                    .ok_or(ScorerError::Unavailable)?;
                Ok(TierScore {
                    weights,
                    confidence,
                    cost: None,
                })
            }
        }
        let scorer: Arc<dyn Scorer> = Arc::new(Seq(Mutex::new(answers.iter().copied().collect())));
        let p = Planner::new(store(edit), Some(scorer));
        let mut plans = Vec::new();
        for _ in answers {
            let opts = PlanOptions {
                session: Some("conv-1"),
                ..PlanOptions::default()
            };
            plans.push(
                p.plan_with(&ctx(None, 100), 100, None, opts)
                    .await
                    .expect("plan"),
            );
        }
        plans
    }

    fn tiers(plans: &[RoutePlan]) -> Vec<Tier> {
        plans.iter().map(|p| p.target.tier).collect()
    }

    #[tokio::test]
    async fn the_round_16_pattern_no_longer_flaps_in_one_conversation() {
        // What Jev said for the five builder calls of round 16 (weights and confidence from
        // the production log): pro, standard, pro, standard, standard.
        let answers = [
            (w(0.0, 0.11, 0.89), 0.83),
            (w(0.26, 0.73, 0.01), 0.60),
            (w(0.01, 0.28, 0.71), 0.56),
            (w(0.13, 0.85, 0.02), 0.77),
            (w(0.01, 0.78, 0.21), 0.67),
        ];
        let plans = conversation(|_| {}, &answers).await;
        assert_eq!(tiers(&plans), vec![Tier::Pro; 5], "{:?}", tiers(&plans));
        assert_eq!(plans[0].sticky, Some("new"));
        assert!(plans[1..].iter().all(|p| p.sticky == Some("held")));
        // The same without stickiness is the flapping that was measured.
        let off = conversation(
            |v| v["stickiness"] = serde_json::json!({"enabled": false}),
            &answers,
        )
        .await;
        assert_eq!(
            tiers(&off),
            vec![
                Tier::Pro,
                Tier::Standard,
                Tier::Pro,
                Tier::Standard,
                Tier::Standard
            ]
        );
        assert!(off.iter().all(|p| p.sticky.is_none()));
    }

    #[tokio::test]
    async fn a_conversation_starting_standard_stays_standard_on_a_vague_pro_lean() {
        let answers = [
            (w(0.1, 0.8, 0.1), 0.9),
            (w(0.0, 0.29, 0.71), 0.9),
            (w(0.3, 0.6, 0.1), 0.9),
        ];
        let plans = conversation(|_| {}, &answers).await;
        assert_eq!(tiers(&plans), vec![Tier::Standard; 3]);
    }

    #[tokio::test]
    async fn a_clear_and_confident_harder_signal_moves_the_conversation_up_for_good() {
        let answers = [
            (w(0.1, 0.8, 0.1), 0.9),
            (w(0.0, 0.05, 0.95), 0.9),
            (w(0.1, 0.8, 0.1), 0.9),
        ];
        let plans = conversation(|_| {}, &answers).await;
        assert_eq!(tiers(&plans), vec![Tier::Standard, Tier::Pro, Tier::Pro]);
        assert_eq!(plans[1].sticky, Some("promoted"));
        // Clear but unsure is not enough.
        let plans = conversation(
            |_| {},
            &[(w(0.1, 0.8, 0.1), 0.9), (w(0.0, 0.05, 0.95), 0.3)],
        )
        .await;
        assert_eq!(tiers(&plans), vec![Tier::Standard, Tier::Standard]);
    }

    #[tokio::test]
    async fn conversations_do_not_share_a_tier_and_an_unknown_one_is_scored_fresh() {
        let p = Planner::new(store(|_| {}), Some(Stub::ok(w(0.0, 0.1, 0.9), 0.9)));
        let a = PlanOptions {
            session: Some("a"),
            ..PlanOptions::default()
        };
        assert_eq!(
            p.plan_with(&ctx(None, 1), 1, None, a)
                .await
                .expect("plan")
                .target
                .tier,
            Tier::Pro
        );
        let p2 = Planner::new(store(|_| {}), Some(Stub::ok(w(0.9, 0.1, 0.0), 0.9)));
        let b = PlanOptions {
            session: Some("b"),
            ..PlanOptions::default()
        };
        assert_eq!(
            p2.plan_with(&ctx(None, 1), 1, None, b)
                .await
                .expect("plan")
                .target
                .tier,
            Tier::Lite
        );
    }

    #[tokio::test]
    async fn a_tier_pinned_by_the_client_skips_the_scorer_and_is_kept() {
        // The stub would be used up by a scorer call; a pinned request must not make one.
        let p = Planner::new(store(|_| {}), Some(Stub::err(ScorerError::Unavailable)));
        let pin = PlanOptions {
            pin: Some(Tier::Pro),
            session: Some("s"),
            ..PlanOptions::default()
        };
        let plan = p
            .plan_with(&ctx(None, 10), 10, None, pin)
            .await
            .expect("plan");
        assert_eq!(plan.target.tier, Tier::Pro);
        assert_eq!(
            (plan.scored_by, plan.fallback_reason, plan.sticky),
            ("pinned", None, Some("pinned"))
        );
        // A pin does not become the conversation's tier: the next request without one is scored.
        let next = PlanOptions {
            session: Some("s"),
            ..PlanOptions::default()
        };
        let plan = p
            .plan_with(&ctx(Some("extract"), 10), 10, None, next)
            .await
            .expect("plan");
        assert_eq!(plan.target.tier, Tier::Lite);
        assert_eq!(plan.sticky, Some("new"));
    }

    #[test]
    fn stickiness_settings_out_of_range_are_refused() {
        let registry = Registry::new();
        for bad in [
            serde_json::json!({"promote_weight": 1.5}),
            serde_json::json!({"ttl_secs": 0}),
        ] {
            let mut v: serde_json::Value =
                serde_json::from_str(include_str!("../../config/routing.default.json"))
                    .expect("json");
            v["stickiness"] = bad;
            let cfg = RoutingConfig::parse(&v.to_string()).expect("parses");
            assert!(cfg.validate(&registry).is_err());
        }
    }

    #[tokio::test]
    async fn only_the_auto_name_asks_for_routing() {
        let p = Planner::new(store(|_| {}), None);
        assert!(p.is_auto("graphrt-auto"));
        assert!(!p.is_auto("claude-haiku-5-5"));
    }
}
