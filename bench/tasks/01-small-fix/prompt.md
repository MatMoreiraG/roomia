This Rust crate (`throttle`) has a token bucket rate limiter in `src/lib.rs`. Users report four problems:

1. A client that polls often never gets tokens back. With 50 tokens per second and a call every 10 ms, the bucket stays empty for good, though it refills when polled once a second.
2. After a very long idle period the bucket panics in debug builds.
3. On some hosts the clock steps back by a few milliseconds, and then the bucket panics.
4. `wait_ms(n, now)` sometimes returns a time after which `try_take(n, ..)` still fails.

Fix all four in `src/lib.rs` without changing the public API. The intended behavior:

- Refill is continuous at `rate_per_sec / 1000` tokens per millisecond, with fractions carried over. How often the bucket is polled must not change how many tokens are available at a given time. Available tokens are the whole part, and the bucket never holds more than `capacity`; anything above it is lost, fractions included.
- A time earlier than the latest time seen counts as no time passing. The latest time stays the reference.
- `wait_ms` returns the smallest wait after which `try_take(n, now + wait)` succeeds, `Some(0)` if it would succeed now, and `None` if it never can (`n` above capacity, or no refill and not enough tokens).
- No call may panic or overflow, for any `u64` arguments.

Keep the existing tests passing and add tests for these cases. Run `cargo test`.
