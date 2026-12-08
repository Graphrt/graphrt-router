//! Rough token counting for the hold. It only has to be a safe upper bound, because the real
//! charge comes from the provider's own usage report.

use crate::provider::NormalizedRequest;

/// Characters / 4, times 1.2, plus a few tokens per message for the chat framing.
pub fn input_tokens(req: &NormalizedRequest) -> u64 {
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
    let chars: u64 = req
        .system
        .iter()
        .map(|s| s.chars().count())
        .chain(message_chars)
        .chain(tool_chars)
        .map(|n| u64::try_from(n).unwrap_or(u64::MAX))
        .fold(0, u64::saturating_add);
    let body = chars_to_tokens(chars);
    let framing = u64::try_from(req.messages.len())
        .unwrap_or(u64::MAX)
        .saturating_mul(4)
        .saturating_add(3);
    body.saturating_add(framing)
}

/// Tokens for a number of characters: chars / 4 * 1.2 = chars * 3 / 10, rounded up. A safe upper
/// bound, also used to estimate a prompt that has not run yet.
pub fn chars_to_tokens(chars: u64) -> u64 {
    chars.saturating_mul(3).div_ceil(10)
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
