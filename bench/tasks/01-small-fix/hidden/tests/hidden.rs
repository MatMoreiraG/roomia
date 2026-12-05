use throttle::TokenBucket;

#[test]
fn frequent_polling_refills() {
    let mut bucket = TokenBucket::with_tokens(100, 50, 0, 0);
    let mut now = 0;
    while now < 1000 {
        now += 10;
        bucket.available(now);
    }
    assert_eq!(bucket.available(1000), 50);
}

#[test]
fn polling_does_not_change_the_level() {
    for &(rate, step) in &[(7u64, 1u64), (3, 7), (999, 3), (1, 999), (1001, 13)] {
        let mut polled = TokenBucket::with_tokens(1_000_000, rate, 0, 0);
        let mut idle = TokenBucket::with_tokens(1_000_000, rate, 0, 0);
        let mut now = 0;
        while now < 20_000 {
            now += step;
            polled.available(now);
        }
        assert_eq!(polled.available(now), idle.available(now), "rate {rate}, step {step}");
        assert_eq!(polled.available(now), now * rate / 1000, "rate {rate}, step {step}");
    }
}

#[test]
fn fractions_survive_takes() {
    let mut bucket = TokenBucket::with_tokens(10, 3, 0, 0);
    // 3 per second: one token every 333.33 ms.
    assert!(!bucket.try_take(1, 333));
    assert!(bucket.try_take(1, 334));
    // 0.002 tokens were left over after the take at 334 ms.
    assert!(!bucket.try_take(1, 666));
    assert!(bucket.try_take(1, 667));
    assert_eq!(bucket.available(1000), 1);
}

#[test]
fn overflow_is_lost_at_capacity() {
    let mut bucket = TokenBucket::with_tokens(2, 3, 0, 0);
    assert_eq!(bucket.available(10_000), 2);
    assert!(bucket.try_take(2, 10_000));
    // Nothing above capacity was kept, fractions included.
    assert_eq!(bucket.available(10_333), 0);
    assert_eq!(bucket.available(10_334), 1);
}

#[test]
fn long_idle_does_not_overflow() {
    let mut bucket = TokenBucket::with_tokens(u64::MAX, u64::MAX, 0, 0);
    assert_eq!(bucket.available(u64::MAX), u64::MAX);
    let mut small = TokenBucket::with_tokens(5, 1_000_000_000, 0, 1);
    assert_eq!(small.available(u64::MAX), 5);
    assert!(small.try_take(5, u64::MAX));
    assert_eq!(small.wait_ms(5, u64::MAX), Some(1));
}

#[test]
fn huge_requests_do_not_overflow() {
    let mut bucket = TokenBucket::with_tokens(u64::MAX, 1, 0, 0);
    assert!(!bucket.try_take(u64::MAX, 5));
    assert_eq!(bucket.available(5), 0);
    let _ = bucket.wait_ms(u64::MAX, 5);
    let mut full = TokenBucket::new(u64::MAX, 0, 0);
    assert!(full.try_take(u64::MAX, 0));
    assert_eq!(full.wait_ms(1, 0), None);
}

#[test]
fn clock_stepping_back_counts_as_no_time() {
    let mut bucket = TokenBucket::with_tokens(100, 1000, 0, 1000);
    assert_eq!(bucket.available(990), 0);
    assert!(!bucket.try_take(1, 995));
    assert_eq!(bucket.wait_ms(1, 980), Some(21));
    assert_eq!(bucket.available(1000), 0);
    assert_eq!(bucket.available(1001), 1);
}

#[test]
fn wait_is_exact() {
    for &(capacity, rate, start, n) in &[
        (10u64, 3u64, 0u64, 1u64),
        (10, 3, 2, 5),
        (50, 7, 0, 50),
        (5, 1000, 0, 5),
        (8, 999, 3, 8),
        (100, 1, 0, 1),
    ] {
        let mut probe = TokenBucket::with_tokens(capacity, rate, start, 0);
        let wait = probe.wait_ms(n, 0).expect("reachable");
        let mut at = TokenBucket::with_tokens(capacity, rate, start, 0);
        assert!(at.try_take(n, wait), "cap {capacity} rate {rate} n {n}: wait {wait} too short");
        if wait > 0 {
            let mut before = TokenBucket::with_tokens(capacity, rate, start, 0);
            assert!(!before.try_take(n, wait - 1), "cap {capacity} rate {rate} n {n}: wait {wait} too long");
        }
    }
}

#[test]
fn wait_after_partial_refill() {
    let mut bucket = TokenBucket::with_tokens(10, 3, 0, 0);
    assert_eq!(bucket.available(100), 0);
    // 0.3 tokens now; 0.7 more needs 233.33 ms.
    assert_eq!(bucket.wait_ms(1, 100), Some(234));
    assert!(!bucket.clone().try_take(1, 333));
    assert!(bucket.try_take(1, 334));
}

#[test]
fn no_refill_and_not_enough() {
    let mut bucket = TokenBucket::with_tokens(10, 0, 3, 0);
    assert_eq!(bucket.wait_ms(3, 50), Some(0));
    assert_eq!(bucket.wait_ms(4, 50), None);
    assert_eq!(bucket.wait_ms(11, 50), None);
}
