"""Render benchmark results as a Markdown table."""

import argparse
import json
from collections import defaultdict
from pathlib import Path
from statistics import mean

BENCH = Path(__file__).resolve().parent


def window(snapshot, name):
    for item in (snapshot or {}).get("windows", []):
        if item["name"].casefold() != name:
            continue
        used = item["used"]
        if used["kind"] == "exact":
            return used["value"], used["value"], item.get("resets_at")
        if used["kind"] == "range":
            return used["low"], used["high"], item.get("resets_at")
    return None


def suite_cost(rows, name):
    low = high = 0
    for row in rows:
        before = window(row.get("quota_before"), name)
        after = window(row.get("quota_after"), name)
        if before is None or after is None or before[2] != after[2] or after[1] < before[0]:
            return None
        low += max(0, after[0] - before[1])
        high += after[1] - before[0]
    return low, high


def average_cost(suites, name):
    costs = [suite_cost(rows, name) for rows in suites]
    known = [cost for cost in costs if cost is not None]
    return tuple(mean(bounds) for bounds in zip(*known)) if known else None


def display(bounds):
    if bounds is None:
        return "—"
    low, high = bounds
    return f"{low:.2f}" if low == high else f"{low:.2f}–{high:.2f}"


def render(records, expected):
    groups = defaultdict(list)
    for row in records:
        groups[row["agent"], row.get("model") or "default"].append(row)
    lines = [
        "| Agent | Model | Tasks passed | Avg score | Weekly % / suite | 5 h % / suite | Suites / week |",
        "| --- | --- | ---: | ---: | ---: | ---: | ---: |",
    ]
    for (agent, model), rows in sorted(groups.items()):
        suites = defaultdict(list)
        for row in rows:
            suites[row.get("suite")].append(row)
        complete = [batch for batch in suites.values()
                    if len(batch) == len(expected) and {row["task"] for row in batch} == expected]
        weekly = average_cost(complete, "weekly")
        burst = average_cost(complete, "5 h")
        capacity = ((100 / weekly[1], 100 / weekly[0])
                    if weekly is not None and weekly[0] > 0 else None)
        values = [display(bounds) for bounds in (weekly, burst, capacity)]
        model = model.replace("|", "\\|").replace("\n", " ")
        passed = sum(row["pass"] for row in rows)
        score = mean(row["score"] for row in rows)
        lines.append(f"| {agent} | {model} | {passed}/{len(rows)} | {score:.2f} | "
                     + " | ".join(values) + " |")
    return "\n".join(lines)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("results", type=Path, nargs="?",
                        default=BENCH / "results/results.jsonl")
    args = parser.parse_args()
    expected = {path.name for path in (BENCH / "tasks").iterdir()
                if path.is_dir() and path.name.partition("-")[0].isdigit()}
    with args.results.open(encoding="utf-8") as stream:
        print(render((json.loads(line) for line in stream if line.strip()), expected))


if __name__ == "__main__":
    main()
