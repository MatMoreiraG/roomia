"""Run the standard suite or verify each grader against its reference."""

import argparse
import json
import os
import shutil
import sys
import tempfile
import time
from datetime import datetime, timezone
from pathlib import Path

from runner_support import command, execute, initialize_room, quota, telemetry

BENCH = Path(__file__).resolve().parent


def tree_digest(root):
    """Hash of every file's path, size and mtime under root (detects agents writing outside their copy)."""
    import hashlib
    digest = hashlib.sha256()
    for path in sorted(Path(root).rglob("*")):
        if path.is_file() and "__pycache__" not in path.parts:
            stat = path.stat()
            digest.update(f"{path}:{stat.st_size}:{stat.st_mtime_ns}".encode())
    return digest.hexdigest()


def grade(task, workdir):
    output, error = execute([sys.executable, str(task / "check.py"), str(workdir)],
                            workdir, 60, env={**os.environ, "PYTHONDONTWRITEBYTECODE": "1"})
    if not error:
        try:
            result = json.loads(output)
            if (type(result["pass"]) is bool and type(result["score"]) in (int, float)
                    and 0 <= result["score"] <= 1 and isinstance(result["notes"], str)):
                return result, None
        except (ValueError, KeyError, TypeError):
            pass
    error = error or "invalid grader output"
    return {"pass": False, "score": 0, "notes": error}, error


def verify(task):
    with tempfile.TemporaryDirectory(prefix="bench-check-") as temporary:
        root = Path(temporary)
        baseline = root / "baseline"
        reference = root / "reference"
        shutil.copytree(task / "repo", baseline)
        first, first_error = grade(task, baseline)
        shutil.copytree(task / "repo", reference)
        shutil.copytree(task / "solution", reference, dirs_exist_ok=True)
        second, second_error = grade(task, reference)
        ok = (not first_error and not second_error and not first["pass"] and second["pass"]
              and (not task.name.startswith("06-") or second["score"] >= 0.8)
              and (not task.name.startswith("11-") or second["score"] >= 0.9))
        print(f"{task.name} {'OK' if ok else 'INVALID'} "
              f"(baseline {first['score']:g}, reference {second['score']:g})")
        if not ok:
            print(f"  baseline: {first['notes']}; reference: {second['notes']}")
        return ok


def run(task, args, room, suite):
    with tempfile.TemporaryDirectory(prefix="bench-agent-") as temporary:
        workdir = Path(temporary) / "repo"
        shutil.copytree(task / "repo", workdir)
        prompt = (task / "prompt.md").read_text(encoding="utf-8")
        env = os.environ.copy()
        if args.agent == "claude":
            env = {key: value for key, value in env.items()
                   if key != "CLAUDECODE" and not key.startswith("CLAUDE_CODE_")}
        before = quota(args.agent, room)
        started = datetime.now(timezone.utc).isoformat()
        clock = time.monotonic()
        # Some CLIs (OpenCode) take the project dir from $PWD, not the process cwd: pin both to the copy.
        env["PWD"] = str(workdir)
        fingerprint = tree_digest(task)
        output, error = execute(command(args.agent, args.model, prompt), workdir,
                                900, env=env)
        if tree_digest(task) != fingerprint:
            error = "agent escaped the workdir and modified bench/tasks (run `git checkout -- bench/tasks`)"
            print(f"WARNING {task.name}: {error}", file=sys.stderr)
        seconds = round(time.monotonic() - clock, 3)
        tokens = telemetry(args.agent, output, room)
        after = quota(args.agent, room)
        result, _ = grade(task, workdir)
        return {"time": started, "suite": suite, "agent": args.agent, "model": args.model,
                "task": task.name, "seconds": seconds, "tokens": tokens,
                "quota_before": before, "quota_after": after, "agent_error": error, **result}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--agent", choices=("codex", "claude", "agy", "opencode"))
    parser.add_argument("--model")
    parser.add_argument("--task", default="all")
    parser.add_argument("--out", type=Path, default=BENCH / "results")
    parser.add_argument("--dry-run", action="store_true")
    args = parser.parse_args()
    if not args.dry_run and not args.agent:
        parser.error("--agent is required unless using --dry-run")
    tasks = sorted(path for path in (BENCH / "tasks").iterdir()
                   if path.is_dir() and path.name.partition("-")[0].isdigit()
                   and (args.task == "all" or path.name.partition("-")[0] == args.task))
    if not tasks:
        parser.error(f"no tasks match {args.task!r}")
    if args.dry_run:
        return 0 if all([verify(task) for task in tasks]) else 1

    args.out.mkdir(parents=True, exist_ok=True)
    suite = datetime.now(timezone.utc).isoformat()
    with tempfile.TemporaryDirectory(prefix="bench-room-") as temporary:
        room = Path(temporary)
        initialize_room(room)
        for task in tasks:
            result = run(task, args, room, suite)
            with (args.out / "results.jsonl").open("a", encoding="utf-8") as stream:
                stream.write(json.dumps(result) + "\n")
            print(f"{task.name}: {result['score']:g}"
                  + (f" ({result['agent_error']})" if result["agent_error"] else ""))
    return 0


if __name__ == "__main__":
    sys.exit(main())
