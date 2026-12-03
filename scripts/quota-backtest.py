#!/usr/bin/env python3
"""Replay roomia's 5 h quota forecast using only saved room history."""

from __future__ import annotations

import argparse
import json
import math
import re
import struct
from collections import Counter, defaultdict
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from statistics import median


UNITS = {
    "claude": "5 h points",
    "claude2": "5 h points",
    "claude3": "5 h points",
    "codex": "5 h points",
    "agy": "weekly points",
    "copilot": "AI credits",
    "opencode": "free-allowance points (estimate)",
}
FIVE_HOUR_AGENTS = {"claude", "claude2", "claude3", "codex"}
HISTORY = 30
MIN_JOBS = 3
SECOND = 10**9
MINUTE = 60 * SECOND
FIVE_HOUR_PERCENT_PER_MINUTE = 1.0
DEFAULT_HARD_TIMEOUT = 3600
RFC3339 = re.compile(r"(.{19})(?:\.(\d{1,9}))?(Z|[+-]\d\d:\d\d)")


def timestamp(value):
    if value is None:
        return None
    base, fraction, offset = RFC3339.fullmatch(value).groups()
    seconds = datetime.fromisoformat(base + offset.replace("Z", "+00:00")).timestamp()
    return int(seconds) * SECOND + int((fraction or "").ljust(9, "0"))


def room_text(path):
    if path.is_symlink():
        raise ValueError(f"expected a room history file, found a symlink: {path}")
    return path.read_text(encoding="utf-8")


@dataclass(frozen=True)
class Sample:
    at: int
    used: float
    reset: int | None

    @classmethod
    def five_hour(cls, entry):
        if entry is None or entry["window"] != "5 h":
            return None
        # Rust deserializes used as f32, then widens it before subtracting.
        used = struct.unpack("f", struct.pack("f", entry["used"]))[0]
        return cls(timestamp(entry["at"]), used, timestamp(entry.get("resets_at")))


@dataclass(frozen=True)
class Attempt:
    job: str
    index: int
    agent: str
    account: str
    directory: str | None
    model: str | None
    effort: str | None
    start: int
    finish: int | None
    job_finish: int | None
    hard_timeout: int
    before: Sample | None
    after: Sample | None

    @classmethod
    def from_record(cls, job, index, entry):
        timeout = job.get("hard_timeout_seconds")
        if timeout is None:
            timeout = DEFAULT_HARD_TIMEOUT
        return cls(
            job["id"], index, entry["agent"], entry["account"], entry.get("config_dir"),
            entry.get("model"), entry.get("effort"), timestamp(entry["started"]),
            timestamp(entry.get("finished")), timestamp(job.get("finished")),
            min(max(math.ceil(timeout), 0), 2**31 - 1) * SECOND,
            Sample.five_hour(entry.get("before")), Sample.five_hour(entry.get("after")),
        )

    @property
    def account_key(self):
        return self.account, self.directory, self.agent

    def end_known_at(self, cutoff):
        if self.finish is not None and self.finish < cutoff:
            return self.finish
        if self.job_finish is not None and self.job_finish < cutoff:
            return self.job_finish
        return self.start + self.hard_timeout

    def points(self, end):
        before, after = self.before, self.after
        if before is None or after is None or before.reset is None or after.reset is None:
            return None
        points = after.used - before.used
        if (
            0 <= self.start - before.at <= MINUTE
            and self.start <= after.at <= end
            and after.at > before.at
            and end - after.at <= MINUTE
            and end < min(before.reset, after.reset)
            and abs(before.reset - after.reset) < 10 * MINUTE
            and math.isfinite(points)
            and points >= 0
        ):
            return points
        return None


def overlaps(attempt, other, finish, other_end):
    if attempt is other:
        return False
    if attempt.directory is not None:
        same_account = attempt.directory == other.directory
    else:
        same_account = attempt.account == other.account
    return same_account and other.start < finish and other_end > attempt.start


def p90(values):
    return sorted(values)[(9 * len(values) + 9) // 10 - 1]


def forecast(target, history):
    """Rust QuotaHistory::for_call, as of the target's saved attempt start."""
    earlier = [a for a in history if a.start < target.start]
    ends = {a: a.end_known_at(target.start) for a in earlier}
    recent, matching = [], []
    for attempt in earlier:
        if attempt.account_key != target.account_key:
            continue
        # Roomia writes the closing sample and attempt finish in the same update.
        finish = attempt.finish
        if finish is None or finish >= target.start:
            continue
        points = attempt.points(finish)
        if points is None or any(overlaps(attempt, other, finish, ends[other]) for other in earlier):
            continue
        recent.append(points)
        if (attempt.model, attempt.effort) == (target.model, target.effort):
            matching.append(points)
        if len(recent) == HISTORY:
            break
    chosen = matching if len(matching) >= MIN_JOBS else recent
    if len(chosen) < MIN_JOBS:
        return None
    return median(chosen), math.ceil(p90(chosen) * 10) / 10


def positive_minutes(value):
    return value if isinstance(value, (int, float)) and math.isfinite(value) and value > 0 else None


def estimate_minutes(job, attempt):
    plan = (job.get("plan") or {}).get("attempts", [])
    if plan:
        estimates = {
            positive_minutes(entry.get("estimate"))
            for entry in plan
            if (entry.get("instance") or entry["agent"]) == attempt.agent
            and (entry.get("account") or entry["agent"]) == attempt.account
            and entry.get("account_dir") == attempt.directory
            and (entry.get("model"), entry.get("effort")) == (attempt.model, attempt.effort)
        }
        return estimates.pop() if len(estimates) == 1 else None
    if (
        len(job["quota_attempts"]) == 1
        and job["agent"] == attempt.agent
        and job.get("account") in (None, attempt.account)
        and job.get("config_dir") == attempt.directory
        and (job.get("model"), job.get("effort")) == (attempt.model, attempt.effort)
    ):
        return positive_minutes(job.get("estimate"))
    return None


REFUSALS = {
    "agy": re.compile(r"\bagy quota exhausted\b", re.I),
    "codex": re.compile(r"\byou.ve hit your usage limit\b", re.I),
    "opencode": re.compile(r"\bfree usage limit reached\b", re.I),
}


def has_refusal(agent, message):
    pattern = REFUSALS.get(agent)
    return pattern is not None and pattern.search(message or "") is not None


def count(n):
    return f"{n} (insufficient)" if n < 5 else str(n)


def value(number, n):
    display = "—" if number is None else f"{number:.2f}"
    return f"{display} (insufficient)" if n < 5 else display


def fraction(hits, n):
    display = f"{hits}/{n} ({hits / n:.1%})" if n else "— (n=0)"
    return f"{display} (insufficient)" if n < 5 else display


def distribution(values):
    n = len(values)
    if n == 0:
        return (value(None, n),) * 4
    return tuple(value(x, n) for x in (min(values), median(values), p90(values), max(values)))


def table(title, headings, rows):
    print(f"**{title}**\n")
    for row in (headings, ["---"] * len(headings), *rows):
        print("| " + " | ".join(map(str, row)) + " |")
    print()


def score(agent, label, rows, prediction_index):
    comparable = [(row[2], row[prediction_index]) for row in rows
                  if row[2] is not None and row[prediction_index] is not None]
    n = len(comparable)
    errors = [abs(actual - predicted) for actual, predicted in comparable]
    return (agent, label, count(n), value(median(errors) if n else None, n),
            value(p90(errors) if n else None, n),
            fraction(sum(actual > predicted for actual, predicted in comparable), n))


def is_expired_zero(sample, observed_at):
    return sample.used == 0 and sample.reset <= observed_at


def main(room):
    job_dir = room / "jobs"
    if job_dir.is_symlink() or not job_dir.is_dir():
        raise ValueError(f"expected a room jobs directory: {job_dir}")
    jobs = {}
    for path in sorted(job_dir.glob("*.json")):
        job = json.loads(room_text(path))
        jobs[job["id"]] = job
    costs = [json.loads(line) for line in room_text(room / "costs.log").splitlines() if line.strip()]
    estimates = json.loads(room_text(room / "estimates.json"))
    minutes = room_text(room / "minutes.md").splitlines()

    job_counts = Counter(j["agent"] for j in jobs.values())
    queued = Counter(j["agent"] for j in jobs.values() if j["status"] == "queued")
    with_estimate = Counter(j["agent"] for j in jobs.values() if j["status"] != "queued"
                            and positive_minutes(j.get("estimate")) is not None)
    cost_counts = Counter(c["agent"] for c in costs)
    linked_costs = Counter(c["agent"] for c in costs if c.get("job") in jobs)
    refusals = Counter(j["agent"] for j in jobs.values()
                       if j.get("limit_hit") or has_refusal(j["agent"], j.get("error")))
    minutes_refusals = Counter(agent for line in minutes
                               for agent, _, message in [line.partition(": ")]
                               if has_refusal(agent, message))
    leader_windows = defaultdict(list)
    decisions = 0
    for job in jobs.values():
        if decision := job.get("decision"):
            decisions += 1
            for window in decision["windows"]:
                leader_windows[decision["leader"]].append((timestamp(decision["at"]), window))

    history = sorted(
        (Attempt.from_record(job, index, entry)
         for job in jobs.values()
         for index, entry in enumerate(job.get("quota_attempts", []), start=1)),
        key=lambda a: a.start, reverse=True,
    )
    audit_end = max((a.start for a in history), default=0) + 1
    ends = {a: a.finish if a.finish is not None else
            (a.job_finish if a.job_finish is not None else a.end_known_at(audit_end))
            for a in history}
    saved = defaultdict(list)
    raw_pair_jobs = defaultdict(set)
    cost_by_job = defaultdict(list)
    scores = defaultdict(list)
    for attempt in reversed(history):
        saved[attempt.agent].append(attempt)
        if attempt.agent not in FIVE_HOUR_AGENTS:
            continue
        end = ends[attempt]
        actual = attempt.points(end)
        if actual is not None:
            raw_pair_jobs[attempt.agent].add(attempt.job)
            if any(overlaps(attempt, other, end, ends[other]) for other in history):
                actual = None
        predicted = forecast(attempt, history)
        duration = estimate_minutes(jobs[attempt.job], attempt)
        flat = duration * FIVE_HOUR_PERCENT_PER_MINUTE if duration is not None else None
        capped = flat
        if flat is not None and attempt.before and attempt.before.reset is not None:
            until_reset = attempt.before.reset - attempt.start
            if until_reset > 0:
                # quota.rs uses num_seconds() before converting to minutes.
                capped = min(flat, (until_reset // SECOND) / 60 * FIVE_HOUR_PERCENT_PER_MINUTE)
        cost_by_job[attempt.agent, attempt.job].append(actual)
        scores[attempt.agent].append((attempt, predicted, actual,
                                      predicted[1] if predicted else None, flat, capped))

    ratios = sum(len(series.get(kind, [])) for series in estimates.values() for kind in ("median", "explicit"))
    print(f"Scanned {len(jobs)} job records ({sum(job_counts[a] for a in UNITS)} for the seven agents), "
          f"{len(costs)} cost lines, {ratios} duration ratios across {len(estimates)} agent/role series, "
          f"and {len(minutes)} minutes lines. Found {count(len(history))} saved quota attempts "
          f"and {decisions} leader decisions.\n")
    table("Room history coverage", (
        "Agent", "Native unit", "Job records", "Queued", "With duration, excluding queued",
        "Cost rows", "Cost rows linked by job ID", "Recorded refusals", "Refusal lines in minutes",
    ), ((a, unit, count(job_counts[a]), count(queued[a]), count(with_estimate[a]),
         count(cost_counts[a]), count(linked_costs[a]), count(refusals[a]), count(minutes_refusals[a]))
        for a, unit in UNITS.items()))

    actual_rows = []
    for agent, unit in UNITS.items():
        costs_for_agent = [deltas for (a, _), deltas in cost_by_job.items() if a == agent]
        complete = [sum(deltas) for deltas in costs_for_agent if all(x is not None for x in deltas)]
        usable_jobs = sum(any(x is not None for x in deltas) for deltas in costs_for_agent)
        actual_rows.append((agent, unit, count(len(raw_pair_jobs[agent])), count(usable_jobs),
                            count(len(complete)), *distribution(complete)))
    table("Observed account cost per job", (
        "Agent", "Native unit", "Jobs passing pair timing", "Jobs with a usable pair",
        "Jobs with all saved pairs usable", "Min", "Median", "P90", "Max",
    ), actual_rows)
    job_detail = []
    for (agent, job), deltas in sorted(cost_by_job.items()):
        usable = [delta for delta in deltas if delta is not None]
        if usable:
            total = sum(usable) if len(usable) == len(deltas) else None
            job_detail.append((agent, job, f"{len(usable)}/{len(deltas)}", value(total, 1)))
    if job_detail:
        table("Per-job totals in 5 h points", ("Agent", "Job", "Usable / saved attempts",
                                             "Total measured cost"), job_detail)

    read_rows, leader_rows = [], []
    for agent in UNITS:
        attempts = saved[agent]
        ages = [(a.start - a.before.at) / MINUTE for a in attempts if a.before and a.before.at <= a.start]
        endpoints = [(sample, observed_at) for a in attempts
                     for sample, observed_at in ((a.before, a.start), (a.after, a.finish))
                     if sample and observed_at is not None and sample.reset is not None
                     and sample.at <= observed_at]
        read_rows.append((agent, count(len(attempts)), count(len(ages)), *distribution(ages),
                          fraction(sum(age > 30 for age in ages), len(ages)),
                          "Unavailable (n=0, insufficient)",
                          fraction(sum(is_expired_zero(s, at) for s, at in endpoints), len(endpoints))))
        windows = leader_windows[agent]
        aged = [(at, timestamp(w.get("resets_at")), w["used"]) for at, w in windows
                if w.get("resets_at") is not None]
        leader_rows.append((agent, count(len(windows)),
                            fraction(sum(w["used"] == "—" for _, w in windows), len(windows)),
                            fraction(sum(used == "0%" and reset <= at for at, reset, used in aged), len(aged))))
    table("Saved adapter readings and dispatch age in minutes", (
        "Agent", "Saved attempts", "Dated before readings", "Min", "Median", "P90", "Max", ">30 min",
        "Explicit Unknown", "Expired zero / timestamped endpoints with reset",
    ), read_rows)
    table("Leader decision window displays", ("Leader", "Window snapshots", "Unknown",
                                             "Expired zero / with reset"), leader_rows)

    model_rows = []
    for agent in UNITS:
        rows = scores[agent]
        model_rows.append((agent, count(sum(r[1] is not None for r in rows)),
                           *score(agent, "History p90", rows, 3)[2:],
                           *score(agent, "Flat", rows, 4)[2:]))
    table("5 h forecast results in points, per attempt", (
        "Agent", "History forecasts", "P90 scored n", "P90 rule median abs. error",
        "P90 rule p90 abs. error", "Above p90 forecast",
        "Flat scored n", "Flat median abs. error", "Flat p90 abs. error", "Above flat forecast",
    ), model_rows)

    capped_rows = [score(agent, "Flat capped at reset", scores[agent], 5) for agent in UNITS
                   if any(row[2] is not None and row[5] is not None for row in scores[agent])]
    score_headings = "Agent", "Forecast", "Scored n", "Median abs. error", "P90 abs. error", "Above forecast"
    if capped_rows:
        table("Fallback with the quota.rs reset cap (all eligible attempts)", score_headings, capped_rows)

    common = []
    details = []
    for agent in UNITS:
        rows = scores[agent]
        paired = [row for row in rows if row[2] is not None and row[3] is not None and row[4] is not None]
        if paired:
            common.extend(score(agent, label, paired, index)
                          for label, index in (("History p90", 3), ("Flat", 4), ("Flat capped at reset", 5)))
        for attempt, predicted, actual, _, flat, capped in rows:
            if any(x is not None for x in (predicted, actual, flat)):
                details.append((agent, attempt.job, attempt.index, value(actual, 1),
                                value(predicted[0] if predicted else None, 1),
                                value(predicted[1] if predicted else None, 1),
                                value(flat, 1), value(capped, 1)))
    if common:
        table("5 h comparison on the same attempts", score_headings, common)
    if details:
        table("Recorded attempts and their forecasts in 5 h points", ("Agent", "Job", "Attempt",
              "Observed delta", "History median", "History p90", "Flat", "Flat capped at reset"), details)
    else:
        print("Per-attempt cost and forecast rows are unavailable (n=0, insufficient).\n")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--room", type=Path, default=Path(__file__).resolve().parents[1] / ".roomia")
    main(parser.parse_args().room)
