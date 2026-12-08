//! What a call costs a customer, in US dollars and rupiah, with a range.
//!
//! The price of a model comes from the routing configuration (provider price per million
//! tokens). Billing sells at `provider cost / cost share` (see `PricingGuard`), so the same
//! formula gives the sell price here. This is an estimate: the charge always comes from
//! billing's own price book and the provider's usage report.

use serde::Serialize;
use thiserror::Error;

use crate::routing::RoutingConfig;
use crate::routing::config::ModelEntry;
use crate::savings::recording::Tokens;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum CostError {
    #[error("model {0} has no price in the routing configuration")]
    NotPriced(String),
    #[error("the pricing configuration cannot give a sell price")]
    NoSellPrice,
}

/// Money in the two units the console shows. `usd_micro` is millionths of a dollar and `idr` is
/// whole rupiah, rounded up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct Money {
    pub usd_micro: u64,
    pub idr: u64,
}

impl Money {
    pub fn saturating_add(self, o: Money) -> Money {
        Money {
            usd_micro: self.usd_micro.saturating_add(o.usd_micro),
            idr: self.idr.saturating_add(o.idr),
        }
    }

    pub fn saturating_sub(self, o: Money) -> Money {
        Money {
            usd_micro: self.usd_micro.saturating_sub(o.usd_micro),
            idr: self.idr.saturating_sub(o.idr),
        }
    }
}

/// A figure with the range it can land in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct Span<T> {
    pub low: T,
    pub expected: T,
    pub high: T,
}

impl Span<Money> {
    pub fn saturating_add(self, o: Self) -> Self {
        Span {
            low: self.low.saturating_add(o.low),
            expected: self.expected.saturating_add(o.expected),
            high: self.high.saturating_add(o.high),
        }
    }
}

/// Prices a call from the routing configuration.
#[derive(Debug, Clone, Copy)]
pub struct Pricer<'a> {
    cfg: &'a RoutingConfig,
}

impl<'a> Pricer<'a> {
    pub fn new(cfg: &'a RoutingConfig) -> Self {
        Self { cfg }
    }

    /// The configured entry for a model. A `provider/model` name is read as `model`.
    pub fn entry(&self, model: &str) -> Result<(&'a str, &'a ModelEntry), CostError> {
        let bare = model.rsplit_once('/').map_or(model, |(_, m)| m);
        [model, bare]
            .into_iter()
            .find_map(|name| self.cfg.models.get_key_value(name))
            .map(|(k, v)| (k.as_str(), v))
            .ok_or_else(|| CostError::NotPriced(model.to_owned()))
    }

    /// What the customer pays for these tokens on this model.
    pub fn money(&self, model: &str, tokens: Tokens) -> Result<Money, CostError> {
        let (_, entry) = self.entry(model)?;
        let provider = entry.cost_usd_micro(tokens.input, tokens.output);
        let guard = &self.cfg.pricing_guard;
        let share = guard.cost_share_bp().ok_or(CostError::NoSellPrice)?;
        let sell = u64::try_from((u128::from(provider) * 10_000).div_ceil(u128::from(share)))
            .unwrap_or(u64::MAX);
        let fx = guard
            .effective_idr_per_usd_micro()
            .ok_or(CostError::NoSellPrice)?;
        // micro USD x (IDR per USD x 10^6) / 10^12 = IDR
        let idr = u64::try_from((u128::from(sell) * u128::from(fx)).div_ceil(1_000_000_000_000))
            .unwrap_or(u64::MAX);
        Ok(Money {
            usd_micro: sell,
            idr,
        })
    }

    /// Blended price of a model per call of these tokens, to order models by cost.
    pub fn price_of(&self, model: &str, tokens: Tokens) -> Result<u64, CostError> {
        let (_, entry) = self.entry(model)?;
        Ok(entry.cost_usd_micro(tokens.input, tokens.output))
    }

    /// The rate in use (buffer included) as rupiah per dollar times 1,000,000.
    pub fn idr_per_usd_micro(&self) -> u64 {
        self.cfg
            .pricing_guard
            .effective_idr_per_usd_micro()
            .unwrap_or(0)
    }
}

/// Tokens of one call with the range they may land in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct TokenSpan {
    pub input: Span<u64>,
    pub output: Span<u64>,
}

/// Where the token figures of a call come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// The provider's usage report in an earlier recorded run.
    RecordedUsage,
    /// The caller gave the input tokens and the output limit.
    Declared,
    /// Worked out from the size of the prompt (characters) and the output limit.
    PromptSize,
}

/// Output the caller did not limit is guessed at this many tokens.
pub const DEFAULT_MAX_OUTPUT: u64 = 1_024;

fn pct(n: u64, p: u64) -> u64 {
    n.saturating_mul(p).div_ceil(100)
}

/// From a recorded run: the figure itself, with room for a different answer next time. The
/// output limit of the call, when recorded, caps the high end.
pub fn span_from_usage(usage: Tokens, max_tokens: Option<u64>) -> TokenSpan {
    let out_high = pct(usage.output, 150);
    TokenSpan {
        input: Span {
            low: pct(usage.input, 80),
            expected: usage.input,
            high: pct(usage.input, 120),
        },
        output: Span {
            low: pct(usage.output, 50),
            expected: usage.output,
            high: max_tokens.map_or(out_high, |m| out_high.min(m.max(usage.output))),
        },
    }
}

/// With no earlier run: input is given (or counted from the prompt), and the output is anything
/// from a tenth of the limit to all of it, with 40% as the middle guess.
pub fn span_from_limits(input: u64, input_is_upper_bound: bool, max_output: u64) -> TokenSpan {
    TokenSpan {
        input: Span {
            low: if input_is_upper_bound {
                pct(input, 70)
            } else {
                input
            },
            expected: if input_is_upper_bound {
                pct(input, 85)
            } else {
                input
            },
            high: input,
        },
        output: Span {
            low: pct(max_output, 10),
            expected: pct(max_output, 40),
            high: max_output,
        },
    }
}

/// Price each end of a token range.
pub fn price_span(p: &Pricer<'_>, model: &str, t: TokenSpan) -> Result<Span<Money>, CostError> {
    Ok(Span {
        low: p.money(
            model,
            Tokens {
                input: t.input.low,
                output: t.output.low,
            },
        )?,
        expected: p.money(
            model,
            Tokens {
                input: t.input.expected,
                output: t.output.expected,
            },
        )?,
        high: p.money(
            model,
            Tokens {
                input: t.input.high,
                output: t.output.high,
            },
        )?,
    })
}

#[cfg(test)]
#[allow(clippy::expect_used)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    pub fn config() -> RoutingConfig {
        let price = |i: u64, o: u64| json!({"provider": "mock", "input_usd_micro_per_mtok": i, "output_usd_micro_per_mtok": o});
        let text = json!({
            "version": 1,
            "models": {
                "big": price(4_000_000, 20_000_000),
                "mid": price(2_000_000, 10_000_000),
                "small": price(100_000, 500_000),
            },
            "tiers": {
                "lite": {"models": ["small"]},
                "standard": {"models": ["mid"]},
                "pro": {"models": ["big"]},
            },
            "pricing_guard": {"idr_per_usd_micro": 16_000_000_000_u64, "fx_buffer_bp": 0},
        })
        .to_string();
        RoutingConfig::parse(&text).expect("config parses")
    }

    #[test]
    fn sell_price_is_provider_cost_over_the_cost_share() {
        let cfg = config();
        let p = Pricer::new(&cfg);
        // 1M input tokens of `mid` cost 2_000_000 micro USD; the cost share is 5859 bp.
        let m = p
            .money(
                "mid",
                Tokens {
                    input: 1_000_000,
                    output: 0,
                },
            )
            .expect("priced");
        assert_eq!(m.usd_micro, (2_000_000_u64 * 10_000).div_ceil(5_859));
        // Rupiah: sell price in USD times the rate, rounded up.
        assert_eq!(m.idr, (m.usd_micro * 16_000).div_ceil(1_000_000));
    }

    #[test]
    fn a_provider_prefix_is_ignored_and_an_unknown_model_is_refused() {
        let cfg = config();
        let p = Pricer::new(&cfg);
        assert!(
            p.money(
                "openai/small",
                Tokens {
                    input: 10,
                    output: 10
                }
            )
            .is_ok()
        );
        assert_eq!(
            p.money("nope", Tokens::default()),
            Err(CostError::NotPriced("nope".into()))
        );
    }

    #[test]
    fn recorded_usage_gives_a_range_around_the_figure_capped_by_the_limit() {
        let s = span_from_usage(
            Tokens {
                input: 1000,
                output: 100,
            },
            Some(120),
        );
        assert_eq!(
            (s.input.low, s.input.expected, s.input.high),
            (800, 1000, 1200)
        );
        assert_eq!(
            (s.output.low, s.output.expected, s.output.high),
            (50, 100, 120)
        );
    }

    #[test]
    fn limits_without_a_recording_span_a_tenth_to_all_of_the_output() {
        let s = span_from_limits(1000, true, 500);
        assert_eq!(
            (s.input.low, s.input.expected, s.input.high),
            (700, 850, 1000)
        );
        assert_eq!(
            (s.output.low, s.output.expected, s.output.high),
            (50, 200, 500)
        );
        let given = span_from_limits(1000, false, 500);
        assert_eq!((given.input.low, given.input.high), (1000, 1000));
    }

    #[test]
    fn priced_span_is_ordered() {
        let cfg = config();
        let p = Pricer::new(&cfg);
        let s = price_span(&p, "big", span_from_limits(2000, true, 800)).expect("priced");
        assert!(s.low.idr <= s.expected.idr && s.expected.idr <= s.high.idr);
        assert!(s.high.idr > 0);
    }
}
