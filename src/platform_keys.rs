//! Platform provider keys: the keys Graphrt pays a provider with, kept by billing
//! (`docs/platform-keys.md`). One provider can have many, each with a weight.
//!
//! The router reads the active ones from `GET /v1/service/platform-keys` at start and then every
//! `ROUTER_PLATFORM_KEYS_REFRESH_SECS`, with `If-None-Match`, and keeps the last good list in
//! memory only. Per provider:
//!
//! - the list has keys for it: one of them is picked for each call, at random by weight, among
//!   the keys that are not paused, and the environment key of that provider is not used;
//! - the list has none (or no good answer came yet): the environment key, as before.
//!
//! A key the provider refused (401/403), rate limited (429) or said is out of credit is paused by
//! its own breaker, and the call goes to another key of the same provider before the next
//! provider of the fallback list. A billing that cannot be reached, answers 5xx, 403, 404 or
//! `not_configured` changes nothing: the last good list stays (or the environment keys, before
//! the first one).
//!
//! The value of a key is never logged, never in a metric and never in an admin answer. Keys are
//! named by `id` and `label`, and the admin API shows the last four characters with them.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, SystemTime};

use reqwest::{Client, StatusCode, header};
use serde_json::Value;
use tokio::time::Instant;

use crate::provider::{Credentials, ProviderError};

/// How often billing is asked for the list when nothing says otherwise.
pub const DEFAULT_REFRESH: Duration = Duration::from_secs(60);
/// How long a key the provider refused (or that has no credit) is left alone. Long: such a key
/// rarely comes back by itself, and when it does a probe finds it.
pub const REFUSED_PAUSE: Duration = Duration::from_secs(300);
/// The longest a `Retry-After` may pause a rate limited key.
pub const MAX_RATE_LIMIT_PAUSE: Duration = Duration::from_secs(300);
/// The default pause of a rate limited key without a longer `Retry-After`.
pub const DEFAULT_RATE_LIMIT_PAUSE: Duration = Duration::from_secs(20);
/// More keys than this in one answer is not a list billing would send (50 per provider).
const MAX_KEYS: usize = 1_000;

/// One active key, as billing sent it.
pub struct PlatformKey {
    pub id: String,
    pub provider: String,
    pub label: String,
    /// 1 to 1000.
    pub weight: u32,
    api_key: String,
    /// Azure only: the address of the resource, checked like a BYOK address.
    pub endpoint: Option<String>,
    /// Anthropic only.
    pub workspace_id: Option<String>,
}

impl fmt::Debug for PlatformKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PlatformKey")
            .field("id", &self.id)
            .field("provider", &self.provider)
            .field("label", &self.label)
            .field("weight", &self.weight)
            .field("api_key", &"<redacted>")
            .field("endpoint", &self.endpoint)
            .field("workspace_id", &self.workspace_id)
            .finish()
    }
}

impl PlatformKey {
    /// The credentials of one call with this key.
    #[must_use]
    pub fn credentials(&self) -> Credentials {
        Credentials {
            api_key: Some(self.api_key.clone()),
            endpoint: self.endpoint.clone(),
            workspace_id: self.workspace_id.clone(),
        }
    }

    /// The names of the fields that make this key call differently from `before`: its value, its
    /// endpoint or its Anthropic workspace. Only names, never a value, so the list can be logged.
    fn changed_since(&self, before: &PlatformKey) -> Vec<&'static str> {
        let mut changed = Vec::new();
        if self.api_key != before.api_key {
            changed.push("api_key");
        }
        if self.endpoint != before.endpoint {
            changed.push("endpoint");
        }
        if self.workspace_id != before.workspace_id {
            changed.push("workspace_id");
        }
        changed
    }

    /// The last four characters of the value, as billing shows them to HQ.
    #[must_use]
    pub fn last4(&self) -> String {
        let chars: Vec<char> = self.api_key.chars().collect();
        chars[chars.len().saturating_sub(4)..].iter().collect()
    }
}

fn plain(text: &str, max: usize) -> bool {
    (1..=max).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
}

fn provider_id(text: &str) -> bool {
    (1..=32).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

fn optional_text<'a>(v: &'a Value, field: &str) -> Result<Option<&'a str>, &'static str> {
    match &v[field] {
        Value::Null => Ok(None),
        Value::String(s) if s.trim().is_empty() => Ok(None),
        Value::String(s) => Ok(Some(s.as_str())),
        _ => Err("a field has the wrong type"),
    }
}

/// One key of billing's answer, or why it is not used.
fn read_key(v: &Value) -> Result<PlatformKey, &'static str> {
    let id = v["id"].as_str().filter(|s| plain(s, 64)).ok_or("bad id")?;
    let provider = v["provider"]
        .as_str()
        .filter(|s| provider_id(s))
        .ok_or("bad provider")?;
    let label = v["label"]
        .as_str()
        .map(str::trim)
        .filter(|s| (1..=80).contains(&s.chars().count()) && !s.chars().any(char::is_control))
        .ok_or("bad label")?;
    let weight = v["weight"]
        .as_u64()
        .filter(|w| (1..=1000).contains(w))
        .and_then(|w| u32::try_from(w).ok())
        .ok_or("bad weight")?;
    let api_key = v["api_key"]
        .as_str()
        .map(str::trim)
        .filter(|s| (8..=512).contains(&s.len()) && !s.chars().any(char::is_control))
        .ok_or("bad value")?;
    let endpoint = match (provider, optional_text(v, "endpoint")?) {
        ("azure", Some(raw)) => Some(crate::byok::azure_endpoint(raw).map_err(|_| "bad endpoint")?),
        ("azure", None) => return Err("azure needs an endpoint"),
        (_, Some(_)) => return Err("endpoint on a provider that takes none"),
        (_, None) => None,
    };
    let workspace_id = match (provider, optional_text(v, "workspace_id")?) {
        ("anthropic", Some(w)) if crate::byok::valid_workspace_id(w) => Some(w.to_owned()),
        ("anthropic", Some(_)) => return Err("bad workspace id"),
        (_, Some(_)) => return Err("workspace id on a provider that takes none"),
        (_, None) => None,
    };
    Ok(PlatformKey {
        id: id.to_owned(),
        provider: provider.to_owned(),
        label: label.to_owned(),
        weight,
        api_key: api_key.to_owned(),
        endpoint,
        workspace_id,
    })
}

/// The active keys of one answer of billing, and its revision.
#[derive(Debug)]
pub struct KeySet {
    pub revision: String,
    keys: Vec<Arc<PlatformKey>>,
}

impl KeySet {
    /// Read billing's answer. `None` when it is not one (the caller keeps what it had). A key
    /// that does not pass the checks is left out, and said in the log by its id.
    #[must_use]
    pub fn from_json(v: &Value) -> Option<Self> {
        let revision = v["revision"]
            .as_str()
            .filter(|r| (1..=128).contains(&r.len()) && r.bytes().all(|b| b.is_ascii_graphic()))?;
        let list = v["keys"].as_array()?;
        if list.len() > MAX_KEYS {
            return None;
        }
        let mut seen: HashSet<String> = HashSet::new();
        let mut keys = Vec::with_capacity(list.len());
        for item in list {
            match read_key(item) {
                Ok(key) if seen.insert(key.id.clone()) => keys.push(Arc::new(key)),
                Ok(key) => tracing::warn!(
                    target: "graphrt_router::platform_keys",
                    key_id = %key.id,
                    "platform key listed twice, the second is left out"
                ),
                Err(why) => tracing::warn!(
                    target: "graphrt_router::platform_keys",
                    key_id = item["id"].as_str().filter(|s| plain(s, 64)),
                    provider = item["provider"].as_str().filter(|s| provider_id(s)),
                    reason = why,
                    "platform key left out, it does not pass the checks"
                ),
            }
        }
        Some(Self {
            revision: revision.to_owned(),
            keys,
        })
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    fn of<'a>(&'a self, provider: &'a str) -> impl Iterator<Item = &'a Arc<PlatformKey>> + 'a {
        self.keys.iter().filter(move |k| k.provider == provider)
    }

    fn providers(&self) -> Vec<&str> {
        let mut out: Vec<&str> = self.keys.iter().map(|k| k.provider.as_str()).collect();
        out.sort_unstable();
        out.dedup();
        out
    }
}

/// Whether an error says something about the key rather than the provider: refused, rate
/// limited, out of credit, or set up wrong (an Anthropic workspace the key does not belong to).
/// Another key of the same provider may well work.
#[must_use]
pub fn is_key_failure(err: &ProviderError) -> bool {
    matches!(
        err,
        ProviderError::Auth
            | ProviderError::RateLimited { .. }
            | ProviderError::Unavailable("billing" | "key_config")
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Closed,
    Open { until: Instant },
    HalfOpen { probing: bool },
}

#[derive(Debug, Clone, Copy)]
struct KeyHealth {
    phase: Phase,
    failures_total: u64,
    last_failure_at: Option<SystemTime>,
    last_reason: Option<&'static str>,
}

impl Default for KeyHealth {
    fn default() -> Self {
        Self {
            phase: Phase::Closed,
            failures_total: 0,
            last_failure_at: None,
            last_reason: None,
        }
    }
}

/// How one key stands, for the admin API. Never the value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyStatus {
    pub id: String,
    pub label: String,
    pub weight: u32,
    pub last4: String,
    /// `closed`, `open` or `half_open`, the words of the provider breakers.
    pub state: &'static str,
    /// Why it was last paused: `auth`, `rate_limited` or `billing`.
    pub last_reason: Option<&'static str>,
    pub failures_total: u64,
    pub last_failure_at: Option<SystemTime>,
    pub retry_after: Option<Duration>,
}

/// What the last asks of billing came to, for the admin API and the log.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceStatus {
    /// The revision in use. `None` before the first good answer.
    pub revision: Option<String>,
    pub last_ok_at: Option<SystemTime>,
    /// Why the last ask failed, when it did: `unreachable`, `unauthorized`, `forbidden`,
    /// `not_found`, `not_configured`, `unavailable`, `refused`, `unreadable`.
    pub last_error: Option<&'static str>,
    pub last_error_at: Option<SystemTime>,
}

/// Where the router's own key for a provider comes from right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeySource {
    /// Platform keys from billing.
    Billing,
    /// The environment variable of the provider (or none).
    Env,
    /// Cloud credentials (Vertex AI for Gemini): platform keys of this provider are not used.
    Cloud,
}

impl KeySource {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            KeySource::Billing => "billing",
            KeySource::Env => "env",
            KeySource::Cloud => "cloud",
        }
    }
}

/// What [`KeyRing::pick`] found for a call.
pub enum KeyPick<'a> {
    /// The provider has no platform key: use its environment key, as before.
    Env,
    /// Use this key, and say how it went.
    Key(KeyLease<'a>),
    /// The provider has platform keys, and every one is paused (or failed for this request).
    Exhausted { retry_after: Duration },
}

/// One call with a platform key. Say how it went with `success` or `failure`; dropping it
/// without saying gives back a probe.
pub struct KeyLease<'a> {
    ring: &'a KeyRing,
    key: Arc<PlatformKey>,
    probe: bool,
    done: bool,
}

impl KeyLease<'_> {
    #[must_use]
    pub fn key(&self) -> &PlatformKey {
        &self.key
    }

    #[must_use]
    pub fn credentials(&self) -> Credentials {
        self.key.credentials()
    }

    /// The provider answered with this key (even a refusal of the request: the key works).
    pub fn success(mut self) {
        self.done = true;
        self.ring.on_success(&self.key.id);
    }

    /// The provider refused this key, rate limited it, or said it has no credit: pause it.
    pub fn failure(mut self, err: &ProviderError) {
        self.done = true;
        self.ring.on_failure(&self.key, err);
    }
}

impl Drop for KeyLease<'_> {
    fn drop(&mut self) {
        if !self.done && self.probe {
            self.ring.give_back_probe(&self.key.id);
        }
    }
}

/// The platform keys in use and the breaker of each one.
pub struct KeyRing {
    set: RwLock<Option<Arc<KeySet>>>,
    health: Mutex<HashMap<String, KeyHealth>>,
    /// Providers whose router calls do not take a key (Gemini on Vertex AI).
    cloud: RwLock<Vec<String>>,
    source: Mutex<SourceStatus>,
    rate_limit_pause_ms: AtomicU64,
}

impl Default for KeyRing {
    fn default() -> Self {
        Self {
            set: RwLock::new(None),
            health: Mutex::new(HashMap::new()),
            cloud: RwLock::new(Vec::new()),
            source: Mutex::new(SourceStatus::default()),
            rate_limit_pause_ms: AtomicU64::new(millis(DEFAULT_RATE_LIMIT_PAUSE)),
        }
    }
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// A random number for the weighted pick (`uuid` v4 reads the system's random source).
fn roll() -> u64 {
    let bits = uuid::Uuid::new_v4().as_u128();
    // Truncation is the point: any 64 of the random bits will do.
    #[allow(clippy::cast_possible_truncation)]
    let low = bits as u64;
    low
}

/// The same number for the same conversation, spread evenly over all of them.
fn sticky_roll(conversation: &str) -> u64 {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(conversation.as_bytes());
    let mut first = [0u8; 8];
    first.copy_from_slice(&digest[..8]);
    u64::from_be_bytes(first)
}

impl KeyRing {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Platform keys of this provider are not used: its router calls go with cloud credentials.
    pub fn set_cloud(&self, provider: &str) {
        let mut cloud = self.cloud.write().unwrap_or_else(PoisonError::into_inner);
        if !cloud.iter().any(|p| p == provider) {
            cloud.push(provider.to_owned());
        }
    }

    /// How long a rate limited key is paused when its `Retry-After` asks for less.
    pub fn set_rate_limit_pause(&self, pause: Duration) {
        self.rate_limit_pause_ms
            .store(millis(pause), Ordering::Relaxed);
    }

    fn is_cloud(&self, provider: &str) -> bool {
        self.cloud
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|p| p == provider)
    }

    fn current(&self) -> Option<Arc<KeySet>> {
        self.set
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn health(&self) -> std::sync::MutexGuard<'_, HashMap<String, KeyHealth>> {
        self.health.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The revision in use, for `If-None-Match`.
    #[must_use]
    pub fn revision(&self) -> Option<String> {
        self.current().map(|s| s.revision.clone())
    }

    /// Use this list from now on. The breakers of keys that are gone are forgotten; those of
    /// keys that stay keep their state.
    pub fn install(&self, set: KeySet) {
        let ids: HashSet<&str> = set.keys.iter().map(|k| k.id.as_str()).collect();
        let before = self.current();
        {
            let mut health = self.health();
            health.retain(|id, _| ids.contains(id.as_str()));
            // A key whose value, endpoint or workspace was edited is another way of calling: its
            // pause was earned by the old settings, so it starts closed again. A key that did not
            // change keeps its breaker.
            if let Some(before) = before.as_deref() {
                for key in &set.keys {
                    let Some(old) = before.keys.iter().find(|k| k.id == key.id) else {
                        continue;
                    };
                    let changed = key.changed_since(old);
                    if !changed.is_empty() && health.remove(&key.id).is_some() {
                        tracing::info!(
                            target: "graphrt_router::platform_keys",
                            provider = %key.provider,
                            key_id = %key.id,
                            label = %key.label,
                            changed = %changed.join(","),
                            "platform key changed, its breaker starts closed again"
                        );
                    }
                }
            }
        }
        let mut per_provider: Vec<String> = Vec::new();
        for provider in set.providers() {
            per_provider.push(format!("{provider}:{}", set.of(provider).count()));
        }
        tracing::info!(
            target: "graphrt_router::platform_keys",
            revision = %set.revision,
            keys = set.len(),
            providers = %per_provider.join(","),
            "platform keys in use"
        );
        *self.set.write().unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(set));
    }

    /// Where the router's own key for `provider` comes from right now.
    #[must_use]
    pub fn source_of(&self, provider: &str) -> KeySource {
        if self.is_cloud(provider) {
            KeySource::Cloud
        } else if self
            .current()
            .is_some_and(|s| s.of(provider).next().is_some())
        {
            KeySource::Billing
        } else {
            KeySource::Env
        }
    }

    /// The provider is served with platform keys from billing.
    #[must_use]
    pub fn has_keys(&self, provider: &str) -> bool {
        self.source_of(provider) == KeySource::Billing
    }

    /// A key for one call to `provider`, skipping the ones in `failed` (they failed for this
    /// request already).
    pub fn pick(&self, provider: &str, failed: &[String]) -> KeyPick<'_> {
        self.pick_with(provider, failed, roll())
    }

    /// [`KeyRing::pick`] that gives the same key to every call of one conversation while the
    /// keys stand as they are. Prompt caches are kept per Anthropic workspace and thinking blocks
    /// per organization, so a Claude Code session that moved between keys would pay a cache write
    /// on every turn and could be refused. `None` picks at random, like [`KeyRing::pick`].
    pub fn pick_sticky(
        &self,
        provider: &str,
        failed: &[String],
        conversation: Option<&str>,
    ) -> KeyPick<'_> {
        let roll = conversation.map_or_else(roll, sticky_roll);
        self.pick_with(provider, failed, roll)
    }

    /// [`KeyRing::pick`] with the random number given, for tests.
    pub fn pick_with(&self, provider: &str, failed: &[String], roll: u64) -> KeyPick<'_> {
        if self.is_cloud(provider) {
            return KeyPick::Env;
        }
        let Some(set) = self.current() else {
            return KeyPick::Env;
        };
        let keys: Vec<&Arc<PlatformKey>> = set.of(provider).collect();
        if keys.is_empty() {
            return KeyPick::Env;
        }
        let now = Instant::now();
        let mut health = self.health();
        let mut eligible: Vec<(&Arc<PlatformKey>, bool)> = Vec::with_capacity(keys.len());
        let mut soonest: Option<Duration> = None;
        for key in keys {
            if failed.iter().any(|f| *f == key.id) {
                continue;
            }
            let phase = health.get(&key.id).map_or(Phase::Closed, |h| h.phase);
            match phase {
                Phase::Closed => eligible.push((key, false)),
                Phase::Open { until } if now >= until => eligible.push((key, true)),
                Phase::HalfOpen { probing: false } => eligible.push((key, true)),
                Phase::Open { until } => {
                    let left = until - now;
                    soonest = Some(soonest.map_or(left, |s| s.min(left)));
                }
                Phase::HalfOpen { probing: true } => {
                    let left = Duration::from_secs(1);
                    soonest = Some(soonest.map_or(left, |s| s.min(left)));
                }
            }
        }
        // A key that works is asked before a paused one is probed.
        if eligible.iter().any(|(_, probe)| !probe) {
            eligible.retain(|(_, probe)| !probe);
        }
        let total: u64 = eligible.iter().map(|(k, _)| u64::from(k.weight)).sum();
        if total == 0 {
            return KeyPick::Exhausted {
                retry_after: soonest
                    .unwrap_or(Duration::from_secs(1))
                    .max(Duration::from_secs(1)),
            };
        }
        let mut point = roll % total;
        let mut chosen = eligible[eligible.len() - 1];
        for entry in &eligible {
            let weight = u64::from(entry.0.weight);
            if point < weight {
                chosen = *entry;
                break;
            }
            point -= weight;
        }
        let (key, probe) = chosen;
        if probe {
            health.entry(key.id.clone()).or_default().phase = Phase::HalfOpen { probing: true };
            tracing::info!(
                target: "graphrt_router::platform_keys",
                provider,
                key_id = %key.id,
                label = %key.label,
                "platform key probed again after its pause"
            );
        }
        KeyPick::Key(KeyLease {
            ring: self,
            key: Arc::clone(key),
            probe,
            done: false,
        })
    }

    /// Another key of `provider` could be tried now, apart from the ones in `failed`.
    #[must_use]
    pub fn has_another(&self, provider: &str, failed: &[String]) -> bool {
        if self.is_cloud(provider) {
            return false;
        }
        let Some(set) = self.current() else {
            return false;
        };
        let now = Instant::now();
        let health = self.health();
        set.of(provider).any(|k| {
            !failed.iter().any(|f| *f == k.id)
                && match health.get(&k.id).map_or(Phase::Closed, |h| h.phase) {
                    Phase::Closed | Phase::HalfOpen { probing: false } => true,
                    Phase::Open { until } => now >= until,
                    Phase::HalfOpen { probing: true } => false,
                }
        })
    }

    fn on_success(&self, id: &str) {
        let mut health = self.health();
        if let Some(h) = health.get_mut(id)
            && let Phase::HalfOpen { .. } = h.phase
        {
            h.phase = Phase::Closed;
            tracing::info!(
                target: "graphrt_router::platform_keys",
                key_id = %id,
                "platform key works again"
            );
        }
    }

    fn on_failure(&self, key: &PlatformKey, err: &ProviderError) {
        let (reason, pause) = match err {
            ProviderError::RateLimited { retry_after_secs } => {
                let base = Duration::from_millis(self.rate_limit_pause_ms.load(Ordering::Relaxed));
                let asked = Duration::from_secs(retry_after_secs.unwrap_or(0));
                ("rate_limited", base.max(asked).min(MAX_RATE_LIMIT_PAUSE))
            }
            ProviderError::Unavailable("billing") => ("billing", REFUSED_PAUSE),
            ProviderError::Unavailable("key_config") => ("key_config", REFUSED_PAUSE),
            _ => ("auth", REFUSED_PAUSE),
        };
        {
            let mut health = self.health();
            let h = health.entry(key.id.clone()).or_default();
            h.phase = Phase::Open {
                until: Instant::now() + pause,
            };
            h.failures_total = h.failures_total.saturating_add(1);
            h.last_failure_at = Some(SystemTime::now());
            h.last_reason = Some(reason);
        }
        tracing::warn!(
            target: "graphrt_router::platform_keys",
            provider = %key.provider,
            key_id = %key.id,
            label = %key.label,
            reason,
            pause_secs = pause.as_secs(),
            "platform key paused, another key of the provider is used"
        );
    }

    fn give_back_probe(&self, id: &str) {
        if let Some(h) = self.health().get_mut(id)
            && let Phase::HalfOpen { probing } = &mut h.phase
        {
            *probing = false;
        }
    }

    /// The keys of `provider` and how each stands. Empty when it has none from billing.
    #[must_use]
    pub fn statuses(&self, provider: &str) -> Vec<KeyStatus> {
        if self.is_cloud(provider) {
            return Vec::new();
        }
        let Some(set) = self.current() else {
            return Vec::new();
        };
        let now = Instant::now();
        let health = self.health();
        set.of(provider)
            .map(|k| {
                let h = health.get(&k.id).copied().unwrap_or_default();
                let (state, retry_after) = match h.phase {
                    Phase::Closed => ("closed", None),
                    Phase::Open { until } if now < until => ("open", Some(until - now)),
                    Phase::Open { .. } | Phase::HalfOpen { .. } => ("half_open", None),
                };
                KeyStatus {
                    id: k.id.clone(),
                    label: k.label.clone(),
                    weight: k.weight,
                    last4: k.last4(),
                    state,
                    last_reason: h.last_reason,
                    failures_total: h.failures_total,
                    last_failure_at: h.last_failure_at,
                    retry_after,
                }
            })
            .collect()
    }

    /// What the last asks of billing came to.
    #[must_use]
    pub fn source_status(&self) -> SourceStatus {
        let mut status = self
            .source
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        status.revision = self.revision();
        status
    }

    fn note_ok(&self) {
        let mut source = self.source.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(was) = source.last_error.take() {
            tracing::info!(
                target: "graphrt_router::platform_keys",
                was,
                "billing answers for platform keys again"
            );
        }
        source.last_ok_at = Some(SystemTime::now());
    }

    fn note_failed(&self, why: &'static str) {
        let has_list = self.current().is_some();
        let mut source = self.source.lock().unwrap_or_else(PoisonError::into_inner);
        // Said once when it starts or changes, not on every ask while billing stays the same.
        if source.last_error != Some(why) {
            tracing::warn!(
                target: "graphrt_router::platform_keys",
                reason = why,
                keeping = if has_list { "last_list" } else { "env_keys" },
                "platform keys could not be read from billing"
            );
        }
        source.last_error = Some(why);
        source.last_error_at = Some(SystemTime::now());
    }
}

/// What one ask of billing came to.
#[derive(Debug)]
pub enum Fetched {
    /// A new list.
    Changed(KeySet),
    /// 304: the list in use is the current one.
    Same,
    /// Nothing usable. The list in use stays.
    Failed(&'static str),
}

/// The billing route `GET /v1/service/platform-keys`.
pub struct BillingKeys {
    http: Client,
    url: String,
    token: String,
}

impl fmt::Debug for BillingKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BillingKeys")
            .field("url", &self.url)
            .finish_non_exhaustive()
    }
}

impl BillingKeys {
    /// `base_url` of billing, no trailing path. `token` is the router's service token.
    pub fn new(
        base_url: &str,
        token: impl Into<String>,
        timeout: Duration,
    ) -> Result<Self, reqwest::Error> {
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .timeout(timeout)
            .build()?;
        Ok(Self {
            http,
            url: format!(
                "{}/v1/service/platform-keys",
                base_url.trim_end_matches('/')
            ),
            token: token.into(),
        })
    }

    /// Ask once. `revision` is the one in use, sent as `If-None-Match`.
    pub async fn fetch(&self, revision: Option<&str>) -> Fetched {
        let mut req = self.http.get(&self.url).bearer_auth(&self.token);
        if let Some(rev) = revision {
            req = req.header(header::IF_NONE_MATCH, format!("\"{rev}\""));
        }
        let Ok(res) = req.send().await else {
            return Fetched::Failed("unreachable");
        };
        let status = res.status();
        match status {
            StatusCode::NOT_MODIFIED if revision.is_some() => Fetched::Same,
            StatusCode::OK => {
                let body: Value = res.json().await.unwrap_or(Value::Null);
                KeySet::from_json(&body).map_or(Fetched::Failed("unreadable"), Fetched::Changed)
            }
            StatusCode::UNAUTHORIZED => Fetched::Failed("unauthorized"),
            StatusCode::FORBIDDEN => Fetched::Failed("forbidden"),
            StatusCode::NOT_FOUND => Fetched::Failed("not_found"),
            s if s.is_server_error() => {
                let body: Value = res.json().await.unwrap_or(Value::Null);
                if body["error"]["code"] == "not_configured" {
                    Fetched::Failed("not_configured")
                } else {
                    Fetched::Failed("unavailable")
                }
            }
            _ => Fetched::Failed("refused"),
        }
    }
}

/// Ask billing once and use what it says.
pub async fn refresh(ring: &KeyRing, source: &BillingKeys) {
    let revision = ring.revision();
    match source.fetch(revision.as_deref()).await {
        Fetched::Changed(set) => {
            ring.install(set);
            ring.note_ok();
        }
        Fetched::Same => ring.note_ok(),
        Fetched::Failed(why) => ring.note_failed(why),
    }
}

/// Ask billing now and then every `every`, for as long as the process runs.
pub fn spawn_refresh(
    ring: Arc<KeyRing>,
    source: BillingKeys,
    every: Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            refresh(&ring, &source).await;
            tokio::time::sleep(every).await;
        }
    })
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use serde_json::json;

    fn key(id: &str, provider: &str, weight: u64) -> Value {
        json!({
            "id": id,
            "provider": provider,
            "label": format!("label-{id}"),
            "weight": weight,
            "api_key": format!("sk-value-of-{id}"),
            "endpoint": null,
            "workspace_id": null,
        })
    }

    fn ring(keys: Vec<Value>) -> KeyRing {
        let ring = KeyRing::new();
        ring.install(KeySet::from_json(&json!({"revision": "r1", "keys": keys})).unwrap());
        ring
    }

    fn picked(ring: &KeyRing, provider: &str, failed: &[String], roll: u64) -> Option<String> {
        match ring.pick_with(provider, failed, roll) {
            KeyPick::Key(lease) => Some(lease.key().id.clone()),
            _ => None,
        }
    }

    #[test]
    fn an_answer_is_read_and_bad_keys_are_left_out() {
        let mut azure = key("az1", "azure", 100);
        azure["endpoint"] = json!("https://res.openai.azure.com/");
        let mut azure_no_endpoint = key("az2", "azure", 100);
        azure_no_endpoint["endpoint"] = Value::Null;
        let mut ws = key("an2", "anthropic", 100);
        ws["workspace_id"] = json!("wrkspc_01");
        let mut endpoint_elsewhere = key("oa1", "openai", 100);
        endpoint_elsewhere["endpoint"] = json!("https://evil.example");
        let mut short = key("an3", "anthropic", 100);
        short["api_key"] = json!("short");
        let set = KeySet::from_json(&json!({
            "revision": "4be1f0c2a9d37e15",
            "keys": [
                key("an1", "anthropic", 100), ws, azure, azure_no_endpoint,
                endpoint_elsewhere, short, key("an1", "anthropic", 5),
                key("w0", "anthropic", 0), key("w1", "anthropic", 1001), key("bad id!", "anthropic", 1),
                key("up", "Anthropic", 1),
            ],
        }))
        .unwrap();
        let ids: Vec<&str> = set.keys.iter().map(|k| k.id.as_str()).collect();
        assert_eq!(ids, ["an1", "an2", "az1"]);
        assert_eq!(set.keys[1].workspace_id.as_deref(), Some("wrkspc_01"));
        assert_eq!(
            set.keys[2].endpoint.as_deref(),
            Some("https://res.openai.azure.com")
        );
        assert!(KeySet::from_json(&json!({"keys": []})).is_none());
        assert!(KeySet::from_json(&json!({"revision": "r", "keys": {}})).is_none());
        assert!(KeySet::from_json(&json!({"revision": "", "keys": []})).is_none());
        assert!(
            KeySet::from_json(&json!({"revision": "r", "keys": []}))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_key_never_shows_its_value() {
        let set =
            KeySet::from_json(&json!({"revision": "r", "keys": [key("an1", "anthropic", 1)]}))
                .unwrap();
        let shown = format!("{set:?}");
        assert!(!shown.contains("sk-value-of-an1"), "{shown}");
        assert_eq!(set.keys[0].last4(), "-an1");
        let ring = ring(vec![key("an1", "anthropic", 1)]);
        let statuses = format!("{:?}", ring.statuses("anthropic"));
        assert!(!statuses.contains("sk-value"), "{statuses}");
        assert!(statuses.contains("-an1"));
    }

    #[test]
    fn without_keys_of_its_own_a_provider_uses_the_environment() {
        let empty = KeyRing::new();
        assert!(matches!(empty.pick_with("anthropic", &[], 0), KeyPick::Env));
        assert_eq!(empty.source_of("anthropic"), KeySource::Env);
        let ring = ring(vec![key("oa1", "openai", 1)]);
        assert!(matches!(ring.pick_with("anthropic", &[], 0), KeyPick::Env));
        assert_eq!(ring.source_of("openai"), KeySource::Billing);
        assert!(ring.has_keys("openai"));
        // Gemini on Vertex AI: its platform keys are not used.
        let gem = self::ring(vec![key("g1", "gemini", 1)]);
        gem.set_cloud("gemini");
        assert!(matches!(gem.pick_with("gemini", &[], 0), KeyPick::Env));
        assert_eq!(gem.source_of("gemini"), KeySource::Cloud);
        assert!(gem.statuses("gemini").is_empty());
    }

    #[test]
    fn the_pick_follows_the_weights() {
        let ring = ring(vec![key("a", "anthropic", 100), key("b", "anthropic", 300)]);
        assert_eq!(picked(&ring, "anthropic", &[], 0).as_deref(), Some("a"));
        assert_eq!(picked(&ring, "anthropic", &[], 99).as_deref(), Some("a"));
        assert_eq!(picked(&ring, "anthropic", &[], 100).as_deref(), Some("b"));
        assert_eq!(picked(&ring, "anthropic", &[], 399).as_deref(), Some("b"));
        assert_eq!(picked(&ring, "anthropic", &[], 400).as_deref(), Some("a"));
        let mut b = 0;
        for _ in 0..4000 {
            if picked(&ring, "anthropic", &[], roll()).as_deref() == Some("b") {
                b += 1;
            }
        }
        // About three in four, with room for chance.
        assert!((2700..3300).contains(&b), "{b}");
    }

    fn sticky(ring: &KeyRing, failed: &[String], conversation: &str) -> Option<String> {
        match ring.pick_sticky("anthropic", failed, Some(conversation)) {
            KeyPick::Key(lease) => Some(lease.key().id.clone()),
            _ => None,
        }
    }

    #[test]
    fn one_conversation_keeps_its_key_and_many_spread_over_the_keys() {
        let ring = ring(vec![
            key("a", "anthropic", 100),
            key("b", "anthropic", 100),
            key("c", "anthropic", 100),
        ]);
        for n in 0..50 {
            let session = format!("session-{n}");
            let first = sticky(&ring, &[], &session);
            assert!(first.is_some());
            for _ in 0..5 {
                assert_eq!(sticky(&ring, &[], &session), first, "{session}");
            }
        }
        let mut seen = HashSet::new();
        for n in 0..300 {
            seen.extend(sticky(&ring, &[], &format!("s{n}")));
        }
        assert_eq!(seen.len(), 3, "{seen:?}");
        // A key that failed for this request is passed over, and the next call of the same
        // conversation still lands on the same other key.
        let first = sticky(&ring, &[], "s1").unwrap();
        let other = sticky(&ring, std::slice::from_ref(&first), "s1").unwrap();
        assert_ne!(first, other);
        assert_eq!(
            sticky(&ring, std::slice::from_ref(&first), "s1"),
            Some(other)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_key_is_paused_and_the_other_one_serves() {
        let ring = ring(vec![key("a", "anthropic", 100), key("b", "anthropic", 100)]);
        let KeyPick::Key(lease) = ring.pick_with("anthropic", &[], 0) else {
            panic!("a key");
        };
        assert_eq!(lease.key().id, "a");
        lease.failure(&ProviderError::Auth);
        for roll in 0..200 {
            assert_eq!(picked(&ring, "anthropic", &[], roll).as_deref(), Some("b"));
        }
        let statuses = ring.statuses("anthropic");
        assert_eq!(statuses[0].state, "open");
        assert_eq!(statuses[0].last_reason, Some("auth"));
        assert_eq!(statuses[0].failures_total, 1);
        assert_eq!(statuses[1].state, "closed");
        // Both out for this request: nothing left.
        let failed = vec!["b".to_owned()];
        assert!(matches!(
            ring.pick_with("anthropic", &failed, 0),
            KeyPick::Exhausted { .. }
        ));
        assert!(!ring.has_another("anthropic", &failed));
        assert!(ring.has_another("anthropic", &[]));
        // After the pause a probe goes to it, and a success closes it.
        tokio::time::advance(REFUSED_PAUSE + Duration::from_secs(1)).await;
        let KeyPick::Key(probe) = ring.pick_with("anthropic", &failed, 0) else {
            panic!("a probe");
        };
        assert_eq!(probe.key().id, "a");
        assert_eq!(ring.statuses("anthropic")[0].state, "half_open");
        // One probe at a time.
        assert!(matches!(
            ring.pick_with("anthropic", &failed, 0),
            KeyPick::Exhausted { .. }
        ));
        probe.success();
        assert_eq!(ring.statuses("anthropic")[0].state, "closed");
    }

    #[tokio::test(start_paused = true)]
    async fn a_rate_limited_key_waits_for_retry_after_within_bounds() {
        let ring = ring(vec![key("a", "anthropic", 1)]);
        ring.set_rate_limit_pause(Duration::from_secs(20));
        let pause_after = |retry_after_secs: Option<u64>| {
            let KeyPick::Key(lease) = ring.pick_with("anthropic", &[], 0) else {
                panic!("a key");
            };
            lease.failure(&ProviderError::RateLimited { retry_after_secs });
            let left = ring.statuses("anthropic")[0].retry_after.unwrap();
            // Let it be picked again for the next case.
            ring.health().clear();
            left
        };
        assert_eq!(pause_after(None), Duration::from_secs(20));
        assert_eq!(pause_after(Some(2)), Duration::from_secs(20));
        assert_eq!(pause_after(Some(60)), Duration::from_secs(60));
        assert_eq!(pause_after(Some(100_000)), MAX_RATE_LIMIT_PAUSE);
    }

    #[tokio::test(start_paused = true)]
    async fn a_dropped_probe_is_given_back() {
        let ring = ring(vec![key("a", "anthropic", 1)]);
        let KeyPick::Key(lease) = ring.pick_with("anthropic", &[], 0) else {
            panic!("a key");
        };
        lease.failure(&ProviderError::Unavailable("billing"));
        assert_eq!(ring.statuses("anthropic")[0].last_reason, Some("billing"));
        tokio::time::advance(REFUSED_PAUSE).await;
        let KeyPick::Key(probe) = ring.pick_with("anthropic", &[], 0) else {
            panic!("a probe");
        };
        drop(probe);
        assert!(matches!(
            ring.pick_with("anthropic", &[], 0),
            KeyPick::Key(_)
        ));
    }

    #[test]
    fn a_new_list_keeps_the_breakers_of_keys_that_stay() {
        let ring = ring(vec![key("a", "anthropic", 1), key("b", "anthropic", 1)]);
        for id in ["a", "b"] {
            let failed: Vec<String> = ["a", "b"]
                .iter()
                .filter(|x| **x != id)
                .map(|x| (*x).to_owned())
                .collect();
            let KeyPick::Key(lease) = ring.pick_with("anthropic", &failed, 0) else {
                panic!("a key");
            };
            lease.failure(&ProviderError::Auth);
        }
        ring.install(
            KeySet::from_json(&json!({"revision": "r2", "keys": [key("b", "anthropic", 1), key("c", "anthropic", 1)]}))
                .unwrap(),
        );
        assert_eq!(ring.revision().as_deref(), Some("r2"));
        let statuses = ring.statuses("anthropic");
        assert_eq!(statuses[0].id, "b");
        assert_eq!(statuses[0].state, "open");
        assert_eq!(statuses[1].id, "c");
        assert_eq!(statuses[1].state, "closed");
        assert!(!ring.health().contains_key("a"));
    }

    fn install(ring: &KeyRing, revision: &str, keys: Vec<Value>) {
        ring.install(KeySet::from_json(&json!({"revision": revision, "keys": keys})).unwrap());
    }

    fn with_workspace(mut key: Value, workspace: &str) -> Value {
        key["workspace_id"] = json!(workspace);
        key
    }

    fn state_of(ring: &KeyRing, id: &str) -> String {
        ring.statuses("anthropic")
            .into_iter()
            .find(|s| s.id == id)
            .map(|s| s.state.to_owned())
            .unwrap()
    }

    #[test]
    fn an_edited_workspace_closes_the_breaker_of_that_key_only() {
        let ring = ring(vec![
            with_workspace(key("a", "anthropic", 1), "wrkspc_01"),
            key("b", "anthropic", 1),
        ]);
        for id in ["a", "b"] {
            let other = if id == "a" { "b" } else { "a" };
            let KeyPick::Key(lease) = ring.pick_with("anthropic", &[other.to_owned()], 0) else {
                panic!("a key");
            };
            lease.failure(&ProviderError::Auth);
        }
        assert_eq!(state_of(&ring, "a"), "open");
        assert_eq!(state_of(&ring, "b"), "open");

        install(
            &ring,
            "r2",
            vec![
                with_workspace(key("a", "anthropic", 1), "wrkspc_02"),
                key("b", "anthropic", 1),
            ],
        );
        assert_eq!(state_of(&ring, "a"), "closed");
        assert_eq!(state_of(&ring, "b"), "open");
        assert_eq!(picked(&ring, "anthropic", &[], 0).as_deref(), Some("a"));
    }

    #[test]
    fn a_half_open_key_with_a_new_workspace_or_value_is_closed_again() {
        let ring = ring(vec![
            with_workspace(key("a", "anthropic", 1), "wrkspc_01"),
            key("b", "anthropic", 1),
            key("c", "anthropic", 1),
        ]);
        for id in ["a", "b", "c"] {
            ring.health().insert(
                id.to_owned(),
                KeyHealth {
                    phase: Phase::HalfOpen { probing: false },
                    failures_total: 1,
                    ..KeyHealth::default()
                },
            );
        }
        let mut new_value = key("b", "anthropic", 1);
        new_value["api_key"] = json!("sk-another-test-value-of-b");
        install(
            &ring,
            "r2",
            vec![
                key("a", "anthropic", 1),
                new_value,
                key("c", "anthropic", 1),
            ],
        );
        let statuses = ring.statuses("anthropic");
        let a = statuses.iter().find(|s| s.id == "a").unwrap();
        assert_eq!((a.state, a.failures_total), ("closed", 0));
        assert_eq!(state_of(&ring, "b"), "closed");
        assert_eq!(state_of(&ring, "c"), "half_open");
    }

    #[test]
    fn a_new_weight_or_label_keeps_the_breaker() {
        let ring = ring(vec![key("a", "anthropic", 1), key("b", "anthropic", 1)]);
        let KeyPick::Key(lease) = ring.pick_with("anthropic", &["b".to_owned()], 0) else {
            panic!("a key");
        };
        lease.failure(&ProviderError::Auth);
        let mut relabelled = key("a", "anthropic", 50);
        relabelled["label"] = json!("renamed");
        install(&ring, "r2", vec![relabelled, key("b", "anthropic", 1)]);
        assert_eq!(state_of(&ring, "a"), "open");
    }

    #[test]
    fn key_failures_are_the_ones_another_key_can_fix() {
        assert!(is_key_failure(&ProviderError::Auth));
        assert!(is_key_failure(&ProviderError::RateLimited {
            retry_after_secs: None
        }));
        assert!(is_key_failure(&ProviderError::Unavailable("billing")));
        assert!(!is_key_failure(&ProviderError::Unavailable("upstream")));
        assert!(!is_key_failure(&ProviderError::Protocol));
        assert!(!is_key_failure(&ProviderError::Rejected {
            status: 400,
            message: String::new()
        }));
    }

    #[test]
    fn a_failed_ask_keeps_the_list_and_is_said_once() {
        let ring = ring(vec![key("a", "anthropic", 1)]);
        ring.note_failed("not_found");
        ring.note_failed("not_found");
        let status = ring.source_status();
        assert_eq!(status.last_error, Some("not_found"));
        assert_eq!(status.revision.as_deref(), Some("r1"));
        assert!(ring.has_keys("anthropic"));
        ring.note_ok();
        assert_eq!(ring.source_status().last_error, None);
    }
}
