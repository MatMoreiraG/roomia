# Issue #94 — quota caps

- Delegated calls use one configured cap per window. The confirmation flag, terminal challenge, detached-runner handshake, and MCP confirmation message were removed.
- Budget writes use `account weekly_cap five_hour_cap`. Existing rows in that order still work. In legacy five-column rows, Roomia reads only the cap columns. Room overrides accept the old threshold keys and drop them when rewritten. Budget and room override caps accept integers from 1 to 100.
- Recent job costs are compared with the effective cap. The 5 h prediction override skips that forecast at both preflight and dispatch. Observed caps, freshness checks, weekly forecasts, and in-flight cap enforcement still apply.
- Quota cards use one marker per window. Amber now indicates usage within five points of the cap. JSON `share_used_percent` already divided by the effective cap, and tests retain that coverage. Briefings and other quota displays use the shared cap-only formatter.

## Verification

Standalone `rustfmt --edition 2024 --config skip_children=true --check` passed on all modified Rust files. `git diff --check` passed. A case-insensitive search found legacy threshold keys only in compatibility code and its test, with no remaining quota confirmation or threshold enforcement references.

The sandbox restriction on Cargo prevented `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test`. The updated tests cover legacy inputs, cap-only writes, room override expiry, predicted cap refusals, the 5 h override, noninteractive background calls, and automatic fallback.

Git could not stage the work because the checkout's Git metadata is read-only. The changes are in the reserved checkout for Roomia to save. The intended commit message is `Use quota caps for delegated calls`.
