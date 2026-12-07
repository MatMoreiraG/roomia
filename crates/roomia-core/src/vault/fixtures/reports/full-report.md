Done: Added path boundary checks to `crates/roomia-core/src/vault/link.rs` and updated unit tests.
Went wrong: Initial regex skipped trailing periods; replaced it with explicit boundary checks.
Learned: `link.rs`: `vault.rs.bak` must not match `vault.rs` because `.` is followed by an alphanumeric character.
Decisions: Used a hand-written token scanner instead of `regex`; avoids adding a new crate dependency.
Left: Run `cargo test -p roomia-core` in CI.
