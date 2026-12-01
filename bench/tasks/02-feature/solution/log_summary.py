"""Summarize newline-delimited JSON logs exported by a background job service.

Each record contains a timestamp, level, service, and message. Duration is
optional and measures elapsed processing time in milliseconds. Logs may be
combined from several service instances and need not arrive in time order.
"""

import argparse
import json
import math
import re
import sys
from collections import Counter
from dataclasses import dataclass, field
from datetime import date, datetime
from pathlib import Path
from typing import Iterable, Iterator, TextIO

LEVELS = ("DEBUG", "INFO", "WARNING", "ERROR", "CRITICAL")
LEVEL_RANK = {name: index for index, name in enumerate(LEVELS)}


class LogFormatError(ValueError):
    """An input record could not be interpreted as a log entry."""


@dataclass(frozen=True)
class Entry:
    """A validated record from the job service."""

    timestamp: datetime
    level: str
    service: str
    message: str
    duration_ms: float | None = None

    @classmethod
    def parse(cls, text: str) -> "Entry":
        try:
            raw = json.loads(text)
        except json.JSONDecodeError as error:
            raise LogFormatError("invalid JSON") from error
        if not isinstance(raw, dict):
            raise LogFormatError("expected an object")
        timestamp = raw.get("timestamp")
        if not isinstance(timestamp, str):
            raise LogFormatError("missing timestamp")
        try:
            parsed = datetime.fromisoformat(timestamp.replace("Z", "+00:00"))
        except ValueError as error:
            raise LogFormatError("invalid timestamp") from error
        level = raw.get("level")
        if not isinstance(level, str) or level.upper() not in LEVEL_RANK:
            raise LogFormatError("unknown level")
        service = raw.get("service")
        if not isinstance(service, str) or not service.strip():
            raise LogFormatError("missing service")
        message = raw.get("message")
        if not isinstance(message, str):
            raise LogFormatError("missing message")
        duration = raw.get("duration_ms")
        if duration is not None and (
            type(duration) not in (int, float)
            or duration < 0
            or not math.isfinite(duration)
        ):
            raise LogFormatError("invalid duration")
        return cls(parsed, level.upper(), service.strip(), message, duration)


@dataclass
class ServiceStats:
    """Counts and latency totals for one service."""

    count: int = 0
    errors: int = 0
    timed: int = 0
    total_ms: float = 0.0
    longest_ms: float | None = None

    def add(self, entry: Entry) -> None:
        self.count += 1
        if LEVEL_RANK[entry.level] >= LEVEL_RANK["ERROR"]:
            self.errors += 1
        if entry.duration_ms is not None:
            self.timed += 1
            self.total_ms += entry.duration_ms
            if self.longest_ms is None or entry.duration_ms > self.longest_ms:
                self.longest_ms = entry.duration_ms

    @property
    def average_ms(self) -> float | None:
        return round(self.total_ms / self.timed, 2) if self.timed else None

    def as_dict(self) -> dict:
        return {
            "count": self.count,
            "errors": self.errors,
            "timed": self.timed,
            "average_ms": self.average_ms,
            "longest_ms": self.longest_ms,
        }


@dataclass
class Summary:
    """Accumulate report totals without retaining the original records."""

    levels: Counter = field(default_factory=Counter)
    services: dict[str, ServiceStats] = field(default_factory=dict)
    days: Counter = field(default_factory=Counter)

    def add(self, entry: Entry) -> None:
        self.levels[entry.level] += 1
        self.days[entry.timestamp.date().isoformat()] += 1
        self.services.setdefault(entry.service, ServiceStats()).add(entry)

    @property
    def total(self) -> int:
        return sum(self.levels.values())

    @property
    def errors(self) -> int:
        return self.levels["ERROR"] + self.levels["CRITICAL"]

    def as_dict(self) -> dict:
        return {
            "total": self.total,
            "errors": self.errors,
            "levels": {level: self.levels[level] for level in LEVELS},
            "days": dict(sorted(self.days.items())),
            "services": {name: stats.as_dict()
                         for name, stats in sorted(self.services.items())},
        }


def read_entries(stream: TextIO, source: str) -> Iterator[Entry]:
    """Read one stream and attach the filename and line to format errors."""
    for number, line in enumerate(stream, 1):
        if line.strip():
            try:
                yield Entry.parse(line)
            except LogFormatError as error:
                raise LogFormatError(f"{source}:{number}: {error}") from error


def summarize(entries: Iterable[Entry], minimum: str = "DEBUG",
              services: Iterable[str] = ()) -> Summary:
    """Collect statistics for entries matching the selected level and services."""
    selected = set(services)
    threshold = LEVEL_RANK[minimum]
    summary = Summary()
    for entry in entries:
        if LEVEL_RANK[entry.level] < threshold:
            continue
        if selected and entry.service not in selected:
            continue
        summary.add(entry)
    return summary


def format_text(summary: Summary) -> str:
    """Render a compact report suitable for the job service runbook."""
    lines = [
        f"Entries: {summary.total}",
        f"Errors: {summary.errors}",
        "Levels:",
    ]
    lines.extend(f"  {level}: {summary.levels[level]}" for level in LEVELS)
    if summary.days:
        lines.append("Days:")
        lines.extend(f"  {day}: {count}" for day, count in sorted(summary.days.items()))
    if summary.services:
        lines.append("Services:")
        for name, stats in sorted(summary.services.items()):
            line = f"  {name}: {stats.count} entries, {stats.errors} errors"
            if stats.average_ms is not None:
                line += f", {stats.average_ms:g} ms average"
            lines.append(line)
    return "\n".join(lines)


def format_json(summary: Summary) -> str:
    """Render the same aggregates for consumption by other scripts."""
    return json.dumps(summary.as_dict(), indent=2)


def input_entries(paths: Iterable[str], stdin: TextIO) -> Iterator[Entry]:
    """Read files in argument order or use standard input for a dash."""
    for filename in paths:
        if filename == "-":
            yield from read_entries(stdin, "<stdin>")
        else:
            with Path(filename).open(encoding="utf-8") as stream:
                yield from read_entries(stream, filename)


def parse_date(value: str) -> date:
    """Parse a calendar date in the command's documented format."""
    if re.fullmatch(r"[0-9]{4}-[0-9]{2}-[0-9]{2}", value):
        try:
            return date.fromisoformat(value)
        except ValueError:
            pass
    raise argparse.ArgumentTypeError("expected a valid date in YYYY-MM-DD format")


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="Summarize job service logs.")
    parser.add_argument("files", nargs="*", metavar="FILE",
                        help="JSON lines files (default: standard input)")
    parser.add_argument("--level", choices=LEVELS, type=str.upper, default="DEBUG",
                        help="minimum severity (default: DEBUG)")
    parser.add_argument("--service", action="append", default=[], metavar="NAME",
                        help="restrict to a service (may be repeated)")
    parser.add_argument("--since", type=parse_date, metavar="DATE",
                        help="include entries on or after this date (YYYY-MM-DD)")
    parser.add_argument("--format", choices=("text", "json"), default="text",
                        help="report format (default: text)")
    return parser


def main(argv: list[str] | None = None, *, stdin: TextIO | None = None,
         stdout: TextIO | None = None, stderr: TextIO | None = None) -> int:
    """Run the command with optional injected streams for callers and tests."""
    parser = build_parser()
    args = parser.parse_args(argv)
    stdin = sys.stdin if stdin is None else stdin
    stdout = sys.stdout if stdout is None else stdout
    stderr = sys.stderr if stderr is None else stderr
    paths = args.files or ["-"]
    if paths.count("-") > 1:
        parser.error("standard input may only be read once")
    try:
        entries = input_entries(paths, stdin)
        if args.since is not None:
            entries = (entry for entry in entries if entry.timestamp.date() >= args.since)
        report = summarize(entries, args.level, args.service)
    except (OSError, UnicodeError, LogFormatError) as error:
        print(f"log_summary: {error}", file=stderr)
        return 1
    renderer = format_json if args.format == "json" else format_text
    print(renderer(report), file=stdout)
    return 0


if __name__ == "__main__":
    sys.exit(main())
