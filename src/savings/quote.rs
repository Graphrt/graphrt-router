//! `POST /v1/estimate`: the cost of a run before it runs.
//!
//! Two ways to say what the run will do. A **recording** of an earlier run (`graphrt run
//! --record`) holds the tokens each model call really used, so it gives the best figure. Without
//! one the caller lists the model calls (`calls`) with their prompt size and output limit, and the
//! figure is a range from a tenth of the output limit to all of it.

use serde::{Deserialize, Serialize};

use super::cost::{
    CostError, DEFAULT_MAX_OUTPUT, Money, Pricer, Source, Span, TokenSpan, price_span,
    span_from_limits, span_from_usage,
};
use super::recording::{ModelCall, Recording, RecordingError, Tokens};
use crate::estimate::chars_to_tokens;

/// More declared calls than this in one request are refused.
pub const MAX_DECLARED: usize = 500;
/// A node that repeats (a loop) may count at most this many times.
pub const MAX_COUNT: u32 = 10_000;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EstimateRequest {
    /// The calls of the run, when there is no recording.
    #[serde(default)]
    pub calls: Option<Vec<DeclaredCall>>,
    /// The text of a recording (JSON Lines).
    #[serde(default)]
    pub recording: Option<String>,
    /// Price the calls of the recording as if this model made them (ignored with `calls`).
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeclaredCall {
    #[serde(default)]
    pub node: Option<String>,
    pub model: String,
    /// Tokens of the prompt, when known. Else `prompt_chars`.
    #[serde(default)]
    pub input_tokens: Option<u64>,
    #[serde(default)]
    pub prompt_chars: Option<u64>,
    /// The output limit of the node. Default 1024.
    #[serde(default)]
    pub max_output_tokens: Option<u64>,
    /// How many times the node runs in one run. Default 1.
    #[serde(default)]
    pub count: Option<u32>,
}

#[derive(Debug, thiserror::Error)]
pub enum QuoteError {
    #[error("send either `calls` or `recording`")]
    NeedOne,
    #[error("`calls` must name at least one call and at most {MAX_DECLARED}")]
    CallCount,
    #[error("a call needs `input_tokens` or `prompt_chars`")]
    NoInput,
    #[error("`count` must be between 1 and {MAX_COUNT}")]
    BadCount,
    #[error("the recording has no model calls")]
    NoModelCalls,
    #[error(transparent)]
    Recording(#[from] RecordingError),
    #[error(transparent)]
    Cost(#[from] CostError),
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct CallEstimate {
    pub node: String,
    pub model: String,
    pub count: u32,
    pub source: Source,
    /// Tokens of one call.
    pub input_tokens: Span<u64>,
    pub output_tokens: Span<u64>,
    /// Cost of all `count` calls.
    pub cost: Span<Money>,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct Estimate {
    /// `recording` or `declared`.
    pub basis: &'static str,
    /// Rupiah per dollar times 1,000,000, buffer included: the rate billing charges at.
    pub idr_per_usd_micro: u64,
    pub calls: Vec<CallEstimate>,
    pub total: Span<Money>,
    pub notes: Vec<&'static str>,
}

pub fn estimate(pricer: &Pricer<'_>, req: &EstimateRequest) -> Result<Estimate, QuoteError> {
    let (basis, calls) = match (&req.calls, &req.recording) {
        (Some(_), Some(_)) | (None, None) => return Err(QuoteError::NeedOne),
        (Some(declared), None) => {
            if declared.is_empty() || declared.len() > MAX_DECLARED {
                return Err(QuoteError::CallCount);
            }
            ("declared", declared_calls(pricer, declared)?)
        }
        (None, Some(text)) => {
            let rec = Recording::parse(text)?;
            if rec.calls.is_empty() {
                return Err(QuoteError::NoModelCalls);
            }
            (
                "recording",
                recorded_calls(pricer, &rec.calls, req.model.as_deref())?,
            )
        }
    };
    let total = calls.iter().fold(Span::default(), |acc: Span<Money>, c| {
        acc.saturating_add(c.cost)
    });
    Ok(Estimate {
        basis,
        idr_per_usd_micro: pricer.idr_per_usd_micro(),
        calls,
        total,
        notes: vec![
            "an estimate at the router's price table; the charge comes from billing and the provider's usage report",
            "low to high is the range the real cost can land in, expected is the middle guess",
        ],
    })
}

fn declared_calls(
    pricer: &Pricer<'_>,
    declared: &[DeclaredCall],
) -> Result<Vec<CallEstimate>, QuoteError> {
    declared
        .iter()
        .enumerate()
        .map(|(i, d)| {
            let count = d.count.unwrap_or(1);
            if !(1..=MAX_COUNT).contains(&count) {
                return Err(QuoteError::BadCount);
            }
            let max_out = d.max_output_tokens.unwrap_or(DEFAULT_MAX_OUTPUT);
            let (tokens, source) = match (d.input_tokens, d.prompt_chars) {
                (Some(t), _) => (span_from_limits(t, false, max_out), Source::Declared),
                (None, Some(c)) => (
                    span_from_limits(chars_to_tokens(c), true, max_out),
                    Source::PromptSize,
                ),
                (None, None) => return Err(QuoteError::NoInput),
            };
            line(
                pricer,
                d.node.clone().unwrap_or_else(|| format!("call-{}", i + 1)),
                &d.model,
                count,
                source,
                tokens,
            )
        })
        .collect()
}

fn recorded_calls(
    pricer: &Pricer<'_>,
    calls: &[ModelCall],
    as_model: Option<&str>,
) -> Result<Vec<CallEstimate>, QuoteError> {
    calls
        .iter()
        .map(|c| {
            let model = as_model.unwrap_or(&c.model);
            let (tokens, source) = match c.usage {
                Some(u) => (span_from_usage(u, c.max_tokens), Source::RecordedUsage),
                None => (
                    span_from_limits(
                        chars_to_tokens(c.input_chars),
                        true,
                        c.max_tokens.unwrap_or(DEFAULT_MAX_OUTPUT),
                    ),
                    Source::PromptSize,
                ),
            };
            line(pricer, c.label(), model, 1, source, tokens)
        })
        .collect()
}

fn line(
    pricer: &Pricer<'_>,
    node: String,
    model: &str,
    count: u32,
    source: Source,
    tokens: TokenSpan,
) -> Result<CallEstimate, QuoteError> {
    let one = price_span(pricer, model, tokens)?;
    let times = |m: Money| Money {
        usd_micro: m.usd_micro.saturating_mul(u64::from(count)),
        idr: m.idr.saturating_mul(u64::from(count)),
    };
    Ok(CallEstimate {
        node,
        model: model.to_owned(),
        count,
        source,
        input_tokens: tokens.input,
        output_tokens: tokens.output,
        cost: Span {
            low: times(one.low),
            expected: times(one.expected),
            high: times(one.high),
        },
    })
}

/// Tokens a call used in the recording, or the guess from its prompt size.
pub fn usage_or_guess(c: &ModelCall) -> Tokens {
    c.usage.unwrap_or(Tokens {
        input: chars_to_tokens(c.input_chars),
        output: c.max_tokens.unwrap_or(DEFAULT_MAX_OUTPUT) * 4 / 10,
    })
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use crate::savings::cost::tests::config;
    use crate::savings::recording::tests::{header, model_line};

    fn declared(model: &str, chars: u64, max_out: u64) -> EstimateRequest {
        EstimateRequest {
            calls: Some(vec![DeclaredCall {
                node: Some("summarize".into()),
                model: model.into(),
                input_tokens: None,
                prompt_chars: Some(chars),
                max_output_tokens: Some(max_out),
                count: Some(3),
            }]),
            recording: None,
            model: None,
        }
    }

    #[test]
    fn declared_calls_give_a_range_times_the_count() {
        let cfg = config();
        let p = Pricer::new(&cfg);
        let one = estimate(&p, &declared("mid", 4000, 500)).expect("estimates");
        assert_eq!(one.basis, "declared");
        let c = &one.calls[0];
        assert_eq!((c.count, c.source), (3, Source::PromptSize));
        assert_eq!(c.input_tokens.high, 1200);
        assert!(c.cost.low.idr < c.cost.expected.idr && c.cost.expected.idr < c.cost.high.idr);
        assert_eq!(one.total, c.cost);
    }

    #[test]
    fn a_recording_is_priced_from_the_tokens_it_used_and_can_be_priced_as_another_model() {
        let cfg = config();
        let p = Pricer::new(&cfg);
        let text = [
            header(),
            model_line(1, "a", "big", "p", "x", (1000, 100)),
            model_line(2, "b", "big", "p", "x", (2000, 200)),
        ]
        .join("\n");
        let req = |model: Option<&str>| EstimateRequest {
            calls: None,
            recording: Some(text.clone()),
            model: model.map(str::to_owned),
        };
        let real = estimate(&p, &req(None)).expect("estimates");
        assert_eq!(real.basis, "recording");
        assert_eq!(real.calls.len(), 2);
        assert_eq!(real.calls[0].source, Source::RecordedUsage);
        assert_eq!(real.calls[1].input_tokens.expected, 2000);
        let cheap = estimate(&p, &req(Some("small"))).expect("estimates");
        assert!(
            cheap.total.expected.idr * 10 < real.total.expected.idr,
            "{cheap:?} {real:?}"
        );
    }

    #[test]
    fn bad_requests_are_refused_with_a_reason() {
        let cfg = config();
        let p = Pricer::new(&cfg);
        let none = EstimateRequest {
            calls: None,
            recording: None,
            model: None,
        };
        assert!(matches!(estimate(&p, &none), Err(QuoteError::NeedOne)));
        assert!(matches!(
            estimate(&p, &declared("nope", 10, 10)),
            Err(QuoteError::Cost(CostError::NotPriced(_)))
        ));
        let mut no_input = declared("mid", 10, 10);
        if let Some(c) = no_input.calls.as_mut().and_then(|c| c.first_mut()) {
            c.prompt_chars = None;
        }
        assert!(matches!(estimate(&p, &no_input), Err(QuoteError::NoInput)));
        let mut zero = declared("mid", 10, 10);
        if let Some(c) = zero.calls.as_mut().and_then(|c| c.first_mut()) {
            c.count = Some(0);
        }
        assert!(matches!(estimate(&p, &zero), Err(QuoteError::BadCount)));
        let empty_rec = EstimateRequest {
            calls: None,
            recording: Some(header()),
            model: None,
        };
        assert!(matches!(
            estimate(&p, &empty_rec),
            Err(QuoteError::NoModelCalls)
        ));
    }
}
