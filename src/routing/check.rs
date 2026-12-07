//! The simple check a cheap model's answer has to pass. It is mechanical on purpose: no model
//! judges the answer. A failure is what triggers the one escalation to the next tier.

use crate::provider::{FinishReason, NormalizedResponse};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckFailure {
    /// No text at all, or only whitespace.
    Empty,
    /// The model declined to answer.
    Refused,
    /// The client asked for JSON and the text is not JSON.
    InvalidJson,
}

impl CheckFailure {
    pub fn code(self) -> &'static str {
        match self {
            CheckFailure::Empty => "empty_answer",
            CheckFailure::Refused => "refused",
            CheckFailure::InvalidJson => "invalid_json",
        }
    }
}

/// `None` means the answer passes.
pub fn simple_check(resp: &NormalizedResponse, wants_json: bool) -> Option<CheckFailure> {
    if resp.finish == FinishReason::ContentFilter {
        return Some(CheckFailure::Refused);
    }
    // An answer that is tool calls is a whole answer: no text is expected, and the client
    // (not the router) runs the tools. It is never redone one tier up, so a tool the model
    // asked for is asked for once.
    if !resp.tool_calls.is_empty() {
        return None;
    }
    if resp.text.trim().is_empty() {
        return Some(CheckFailure::Empty);
    }
    if wants_json && !is_json(&resp.text) {
        return Some(CheckFailure::InvalidJson);
    }
    None
}

/// JSON, allowing for the markdown fence models like to put around it.
fn is_json(text: &str) -> bool {
    let t = text.trim();
    let inner = t
        .strip_prefix("```json")
        .or_else(|| t.strip_prefix("```"))
        .and_then(|rest| rest.trim_end().strip_suffix("```"))
        .unwrap_or(t);
    serde_json::from_str::<serde_json::Value>(inner.trim()).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::Usage;

    fn resp(text: &str, finish: FinishReason) -> NormalizedResponse {
        NormalizedResponse {
            id: "x".into(),
            model: "m".into(),
            text: text.into(),
            tool_calls: Vec::new(),
            finish,
            usage: Usage::default(),
        }
    }

    #[test]
    fn tool_calls_are_a_whole_answer_even_without_text_or_json() {
        use crate::provider::ToolCall;
        let mut r = resp("", FinishReason::ToolCalls);
        r.tool_calls.push(ToolCall {
            id: "c".into(),
            name: "f".into(),
            arguments: "{}".into(),
        });
        assert_eq!(simple_check(&r, false), None);
        assert_eq!(simple_check(&r, true), None);
        // A refusal is still a refusal.
        r.finish = FinishReason::ContentFilter;
        assert_eq!(simple_check(&r, false), Some(CheckFailure::Refused));
    }

    #[test]
    fn a_plain_answer_passes() {
        assert_eq!(simple_check(&resp("hi", FinishReason::Stop), false), None);
        // Cut off by max_tokens is not a failure by itself.
        assert_eq!(simple_check(&resp("hi", FinishReason::Length), false), None);
    }

    #[test]
    fn empty_and_refused_fail() {
        assert_eq!(
            simple_check(&resp("  \n", FinishReason::Stop), false),
            Some(CheckFailure::Empty)
        );
        assert_eq!(
            simple_check(&resp("I cannot", FinishReason::ContentFilter), false),
            Some(CheckFailure::Refused)
        );
    }

    #[test]
    fn json_is_only_checked_when_asked_for() {
        let r = resp("not json", FinishReason::Stop);
        assert_eq!(simple_check(&r, false), None);
        assert_eq!(simple_check(&r, true), Some(CheckFailure::InvalidJson));
        assert_eq!(
            simple_check(&resp("{\"a\": 1}", FinishReason::Stop), true),
            None
        );
        assert_eq!(
            simple_check(&resp("```json\n{\"a\": 1}\n```", FinishReason::Stop), true),
            None
        );
        assert_eq!(
            simple_check(&resp("{\"a\": ", FinishReason::Length), true),
            Some(CheckFailure::InvalidJson)
        );
    }
}
