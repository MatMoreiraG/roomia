use throttle::TokenBucket;

#[test]
fn starts_full() {
    let mut bucket = TokenBucket::new(5, 1, 0);
    assert_eq!(bucket.available(0), 5);
}

#[test]
fn takes_and_refuses() {
    let mut bucket = TokenBucket::new(3, 1, 0);
    assert!(bucket.try_take(2, 0));
    assert!(!bucket.try_take(2, 0));
    assert!(bucket.try_take(1, 0));
}

#[test]
fn refills_after_a_second() {
    let mut bucket = TokenBucket::with_tokens(10, 4, 0, 0);
    assert_eq!(bucket.available(1000), 4);
    assert_eq!(bucket.available(60_000), 10);
}

#[test]
fn never_for_requests_above_capacity() {
    let mut bucket = TokenBucket::new(3, 1, 0);
    assert_eq!(bucket.wait_ms(4, 0), None);
    assert_eq!(bucket.wait_ms(3, 0), Some(0));
}
