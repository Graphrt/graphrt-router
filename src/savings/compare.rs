//! Compare the answer of a cheaper model with the recorded answer, with no model involved.
//!
//! Three mechanical checks, in this order: the tool calls the model asked for, the structure and
//! values when both answers are JSON, and for free text the numbers, the named things (names,
//! ids, capitalised words) and how much of the wording is shared. The result is
//! `equivalent`, `different`, or `uncertain` when only a judge (a model or a person) could say.
//! `uncertain` is never turned into a recommendation to switch.

use std::collections::BTreeSet;

use serde::Serialize;
use serde_json::Value;

use super::recording::{ModelCall, ToolUse};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Equivalent,
    Different,
    Uncertain,
}

impl Verdict {
    /// The weaker of two: any difference wins, then any doubt.
    pub fn and(self, other: Verdict) -> Verdict {
        match (self, other) {
            (Verdict::Different, _) | (_, Verdict::Different) => Verdict::Different,
            (Verdict::Uncertain, _) | (_, Verdict::Uncertain) => Verdict::Uncertain,
            _ => Verdict::Equivalent,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Check {
    pub verdict: Verdict,
    /// What was found, short, with no answer text beyond a few numbers or names.
    pub reasons: Vec<String>,
}

impl Check {
    fn new(verdict: Verdict, reasons: Vec<String>) -> Self {
        Self { verdict, reasons }
    }
    fn same() -> Self {
        Self::new(Verdict::Equivalent, Vec::new())
    }
    fn different(reason: impl Into<String>) -> Self {
        Self::new(Verdict::Different, vec![reason.into()])
    }
}

const MIN_ENTITY_RECALL: f64 = 0.85;
const MIN_WORD_OVERLAP: f64 = 0.35;
const LENGTH_RATIO: (f64, f64) = (0.5, 2.0);
/// Two short JSON strings that differ are different answers (a label, an id, a yes/no).
const SHORT_STRING_WORDS: usize = 4;
const MAX_REASON_ITEMS: usize = 3;

pub fn compare_calls(original: &ModelCall, candidate: &ModelCall) -> Check {
    let tools = compare_tools(&original.tools, &candidate.tools);
    if tools.verdict == Verdict::Different {
        return tools;
    }
    let text = compare_text_answer(&original.text, &candidate.text);
    Check::new(
        tools.verdict.and(text.verdict),
        tools.reasons.into_iter().chain(text.reasons).collect(),
    )
}

fn compare_tools(a: &[ToolUse], b: &[ToolUse]) -> Check {
    if a.len() != b.len() {
        return Check::different(format!(
            "asked for {} tool call(s) instead of {}",
            b.len(),
            a.len()
        ));
    }
    for (x, y) in a.iter().zip(b) {
        if x.name != y.name {
            return Check::different(format!("called tool {} instead of {}", y.name, x.name));
        }
        if !json_equal(&x.arguments, &y.arguments) {
            return Check::different(format!("tool {} got other arguments", x.name));
        }
    }
    Check::same()
}

fn compare_text_answer(a: &str, b: &str) -> Check {
    match (a.trim().is_empty(), b.trim().is_empty()) {
        (true, true) => return Check::same(),
        (true, false) => return Check::different("answered with text where the original had none"),
        (false, true) => return Check::different("gave no text"),
        _ => {}
    }
    match (parse_json(a), parse_json(b)) {
        (Some(x), Some(y)) => compare_json(&x, &y, "$"),
        (None, None) => compare_text(a, b),
        _ => Check::different("one answer is JSON and the other is not"),
    }
}

/// An answer that is JSON, also when a model wrapped it in a code fence.
fn parse_json(text: &str) -> Option<Value> {
    let t = text.trim();
    let t = t
        .strip_prefix("```json")
        .or_else(|| t.strip_prefix("```"))
        .map_or(t, |rest| rest.trim_end().trim_end_matches("```").trim());
    match serde_json::from_str::<Value>(t) {
        Ok(v @ (Value::Object(_) | Value::Array(_))) => Some(v),
        _ => None,
    }
}

fn json_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => match (x.as_f64(), y.as_f64()) {
            (Some(x), Some(y)) => (x - y).abs() <= 1e-9 * x.abs().max(y.abs()).max(1.0),
            _ => x == y,
        },
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| json_equal(p, q))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, v)| y.get(k).is_some_and(|w| json_equal(v, w)))
        }
        _ => a == b,
    }
}

fn compare_json(a: &Value, b: &Value, path: &str) -> Check {
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => {
            let keys_x: BTreeSet<&String> = x.keys().collect();
            let keys_y: BTreeSet<&String> = y.keys().collect();
            if keys_x != keys_y {
                return Check::different(format!("fields differ at {path}"));
            }
            let mut out = Check::same();
            for (k, v) in x {
                if let Some(w) = y.get(k) {
                    out = merge(out, compare_json(v, w, &format!("{path}.{k}")));
                }
            }
            out
        }
        (Value::Array(x), Value::Array(y)) => {
            if x.len() != y.len() {
                return Check::different(format!(
                    "{} items at {path} instead of {}",
                    y.len(),
                    x.len()
                ));
            }
            x.iter()
                .zip(y)
                .enumerate()
                .fold(Check::same(), |acc, (i, (v, w))| {
                    merge(acc, compare_json(v, w, &format!("{path}[{i}]")))
                })
        }
        (Value::String(x), Value::String(y)) => {
            if collapse(x) == collapse(y) {
                Check::same()
            } else if word_count(x).max(word_count(y)) <= SHORT_STRING_WORDS {
                Check::different(format!("value at {path} differs"))
            } else {
                let c = compare_text(x, y);
                Check::new(
                    c.verdict,
                    c.reasons
                        .into_iter()
                        .map(|r| format!("{path}: {r}"))
                        .collect(),
                )
            }
        }
        _ if json_equal(a, b) => Check::same(),
        _ => Check::different(format!("value or type at {path} differs")),
    }
}

fn merge(a: Check, b: Check) -> Check {
    let mut reasons = a.reasons;
    for r in b.reasons {
        if reasons.len() < MAX_REASON_ITEMS {
            reasons.push(r);
        }
    }
    Check::new(a.verdict.and(b.verdict), reasons)
}

fn collapse(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn word_count(s: &str) -> usize {
    s.split_whitespace().count()
}

fn compare_text(a: &str, b: &str) -> Check {
    if collapse(a) == collapse(b) {
        return Check::same();
    }
    let (na, nb) = (numbers(a), numbers(b));
    if na != nb {
        let missing: Vec<&String> = na.difference(&nb).take(MAX_REASON_ITEMS).collect();
        let extra: Vec<&String> = nb.difference(&na).take(MAX_REASON_ITEMS).collect();
        return Check::different(format!(
            "numbers differ (missing {}, new {})",
            join(&missing),
            join(&extra)
        ));
    }
    let (ea, eb) = (entities(a), entities(b));
    let recall = if ea.is_empty() {
        1.0
    } else {
        ea.intersection(&eb).count() as f64 / ea.len() as f64
    };
    let (wa, wb) = (words(a), words(b));
    let union = wa.union(&wb).count();
    let overlap = if union == 0 {
        1.0
    } else {
        wa.intersection(&wb).count() as f64 / union as f64
    };
    let ratio = word_count(b) as f64 / word_count(a).max(1) as f64;
    if recall >= MIN_ENTITY_RECALL
        && overlap >= MIN_WORD_OVERLAP
        && (LENGTH_RATIO.0..=LENGTH_RATIO.1).contains(&ratio)
    {
        return Check::same();
    }
    if recall < 0.5 {
        let missing: Vec<&String> = ea.difference(&eb).take(MAX_REASON_ITEMS).collect();
        return Check::different(format!("names or terms are missing ({})", join(&missing)));
    }
    let mut reasons = Vec::new();
    if recall < MIN_ENTITY_RECALL {
        reasons.push("some names or terms are missing".to_owned());
    }
    if overlap < MIN_WORD_OVERLAP {
        reasons.push("the wording is very different".to_owned());
    }
    if !(LENGTH_RATIO.0..=LENGTH_RATIO.1).contains(&ratio) {
        reasons.push("the length is very different".to_owned());
    }
    Check::new(Verdict::Uncertain, reasons)
}

fn join(items: &[&String]) -> String {
    if items.is_empty() {
        "none".to_owned()
    } else {
        items
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Numbers in a text, `1,234.50` written as `1234.5`. A year or an id counts as a number too.
fn numbers(text: &str) -> BTreeSet<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = BTreeSet::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_ascii_digit() {
            let mut j = i;
            let mut digits = String::new();
            while j < chars.len() {
                let c = chars[j];
                let next_digit = chars.get(j + 1).is_some_and(char::is_ascii_digit);
                if c.is_ascii_digit() {
                    digits.push(c);
                } else if (c == ',' || c == '.') && next_digit && !digits.is_empty() {
                    // A comma is a thousands mark, a dot is a decimal point.
                    if c == '.' {
                        digits.push('.');
                    }
                } else {
                    break;
                }
                j += 1;
            }
            out.insert(trim_zeros(&digits));
            i = j.max(i + 1);
        } else {
            i += 1;
        }
    }
    out
}

fn trim_zeros(n: &str) -> String {
    if n.contains('.') {
        let t = n.trim_end_matches('0').trim_end_matches('.');
        t.to_owned()
    } else {
        n.to_owned()
    }
}

/// Words that name something: capitalised words that do not start a sentence, and tokens with
/// digits or `@ _ -` inside. Lower case, so a different capital does not matter.
fn entities(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut sentence_start = true;
    for raw in text.split_whitespace() {
        let word = raw.trim_matches(|c: char| !c.is_alphanumeric());
        let first_upper = word.chars().next().is_some_and(char::is_uppercase);
        let tokenish = word
            .chars()
            .any(|c| c.is_ascii_digit() || matches!(c, '@' | '_'));
        if !word.is_empty() && ((first_upper && !sentence_start) || tokenish) {
            out.insert(word.to_lowercase());
        }
        sentence_start = raw.ends_with(['.', '!', '?', ':']);
    }
    out
}

fn words(text: &str) -> BTreeSet<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 3)
        .map(str::to_lowercase)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(text: &str) -> ModelCall {
        ModelCall {
            seq: 1,
            node: Some("n".into()),
            provider: "p".into(),
            model: "m".into(),
            input_chars: 0,
            max_tokens: None,
            usage: None,
            text: text.into(),
            tools: Vec::new(),
        }
    }

    fn verdict(a: &str, b: &str) -> Verdict {
        compare_calls(&call(a), &call(b)).verdict
    }

    #[test]
    fn same_words_in_other_spacing_and_case_are_equivalent() {
        assert_eq!(
            verdict("Order 123 has shipped.", "order  123 has SHIPPED."),
            Verdict::Equivalent
        );
    }

    #[test]
    fn a_changed_number_is_a_difference_even_when_the_words_match() {
        let c = compare_calls(
            &call("The invoice total is 1,250.50 dollars for Acme Corp today"),
            &call("The invoice total is 1,520.50 dollars for Acme Corp today"),
        );
        assert_eq!(c.verdict, Verdict::Different);
        assert!(c.reasons[0].contains("1250.5"), "{:?}", c.reasons);
    }

    #[test]
    fn number_formats_are_normalised() {
        assert_eq!(
            numbers("1,234.50 and 7.0 and 12"),
            ["1234.5", "7", "12"].map(String::from).into()
        );
    }

    #[test]
    fn a_reworded_answer_that_keeps_numbers_and_names_is_equivalent() {
        let a = "Your order 123 was shipped by DHL on the 5th and should arrive in Jakarta soon.";
        let b = "Order 123 was shipped by DHL on the 5th, so it should arrive in Jakarta soon.";
        assert_eq!(verdict(a, b), Verdict::Equivalent);
    }

    #[test]
    fn a_vague_rewrite_with_lost_names_is_not_called_equivalent() {
        let a = "The report covers Jakarta, Surabaya and Medan, and Rina from Finance approved the budget";
        let b = "The document covers several cities and someone approved the plan";
        assert_ne!(verdict(a, b), Verdict::Equivalent);
    }

    #[test]
    fn json_with_the_same_structure_and_values_is_equivalent_even_when_fenced() {
        let a = r#"{"label":"positive","score":0.9,"tags":["a","b"]}"#;
        let b =
            "```json\n{\"tags\": [\"a\", \"b\"], \"score\": 0.90, \"label\": \"Positive\"}\n```";
        assert_eq!(verdict(a, b), Verdict::Equivalent);
    }

    #[test]
    fn json_with_another_label_or_shape_is_different() {
        assert_eq!(
            verdict(r#"{"label":"positive"}"#, r#"{"label":"negative"}"#),
            Verdict::Different
        );
        assert_eq!(
            verdict(r#"{"a":1}"#, r#"{"a":1,"b":2}"#),
            Verdict::Different
        );
        assert_eq!(
            verdict(r#"{"a":[1,2]}"#, r#"{"a":[1]}"#),
            Verdict::Different
        );
        assert_eq!(verdict(r#"{"a":1}"#, "plain text"), Verdict::Different);
    }

    #[test]
    fn other_tool_calls_are_different() {
        let mut a = call("");
        a.tools.push(ToolUse {
            name: "search".into(),
            arguments: json!({"id": "123"}),
        });
        let mut b = a.clone();
        assert_eq!(compare_calls(&a, &b).verdict, Verdict::Equivalent);
        b.tools[0].arguments = json!({"id": "124"});
        assert_eq!(compare_calls(&a, &b).verdict, Verdict::Different);
        b.tools.clear();
        assert_eq!(compare_calls(&a, &b).verdict, Verdict::Different);
    }

    #[test]
    fn an_empty_answer_is_different() {
        assert_eq!(verdict("some answer", "  "), Verdict::Different);
    }
}
