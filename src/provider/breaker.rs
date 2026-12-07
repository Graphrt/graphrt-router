//! A circuit breaker per provider.
//!
//! After `failure_threshold` failures in a row, all inside `window`, the breaker opens: calls to
//! that provider are not made for `open_for`, so a dead provider costs no time and the next one
//! in line is tried at once. When the time is up one call is let through as a probe. If it
//! works the breaker closes, if it fails the breaker opens again for another `open_for`.
//!
//! Time comes from `tokio::time`, so tests can move it.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::time::Instant;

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
        })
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
        let mut phase = self.lock();
        match &mut *phase {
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
                }
            }
            Phase::HalfOpen { .. } => {
                tracing::warn!(provider = self.name, "probe failed, circuit open again");
                *phase = Phase::Open {
                    until: now + self.settings.open_for,
                };
            }
            Phase::Open { .. } => {}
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

/// The breakers of all providers, made on first use.
pub struct Health {
    settings: BreakerSettings,
    breakers: Mutex<HashMap<&'static str, Arc<CircuitBreaker>>>,
}

impl Health {
    pub fn new(settings: BreakerSettings) -> Self {
        Self {
            settings,
            breakers: Mutex::new(HashMap::new()),
        }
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
