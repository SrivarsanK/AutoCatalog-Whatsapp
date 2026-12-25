use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use governor::clock::{Clock, DefaultClock};
use governor::{DefaultKeyedRateLimiter, Quota, RateLimiter};

const CLEANUP_EVERY_N_CHECKS: u64 = 256;
const MAX_TRACKED_PENALTY_KEYS: usize = 4_096;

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

/// Bounded per-client failed-authentication penalty limiter.
///
/// Legitimate callers only invoke `is_blocked` (read-only, zero allocation) and never consume
/// failure budget. Only failed authentication attempts call `record_failure`; once a client
/// reaches `max_failures` within `window`, subsequent requests are rejected before reading bodies.
#[derive(Clone)]
pub struct FailurePenaltyLimiter {
    entries: Arc<StdMutex<HashMap<String, (Instant, u32)>>>,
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
            entries: Arc::new(StdMutex::new(HashMap::new())),
            max_failures: max_failures.max(1),
            window: window.max(Duration::from_millis(1)),
            max_entries: max_entries.max(1),
        }
    }

    pub fn is_blocked(&self, key: &str) -> bool {
        let map = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.get(key).is_some_and(|&(start, count)| {
            start.elapsed() < self.window && count >= self.max_failures
        })
    }

    pub fn record_failure(&self, key: &str) {
        let mut map = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = Instant::now();

        if let Some(entry) = map.get_mut(key) {
            if entry.0.elapsed() >= self.window {
                *entry = (now, 1);
            } else {
                entry.1 = entry.1.saturating_add(1);
            }
            return;
        }

        if map.len() >= self.max_entries {
            map.retain(|_, (start, _)| start.elapsed() < self.window);
            if map.len() >= self.max_entries {
                if let Some(oldest_unblocked) = map
                    .iter()
                    .filter(|(_, (_, count))| *count < self.max_failures)
                    .min_by_key(|(_, (start, _))| *start)
                    .map(|(k, _)| k.clone())
                {
                    map.remove(&oldest_unblocked);
                } else {
                    // All retained slots hold active blocks: preserve existing lockouts and keep
                    // memory bounded without affecting legitimate traffic that only calls is_blocked.
                    tracing::warn!(
                        capacity = self.max_entries,
                        "Webhook failed-auth penalty table saturated with active blocks; preserving active lockouts"
                    );
                    return;
                }
            }
        }

        map.insert(key.to_owned(), (now, 1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_penalty_limiter_preserves_active_blocks_under_eviction_pressure() {
        let limiter = FailurePenaltyLimiter::with_capacity(2, Duration::from_secs(60), 2);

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

        // All capacity slots are now actively blocked: another failing key must not evict them.
        limiter.record_failure("attacker_overflow");
        assert!(limiter.is_blocked("attacker_blocked_1"));
        assert!(limiter.is_blocked("attacker_blocked_2"));
        assert!(!limiter.is_blocked("meta_legitimate_ip"));
    }
}
