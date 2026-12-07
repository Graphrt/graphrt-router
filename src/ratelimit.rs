//! Token buckets per key (an account, a team, an IP address). In memory, per process: with
//! several router tasks the real limit is the number of tasks times the figure here, which
//! is the "cukup kasar" start of plan 12.5 (Redis later if a tighter limit is needed). The
//! coarse per IP limit also lives at Cloudflare in front.
//!
//! Integer arithmetic only: tokens are counted in thousandths.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use tokio::time::Instant;

const MILLI: u64 = 1_000;

pub struct RateLimiter {
    /// Thousandths of a token added per second.
    refill_milli_per_sec: u64,
    capacity_milli: u64,
    max_keys: usize,
    buckets: Mutex<HashMap<String, (u64, Instant)>>,
}

impl RateLimiter {
    /// `per_minute` requests a minute on average, bursts up to `burst`. 0 per minute means
    /// no limit.
    pub fn new(per_minute: u64, burst: u64) -> Self {
        Self {
            refill_milli_per_sec: per_minute.saturating_mul(MILLI) / 60,
            capacity_milli: burst.max(1).saturating_mul(MILLI),
            max_keys: 100_000,
            buckets: Mutex::new(HashMap::new()),
        }
    }

    fn unlimited(&self) -> bool {
        self.refill_milli_per_sec == 0
    }

    /// `Ok` if the call may go on, else how long until a token is there.
    pub fn check(&self, key: &str) -> Result<(), Duration> {
        if self.unlimited() {
            return Ok(());
        }
        let now = Instant::now();
        let mut map = self.buckets.lock().unwrap_or_else(PoisonError::into_inner);
        if map.len() >= self.max_keys && !map.contains_key(key) {
            // A full bucket is the same as no bucket: forget those first.
            let full = self.capacity_milli;
            map.retain(|_, (tokens, at)| self.refilled(*tokens, *at, now) < full);
            if map.len() >= self.max_keys {
                map.clear();
            }
        }
        let entry = map
            .entry(key.to_owned())
            .or_insert((self.capacity_milli, now));
        let tokens = self.refilled(entry.0, entry.1, now);
        if tokens >= MILLI {
            *entry = (tokens - MILLI, now);
            Ok(())
        } else {
            *entry = (tokens, now);
            let missing = MILLI - tokens;
            let wait_ms = missing.saturating_mul(MILLI) / self.refill_milli_per_sec;
            Err(Duration::from_millis(wait_ms.max(1)))
        }
    }

    fn refilled(&self, tokens: u64, at: Instant, now: Instant) -> u64 {
        let ms = u64::try_from(now.duration_since(at).as_millis()).unwrap_or(u64::MAX);
        tokens
            .saturating_add(ms.saturating_mul(self.refill_milli_per_sec) / MILLI)
            .min(self.capacity_milli)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_burst_then_the_steady_rate() {
        // 60 a minute = one a second, burst 3.
        let l = RateLimiter::new(60, 3);
        for _ in 0..3 {
            assert!(l.check("a").is_ok());
        }
        let wait = l.check("a").err();
        assert!(wait.is_some_and(|w| w <= Duration::from_secs(1) && w > Duration::ZERO));
        // Another key is not affected.
        assert!(l.check("b").is_ok());
        tokio::time::advance(Duration::from_millis(1_100)).await;
        assert!(l.check("a").is_ok());
        assert!(l.check("a").is_err());
        // Idle for a long time never banks more than the burst.
        tokio::time::advance(Duration::from_secs(3_600)).await;
        for _ in 0..3 {
            assert!(l.check("a").is_ok());
        }
        assert!(l.check("a").is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn zero_means_no_limit() {
        let l = RateLimiter::new(0, 1);
        for _ in 0..1_000 {
            assert!(l.check("a").is_ok());
        }
    }
}
