//! Which cheaper model to try on a recorded run, and what to recommend after trying it.
//!
//! The router does not call the models here. The runtime does: `graphrt run --replay FILE
//! --model <candidate> --record-missing` serves the tools and data from the recording and calls
//! only the model nodes (docs/recording.md of Graphrt/graphrt). So this module does the two parts
//! that need the router's knowledge: [`plan`] (what is worth trying, and what the test costs,
//! before anything runs) and [`recommend`] (compare the candidate runs with the original and say
//! switch or keep).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::compare::{Check, Verdict, compare_calls};
use super::cost::{CostError, Money, Pricer, Span, price_span, span_from_usage};
use super::judge::{self, Eligible, JudgePlan, JudgeRequest, Judgement};
use super::quote::usage_or_guess;
use super::recording::{ModelCall, Recording, RecordingError};
use crate::routing::config::valid_hint;
use crate::routing::{RoutingConfig, Tier};

/// The test is refused by the plan when it could cost more than this, unless the caller says more.
pub const DEFAULT_TEST_BUDGET_IDR: u64 = 5_000;
pub const DEFAULT_MAX_CANDIDATES: usize = 3;
pub const MAX_CANDIDATES: usize = 5;
/// How far a switch leans Jev's weights toward the tier of the new model (see `jev.hint_bias`).
pub const JEV_NUDGE: f64 = 0.25;

#[derive(Debug, thiserror::Error)]
pub enum AdviseError {
    #[error("the recording has no model calls")]
    NoModelCalls,
    #[error("`max_candidates` must be between 1 and {MAX_CANDIDATES}")]
    BadCandidateCount,
    #[error("`models` names {0}, which is not in the routing configuration")]
    UnknownModel(String),
    #[error("send at least one candidate recording, at most {MAX_CANDIDATES}")]
    CandidateRecordings,
    #[error(transparent)]
    Recording(#[from] RecordingError),
    #[error(transparent)]
    Cost(#[from] CostError),
}

// --- plan: what to try, and what trying costs ----------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanRequest {
    pub recording: String,
    /// Most the test may cost, in whole rupiah (high end of the range). Default 5000.
    #[serde(default)]
    pub max_test_cost_idr: Option<u64>,
    /// Default 3, at most 5.
    #[serde(default)]
    pub max_candidates: Option<usize>,
    /// Only consider these models. Default: every configured model.
    #[serde(default)]
    pub models: Option<Vec<String>>,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct Candidate {
    pub model: String,
    /// Model calls of the recording this model would answer (those made by a pricier model).
    pub calls: usize,
    /// What running those calls on this model costs, with the range.
    pub test_cost: Span<Money>,
    /// What the whole run would save with this model if every answer were as good.
    pub saving_per_run_if_equivalent: Money,
    pub selected: bool,
    /// Why it is not selected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped: Option<&'static str>,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct Plan {
    pub model_calls: usize,
    /// The recorded run priced at the models it used.
    pub run_cost: Span<Money>,
    pub budget_idr: u64,
    pub candidates: Vec<Candidate>,
    /// Test cost of the selected candidates together. At most the budget at the high end.
    pub test_cost: Span<Money>,
    /// Run the selected candidates, in this order: `graphrt run ... --model <model>`.
    pub selected: Vec<String>,
}

pub fn plan(cfg: &RoutingConfig, req: &PlanRequest) -> Result<Plan, AdviseError> {
    let rec = Recording::parse(&req.recording)?;
    if rec.calls.is_empty() {
        return Err(AdviseError::NoModelCalls);
    }
    let want = req.max_candidates.unwrap_or(DEFAULT_MAX_CANDIDATES);
    if !(1..=MAX_CANDIDATES).contains(&want) {
        return Err(AdviseError::BadCandidateCount);
    }
    if let Some(models) = &req.models
        && let Some(bad) = models.iter().find(|m| !cfg.models.contains_key(m.as_str()))
    {
        return Err(AdviseError::UnknownModel(bad.clone()));
    }
    let budget = req.max_test_cost_idr.unwrap_or(DEFAULT_TEST_BUDGET_IDR);
    let pricer = Pricer::new(cfg);

    let mut run_cost = Span::default();
    for c in &rec.calls {
        run_cost = run_cost.saturating_add(call_cost(&pricer, c, &c.model)?);
    }

    let mut candidates = Vec::new();
    for name in cfg.models.keys() {
        if req.models.as_ref().is_some_and(|m| !m.contains(name)) {
            continue;
        }
        let mut calls = 0;
        let mut test = Span::default();
        let mut saving = Money::default();
        for c in &rec.calls {
            let base = pricer.money(&c.model, usage_or_guess(c)).ok();
            let cand = pricer.money(name, usage_or_guess(c))?;
            // Only calls the candidate undercuts are worth running on it.
            if base.is_some_and(|b| cand.usd_micro < b.usd_micro) {
                calls += 1;
                test = test.saturating_add(call_cost(&pricer, c, name)?);
                saving = saving.saturating_add(base.unwrap_or_default().saturating_sub(cand));
            }
        }
        if calls > 0 {
            candidates.push(Candidate {
                model: name.clone(),
                calls,
                test_cost: test,
                saving_per_run_if_equivalent: saving,
                selected: false,
                skipped: None,
            });
        }
    }
    // The best saving first; the cheapest test breaks a tie.
    candidates.sort_by(|a, b| {
        b.saving_per_run_if_equivalent
            .usd_micro
            .cmp(&a.saving_per_run_if_equivalent.usd_micro)
            .then(a.test_cost.high.usd_micro.cmp(&b.test_cost.high.usd_micro))
            .then(a.model.cmp(&b.model))
    });
    let mut chosen = 0;
    let mut spent = Span::<Money>::default();
    for cand in &mut candidates {
        if chosen >= want {
            cand.skipped = Some("more candidates than max_candidates");
            continue;
        }
        let with = spent.saturating_add(cand.test_cost);
        if with.high.idr > budget {
            cand.skipped = Some("the test would pass max_test_cost_idr");
            continue;
        }
        cand.selected = true;
        spent = with;
        chosen += 1;
    }
    let selected = candidates
        .iter()
        .filter(|c| c.selected)
        .map(|c| c.model.clone())
        .collect();
    Ok(Plan {
        model_calls: rec.calls.len(),
        run_cost,
        budget_idr: budget,
        candidates,
        test_cost: spent,
        selected,
    })
}

fn call_cost(pricer: &Pricer<'_>, c: &ModelCall, model: &str) -> Result<Span<Money>, CostError> {
    let tokens = match c.usage {
        Some(u) => span_from_usage(u, c.max_tokens),
        None => super::cost::span_from_limits(
            crate::estimate::chars_to_tokens(c.input_chars),
            true,
            c.max_tokens.unwrap_or(super::cost::DEFAULT_MAX_OUTPUT),
        ),
    };
    price_span(pricer, model, tokens)
}

// --- recommend: compare what came back ------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecommendRequest {
    /// The recording of the real run.
    pub original: String,
    /// One recording per candidate model: the file `graphrt run --replay` wrote, or only its new
    /// calls. Calls made by another model than `model` are not read.
    pub candidates: Vec<CandidateRecording>,
    /// Ask for a judge plan: the prompts and their cost, for the answer pairs the local check
    /// could not decide. Nothing is judged by the router (see `judge`).
    #[serde(default)]
    pub judge: Option<JudgeRequest>,
    /// The verdicts the caller got for a judge plan. They settle the pairs they name.
    #[serde(default)]
    pub judgements: Vec<Judgement>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateRecording {
    pub model: String,
    pub recording: String,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct CandidateResult {
    pub model: String,
    /// How many calls of the node this model answered, of how many the node made.
    pub tested_calls: usize,
    pub node_calls: usize,
    pub verdict: Verdict,
    pub reasons: Vec<String>,
    /// A judge settled at least one pair of answers the local check could not decide.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub judged: bool,
    /// What the node costs per run on the original and on this model (expected).
    pub original_cost: Money,
    pub cost: Money,
    pub saving_per_run: Money,
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Switch,
    Keep,
}

/// How to apply a switch: the model to name in the node, and when that model is the model of a
/// tier, the routing rule that sends the node's task hint to the tier.
#[derive(Debug, Serialize, PartialEq)]
pub struct Apply {
    pub node_model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub routing_rule: Option<RoutingRule>,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct RoutingRule {
    pub hint: String,
    pub tier: Tier,
    /// Merge this into the routing configuration (a higher `version`, then the same rules as
    /// any change). It only affects requests to `graphrt-auto` that send `x-graphrt-task: <hint>`:
    /// `rules.hints` is what the rule scorer reads, and `jev.hint_bias` nudges Jev's own weights
    /// toward the tier. Jev still decides, and its confidence floor and the escalation apply.
    pub config_patch: Value,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct NodeAdvice {
    pub node: String,
    pub original_model: String,
    pub action: Action,
    pub summary: String,
    pub saving_per_run: Money,
    pub results: Vec<CandidateResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub apply: Option<Apply>,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct Advice {
    pub nodes: Vec<NodeAdvice>,
    /// What a judge would cost for the pairs still `uncertain`, when asked for with `judge`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub judge: Option<JudgePlan>,
    /// What all the `switch` recommendations save together in one run.
    pub saving_per_run: Money,
    pub notes: Vec<&'static str>,
}

type ByNode<'a> = BTreeMap<String, Vec<&'a ModelCall>>;

fn by_node(calls: &[ModelCall]) -> ByNode<'_> {
    let mut map: ByNode<'_> = BTreeMap::new();
    for c in calls {
        map.entry(c.label()).or_default().push(c);
    }
    map
}

fn same_model(a: &str, b: &str) -> bool {
    let bare = |s: &str| {
        s.rsplit_once('/')
            .map_or(s.to_owned(), |(_, m)| m.to_owned())
    };
    bare(a) == bare(b)
}

pub fn recommend(cfg: &RoutingConfig, req: &RecommendRequest) -> Result<Advice, AdviseError> {
    if req.candidates.is_empty() || req.candidates.len() > MAX_CANDIDATES {
        return Err(AdviseError::CandidateRecordings);
    }
    let original = Recording::parse(&req.original)?;
    if original.calls.is_empty() {
        return Err(AdviseError::NoModelCalls);
    }
    let pricer = Pricer::new(cfg);
    let mut parsed = Vec::new();
    for c in &req.candidates {
        // The candidate must be priced, or nothing it saves can be told.
        pricer.entry(&c.model)?;
        parsed.push((c.model.as_str(), Recording::parse(&c.recording)?));
    }
    let original_nodes = by_node(&original.calls);
    let verdicts: BTreeMap<&str, &Judgement> =
        req.judgements.iter().map(|j| (j.id.as_str(), j)).collect();
    let mut undecided: Vec<Eligible> = Vec::new();

    let mut nodes = Vec::new();
    for (node, calls) in &original_nodes {
        let Some(first) = calls.first() else { continue };
        let mut results = Vec::new();
        for (model, rec) in &parsed {
            let theirs: Vec<&ModelCall> = rec
                .calls
                .iter()
                .filter(|c| same_model(&c.model, model) && c.label() == *node)
                .collect();
            let (result, open) = compare_node(&pricer, node, model, calls, &theirs, &verdicts)?;
            undecided.extend(open);
            results.push(result);
        }
        nodes.push(advice(cfg, node, &first.model, results));
    }
    let saving_per_run = nodes
        .iter()
        .filter(|n| n.action == Action::Switch)
        .fold(Money::default(), |a, n| a.saturating_add(n.saving_per_run));
    // A plan only when asked for, and only before the caller has judged anything.
    let judge = match (&req.judge, req.judgements.is_empty()) {
        (Some(wanted), true) => judge::plan(cfg, wanted, undecided)?,
        _ => None,
    };
    Ok(Advice {
        nodes,
        judge,
        saving_per_run,
        notes: vec![
            "checked with no model: tool calls, numbers, JSON structure, names and wording; `uncertain` is never turned into a switch without a judge's `same`",
            "the saving is at the router's price table, from the tokens each run used",
        ],
    })
}

fn compare_node(
    pricer: &Pricer<'_>,
    node: &str,
    model: &str,
    original: &[&ModelCall],
    theirs: &[&ModelCall],
    verdicts: &BTreeMap<&str, &Judgement>,
) -> Result<(CandidateResult, Vec<Eligible>), AdviseError> {
    let mut open = Vec::new();
    let mut judged = false;
    let original_cost = original.iter().try_fold(Money::default(), |a, c| {
        Ok::<_, CostError>(a.saturating_add(pricer.money(&c.model, usage_or_guess(c))?))
    })?;
    let mut check = Check {
        verdict: Verdict::Equivalent,
        reasons: Vec::new(),
    };
    let mut cost = Money::default();
    if theirs.len() < original.len() {
        // Not every call was tried: nothing can be said about the node.
        check = Check {
            verdict: Verdict::Uncertain,
            reasons: vec![format!(
                "only {} of {} calls were tried on this model",
                theirs.len(),
                original.len()
            )],
        };
    }
    for (index, (o, t)) in original.iter().zip(theirs).enumerate() {
        let mut c = compare_calls(o, t);
        if c.verdict == Verdict::Uncertain {
            let id = judge::pair_id(node, model, index);
            match verdicts.get(id.as_str()) {
                Some(j) => {
                    judged = true;
                    c = Check {
                        verdict: if j.same {
                            Verdict::Equivalent
                        } else {
                            Verdict::Different
                        },
                        reasons: vec![format!("judge: {}", j.clean_reason())],
                    };
                }
                None => open.push(Eligible {
                    id,
                    node: node.to_owned(),
                    model: model.to_owned(),
                    original: o.text.clone(),
                    candidate: t.text.clone(),
                }),
            }
        }
        check.verdict = check.verdict.and(c.verdict);
        for r in c.reasons {
            if check.reasons.len() < 3 {
                check.reasons.push(r);
            }
        }
        // The candidate's own tokens when it reported them, else what the original used.
        let tokens = t.usage.unwrap_or_else(|| usage_or_guess(o));
        cost = cost.saturating_add(pricer.money(model, tokens)?);
    }
    if theirs.len() < original.len() {
        // Price the calls that were not tried at the original's tokens, to compare like with like.
        for o in original.iter().skip(theirs.len()) {
            cost = cost.saturating_add(pricer.money(model, usage_or_guess(o))?);
        }
    }
    Ok((
        CandidateResult {
            model: model.to_owned(),
            tested_calls: theirs.len().min(original.len()),
            node_calls: original.len(),
            verdict: check.verdict,
            reasons: check.reasons,
            judged,
            original_cost,
            cost,
            saving_per_run: original_cost.saturating_sub(cost),
        },
        open,
    ))
}

fn advice(
    cfg: &RoutingConfig,
    node: &str,
    original_model: &str,
    results: Vec<CandidateResult>,
) -> NodeAdvice {
    let best = results
        .iter()
        .filter(|r| r.verdict == Verdict::Equivalent && r.saving_per_run.idr > 0)
        .max_by_key(|r| {
            (
                r.saving_per_run.usd_micro,
                std::cmp::Reverse(r.model.clone()),
            )
        });
    if let Some(b) = best {
        return NodeAdvice {
            node: node.to_owned(),
            original_model: original_model.to_owned(),
            action: Action::Switch,
            summary: format!(
                "move node {node} from {original_model} to {}: saves Rp {} per run, same quality on the recorded run",
                b.model, b.saving_per_run.idr
            ),
            saving_per_run: b.saving_per_run,
            apply: Some(apply_for(cfg, node, &b.model)),
            results,
        };
    }
    let why = if results.iter().all(|r| r.verdict == Verdict::Different) {
        "every cheaper model gave a different answer"
    } else if results.iter().any(|r| r.verdict == Verdict::Uncertain) {
        "the answers could not be proven the same without a judge"
    } else {
        "no candidate is cheaper"
    };
    NodeAdvice {
        node: node.to_owned(),
        original_model: original_model.to_owned(),
        action: Action::Keep,
        summary: format!("keep node {node} on {original_model}: {why}"),
        saving_per_run: Money::default(),
        results,
        apply: None,
    }
}

fn apply_for(cfg: &RoutingConfig, node: &str, model: &str) -> Apply {
    let tier = Tier::ALL.into_iter().find(|t| {
        cfg.primary(*t)
            .is_some_and(|(name, _)| same_model(name, model))
    });
    let hint = hint_for(node);
    let routing_rule = tier.zip(hint).map(|(tier, hint)| RoutingRule {
        config_patch: json!({
            "version": cfg.version.saturating_add(1),
            "rules": {"hints": {hint.clone(): tier.as_str()}},
            // Jev keeps weighing every request; the hint only leans its weights toward the tier.
            "jev": {"hint_bias": {hint.clone(): {tier.as_str(): JEV_NUDGE}}},
        }),
        hint,
        tier,
    });
    Apply {
        node_model: model.to_owned(),
        routing_rule,
    }
}

/// A node name as a task hint: lower case, letters, digits, `-` and `_`, at most 32.
fn hint_for(node: &str) -> Option<String> {
    let h: String = node
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .take(32)
        .collect();
    valid_hint(&h).then_some(h)
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use crate::savings::cost::tests::config;
    use crate::savings::recording::tests::{header, model_line};

    fn rec(lines: &[String]) -> String {
        std::iter::once(header())
            .chain(lines.iter().cloned())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn original() -> String {
        rec(&[
            model_line(
                1,
                "extract",
                "big",
                "Extract the total",
                "{\"total\": 1250.5, \"currency\": \"IDR\"}",
                (900, 30),
            ),
            model_line(
                2,
                "write",
                "big",
                "Write a reply",
                "Dear Rina, your order 123 has shipped with DHL and will reach Jakarta soon.",
                (1200, 80),
            ),
        ])
    }

    #[test]
    fn plan_picks_cheaper_models_within_the_budget_and_reports_the_cost_first() {
        let cfg = config();
        let p = plan(
            &cfg,
            &PlanRequest {
                recording: original(),
                max_test_cost_idr: None,
                max_candidates: None,
                models: None,
            },
        )
        .expect("plans");
        assert_eq!(p.model_calls, 2);
        // `big` is the priciest, so only `mid` and `small` are candidates, best saving first.
        let names: Vec<&str> = p.candidates.iter().map(|c| c.model.as_str()).collect();
        assert_eq!(names, ["small", "mid"]);
        assert!(p.candidates.iter().all(|c| c.selected && c.calls == 2));
        assert!(p.test_cost.high.idr <= p.budget_idr);
        assert!(p.test_cost.high.idr > 0 && p.run_cost.expected.idr > p.test_cost.expected.idr / 4);
        assert_eq!(p.selected, ["small", "mid"]);
    }

    #[test]
    fn a_small_budget_skips_candidates_and_says_why() {
        let cfg = config();
        let p = plan(
            &cfg,
            &PlanRequest {
                recording: original(),
                max_test_cost_idr: Some(1),
                max_candidates: None,
                models: None,
            },
        )
        .expect("plans");
        assert!(p.selected.is_empty());
        assert!(
            p.candidates
                .iter()
                .all(|c| c.skipped == Some("the test would pass max_test_cost_idr"))
        );
        let limited = plan(
            &cfg,
            &PlanRequest {
                recording: original(),
                max_test_cost_idr: Some(1_000_000),
                max_candidates: Some(1),
                models: None,
            },
        )
        .expect("plans");
        assert_eq!(limited.selected, ["small"]);
        assert_eq!(
            limited.candidates[1].skipped,
            Some("more candidates than max_candidates")
        );
    }

    #[test]
    fn plan_refuses_unknown_models_and_bad_counts() {
        let cfg = config();
        let base = || PlanRequest {
            recording: original(),
            max_test_cost_idr: None,
            max_candidates: None,
            models: None,
        };
        let mut r = base();
        r.models = Some(vec!["nope".into()]);
        assert!(matches!(plan(&cfg, &r), Err(AdviseError::UnknownModel(_))));
        let mut r = base();
        r.max_candidates = Some(0);
        assert!(matches!(
            plan(&cfg, &r),
            Err(AdviseError::BadCandidateCount)
        ));
    }

    fn candidate(model: &str, answers: [&str; 2]) -> CandidateRecording {
        // A candidate file as `--replay --record-missing` leaves it: the original calls stay,
        // the new ones are appended.
        let mut lines = vec![
            model_line(
                1,
                "extract",
                "big",
                "Extract the total",
                "{\"total\": 1250.5, \"currency\": \"IDR\"}",
                (900, 30),
            ),
            model_line(2, "write", "big", "Write a reply", "orig", (1200, 80)),
        ];
        lines.push(model_line(
            3,
            "extract",
            model,
            "Extract the total",
            answers[0],
            (900, 30),
        ));
        lines.push(model_line(
            4,
            "write",
            model,
            "Write a reply",
            answers[1],
            (1200, 80),
        ));
        CandidateRecording {
            model: model.into(),
            recording: rec(&lines),
        }
    }

    #[test]
    fn switch_only_nodes_whose_answers_match_and_give_the_routing_rule() {
        let cfg = config();
        let advice = recommend(
            &cfg,
            &RecommendRequest {
                judge: None,
                judgements: vec![],
                original: original(),
                candidates: vec![candidate(
                    "small",
                    [
                        "{\"currency\":\"IDR\",\"total\":1250.50}",
                        "Sorry, I cannot help.",
                    ],
                )],
            },
        )
        .expect("recommends");
        let extract = advice
            .nodes
            .iter()
            .find(|n| n.node == "extract")
            .expect("extract");
        assert_eq!(extract.action, Action::Switch, "{extract:?}");
        assert!(extract.saving_per_run.idr > 0);
        assert!(
            extract
                .summary
                .contains("move node extract from big to small")
        );
        let rule = extract
            .apply
            .as_ref()
            .and_then(|a| a.routing_rule.as_ref())
            .expect("small is the lite tier model");
        assert_eq!((rule.hint.as_str(), rule.tier), ("extract", Tier::Lite));
        assert_eq!(
            rule.config_patch,
            json!({
                "version": 2,
                "rules": {"hints": {"extract": "lite"}},
                "jev": {"hint_bias": {"extract": {"lite": 0.25}}},
            })
        );
        let write = advice
            .nodes
            .iter()
            .find(|n| n.node == "write")
            .expect("write");
        assert_eq!(write.action, Action::Keep);
        assert!(write.apply.is_none() && write.saving_per_run == Money::default());
        assert_eq!(advice.saving_per_run, extract.saving_per_run);
    }

    #[test]
    fn a_node_is_not_switched_when_the_candidate_did_not_answer_all_its_calls() {
        let cfg = config();
        let mut c = candidate("small", ["{\"total\": 1250.5, \"currency\": \"IDR\"}", "x"]);
        c.recording = rec(&[model_line(
            3,
            "extract",
            "small",
            "p",
            "{\"total\": 1250.5, \"currency\": \"IDR\"}",
            (900, 30),
        )]);
        let advice = recommend(
            &cfg,
            &RecommendRequest {
                judge: None,
                judgements: vec![],
                original: original(),
                candidates: vec![c],
            },
        )
        .expect("recommends");
        let write = advice
            .nodes
            .iter()
            .find(|n| n.node == "write")
            .expect("write");
        assert_eq!(write.action, Action::Keep);
        assert_eq!(write.results[0].verdict, Verdict::Uncertain);
        let extract = advice
            .nodes
            .iter()
            .find(|n| n.node == "extract")
            .expect("extract");
        assert_eq!(extract.action, Action::Switch);
    }

    #[test]
    fn the_cheaper_equivalent_model_wins_and_a_model_that_is_not_a_tier_model_has_no_rule() {
        let mut cfg = config();
        cfg.models
            .insert("small-2".into(), cfg.models["small"].clone());
        let same = "{\"total\": 1250.5, \"currency\": \"IDR\"}";
        let advice = recommend(
            &cfg,
            &RecommendRequest {
                judge: None,
                judgements: vec![],
                original: original(),
                candidates: vec![
                    candidate("mid", [same, "x"]),
                    candidate("small-2", [same, "x"]),
                ],
            },
        )
        .expect("recommends");
        let extract = advice
            .nodes
            .iter()
            .find(|n| n.node == "extract")
            .expect("extract");
        let apply = extract.apply.as_ref().expect("switch has apply");
        assert_eq!(apply.node_model, "small-2");
        assert!(apply.routing_rule.is_none());
    }

    #[test]
    fn candidates_must_be_priced_and_present() {
        let cfg = config();
        let bad = RecommendRequest {
            judge: None,
            judgements: vec![],
            original: original(),
            candidates: vec![candidate("nope", ["a", "b"])],
        };
        assert!(matches!(recommend(&cfg, &bad), Err(AdviseError::Cost(_))));
        let none = RecommendRequest {
            judge: None,
            judgements: vec![],
            original: original(),
            candidates: vec![],
        };
        assert!(matches!(
            recommend(&cfg, &none),
            Err(AdviseError::CandidateRecordings)
        ));
    }

    fn doubtful(model: &str) -> CandidateRecording {
        // The `write` answer keeps the number and two of three names: the local check cannot say.
        candidate(
            model,
            [
                "{\"total\": 1250.5, \"currency\": \"IDR\"}",
                "Dear Rina, order 123 shipped by courier DHL; arrives soon in town.",
            ],
        )
    }

    fn doubtful_request(
        judge: Option<JudgeRequest>,
        judgements: Vec<Judgement>,
    ) -> RecommendRequest {
        let mut c = doubtful("small");
        // Make the original `write` answer the long one the candidate softened.
        c.recording = c.recording.replace(
            "\"orig\"",
            "\"Dear Rina, your order 123 has shipped with DHL and will reach Jakarta soon.\"",
        );
        RecommendRequest {
            original: original(),
            candidates: vec![c],
            judge,
            judgements,
        }
    }

    #[test]
    fn a_doubtful_pair_gets_a_judge_plan_with_its_cost_and_stays_a_keep() {
        let cfg = config();
        let advice = recommend(
            &cfg,
            &doubtful_request(
                Some(JudgeRequest {
                    model: None,
                    max_cost_idr: Some(1_000),
                }),
                vec![],
            ),
        )
        .expect("recommends");
        let write = advice
            .nodes
            .iter()
            .find(|n| n.node == "write")
            .expect("write");
        assert_eq!(write.action, Action::Keep);
        assert_eq!(write.results[0].verdict, Verdict::Uncertain);
        let plan = advice.judge.expect("a judge plan");
        assert_eq!(
            plan.pairs.len(),
            1,
            "only the undecided pair, not the matching extract"
        );
        assert_eq!(plan.pairs[0].id, "write|small|0");
        assert!(plan.cost.high.idr > 0 && plan.cost.high.idr <= 1_000);
        // Without `judge` nothing is planned.
        let quiet = recommend(&cfg, &doubtful_request(None, vec![])).expect("recommends");
        assert!(quiet.judge.is_none());
    }

    #[test]
    fn a_judge_saying_same_turns_the_pair_into_a_switch_and_different_into_a_keep() {
        let cfg = config();
        let verdict = |same: bool| {
            recommend(
                &cfg,
                &doubtful_request(
                    Some(JudgeRequest {
                        model: None,
                        max_cost_idr: None,
                    }),
                    vec![Judgement {
                        id: "write|small|0".into(),
                        same,
                        reason: Some("same facts".into()),
                    }],
                ),
            )
            .expect("recommends")
        };
        let yes = verdict(true);
        let write = yes.nodes.iter().find(|n| n.node == "write").expect("write");
        assert_eq!(write.action, Action::Switch);
        assert!(write.results[0].judged);
        assert!(
            write.results[0]
                .reasons
                .iter()
                .any(|r| r == "judge: same facts")
        );
        assert!(yes.judge.is_none(), "nothing left to judge");
        let no = verdict(false);
        let write = no.nodes.iter().find(|n| n.node == "write").expect("write");
        assert_eq!(write.action, Action::Keep);
        assert_eq!(write.results[0].verdict, Verdict::Different);
    }

    #[test]
    fn a_verdict_for_a_pair_that_is_not_doubtful_changes_nothing() {
        let cfg = config();
        // `extract` already matched and a made-up id matches nothing.
        let advice = recommend(
            &cfg,
            &doubtful_request(
                None,
                vec![
                    Judgement {
                        id: "extract|small|0".into(),
                        same: false,
                        reason: None,
                    },
                    Judgement {
                        id: "nope".into(),
                        same: true,
                        reason: None,
                    },
                ],
            ),
        )
        .expect("recommends");
        let extract = advice
            .nodes
            .iter()
            .find(|n| n.node == "extract")
            .expect("extract");
        assert_eq!(extract.action, Action::Switch);
        let write = advice
            .nodes
            .iter()
            .find(|n| n.node == "write")
            .expect("write");
        assert_eq!(write.action, Action::Keep);
    }
}
