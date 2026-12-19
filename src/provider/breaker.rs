//! A circuit breaker per provider.
//!
//! After `failure_threshold` failures in a row, all inside `window`, the breaker opens: calls to
//! that provider are not made for `open_for`, so a dead provider costs no time and the next one
//! in line is tried at once. When the time is up one call is let through as a probe. If it
//! works the breaker closes, if it fails the breaker opens again for another `open_for`.
//!
//! Time comes from `tokio::time`, so tests can move it.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use tokio::time::Instant;

use crate::platform_keys::KeyRing;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BreakerSettings {
    /// Failures in a row that open the breaker.
    pub failure_threshold: u32,
    /// The failures have to fall inside this long a stretch.
    pub window: Duration,
    /// How long the breaker stays open before it lets a probe through.
    pub open_for: Duration,
}

impl Default for BreakerSettings {
    fn default() -> Self {
        Self {
            failure_threshold: 5,
            window: Duration::from_secs(30),
            open_for: Duration::from_secs(20),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BreakerState {
    Closed,
    Open,
    HalfOpen,
}

enum Phase {
    Closed { failures: VecDeque<Instant> },
    Open { until: Instant },
    HalfOpen { probing: bool },
}

pub struct CircuitBreaker {
    name: &'static str,
    settings: BreakerSettings,
    phase: Mutex<Phase>,
    record: Mutex<Record>,
}

/// What happened to a provider, by the wall clock, for a person to read (the admin API). The
/// breaker's decisions never look at it.
#[derive(Debug, Clone, Copy, Default)]
struct Record {
    failures_total: u64,
    last_failure_at: Option<SystemTime>,
    opened_at: Option<SystemTime>,
}

/// How a provider's breaker stands right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BreakerStatus {
    pub state: BreakerState,
    /// Failures in the current streak (closed), inside the window.
    pub recent_failures: u32,
    /// Failures since the process started.
    pub failures_total: u64,
    pub last_failure_at: Option<SystemTime>,
    /// When the breaker last opened.
    pub opened_at: Option<SystemTime>,
    /// While open: how long until a probe is let through.
    pub retry_after: Option<Duration>,
}

impl BreakerStatus {
    /// A provider no call has gone to yet.
    pub const UNUSED: Self = Self {
        state: BreakerState::Closed,
        recent_failures: 0,
        failures_total: 0,
        last_failure_at: None,
        opened_at: None,
        retry_after: None,
    };
}

/// The call is not made: the breaker is open, or a probe is already out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Denied {
    pub retry_after: Duration,
}

/// Permission to make one call. Say how it went with `success` or `failure`. Dropping it
/// without saying (the request was cancelled, nothing was learned) gives back a probe slot.
pub struct Permit {
    breaker: Arc<CircuitBreaker>,
    probe: bool,
    done: bool,
}

impl std::fmt::Debug for CircuitBreaker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CircuitBreaker")
            .field("provider", &self.name)
            .field("state", &self.state())
            .finish()
    }
}

impl CircuitBreaker {
    pub fn new(name: &'static str, settings: BreakerSettings) -> Arc<Self> {
        Arc::new(Self {
            name,
            settings,
            phase: Mutex::new(Phase::Closed {
                failures: VecDeque::new(),
            }),
            record: Mutex::new(Record::default()),
        })
    }

    fn record(&self) -> std::sync::MutexGuard<'_, Record> {
        self.record.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The state, the streak and the times of the last failure and opening.
    pub fn status(&self) -> BreakerStatus {
        let now = Instant::now();
        let (state, recent_failures, retry_after) = match &*self.lock() {
            Phase::Closed { failures } => {
                let recent = failures
                    .iter()
                    .filter(|t| now.duration_since(**t) <= self.settings.window)
                    .count();
                (
                    BreakerState::Closed,
                    u32::try_from(recent).unwrap_or(u32::MAX),
                    None,
                )
            }
            Phase::Open { until } if now < *until => (BreakerState::Open, 0, Some(*until - now)),
            Phase::Open { .. } | Phase::HalfOpen { .. } => (BreakerState::HalfOpen, 0, None),
        };
        let record = *self.record();
        BreakerStatus {
            state,
            recent_failures,
            failures_total: record.failures_total,
            last_failure_at: record.last_failure_at,
            opened_at: record.opened_at,
            retry_after,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Phase> {
        self.phase.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn state(&self) -> BreakerState {
        match &*self.lock() {
            Phase::Closed { .. } => BreakerState::Closed,
            Phase::Open { until } if Instant::now() < *until => BreakerState::Open,
            Phase::Open { .. } | Phase::HalfOpen { .. } => BreakerState::HalfOpen,
        }
    }

    pub fn try_acquire(self: &Arc<Self>) -> Result<Permit, Denied> {
        let now = Instant::now();
        let mut phase = self.lock();
        match &mut *phase {
            Phase::Closed { .. } => Ok(self.permit(false)),
            Phase::Open { until } => {
                if now >= *until {
                    *phase = Phase::HalfOpen { probing: true };
                    tracing::info!(provider = self.name, "circuit half open, probing");
                    Ok(self.permit(true))
                } else {
                    Err(Denied {
                        retry_after: *until - now,
                    })
                }
            }
            Phase::HalfOpen { probing } => {
                if *probing {
                    Err(Denied {
                        retry_after: Duration::from_secs(1),
                    })
                } else {
                    *probing = true;
                    Ok(self.permit(true))
                }
            }
        }
    }

    fn permit(self: &Arc<Self>, probe: bool) -> Permit {
        Permit {
            breaker: Arc::clone(self),
            probe,
            done: false,
        }
    }

    fn on_success(&self) {
        let mut phase = self.lock();
        match &mut *phase {
            Phase::Closed { failures } => failures.clear(),
            Phase::HalfOpen { .. } => {
                tracing::info!(provider = self.name, "circuit closed again");
                *phase = Phase::Closed {
                    failures: VecDeque::new(),
                };
            }
            // A call that started before the breaker opened and ended well. It says nothing
            // about whether the provider is back.
            Phase::Open { .. } => {}
        }
    }

    /// A failure with no permit behind it, such as a stream that broke after it had started.
    pub fn note_failure(&self) {
        self.on_failure();
    }

    fn on_failure(&self) {
        let now = Instant::now();
        let wall = SystemTime::now();
        {
            let mut record = self.record();
            record.failures_total = record.failures_total.saturating_add(1);
            record.last_failure_at = Some(wall);
        }
        let mut phase = self.lock();
        let opened = match &mut *phase {
            Phase::Closed { failures } => {
                failures.push_back(now);
                while failures
                    .front()
                    .is_some_and(|t| now.duration_since(*t) > self.settings.window)
                {
                    failures.pop_front();
                }
                let threshold =
                    usize::try_from(self.settings.failure_threshold).unwrap_or(usize::MAX);
                if failures.len() >= threshold {
                    tracing::warn!(
                        provider = self.name,
                        failures = failures.len(),
                        "circuit open, the provider is skipped for a while"
                    );
                    *phase = Phase::Open {
                        until: now + self.settings.open_for,
                    };
                    true
                } else {
                    false
                }
            }
            Phase::HalfOpen { .. } => {
                tracing::warn!(provider = self.name, "probe failed, circuit open again");
                *phase = Phase::Open {
                    until: now + self.settings.open_for,
                };
                true
            }
            Phase::Open { .. } => false,
        };
        drop(phase);
        if opened {
            self.record().opened_at = Some(wall);
        }
    }

    fn give_back_probe(&self) {
        let mut phase = self.lock();
        if let Phase::HalfOpen { probing } = &mut *phase {
            *probing = false;
        }
    }
}

impl Permit {
    pub fn success(mut self) {
        self.done = true;
        self.breaker.on_success();
    }

    pub fn failure(mut self) {
        self.done = true;
        self.breaker.on_failure();
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        if !self.done && self.probe {
            self.breaker.give_back_probe();
        }
    }
}

/// What the memory of slow models says about a model for one conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlowCheck {
    /// Nothing is known: try it as usual.
    Unknown,
    /// It was too slow a moment ago: leave it for this long more, use the next model.
    Skip { remaining: Duration },
    /// The time is up: it is tried again now.
    TryAgain,
}

/// The most (conversation, model) pairs kept at once. When full of live ones, new ones are not
/// remembered, which only means the model is tried as before.
const MAX_SLOW: usize = 20_000;

/// The breakers of all providers, made on first use, and the models that were too slow to answer
/// for a conversation (see `fallback.rs`, "A slow model is left alone for a while").
pub struct Health {
    settings: BreakerSettings,
    breakers: Mutex<HashMap<&'static str, Arc<CircuitBreaker>>>,
    /// How long a model that missed its first token is left alone for that conversation.
    /// Zero turns it off.
    skip_for_ms: AtomicU64,
    /// (conversation, model) -> until when the model is left alone.
    slow: Mutex<HashMap<(String, String), Instant>>,
    /// The platform keys from billing and the breaker of each one (`platform_keys.rs`).
    keys: Arc<KeyRing>,
}

/// Five minutes: long enough to cover the slow stretch of a provider (round 17: Opus was slow
/// for about five minutes), short enough that a recovered model is back in the next build.
pub const DEFAULT_SKIP_SLOW_MODEL: Duration = Duration::from_secs(300);

impl Health {
    pub fn new(settings: BreakerSettings) -> Self {
        Self {
            settings,
            breakers: Mutex::new(HashMap::new()),
            skip_for_ms: AtomicU64::new(
                u64::try_from(DEFAULT_SKIP_SLOW_MODEL.as_millis()).unwrap_or(u64::MAX),
            ),
            slow: Mutex::new(HashMap::new()),
            keys: {
                // A rate limited key is left alone as long as a paused provider is.
                let keys = KeyRing::new();
                keys.set_rate_limit_pause(settings.open_for);
                Arc::new(keys)
            },
        }
    }

    /// The platform keys of the providers. A call with the router's own key takes one from here
    /// when its provider has any.
    pub fn keys(&self) -> &Arc<KeyRing> {
        &self.keys
    }

    /// How long a model that missed its first token is left alone for the conversation. Zero: never.
    pub fn set_skip_for(&self, skip_for: Duration) {
        self.skip_for_ms.store(
            u64::try_from(skip_for.as_millis()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
    }

    pub fn skip_for(&self) -> Duration {
        Duration::from_millis(self.skip_for_ms.load(Ordering::Relaxed))
    }

    /// Is this model left alone for this conversation right now? A model whose time is up is
    /// forgotten and reported once as `TryAgain`.
    pub fn slow_check(&self, scope: &str, model: &str) -> SlowCheck {
        if self.skip_for().is_zero() {
            return SlowCheck::Unknown;
        }
        let mut map = self.slow.lock().unwrap_or_else(PoisonError::into_inner);
        let key = (scope.to_owned(), model.to_owned());
        let Some(until) = map.get(&key).copied() else {
            return SlowCheck::Unknown;
        };
        let now = Instant::now();
        if until <= now {
            map.remove(&key);
            SlowCheck::TryAgain
        } else {
            SlowCheck::Skip {
                remaining: until - now,
            }
        }
    }

    /// The model missed its first token for this conversation: leave it alone for `skip_for`.
    /// Returns for how long, or `None` when this is off or the memory is full.
    pub fn note_slow(&self, scope: &str, model: &str) -> Option<Duration> {
        if self.skip_for().is_zero() {
            return None;
        }
        let mut map = self.slow.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        let key = (scope.to_owned(), model.to_owned());
        if map.len() >= MAX_SLOW && !map.contains_key(&key) {
            map.retain(|_, until| *until > now);
            if map.len() >= MAX_SLOW {
                return None;
            }
        }
        let skip_for = self.skip_for();
        map.insert(key, now + skip_for);
        Some(skip_for)
    }

    /// How the breaker of `provider` stands, without making one: a provider no call has gone to
    /// yet is [`BreakerStatus::UNUSED`].
    pub fn status(&self, provider: &str) -> BreakerStatus {
        let breaker = self
            .breakers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(provider)
            .cloned();
        breaker.map_or(BreakerStatus::UNUSED, |b| b.status())
    }

    pub fn breaker(&self, provider: &'static str) -> Arc<CircuitBreaker> {
        let mut map = self.breakers.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(
            map.entry(provider)
                .or_insert_with(|| CircuitBreaker::new(provider, self.settings)),
        )
    }
}

impl Default for Health {
    fn default() -> Self {
        Self::new(BreakerSettings::default())
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    fn breaker(threshold: u32) -> Arc<CircuitBreaker> {
        CircuitBreaker::new(
            "p",
            BreakerSettings {
                failure_threshold: threshold,
                window: Duration::from_secs(10),
                open_for: Duration::from_secs(20),
            },
        )
    }

    fn fail(b: &Arc<CircuitBreaker>) {
        b.try_acquire().expect("allowed").failure();
    }

    #[tokio::test(start_paused = true)]
    async fn opens_after_n_failures_in_a_row_and_denies_calls() {
        let b = breaker(3);
        fail(&b);
        fail(&b);
        assert_eq!(b.state(), BreakerState::Closed);
        fail(&b);
        assert_eq!(b.state(), BreakerState::Open);
        let denied = b.try_acquire().err().expect("denied");
        assert_eq!(denied.retry_after, Duration::from_secs(20));
    }

    #[tokio::test(start_paused = true)]
    async fn a_success_resets_the_streak() {
        let b = breaker(3);
        fail(&b);
        fail(&b);
        b.try_acquire().expect("allowed").success();
        fail(&b);
        fail(&b);
        assert_eq!(b.state(), BreakerState::Closed, "two in a row, not three");
    }

    #[tokio::test(start_paused = true)]
    async fn failures_older_than_the_window_do_not_count() {
        let b = breaker(3);
        fail(&b);
        fail(&b);
        tokio::time::advance(Duration::from_secs(11)).await;
        fail(&b);
        assert_eq!(b.state(), BreakerState::Closed);
        fail(&b);
        fail(&b);
        assert_eq!(b.state(), BreakerState::Open);
    }

    #[tokio::test(start_paused = true)]
    async fn after_the_cooldown_one_probe_goes_through_and_a_good_one_closes_it() {
        let b = breaker(1);
        fail(&b);
        tokio::time::advance(Duration::from_secs(19)).await;
        assert!(b.try_acquire().is_err(), "still cooling down");
        tokio::time::advance(Duration::from_secs(2)).await;
        assert_eq!(b.state(), BreakerState::HalfOpen);
        let probe = b.try_acquire().expect("the probe");
        assert!(b.try_acquire().is_err(), "only one probe at a time");
        probe.success();
        assert_eq!(b.state(), BreakerState::Closed);
        assert!(b.try_acquire().is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_probe_opens_it_again_for_a_full_cooldown() {
        let b = breaker(1);
        fail(&b);
        tokio::time::advance(Duration::from_secs(21)).await;
        b.try_acquire().expect("the probe").failure();
        assert_eq!(b.state(), BreakerState::Open);
        tokio::time::advance(Duration::from_secs(19)).await;
        assert!(b.try_acquire().is_err());
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(b.try_acquire().is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn a_probe_that_is_dropped_unanswered_frees_the_slot() {
        let b = breaker(1);
        fail(&b);
        tokio::time::advance(Duration::from_secs(21)).await;
        drop(b.try_acquire().expect("the probe"));
        assert!(b.try_acquire().is_ok(), "the next call may probe");
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_failure_note_counts_like_any_other() {
        let b = breaker(2);
        b.note_failure();
        b.note_failure();
        assert_eq!(b.state(), BreakerState::Open);
    }

    #[tokio::test(start_paused = true)]
    async fn the_status_tells_the_streak_the_opening_and_the_wait() {
        let b = breaker(3);
        assert_eq!(b.status(), BreakerStatus::UNUSED);
        fail(&b);
        fail(&b);
        let two = b.status();
        assert_eq!(two.state, BreakerState::Closed);
        assert_eq!(two.recent_failures, 2);
        assert_eq!(two.failures_total, 2);
        assert!(two.last_failure_at.is_some());
        assert_eq!(two.opened_at, None);
        fail(&b);
        let open = b.status();
        assert_eq!(open.state, BreakerState::Open);
        assert_eq!(open.failures_total, 3);
        assert!(open.opened_at.is_some());
        assert_eq!(open.retry_after, Some(Duration::from_secs(20)));
        tokio::time::advance(Duration::from_secs(21)).await;
        let half = b.status();
        assert_eq!(half.state, BreakerState::HalfOpen);
        assert_eq!(half.retry_after, None);
        b.try_acquire().expect("the probe").success();
        let closed = b.status();
        assert_eq!(closed.state, BreakerState::Closed);
        assert_eq!(closed.recent_failures, 0);
        assert_eq!(closed.failures_total, 3, "the total is kept");
    }

    #[tokio::test(start_paused = true)]
    async fn the_status_of_a_provider_never_called_makes_no_breaker() {
        let h = Health::default();
        assert_eq!(h.status("never"), BreakerStatus::UNUSED);
        assert!(
            h.breakers
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_empty()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn health_keeps_one_breaker_per_provider() {
        let h = Health::new(BreakerSettings {
            failure_threshold: 1,
            ..BreakerSettings::default()
        });
        fail(&h.breaker("a"));
        assert_eq!(h.breaker("a").state(), BreakerState::Open);
        assert_eq!(h.breaker("b").state(), BreakerState::Closed);
    }
}
