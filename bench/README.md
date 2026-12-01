# Standard task benchmark

Run from the repo root with Python 3.11 or newer. No external Python dependencies.

```sh
python3 bench/run.py --dry-run
python3 bench/run.py --agent codex --task all
python3 bench/run.py --agent claude --model MODEL --task 05 --out bench/results
python3 bench/report.py bench/results/results.jsonl
```

Dry-run expects each untouched task to fail and its reference overlay to pass. Live runs use the selected CLI's existing login and default model unless `--model` is set. Each task gets a fresh temp copy and 900 s. The runner appends to `results.jsonl`.

Quota snapshots come from `target/release/roomia` over MCP. Missing counts and snapshots are null. Claude events fill the temporary room cache, so the first before reading can be missing. Scores and task counts include partial runs. Quota averages need comparable before and after windows for every task. The report carries through ranges. Resets, missing readings or a zero weekly lower bound can leave capacity unavailable. The architecture grader caps a page at 450 words.

## Add a task

1. Write `tasks/NN-name/prompt.md`.
2. Put the Python standard-library project and `unittest` suite in `repo/`.
3. Put `check.py` and any private tests beside `repo/`. The checker takes the copied work directory as its only argument and prints one JSON object with Boolean `pass`, numeric `score` from 0 to 1 and string `notes`.
4. Put added or changed reference files in `solution/`, with paths relative to `repo/`.
5. Run `python3 bench/run.py --dry-run --task NN`, then run the full dry-run.

## Suite v2

| Task | Pass condition |
|---|---|
| 07 Unfamiliar feature | Layer TOML with platform-specific path precedence, drop-ins and side-effect-free lookup in a ~3,800-line library. |
| 08 Concurrency | Coalesce keyed futures through producer, callback and shutdown races with at least 3× sleep-bound speedup. |
| 09 Performance | Sum weighted 2D rectangle coverage exactly at edges, at least 20× faster on the same input. Dense overlap defeats simple candidate filtering. |
| 10 Migration | Read framed legacy records, validate checksummed archives and publish mixed batches atomically across failures and restarts. |
| 11 Design review | Find six of eight repair-dispatch flaws before excess-bullet deductions. Queue capacity and admission control are separate findings. |

Task 07 vendors platformdirs 4.14.3 runtime modules, tests its Unix backend and keeps the MIT license at `tasks/07-unfamiliar-feature/repo/LICENSE`. Task 10 uses POSIX rename. Tasks 07-10 grade behavior. Task 11 matches synonyms and can miss unusual wording. Dry-run checks the graders.
