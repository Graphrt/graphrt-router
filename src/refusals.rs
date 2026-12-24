//! Requests refused before they have a log line of their own: at the door (`app::guard`, the
//! Anthropic credential check of `/v1/messages`) and the refusals of a request on the caller's own
//! provider key before its line is made (route fee not covered, key limit used up). They are
//! counted in memory and written as **one summary line per minute** with a count per cause, so a
//! flood of bad requests costs one log line a minute and not one per request.
//!
//! Counting is a short lock on a small map, no I/O: the refusal is answered as fast as before.
//! The line is written by a task of its own ([`spawn_summary`]), never on a request.
//!
//! The owner is only put in the summary when it is known (a confirmed token, a `grt_` key, or the
//! owner a service token names) and `ROUTER_LOG_BYOK_OWNER` is on, at most [`MAX_OWNERS`] a minute.
//! Addresses are never counted or written.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use crate::log::loggable_id;

/// How often the summary is written.
pub const WINDOW: Duration = Duration::from_secs(60);
/// The most owners one summary names. The rest are only counted (`owners_left_out`).
pub const MAX_OWNERS: usize = 20;

#[derive(Default)]
struct Window {
    counts: BTreeMap<&'static str, u64>,
    owners: BTreeSet<String>,
    owners_left_out: u64,
}

/// One minute of refusals, ready to be written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub total: u64,
    /// `code:count`, comma separated, sorted by code.
    pub counts: String,
    /// The owners refused, comma separated and sorted. `None` when none is named.
    pub owners: Option<String>,
    /// Refusals of a known owner that is not named because the summary had [`MAX_OWNERS`] already.
    pub owners_left_out: u64,
}

impl Summary {
    fn emit(&self) {
        tracing::info!(
            target: "graphrt_router::refusals",
            window_secs = WINDOW.as_secs(),
            total = self.total,
            counts = %self.counts,
            owners = self.owners.as_deref(),
            owners_left_out = self.owners_left_out,
            "requests refused before a request line"
        );
    }
}

/// The counts of the current minute.
pub struct RefusalTally {
    include_owners: bool,
    window: Mutex<Window>,
}

impl RefusalTally {
    /// `include_owners` is `ROUTER_LOG_BYOK_OWNER`: off, no owner is ever kept.
    pub fn new(include_owners: bool) -> Self {
        Self {
            include_owners,
            window: Mutex::new(Window::default()),
        }
    }

    /// Count one refusal. `owner` is the owner when it is known, else `None`.
    pub fn note(&self, code: &'static str, owner: Option<&str>) {
        let mut w = self.window.lock().unwrap_or_else(PoisonError::into_inner);
        *w.counts.entry(code).or_insert(0) += 1;
        let Some(owner) = owner.filter(|_| self.include_owners) else {
            return;
        };
        let owner = loggable_id(owner);
        if w.owners.contains(owner.as_ref()) {
            return;
        }
        if w.owners.len() < MAX_OWNERS {
            w.owners.insert(owner.into_owned());
        } else {
            w.owners_left_out += 1;
        }
    }

    /// The minute so far, and a new one begins. `None` when nothing was refused.
    pub fn take(&self) -> Option<Summary> {
        let w = std::mem::take(&mut *self.window.lock().unwrap_or_else(PoisonError::into_inner));
        let total: u64 = w.counts.values().sum();
        if total == 0 {
            return None;
        }
        let counts = w
            .counts
            .iter()
            .map(|(code, n)| format!("{code}:{n}"))
            .collect::<Vec<_>>()
            .join(",");
        let owners = (!w.owners.is_empty()).then(|| {
            w.owners
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(",")
        });
        Some(Summary {
            total,
            counts,
            owners,
            owners_left_out: w.owners_left_out,
        })
    }

    /// Write the summary of the minute so far, if anything was refused. Returns whether a line
    /// was written. Also called at shutdown, so the last minute is not lost.
    pub fn flush(&self) -> bool {
        match self.take() {
            Some(summary) => {
                summary.emit();
                true
            }
            None => false,
        }
    }
}

/// Write the summary every `every` (a minute in production) until the task is aborted.
pub fn spawn_summary(tally: Arc<RefusalTally>, every: Duration) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // The first tick is at once; the first summary is due after one window.
        tick.tick().await;
        loop {
            tick.tick().await;
            tally.flush();
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_thousand_refusals_are_one_summary_with_counts_per_cause() {
        let tally = RefusalTally::new(false);
        for _ in 0..997 {
            tally.note("rate_limit_exceeded", None);
        }
        for _ in 0..3 {
            tally.note("invalid_token", None);
        }
        let summary = tally.take();
        assert_eq!(
            summary,
            Some(Summary {
                total: 1000,
                counts: "invalid_token:3,rate_limit_exceeded:997".into(),
                owners: None,
                owners_left_out: 0,
            })
        );
        // The window starts again: nothing more to write.
        assert_eq!(tally.take(), None);
    }

    #[test]
    fn owners_are_only_kept_when_the_switch_is_on() {
        let off = RefusalTally::new(false);
        off.note("rate_limit_exceeded", Some("acct_1"));
        assert_eq!(off.take().and_then(|s| s.owners), None);

        let on = RefusalTally::new(true);
        on.note("rate_limit_exceeded", Some("acct_2"));
        on.note("rate_limit_exceeded", Some("acct_1"));
        on.note("rate_limit_exceeded", Some("acct_1"));
        on.note("invalid_token", None);
        let s = on.take();
        assert_eq!(s.as_ref().map(|s| s.total), Some(4));
        assert_eq!(s.and_then(|s| s.owners).as_deref(), Some("acct_1,acct_2"));
    }

    #[test]
    fn at_most_twenty_owners_and_never_an_email() {
        let tally = RefusalTally::new(true);
        tally.note("rate_limit_exceeded", Some("someone@example.com"));
        for i in 0..30 {
            tally.note("rate_limit_exceeded", Some(&format!("acct_{i:02}")));
        }
        let s = tally.take();
        let owners = s
            .as_ref()
            .and_then(|s| s.owners.clone())
            .unwrap_or_default();
        assert_eq!(owners.split(',').count(), MAX_OWNERS);
        assert!(owners.contains("[email-redacted]"), "{owners}");
        assert!(!owners.contains("example.com"), "{owners}");
        assert_eq!(s.map(|s| s.owners_left_out), Some(11));
    }

    #[test]
    fn nothing_refused_writes_nothing() {
        assert!(!RefusalTally::new(true).flush());
    }
}
