# J5 report

Changed: crates/roomia-core/src/jobs.rs, crates/roomia-core/src/statusline.rs.

Done: Status::Merging (pending, not seated) and Status::Blocked (terminal); enter_merge, record_merge;
finish accepts Merging (Err or merge.state=="blocked" -> Blocked, else Done); merge wait is removed from
`started` on finish (so runtime, overrun and estimates exclude it) and kept as `merge_seconds`;
Merging elapsed/overdue stop at `merge_started`; label/marker/order; test_counts pub(crate);
view fields `merge`, `merge_seconds`, `blocked_reason`; JobSummary gained `merge_started`.
Tests: 5 new in jobs::tests (chair freed, finish done/blocked, merge time excluded, labels, old JSON).

Results:
- `cargo test -p roomia-core jobs`: 43 passed; 1 failed (replacing_chair_six..., also fails alone, assert at jobs.rs:2938); 0 ignored.
- `cargo test -p roomia-core`: 270 passed; 2 failed (chair_six, tests::sandbox_fixtures_skip_masked_candidates, also fails alone); 1 ignored.
- `cargo clippy -p roomia-core --all-targets`: clean.
- `cargo test --workspace` / workspace clippy: do NOT compile. roomia-cli
  `src/providers/claude_code/statusline.rs:324` has an exhaustive `match Status` that needs
  `Status::Merging` and `Status::Blocked` arms (outside my files; for J7/leader: Merging like Running, Blocked like Failed).
