use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use governor::clock::{Clock, DefaultClock};
use governor::{DefaultKeyedRateLimiter, Quota, RateLimiter};

const CLEANUP_EVERY_N_CHECKS: u64 = 256;
const MAX_TRACKED_PENALTY_KEYS: usize = 4_096;
const MAX_VERIFIED_IPS: usize = 256;
const VERIFIED_IP_TTL: Duration = Duration::from_secs(15 * 60);

/// Bounded keyed per-sender / per-client token-bucket rate limiter.
#[derive(Clone)]
pub struct KeyedLimiter {
    inner: Arc<DefaultKeyedRateLimiter<String>>,
    checks: Arc<AtomicU64>,
    min_interval: Duration,
}

impl KeyedLimiter {
    pub fn per_minute(max_per_minute: u32) -> Self {
        let count = NonZeroU32::new(max_per_minute.max(1)).unwrap_or(NonZeroU32::MIN);
        let quota = Quota::per_minute(count);
        let min_interval = Duration::from_secs_f64(60.0 / f64::from(count.get()));
        Self::from_quota(quota, min_interval)
    }

    pub fn with_interval(interval: Duration) -> Self {
        let clamped = interval.max(Duration::from_millis(1));
        let quota =
            Quota::with_period(clamped).unwrap_or_else(|| Quota::per_minute(NonZeroU32::MIN));
        Self::from_quota(quota, clamped)
    }

    fn from_quota(quota: Quota, min_interval: Duration) -> Self {
        Self {
            inner: Arc::new(RateLimiter::keyed(quota)),
            checks: Arc::new(AtomicU64::new(0)),
            min_interval,
        }
    }

    pub const fn min_interval(&self) -> Duration {
        self.min_interval
    }

    pub fn check(&self, key: &str) -> bool {
        self.maybe_prune();
        self.inner.check_key(&key.to_owned()).is_ok()
    }

    /// Wait asynchronously until one token is consumed from this shared keyed limiter.
    pub async fn await_key(&self, key: &str) {
        let owned = key.to_owned();
        let clock = DefaultClock::default();
        loop {
            self.maybe_prune();
            match self.inner.check_key(&owned) {
                Ok(()) => return,
                Err(not_until) => {
                    let wait = not_until.wait_time_from(clock.now());
                    tokio::time::sleep(wait.max(Duration::from_millis(1))).await;
                }
            }
        }
    }

    fn maybe_prune(&self) {
        if self
            .checks
            .fetch_add(1, Ordering::Relaxed)
            .is_multiple_of(CLEANUP_EVERY_N_CHECKS)
        {
            self.inner.retain_recent();
            self.inner.shrink_to_fit();
        }
    }
}

struct PenaltyState {
    entries: HashMap<String, (Instant, u32)>,
    /// Shared overflow counter incremented when `entries` is saturated with active blocks.
    /// Once it reaches `max_failures` within `window`, unverified keys are blocked fail-closed
    /// while recently HMAC-verified callers in `verified_ips` remain exempt (unless explicitly
    /// blocked in `entries`).
    overflow: Option<(Instant, u32)>,
    /// Bounded allowset of recently authenticated client IPs (populated after valid webhook HMAC).
    verified_ips: HashMap<String, Instant>,
}

/// Bounded per-client failed-authentication penalty limiter with an enforceable overflow policy.
///
/// Legitimate callers only invoke `is_blocked` (read-only) and never consume failure budget.
/// Only failed authentication attempts call `record_failure`; once a client reaches `max_failures`
/// within `window`, subsequent requests are rejected before reading bodies. When all `max_entries`
/// slots hold active blocks, overflow failures accumulate in a shared `overflow` window that
/// blocks unverified callers fail-closed while preserving access for recently HMAC-verified IPs.
#[derive(Clone)]
pub struct FailurePenaltyLimiter {
    state: Arc<StdMutex<PenaltyState>>,
    max_failures: u32,
    window: Duration,
    max_entries: usize,
}

impl FailurePenaltyLimiter {
    pub fn per_minute(max_failures: u32) -> Self {
        Self::with_window(max_failures, Duration::from_secs(60))
    }

    pub fn with_window(max_failures: u32, window: Duration) -> Self {
        Self::with_capacity(max_failures, window, MAX_TRACKED_PENALTY_KEYS)
    }

    pub fn with_capacity(max_failures: u32, window: Duration, max_entries: usize) -> Self {
        Self {
            state: Arc::new(StdMutex::new(PenaltyState {
                entries: HashMap::new(),
                overflow: None,
                verified_ips: HashMap::new(),
            })),
            max_failures: max_failures.max(1),
            window: window.max(Duration::from_millis(1)),
            max_entries: max_entries.max(1),
        }
    }

    /// Record a client IP that passed cryptographic webhook authentication so active Meta egress
    /// IPs remain reachable if a distributed flood saturates the penalty table.
    pub fn record_verified(&self, key: &str) {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = Instant::now();
        if st.verified_ips.len() >= MAX_VERIFIED_IPS && !st.verified_ips.contains_key(key) {
            st.verified_ips
                .retain(|_, ts| ts.elapsed() < VERIFIED_IP_TTL);
            if st.verified_ips.len() >= MAX_VERIFIED_IPS
                && let Some(oldest) = st
                    .verified_ips
                    .iter()
                    .min_by_key(|(_, ts)| **ts)
                    .map(|(k, _)| k.clone())
            {
                st.verified_ips.remove(&oldest);
            }
        }
        st.verified_ips.insert(key.to_owned(), now);
    }

    pub fn is_blocked(&self, key: &str) -> bool {
        let st = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if st.entries.get(key).is_some_and(|&(start, count)| {
            start.elapsed() < self.window && count >= self.max_failures
        }) {
            return true;
        }

        if let Some((overflow_start, overflow_count)) = st.overflow
            && overflow_start.elapsed() < self.window
            && overflow_count >= self.max_failures
        {
            let recently_verified = st
                .verified_ips
                .get(key)
                .is_some_and(|ts| ts.elapsed() < VERIFIED_IP_TTL);
            return !recently_verified;
        }

        false
    }

    pub fn record_failure(&self, key: &str) {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = Instant::now();

        if let Some(entry) = st.entries.get_mut(key) {
            if entry.0.elapsed() >= self.window {
                *entry = (now, 1);
            } else {
                entry.1 = entry.1.saturating_add(1);
            }
            return;
        }

        if st.entries.len() >= self.max_entries {
            st.entries
                .retain(|_, (start, _)| start.elapsed() < self.window);
            if st.entries.len() >= self.max_entries {
                if let Some(oldest_unblocked) = st
                    .entries
                    .iter()
                    .filter(|(_, (_, count))| *count < self.max_failures)
                    .min_by_key(|(_, (start, _))| *start)
                    .map(|(k, _)| k.clone())
                {
                    st.entries.remove(&oldest_unblocked);
                } else {
                    // All retained slots hold active blocks: preserve every active block and
                    // account overflow failures in a bounded shared window (blocking unverified
                    // callers fail-closed once the threshold is reached while keeping verified
                    // Meta egress IPs unaffected).
                    let next_count = match st.overflow {
                        Some((start, count)) if start.elapsed() < self.window => {
                            let updated = count.saturating_add(1);
                            st.overflow = Some((start, updated));
                            updated
                        }
                        _ => {
                            st.overflow = Some((now, 1));
                            1
                        }
                    };
                    if next_count == self.max_failures {
                        tracing::warn!(
                            capacity = self.max_entries,
                            "Webhook failed-auth penalty table saturated with active blocks; enabling bounded overflow block for unverified callers"
                        );
                    }
                    return;
                }
            }
        }

        st.entries.insert(key.to_owned(), (now, 1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_penalty_limiter_preserves_active_blocks_and_enforces_overflow_policy() {
        let limiter = FailurePenaltyLimiter::with_capacity(2, Duration::from_secs(60), 2);
        limiter.record_verified("meta_verified_ip");

        limiter.record_failure("attacker_blocked_1");
        limiter.record_failure("attacker_blocked_1");
        limiter.record_failure("attacker_partial");
        assert!(limiter.is_blocked("attacker_blocked_1"));
        assert!(!limiter.is_blocked("attacker_partial"));

        // A third key evicts the unblocked entry while preserving attacker_blocked_1.
        limiter.record_failure("attacker_blocked_2");
        limiter.record_failure("attacker_blocked_2");
        assert!(limiter.is_blocked("attacker_blocked_1"));
        assert!(limiter.is_blocked("attacker_blocked_2"));

        // All capacity slots hold active blocks: overflow failures trigger the bounded overflow
        // block after max_failures while keeping both active blocks and verified Meta IPs intact.
        limiter.record_failure("attacker_overflow_1");
        assert!(!limiter.is_blocked("attacker_overflow_1"));
        limiter.record_failure("attacker_overflow_2");
        assert!(limiter.is_blocked("attacker_blocked_1"));
        assert!(limiter.is_blocked("attacker_blocked_2"));
        assert!(limiter.is_blocked("attacker_overflow_2"));
        assert!(limiter.is_blocked("unverified_new_ip"));
        assert!(
            !limiter.is_blocked("meta_verified_ip"),
            "recently HMAC-verified Meta egress IPs must stay reachable during overflow lockout"
        );
    }
}
