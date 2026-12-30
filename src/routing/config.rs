//! The routing configuration: which model serves which tier, what the models cost, and the
//! knobs of the rule scorer. It lives in a JSON file that is read again while the router runs,
//! so a new model or a new price needs no deploy.
//!
//! The prices here are what the *provider* charges, in integer micro USD per million tokens.
//! The router uses them to refuse a model with no price, to keep tiers in price order and to
//! put a ceiling on one request. They are never used to charge anybody: that is billing's job.

use std::collections::{BTreeMap, hash_map::DefaultHasher};
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use serde::Deserialize;
use thiserror::Error;

use super::Tier;
use crate::provider::Registry;

/// Billing refuses a rate above this (Rp 1,000,000,000 per dollar).
const MAX_FX_MICRO: u64 = 1_000_000_000_000_000;

const EMBEDDED: &str = include_str!("../../config/routing.default.json");

/// Why a configuration was not accepted. The messages name config keys and models, never
/// request data.
#[derive(Debug, Error)]
pub enum RoutingConfigError {
    #[error("routing config could not be read: {0}")]
    Read(String),
    #[error("routing config is not valid JSON for this schema: {0}")]
    Parse(String),
    #[error("routing config is invalid: {}", .0.join("; "))]
    Invalid(Vec<String>),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoutingConfig {
    /// Must grow with every change, so a stale file cannot replace a newer one.
    pub version: u64,
    /// The model name that asks for routing.
    #[serde(default = "default_auto_model")]
    pub auto_model: String,
    pub models: BTreeMap<String, ModelEntry>,
    pub tiers: TiersConfig,
    #[serde(default)]
    pub rules: RulesConfig,
    #[serde(default)]
    pub jev: JevPolicy,
    #[serde(default)]
    pub escalation: EscalationConfig,
    /// Keeps the tier of one conversation steady, see [`StickinessConfig`].
    #[serde(default)]
    pub stickiness: StickinessConfig,
    /// The numbers billing sells at, only to check that a backup model cannot cost more than
    /// the tier sells for.
    #[serde(default)]
    pub pricing_guard: PricingGuard,
    /// Ceiling for the worst case cost of one request at the provider's own prices, in micro
    /// USD. A tier whose worst case is above it is stepped down. Off when absent.
    #[serde(default)]
    pub max_request_cost_usd_micro: Option<u64>,
}

fn default_auto_model() -> String {
    "graphrt-auto".to_owned()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelEntry {
    /// Must match the `id()` of a provider the router has.
    pub provider: String,
    pub input_usd_micro_per_mtok: u64,
    pub output_usd_micro_per_mtok: u64,
    /// Whether the model reads pictures. Left out, the provider adapter decides from the model
    /// name; set it to override that (`false` keeps a model away from requests with pictures).
    #[serde(default)]
    pub vision: Option<bool>,
}

/// What a request needs of a model besides its tier.
#[derive(Clone, Copy, Default)]
pub struct Needs<'a> {
    /// The request has pictures: whether a model can read them. A model's `vision` in the
    /// config wins over it.
    pub pictures: Option<&'a (dyn Fn(&str) -> bool + Sync)>,
    /// The request forces a tool call: whether a model takes that.
    pub forced_tool: Option<&'a (dyn Fn(&str) -> bool + Sync)>,
}

impl Needs<'_> {
    fn met_by(&self, name: &str, m: &ModelEntry) -> bool {
        let pictures = self
            .pictures
            .is_none_or(|f| m.vision.unwrap_or_else(|| f(name)));
        pictures && self.forced_tool.is_none_or(|f| f(name))
    }
}

impl std::fmt::Debug for Needs<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Needs")
            .field("pictures", &self.pictures.is_some())
            .field("forced_tool", &self.forced_tool.is_some())
            .finish()
    }
}

impl ModelEntry {
    /// Worst case provider cost of a call, in micro USD, rounded up.
    pub fn cost_usd_micro(&self, input_tokens: u64, output_tokens: u64) -> u64 {
        let total = u128::from(input_tokens) * u128::from(self.input_usd_micro_per_mtok)
            + u128::from(output_tokens) * u128::from(self.output_usd_micro_per_mtok);
        u64::try_from(total.div_ceil(1_000_000)).unwrap_or(u64::MAX)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TiersConfig {
    pub lite: TierConfig,
    pub standard: TierConfig,
    pub pro: TierConfig,
}

impl TiersConfig {
    pub fn get(&self, tier: Tier) -> &TierConfig {
        match tier {
            Tier::Lite => &self.lite,
            Tier::Standard => &self.standard,
            Tier::Pro => &self.pro,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TierConfig {
    /// In order of preference. The first is the tier's own model, which prices the tier.
    /// Later ones are only used by fallback between providers.
    pub models: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct RulesConfig {
    pub default_tier: Tier,
    /// A lite request with more input than this goes to standard.
    pub lite_max_input_tokens: u64,
    /// Task hint to tier. Hints are matched in lower case.
    pub hints: BTreeMap<String, Tier>,
    /// Words that point at a tier when there is no hint. Matched in lower case anywhere in
    /// the start of the last user message. A `pro` word wins over a `lite` word.
    pub keywords: KeywordConfig,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct KeywordConfig {
    pub lite: Vec<String>,
    pub pro: Vec<String>,
}

impl Default for RulesConfig {
    fn default() -> Self {
        Self {
            default_tier: Tier::Standard,
            lite_max_input_tokens: 8_000,
            hints: BTreeMap::new(),
            keywords: KeywordConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct JevPolicy {
    /// Below this confidence the tier goes up by one.
    pub confidence_floor: f64,
    /// A nudge to Jev's weights for a task hint (`x-graphrt-task`), in the same units as the
    /// weights. Added to what Jev says, never in its place: Jev still weighs every request, and
    /// its confidence floor and the escalation still apply. `graphrt savings` suggests it for a
    /// node a cheaper tier served as well ([savings.md](savings.md)).
    pub hint_bias: BTreeMap<String, TierBias>,
}

impl Default for JevPolicy {
    fn default() -> Self {
        Self {
            confidence_floor: 0.6,
            hint_bias: BTreeMap::new(),
        }
    }
}

/// How much to add to the weight of each tier. Between -1 and 1.
#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct TierBias {
    pub lite: f64,
    pub standard: f64,
    pub pro: f64,
}

/// The most a bias may move a weight.
pub const MAX_BIAS: f64 = 1.0;

/// Billing sells a tier at `provider cost / (1 - margin - fee - ppn)`. A backup answers at the
/// tier's price, so a backup whose own price per token is above that sell price would lose
/// money on every request it serves. The shares are in basis points, like billing's own.
/// The defaults are the plan's: 30% margin, 1.5% gateway fee, 11% VAT inside the price.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct PricingGuard {
    pub margin_bp: u32,
    pub fee_bp: u32,
    pub ppn_bp: u32,
    /// Rupiah per US dollar times 1,000,000, and the safety buffer on top of it in basis points.
    /// Same names and units as the `fx` of billing's price document (`pricing apply`), where the
    /// rate is kept. Only used to show a cost estimate in rupiah; billing's own rate charges.
    pub idr_per_usd_micro: u64,
    pub fx_buffer_bp: u32,
}

impl Default for PricingGuard {
    fn default() -> Self {
        Self {
            margin_bp: 3000,
            fee_bp: 150,
            ppn_bp: 991,
            // The values of billing's infra/pricing/2026-12-07.json.
            idr_per_usd_micro: 18_407_152_006,
            fx_buffer_bp: 500,
        }
    }
}

impl PricingGuard {
    /// Share of the sell price left to cover the provider, in basis points. None when the
    /// shares leave nothing.
    /// The rate billing charges at: the rate plus the buffer, rounded up, as rupiah per dollar
    /// times 1,000,000. None when the numbers are out of billing's range.
    pub fn effective_idr_per_usd_micro(&self) -> Option<u64> {
        if self.idr_per_usd_micro == 0
            || self.idr_per_usd_micro > MAX_FX_MICRO
            || self.fx_buffer_bp > 10_000
        {
            return None;
        }
        let scaled = u128::from(self.idr_per_usd_micro) * (10_000 + u128::from(self.fx_buffer_bp));
        u64::try_from(scaled.div_ceil(10_000)).ok()
    }

    pub fn cost_share_bp(&self) -> Option<u64> {
        let taken = u64::from(self.margin_bp) + u64::from(self.fee_bp) + u64::from(self.ppn_bp);
        10_000_u64.checked_sub(taken).filter(|s| *s > 0)
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct EscalationConfig {
    pub enabled: bool,
}

impl Default for EscalationConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// Requests of one conversation (same caller, same system prompt and first user message, or the
/// same `x-graphrt-session`) keep the tier of their first decision for `ttl_secs` after the last
/// one. The scorer is still asked, but the tier only goes **up**, and only when the scorer is
/// clearly (`promote_weight`) and confidently (`jev.confidence_floor`) for the higher tier. A
/// request that looks a little harder or easier than the one before no longer changes tier, so
/// the same kind of work is priced and served the same way.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct StickinessConfig {
    pub enabled: bool,
    pub ttl_secs: u64,
    /// The weight the scorer must give a higher tier before the conversation moves up to it.
    pub promote_weight: f64,
}

impl Default for StickinessConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            ttl_secs: 1_800,
            promote_weight: 0.8,
        }
    }
}

impl RoutingConfig {
    pub fn parse(text: &str) -> Result<Self, RoutingConfigError> {
        let mut cfg: RoutingConfig = serde_json::from_str(text)
            .map_err(|e| RoutingConfigError::Parse(e.classify_str().to_owned()))?;
        cfg.jev.hint_bias = std::mem::take(&mut cfg.jev.hint_bias)
            .into_iter()
            .map(|(k, v)| (k.trim().to_ascii_lowercase(), v))
            .collect();
        cfg.rules.hints = cfg
            .rules
            .hints
            .into_iter()
            .map(|(k, v)| (k.trim().to_ascii_lowercase(), v))
            .collect();
        for words in [&mut cfg.rules.keywords.lite, &mut cfg.rules.keywords.pro] {
            for w in words.iter_mut() {
                *w = w.trim().to_lowercase();
            }
        }
        Ok(cfg)
    }

    /// The model that prices and (first) serves a tier. `validate` guarantees it exists.
    pub fn primary(&self, tier: Tier) -> Option<(&str, &ModelEntry)> {
        let name = self.tiers.get(tier).models.first()?;
        self.models.get(name).map(|m| (name.as_str(), m))
    }

    /// The models of a tier that can serve the request, in order: the first one prices and
    /// serves the tier, the others are its backups. Every model when `needs` asks nothing.
    pub fn serving<'a>(&'a self, tier: Tier, needs: Needs<'_>) -> Vec<(&'a str, &'a ModelEntry)> {
        self.tiers
            .get(tier)
            .models
            .iter()
            .filter_map(|name| self.models.get(name).map(|m| (name.as_str(), m)))
            .filter(|(name, m)| needs.met_by(name, m))
            .collect()
    }

    /// Check everything a request will rely on. All problems are reported at once.
    pub fn validate(&self, registry: &Registry) -> Result<(), RoutingConfigError> {
        let mut issues: Vec<String> = Vec::new();
        if self.version == 0 {
            issues.push("version must be at least 1".into());
        }
        if self.auto_model.trim().is_empty()
            || !self.auto_model.bytes().all(|b| b.is_ascii_graphic())
        {
            issues.push("auto_model must be printable ascii without spaces".into());
        } else if registry.resolve(&self.auto_model).is_some() {
            issues.push(format!(
                "auto_model {} is the name of a real model",
                self.auto_model
            ));
        }
        if self.models.is_empty() {
            issues.push("models must not be empty".into());
        }
        for (name, m) in &self.models {
            if m.input_usd_micro_per_mtok == 0 || m.output_usd_micro_per_mtok == 0 {
                issues.push(format!("model {name} needs a price above zero"));
            }
            match registry.resolve(name) {
                None => issues.push(format!("model {name} is not served by any provider")),
                Some(p) if p.id() != m.provider => issues.push(format!(
                    "model {name} is served by {}, not {}",
                    p.id(),
                    m.provider
                )),
                Some(_) => {}
            }
        }
        for tier in Tier::ALL {
            let models = &self.tiers.get(tier).models;
            if models.is_empty() {
                issues.push(format!("tier {tier} has no model"));
            }
            for (i, name) in models.iter().enumerate() {
                if !self.models.contains_key(name) {
                    // Nothing is routed without a price.
                    issues.push(format!("tier {tier} uses {name}, which has no price"));
                }
                if models[..i].contains(name) {
                    issues.push(format!("tier {tier} lists {name} twice"));
                }
            }
        }
        if self.pricing_guard.effective_idr_per_usd_micro().is_none() {
            issues.push(
                "pricing_guard: idr_per_usd_micro must be between 1 and 10^15 and fx_buffer_bp at most 10000"
                    .into(),
            );
        }
        match self.pricing_guard.cost_share_bp() {
            None => {
                issues.push("pricing_guard: margin_bp + fee_bp + ppn_bp must be below 10000".into())
            }
            Some(share) => self.check_backup_prices(share, &mut issues),
        }
        let ranks: Vec<Option<u64>> = Tier::ALL
            .iter()
            .map(|t| {
                self.primary(*t).map(|(_, m)| {
                    m.input_usd_micro_per_mtok
                        .saturating_add(m.output_usd_micro_per_mtok)
                })
            })
            .collect();
        if let [Some(l), Some(s), Some(p)] = ranks.as_slice()
            && (l > s || s > p)
        {
            issues
                .push("tier models must not get cheaper going up: lite <= standard <= pro".into());
        }
        if self.rules.lite_max_input_tokens == 0 {
            issues.push("rules.lite_max_input_tokens must be above zero".into());
        }
        for hint in self.rules.hints.keys() {
            if hint.is_empty() || !valid_hint(hint) {
                issues.push("rules.hints has a name that is not a valid hint".into());
            }
        }
        for w in self
            .rules
            .keywords
            .lite
            .iter()
            .chain(&self.rules.keywords.pro)
        {
            if w.is_empty() {
                issues.push("rules.keywords has an empty word".into());
            }
        }
        for (hint, bias) in &self.jev.hint_bias {
            if !valid_hint(hint) {
                issues.push("jev.hint_bias has a name that is not a valid hint".into());
            }
            if [bias.lite, bias.standard, bias.pro]
                .iter()
                .any(|b| !b.is_finite() || b.abs() > MAX_BIAS)
            {
                issues.push(format!(
                    "jev.hint_bias.{hint} must be between -{MAX_BIAS} and {MAX_BIAS} for every tier"
                ));
            }
        }
        if !(0.0..=1.0).contains(&self.jev.confidence_floor) {
            issues.push("jev.confidence_floor must be between 0 and 1".into());
        }
        if !(0.0..=1.0).contains(&self.stickiness.promote_weight) {
            issues.push("stickiness.promote_weight must be between 0 and 1".into());
        }
        if self.stickiness.ttl_secs == 0 || self.stickiness.ttl_secs > 86_400 {
            issues.push("stickiness.ttl_secs must be between 1 and 86400".into());
        }
        if self.max_request_cost_usd_micro == Some(0) {
            issues.push("max_request_cost_usd_micro must be above zero".into());
        }
        if issues.is_empty() {
            Ok(())
        } else {
            Err(RoutingConfigError::Invalid(issues))
        }
    }
}

impl RoutingConfig {
    /// A backup is priced as its tier, so each of its prices per token must stay at or under
    /// what the tier sells for: `primary price / share` (share = cost share of the sell price).
    fn check_backup_prices(&self, share_bp: u64, issues: &mut Vec<String>) {
        for tier in Tier::ALL {
            let Some((primary, p)) = self.primary(tier) else {
                continue;
            };
            for name in self.tiers.get(tier).models.iter().skip(1) {
                let Some(m) = self.models.get(name) else {
                    continue;
                };
                for (kind, backup, own) in [
                    (
                        "input",
                        m.input_usd_micro_per_mtok,
                        p.input_usd_micro_per_mtok,
                    ),
                    (
                        "output",
                        m.output_usd_micro_per_mtok,
                        p.output_usd_micro_per_mtok,
                    ),
                ] {
                    // backup <= own * 10000 / share, without division.
                    if u128::from(backup) * u128::from(share_bp) > u128::from(own) * 10_000 {
                        issues.push(format!(
                            "backup {name} of tier {tier} costs {backup} micro USD per million {kind} tokens, \
                             more than the tier sells for ({primary} costs {own}, sold at most at {} given the \
                             pricing_guard); it would lose money whenever it answers",
                            u128::from(own) * 10_000 / u128::from(share_bp)
                        ));
                    }
                }
            }
        }
    }
}

/// A hint is a short lower case word: letters, digits, `-` and `_`.
pub fn valid_hint(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 32
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

trait ClassifyStr {
    fn classify_str(&self) -> &'static str;
}

impl ClassifyStr for serde_json::Error {
    /// The kind of parse error without its text, which can quote the input.
    fn classify_str(&self) -> &'static str {
        use serde_json::error::Category;
        match self.classify() {
            Category::Io => "io",
            Category::Syntax => "syntax",
            Category::Data => "data (unknown or missing field, or wrong type)",
            Category::Eof => "unexpected end",
        }
    }
}

/// What a reload came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reload {
    Unchanged,
    Applied {
        version: u64,
    },
    /// The file was not accepted. The configuration in use stays.
    Rejected {
        reason: String,
    },
}

/// The configuration in use, read again from its file when it changes.
pub struct RoutingStore {
    current: RwLock<Arc<RoutingConfig>>,
    source: Option<Source>,
    registry: Arc<Registry>,
}

struct Source {
    path: PathBuf,
    last_hash: RwLock<u64>,
}

fn hash_text(text: &str) -> u64 {
    let mut h = DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

impl RoutingStore {
    /// The configuration that ships with the router. It never changes while running.
    pub fn embedded(registry: Arc<Registry>) -> Result<Self, RoutingConfigError> {
        let cfg = RoutingConfig::parse(EMBEDDED)?;
        cfg.validate(&registry)?;
        Ok(Self {
            current: RwLock::new(Arc::new(cfg)),
            source: None,
            registry,
        })
    }

    /// Load a file. It has to be valid to start: a router with a broken config should not
    /// come up quietly on some other config.
    pub fn from_file(
        path: impl Into<PathBuf>,
        registry: Arc<Registry>,
    ) -> Result<Self, RoutingConfigError> {
        let path = path.into();
        let text = std::fs::read_to_string(&path)
            .map_err(|e| RoutingConfigError::Read(e.kind().to_string()))?;
        let cfg = RoutingConfig::parse(&text)?;
        cfg.validate(&registry)?;
        Ok(Self {
            current: RwLock::new(Arc::new(cfg)),
            source: Some(Source {
                path,
                last_hash: RwLock::new(hash_text(&text)),
            }),
            registry,
        })
    }

    pub fn current(&self) -> Arc<RoutingConfig> {
        let guard = self
            .current
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(&guard)
    }

    /// Read the file again. A file that does not parse, does not validate or does not carry a
    /// higher version is refused and the running configuration stays.
    pub fn reload(&self) -> Reload {
        let Some(source) = &self.source else {
            return Reload::Unchanged;
        };
        let text = match std::fs::read_to_string(&source.path) {
            Ok(t) => t,
            Err(e) => {
                return Reload::Rejected {
                    reason: format!("read: {}", e.kind()),
                };
            }
        };
        let hash = hash_text(&text);
        let seen = *source
            .last_hash
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if hash == seen {
            return Reload::Unchanged;
        }
        let outcome = self.apply(&text);
        // A refused file is remembered too, so it is not parsed and logged again every tick.
        *source
            .last_hash
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = hash;
        outcome
    }

    fn apply(&self, text: &str) -> Reload {
        let cfg = match RoutingConfig::parse(text) {
            Ok(c) => c,
            Err(e) => {
                return Reload::Rejected {
                    reason: e.to_string(),
                };
            }
        };
        if let Err(e) = cfg.validate(&self.registry) {
            return Reload::Rejected {
                reason: e.to_string(),
            };
        }
        let mut slot = self
            .current
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cfg.version <= slot.version {
            return Reload::Rejected {
                reason: format!(
                    "version {} is not higher than the running version {}",
                    cfg.version, slot.version
                ),
            };
        }
        let version = cfg.version;
        *slot = Arc::new(cfg);
        Reload::Applied { version }
    }

    /// Check the file every `every` for as long as the process runs.
    pub fn spawn_reloader(self: &Arc<Self>, every: Duration) {
        if self.source.is_none() || every.is_zero() {
            return;
        }
        let store = Arc::clone(self);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(every);
            ticker.tick().await;
            loop {
                ticker.tick().await;
                match store.reload() {
                    Reload::Unchanged => {}
                    Reload::Applied { version } => {
                        tracing::info!(version, "routing config reloaded");
                    }
                    Reload::Rejected { reason } => {
                        tracing::error!(%reason, "routing config refused, the running one stays");
                    }
                }
            }
        });
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use crate::provider::anthropic::AnthropicProvider;
    use crate::provider::gemini::GeminiProvider;
    use crate::provider::mock::MockProvider;
    use crate::provider::openai::OpenAiProvider;

    fn registry() -> Registry {
        Registry::new()
            .with(Arc::new(
                AnthropicProvider::new("http://unused", None).expect("client"),
            ))
            .with(Arc::new(
                OpenAiProvider::new("http://unused", None).expect("client"),
            ))
            .with(Arc::new(
                GeminiProvider::new("http://unused", None).expect("client"),
            ))
            .with(Arc::new(MockProvider::new()))
    }

    fn default_json() -> serde_json::Value {
        serde_json::from_str(EMBEDDED).expect("json")
    }

    /// The shipped config with Haiku first in lite and a made up backup behind it, so the price
    /// guard can be shown on round numbers.
    fn haiku_lite() -> serde_json::Value {
        let mut v = default_json();
        v["models"]["claude-test-backup"] = serde_json::json!({
            "provider": "anthropic", "input_usd_micro_per_mtok": 150_000, "output_usd_micro_per_mtok": 600_000
        });
        v["tiers"]["lite"] =
            serde_json::json!({"models": ["claude-haiku-5-5", "claude-test-backup"]});
        v
    }

    fn check(v: &serde_json::Value) -> Result<(), RoutingConfigError> {
        RoutingConfig::parse(&v.to_string())?.validate(&registry())
    }

    fn issue_of(v: &serde_json::Value) -> String {
        check(v).expect_err("refused").to_string()
    }

    #[test]
    fn the_config_that_ships_is_valid_and_priced() {
        check(&default_json()).expect("valid");
        let cfg = RoutingConfig::parse(EMBEDDED).expect("parses");
        for tier in Tier::ALL {
            assert!(cfg.primary(tier).is_some(), "{tier}");
        }
    }

    #[test]
    fn the_small_gemini_models_ship_at_their_vertex_list_prices() {
        // Cloud Billing Catalog, Vertex AI, SKU global online, read 2026-12-11 (item 373).
        let cfg = RoutingConfig::parse(EMBEDDED).expect("parses");
        let price = |name: &str| {
            let m = cfg.models.get(name).expect(name);
            (
                m.provider.as_str(),
                m.input_usd_micro_per_mtok,
                m.output_usd_micro_per_mtok,
            )
        };
        assert_eq!(
            price("gemini-3.5-flash-lite"),
            ("gemini", 300_000, 2_500_000)
        );
        assert_eq!(price("gemini-3.8-flash"), ("gemini", 1_500_000, 7_500_000));
        // Flash-Lite serves lite (`x-graphrt-pin-tier: lite`) as the hosted config does, Haiku
        // backs it up; 3.8 Flash is called by name only.
        let lite = &cfg.tiers.get(Tier::Lite).models;
        assert_eq!(lite[..], ["gemini-3.5-flash-lite", "claude-haiku-5-5"]);
        for tier in Tier::ALL {
            assert!(
                !cfg.tiers
                    .get(tier)
                    .models
                    .contains(&"gemini-3.8-flash".to_owned())
            );
        }
    }

    #[test]
    fn provider_cost_is_integer_math_rounded_up() {
        let m = ModelEntry {
            provider: "p".into(),
            input_usd_micro_per_mtok: 100_000,
            output_usd_micro_per_mtok: 500_000,
            vision: None,
        };
        // 3,800 in and 700 out: 380,000,000 + 350,000,000 = 730,000,000 / 1,000,000 = 730.
        assert_eq!(m.cost_usd_micro(3_800, 700), 730);
        assert_eq!(m.cost_usd_micro(1, 0), 1, "a started micro dollar counts");
        assert_eq!(m.cost_usd_micro(0, 0), 0);
        assert!(m.cost_usd_micro(u64::MAX, u64::MAX) > 0, "no overflow");
    }

    #[test]
    fn everything_wrong_is_reported_not_just_the_first() {
        let mut v = default_json();
        v["models"]["claude-haiku-5-5"]["input_usd_micro_per_mtok"] = serde_json::json!(0);
        v["tiers"]["pro"] = serde_json::json!({"models": []});
        v["jev"] = serde_json::json!({"confidence_floor": 1.5});
        let text = issue_of(&v);
        assert!(text.contains("needs a price above zero"), "{text}");
        assert!(text.contains("tier pro has no model"), "{text}");
        assert!(text.contains("confidence_floor"), "{text}");
    }

    #[test]
    fn a_model_in_a_tier_needs_a_price_and_a_provider_that_serves_it() {
        let mut v = default_json();
        v["tiers"]["lite"] = serde_json::json!({"models": ["claude-unknown-9"]});
        assert!(issue_of(&v).contains("claude-unknown-9, which has no price"));

        let mut v = default_json();
        v["models"]["claude-haiku-5-5"]["provider"] = serde_json::json!("openai");
        assert!(issue_of(&v).contains("is served by anthropic, not openai"));

        let mut v = default_json();
        v["models"]["grok-nowhere"] = serde_json::json!({
            "provider": "xai", "input_usd_micro_per_mtok": 1, "output_usd_micro_per_mtok": 1
        });
        assert!(issue_of(&v).contains("is not served by any provider"));

        let mut v = default_json();
        v["tiers"]["lite"] =
            serde_json::json!({"models": ["claude-haiku-5-5", "claude-haiku-5-5"]});
        assert!(issue_of(&v).contains("lists claude-haiku-5-5 twice"));
    }

    #[test]
    fn a_backup_dearer_than_the_tier_sells_for_is_refused_with_a_clear_message() {
        // Haiku is 100,000 in. With the plan's shares it sells at 100,000 / 0.5859 = 170,677,
        // so a backup at 170,000 is fine and one at 171,000 is not.
        let mut v = haiku_lite();
        v["models"]["claude-test-backup"]["input_usd_micro_per_mtok"] = serde_json::json!(170_000);
        check(&v).expect("under the sell price");
        v["models"]["claude-test-backup"]["input_usd_micro_per_mtok"] = serde_json::json!(171_000);
        let text = issue_of(&v);
        assert!(
            text.contains("backup claude-test-backup of tier lite"),
            "{text}"
        );
        assert!(
            text.contains("input tokens") && text.contains("would lose money"),
            "{text}"
        );
        // Output is checked on its own.
        let mut v = haiku_lite();
        v["models"]["claude-test-backup"]["output_usd_micro_per_mtok"] = serde_json::json!(900_000);
        assert!(issue_of(&v).contains("output tokens"));
    }

    #[test]
    fn the_guard_follows_the_margin_it_is_given() {
        let mut v = haiku_lite();
        v["models"]["claude-test-backup"]["input_usd_micro_per_mtok"] = serde_json::json!(171_000);
        // The plan's shares sell 100,000 at 170,677, so 171,000 is refused. With only a 50%
        // margin taken it sells at 200,000 and the same backup is fine.
        assert!(check(&v).is_err());
        v["pricing_guard"] = serde_json::json!({"margin_bp": 5000, "fee_bp": 0, "ppn_bp": 0});
        check(&v).expect("room enough");
        v["pricing_guard"] = serde_json::json!({"margin_bp": 9000, "fee_bp": 1000, "ppn_bp": 0});
        assert!(issue_of(&v).contains("must be below 10000"));
    }

    #[test]
    fn the_virtual_model_cannot_shadow_a_real_one() {
        let mut v = default_json();
        v["auto_model"] = serde_json::json!("claude-fast");
        assert!(issue_of(&v).contains("is the name of a real model"));
        v["auto_model"] = serde_json::json!("has space");
        assert!(issue_of(&v).contains("auto_model must be printable"));
    }

    #[test]
    fn tiers_must_not_get_cheaper_going_up() {
        let mut v = default_json();
        v["tiers"]["standard"] = serde_json::json!({"models": ["claude-haiku-5-5"]});
        v["tiers"]["lite"] = serde_json::json!({"models": ["claude-sonnet-5-5"]});
        assert!(issue_of(&v).contains("must not get cheaper going up"));
    }

    #[test]
    fn hints_and_keywords_are_checked_and_matched_in_lower_case() {
        let mut v = default_json();
        v["rules"]["hints"]["Bad Hint!"] = serde_json::json!("lite");
        assert!(issue_of(&v).contains("not a valid hint"));
        let mut v = default_json();
        v["rules"]["keywords"]["pro"] = serde_json::json!(["Architecture", " "]);
        assert!(issue_of(&v).contains("empty word"));
        let mut v = default_json();
        v["rules"]["keywords"]["pro"] = serde_json::json!(["ARCHITECTURE"]);
        v["rules"]["hints"]["Extract"] = serde_json::json!("lite");
        let cfg = RoutingConfig::parse(&v.to_string()).expect("parses");
        assert_eq!(cfg.rules.keywords.pro, vec!["architecture"]);
        assert!(cfg.rules.hints.contains_key("extract"));
    }

    #[test]
    fn a_parse_error_does_not_quote_the_input() {
        let err = RoutingConfig::parse("{\"version\": \"SECRET-TEXT\"}")
            .expect_err("refused")
            .to_string();
        assert!(!err.contains("SECRET-TEXT"), "{err}");
    }
}
