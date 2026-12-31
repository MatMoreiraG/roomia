# `crates/roomia-core/src/test_runner.rs`

## Purpose

This module is the merge queue's test gate. Before Roomia lands a job it runs the tests that
cover the paths the job changed. It answers three questions: which commands should run for a
set of changed files (`plan`), how to find and suggest those commands for a fresh workspace
(`detect`, `detect_config`), and how to run them safely and report what happened (`run`).

The merge queue (`merge_queue.rs`) is the caller. It asks `plan_with_closure` for the
commands, then `run_with_progress` with an admission gate so gates do not run all at once
when memory is tight.

## How the parts fit together

- Selection: `plan` takes the root `command`, the `always` folders, explicit `folders`
  from `[tests.folders]` in `room.toml`, `detected` commands and the changed paths, and
  returns the `TestCmd` list; a configured folder wins over a detected one.
- `plan_with_closure` is the entry point of the merge queue and the check. When the
  root command is `cargo test --workspace`, a change in a nested Cargo workspace gets a
  command for it, and `crate_closure` follows path dependencies so a change in a base
  crate also covers its dependents, including dependents in another Cargo workspace.
  `plan_with_closure` returns a note naming the added dependents for the gate log.
  A folder `cargo test` that the root `cargo test --workspace` already runs is left out
  (`drop_covered`) and returned as a `CoveredCmd` (folder, command, reason). It ends up in
  `TestOutcome::covered`, the merge record's `skipped`, the merge log and `roomia check` output.
- `cargo_root` gives the folder cargo's relative paths start at for a command's folder; the merge
  queue uses it to read which file a failed batch names (see [core-culprit](core-culprit.md)).
- `detect` / `detect_with` find commands by marker files at the workspace root and up to
  two levels below; `detect_config` renders them and, with `write`, adds them to
  `room.toml` and stores unapproved language-file commands as proposals.
- Execution: `run` runs the commands in order into a `TestOutcome`. The queue's real
  entry point is `run_with_progress`, which adds a `cancelled` check, an `admission`
  wait per command and progress callbacks. `execute` spawns each command through a POSIX
  shell with merged output, keeps the last `tail_lines` lines, collects cargo's
  `failures:` block, learns peak memory for admission costs, and on Unix raises
  `oom_score_adj` to 500 so the kernel kills tests before the leader's session.

## Order of events in the main flow

`run_with_progress`: return `Unverified` when `cmds` is empty; otherwise, for each `TestCmd`
in order, acquire an `admission::Gate` reservation (wait or give up on cancel), call
`starting`, run `run_one`, and stop early on cancel. `run_one` runs `execute` once; if the
command was killed by a signal it sleeps `kill_pause` and runs it once more without marking
a retry; then, on a plain nonzero exit, retries once when `retry_failed` is set. With it, a
plain `cargo test` command runs with `--no-fail-fast`, and the retry runs only the failed tests
(`-- --exact`) when `FailedTests::retryable` reads a name for every failure; a compile error, a
target that stopped, a doctest or more than 50 failures rerun the whole command. The overall
state is the worst of any timeout, then any failure, then `Unverified` if commands were
skipped by a cancel, then `PassedOnRetry`, then `Passed`.

`detect_config`: load the `LanguageSet`, walk the workspace with `walk`/`marker_command`,
build a TOML proposal of detected commands, comment unapproved ones, and — when `write` —
store proposals via `languages::propose` and merge detected commands into `room.toml`
under a directory lock.

## Running through cargo-nextest

`run_one` asks `nextest::steps` how a `cargo test` command runs. A single step with only the flags
`cargo_test_step` knows (and a `--manifest-path` for the folder's own `Cargo.toml`) becomes
`cargo nextest run` with the same selection, followed by `cargo test --doc` with the same flags in
the same target folder, so only doctests are built after it. `TestCmd` and the outcome keep the
configured command, so planning, `drop_covered`, learned costs and the culprit reading do not see
the difference. The command runs as written, and a `roomia: ran this command as written` line at the
end of its excerpt says why, when nextest is missing or older than 0.9.155, on Windows, when a flag
is not known, or when a test target sets `harness = false`.

`nextest_hint_wanted` asks the same version question for `roomia doctor` and the app's Planning
view, which recommend `NEXTEST_INSTALL` when a gate command of the room runs `cargo test`. It asks
in `/`, so no cargo configuration of the project takes part.

- Settings: the profile is `roomia-gate`, which a workspace can fill in `.config/nextest.toml` (test
  groups, for example). Retries, the default filter, ignored tests, fail-fast and the number of
  threads come from the command line and win over that file.
- Threads: `RUST_TEST_THREADS` in the command's environment, else `gate_test_threads`, else the cores
  less two, lowered to one test per 256 MiB of free memory above 3 GiB, and to the gate's share of the
  cores beside other gates.
- Reading: results come from nextest's JUnit report and must agree with its `Summary` line and exit
  code. Anything not recognised fails the command. `failures_block` writes failing tests as cargo
  does, named `BINARY TEST` (`roomia-cli::mcp jobs::waits`). A test program stopped by a signal, and a
  test stopped at a time limit of the workspace's profile, say so and are never pinned on a job.
  SIGKILL counts as the machine running out of memory, as for `cargo test`.
- Retry: `Selection` holds the failing tests by exact binary and name, and failing doctests by name. A
  pass counts only when exactly those ran.
- When both steps find no test, the command also runs as written, and the gate fails if that one
  finds any.
- Each test has its own process group, so after a time limit or a cancel `Capture::stop_leftovers`
  kills what still carries the run's `NEXTEST_RUN_ID`.

## Types and functions that matter most

- `plan`, `plan_with_closure`, `detect_with`, `run_with_progress` — the operations a
  maintainer will actually touch.
- `TestCmd { folder, command }` — one test command, `folder` relative to the checkout.
- `RunOpts`: per-run settings: `timeout`, `retry_failed`, `kill_pause`, `env`,
  `tail_lines`, an optional `admission` gate, and an optional `gate_test_threads` limit.
  `Default`: 600 s, retry on, 5 s kill pause, 40 tail lines, no thread limit.
- `TestState` — `Passed`, `PassedOnRetry`, `Failed`, `TimedOut`, `Unverified`.
- `TestOutcome` — combined result: `state`, summed `TestCounts`, trimmed `excerpt`,
  `reason` for `Unverified`, per-command `TestCommandOutcome`s. `is_passed`, `killed`
  (all failures were SIGKILLs) and `out_of_memory` (`GATE_MEM_FLOOR` under free memory)
  are the predicates the queue acts on.
- Constants `KILL_PAUSE` (5 s) and `GATE_MEM_FLOOR` (2 GiB) are the memory policy knobs.

## What it refuses and why

- Empty command list: `run_with_progress` returns `TestOutcome::unverified("no test command
  configured or detected")` — a job with no tests cannot be called passed.
- Timeouts are never retried, and a command killed by a signal is rerun once after a pause
  but not counted as a retry — the job's change is not to blame for OOM kills.
- Cancel: once `cancelled()` returns true, remaining commands never run and the outcome is
  `Unverified`, not a pass for the commands that did run.
- Unapproved commands: `detect_with` never emits a language-file command that is neither
  trusted nor approved; it becomes a `Proposal` shown as a comment and stored under
  `[languages.proposed]`. A command is run only after approval.
- Environment: `execute` strips credentials via `restrict_env` (keeping `ROOMIA_*` and
  `RUSTUP_*` prefixes) and passes only toolchain variables plus the room's `opts.env`, so
  merge tests do not see the caller's secrets. When `opts.gate_test_threads` is set,
  `execute` also sets `RUST_TEST_THREADS` and `CARGO_BUILD_JOBS` to that number unless the
  command environment already sets them. When it is unset and other gates run under
  `admission`, each command gets its share of the cores instead.
- `detect_config` refuses malformed config: a non-table `tests` or `tests.folders` section
  in `room.toml` is an error, and a non-UTF-8 folder path is refused.

## Example caller

```rust
fn gate_checkout(
    room: &Room,
    policy: &TestPolicy,
    checkout: &Path,
    changed: &[PathBuf],
) -> Result<TestOutcome> {
    let (cmds, note, covered) = plan_with_closure(room, policy, checkout, changed);
    if let Some(note) = note {
        eprintln!("test plan: {note}");
    }
    let opts = RunOpts::default();
    let mut outcome = run(checkout, &cmds, &opts);
    outcome.covered = covered;
    Ok(outcome)
}
```
