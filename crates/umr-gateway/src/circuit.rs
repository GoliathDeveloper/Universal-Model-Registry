//! In-memory per-provider circuit breaker (design §5.2).
//!
//! States: `Closed` (normal), `Open` (short-circuit until cooldown elapses),
//! `HalfOpen` (a single trial is allowed after cooldown). All methods take
//! `now: Instant` so tests are deterministic. This state is **in-memory only**
//! and is never persisted to the registry (design §5.4 / §A.11).

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Circuit state for a provider key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CircuitState {
    /// Normal operation.
    Closed,
    /// Short-circuiting; no requests allowed until cooldown elapses.
    Open,
    /// Cooldown elapsed; a trial request is allowed.
    HalfOpen,
}

#[derive(Debug, Clone)]
struct Entry {
    state: CircuitState,
    failures: u32,
    opened_until: Option<Instant>,
}

/// In-memory circuit breaker keyed by provider id.
#[derive(Debug, Clone)]
pub struct CircuitBreaker {
    threshold: u32,
    cooldown: Duration,
    entries: HashMap<String, Entry>,
}

impl CircuitBreaker {
    /// Create a breaker that opens after `threshold` consecutive failures and
    /// stays open for `cooldown`. A zero threshold is treated as `1`.
    pub fn new(threshold: u32, cooldown: Duration) -> Self {
        Self {
            threshold: threshold.max(1),
            cooldown,
            entries: HashMap::new(),
        }
    }

    /// Current state for `key` (unknown keys are `Closed`).
    pub fn state(&self, key: &str) -> CircuitState {
        self.entries
            .get(key)
            .map(|e| e.state)
            .unwrap_or(CircuitState::Closed)
    }

    /// Whether a request may be attempted for `key` at `now`.
    ///
    /// Returns `false` while `Open` and the cooldown has not elapsed. Once the
    /// cooldown has elapsed it transitions to `HalfOpen` and allows the trial.
    pub fn allow(&mut self, key: &str, now: Instant) -> bool {
        let Some(entry) = self.entries.get_mut(key) else {
            return true;
        };
        match entry.state {
            CircuitState::Closed | CircuitState::HalfOpen => true,
            CircuitState::Open => match entry.opened_until {
                Some(until) if now >= until => {
                    entry.state = CircuitState::HalfOpen;
                    true
                }
                Some(_) => false,
                None => {
                    entry.state = CircuitState::HalfOpen;
                    true
                }
            },
        }
    }

    /// Record a successful request: close the circuit and reset the count.
    pub fn record_success(&mut self, key: &str) {
        self.entries.insert(
            key.to_string(),
            Entry {
                state: CircuitState::Closed,
                failures: 0,
                opened_until: None,
            },
        );
    }

    /// Record a failed request: increment the count and open the circuit once
    /// the threshold is reached (or immediately if a half-open trial failed).
    pub fn record_failure(&mut self, key: &str, now: Instant) {
        let entry = self.entries.entry(key.to_string()).or_insert(Entry {
            state: CircuitState::Closed,
            failures: 0,
            opened_until: None,
        });
        entry.failures = entry.failures.saturating_add(1);
        if entry.state == CircuitState::HalfOpen || entry.failures >= self.threshold {
            entry.state = CircuitState::Open;
            entry.opened_until = Some(now + self.cooldown);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_key_is_closed_and_allowed() {
        let mut b = CircuitBreaker::new(3, Duration::from_secs(10));
        let now = Instant::now();
        assert_eq!(b.state("p"), CircuitState::Closed);
        assert!(b.allow("p", now));
        assert_eq!(b.state("p"), CircuitState::Closed);
    }

    #[test]
    fn opens_after_threshold_consecutive_failures() {
        let mut b = CircuitBreaker::new(2, Duration::from_secs(10));
        let now = Instant::now();
        b.record_failure("p", now);
        assert_eq!(b.state("p"), CircuitState::Closed);
        assert!(b.allow("p", now));
        b.record_failure("p", now);
        assert_eq!(b.state("p"), CircuitState::Open);
        assert!(!b.allow("p", now + Duration::from_secs(1)));
    }

    #[test]
    fn success_resets_failure_count() {
        let mut b = CircuitBreaker::new(2, Duration::from_secs(10));
        let now = Instant::now();
        b.record_failure("p", now);
        b.record_success("p");
        b.record_failure("p", now);
        assert_eq!(b.state("p"), CircuitState::Closed);
    }

    #[test]
    fn allows_half_open_trial_after_cooldown() {
        let mut b = CircuitBreaker::new(1, Duration::from_secs(10));
        let now = Instant::now();
        b.record_failure("p", now);
        assert_eq!(b.state("p"), CircuitState::Open);
        let later = now + Duration::from_secs(11);
        assert!(b.allow("p", later));
        assert_eq!(b.state("p"), CircuitState::HalfOpen);
    }

    #[test]
    fn half_open_trial_failure_reopens() {
        let mut b = CircuitBreaker::new(1, Duration::from_secs(10));
        let now = Instant::now();
        b.record_failure("p", now);
        let later = now + Duration::from_secs(11);
        assert!(b.allow("p", later));
        assert_eq!(b.state("p"), CircuitState::HalfOpen);
        b.record_failure("p", later);
        assert_eq!(b.state("p"), CircuitState::Open);
        assert!(!b.allow("p", later + Duration::from_secs(1)));
        assert!(b.allow("p", later + Duration::from_secs(10)));
    }

    #[test]
    fn half_open_trial_success_closes() {
        let mut b = CircuitBreaker::new(1, Duration::from_secs(10));
        let now = Instant::now();
        b.record_failure("p", now);
        let later = now + Duration::from_secs(11);
        assert!(b.allow("p", later));
        b.record_success("p");
        assert_eq!(b.state("p"), CircuitState::Closed);
    }

    #[test]
    fn keys_are_independent() {
        let mut b = CircuitBreaker::new(1, Duration::from_secs(10));
        let now = Instant::now();
        b.record_failure("p1", now);
        assert!(!b.allow("p1", now));
        assert!(b.allow("p2", now));
    }
}
