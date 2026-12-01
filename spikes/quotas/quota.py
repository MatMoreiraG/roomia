#!/usr/bin/env python3
"""Read local quota measurements without displaying conversation content."""

import argparse
from datetime import datetime, timezone
import json
import math
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time


WEEK = 7 * 24 * 3600
AGY_ANCHOR = datetime(2026, 12, 8, 1, 9, 5, tzinfo=timezone.utc).timestamp()
CLAUDE_WINDOWS = {"five_hour": "5 h", "seven_day": "Weekly"}
PROVIDERS = ("codex", "claude", "agy")


def number(value):
    if type(value) in (int, float) and abs(value) <= 1e100:
        return value
    return None


def timestamp(value):
    if not isinstance(value, str):
        return number(value)
    try:
        parsed = datetime.fromisoformat(value.replace("Z", "+00:00"))
        return parsed.timestamp()
    except (ValueError, OverflowError, OSError):
        return None


def epoch(value):
    value = number(value)
    return value if value is not None and 0 <= value < 253402214400 else None


def age_text(seconds):
    if seconds is None:
        return "value age unknown"
    hours, minutes = divmod(int(seconds) // 60, 60)
    return f"value from {hours}h {minutes}m ago"


def window(name, used, reset, observed, now, *, estimate=False, roll_forward=False):
    reset = epoch(reset)
    elapsed = reset is not None and reset <= now
    zeroed = elapsed and roll_forward
    if zeroed:
        used = 0
    local_reset = None
    countdown = None
    if reset is not None:
        local_reset = datetime.fromtimestamp(reset).astimezone().isoformat(timespec="seconds")
        hours, minutes = divmod(int(max(reset - now, 0)) // 60, 60)
        countdown = f"in {hours}h {minutes}m" if not elapsed else "elapsed"
    observed = epoch(observed)
    age = max(now - observed, 0) if observed is not None else None
    return {
        "name": name,
        "used_percent": used,
        "remaining_percent": max(0, 100 - used) if used is not None else None,
        "resets_at": reset,
        "reset_local": local_reset,
        "reset_countdown": countdown,
        "age_seconds": age,
        "age": age_text(age),
        "reliability": "estimate" if estimate else "exact-but-stale" if elapsed else "exact",
        "reset_applied": zeroed,
    }


def result(source, windows=(), *, plan=None, error=None):
    return {"source": source, "plan": plan, "windows": list(windows), "error": error}


def objects(lines):
    for line in lines:
        try:
            event = json.loads(line)
        except (ValueError, RecursionError):
            continue
        if isinstance(event, dict):
            yield event


def file_objects(path):
    try:
        with path.open(encoding="utf-8", errors="replace") as stream:
            yield from objects(stream)
    except OSError:
        return


def mtime(path):
    try:
        return path.stat().st_mtime
    except OSError:
        return None


def rates_inside(event):
    pending = [event]
    while pending:
        item = pending.pop()
        if isinstance(item, dict):
            if isinstance(item.get("rate_limits"), dict):
                yield item["rate_limits"]
            pending.extend(reversed(item.values()))
        elif isinstance(item, list):
            pending.extend(reversed(item))


def read_codex(home, now):
    root = home / ".codex" / "sessions"
    candidates = ((mtime(path), path) for path in root.rglob("rollout-*.jsonl"))
    for _, path in sorted((pair for pair in candidates if pair[0] is not None), reverse=True):
        last = None
        for event in file_objects(path):
            for rates in rates_inside(event):
                last = rates, timestamp(event.get("timestamp"))
        if last is None:
            continue
        rates, observed = last
        windows = []
        for key, name in (("primary", "5 h"), ("secondary", "Weekly")):
            data = rates.get(key)
            if isinstance(data, dict):
                row = window(name, number(data.get("used_percent")), data.get("resets_at"),
                             observed, now, roll_forward=True)
                row["window_minutes"] = number(data.get("window_minutes"))
                windows.append(row)
        plan = rates.get("plan_type")
        plan = plan if isinstance(plan, str) else None
        return result(str(path), windows, plan=plan,
                      error=None if windows else "Rate-limit event has no windows")
    return result(str(root), error="No rate-limit event found")


def claude_event(events, fallback):
    last = None
    for event in events:
        info = event.get("rate_limit_info")
        if event.get("type") != "rate_limit_event" or not isinstance(info, dict):
            continue
        # Retain only known rate-limit fields, even when caching probe output.
        clean = {key: info[key] for key in (
            "status", "resetsAt", "rateLimitType", "overageStatus", "overageResetsAt",
            "isUsingOverage", "utilization",
        ) if key in info and type(info[key]) in (str, int, float, bool)}
        unified = info.get("unifiedWindows")
        if isinstance(unified, dict):
            clean["unifiedWindows"] = {
                key: {field: data[field] for field in ("utilization", "resetsAt", "status")
                      if field in data and type(data[field]) in (str, int, float, bool)}
                for key in CLAUDE_WINDOWS
                if isinstance(data := unified.get(key), dict)
            }
        observed = epoch(timestamp(event.get("written_at")))
        if observed is None:
            observed = fallback
        last = {"type": "rate_limit_event", "rate_limit_info": clean, "written_at": observed}
    return last


def cache_claude(path, event):
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary = None
    try:
        with tempfile.NamedTemporaryFile(mode="w", encoding="utf-8", dir=path.parent,
                                         delete=False) as stream:
            temporary = Path(stream.name)
            json.dump(event, stream)
            stream.write("\n")
        temporary.replace(path)
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)


def probe_claude(path):
    env = {key: value for key, value in os.environ.items()
           if not key.startswith("CLAUDE") or key == "CLAUDE_CONFIG_DIR"}
    try:
        process = subprocess.run(
            ["claude", "-p", "Reply OK", "--model", "claude-haiku-5-5",
             "--output-format", "stream-json", "--verbose"],
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
            encoding="utf-8", errors="replace", timeout=90, env=env, check=False,
        )
    except subprocess.TimeoutExpired:
        return None, "Claude probe timed out after 90 seconds"
    except OSError:
        return None, "Could not start Claude probe"
    event = claude_event(objects(process.stdout.splitlines()), time.time())
    if event is None:
        return None, f"Claude probe returned no rate-limit event (exit {process.returncode})"
    try:
        cache_claude(path, event)
    except OSError:
        return event, "Could not write Claude cache"
    return event, None


def read_claude(home, now, files, probe):
    # A statusLine command receives rate_limits.five_hour.used_percentage
    # (and likely seven_day). An app could collect that for free using
    # --settings '{"statusLine":{"type":"command","command":"<dump-to-file>"}}'.
    cache = home / ".cache" / "sala-spike" / "claude-rate.json"
    source = str(cache)
    error = None
    event = None
    if probe:
        source = "Claude probe"
        event, error = probe_claude(cache)
        now = time.time()
    else:
        for path in files or [cache]:
            path = path.expanduser()
            candidate = claude_event(file_objects(path), mtime(path))
            if candidate is not None:
                event, source = candidate, str(path)
        if event is None and files:
            source = ", ".join(map(str, files))
    if event is None:
        return result(source, error=error or "No Claude rate-limit event found")
    info = event["rate_limit_info"]
    unified = info.get("unifiedWindows", {})
    windows = []
    for key, name in CLAUDE_WINDOWS.items():
        data = unified.get(key)
        if data is None and info.get("rateLimitType") == key:
            data = info
        if data is not None:
            raw = number(data.get("utilization"))
            row = window(name, raw * 100 if raw is not None else None,
                         data.get("resetsAt"), event["written_at"], now)
            row["raw_utilization"] = raw
            windows.append(row)
    return result(source, windows, error=error or (
        None if windows else "Rate-limit event has no supported windows"))


def read_agy(home, now):
    root = home / ".gemini" / "antigravity-cli" / "brain"
    reset = AGY_ANCHOR + (math.floor((now - AGY_ANCHOR) / WEEK) + 1) * WEEK
    start = reset - WEEK
    totals = dict.fromkeys(("input_tokens", "cache_read_tokens", "output_tokens"), 0)
    newest = None
    for path in root.glob("*/.system_generated/logs/transcript_full.jsonl"):
        fallback = mtime(path)
        for event in file_objects(path):
            observed = timestamp(event.get("created_at"))
            if observed is None:
                observed = fallback
            if observed is None or not start <= observed < reset:
                continue
            counts = {key: event[key] for key in totals
                      if type(event.get(key)) is int and 0 <= event[key] <= 1e100}
            if counts:
                newest = observed if newest is None else max(newest, observed)
                for key, count in counts.items():
                    totals[key] += count
    inputs = totals["input_tokens"]
    cached = totals["cache_read_tokens"]
    output_cost = 0.35 * (totals["output_tokens"] / 1000)
    used = 0.054 * (inputs / 1000) + output_cost
    alternate = 0.054 * (max(inputs - cached, 0) / 1000) + output_cost
    row = window("Weekly", used, reset, newest, now, estimate=True)
    row.update(totals)
    row["used_percent_excluding_cache_reads"] = alternate
    row["window_start"] = start
    row["notes"] = ("The second estimate subtracts cache reads from input. "
                    "If input already excludes cache reads, use the main estimate.")
    return result(str(root), [row],
                  error="No token records in the current window" if newest is None else None)


def percent(value):
    return f"{value:.2f}%" if value is not None else "-"


def print_table(results):
    rows = []
    for provider, data in results.items():
        for row in data["windows"]:
            details = []
            if row["reset_applied"]:
                details.append("reset applied")
            if row.get("raw_utilization") is not None:
                details.append(f'raw utilization {row["raw_utilization"]}')
            if provider == "agy":
                details.append(f'cache reads {row["cache_read_tokens"]:,}')
                alternate = percent(row["used_percent_excluding_cache_reads"])
                details.append(f"{alternate} used after subtracting cache reads")
            reset = (f'{row["reset_local"]} ({row["reset_countdown"]})'
                     if row["reset_local"] else "-")
            rows.append((provider, row["name"], percent(row["used_percent"]),
                         percent(row["remaining_percent"]), reset, data["plan"] or "-",
                         row["reliability"], row["age"], data["source"], ", ".join(details)))
        if data["error"]:
            rows.append((provider, "-", "-", "-", "-", "-", "-", "-", data["source"],
                         data["error"]))
    headers = ("Provider", "Window", "Used", "Remaining", "Reset (local)", "Plan",
               "Reliability", "Age", "Source", "Details")
    widths = [max(map(len, column)) for column in zip(headers, *rows)]
    for row in (headers, *rows):
        print("  ".join(value.ljust(width) for value, width in zip(row, widths)).rstrip())
    if "agy" in results:
        print(results["agy"]["windows"][0]["notes"])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--json", action="store_true", help="emit a JSON dictionary")
    claude = parser.add_mutually_exclusive_group()
    claude.add_argument("--claude-from", nargs="+", type=Path, metavar="FILE",
                        help="read Claude stream JSON files in the supplied order")
    claude.add_argument("--claude-probe", action="store_true", help="run Claude and cache its event")
    parser.add_argument("provider", nargs="?", choices=(*PROVIDERS, "all"), default="all")
    # nargs='+' would otherwise swallow a trailing provider after --claude-from.
    argv = sys.argv[1:]
    if "--claude-from" in argv:
        first_file = argv.index("--claude-from") + 1
        end = next((i for i in range(first_file, len(argv)) if argv[i].startswith("-")),
                   len(argv))
        if end > first_file + 1 and argv[end - 1] in (*PROVIDERS, "all"):
            argv.insert(0, argv.pop(end - 1))
    args = parser.parse_args(argv)
    if args.provider in ("agy", "codex") and (args.claude_from or args.claude_probe):
        parser.error("Claude options require the claude or all provider")
    home = Path.home()
    now = time.time()
    readers = {
        "codex": lambda: read_codex(home, now),
        "claude": lambda: read_claude(home, now, args.claude_from, args.claude_probe),
        "agy": lambda: read_agy(home, now),
    }
    providers = PROVIDERS if args.provider == "all" else (args.provider,)
    results = {provider: readers[provider]() for provider in providers}
    if args.json:
        print(json.dumps(results, indent=2, allow_nan=False))
    else:
        print_table(results)


if __name__ == "__main__":
    main()
