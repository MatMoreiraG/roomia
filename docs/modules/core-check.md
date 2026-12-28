# roomia-core/src/check.rs — Maintainer Documentation

## Purpose

This module reads test results and decides what follows a failure (issues 88 and 350). The merge queue runs the room's configured tests on the commit that would land; `roomia check` runs them by hand. A failing command runs once more (flaky guard #39); two failures in a row resume the agent with a failure digest, within `[check]` limits.

## How Parts Fit Together

- `CheckRun` is one execution of the check: `Passed` (with `on_retry`, command count, skipped notes), `Failed` (with digest), `TimedOut` (with digest), `Skipped` (reason), `Killed` (SIGKILL twice → memory pressure, not code failure).
- `run`/`run_outcome` execute the check: build commands via `test_runner::plan_with_closure` (folder commands the root command covers are kept in `TestOutcome::covered` and printed by `roomia check`), verify workspace trust, optionally wrap in test sandbox, run with `test_runner::run_with_progress` (retry_failed=true).
- `from_outcome` converts `TestOutcome` → `CheckRun`: passed/skipped map directly; failed checks `killed()` → `Killed`; failed → `Failed{digest}`; timed out → `TimedOut{timeout_digest}`.
- `digest` extracts ≤10 failures, ≤3 lines each, ≤1500 chars total from command output. Understands Cargo, rustc, pytest, go test, jest, vitest, mocha, maven, gradle, ctest, dotnet test formats.
- `Rounds::after` counts one test run and returns `Next`: `Resume(prompt)` (from `fix_prompt` or `timeout_prompt`) or `Ended(GateOutcome)`, within `max_resumes`, `stop_without_progress` and `budget` from `fix_allowance`. `Rounds` is saved on the job record as `fix_rounds`; the loop itself is `merge_queue::process_and_fix`.
- `Limits` — `max_resumes`, `stop_without_progress`, `budget` (tokens for all fix rounds; `fix_allowance(first_run) = max(300_000, first_run/2)`).
- `GateOutcome` — serializable result stored on job: `state` (`GateState::Passed|Skipped|Blocked`), `reason`, `digest`, `runs`, `resumes`, `passed_on_retry`, `skipped` commands, `tokens`, `fix_tokens`, `budget`, `timed_out`.

## Main Flow (`Rounds::after`)

1. Count the run.
2. `Skipped` → end with `GateState::Skipped`.
3. `Passed` → set reason (first pass / retry / after N fix rounds), end with `GateState::Passed`.
4. `Killed` → end with `GateState::Blocked`.
5. `Failed`/`TimedOut` → check stop conditions on the digest: cannot_resume? Same digest as previous & `stop_without_progress`? `resumes >= max_resumes`? `fix_tokens >= budget`? Any of them → end with `GateState::Blocked`.
6. Otherwise increment `resumes`, keep the digest and return the prompt. The caller adds the round's tokens to `fix_tokens`.

## Public Types & Functions Maintainers Need

- `CheckRun` — `Passed { on_retry, commands, skipped }`, `Failed { digest }`, `TimedOut { digest }`, `Skipped(String)`, `Killed(String)`.
- `run(room, policy, checkout, changed, error_lines, cancelled)` → `(CheckRun, Vec<CoveredCmd>)`.
- `run_outcome(room, policy, checkout, changed, cancelled)` → `TestOutcome` (pub(crate)).
- `run_in(room, dir, base)` → `Result<(CheckRun, Vec<CoveredCmd>)>` (CLI `roomia check` entry).
- `from_outcome(outcome, error_lines, timeout)` → `CheckRun`.
- `timeout_digest(outcome, timeout)` → `String` (one line per timed-out command).
- `skip_notes(outcome)` → `Vec<String>` (commands with "skipping"/"skipped" lines, ≤5).
- `digest(outcome, error_lines)` → `String` (failure digest, ≤10 failures, ≤3 lines each, ≤1500 chars).
- `MAX_FAILURES` (10), `DIGEST_CHARS` (1500). Internal: `PARSE_LINES` (400), `LINE_CHARS` (200), `RESUMABLE` (7 adapters).
- `cannot_resume(adapter, session, session_continue)` → `Option<String>` (why agent can't be resumed).
- `FIX_ALLOWANCE_FLOOR` (300_000), `FIX_ALLOWANCE_DIVISOR` (2).
- `fix_allowance(first_run)` → `u64` (max(FLOOR, first_run/DIVISOR)).
- `fix_prompt(digest, round, max)` → `String`.
- `timeout_prompt(digest, round, max)` → `String`.
- `Limits` — `max_resumes`, `stop_without_progress`, `budget`.
- `GateState` — `Passed`, `Skipped`, `Blocked`.
- `GateOutcome` — fields above; `to_value()` → `Value`, `blocked_text()` → `String`.
- `Rounds` — `runs`, `resumes`, `tokens`, `fix_tokens`, `digest`; `after(limits, cannot_resume, run)` → `Next`.
- `Next` — `Resume(String)`, `Ended(GateOutcome)`.

## What It Refuses & Why

- Untrusted workspace → `Skipped` with trust notice (the check does not run).
- Test sandbox unavailable & `policy.merge.sandbox_tests` → `Skipped`.
- No test commands configured → `Unverified` → `Skipped`.
- `Killed` (SIGKILL twice) → blocks without resume (memory pressure, not code failure).
- `cannot_resume` (adapter not in `RESUMABLE`, no session id, role forbids continuation) → blocks immediately on failure/timeout.
- `stop_without_progress` + identical digest twice → blocks (agent not fixing).
- `max_resumes` exceeded → blocks with last digest.
- Fix token `budget` exceeded → blocks (prevents runaway fix rounds).

## Example Caller

```rust
use roomia_core::check::{CheckRun, Limits, Next, Rounds, fix_allowance};

let limits = Limits {
    max_resumes: 3,
    stop_without_progress: true,
    budget: Some(fix_allowance(500_000)), // first run used 500k tokens
};
let mut rounds = Rounds { tokens: 500_000, ..Rounds::default() };
let run = CheckRun::Failed { digest: "- test_auth\n  assertion failed".into() };
match rounds.after(&limits, None, run) {
    Next::Resume(prompt) => { /* resume the agent, add its tokens to rounds.fix_tokens */ }
    Next::Ended(outcome) => { /* passed, skipped or blocked */ }
}
```