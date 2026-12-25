use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use governor::clock::{Clock, DefaultClock};
use governor::{DefaultDirectRateLimiter, DefaultKeyedRateLimiter, Quota, RateLimiter};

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
    /// Once it reaches `max_failures` within `window`, unverified callers are subject to a
    /// bounded trickle throttle (`overflow_throttle`) rather than blanket rejection so genuine
    /// new or expired-TTL Meta egress IPs can still reach HMAC verification and earn trust.
    overflow: Option<(Instant, u32)>,
    /// Bounded allowset of recently authenticated client IPs (populated after valid webhook auth).
    verified_ips: HashMap<String, Instant>,
}

/// Bounded per-client failed-authentication penalty limiter with bounded overflow throttling.
///
/// Legitimate callers only invoke `is_blocked` (read-only on normal load) and never consume
/// failure budget. Only failed authentication attempts call `record_failure`; once a client
/// reaches `max_failures` within `window`, subsequent requests are rejected before reading bodies.
/// When all `max_entries` slots hold active blocks, overflow failures engage a single bounded
/// trickle limiter (`overflow_throttle`) for unverified callers so abusive floods stay throttled
/// while genuine new or expired-TTL callers can still reach HMAC verification and establish trust.
#[derive(Clone)]
pub struct FailurePenaltyLimiter {
    state: Arc<StdMutex<PenaltyState>>,
    overflow_throttle: Arc<DefaultDirectRateLimiter>,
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
        let failures = max_failures.max(1);
        let win = window.max(Duration::from_millis(1));
        let throttle_period = win
            .checked_div(failures)
            .unwrap_or(Duration::from_millis(1))
            .max(Duration::from_millis(1));
        let overflow_quota = Quota::with_period(throttle_period)
            .unwrap_or_else(|| Quota::per_minute(NonZeroU32::MIN))
            .allow_burst(NonZeroU32::MIN);
        Self {
            state: Arc::new(StdMutex::new(PenaltyState {
                entries: HashMap::new(),
                overflow: None,
                verified_ips: HashMap::new(),
            })),
            overflow_throttle: Arc::new(RateLimiter::direct(overflow_quota)),
            max_failures: failures,
            window: win,
            max_entries: max_entries.max(1),
        }
    }

    /// Record a client IP that passed cryptographic webhook authentication so active Meta egress
    /// IPs remain completely unthrottled if a distributed flood saturates the penalty table.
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
        let overflow_active_for_caller = {
            let st = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());

            if st.entries.get(key).is_some_and(|&(start, count)| {
                start.elapsed() < self.window && count >= self.max_failures
            }) {
                return true;
            }

            let overflow_active = st.overflow.is_some_and(|(start, count)| {
                start.elapsed() < self.window && count >= self.max_failures
            });
            if !overflow_active {
                return false;
            }

            let recently_verified = st
                .verified_ips
                .get(key)
                .is_some_and(|ts| ts.elapsed() < VERIFIED_IP_TTL);
            !recently_verified
        };

        if overflow_active_for_caller {
            return self.overflow_throttle.check().is_err();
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
                            "Webhook failed-auth penalty table saturated with active blocks; enabling bounded overflow throttling for unverified callers"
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
    fn failure_penalty_limiter_preserves_active_blocks_and_allows_genuine_auth_during_overflow() {
        let limiter = FailurePenaltyLimiter::with_capacity(2, Duration::from_secs(60), 2);
        limiter.record_verified("meta_verified_ip");

        limiter.record_failure("attacker_blocked_1");
        limiter.record_failure("attacker_blocked_1");
        limiter.record_failure("attacker_partial");
        assert!(limiter.is_blocked("attacker_blocked_1"));
        assert!(!limiter.is_blocked("attacker_partial"));

        limiter.record_failure("attacker_blocked_2");
        limiter.record_failure("attacker_blocked_2");
        assert!(limiter.is_blocked("attacker_blocked_1"));
        assert!(limiter.is_blocked("attacker_blocked_2"));

        limiter.record_failure("attacker_overflow_1");
        limiter.record_failure("attacker_overflow_2");
        assert!(limiter.is_blocked("attacker_blocked_1"));
        assert!(limiter.is_blocked("attacker_blocked_2"));
        assert!(!limiter.is_blocked("meta_verified_ip"));

        // First unverified caller gets the single bounded trickle slot to authenticate.
        assert!(
            !limiter.is_blocked("meta_new_egress_ip"),
            "genuine new caller must get a bounded trickle slot to reach HMAC verification"
        );
        // Follow-up unverified flood requests are throttled immediately.
        assert!(
            limiter.is_blocked("attacker_flood_ip"),
            "subsequent unverified flood requests must be throttled during overflow"
        );
        // Once the genuine caller authenticates and calls record_verified, it runs unthrottled.
        limiter.record_verified("meta_new_egress_ip");
        assert!(!limiter.is_blocked("meta_new_egress_ip"));
        assert!(!limiter.is_blocked("meta_new_egress_ip"));
    }
}
