# Standard task benchmark

Use Python 3.11 or newer from the repository root. The suite has no external
Python dependencies.

```sh
python3 bench/run.py --dry-run
python3 bench/run.py --agent codex --task all
python3 bench/run.py --agent claude --model MODEL --task 05 --out bench/results
python3 bench/report.py bench/results/results.jsonl
```

Dry-run checks each untouched task and its reference overlay. The baseline must
fail and the overlay must pass. A live run requires the selected agent CLI and
its existing login. Each agent works from a fresh temporary copy of the task
repo and gets 900 seconds. Omit `--model` to use the CLI default, including
OpenCode's configured default. Results are appended to `results.jsonl`.

Quota snapshots come from `target/release/roomia` via MCP. Missing snapshots
and token counts are recorded as null. Claude's rate-limit events populate the
temporary room cache as the suite proceeds. The first Claude run may therefore
have no before reading. The report averages whole-suite quota estimates from
runs with comparable before and after windows for every task. It shows ranges
when roomia supplies ranges. A reset, missing reading, or zero weekly lower
bound can leave the capacity unavailable. Task counts and average scores also
include partial runs. The architecture grader uses 450 words as the one-page
limit.

## Add a task

1. Create `tasks/NN-name/prompt.md` with the complete agent-facing prompt.
2. Put the Python standard-library project and its `unittest` suite in `repo/`.
3. Add `check.py` beside `repo/` and keep private tests there too. It receives
   the copied work directory as its only argument and prints a single JSON
   object with Boolean `pass`, numeric `score` from 0 to 1, and string `notes`.
4. Put the reference's added or changed files in `solution/` using paths
   relative to `repo/`. The runner overlays these files during dry-run.
5. Run `python3 bench/run.py --dry-run --task NN`, then validate the full suite.

## Suite v2

These five tasks target skills the six v1 tasks did not distinguish. Difficulty
estimates are hypotheses until models are measured on fresh copies.

| Task | What a pass requires | Expected difficulty |
|---|---|---|
| 07 Unfamiliar feature | Integrate layered TOML with platform-specific path precedence, drop-ins and side-effect-free lookup. | High: multiple APIs in a roughly 3,800-line library. |
| 08 Concurrency | Coalesce keyed futures through producer and shutdown races while retaining at least 3× sleep-bound speedup. | High: synchronization must hold across callbacks and close. |
| 09 Performance | Sum weighted 2D rectangle coverage with exact edge handling and beat a same-input baseline by 20×. | High: dense overlap defeats simple candidate filtering. |
| 10 Migration | Read framed legacy records, validate checksummed archives, and migrate mixed batches with atomic publication. | High: compatibility, partial failure and restart behavior interact. |
| 11 Design review | Diagnose eight flaws in a repair-dispatch proposal. Six findings pass before excess-bullet deductions. | High: queue capacity and admission control fail independently. |

Task 07 vendors the runtime modules of platformdirs 4.14.3 under the MIT license
retained in `tasks/07-unfamiliar-feature/repo/LICENSE`. Its tests exercise the Unix
backend. Task 10 exercises POSIX rename semantics. Tasks 07–10 use behavioral
graders. Task 11 uses a deterministic synonym rubric, which can miss unusual
phrasing. Dry-run validates grading mechanics, not model discrimination.
