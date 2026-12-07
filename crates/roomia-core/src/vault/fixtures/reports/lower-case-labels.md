done: Checked `crates/roomia-core/src/vault/retrieve.rs` for how room-scoped rules are capped at three.
went wrong: Could not run the CLI integration suite because `roomia` binary was not rebuilt.
left: Rebuild `roomia-cli` and re-run `cargo test --test vault`.
