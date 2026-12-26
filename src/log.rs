//! The one request log line. It carries metadata only: ids, model, token counts, latency,
//! outcome. No message text, no answer text, no keys. Request types print sizes in `Debug`,
//! so nothing else in the crate can leak text by accident either.
//!
//! Catalyst HQ reads these lines with Logs Insights (`fields.owner`, `fields.outcome`,
//! `fields.source`, ...). A field may be added, never renamed or removed.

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

/// How a request is paid, as the `paid_with` field of its line says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaidWith {
    /// The wallet's credit and the router's (or a platform) key.
    Credit,
    /// The provider key the owner stored in the console (hosted BYOK).
    StoredKey,
    /// The provider key the caller sent with the call (`x-graphrt-provider-key`).
    HeaderKey,
}

impl PaidWith {
    /// From what the request brought: a key in the header wins over a stored one.
    pub fn of(header_key: bool, stored_key: bool) -> Self {
        if header_key {
            Self::HeaderKey
        } else if stored_key {
            Self::StoredKey
        } else {
            Self::Credit
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Credit => "credit",
            Self::StoredKey => "stored_key",
            Self::HeaderKey => "header_key",
        }
    }

    /// Paid with a provider key of the caller's own (BYOK).
    pub const fn is_own_key(self) -> bool {
        !matches!(self, Self::Credit)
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

/// What the `model` field says on a `model_not_found` line. The name the caller sent is not
/// written: nothing served it, and it is free text that can hold anything the caller typed.
pub const MODEL_NOT_SERVED: &str = "not_served";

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
    /// Which product the request came from, the same word billing is told (`UsageSource`).
    pub source: Option<&'a str>,
    /// How the request is paid. `None` while that is not known yet (a `/v1/messages` request
    /// refused before its payer was worked out).
    pub paid_with: Option<PaidWith>,
    /// The id of the caller's `grt_` key (from billing's `keys/verify`). Never the key itself.
    pub api_key_id: Option<&'a str>,
    /// The agent run the request belongs to (`x-graphrt-run-id`).
    pub run_id: Option<&'a str>,
    /// The HTTP status the caller got. 200 for a stream that started, whatever happened later.
    pub http_status: u16,
    /// `ROUTER_LOG_BYOK_OWNER`: the ids that lead to the owner may be on a line that is not paid
    /// with credit.
    pub byok_owner_logged: bool,
}

impl RequestLog<'_> {
    /// The ids that point to the owner (`api_key_id`, `run_id`). A line known to be paid with
    /// credit carries them (billing has its owner anyway). Any other line, paid with the
    /// caller's own key or whose payer is not known yet (a `/v1/messages` request refused before
    /// it was worked out), carries them only with `ROUTER_LOG_BYOK_OWNER` on and its owner named.
    /// Off, they are left out of every such line, also one that names its owner for a reason
    /// older than the switch (a team a service names, the wallet of a stored key on
    /// `/v1/messages`).
    fn may_link_owner(&self) -> bool {
        self.paid_with == Some(PaidWith::Credit) || (self.byok_owner_logged && self.owner.is_some())
    }

    pub fn emit(&self) {
        let latency_ms = u64::try_from(self.latency.as_millis()).unwrap_or(u64::MAX);
        let linked = self.may_link_owner();
        let api_key_id = self.api_key_id.filter(|_| linked);
        // A service chooses its run ids, so one could be an email: it gets the owner's treatment.
        let run_id = self.run_id.filter(|_| linked).map(loggable_id);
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
            source = self.source,
            paid_with = self.paid_with.map(PaidWith::as_str),
            api_key_id,
            run_id = run_id.as_deref(),
            http_status = self.http_status,
            "request done"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{PaidWith, RequestLog, loggable_id};
    use crate::provider::Usage;
    use std::time::Duration;

    fn line(byok: bool, owner: Option<&str>, switch: bool) -> RequestLog<'_> {
        RequestLog {
            request_id: "req_1",
            provider: "anthropic",
            model: "claude-haiku-5-5",
            owner,
            actor: owner,
            stream: false,
            byok,
            outcome: "ok",
            error_code: None,
            usage: Usage::default(),
            usage_estimated: false,
            latency: Duration::ZERO,
            reasoning_effort: None,
            first_token_ms: None,
            thinking_started_ms: None,
            request_first_token_ms: None,
            route: None,
            platform_key: None,
            source: Some("api_key"),
            paid_with: Some(PaidWith::of(byok, false)),
            api_key_id: Some("6f1c0b7e-0000-4000-8000-000000000001"),
            run_id: Some("run_1"),
            http_status: 200,
            byok_owner_logged: switch,
        }
    }

    #[test]
    fn ids_that_lead_to_the_owner_are_on_an_own_key_line_only_with_the_switch_on() {
        for switch in [false, true] {
            assert!(
                line(false, None, switch).may_link_owner(),
                "credit: billing has the owner anyway"
            );
            assert!(line(false, Some("acct_1"), switch).may_link_owner());
            assert_eq!(
                line(true, Some("acct_1"), switch).may_link_owner(),
                switch,
                "own key, owner named: only with the switch on"
            );
            assert!(
                !line(true, None, switch).may_link_owner(),
                "own key, nobody named"
            );
            for owner in [None, Some("acct_1")] {
                let unknown = RequestLog {
                    paid_with: None,
                    ..line(false, owner, switch)
                };
                assert_eq!(
                    unknown.may_link_owner(),
                    switch && owner.is_some(),
                    "payer not known yet: treated as an own key"
                );
            }
        }
    }

    #[test]
    fn paid_with_words() {
        assert_eq!(PaidWith::of(true, true).as_str(), "header_key");
        assert_eq!(PaidWith::of(false, true).as_str(), "stored_key");
        assert_eq!(PaidWith::of(false, false).as_str(), "credit");
        assert!(PaidWith::StoredKey.is_own_key() && !PaidWith::Credit.is_own_key());
    }

    #[test]
    fn an_email_is_never_logged_and_an_opaque_id_is() {
        assert_eq!(loggable_id("acct_01H"), "acct_01H");
        assert_eq!(loggable_id("ws_team-1"), "ws_team-1");
        assert_eq!(loggable_id("orang@kantor.co.id"), "[email-redacted]");
        assert_eq!(loggable_id("a@b"), "[email-redacted]");
    }
}
