//! What each Claude model accepts of the sampling fields and of a forced tool choice. Shared by
//! the chat completions adapter (`anthropic.rs`) and the Messages passthrough (`messages.rs`).
//!
//! Sources, read on 30 December 2026:
//!
//! - Sampling: the table "Sampling parameters" of
//!   platform.claude.com/docs/en/build-with-claude/thinking/reference/configuration. With
//!   `anthropic-version: 2023-06-01`, Claude 4.7 and later (and Claude Mythos Preview) take only
//!   `temperature` 1 or `top_p` 0.99 and no `top_k`. Claude Opus 4.5, Haiku 4.5, Opus 4.6 and
//!   Sonnet 4.6 without thinking take any value, but never `temperature` and `top_p` together,
//!   "even at the defaults". With thinking on they take only `temperature` 1, a `top_p` of 0.95
//!   to 1 and no `top_k`. The rule here does not read the thinking field (chat completions never
//!   turns thinking on for these models), so on `/v1/messages` such a request still gets
//!   Anthropic's 400. Anything else is a 400. With the newer API version `2026-10-21` no model takes
//!   any of the three.
//! - Forced tool: "Define tools" on platform.claude.com/docs/en/agents-and-tools/tool-use/
//!   define-tools. Claude Opus 5.5 and 5.6, Sonnet 5.5 and 5.6, Fable 5.1 and 5.2 and Mythos 5.1
//!   and 5.2 answer 400 to `tool_choice` `any` and `tool`, whatever the thinking settings. Other
//!   models accept it.
//!
//! A model name is `claude-<family>-<major>[-<minor>][-<date>]`. The Claude 3 names
//! (`claude-3-5-sonnet-...`) and Claude 1, 2 and Instant start with the number or the old name.

/// What a model takes of `temperature`, `top_p` and `top_k`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sampling {
    /// Any of them, together too: Claude 3 and Claude 4.0 and 4.1.
    Any,
    /// `temperature` or `top_p`, not both (`top_k` goes with either): Claude 4.5 and 4.6. When
    /// both come, the temperature is kept and `top_p` is left out.
    NotBoth,
    /// None of them: Claude 4.7 and later, Fable, Mythos, and every Claude the router does not
    /// know. Their only accepted values are the defaults, so leaving the fields out asks the
    /// same of the model. A new model is assumed to keep the rule of the newest ones, so the
    /// next release cannot bring the 400 back.
    Refused,
}

/// Whether a model takes a forced tool choice (`required` or a named function, `any` or `tool`
/// at Anthropic).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForcedTool {
    Takes,
    /// One of the models Anthropic names as refusing it.
    Refuses,
    /// A Claude newer than the newest the router knows of its family, or a family it does not
    /// know. Routing does not pick it for a forced tool (the newest ones refuse it). A caller who
    /// names it gets Anthropic's own answer: the router does not refuse what it cannot know.
    Unknown,
}

/// The API version the router itself sends to Anthropic.
pub const API_VERSION: &str = "2023-06-01";

/// The family and the version of a Claude model name, as `("opus", 5, 5)`. `None` for a name
/// that has no version after the family, the Claude 3 names among them.
fn parse(model: &str) -> Option<(&str, u32, u32)> {
    let mut parts = model.strip_prefix("claude-")?.split('-');
    let family = parts.next()?;
    let major = parts.next()?.parse::<u32>().ok()?;
    // A date (`20250514`) right after the major means there is no minor.
    let minor = parts
        .next()
        .filter(|p| p.len() <= 2)
        .and_then(|p| p.parse::<u32>().ok())
        .unwrap_or(0);
    Some((family, major, minor))
}

/// Claude 1, 2, Instant and 3: their names start with the number or with `instant`.
fn is_old_name(model: &str) -> bool {
    let rest = model.strip_prefix("claude-").unwrap_or(model);
    rest.starts_with("instant") || rest.starts_with(|c: char| c.is_ascii_digit())
}

#[must_use]
pub fn sampling(model: &str) -> Sampling {
    if is_old_name(model) {
        return Sampling::Any;
    }
    match parse(model) {
        Some(("opus" | "sonnet" | "haiku", major, minor)) => match (major, minor) {
            (..=3, _) | (4, 0..=4) => Sampling::Any,
            (4, 5 | 6) => Sampling::NotBoth,
            _ => Sampling::Refused,
        },
        // Fable and Mythos are all 5 and later, Mythos Preview is named in the table, and an
        // unknown family or name is assumed to be as new as the newest.
        _ => Sampling::Refused,
    }
}

#[must_use]
pub fn forced_tool(model: &str) -> ForcedTool {
    if is_old_name(model) || model == "claude-mythos-preview" {
        return ForcedTool::Takes;
    }
    let Some((family, major, minor)) = parse(model) else {
        return ForcedTool::Unknown;
    };
    // The newest model of each family the router knows. Above it, nothing is known.
    let newest = match family {
        "opus" | "sonnet" => (5, 6),
        "haiku" => (5, 5),
        "fable" | "mythos" => (5, 2),
        _ => return ForcedTool::Unknown,
    };
    if (major, minor) > newest {
        return ForcedTool::Unknown;
    }
    let refuses = match family {
        "opus" | "sonnet" => major == 5 && matches!(minor, 5 | 6),
        "fable" | "mythos" => major == 5 && matches!(minor, 1 | 2),
        _ => false,
    };
    if refuses {
        ForcedTool::Refuses
    } else {
        ForcedTool::Takes
    }
}

/// The first API version in which no model takes any sampling field.
const NO_SAMPLING_SINCE: &str = "2026-10-21";

/// The sampling rule for a request sent with this `anthropic-version` (a date, `YYYY-MM-DD`). From
/// `2026-10-21` on, a later unknown version included, no model takes any. Before it the per model
/// rule of `2023-06-01` applies.
#[must_use]
pub fn sampling_for(model: &str, version: &str) -> Sampling {
    if version >= NO_SAMPLING_SINCE {
        Sampling::Refused
    } else {
        sampling(model)
    }
}

/// Removes from an Anthropic request body what `rule` does not take. Returns whether anything
/// was removed, so a body that needs nothing can go on byte for byte.
pub fn strip_sampling(
    body: &mut serde_json::Map<String, serde_json::Value>,
    rule: Sampling,
) -> bool {
    match rule {
        Sampling::Any => false,
        Sampling::NotBoth => body.contains_key("temperature") && body.remove("top_p").is_some(),
        Sampling::Refused => {
            let mut removed = false;
            for field in ["temperature", "top_p", "top_k"] {
                removed |= body.remove(field).is_some();
            }
            removed
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn claude_4_7_and_later_and_every_unknown_claude_refuse_sampling() {
        for model in [
            "claude-opus-4-7",
            "claude-opus-4-8",
            "claude-opus-5",
            "claude-opus-5-5",
            "claude-opus-5-6",
            "claude-sonnet-5",
            "claude-sonnet-5-5",
            "claude-sonnet-5-6",
            "claude-haiku-5-5",
            "claude-fable-5",
            "claude-fable-5-2",
            "claude-mythos-5-1",
            "claude-mythos-preview",
            // Not known yet.
            "claude-opus-6",
            "claude-sonnet-5-7",
            "claude-nova-1",
            "claude-sonnet",
        ] {
            assert_eq!(sampling(model), Sampling::Refused, "{model}");
        }
    }

    #[test]
    fn claude_4_5_and_4_6_take_one_and_older_ones_take_all() {
        for model in [
            "claude-opus-4-5",
            "claude-opus-4-5-20251101",
            "claude-sonnet-4-5",
            "claude-sonnet-4-5-20250929",
            "claude-haiku-4-5-20251001",
            "claude-opus-4-6",
            "claude-sonnet-4-6",
        ] {
            assert_eq!(sampling(model), Sampling::NotBoth, "{model}");
        }
        for model in [
            "claude-opus-4-1",
            "claude-opus-4-20250514",
            "claude-sonnet-4-20250514",
            "claude-3-5-sonnet-20241022",
            "claude-3-haiku-20240307",
            "claude-2.1",
            "claude-instant-1.2",
        ] {
            assert_eq!(sampling(model), Sampling::Any, "{model}");
        }
    }

    #[test]
    fn the_newer_api_version_takes_no_sampling_on_any_model() {
        assert_eq!(
            sampling_for("claude-3-haiku-20240307", "2026-10-21"),
            Sampling::Refused
        );
        assert_eq!(
            sampling_for("claude-sonnet-4-6", "2026-10-21"),
            Sampling::Refused
        );
        assert_eq!(
            sampling_for("claude-sonnet-4-6", API_VERSION),
            Sampling::NotBoth
        );
    }

    #[test]
    fn the_models_anthropic_names_refuse_a_forced_tool_and_the_others_take_it() {
        for model in [
            "claude-opus-5-5",
            "claude-opus-5-6",
            "claude-sonnet-5-5",
            "claude-sonnet-5-6",
            "claude-fable-5-1",
            "claude-fable-5-2",
            "claude-mythos-5-1",
            "claude-mythos-5-2",
        ] {
            assert_eq!(forced_tool(model), ForcedTool::Refuses, "{model}");
        }
        for model in [
            "claude-haiku-5-5",
            "claude-opus-5",
            "claude-sonnet-5",
            "claude-fable-5",
            "claude-mythos-5",
            "claude-mythos-preview",
            "claude-opus-4-8",
            "claude-sonnet-4-6",
            "claude-haiku-4-5-20251001",
            "claude-3-5-haiku-20241022",
        ] {
            assert_eq!(forced_tool(model), ForcedTool::Takes, "{model}");
        }
        for model in [
            "claude-opus-5-7",
            "claude-sonnet-6",
            "claude-haiku-5-6",
            "claude-fable-5-3",
            "claude-mythos-6",
            "claude-nova-1",
            "claude-opus",
        ] {
            assert_eq!(forced_tool(model), ForcedTool::Unknown, "{model}");
        }
    }

    #[test]
    fn stripping_removes_only_what_the_rule_refuses_and_says_so() {
        let body = || {
            json!({"model": "m", "temperature": 0.2, "top_p": 0.9, "top_k": 5})
                .as_object()
                .cloned()
                .unwrap_or_default()
        };
        let mut b = body();
        assert!(!strip_sampling(&mut b, Sampling::Any));
        assert_eq!(b, body());

        let mut b = body();
        assert!(strip_sampling(&mut b, Sampling::NotBoth));
        assert!(b.contains_key("temperature") && b.contains_key("top_k"));
        assert!(!b.contains_key("top_p"));
        let mut only_p = json!({"top_p": 0.9})
            .as_object()
            .cloned()
            .unwrap_or_default();
        assert!(!strip_sampling(&mut only_p, Sampling::NotBoth));
        assert!(only_p.contains_key("top_p"));

        let mut b = body();
        assert!(strip_sampling(&mut b, Sampling::Refused));
        assert_eq!(b.keys().collect::<Vec<_>>(), vec!["model"]);
        let mut none = json!({"model": "m"})
            .as_object()
            .cloned()
            .unwrap_or_default();
        assert!(!strip_sampling(&mut none, Sampling::Refused));
    }
}
