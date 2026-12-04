# Configurable status-line job pieces and model

## What changed

Every piece of the Claude Code job line is now configurable under `[statusline]`, room settings
winning over the user config:

- `role = true` (default): role in parentheses after the time.
- `chair = true` (default): chair/status marker such as `#1`, `#1F`, `Q`.
- `time = true` (default): elapsed time (and the waiting text that occupies the same slot).
- `account = true` (default): account suffix in the agent icon (`claude3` -> `cl3`); false uses
  the plain agent icon.
- `model = "auto" | "always" | "never"` (default `"auto"`): model after the time and before the
  role, painted grey 243 and shortened to its last path segment.
- `[statusline.default_models]` maps an agent name to its default model string.

`auto` hides a missing model and a model equal (after shortening, ignoring ASCII case) to the
table entry for the job's agent. With no table entry, any explicit model is shown. `always` shows
any present model; `never` hides all. An invalid `model` value makes the settings parse fail with
`model must be auto, always, or never`; `Config::load` ignores that error like other malformed
config, leaving the previous/default mode.

Defaults keep the existing line unchanged when no job has a non-default model.

## Changed files

- `crates/roomia-core/src/statusline.rs`: new `ModelMode`, Config fields and parsing,
  `shown_model`, shortening, tests.
- `crates/roomia-cli/src/providers/claude_code/statusline.rs`: icon without account suffix when
  disabled, toggled line pieces, model rendering, tests.
- `crates/roomia-core/src/jobs.rs`: added `model: Option<String>` to `JobSummary` (serde default),
  copied from the job record.
- `crates/NOTES.md`: one status-line settings sentence.

Not touched: `merge_queue.rs`, `lib.rs`.

## Commands and results

`cargo test -p roomia-core statusline`

```
test result: ok. 19 passed; 0 failed; 0 ignored; 0 measured; 273 filtered out; finished in 0.00s
```

`cargo test -p roomia-cli statusline`

```
test result: ok. 7 passed; 0 failed; 0 ignored; 0 measured; 37 filtered out; finished in 0.00s
test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 4 filtered out; finished in 0.00s
test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 70 filtered out; finished in 0.00s
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 4 filtered out; finished in 0.01s
```

`cargo fmt --all --check`: passed with no output.

`cargo clippy --all-targets -- -D warnings`: passed.

`cargo test --workspace --no-fail-fast` (the plain workspace run stopped at the MCP failures;
this run gives every result line):

```
test result: ok. 44 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.11s
test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.04s
test result: FAILED. 36 passed; 34 failed; 0 ignored; 0 measured; 0 filtered out; finished in 30.12s
test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.07s
test result: FAILED. 290 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out; finished in 2.03s
test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
```

### Workspace failures

All 34 failures in `roomia-cli tests/mcp.rs` are sandbox-only: bubblewrap cannot create a
namespace here (`bwrap: Creating new namespace failed: nesting depth or
/proc/sys/user/max_*_namespaces exceeded (ENOSPC)`, reported as `provider role sandbox
unavailable`); some also report the scripted `opencode` binary missing after that refusal.

```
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

The one `roomia-core` lib failure is pre-existing and unrelated:

```
jobs::tests::replacing_chair_six_removes_its_marker_and_preserves_job_history
```

It was reproduced on a clean `git archive HEAD` copy outside this change (same assertion,
`jobs.overview_with_unread()?.1.is_empty()`).

## Deviations

- `Config` is now `Clone` rather than `Copy`, because `default_models` is a map.
- `[statusline.default_models]` from the room is merged over the user table per agent (room
  entries win) rather than replacing the whole table.
- `time = false` removes the whole time slot, including the `waiting for ...` text that shares it.
