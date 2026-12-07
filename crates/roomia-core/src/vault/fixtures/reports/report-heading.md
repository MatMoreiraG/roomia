The slow rebuild comes from re-running `last_writers()` on every read when `vault_head` is missing.

## Report
Done: Added a `vault_head` equality guard in `crates/roomia-core/src/vault.rs` before calling `last_writers()`.
Decisions: Cached by `vault_head` instead of directory mtime; rejected mtime because git checkouts rewrite timestamps.
Left: nothing
