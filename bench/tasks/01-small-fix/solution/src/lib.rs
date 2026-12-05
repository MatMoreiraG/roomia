//! A token bucket rate limiter driven by a caller-supplied millisecond clock.
//!
//! The bucket holds up to `capacity` tokens and refills continuously at
//! `rate_per_sec` tokens per second. Callers pass the current time on every
//! call, which keeps the limiter deterministic and easy to test.

/// A token bucket. Tokens are whole numbers; refill is continuous.
///
/// The level is kept in thousandths of a token, so a refill of
/// `elapsed_ms * rate_per_sec` thousandths is exact and fractions carry over.
#[derive(Debug, Clone)]
pub struct TokenBucket {
    capacity: u64,
    rate_per_sec: u64,
    milli_tokens: u128,
    last_ms: u64,
}

impl TokenBucket {
    /// Creates a full bucket.
    pub fn new(capacity: u64, rate_per_sec: u64, now_ms: u64) -> Self {
        Self::with_tokens(capacity, rate_per_sec, capacity, now_ms)
    }

    /// Creates a bucket that starts with `tokens` tokens (capped at capacity).
    pub fn with_tokens(capacity: u64, rate_per_sec: u64, tokens: u64, now_ms: u64) -> Self {
        TokenBucket {
            capacity,
            rate_per_sec,
            milli_tokens: u128::from(tokens.min(capacity)) * 1000,
            last_ms: now_ms,
        }
    }

    pub fn capacity(&self) -> u64 {
        self.capacity
    }

    fn limit(&self) -> u128 {
        u128::from(self.capacity) * 1000
    }

    fn refill(&mut self, now_ms: u64) {
        if now_ms <= self.last_ms {
            return;
        }
        let elapsed = u128::from(now_ms - self.last_ms);
        // Both factors fit in 64 bits, so the product fits in 128.
        let added = elapsed * u128::from(self.rate_per_sec);
        self.milli_tokens = self.milli_tokens.saturating_add(added).min(self.limit());
        self.last_ms = now_ms;
    }

    /// Whole tokens available at `now_ms`.
    pub fn available(&mut self, now_ms: u64) -> u64 {
        self.refill(now_ms);
        // At most `capacity`, so it fits in u64.
        (self.milli_tokens / 1000) as u64
    }

    /// Takes `n` tokens if they are all available. Takes nothing otherwise.
    pub fn try_take(&mut self, n: u64, now_ms: u64) -> bool {
        self.refill(now_ms);
        let needed = u128::from(n) * 1000;
        if self.milli_tokens >= needed {
            self.milli_tokens -= needed;
            true
        } else {
            false
        }
    }

    /// Milliseconds from `now_ms` until `try_take(n, ..)` would succeed, or
    /// `None` if it never can. Returns `Some(0)` if it would succeed now.
    pub fn wait_ms(&mut self, n: u64, now_ms: u64) -> Option<u64> {
        self.refill(now_ms);
        if n > self.capacity {
            return None;
        }
        let needed = u128::from(n) * 1000;
        if self.milli_tokens >= needed {
            return Some(0);
        }
        if self.rate_per_sec == 0 {
            return None;
        }
        let missing = needed - self.milli_tokens;
        let rate = u128::from(self.rate_per_sec);
        // The reference time can be later than `now_ms` if the clock stepped back.
        let behind = u128::from(self.last_ms.saturating_sub(now_ms));
        u64::try_from(missing.div_ceil(rate) + behind).ok()
    }
}
