# Issue 72, J4: merge queue

## Changed files

- `crates/roomia-core/src/merge_queue.rs` (new, about 1,640 lines, about 600 of them tests)
- `crates/roomia-core/src/lib.rs`: the one line `pub mod merge_queue;`

`workspace.rs` is untouched: clippy passes with its `#[allow(dead_code)]` lines still there.

## What it does

- `pub struct PendingMerge { worktree, head }` (fields `pub(crate)`), with `PendingMerge::new(worktree, head)` and `PendingMerge::load(room, id)` (`Worktree::load` and then `seal` again, for recovery and later `roomia merge retry`).
- `pub fn process(room: &Room, jobs: &Jobs, id: &str, pending: PendingMerge) -> MergeOutcome`. It never returns an error. Every problem becomes an outcome. It also calls `jobs.record_merge(id, outcome.to_value())` itself.
- `MergeOutcome` (serde): `state`, `reason`, `head`, `tested`, `from`/`to`, `conflicts`, `tests: [TestSummary]`, `counts`, `passed_on_retry`, `sandboxed` (always `false`), `retests`, `excerpt`, `excerpt_truncated`, `log` (`jobs/<id>.merge.log`), `recovery` (on every outcome that did not land), `warning` (cleanup), `recovered`. `MergeState::landed()` is true for `accepted` and `accepted_unverified`.
- Queue directory: `state::directory("workspaces")/<path_digest(workspace)>.queue/`. This uses the same directory and digest as `Workspace::lock`. Entries are `<seq:020>-<roomdigest>-<id>.json` with `{room, id, pid, birth, state: queued|testing|landing, candidate, tested_parent, head, recovered}`. Each state is written atomically (`atomic_write`) before its step.
- The flow per entry: take the turn, recover dead heads, `candidate` against HEAD, then branch on the result:
  - Conflict: with `ask_leader`, return a `conflict` outcome with the paths only (no markers). `same_agent` and `resolver` return `not_implemented`.
  - Otherwise: write `testing`, plan from `changed_paths(head)` (`base..head`), `integration_checkout().checkout(sha)`, then `test_runner::run` (timeout and retry from `[merge]`, env from `[tests]`, `sandboxed: false`, with a `TODO(J4b)` at the sandbox spot). Then write `landing` and call `land`:
    - `HeadMoved`: rebuild and retest, up to `max_retests` times, then park.
    - `MainDirty`, `Untracked`, `BranchSwitched` or `Busy`: park.
    - Success: run `cleanup`, which may add a warning.
- No planned command gives `accepted_unverified`. The excerpt holds the failing commands' output, capped at `excerpt_lines` lines and then at 2000 characters (the end is kept).

## Deviations from the design

1. **Two lock files instead of one.** `queue.lock` is held only to bump `seq` and to add or remove entries. `turn.lock` is held by the one process working on the head entry. Waiters poll `try_lock` every 50 ms and check for cancellation. This follows the `workspace::acquire` pattern but does not call it, because a non-cancellable context would block in it forever.
2. **Two extra entry fields.** `head` is the sealed job head. `recovered` counts how often a dead holder's entry was taken over.
3. **Two extra outcome states.**
   - `not_implemented` is returned for `same_agent` and `resolver`.
   - `blocked` covers Git errors, a rewritten room branch, a worktree that cannot be reattached, a holder that died twice, and invalid `room.toml`.
4. **Parked entries leave the queue.** The job ends `parked`, its worktree is kept, and the outcome carries the recovery text. Later queue runs do not retry parked entries automatically. Re-queueing is J7's `merge retry`, using `PendingMerge::load` and `process`.
5. **"Re-queued once" is implemented as adoption.** The next queue process finds a dead head in `queued` or `testing` (or `landing` that is not on the branch), rewrites the entry as its own, and runs it once itself. It then records the outcome on that job through `record_merge`. A second death, or a worktree that cannot be loaded, gives `blocked` with the recovery text. For a dead head in `landing` whose job head is already on the branch, it records `accepted` and runs `cleanup`.
6. **Only configured commands run.** The commands come from `[tests]` only; `detect` is not used at merge time. An empty `[tests]` gives `accepted_unverified`, matching (f).
7. **Untrusted workspace (design (g) item 1).** The test commands are not run and the outcome is `accepted_unverified`, with the trust notice in `reason`.
8. **The "full" log is not complete.** `test_runner` keeps only a tail, so `jobs/<id>.merge.log` holds every step plus the last 5000 lines of each command.
9. **`sandbox_tests` is ignored until J4b.**
10. **Cancellation.**
    - Two signals count: the job record says `status: failed, error: cancelled` (what `Jobs::cancel` writes for a merging job), and, for the process's own job only, the runner's stop signal.
    - The check runs during the wait, between steps and after the tests.
    - Only the stop signal kills a running test, because `test_runner::run` takes no cancel check. `Jobs::cancel` on a `Merging` job does not signal the runner (it is not seated), so that cancel takes effect only once the test command ends.
11. **Tests not written.** "Cancel during the test" and "cancel after landing" need the call path and are left for J6.
12. **"Killed after landing" is simulated.** The test lands the job itself and then plants a dead `landing` entry; no process is killed at that exact moment.

## What J6 must call

```rust
// after the report and audit, with run_call returned (agent lock released):
let head = worktree.seal(id)?;            // failure: today's failed path, keep the worktree
jobs.enter_merge(id)?;                    // status merging, chair freed
let outcome = merge_queue::process(&room, &jobs, id, PendingMerge::new(worktree, head));
turn.merge = Some(outcome.to_value());    // process() already called record_merge
// finish: Ok(..) when outcome.state.landed(), else Err(reason) so the job ends blocked
```

- Pass the job's own `room`, not `room.in_worktree(..)`. `process` resolves the project and the queue from `room.workspace()`.
- `Jobs::finish` (J5) only turns `merge.state == "blocked"` into `Blocked`. Its other path to `Blocked` is a failed run. So J6 must pass an `Err` for `conflict`, `tests_failed`, `parked`, `not_implemented` and `blocked`. Alternatively, J5 could test `!state.landed()`.
- `process` can block for the whole queue wait plus the test time. The MCP sync budget (design (e)) still applies.

## Gaps for J5, J6 and J7

- **A dead runner's `Merging` job is never finished.** Recovery can only call `record_merge`; `finish` is private, and `refresh` ignores `Merging`. J5 needs a public way to end a merging job, for example `finish_merge(id, ok)`.
- **`Jobs::cancel` does not interrupt a merging runner.** See deviation 10.
- **Orphaned test commands keep running.** If the holder is killed during the tests, its test command, in its own process group, keeps running in the integration checkout until it ends. Recovery resets the checkout underneath it.

## Results

`cargo test -p roomia-core merge_queue`:
`test result: ok. 10 passed; 0 failed; 0 ignored; 0 measured; 287 filtered out`
(also passed on two earlier runs while developing).

`cargo fmt --all --check`: clean (after `cargo fmt --all`, which changed only `merge_queue.rs`).

`cargo clippy --all-targets -- -D warnings`: clean.

`cargo test --workspace --no-fail-fast`:
- roomia-cli unit: `test result: ok. 43 passed; 0 failed; 0 ignored`
- roomia-cli `tests/lead.rs`: `test result: ok. 4 passed; 0 failed; 0 ignored`
- roomia-cli `tests/mcp.rs`: `test result: FAILED. 69 passed; 1 failed; 0 ignored`. The failure is `sandbox_fixtures_avoid_the_directories_the_sandbox_masks`: `Read-only file system` at `/tmp/...`. The test calls `tempdir_in("/tmp")`, and `/tmp` is read-only in this chair's sandbox. It fails the same way when run alone.
- roomia-cli `tests/statusline.rs`: `test result: ok. 5 passed; 0 failed; 0 ignored`
- roomia-core unit: `test result: FAILED. 294 passed; 2 failed; 1 ignored`. The two failures:
  - `tests::sandbox_fixtures_skip_masked_candidates`: same read-only `/tmp` cause.
  - `jobs::tests::replacing_chair_six_removes_its_marker_and_preserves_job_history` (`jobs.rs:2939`, `overview_with_unread()?.1.is_empty()`). Run alone once more, it **failed again**. That test is in `jobs.rs`, which this job did not touch.
- doc tests: `test result: ok. 0 passed; 0 failed; 0 ignored`

The CLI test run left a fixture directory, `crates/roomia-cli/.tmp1EQrZn/`, and I removed it.
