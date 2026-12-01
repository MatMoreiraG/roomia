"""Load, save and format roster data for volunteer coordinators."""

import csv
import io
import json
from collections import Counter
from datetime import date
from pathlib import Path

from roster_book import Roster
from roster_models import Assignment, RosterError, Shift, Volunteer

FORMAT_VERSION = 1


def to_json(roster: Roster) -> str:
    """Serialize the roster as a stable, human-readable snapshot."""
    payload = {
        "version": FORMAT_VERSION,
        "volunteers": [person.as_dict() for person in roster.volunteers()],
        "shifts": [shift.as_dict() for shift in roster.shifts()],
        "assignments": [item.as_dict() for item in roster.assignments()],
    }
    return json.dumps(payload, indent=2, ensure_ascii=False) + "\n"


def from_json(text: str) -> Roster:
    """Load a versioned roster snapshot."""
    try:
        data = json.loads(text)
        if not isinstance(data, dict) or data.get("version") != FORMAT_VERSION:
            raise RosterError("Unsupported roster snapshot version")
        roster = Roster()
        for row in data["volunteers"]:
            roster.register(Volunteer.from_dict(row))
        for row in data["shifts"]:
            roster.add_shift(Shift.from_dict(row))
        for row in data["assignments"]:
            roster.restore(Assignment.from_dict(row))
        return roster
    except RosterError:
        raise
    except (KeyError, TypeError, ValueError, AttributeError) as error:
        raise RosterError(f"Invalid roster snapshot: {error}") from error


def load(path: str | Path) -> Roster:
    """Read a UTF-8 roster snapshot."""
    return from_json(Path(path).read_text(encoding="utf-8"))


def save(roster: Roster, path: str | Path) -> None:
    """Write a UTF-8 roster snapshot."""
    Path(path).write_text(to_json(roster), encoding="utf-8")


def _names(roster: Roster, shift: Shift) -> list[str]:
    return [
        roster.volunteer(item.volunteer_code).name
        for item in roster.assignments(shift=shift.code)
    ]


def daily_sheet(roster: Roster, day: date) -> str:
    """Render a daily sign-in sheet for printing."""
    lines = [f"Volunteer roster for {day.isoformat()}"]
    shifts = roster.shifts(first=day, last=day)
    if not shifts:
        lines.append("No shifts scheduled.")
    for shift in shifts:
        names = _names(roster, shift)
        label = f"{shift.start:%H:%M}–{shift.end:%H:%M} {shift.location} / {shift.role}"
        lines.append(f"{label}: {', '.join(names) or 'Unassigned'}")
        remaining = roster.remaining(shift.code)
        if remaining:
            lines.append(f"  Open places: {remaining}")
    return "\n".join(lines) + "\n"


def coverage_csv(roster: Roster, *, first: date | None = None,
                 last: date | None = None) -> str:
    """Export ordered coverage rows for the coordinator's spreadsheet."""
    stream = io.StringIO(newline="")
    writer = csv.writer(stream, lineterminator="\n")
    writer.writerow(("date", "start", "end", "location", "role", "places", "filled"))
    for shift in roster.shifts(first=first, last=last):
        writer.writerow((
            shift.day.isoformat(),
            shift.start.strftime("%H:%M"),
            shift.end.strftime("%H:%M"),
            shift.location,
            shift.role,
            shift.capacity,
            shift.capacity - roster.remaining(shift.code),
        ))
    return stream.getvalue()


def open_by_role(roster: Roster, first: date, last: date) -> dict[str, int]:
    """Count unscheduled places by role for an outreach email."""
    totals: Counter = Counter()
    for shift in roster.shifts(first=first, last=last):
        remaining = roster.remaining(shift.code)
        if remaining:
            totals[shift.role] += remaining
    return dict(sorted(totals.items()))


def volunteer_totals(roster: Roster) -> str:
    """Format the assigned hours and minutes for each registration."""
    lines = []
    for person in roster.volunteers():
        hours, minutes = divmod(roster.minutes(person.code), 60)
        lines.append(f"{person.code} {person.name}: {hours}:{minutes:02}")
    return "\n".join(lines) + ("\n" if lines else "")
