//! Read the model calls of a Graphrt run recording (`graphrt run --record FILE`).
//!
//! The recording is the file format of Graphrt/graphrt `docs/recording.md`: JSON Lines, a header
//! `{"graphrt_recording":1,...}` and one call per line. This module only reads it, as the
//! document says a program that is not Graphrt should. It never writes one, and it keeps no
//! second format: anything it does not know is ignored.
//!
//! Only `model` calls matter here (tool and node calls are what the cheaper model gets served
//! unchanged). Errors name a line number, never the content of the line, which can hold prompts.

use serde_json::Value;
use thiserror::Error;

/// The recording version this reader understands.
pub const SUPPORTED_VERSION: u64 = 1;
/// More model calls than this in one recording is refused.
pub const MAX_CALLS: usize = 2_000;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum RecordingError {
    #[error("the recording is empty")]
    Empty,
    #[error("line 1 is not a recording header (`graphrt_recording`)")]
    NoHeader,
    #[error("recording version {0} is not supported, this router reads version 1")]
    Version(u64),
    #[error("line {0} is not valid JSON")]
    BadLine(usize),
    #[error("the recording has more than {MAX_CALLS} model calls")]
    TooManyCalls,
}

/// Tokens a provider reported for one call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Tokens {
    pub input: u64,
    pub output: u64,
}

/// A tool the model asked to call.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolUse {
    pub name: String,
    /// The arguments as JSON when they parse, else the raw text as a string.
    pub arguments: Value,
}

/// One recorded call to a model.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelCall {
    pub seq: u64,
    /// The workflow node that made the call, when the recording says.
    pub node: Option<String>,
    pub provider: String,
    pub model: String,
    /// Characters of text in the request (messages and tools), for when no usage was recorded.
    pub input_chars: u64,
    pub max_tokens: Option<u64>,
    pub usage: Option<Tokens>,
    pub text: String,
    pub tools: Vec<ToolUse>,
}

impl ModelCall {
    /// The node name for reports: the recorded one, or `call-<seq>`.
    pub fn label(&self) -> String {
        self.node
            .clone()
            .unwrap_or_else(|| format!("call-{}", self.seq))
    }
}

/// The model calls of a recording, in the order they were made.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Recording {
    pub calls: Vec<ModelCall>,
}

impl Recording {
    pub fn parse(text: &str) -> Result<Self, RecordingError> {
        let mut lines = text
            .lines()
            .enumerate()
            .filter(|(_, l)| !l.trim().is_empty());
        let (_, first) = lines.next().ok_or(RecordingError::Empty)?;
        let header: Value = serde_json::from_str(first).map_err(|_| RecordingError::BadLine(1))?;
        let version = header
            .get("graphrt_recording")
            .and_then(Value::as_u64)
            .ok_or(RecordingError::NoHeader)?;
        if version != SUPPORTED_VERSION {
            return Err(RecordingError::Version(version));
        }
        let mut calls = Vec::new();
        let mut implied_seq = 0_u64;
        for (index, line) in lines {
            let entry: Value =
                serde_json::from_str(line).map_err(|_| RecordingError::BadLine(index + 1))?;
            implied_seq += 1;
            if entry.get("kind").and_then(Value::as_str) != Some("model") {
                continue;
            }
            if calls.len() >= MAX_CALLS {
                return Err(RecordingError::TooManyCalls);
            }
            let seq = entry
                .get("seq")
                .and_then(Value::as_u64)
                .unwrap_or(implied_seq);
            calls.push(read_call(seq, &entry));
        }
        Ok(Self { calls })
    }
}

fn read_call(seq: u64, entry: &Value) -> ModelCall {
    let input = entry.get("input").unwrap_or(&Value::Null);
    let mut call = ModelCall {
        seq,
        node: entry.get("node").and_then(Value::as_str).map(str::to_owned),
        provider: str_of(entry, "target"),
        model: str_of(input, "model"),
        input_chars: string_chars(input.get("messages")) + string_chars(input.get("tools")),
        max_tokens: input.get("max_tokens").and_then(Value::as_u64),
        usage: None,
        text: String::new(),
        tools: Vec::new(),
    };
    let deltas = entry
        .pointer("/output/deltas")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let mut partial: Vec<(u64, String, String)> = Vec::new();
    for delta in deltas {
        if let Some(t) = delta.get("text").and_then(Value::as_str) {
            call.text.push_str(t);
        } else if let Some(u) = delta.get("usage") {
            // Providers report running totals, so the biggest figure is the final one.
            let now = Tokens {
                input: u.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0),
                output: u
                    .get("completion_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
            };
            let before = call.usage.unwrap_or_default();
            call.usage = Some(Tokens {
                input: before.input.max(now.input),
                output: before.output.max(now.output),
            });
        } else if let Some(t) = delta.get("tool_call") {
            let index = t.get("index").and_then(Value::as_u64).unwrap_or(0);
            let slot = match partial.iter().position(|(i, _, _)| *i == index) {
                Some(p) => p,
                None => {
                    partial.push((index, String::new(), String::new()));
                    partial.len() - 1
                }
            };
            if let Some((_, name, args)) = partial.get_mut(slot) {
                if let Some(n) = t.get("name").and_then(Value::as_str) {
                    name.push_str(n);
                }
                if let Some(a) = t.get("arguments").and_then(Value::as_str) {
                    args.push_str(a);
                }
            }
        }
    }
    call.tools = partial
        .into_iter()
        .map(|(_, name, args)| ToolUse {
            name,
            arguments: serde_json::from_str(&args).unwrap_or(Value::String(args)),
        })
        .collect();
    call
}

fn str_of(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// Characters of every string in a JSON value, except the labels that are not prompt text.
fn string_chars(v: Option<&Value>) -> u64 {
    fn walk(v: &Value, n: &mut u64) {
        match v {
            Value::String(s) => {
                *n = n.saturating_add(u64::try_from(s.chars().count()).unwrap_or(u64::MAX))
            }
            Value::Array(a) => a.iter().for_each(|x| walk(x, n)),
            Value::Object(o) => o
                .iter()
                .filter(|(k, _)| !matches!(k.as_str(), "role" | "type" | "id"))
                .for_each(|(_, x)| walk(x, n)),
            _ => {}
        }
    }
    let mut n = 0;
    if let Some(v) = v {
        walk(v, &mut n);
    }
    n
}

#[cfg(test)]
#[allow(clippy::expect_used)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    /// A recording line for a model call, as `graphrt run --record` writes it.
    pub fn model_line(
        seq: u64,
        node: &str,
        model: &str,
        prompt: &str,
        answer: &str,
        usage: (u64, u64),
    ) -> String {
        json!({
            "seq": seq, "kind": "model", "node": node, "target": "openai",
            "input": {"model": model, "max_tokens": 400,
                      "messages": [{"role": "user", "content": [{"type": "text", "text": prompt}]}]},
            "output": {"deltas": [
                {"text": answer},
                {"usage": {"prompt_tokens": usage.0, "completion_tokens": usage.1, "total_tokens": usage.0 + usage.1}},
                {"finish": "stop"}
            ]}
        })
        .to_string()
    }

    pub fn header() -> String {
        r#"{"graphrt_recording":1,"created_by":"graphrt 0.12.1"}"#.to_owned()
    }

    #[test]
    fn reads_model_calls_and_skips_the_rest() {
        let text = [
            header(),
            json!({"seq":1,"kind":"node","node":"lookup","target":"http-request","input":{},"output":{}}).to_string(),
            model_line(2, "summarize", "gpt-5.4", "Summarize the order", "Order 123 shipped", (120, 8)),
            json!({"seq":3,"kind":"tool","node":"agent","target":"orders/search","input":{},"output":{}}).to_string(),
        ]
        .join("\n");
        let rec = Recording::parse(&text).expect("parses");
        assert_eq!(rec.calls.len(), 1);
        let c = &rec.calls[0];
        assert_eq!(
            (c.seq, c.node.as_deref(), c.model.as_str()),
            (2, Some("summarize"), "gpt-5.4")
        );
        assert_eq!(c.text, "Order 123 shipped");
        assert_eq!(
            c.usage,
            Some(Tokens {
                input: 120,
                output: 8
            })
        );
        assert_eq!(c.max_tokens, Some(400));
        assert_eq!(c.input_chars, "Summarize the order".chars().count() as u64);
    }

    #[test]
    fn joins_streamed_tool_call_arguments() {
        let call = json!({"seq":1,"kind":"model","target":"openai","input":{"model":"m"},"output":{"deltas":[
            {"tool_call":{"index":0,"id":"c1","name":"search","arguments":"{\"order"}},
            {"tool_call":{"index":0,"arguments":"_id\":\"123\"}"}}
        ]}});
        let text = format!("{}\n{call}", header());
        let rec = Recording::parse(&text).expect("parses");
        assert_eq!(
            rec.calls[0].tools,
            vec![ToolUse {
                name: "search".into(),
                arguments: json!({"order_id": "123"})
            }]
        );
    }

    #[test]
    fn refuses_a_file_that_is_not_a_readable_recording() {
        assert_eq!(Recording::parse("  \n"), Err(RecordingError::Empty));
        assert_eq!(
            Recording::parse("{\"seq\":1}"),
            Err(RecordingError::NoHeader)
        );
        assert_eq!(
            Recording::parse(r#"{"graphrt_recording":2}"#),
            Err(RecordingError::Version(2))
        );
        let bad = format!("{}\nnot json secret prompt", header());
        let err = Recording::parse(&bad).expect_err("bad line");
        assert_eq!(err, RecordingError::BadLine(2));
        assert!(!err.to_string().contains("secret"));
    }
}
