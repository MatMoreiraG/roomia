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
