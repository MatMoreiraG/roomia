//! A token bucket rate limiter driven by a caller-supplied millisecond clock.
//!
//! The bucket holds up to `capacity` tokens and refills continuously at
//! `rate_per_sec` tokens per second. Callers pass the current time on every
//! call, which keeps the limiter deterministic and easy to test.

/// A token bucket. Tokens are whole numbers; refill is continuous.
#[derive(Debug, Clone)]
pub struct TokenBucket {
    capacity: u64,
    rate_per_sec: u64,
    tokens: u64,
    last_ms: u64,
}

impl TokenBucket {
    /// Creates a full bucket.
    pub fn new(capacity: u64, rate_per_sec: u64, now_ms: u64) -> Self {
        TokenBucket {
            capacity,
            rate_per_sec,
            tokens: capacity,
            last_ms: now_ms,
        }
    }

    /// Creates a bucket that starts with `tokens` tokens (capped at capacity).
    pub fn with_tokens(capacity: u64, rate_per_sec: u64, tokens: u64, now_ms: u64) -> Self {
        TokenBucket {
            capacity,
            rate_per_sec,
            tokens: tokens.min(capacity),
            last_ms: now_ms,
        }
    }

    pub fn capacity(&self) -> u64 {
        self.capacity
    }

    fn refill(&mut self, now_ms: u64) {
        let elapsed = now_ms - self.last_ms;
        let added = elapsed * self.rate_per_sec / 1000;
        self.tokens = (self.tokens + added).min(self.capacity);
        self.last_ms = now_ms;
    }

    /// Whole tokens available at `now_ms`.
    pub fn available(&mut self, now_ms: u64) -> u64 {
        self.refill(now_ms);
        self.tokens
    }

    /// Takes `n` tokens if they are all available. Takes nothing otherwise.
    pub fn try_take(&mut self, n: u64, now_ms: u64) -> bool {
        self.refill(now_ms);
        if self.tokens >= n {
            self.tokens -= n;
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
        if self.tokens >= n {
            return Some(0);
        }
        if self.rate_per_sec == 0 {
            return None;
        }
        let missing = n - self.tokens;
        Some(missing * 1000 / self.rate_per_sec)
    }
}
