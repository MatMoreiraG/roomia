# J2 test runner

Implements job J2 from `issue-72-design.md`: test selection and execution for the merge queue.

## Files changed

- Added `crates/roomia-core/src/test_runner.rs`.
- Added exactly one line to `crates/roomia-core/src/lib.rs`: `pub mod test_runner;`.

No other files were touched. `NOTES.md`, `jobs.rs`, and `statusline.rs` were not modified.

## API

```rust
pub struct TestCmd { pub folder: PathBuf, pub command: String }

pub fn plan(
    command: &str,
    always: &[PathBuf],
    folders: &BTreeMap<PathBuf, String>,
    detected: &[(PathBuf, String)],
    changed: &[PathBuf],
) -> Vec<TestCmd>;

pub fn detect(workspace: &Path) -> Vec<(PathBuf, String)>;

pub fn run(checkout: &Path, cmds: &[TestCmd], opts: &RunOpts) -> TestOutcome;
```

`RunOpts` has `timeout`, `retry_failed`, `env`, `tail_lines`, and `sandboxed`. The sandbox field is
present but not wired in this job; a comment says the caller wraps the command with
`platform::sandbox`.

`TestOutcome` is a struct with `state: TestState`, optional `counts: Option<TestCounts>`, `excerpt`,
`reason`, and per-command `commands: Vec<TestCommandOutcome>`. `TestState` is one of `Passed`,
`PassedOnRetry`, `Failed`, `TimedOut`, `Unverified`.

## Behaviour

- `plan` merges `detected` with explicit `folders` (explicit entries win for the same folder),
  selects only folders that contain a changed path, and uses the longest matching prefix per path.
  `always` folders are added even when untouched. When nothing matches, the root `command` is used.
  When no command exists anywhere, the result is empty.
- `detect` walks the workspace root and two levels below it. It skips hidden directories, `target`,
  and `node_modules`. Marker precedence per folder is Cargo, package.json, pyproject.toml, go.mod,
  Makefile. A Cargo workspace root gives `cargo test --workspace`; other Cargo manifests give
  `cargo test`. A package.json needs a non-empty `scripts.test`. A Makefile needs a `test:` target.
- `run` uses `/bin/sh -c` with `exec 2>&1`, so stdout and stderr share one ordered stream, and keeps
  the last `tail_lines` lines. It uses the same timeout mechanism as `worker.rs`/`adapter::spawn`.
  A nonzero exit is retried once when `retry_failed` is set; a pass on the retry is
  `PassedOnRetry`. Timeouts are never retried.
- Cargo commands also get counts from a copied `jobs::test_counts` parser. A failing cargo command
  uses its `failures:` block as the excerpt. Other commands return only exit status and tail.
- No commands gives `Unverified` with a reason string.

## Tests

`cargo test -p roomia-core test_runner`:

```text
test result: ok. 14 passed; 0 failed; 0 ignored; 0 measured; 268 filtered out; finished in 0.15s
```

`env -u ROOMIA_ROLE cargo test -p roomia-core` (full core crate):

```text
test result: ok. 281 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 2.03s
test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
```

Without `env -u ROOMIA_ROLE`, one unrelated existing test fails because this agent sandbox sets
`ROOMIA_ROLE=junior`, and `Jobs::mark_seen` returns early when that variable is set:
`jobs::tests::replacing_chair_six_removes_its_marker_and_preserves_job_history`.

`env -u ROOMIA_ROLE cargo test --workspace --no-fail-fast`:

```text
test result: ok. 43 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.11s
test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.04s
test result: FAILED. 36 passed; 34 failed; 0 ignored; 0 measured; 0 filtered out; finished in 30.13s
test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.07s
test result: ok. 281 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 2.03s
test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
```

All 34 workspace failures are in `crates/roomia-cli/tests/mcp.rs` and fail because bubblewrap
cannot create a namespace in this sandbox (`bwrap: Creating new namespace failed: nesting depth or
/proc/sys/user/max_*_namespaces exceeded (ENOSPC)`). Some also time out waiting for fixture markers
because the sandboxed call never starts. The failing tests are:

```text
a_job_that_fails_by_token_cap_timeout_or_a_429_names_the_files_it_wrote
a_rough_estimate_near_the_cap_warns_before_work_starts
auto_does_not_retry_edits_replies_or_successful_processes
continues_jobs_and_reports_per_call_costs
default_mode_and_read_only_calls_stay_in_the_room_checkout
delegates_and_refuses_exhausted_quota
detached_calls_stream_finish_timeout_and_cancel
elicitation_handles_trust_promotion_and_exact_backlog_approval
failing_reader_does_not_get_a_writers_changes_or_audit_findings
isolated_chairs_run_together_and_merge_distinct_files
isolated_merge_conflict_keeps_the_losing_branch_and_both_versions
isolated_merge_leaves_the_dirty_main_index_and_working_files_intact
isolated_merge_refuses_to_overwrite_a_main_file_git_ignores
isolated_merge_saves_commits_and_preserves_staged_and_ignored_work
job_result_compares_cost_with_the_agents_history_and_lessons_reach_every_room
job_status_and_quota_answer_while_a_sync_call_is_running
local_intern_waits_for_the_lock_and_reports_its_deliverable
measured_quota_refuses_predicted_ask_and_cap_crossings
named_and_auto_calls_observe_account_caps_even_in_an_untrusted_room
native_workspace_role_cannot_write_roomia_config
opencode_free_limit_falls_back_and_learns_from_stats
read_only_jobs_run_while_a_writer_holds_the_workspace
room_chairs_queue_in_order_and_reuse_the_lowest_free_seat
room_limits_set_and_expire_without_changing_general_limits
route_and_call_agent_accept_a_kind_listed_in_routes
routes_and_retries_junior_calls_with_scripted_agents
senior_token_warning_shows_only_on_failure_and_the_hard_cap_is_configurable
trusted_intern_with_workspace_access_waits_and_is_audited
untrusted_rooms_ignore_widening_and_keep_manual_locks
unverified_models_are_warned_on_the_job_start_and_saved_result
uses_claude_compaction_when_supported_and_records_fallback
waiting_jobs_show_the_workspace_holder_and_start_timing_on_acquisition
workspace_locks_span_rooms_and_track_shared_changes
workspace_waiter_lists_live_shared_holders_after_a_runner_crashes
```

`cargo clippy --workspace --all-targets` finished with no warnings or errors.

## Deviations and notes

- Sandbox wiring is deliberately absent per the brief. `RunOpts::sandboxed` exists for the later
  job and is not read by `run`.
- `TestOutcome` is a struct with a `TestState` enum instead of an enum with five variants. This
  keeps the counts, excerpt, reason, and per-command results together and makes the outcome easy
  for the merge queue to record.
- `detect` returns one command per folder, using the marker precedence above. This matches the
  `BTreeMap<folder, command>` shape used by `plan`.
- The cargo failure excerpt captures from the first `failures:` line to the end, even when that
  line is outside the normal tail window, so a long failing run still reports the failure block.
- The cargo counts parser is copied from `jobs::test_counts` with a comment saying it should be
  deduplicated when that parser becomes `pub(crate)`.
