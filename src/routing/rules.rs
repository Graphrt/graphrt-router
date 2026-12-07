//! The offline scorer. It looks at the task hint, the size of the input and a few words at the
//! start of the last user message. It makes no call, so it cannot fail, and it is the answer
//! whenever the hosted scorer is missing or unwell.

use async_trait::async_trait;

use super::config::RoutingConfig;
use super::{RouteContext, Scorer, ScorerError, Tier, TierScore, TierWeights};

#[derive(Debug, Clone, Copy, Default)]
pub struct RuleScorer;

impl RuleScorer {
    /// The tier the rules pick. Not async and not fallible, so the planner can call it
    /// directly when the hosted scorer fails.
    pub fn tier(&self, ctx: &RouteContext, config: &RoutingConfig) -> Tier {
        let rules = &config.rules;
        let hinted = ctx
            .hint
            .as_deref()
            .and_then(|h| rules.hints.get(h).copied());
        let mut tier = match hinted {
            Some(t) => t,
            None => from_keywords(&ctx.head, config).unwrap_or(rules.default_tier),
        };
        // A model that is meant for small jobs is not given a big input.
        if tier == Tier::Lite && ctx.input_tokens > rules.lite_max_input_tokens {
            tier = Tier::Standard;
        }
        tier
    }

    pub fn score_now(&self, ctx: &RouteContext, config: &RoutingConfig) -> TierScore {
        let tier = self.tier(ctx, config);
        let w = |t: Tier| if t == tier { 1.0 } else { 0.0 };
        TierScore {
            weights: TierWeights {
                lite: w(Tier::Lite),
                standard: w(Tier::Standard),
                pro: w(Tier::Pro),
            },
            confidence: 1.0,
            cost: None,
        }
    }
}

fn from_keywords(head: &str, config: &RoutingConfig) -> Option<Tier> {
    let text = head.to_lowercase();
    let k = &config.rules.keywords;
    let hit = |words: &[String]| {
        words
            .iter()
            .any(|w| !w.is_empty() && text.contains(w.as_str()))
    };
    if hit(&k.pro) {
        Some(Tier::Pro)
    } else if hit(&k.lite) {
        Some(Tier::Lite)
    } else {
        None
    }
}

#[async_trait]
impl Scorer for RuleScorer {
    fn name(&self) -> &'static str {
        "rules"
    }

    async fn score(
        &self,
        ctx: &RouteContext,
        config: &RoutingConfig,
    ) -> Result<TierScore, ScorerError> {
        Ok(self.score_now(ctx, config))
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    fn config() -> RoutingConfig {
        RoutingConfig::parse(include_str!("../../config/routing.default.json"))
            .expect("default config parses")
    }

    fn ctx(hint: Option<&str>, input_tokens: u64, head: &str) -> RouteContext {
        RouteContext {
            hint: hint.map(str::to_owned),
            input_tokens,
            wants_json: false,
            has_system: false,
            turns: 1,
            head: head.to_owned(),
        }
    }

    fn tier(hint: Option<&str>, input_tokens: u64, head: &str) -> Tier {
        RuleScorer.tier(&ctx(hint, input_tokens, head), &config())
    }

    #[test]
    fn the_hint_decides_first() {
        assert_eq!(tier(Some("extract"), 100, "anything"), Tier::Lite);
        assert_eq!(tier(Some("summarize"), 100, "anything"), Tier::Lite);
        assert_eq!(tier(Some("code"), 100, "anything"), Tier::Standard);
        assert_eq!(tier(Some("analyze"), 100, "anything"), Tier::Pro);
        // The hint wins over a keyword that points the other way.
        assert_eq!(
            tier(Some("analyze"), 100, "please translate this"),
            Tier::Pro
        );
    }

    #[test]
    fn keywords_decide_when_there_is_no_hint_or_an_unknown_one() {
        assert_eq!(tier(None, 100, "Translate this to French"), Tier::Lite);
        assert_eq!(tier(Some("mystery"), 100, "Find the ROOT CAUSE"), Tier::Pro);
        // A pro word beats a lite word.
        assert_eq!(
            tier(None, 100, "summarize the architecture of this service"),
            Tier::Pro
        );
    }

    #[test]
    fn no_signal_gets_the_default_tier() {
        assert_eq!(tier(None, 100, "hello"), Tier::Standard);
    }

    #[test]
    fn a_big_input_is_not_left_on_lite() {
        assert_eq!(tier(Some("extract"), 8_000, "x"), Tier::Lite);
        assert_eq!(tier(Some("extract"), 8_001, "x"), Tier::Standard);
        // Bigger input never lowers a tier.
        assert_eq!(tier(Some("analyze"), 90_000, "x"), Tier::Pro);
    }

    #[test]
    fn weights_are_a_clear_vote_with_full_confidence() {
        let s = RuleScorer.score_now(&ctx(Some("analyze"), 10, ""), &config());
        assert_eq!(s.weights.best(), Tier::Pro);
        assert!((s.confidence - 1.0).abs() < f64::EPSILON);
        assert!(s.cost.is_none());
    }
}
