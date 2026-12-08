//! Rough token counting for the hold. The hold has to be a safe upper bound, because the real
//! charge comes from the provider's own usage report and what the hold did not cover may never
//! be collected (the wallet runs dry in between).

use crate::provider::NormalizedRequest;

/// Characters / 4, times 1.2, plus a few tokens per message for the chat framing. For routing and
/// for the fallback charge when the provider reported no usage. A hold uses [`hold_input_tokens`].
pub fn input_tokens(req: &NormalizedRequest) -> u64 {
    chars_to_tokens(input_chars(req)).saturating_add(framing_tokens(req))
}

/// Characters of everything sent to the model.
fn input_chars(req: &NormalizedRequest) -> u64 {
    // Tool definitions, the calls made so far and their results are all sent to the model
    // every turn, so they count like text.
    let tool_chars = req.tools.iter().map(|t| {
        t.name.chars().count()
            + t.description.as_deref().map_or(0, |d| d.chars().count())
            + t.parameters.to_string().chars().count()
    });
    let message_chars = req.messages.iter().map(|m| {
        m.text.chars().count()
            + m.tool_calls
                .iter()
                .map(|c| c.name.chars().count() + c.arguments.chars().count())
                .sum::<usize>()
            + m.tool_results
                .iter()
                .map(|r| r.content.chars().count())
                .sum::<usize>()
    });
    req.system
        .iter()
        .map(|s| s.chars().count())
        .chain(message_chars)
        .chain(tool_chars)
        .map(|n| u64::try_from(n).unwrap_or(u64::MAX))
        .fold(0, u64::saturating_add)
}

/// A few tokens per message for the chat framing.
fn framing_tokens(req: &NormalizedRequest) -> u64 {
    u64::try_from(req.messages.len())
        .unwrap_or(u64::MAX)
        .saturating_mul(4)
        .saturating_add(3)
}

/// Tokens for a number of characters: chars / 4 * 1.2 = chars * 3 / 10, rounded up. A safe upper
/// bound, also used to estimate a prompt that has not run yet.
pub fn chars_to_tokens(chars: u64) -> u64 {
    chars.saturating_mul(3).div_ceil(10)
}

/// Tokens per character a hold assumes, in tenths. Dense text (code, JSON, base64, CJK) runs
/// above the 0,3 of [`chars_to_tokens`], up to about 1 for CJK; 0,5 covers everything but the
/// worst CJK, and the 20 percent buffer on top ([`HOLD_BUFFER_PERCENT`]) most of the rest.
const HOLD_TOKENS_PER_CHAR_TENTHS: u64 = 5;

/// Extra room added on top of the hold's input estimate.
const HOLD_BUFFER_PERCENT: u64 = 20;

/// Input tokens to reserve in a hold: characters * 0,5 plus the chat framing, then 20 percent
/// more. Deliberately above [`input_tokens`]: an unused part of the hold is released at commit,
/// while a hold that is too small leaves part of the real charge uncollected.
pub fn hold_input_tokens(req: &NormalizedRequest) -> u64 {
    let chars = input_chars(req);
    let body = chars
        .saturating_mul(HOLD_TOKENS_PER_CHAR_TENTHS)
        .div_ceil(10);
    let base = body.saturating_add(framing_tokens(req));
    base.saturating_add(base.saturating_mul(HOLD_BUFFER_PERCENT).div_ceil(100))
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
                .map(|t| NormMessage::text(Role::User, *t))
                .collect(),
            max_tokens: 10,
            temperature: None,
            top_p: None,
            stop: Vec::new(),
            tools: Vec::new(),
            tool_choice: None,
            parallel_tool_calls: None,
            seed: None,
            reasoning_effort: None,
            response_format: None,
            cache: Default::default(),
        }
    }

    #[test]
    fn tool_definitions_calls_and_results_count_toward_the_hold() {
        use crate::provider::{ToolCall, ToolDef, ToolResult};
        let mut r = req(&["hi"]);
        let base = input_tokens(&r);
        r.tools.push(ToolDef {
            name: "get_weather".into(),
            description: Some("Weather of a city".into()),
            parameters: serde_json::json!({"type": "object", "properties": {"city": {"type": "string"}}}),
        });
        let with_tool = input_tokens(&r);
        assert!(with_tool > base + 10, "{with_tool} vs {base}");
        let mut m = NormMessage::text(Role::Assistant, "");
        m.tool_calls.push(ToolCall {
            id: "c".into(),
            name: "get_weather".into(),
            arguments: "x".repeat(400),
        });
        r.messages.push(m);
        let mut res = NormMessage::text(Role::User, "");
        res.tool_results.push(ToolResult {
            call_id: "c".into(),
            name: "get_weather".into(),
            content: "y".repeat(400),
        });
        r.messages.push(res);
        assert!(input_tokens(&r) > with_tool + 200);
    }

    #[test]
    fn counts_characters_not_bytes() {
        // 100 two byte characters count as 100 characters.
        let text = "\u{e9}".repeat(100);
        assert_eq!(input_tokens(&req(&[&text])), 30 + 4 + 3);
    }

    #[test]
    fn hold_covers_dense_text_that_the_plain_estimate_misses() {
        // 1000 CJK characters are about 700 to 1000 tokens; the plain estimate says 300.
        let text = "\u{4e2d}".repeat(1000);
        let r = req(&[&text]);
        let hold = hold_input_tokens(&r);
        assert!(input_tokens(&r) < 400);
        assert!(hold >= 600, "hold {hold} is below 0,5 tokens per character");
        // Code and JSON at 0,45 tokens per character stay under the hold.
        let json = "{\"a\":[1,2,3],\"b\":null}".repeat(100);
        let chars = json.chars().count() as f64;
        let r = req(&[&json]);
        assert!(hold_input_tokens(&r) as f64 >= chars * 0.45);
        assert!(hold_input_tokens(&r) > input_tokens(&r));
    }

    #[test]
    fn hold_is_half_a_token_per_character_plus_framing_plus_twenty_percent() {
        // 1000 chars: 500 + framing 7 = 507, +20% (rounded up) = 507 + 102 = 609.
        let r = req(&[&"a".repeat(1000)]);
        assert_eq!(hold_input_tokens(&r), 609);
        assert_eq!(hold_input_tokens(&req(&[""])), 7 + 2);
    }

    #[test]
    fn hold_estimate_does_not_overflow() {
        let r = req(&["x"]);
        assert!(hold_input_tokens(&r) > 0);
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
