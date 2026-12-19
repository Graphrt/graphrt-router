//! The one request log line. It carries metadata only: ids, model, token counts, latency,
//! outcome. No message text, no answer text, no keys. Request types print sizes in `Debug`,
//! so nothing else in the crate can leak text by accident either.

use std::borrow::Cow;
use std::time::Duration;

use crate::provider::Usage;

/// What an owner or actor id looks like in a log line. Ids are opaque (`acct_...`), but a
/// caller with a service token chooses them, and one may send an email address. An email
/// is personal data, so it never reaches the log: it is replaced, the rest passes as it is.
pub fn loggable_id(id: &str) -> Cow<'_, str> {
    if id.contains('@') {
        Cow::Borrowed("[email-redacted]")
    } else {
        Cow::Borrowed(id)
    }
}

/// How a routed request was decided. Codes and numbers only.
#[derive(Debug, Clone)]
pub struct RouteInfo {
    pub tier: &'static str,
    /// `jev` or `rules`.
    pub scored_by: &'static str,
    /// Why the hosted scorer did not answer, when it was asked.
    pub fallback_reason: Option<&'static str>,
    pub raised_for_confidence: bool,
    /// `jev.hint_bias` nudged Jev's weights for the task hint.
    pub hint_bias: bool,
    pub capped_by_cost: bool,
    /// Why the answer was sent up one tier, when it was.
    pub escalation: Option<&'static str>,
    pub config_version: u64,
    /// Tokens the hosted scorer was sent.
    pub scorer_input_tokens: u64,
    /// What the scorer said: one number per tier (bigger fits better) and how sure it was, 0 to 1.
    /// Numbers only, never text. Zero for a replayed decision.
    pub weight_lite: f64,
    pub weight_standard: f64,
    pub weight_pro: f64,
    pub confidence: f64,
    /// How far down the tier's list the answer came from. 0 is the first choice.
    pub fallback_hops: usize,
    /// Why the providers before the one that answered were passed over, comma separated.
    pub passed_over: Option<String>,
    /// What tier stickiness did: `new`, `held`, `promoted` or `pinned`.
    pub sticky: Option<&'static str>,
}

pub struct RequestLog<'a> {
    pub request_id: &'a str,
    pub provider: &'a str,
    pub model: &'a str,
    pub owner: Option<&'a str>,
    pub actor: Option<&'a str>,
    pub stream: bool,
    pub byok: bool,
    pub outcome: &'a str,
    pub error_code: Option<&'a str>,
    pub usage: Usage,
    pub usage_estimated: bool,
    pub latency: Duration,
    /// `reasoning_effort` the caller asked for (`none`, `minimal`, `low`, `medium`, `high`),
    /// before it is put in the words of the provider. Absent when the caller sent none.
    pub reasoning_effort: Option<&'a str>,
    /// A stream only: from the moment the provider that answered was asked to its first token
    /// (text, a tool call, or the end of an empty answer).
    pub first_token_ms: Option<u64>,
    /// A stream whose model said it was reasoning before that token: when it said so.
    pub thinking_started_ms: Option<u64>,
    /// A stream only: from the arrival of the request to that first token. The providers that
    /// were passed over first are in this one, so it is what the caller waited.
    pub request_first_token_ms: Option<u64>,
    pub route: Option<&'a RouteInfo>,
    /// The id of the platform key the provider was called with (`platform_keys.rs`). Never the
    /// key itself.
    pub platform_key: Option<&'a str>,
}

impl RequestLog<'_> {
    pub fn emit(&self) {
        let latency_ms = u64::try_from(self.latency.as_millis()).unwrap_or(u64::MAX);
        tracing::info!(
            target: "graphrt_router::request",
            request_id = self.request_id,
            provider = self.provider,
            model = self.model,
            owner = self.owner.map(loggable_id).as_deref(),
            actor = self.actor.map(loggable_id).as_deref(),
            stream = self.stream,
            byok = self.byok,
            outcome = self.outcome,
            error_code = self.error_code,
            input_tokens = self.usage.input,
            output_tokens = self.usage.output,
            cache_read_tokens = self.usage.cache_read,
            cache_write_tokens = self.usage.cache_write,
            reasoning_tokens = self.usage.reasoning,
            usage_estimated = self.usage_estimated,
            latency_ms,
            reasoning_effort = self.reasoning_effort,
            first_token_ms = self.first_token_ms,
            thinking_started_ms = self.thinking_started_ms,
            request_first_token_ms = self.request_first_token_ms,
            tier = self.route.map(|r| r.tier),
            scored_by = self.route.map(|r| r.scored_by),
            route_fallback = self.route.and_then(|r| r.fallback_reason),
            tier_raised = self.route.map(|r| r.raised_for_confidence),
            hint_bias = self.route.map(|r| r.hint_bias),
            cost_capped = self.route.map(|r| r.capped_by_cost),
            escalation = self.route.and_then(|r| r.escalation),
            routing_version = self.route.map(|r| r.config_version),
            scorer_input_tokens = self.route.map(|r| r.scorer_input_tokens),
            weight_lite = self.route.map(|r| r.weight_lite),
            weight_standard = self.route.map(|r| r.weight_standard),
            weight_pro = self.route.map(|r| r.weight_pro),
            score_confidence = self.route.map(|r| r.confidence),
            fallback_hops = self.route.map(|r| r.fallback_hops),
            passed_over = self.route.and_then(|r| r.passed_over.as_deref()),
            sticky = self.route.and_then(|r| r.sticky),
            platform_key_id = self.platform_key,
            "request done"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::loggable_id;

    #[test]
    fn an_email_is_never_logged_and_an_opaque_id_is() {
        assert_eq!(loggable_id("acct_01H"), "acct_01H");
        assert_eq!(loggable_id("ws_team-1"), "ws_team-1");
        assert_eq!(loggable_id("orang@kantor.co.id"), "[email-redacted]");
        assert_eq!(loggable_id("a@b"), "[email-redacted]");
    }
}
