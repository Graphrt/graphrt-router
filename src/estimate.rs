//! Rough token counting for the hold. It only has to be a safe upper bound, because the real
//! charge comes from the provider's own usage report.

use crate::provider::NormalizedRequest;

/// Characters / 4, times 1.2, plus a few tokens per message for the chat framing.
pub fn input_tokens(req: &NormalizedRequest) -> u64 {
    let chars: u64 = req
        .system
        .iter()
        .map(|s| s.chars().count())
        .chain(req.messages.iter().map(|m| m.text.chars().count()))
        .map(|n| u64::try_from(n).unwrap_or(u64::MAX))
        .fold(0, u64::saturating_add);
    // chars / 4 * 1.2 = chars * 3 / 10, rounded up.
    let body = chars.saturating_mul(3).div_ceil(10);
    let framing = u64::try_from(req.messages.len())
        .unwrap_or(u64::MAX)
        .saturating_mul(4)
        .saturating_add(3);
    body.saturating_add(framing)
}

/// Tokens in text the router itself counted (used only when the provider gave no usage).
pub fn text_tokens(chars: u64) -> u64 {
    chars.div_ceil(4)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{NormMessage, Role};

    fn req(texts: &[&str]) -> NormalizedRequest {
        NormalizedRequest {
            model: "m".into(),
            system: None,
            messages: texts
                .iter()
                .map(|t| NormMessage {
                    role: Role::User,
                    text: (*t).to_owned(),
                })
                .collect(),
            max_tokens: 10,
            temperature: None,
            top_p: None,
            stop: Vec::new(),
        }
    }

    #[test]
    fn counts_characters_not_bytes() {
        // 100 two byte characters count as 100 characters.
        let text = "\u{e9}".repeat(100);
        assert_eq!(input_tokens(&req(&[&text])), 30 + 4 + 3);
    }

    #[test]
    fn is_at_least_the_framing_for_an_empty_prompt() {
        assert_eq!(input_tokens(&req(&[""])), 7);
    }

    #[test]
    fn text_tokens_round_up() {
        assert_eq!(text_tokens(0), 0);
        assert_eq!(text_tokens(1), 1);
        assert_eq!(text_tokens(5), 2);
    }
}
