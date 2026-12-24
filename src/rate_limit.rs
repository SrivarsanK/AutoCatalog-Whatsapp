use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use governor::{DefaultKeyedRateLimiter, Quota, RateLimiter};

const CLEANUP_EVERY_N_CHECKS: u64 = 256;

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
