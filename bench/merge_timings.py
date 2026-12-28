#!/usr/bin/env python3
"""Offline report on merge batching (#350): queue, gate and end-to-end times of
selected room jobs, batched against single.

Usage:
    python3 bench/merge_timings.py --room DIR JOB_ID [JOB_ID ...]
    python3 bench/merge_timings.py --selftest

DIR is the room folder (the one that holds jobs/) or the workspace that holds
.roomia/. Only the named job records are read. Nothing is written for a report,
and there is no network use. The output holds counts and durations only: no job
ids, task text, commands, paths or error text.

Groups, among jobs whose merge queue run landed them (merge state accepted or
accepted_unverified, with a landed commit):
    batched      merge.batch names other jobs
    single       landed alone, never marked merge_alone
    left batch   landed alone after a batch that did not land (merge_alone);
                 shown apart because its times can include the shared run
A job from a split batch that landed in a smaller batch counts as batched. If it
was to be tested again with others but landed by itself (they left the queue, say),
it counts as single, although its times include the shared run.

Durations, from the job's recorded StageTimes:
    queue        entered_merge_queue to the start of the first gate command
    gate         sum of all recorded gate command times, reruns included
    end-to-end   called to ended, so it includes the agent's own work and review
A duration with a missing or inconsistent timestamp is unknown and left out of
that column only. So is end-to-end of a retried merge, because `ended` keeps the
first end. Commands of a batch are recorded on every member, so members repeat
the same gate time. p95 is the nearest rank; with few samples it is the maximum.

The groups are not randomised (job size, load, settings and period differ), so
a difference between them does not show that batching caused it.
"""

import argparse
import json
import math
import re
import statistics
import sys
import tempfile
from collections import Counter
from datetime import datetime, timedelta, timezone
from pathlib import Path

GROUPS = ("batched", "single", "left batch")
METRICS = ("queue", "gate", "end-to-end")
LANDED = ("accepted", "accepted_unverified")
JOB_ID = re.compile(r"[A-Za-z0-9_-]{1,64}")
TIMESTAMP = re.compile(r"(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d)(?:\.(\d+))?(Z|[+-]\d\d:\d\d)")


def parse_time(value):
    """An RFC 3339 timestamp as written by roomia (up to nanoseconds), or None."""
    match = TIMESTAMP.fullmatch(value) if isinstance(value, str) else None
    if not match:
        return None
    whole, fraction, zone = match.groups()
    micros = (fraction or "")[:6].ljust(6, "0")
    try:
        return datetime.fromisoformat(f"{whole}.{micros}{'+00:00' if zone == 'Z' else zone}")
    except ValueError:
        return None


def seconds(start, end):
    if start is None or end is None or end < start:
        return None
    return (end - start).total_seconds()


def durations(record):
    stages = record.get("stages")
    stages = stages if isinstance(stages, dict) else {}
    runs = stages.get("test_commands")
    runs = runs if isinstance(runs, list) else []
    runs = [run if isinstance(run, dict) else {} for run in runs]
    starts = [parse_time(run.get("started")) for run in runs]
    finishes = [parse_time(run.get("finished")) for run in runs]
    spans = [seconds(start, finish) for start, finish in zip(starts, finishes)]
    queued = parse_time(stages.get("entered_merge_queue"))
    ended = parse_time(stages.get("ended"))

    queue = seconds(queued, min(starts)) if starts and None not in starts else None
    gate = sum(spans) if spans and None not in spans else None
    total = seconds(parse_time(stages.get("called")), ended)
    later = [queued, *starts, *finishes]
    stale = ended is not None and any(at is not None and at > ended for at in later)
    if stale or record.get("merge_retried"):
        total = None
    return {"queue": queue, "gate": gate, "end-to-end": total}


def classify(record):
    """(group, None) for a job to measure, else (None, why it is left out)."""
    merge = record.get("merge")
    if not isinstance(merge, dict):
        return None, "no merge outcome"
    if merge.get("state") not in LANDED:
        return None, "not landed by the queue"
    # `merge close` also records `accepted`, but lands nothing and has no `to`.
    if not isinstance(merge.get("to"), str):
        return None, "no landed commit recorded"
    batch = merge.get("batch", [])
    if not isinstance(batch, list):
        return None, "unknown batch membership"
    if batch:
        return "batched", None
    return ("left batch" if record.get("merge_alone") else "single"), None


def collect(room, ids):
    room = Path(room)
    jobs = room / ".roomia" / "jobs"
    if not jobs.is_dir():
        jobs = room / "jobs"
    if not jobs.is_dir():
        raise SystemExit("error: the room has no jobs folder")
    groups = {group: [] for group in GROUPS}
    excluded = Counter()
    seen = set()
    for job_id in ids:
        if job_id in seen:
            excluded["selected twice"] += 1
            continue
        seen.add(job_id)
        if not JOB_ID.fullmatch(job_id):
            excluded["invalid selection"] += 1
            continue
        try:
            record = json.loads((jobs / f"{job_id}.json").read_bytes())
        except FileNotFoundError:
            excluded["record not found"] += 1
            continue
        except (OSError, ValueError, RecursionError):
            excluded["record unreadable"] += 1
            continue
        if not isinstance(record, dict):
            excluded["record unreadable"] += 1
            continue
        # A case-insensitive filesystem opens one record under two selections.
        if record.get("id", job_id) != job_id:
            excluded["record of another job"] += 1
            continue
        group, why = classify(record)
        if group is None:
            excluded[why] += 1
        else:
            groups[group].append(durations(record))
    return groups, excluded


def summarize(rows, metric):
    """(known, unknown, median, p95); the last two are None with no known value."""
    known = sorted(row[metric] for row in rows if row[metric] is not None)
    unknown = len(rows) - len(known)
    if not known:
        return 0, unknown, None, None
    p95 = known[math.ceil(len(known) * 95 / 100) - 1]
    return len(known), unknown, statistics.median(known), p95


def render(selected, groups, excluded):
    measured = sum(len(rows) for rows in groups.values())
    lines = [
        "Merge timings (seconds). Observed values only, no causal claim.",
        f"Selected: {selected}. Measured: {measured}. Excluded: {sum(excluded.values())}.",
    ]
    lines += [f"  excluded, {why}: {count}" for why, count in sorted(excluded.items())]
    lines.append("")
    row = "{:<11} {:>4}  {:<11} {:>5} {:>7} {:>10} {:>10}"
    lines.append(row.format("group", "jobs", "duration", "known", "unknown", "median", "p95"))
    for group in GROUPS:
        for metric in METRICS:
            known, unknown, median, p95 = summarize(groups[group], metric)
            shown = ["-" if value is None else f"{value:.1f}" for value in (median, p95)]
            lines.append(row.format(group, len(groups[group]), metric, known, unknown, *shown))
    return "\n".join(lines)


def selftest():
    secret = "SYNTHETIC-SECRET"

    def at(offset):
        if offset is None:
            return None
        moment = datetime(2026, 1, 1, tzinfo=timezone.utc) + timedelta(seconds=offset)
        return moment.strftime("%Y-%m-%dT%H:%M:%S.123456789Z")

    def record(queued=10, runs=((20, 50),), ended=60, batch=(), state="accepted", **extra):
        merge = {"state": state, "to": secret, "reason": secret}
        if batch:
            merge["batch"] = list(batch)
        return {
            "task": secret,
            "error": secret,
            "merge": merge,
            "stages": {
                "called": at(0),
                "entered_merge_queue": at(queued),
                "test_commands": [
                    {"folder": secret, "command": secret, "started": at(a), "finished": at(b)}
                    for a, b in runs
                ],
                "ended": at(ended),
            },
            **extra,
        }

    closed = record()
    del closed["merge"]["to"]
    records = {
        "one1": record(),
        "one2": record(runs=((40, 50), (50, 70)), ended=100),
        "one3": record(merge_retried=True),
        "bat1": record(runs=((15, 25),), ended=30, batch=["bat2"]),
        "bat2": record(queued=None, runs=((15, None),), ended=30, batch=["bat1"]),
        "left1": record(merge_alone=True),
        "fail1": record(state="tests_failed"),
        "closed1": closed,
        "none1": {"task": secret},
    }
    ids = [*records, "one1", "gone1", "../escape", "broken1"]

    # Missing and malformed fields, and a split batch, in a selection of their own.
    bare = record()
    del bare["stages"]
    garbled = record()
    garbled["stages"] = {
        "called": secret,
        "entered_merge_queue": 5,
        "test_commands": [None, {"started": "2026-13-01T00:00:00Z"}],
        "ended": "2026-01-01T00:01:00",  # no zone
    }
    listed = record()
    listed["stages"] = [secret]
    odd_batch = record()
    odd_batch["merge"]["batch"] = secret
    odd = {
        "bare1": bare,
        "mal1": garbled,
        "mal2": listed,
        "mal3": odd_batch,
        "copy1": record(id="one1"),
        # The failed shared run stays recorded before the run of the smaller batch.
        "split1": record(runs=((20, 30), (40, 55)), batch=["split2"], id="split1"),
    }
    odd_ids = [*odd, "mal1"]
    with tempfile.TemporaryDirectory() as temp:
        jobs = Path(temp) / ".roomia" / "jobs"
        jobs.mkdir(parents=True)
        for job_id, value in {**records, **odd}.items():
            (jobs / f"{job_id}.json").write_text(json.dumps(value))
        (jobs / "broken1.json").write_text(f"{{{secret}")
        groups, excluded = collect(temp, ids)
        odd_groups, odd_excluded = collect(temp, odd_ids)

    for metric, value in zip(METRICS, (10.0, 25.0, 60.0)):
        got = summarize(odd_groups["single"], metric)
        check(got == (0, 3, None, None), f"malformed {metric}: {got}")
        got = summarize(odd_groups["batched"], metric)
        check(got == (1, 0, value, value), f"split batch {metric}: {got}")
    want = {"selected twice": 1, "unknown batch membership": 1, "record of another job": 1}
    check(dict(odd_excluded) == want, f"malformed excluded: {dict(odd_excluded)}")
    report = render(len(odd_ids), odd_groups, odd_excluded)
    check(secret not in report, "the report shows recorded text")
    check("Selected: 7. Measured: 4. Excluded: 3." in report, "malformed totals")

    expected = {
        ("single", "queue"): (3, 0, 10.0, 30.0),
        ("single", "gate"): (3, 0, 30.0, 30.0),
        ("single", "end-to-end"): (2, 1, 80.0, 100.0),
        ("batched", "queue"): (1, 1, 5.0, 5.0),
        ("batched", "gate"): (1, 1, 10.0, 10.0),
        ("batched", "end-to-end"): (2, 0, 30.0, 30.0),
        ("left batch", "gate"): (1, 0, 30.0, 30.0),
    }
    for (group, metric), want in expected.items():
        got = summarize(groups[group], metric)
        check(got == want, f"{group} {metric}: {got} != {want}")
    want = {
        "selected twice": 1,
        "record not found": 1,
        "invalid selection": 1,
        "record unreadable": 1,
        "not landed by the queue": 1,
        "no landed commit recorded": 1,
        "no merge outcome": 1,
    }
    check(dict(excluded) == want, f"excluded: {dict(excluded)}")
    report = render(len(ids), groups, excluded)
    for hidden in (secret, "escape", *records, "gone1", "broken1"):
        check(hidden not in report, "the report shows selected or recorded text")
    check("Selected: 13. Measured: 6. Excluded: 7." in report, "totals")
    print("selftest passed")


def check(ok, message):
    if not ok:
        raise SystemExit(f"selftest failed: {message}")


class Parser(argparse.ArgumentParser):
    def error(self, message):
        # argparse's own message repeats arguments, which can be job ids.
        self.exit(2, f"error: invalid arguments\n{self.format_usage()}")


def main(argv=None):
    parser = Parser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--room", help="room folder, or the workspace that holds .roomia/")
    parser.add_argument("--selftest", action="store_true", help="check on synthetic records")
    parser.add_argument("ids", nargs="*", metavar="JOB_ID", help="jobs to measure")
    args = parser.parse_args(argv)
    if args.selftest:
        selftest()
    elif args.room and args.ids:
        print(render(len(args.ids), *collect(args.room, args.ids)))
    else:
        parser.error("need --room and job ids")


if __name__ == "__main__":
    sys.exit(main())
