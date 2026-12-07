Yes, `Vault::lint` scans `user/` notes for broken links and components without modifying them.

1. `list_markdown` includes `user/`.
2. Only dot folders are skipped.

Done: Verified `user/` handling in `crates/roomia-core/src/vault/lint.rs` and `crates/roomia-core/src/vault.rs`.
Left: nothing
