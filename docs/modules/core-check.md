# roomia-core/src/check.rs — Maintainer Documentation

## Purpose

This module implements the check gate (issue 88): after an agent finishes a writing job, roomia runs the room's configured tests in the job's checkout. The job only completes once the check passes. A failing command runs once more (flaky guard #39); two failures in a row resume the agent with a failure digest, within `[check]` limits.

## How Parts Fit Together

- `CheckRun` is one execution of the check: `Passed` (with `on_retry`, command count, skipped notes), `Failed` (with digest), `TimedOut` (with digest), `Skipped` (reason), `Killed` (SIGKILL twice → memory pressure, not code failure).
- `run`/`run_outcome`/`run_outcome_with_progress` execute the check: build commands via `test_runner::plan_for_checkout`, verify workspace trust, optionally wrap in test sandbox, run with `test_runner::run_with_progress` (retry_failed=true).
- `from_outcome` converts `TestOutcome` → `CheckRun`: passed/skipped map directly; failed checks `killed()` → `Killed`; failed → `Failed{digest}`; timed out → `TimedOut{timeout_digest}`.
- `digest` extracts ≤10 failures, ≤3 lines each, ≤1500 chars total from command output. Understands Cargo, rustc, pytest, go test, jest, vitest, mocha, maven, gradle, ctest, dotnet test formats.
- `gate` loops: run check → if passed return; if failed/timed out and can resume → build prompt (`fix_prompt` or `timeout_prompt`), call `fix` closure (resumes agent), accumulate `fix_tokens`, check limits (`max_resumes`, `stop_without_progress`, `budget` from `fix_allowance`). Returns `GateOutcome`.
- `Limits` — `max_resumes`, `stop_without_progress`, `budget` (tokens for all fix rounds; `fix_allowance(first_run) = max(300_000, first_run/2)`).
- `GateOutcome` — serializable result stored on job: `state` (`GateState::Passed|Skipped|Blocked`), `reason`, `digest`, `runs`, `resumes`, `passed_on_retry`, `skipped` commands, `tokens`, `fix_tokens`, `budget`, `timed_out`, `passed` (cached `PassedCheck` for merge queue reuse).

## Main Flow (gate)

1. Initialize `GateOutcome` with job's prior `tokens`.
2. Loop:
   a. Run `check()` → `CheckRun`.
   b. `Skipped` → return `GateState::Skipped`.
   c. `Passed` → set reason (first pass / retry / after N fix rounds), return `GateState::Passed`.
   d. `Killed` → block, return `GateState::Blocked`.
   e. `Failed`/`TimedOut` → get digest.
   f. Check stop conditions: cannot_resume? → block. Same digest as previous & `stop_without_progress`? → block. `resumes >= max_resumes`? → block. `fix_tokens >= budget`? → block.
   g. Increment `resumes`, build prompt, call `fix(prompt)` → tokens used, add to `tokens` and `fix_tokens`, loop.

## Public Types & Functions Maintainers Need

- `CheckRun` — `Passed { on_retry, commands, skipped }`, `Failed { digest }`, `TimedOut { digest }`, `Skipped(String)`, `Killed(String)`.
- `run(room, policy, checkout, changed, error_lines, cancelled)` → `CheckRun`.
- `run_outcome(room, policy, checkout, changed, cancelled)` → `TestOutcome` (pub(crate)).
- `run_outcome_with_progress(..., starting)` → `TestOutcome` (pub(crate)).
- `nothing_changed(changed)` → `Option<TestOutcome>` (pub(crate), returns pass when no tracked files changed).
- `run_in(room, dir, base)` → `Result<CheckRun>` (CLI `roomia check` entry).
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
- `gate(limits, cannot_resume, tokens, check, fix)` → `Result<GateOutcome>`.
- `PassedCheck` (pub(crate)) — `run: TestOutcome`, `sandboxed: bool` (for merge queue reuse).

## What It Refuses & Why

- Untrusted workspace → `Skipped` with trust notice (gate does not run).
- Test sandbox unavailable & `policy.merge.sandbox_tests` → `Skipped`.
- No test commands configured → `Unverified` → `Skipped`.
- `Killed` (SIGKILL twice) → blocks without resume (memory pressure, not code failure).
- `cannot_resume` (adapter not in `RESUMABLE`, no session id, role forbids continuation) → blocks immediately on failure/timeout.
- `stop_without_progress` + identical digest twice → blocks (agent not fixing).
- `max_resumes` exceeded → blocks with last digest.
- Fix token `budget` exceeded → blocks (prevents runaway fix rounds).

## Example Caller

```rust
use roomia_core::check::{gate, Limits, CheckRun, GateState, fix_allowance};
use roomia_core::test_runner::{TestOutcome, TestState};
use std::time::Duration;

let limits = Limits {
    max_resumes: 3,
    stop_without_progress: true,
    budget: Some(fix_allowance(500_000)), // first run used 500k tokens
};
let mut check_count = 0;
let outcome = gate(
    &limits,
    None, // cannot_resume: all agents resumable
    500_000, // job tokens before gate
    || {
        check_count += 1;
        if check_count == 1 {
            CheckRun::Failed { digest: "- test_auth\n  assertion failed".into() }
        } else {
            CheckRun::Passed { on_retry: false, commands: 2, skipped: vec![] }
        }
    },
    |prompt| {
        eprintln!("Agent prompt: {}", prompt);
        Ok(150_000) // fix round tokens
    },
)?;
assert_eq!(outcome.state, GateState::Passed);
assert_eq!(outcome.resumes, 1);
```