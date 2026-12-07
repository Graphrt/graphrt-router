//! `JevScorer`: asks Jev (TypeSafe AI, "System One") which tier suits a request.
//!
//! Jev is a hosted decision model, called over plain HTTP like any other service. No TypeSafe
//! code is compiled in, so nothing here changes the Apache-2.0 license of the router.
//!
//! What leaves the router for Jev is described in `docs/jev-privacy.md`. In short: the task
//! hint, a few sizes and flags, and the first `excerpt_chars` characters of the last user
//! message. Not the system prompt, not earlier turns, not the answer. The request body is
//! never logged and the types print sizes only in `Debug`.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use reqwest::{Client, StatusCode, redirect};
use serde::Deserialize;
use serde_json::{Value, json};

use super::config::RoutingConfig;
use super::{RouteContext, Scorer, ScorerCost, ScorerError, Tier, TierScore, TierWeights};

pub const DEFAULT_BASE_URL: &str = "https://api.typesafe.ai";
pub const DEFAULT_MODEL: &str = "jev-latest";
/// Plan 3.2: the time Jev gets before the rules answer instead. A first guess, to be measured.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_millis(400);
pub const DEFAULT_EXCERPT_CHARS: usize = 2_000;
/// More than this is never read from an answer.
const MAX_ANSWER_BYTES: usize = 256 * 1024;
/// The most prompt text that may be sent, whatever the setting says (about 1,000 tokens).
pub const MAX_EXCERPT_CHARS: usize = 4_000;

#[derive(Clone)]
pub struct JevSettings {
    /// No trailing path, for example `https://api.typesafe.ai`.
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    /// The whole call, connect to last byte.
    pub timeout: Duration,
    /// How much of the last user message is sent. 0 sends none.
    pub excerpt_chars: usize,
}

impl JevSettings {
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_owned(),
            api_key: api_key.into(),
            model: DEFAULT_MODEL.to_owned(),
            timeout: DEFAULT_TIMEOUT,
            excerpt_chars: DEFAULT_EXCERPT_CHARS,
        }
    }
}

impl fmt::Debug for JevSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JevSettings")
            .field("base_url", &self.base_url)
            .field("api_key", &"<redacted>")
            .field("model", &self.model)
            .field("timeout", &self.timeout)
            .field("excerpt_chars", &self.excerpt_chars)
            .finish()
    }
}

pub struct JevScorer {
    http: Client,
    settings: JevSettings,
}

impl JevScorer {
    pub fn new(mut settings: JevSettings) -> Result<Self, reqwest::Error> {
        settings.base_url = settings.base_url.trim_end_matches('/').to_owned();
        settings.excerpt_chars = settings.excerpt_chars.min(MAX_EXCERPT_CHARS);
        let http = Client::builder()
            .connect_timeout(settings.timeout)
            // The key must only ever go to the configured address.
            .redirect(redirect::Policy::none())
            .build()?;
        Ok(Self { http, settings })
    }

    /// The body sent to Jev. Public so the privacy document and the tests can point at the
    /// one place that decides what leaves.
    pub fn request_body(&self, ctx: &RouteContext) -> Value {
        let mut state = json!({
            "input_tokens": ctx.input_tokens,
            "wants_json": ctx.wants_json,
            "has_system_prompt": ctx.has_system,
            "conversation_turns": ctx.turns,
        });
        if let Some(obj) = state.as_object_mut() {
            if let Some(hint) = &ctx.hint {
                obj.insert("task_hint".into(), json!(hint));
            }
            if self.settings.excerpt_chars > 0 {
                let excerpt: String = ctx.head.chars().take(self.settings.excerpt_chars).collect();
                if !excerpt.is_empty() {
                    obj.insert("prompt_excerpt".into(), json!(excerpt));
                }
            }
        }
        json!({
            "model": self.settings.model,
            "state": state,
            "questions": {
                "tier": {
                    "type": "choice",
                    "instructions": "The state describes one request to a language model. \
                        Pick the cheapest tier that can answer it well.",
                    "criteria": {
                        "lite": "Short, mechanical work: extraction, classification, formatting, \
                            translation, short summaries.",
                        "standard": "Everyday work: writing, coding, questions that need some reasoning.",
                        "pro": "Hard work: deep analysis, planning, long multi step reasoning, \
                            problems where a wrong answer is costly."
                    }
                }
            }
        })
    }
}

#[derive(Deserialize)]
struct Answer {
    #[serde(default)]
    model: String,
    answers: Answers,
    #[serde(default)]
    usage: WireUsage,
}

#[derive(Deserialize)]
struct Answers {
    tier: TierAnswer,
}

#[derive(Deserialize)]
struct TierAnswer {
    confidence: f64,
    probabilities: std::collections::BTreeMap<String, f64>,
}

#[derive(Default, Deserialize)]
struct WireUsage {
    #[serde(default)]
    input_tokens: u64,
}

fn weight(p: &std::collections::BTreeMap<String, f64>, tier: Tier) -> Option<f64> {
    match p.get(tier.as_str()) {
        None => Some(0.0),
        Some(v) if v.is_finite() && (0.0..=1.0).contains(v) => Some(*v),
        Some(_) => None,
    }
}

fn parse(bytes: &[u8], configured_model: &str) -> Result<TierScore, ScorerError> {
    let answer: Answer = serde_json::from_slice(bytes).map_err(|_| ScorerError::BadResponse)?;
    let t = &answer.answers.tier;
    if !t.confidence.is_finite() || !(0.0..=1.0).contains(&t.confidence) {
        return Err(ScorerError::BadResponse);
    }
    let weights = TierWeights {
        lite: weight(&t.probabilities, Tier::Lite).ok_or(ScorerError::BadResponse)?,
        standard: weight(&t.probabilities, Tier::Standard).ok_or(ScorerError::BadResponse)?,
        pro: weight(&t.probabilities, Tier::Pro).ok_or(ScorerError::BadResponse)?,
    };
    if weights.lite + weights.standard + weights.pro <= 0.0 {
        return Err(ScorerError::BadResponse);
    }
    // Billing prices the exact version that answered. A name that does not look like a model
    // id is replaced by the configured one.
    let model = if !answer.model.is_empty()
        && answer.model.len() <= 64
        && answer.model.bytes().all(|b| b.is_ascii_graphic())
    {
        answer.model
    } else {
        configured_model.to_owned()
    };
    Ok(TierScore {
        weights,
        confidence: t.confidence,
        cost: Some(ScorerCost {
            provider: "typesafe",
            model,
            input_tokens: answer.usage.input_tokens,
        }),
    })
}

fn status_error(status: StatusCode) -> ScorerError {
    match status.as_u16() {
        401 | 403 => ScorerError::Unauthorized,
        402 => ScorerError::QuotaExceeded,
        429 => ScorerError::RateLimited,
        529 => ScorerError::Overloaded,
        s if s >= 500 => ScorerError::Unavailable,
        _ => ScorerError::Rejected,
    }
}

#[async_trait]
impl Scorer for JevScorer {
    fn name(&self) -> &'static str {
        "jev"
    }

    async fn score(
        &self,
        ctx: &RouteContext,
        _config: &RoutingConfig,
    ) -> Result<TierScore, ScorerError> {
        let body = self.request_body(ctx);
        let res = self
            .http
            .post(format!("{}/v1/systemone", self.settings.base_url))
            .bearer_auth(&self.settings.api_key)
            .timeout(self.settings.timeout)
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    ScorerError::Timeout
                } else {
                    ScorerError::Unavailable
                }
            })?;
        let status = res.status();
        if !status.is_success() {
            return Err(status_error(status));
        }
        let mut res = res;
        let mut bytes: Vec<u8> = Vec::new();
        while let Some(chunk) = res.chunk().await.map_err(|e| {
            if e.is_timeout() {
                ScorerError::Timeout
            } else {
                ScorerError::Unavailable
            }
        })? {
            bytes.extend_from_slice(&chunk);
            if bytes.len() > MAX_ANSWER_BYTES {
                return Err(ScorerError::BadResponse);
            }
        }
        parse(&bytes, &self.settings.model)
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    fn answer(confidence: f64, probs: Value, model: &str) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "model": model,
            "answers": {"tier": {"type": "choice", "choice": "lite", "confidence": confidence, "probabilities": probs}},
            "usage": {"input_tokens": 321, "output_tokens": 0}
        }))
        .expect("encodes")
    }

    #[test]
    fn reads_weights_confidence_and_the_tokens_to_bill() {
        let s = parse(
            &answer(
                0.9,
                json!({"lite": 0.7, "standard": 0.2, "pro": 0.1}),
                "jev-1.14.0",
            ),
            "jev-latest",
        )
        .expect("parses");
        assert_eq!(s.weights.best(), Tier::Lite);
        assert!((s.confidence - 0.9).abs() < 1e-9);
        let cost = s.cost.expect("cost");
        assert_eq!(
            (cost.provider, cost.model.as_str(), cost.input_tokens),
            ("typesafe", "jev-1.14.0", 321)
        );
    }

    #[test]
    fn rejects_answers_that_cannot_be_trusted() {
        let bad = [
            answer(1.5, json!({"lite": 1.0}), "m"),
            answer(0.9, json!({"lite": -0.1}), "m"),
            answer(0.9, json!({"lite": "high"}), "m"),
            answer(0.9, json!({"other": 1.0}), "m"),
            b"not json".to_vec(),
            b"{}".to_vec(),
        ];
        for b in bad {
            assert_eq!(parse(&b, "m").err(), Some(ScorerError::BadResponse));
        }
    }

    #[test]
    fn an_odd_model_name_falls_back_to_the_configured_one() {
        let s =
            parse(&answer(0.9, json!({"pro": 1.0}), "has space"), "jev-latest").expect("parses");
        assert_eq!(s.cost.expect("cost").model, "jev-latest");
    }

    #[test]
    fn statuses_map_to_causes() {
        let code = |n: u16| status_error(StatusCode::from_u16(n).expect("status"));
        assert_eq!(code(401), ScorerError::Unauthorized);
        assert_eq!(code(402), ScorerError::QuotaExceeded);
        assert_eq!(code(429), ScorerError::RateLimited);
        assert_eq!(code(529), ScorerError::Overloaded);
        assert_eq!(code(503), ScorerError::Unavailable);
        assert_eq!(code(400), ScorerError::Rejected);
        assert_eq!(code(302), ScorerError::Rejected);
    }

    #[test]
    fn the_body_has_only_what_the_privacy_note_lists() {
        let jev = JevScorer::new(JevSettings {
            excerpt_chars: 5,
            ..JevSettings::new("k")
        })
        .expect("client");
        let ctx = RouteContext {
            hint: Some("extract".into()),
            input_tokens: 42,
            wants_json: true,
            has_system: true,
            turns: 3,
            head: "abcdefghij".into(),
        };
        let body = jev.request_body(&ctx);
        let state = &body["state"];
        let mut keys: Vec<&str> = state
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "conversation_turns",
                "has_system_prompt",
                "input_tokens",
                "prompt_excerpt",
                "task_hint",
                "wants_json"
            ]
        );
        assert_eq!(state["prompt_excerpt"], "abcde");
    }

    #[test]
    fn zero_excerpt_chars_sends_no_prompt_text_and_the_cap_is_enforced() {
        let none = JevScorer::new(JevSettings {
            excerpt_chars: 0,
            ..JevSettings::new("k")
        })
        .expect("client");
        let ctx = RouteContext {
            hint: None,
            input_tokens: 1,
            wants_json: false,
            has_system: false,
            turns: 1,
            head: "secret".into(),
        };
        assert!(
            none.request_body(&ctx)["state"]
                .get("prompt_excerpt")
                .is_none()
        );
        let wide = JevScorer::new(JevSettings {
            excerpt_chars: 1_000_000,
            ..JevSettings::new("k")
        })
        .expect("client");
        assert_eq!(wide.settings.excerpt_chars, MAX_EXCERPT_CHARS);
    }

    #[test]
    fn settings_debug_hides_the_key() {
        let text = format!("{:?}", JevSettings::new("jev-secret-key"));
        assert!(!text.contains("jev-secret-key"));
    }
}
