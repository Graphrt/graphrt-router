//! Hosted BYOK: the person stores provider keys in the console and chooses the models the
//! router may use. A request then goes to the provider with the person's key, and the person pays
//! the provider; Graphrt charges only the route fee, which is billing's business.
//!
//! The router stores nothing. Keys, mode and model pool live in billing (encrypted); the router
//! asks billing for them with the service token, remembers the answer for a few seconds
//! ([`ByokCache`]) and never logs a key. Everything here that decides something (which models
//! may serve a tier, whether an address is an Azure resource, whether a key looks like a key) is
//! a pure function with tests.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;
use tokio::time::Instant;

use crate::meter::{ByokWho, ConsoleError, Meter};
use crate::provider::{Credentials, compat};
use crate::routing::Tier;
use crate::routing::config::RoutingConfig;

/// Providers a key can be stored for. Each has an adapter in `provider/`; the last five are the
/// OpenAI compatible vendors of `provider/compat.rs`.
pub const PROVIDERS: [&str; 9] = [
    "anthropic",
    "openai",
    "azure",
    "gemini",
    "deepseek",
    "qwen",
    "moonshot",
    "zhipu",
    "minimax",
];
/// How long billing's answer about an account is remembered. A new key, a removed key or a
/// changed pool made through this router is forgotten at once; one made elsewhere shows within this.
pub const RESOLVE_TTL: Duration = Duration::from_secs(15);
const MAX_CACHED: usize = 5_000;
const MAX_POOL_MODELS: usize = 20;
const KEY_MIN: usize = 8;
const KEY_MAX: usize = 512;

/// The model of an Azure deployment of the person's own resource: `azure/<deployment>`. Their
/// deployment names are theirs, so these are accepted without being in the routing config.
const AZURE_PREFIX: &str = "azure/";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Credit,
    Byok,
}

/// A stored key as billing hands it to the router. `Debug` never shows the key.
#[derive(Clone, PartialEq, Eq)]
pub struct StoredKey {
    pub provider: String,
    pub api_key: String,
    pub endpoint: Option<String>,
    pub workspace_id: Option<String>,
}

impl fmt::Debug for StoredKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredKey")
            .field("provider", &self.provider)
            .field("api_key", &"<redacted>")
            .field("endpoint", &self.endpoint)
            .field("workspace_id", &self.workspace_id)
            .finish()
    }
}

impl StoredKey {
    #[must_use]
    pub fn credentials(&self) -> Credentials {
        Credentials {
            api_key: Some(self.api_key.clone()),
            endpoint: self.endpoint.clone(),
            workspace_id: self.workspace_id.clone(),
        }
    }
}

/// Models per tier name, in the order the person gave them (the first is tried first).
pub type Pool = BTreeMap<String, Vec<String>>;

/// What billing says about one account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolution {
    pub mode: Mode,
    pub pool: Pool,
    pub keys: Vec<StoredKey>,
    /// What this request pays for the route, 0 inside the free allowance.
    pub route_fee_micro: i64,
    /// False when the wallet cannot cover the route fee.
    pub can_pay_route: bool,
}

impl Resolution {
    /// Read billing's answer. `None` when it does not look like one: the caller treats that as
    /// billing being broken, never as "no BYOK".
    #[must_use]
    pub fn from_json(v: &Value) -> Option<Self> {
        let mode = match v["mode"].as_str()? {
            "credit" => Mode::Credit,
            "byok" => Mode::Byok,
            _ => return None,
        };
        let pool = serde_json::from_value::<Pool>(v["pool"].clone()).ok()?;
        let keys = v["keys"]
            .as_array()?
            .iter()
            .map(|k| {
                Some(StoredKey {
                    provider: k["provider"].as_str()?.to_owned(),
                    api_key: k["api_key"].as_str()?.to_owned(),
                    endpoint: k["endpoint"].as_str().map(str::to_owned),
                    workspace_id: k["workspace_id"].as_str().map(str::to_owned),
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            mode,
            pool,
            keys,
            route_fee_micro: v["route_fee_micro"].as_i64().unwrap_or(0),
            can_pay_route: v["can_pay_route"].as_bool().unwrap_or(true),
        })
    }

    pub(crate) fn key_for(&self, provider: &str) -> Option<&StoredKey> {
        self.keys.iter().find(|k| k.provider == provider)
    }
}

/// One place a BYOK request can go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub model: String,
    pub provider: String,
}

/// The tiers to look in for a request the scorer put in `wanted`: the tier itself, then the
/// tiers above (the task asked for that much quality), then the ones below, nearest first.
#[must_use]
pub fn tier_order(wanted: Tier) -> Vec<Tier> {
    let mut order = vec![wanted];
    let mut up = wanted.up();
    while let Some(t) = up {
        order.push(t);
        up = t.up();
    }
    let mut down = wanted.down();
    while let Some(t) = down {
        order.push(t);
        down = t.down();
    }
    order
}

/// The models, in order, that may serve a request of `wanted` tier: the person's pool for the
/// first tier that has a model whose provider has a stored key. Returns that tier too.
/// `provider_of` says which provider serves a model (`None`: the router does not serve it).
pub fn chain_for_tier(
    res: &Resolution,
    wanted: Tier,
    provider_of: &dyn Fn(&str) -> Option<String>,
) -> Option<(Tier, Vec<Step>)> {
    tier_order(wanted).into_iter().find_map(|tier| {
        let steps = usable(res, res.pool.get(tier.as_str())?, provider_of);
        (!steps.is_empty()).then_some((tier, steps))
    })
}

/// A request that names a model: it must be in the pool (any tier) and have a key. It has no
/// fallback, the person asked for exactly this model.
pub fn chain_for_model(
    res: &Resolution,
    model: &str,
    provider_of: &dyn Fn(&str) -> Option<String>,
) -> Option<Vec<Step>> {
    let listed = res
        .pool
        .values()
        .any(|models| models.iter().any(|m| m == model));
    if !listed {
        return None;
    }
    let steps = usable(res, &[model.to_owned()], provider_of);
    (!steps.is_empty()).then_some(steps)
}

/// The steps of one list of models: those the router serves and the person has a key for.
pub fn chain_for_pool(
    res: &Resolution,
    models: &[String],
    provider_of: &dyn Fn(&str) -> Option<String>,
) -> Vec<Step> {
    usable(res, models, provider_of)
}

fn usable(
    res: &Resolution,
    models: &[String],
    provider_of: &dyn Fn(&str) -> Option<String>,
) -> Vec<Step> {
    models
        .iter()
        .filter_map(|model| {
            let provider = provider_of(model)?;
            res.key_for(&provider)?;
            Some(Step {
                model: model.clone(),
                provider,
            })
        })
        .collect()
}

/// The credentials of a step, from the stored key of its provider.
#[must_use]
pub fn credentials_for(res: &Resolution, step: &Step) -> Option<Credentials> {
    res.key_for(&step.provider).map(StoredKey::credentials)
}

// ------------------------------------------------------------------ what a person may save

/// A model the console offers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CatalogEntry {
    pub model: String,
    pub provider: String,
    /// The tier the routing config puts it in, `None` when it is in no tier.
    pub tier: Option<&'static str>,
}

/// The models a person may put in a pool: the ones of the routing config, whichever tier.
#[must_use]
pub fn catalog(cfg: &RoutingConfig) -> Vec<CatalogEntry> {
    let mut out: Vec<CatalogEntry> = cfg
        .models
        .iter()
        .filter(|(_, entry)| PROVIDERS.contains(&entry.provider.as_str()))
        .map(|(model, entry)| CatalogEntry {
            model: model.clone(),
            provider: entry.provider.clone(),
            tier: Tier::ALL
                .iter()
                .find(|t| cfg.tiers.get(**t).models.contains(model))
                .map(|t| t.as_str()),
        })
        .collect();
    out.sort_by(|a, b| (a.tier, &a.model).cmp(&(b.tier, &b.model)));
    out
}

/// [`catalog`], plus the models of the OpenAI compatible vendors that `serves` (the router has
/// the vendor switched on). They are in no tier until the routing config puts them in one, so a
/// person can choose them for their own keys without them being part of hosted routing.
#[must_use]
pub fn catalog_with_vendors(
    cfg: &RoutingConfig,
    serves: &dyn Fn(&str) -> bool,
) -> Vec<CatalogEntry> {
    let mut out = catalog(cfg);
    for vendor in &compat::VENDORS {
        for known in vendor.models {
            if serves(known.id) && !out.iter().any(|c| c.model == known.id) {
                out.push(CatalogEntry {
                    model: known.id.to_owned(),
                    provider: vendor.id.to_owned(),
                    tier: None,
                });
            }
        }
    }
    out.sort_by(|a, b| (a.tier, &a.model).cmp(&(b.tier, &b.model)));
    out
}

/// An Anthropic workspace id, for a key that is not scoped to one.
#[must_use]
pub fn valid_workspace_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// A deployment name of the person's own Azure resource.
fn valid_azure_model(model: &str) -> bool {
    model.strip_prefix(AZURE_PREFIX).is_some_and(|name| {
        (1..=64).contains(&name.len())
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
    })
}

/// Check a pool before it is saved. Returns the pool cleaned (no repeats, known tiers, empty
/// tiers dropped) or the reason, with the model or tier it is about.
pub fn check_pool(pool: &Pool, catalog: &[CatalogEntry]) -> Result<Pool, String> {
    let mut clean = Pool::new();
    for (tier, models) in pool {
        if !Tier::ALL.iter().any(|t| t.as_str() == tier) {
            return Err(format!("unknown tier {tier}"));
        }
        let mut list: Vec<String> = Vec::new();
        for m in models {
            let m = m.trim();
            // A vendor's newer model can be saved before the catalog knows its name.
            let offered = catalog.iter().any(|c| c.model == m)
                || valid_azure_model(m)
                || compat::valid_model_name(m);
            if !offered {
                return Err(format!("the model {m} is not offered"));
            }
            if !list.iter().any(|x| x == m) {
                list.push(m.to_owned());
            }
        }
        if list.len() > MAX_POOL_MODELS {
            return Err(format!("at most {MAX_POOL_MODELS} models per tier"));
        }
        if !list.is_empty() {
            clean.insert(tier.clone(), list);
        }
    }
    Ok(clean)
}

/// The provider of a model of the pool, for checking that a key exists before BYOK is switched on.
#[must_use]
pub fn provider_in_catalog(model: &str, catalog: &[CatalogEntry]) -> Option<String> {
    catalog
        .iter()
        .find(|c| c.model == model)
        .map(|c| c.provider.clone())
        .or_else(|| valid_azure_model(model).then(|| "azure".to_owned()))
        .or_else(|| {
            compat::valid_model_name(model)
                .then(|| compat::vendor_of_model(model).map(|v| v.id.to_owned()))
                .flatten()
        })
}

/// What a key has to look like before billing stores it. Providers do the real check on the first
/// call; this keeps junk, whitespace and a pasted `Bearer ` out.
pub fn check_key(provider: &str, api_key: &str) -> Result<String, &'static str> {
    if !PROVIDERS.contains(&provider) {
        return Err("unknown provider");
    }
    let key = api_key.trim();
    if key.len() < KEY_MIN || key.len() > KEY_MAX {
        return Err("a key is 8 to 512 characters");
    }
    if key.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("a key has no spaces or line breaks");
    }
    if key.to_ascii_lowercase().starts_with("bearer") {
        return Err("paste the key only, without Bearer");
    }
    Ok(key.to_owned())
}

/// The address of a person's Azure OpenAI resource. Only `https://<name>.openai.azure.com` or
/// `https://<name>.cognitiveservices.azure.com`, nothing else: the router connects to it with a
/// key, so an address the person types must never be a way to reach an internal host.
pub fn azure_endpoint(raw: &str) -> Result<String, &'static str> {
    let raw = raw.trim().trim_end_matches('/');
    let host = raw
        .strip_prefix("https://")
        .ok_or("the address must start with https://")?;
    // Origin only: no path, query, port or credentials.
    if host.contains(['/', '?', '#', '@', ':', '\\', ' ']) {
        return Err(
            "use the plain address of the resource, for example https://name.openai.azure.com",
        );
    }
    let name = host
        .strip_suffix(".openai.azure.com")
        .or_else(|| host.strip_suffix(".cognitiveservices.azure.com"))
        .ok_or("the address must end in .openai.azure.com or .cognitiveservices.azure.com")?;
    let ok = !name.is_empty()
        && name.len() <= 63
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-');
    if !ok {
        return Err("that is not a resource name");
    }
    Ok(format!("https://{}", host.to_ascii_lowercase()))
}

// -------------------------------------------------------------------------------- the cache

type Slot = (Instant, Arc<Resolution>);

/// Remembers what billing said about an account for [`RESOLVE_TTL`]. Holds decrypted keys, so it
/// is memory only and short; a changed setting made through this router clears the account.
#[derive(Default)]
pub struct ByokCache {
    entries: Mutex<HashMap<String, Slot>>,
}

impl ByokCache {
    /// What billing says about the owner (an account, or a team). The caller has already
    /// checked who may use this owner (the guard and `principal`); a hit skips billing's own
    /// proof check for up to [`RESOLVE_TTL`].
    pub async fn resolve(
        &self,
        meter: &dyn Meter,
        who: &ByokWho<'_>,
    ) -> Result<Arc<Resolution>, ConsoleError> {
        let slot = who.cache_key();
        {
            let mut map = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
            match map.get(&slot) {
                Some((until, hit)) if *until > Instant::now() => return Ok(Arc::clone(hit)),
                Some(_) => {
                    map.remove(&slot);
                }
                None => {}
            }
        }
        let value = meter.byok_resolve(who).await?;
        let res = Resolution::from_json(&value)
            .map(Arc::new)
            .ok_or_else(|| ConsoleError::Rejected("unreadable byok answer".into()))?;
        let mut map = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if map.len() >= MAX_CACHED {
            let now = Instant::now();
            map.retain(|_, (until, _)| *until > now);
            if map.len() >= MAX_CACHED {
                map.clear();
            }
        }
        map.insert(slot, (Instant::now() + RESOLVE_TTL, Arc::clone(&res)));
        Ok(res)
    }

    pub fn forget(&self, who: &ByokWho<'_>) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&who.cache_key());
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use serde_json::json;

    fn provider_of(model: &str) -> Option<String> {
        match model {
            m if m.starts_with("claude-") => Some("anthropic".into()),
            m if m.starts_with("gpt-") => Some("openai".into()),
            m if m.starts_with("azure/") => Some("azure".into()),
            _ => None,
        }
    }

    fn res(pool: &[(&str, &[&str])], providers: &[&str]) -> Resolution {
        Resolution {
            mode: Mode::Byok,
            pool: pool
                .iter()
                .map(|(t, ms)| {
                    (
                        (*t).to_owned(),
                        ms.iter().map(|m| (*m).to_owned()).collect(),
                    )
                })
                .collect(),
            keys: providers
                .iter()
                .map(|p| StoredKey {
                    provider: (*p).to_owned(),
                    api_key: format!("key-for-{p}-0000"),
                    endpoint: None,
                    workspace_id: None,
                })
                .collect(),
            route_fee_micro: 0,
            can_pay_route: true,
        }
    }

    #[test]
    fn tier_order_is_same_then_up_then_down() {
        assert_eq!(
            tier_order(Tier::Lite),
            [Tier::Lite, Tier::Standard, Tier::Pro]
        );
        assert_eq!(
            tier_order(Tier::Standard),
            [Tier::Standard, Tier::Pro, Tier::Lite]
        );
        assert_eq!(
            tier_order(Tier::Pro),
            [Tier::Pro, Tier::Standard, Tier::Lite]
        );
    }

    #[test]
    fn the_tier_pool_serves_the_tier_in_the_persons_order() {
        let r = res(
            &[("lite", &["gpt-5.6-luna", "claude-haiku-5-5"])],
            &["anthropic", "openai"],
        );
        let (tier, steps) = chain_for_tier(&r, Tier::Lite, &provider_of).unwrap();
        assert_eq!(tier, Tier::Lite);
        assert_eq!(
            steps.iter().map(|s| s.model.as_str()).collect::<Vec<_>>(),
            ["gpt-5.6-luna", "claude-haiku-5-5"]
        );
    }

    #[test]
    fn a_model_without_a_key_is_skipped() {
        let r = res(
            &[("lite", &["gpt-5.6-luna", "claude-haiku-5-5"])],
            &["anthropic"],
        );
        let (_, steps) = chain_for_tier(&r, Tier::Lite, &provider_of).unwrap();
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].provider, "anthropic");
    }

    #[test]
    fn an_empty_tier_goes_up_before_it_goes_down() {
        let r = res(
            &[
                ("standard", &["claude-sonnet-5-5"]),
                ("pro", &["claude-opus-5-5"]),
            ],
            &["anthropic"],
        );
        let (tier, _) = chain_for_tier(&r, Tier::Lite, &provider_of).unwrap();
        assert_eq!(tier, Tier::Standard);
        let r = res(&[("lite", &["claude-haiku-5-5"])], &["anthropic"]);
        let (tier, _) = chain_for_tier(&r, Tier::Pro, &provider_of).unwrap();
        assert_eq!(tier, Tier::Lite);
    }

    #[test]
    fn nothing_usable_is_none() {
        let r = res(&[("lite", &["claude-haiku-5-5"])], &["openai"]);
        assert!(chain_for_tier(&r, Tier::Lite, &provider_of).is_none());
        assert!(chain_for_tier(&res(&[], &["openai"]), Tier::Lite, &provider_of).is_none());
        // A model the router does not serve is dropped, not a crash.
        let r = res(&[("lite", &["mystery-1"])], &["openai"]);
        assert!(chain_for_tier(&r, Tier::Lite, &provider_of).is_none());
    }

    #[test]
    fn a_named_model_must_be_in_the_pool_and_has_no_fallback() {
        let r = res(
            &[("standard", &["claude-sonnet-5-5", "gpt-5.6-terra"])],
            &["anthropic", "openai"],
        );
        let steps = chain_for_model(&r, "gpt-5.6-terra", &provider_of).unwrap();
        assert_eq!(steps.len(), 1);
        assert!(
            chain_for_model(&r, "claude-opus-5-5", &provider_of).is_none(),
            "not in the pool"
        );
        let no_key = res(&[("standard", &["claude-sonnet-5-5"])], &["openai"]);
        assert!(chain_for_model(&no_key, "claude-sonnet-5-5", &provider_of).is_none());
    }

    #[test]
    fn credentials_carry_the_key_of_the_provider_only() {
        let mut r = res(&[("lite", &["azure/my-deploy"])], &["azure", "anthropic"]);
        r.keys[0].endpoint = Some("https://x.openai.azure.com".into());
        let step = Step {
            model: "azure/my-deploy".into(),
            provider: "azure".into(),
        };
        let c = credentials_for(&r, &step).unwrap();
        assert_eq!(c.api_key.as_deref(), Some("key-for-azure-0000"));
        assert_eq!(c.endpoint.as_deref(), Some("https://x.openai.azure.com"));
        assert!(!format!("{c:?}").contains("key-for-azure"));
        assert!(
            credentials_for(
                &r,
                &Step {
                    model: "gemini-x".into(),
                    provider: "gemini".into()
                }
            )
            .is_none()
        );
    }

    #[test]
    fn azure_addresses_are_only_azure() {
        assert_eq!(
            azure_endpoint("https://My-Res.openai.azure.com/").unwrap(),
            "https://my-res.openai.azure.com"
        );
        assert_eq!(
            azure_endpoint(" https://r1.cognitiveservices.azure.com ").unwrap(),
            "https://r1.cognitiveservices.azure.com"
        );
        for bad in [
            "http://r.openai.azure.com",
            "https://openai.azure.com",
            "https://.openai.azure.com",
            "https://evil.example.com",
            "https://r.openai.azure.com.evil.com",
            "https://evil.com/.openai.azure.com",
            "https://user@r.openai.azure.com",
            "https://r.openai.azure.com:8443",
            "https://r.openai.azure.com/openai",
            "https://r.openai.azure.com?x=1",
            "https://169.254.169.254",
            "https://localhost",
            "https://-r.openai.azure.com",
            "r.openai.azure.com",
            "",
        ] {
            assert!(azure_endpoint(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn workspace_ids_are_plain() {
        assert!(valid_workspace_id("wrkspc_01Abc-9"));
        for bad in ["", "a b", "a/b", "x\ny", &"x".repeat(65)] {
            assert!(!valid_workspace_id(bad), "{bad}");
        }
    }

    #[test]
    fn keys_are_checked_for_shape() {
        assert_eq!(
            check_key("anthropic", "  sk-ant-abcdefgh  ").unwrap(),
            "sk-ant-abcdefgh"
        );
        for (p, k) in [
            ("anthropic", "short"),
            ("anthropic", "has space inside"),
            ("anthropic", "line\nbreak-key-1"),
            ("anthropic", "Bearer sk-ant-abcdef"),
            ("anthropic", &"x".repeat(513)),
            ("mistral", "sk-abcdefghij"),
        ] {
            assert!(check_key(p, k).is_err(), "{p} {k}");
        }
    }

    fn cat() -> Vec<CatalogEntry> {
        vec![
            CatalogEntry {
                model: "claude-haiku-5-5".into(),
                provider: "anthropic".into(),
                tier: Some("lite"),
            },
            CatalogEntry {
                model: "gpt-5.6-luna".into(),
                provider: "openai".into(),
                tier: Some("lite"),
            },
        ]
    }

    #[test]
    fn a_pool_is_checked_against_the_catalog() {
        let p = |t: &str, ms: &[&str]| {
            Pool::from([(t.to_owned(), ms.iter().map(|m| (*m).to_owned()).collect())])
        };
        let clean = check_pool(
            &p(
                "lite",
                &[" claude-haiku-5-5", "claude-haiku-5-5", "azure/my-deploy"],
            ),
            &cat(),
        )
        .unwrap();
        assert_eq!(clean["lite"], ["claude-haiku-5-5", "azure/my-deploy"]);
        assert!(check_pool(&p("lite", &["gpt-9-secret"]), &cat()).is_err());
        assert!(check_pool(&p("ultra", &["claude-haiku-5-5"]), &cat()).is_err());
        assert!(check_pool(&p("lite", &["azure/../etc"]), &cat()).is_err());
        assert!(check_pool(&p("lite", &["azure/"]), &cat()).is_err());
        assert!(check_pool(&p("pro", &[]), &cat()).unwrap().is_empty());
        let many: Vec<String> = (0..21).map(|i| format!("azure/d{i}")).collect();
        assert!(check_pool(&Pool::from([("lite".to_owned(), many)]), &cat()).is_err());
    }

    #[test]
    fn providers_are_found_for_catalog_and_azure_models() {
        assert_eq!(
            provider_in_catalog("gpt-5.6-luna", &cat()).as_deref(),
            Some("openai")
        );
        assert_eq!(
            provider_in_catalog("azure/d1", &cat()).as_deref(),
            Some("azure")
        );
        assert_eq!(provider_in_catalog("nope", &cat()), None);
    }

    #[test]
    fn billings_answer_is_read_and_a_key_never_prints() {
        let v = json!({"mode": "byok", "pool": {"lite": ["claude-haiku-5-5"]},
            "keys": [{"provider": "anthropic", "api_key": "sk-ant-SECRET-1234", "endpoint": null}],
            "route_fee_micro": 8_000_000, "can_pay_route": false});
        let r = Resolution::from_json(&v).unwrap();
        assert_eq!(
            (r.mode, r.route_fee_micro, r.can_pay_route),
            (Mode::Byok, 8_000_000, false)
        );
        assert!(!format!("{r:?}").contains("SECRET"));
        assert!(Resolution::from_json(&json!({"mode": "weird", "pool": {}, "keys": []})).is_none());
        assert!(
            Resolution::from_json(
                &json!({"mode": "byok", "pool": {}, "keys": [{"provider": "x"}]})
            )
            .is_none()
        );
        assert!(Resolution::from_json(&json!({})).is_none());
    }
}
