# Issues #33 and #32

Date: 2026-12-04

## #33 Explain free-agent quota limits before dispatch

- Added `Quota::check_limited()` in `crates/roomia-core/src/quota.rs`. It refuses a call when a
  provider has already reported a window as `Limited`, with the same `ACCOUNT WINDOW quota is
  limited until ...` message used for limit-first failures.
- Explicit CLI calls now run the quota preflight for every adapter (`checked = !auto` in
  `crates/roomia-cli/src/calls.rs`), so a known limit is refused before a job is created instead of
  only being discovered from the provider.
- Queued explicit jobs recheck the limit at dispatch in `execute()`; a call that waited in the queue
  can therefore fail (or fall back) before the adapter starts. Auto calls keep their existing
  fallback behavior.
- MCP `check_quota` now calls `Quota::check_limited()` first and skips `Limited` rows in the
  threshold loop, so CLI and MCP report the same error.
- Regression test: `quota::tests::a_limited_window_is_refused_before_dispatch`, plus an extension to
  `opencode_limit_error_leads_the_failure_and_a_known_limit_refuses_the_next_call` in
  `crates/roomia-cli/tests/mcp.rs`. The latter now asserts that a CLI call is refused before
  dispatch and that the provider is not run again (`opencode-runs` stays at 1).

## #32 Keep quota percentages and posture wording consistent

- `Reading::Exact` now formats with `{value:.0}%` instead of `value.round()`. The quota table and the
  posture line therefore use the same rounding mode. This matters at half percentages: `100.5`
  used to print as `101%` in the quota and `100%` in the posture.
- Tightened `posture::tests::a_window_past_its_share_shows_the_same_rounded_percent_as_the_quota`
  to use `100.5`, assert the quota label says `100%`, and assert the posture says `5h 100%`. The
  test fails with the old `round()` formatting.
- Added `posture::tests::the_briefing_says_a_share_binds_unattended_calls_only`, which checks the
  briefing states that a quota share limits unattended calls, not watched interactive work. The
  wording itself was already present at HEAD (`crates/roomia-core/src/posture.rs:662`); the test
  now locks it in.

## Commands

Run with `ROOMIA_ROLE`, `ROOMIA_CAN`, `ROOMIA_DELEGATE` and `ROOMIA_ROOM_WRITES` unset and
`CARGO_TARGET_DIR=crates/roomia-core/target`.

- `cargo fmt --all -- --check` — passes.
- `cargo clippy --workspace --all-targets -- -D warnings` — passes.
- Targeted tests pass:
  - `quota::tests::a_limited_window_is_refused_before_dispatch`
  - `posture::tests::a_window_past_its_share_shows_the_same_rounded_percent_as_the_quota`
  - `posture::tests::the_briefing_says_a_share_binds_unattended_calls_only`
  - `opencode_limit_error_leads_the_failure_and_a_known_limit_refuses_the_next_call`
- `cargo test --workspace --no-fail-fast` — 2 targets still fail for environment reasons:
  - `roomia-cli --test mcp`: 44 passed, 38 failed. Every failure is
    `bwrap: Creating new namespace failed: nesting depth or /proc/sys/user/max_*_namespaces
    exceeded (ENOSPC)`. This shell cannot create a nested user namespace (`unshare --user` also
    fails with `No space left on device`), so the sandbox tests cannot start.
  - `roomia-core --lib`: 312 passed, 1 failed:
    `merge_queue::tests::a_leader_commit_during_the_test_retests_and_too_many_park`
    (`left: 0, right: 1` at `merge_queue.rs:1725`). The same test fails after temporarily restoring
    `quota.rs` and `posture.rs` from `HEAD`, so it is pre-existing and unrelated to these edits.

No commit was created.
