This Rust crate (`nearpairs`) has one function, `count_close_pairs` in `src/lib.rs`. It is correct but quadratic, and production inputs (a million readings, windows of hundreds of thousands) take hours.

Make it fast while returning exactly the same count for every input: any `u32` values, any `window` (including 0 and larger than the input) and any `tolerance` (including 0 and `u32::MAX`). On a million readings with a window of 200,000 it should finish in well under a second in a release build. Keep the signature, use only the standard library, and run `cargo test --release`.
