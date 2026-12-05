# Agent benchmark

Six small Rust tasks that coding agents are scored on, and a harness that runs them. Past results are in `RESULTS.md`.

The earlier suite was too easy: every agent passed every task, so it could not tell a free model from a paid plan. These tasks have hidden checks that cover edge cases the prompt states but a quick fix misses: exact arithmetic, overflow, deep input, race windows, lock ordering and real speedups.

## Running

The harness is its own Cargo workspace, kept out of the root one. It needs only the standard Rust toolchain, `sh` and `kill`. Tasks have no dependencies and build offline.

```sh
cd bench/harness
export CARGO_TARGET_DIR=/var/tmp/roomia-bench-target

cargo run -- run --dry-run                          # check the tasks, no agent
cargo run -- run --agent codex --task all
cargo run -- run --agent claude --model MODEL --task 3 --task 5
cargo run -- run --label mine --task 1 -- my-agent --flag   # any command
cargo run -- report                                 # bench/results/results.jsonl
```

`--agent` knows `claude`, `codex`, `opencode` and `agy`. They start headless with the CLI's existing login, and with its default model unless `--model` is given. A custom command after `--` gets the prompt as its last argument.

Each run works like this:

1. The task's `repo/` is copied to a fresh directory under `/var/tmp/roomia-bench` (or `$BENCH_WORK_DIR`). The agent runs there with stdin closed, `PWD` pinned to the copy, and `CLAUDECODE`, `CLAUDE_CODE_*` and `ROOMIA_*` removed from its environment. It never sees `hidden/` or `solution/`.
2. On timeout (the task's `timeout`, or `--timeout`) its whole process group is killed. The group is also killed when it exits, so background children do not linger.
3. The task directory is hashed before and after. If the agent changed it, the run is marked `tampered` and scores zero.
4. The work copy is copied again, without `target/` and `.git/`. The files listed in `restore` are put back from `repo/` and `hidden/` is laid over it. The check commands run there.
5. One JSON line is appended to `results.jsonl` in `--out` (default `bench/results/`, which git ignores). The agent's output and the check output are saved under `logs/`.

A run passes when every check command exits 0. The score runs from 0 to 1. It comes from the last `BENCH_SCORE=` line a check prints, or else from the share of tests that passed. Token counts come from the JSON the CLIs print (Claude `result`, Codex `turn.completed`, OpenCode `step_finish`, agy `usage`). Missing counts stay empty. The harness does not read quota. Take `roomia quota` before and after a suite to measure that.

`report` prints one table per agent and model (runs, passes, mean score, agent time, tokens, agent errors, tampering) and one task-by-agent table.

Timing checks (tasks 05 and 06) assume a machine that is not heavily loaded. Their margins are wide, but don't run two suites at once.

## Tasks

| Task | Kind | What the hidden check wants |
|---|---|---|
| 01-small-fix | small fix | A token bucket with four reported bugs. Refill must be exact however often it is polled, with fractions carried over. It must not overflow at any `u64` input, a clock stepping back counts as no time, and `wait_ms` returns the smallest wait that works, even after the clock stepped back. |
| 02-feature | feature | Add `or`, `not` and parentheses to a log query parser. Precedence must be right, keywords are still values after an operator, and errors point at exact byte offsets. Nesting is capped at 32, and chains of 100,000 `not`s or terms must parse, match and drop without overflowing the stack. |
| 03-refactor | refactor | Split a one-file renderer into modules behind a given `Sink` trait. Output must stay byte for byte the same on odd inputs, a caller's own sink must work, sinks must be reusable and no file may pass 120 lines. Number formatting may live in one place only. |
| 04-review | review | Write `REVIEW.md` for a change with six planted defects. A finding counts when it names the right line range. At least five are needed, and more than 12 findings scores zero. |
| 05-concurrency | concurrency | A ledger with a check-then-act overdraft and torn totals. The fix must not deadlock with opposite transfers or use one global lock (unrelated transfers are timed in parallel), and it must keep the debit hook contract. |
| 06-performance | performance | A quadratic pair count. The check wants the exact count on random and extreme inputs, at least 20× over the quadratic version on 30,000 readings, and a million readings in under 3 s. |

The checks were tried against likely half-fixes. The concurrency check fails a fix that leaves `total()` unlocked, one that locks accounts in argument order (deadlock), and one global lock. The performance check calls through opaque function pointers, so the optimizer cannot move the work out of the timed region.

## Adding a task

```text
tasks/NN-name/
  task.toml    title, kind, timeout (agent seconds), [check] restore, timeout, commands
  prompt.md    what the agent is told
  repo/        the starting project; its Cargo.toml has an empty [workspace]
  hidden/      laid over the work copy before checking (usually tests/hidden.rs)
  solution/    reference files laid over repo/
```

Check commands should pass `--offline` and name their test targets (`--test hidden`), so tests the agent adds do not count. List the manifest and any given tests in `restore`. Then run `cargo run -- run --dry-run --task NN`. It fails unless the starting repo fails its check, the solution passes with a score of 1, and no hidden file is also in `repo/`.

## Testing the harness

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test                      # fake agents on a shell-checked fixture task
cargo test -- --ignored         # a fake agent copies each real solution through the full runner
```

No test starts a real agent.
