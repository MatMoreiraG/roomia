"""Schedule volunteer shifts and generate coordinator reports."""

import csv
import io
import json
from collections import Counter
from dataclasses import dataclass, replace
from datetime import date, datetime, time
from pathlib import Path

__all__ = [
    "Assignment", "FORMAT_VERSION", "Roster", "RosterError", "Shift", "Volunteer",
    "coverage_csv", "daily_sheet", "from_json", "load", "open_by_role", "save",
    "to_json", "volunteer_totals",
]


@dataclass(frozen=True)
class Volunteer:
    """A registered volunteer and the roles they can cover."""

    code: str
    name: str
    roles: frozenset[str]
    active: bool = True

    def __post_init__(self):
        if not self.code.strip():
            raise ValueError("Volunteer code is required")
        if not self.name.strip():
            raise ValueError("Volunteer name is required")
        if any(not role.strip() for role in self.roles):
            raise ValueError("Role names cannot be blank")

    def can_cover(self, role: str) -> bool:
        """Check eligibility under the current registration."""
        return self.active and role in self.roles

    def as_dict(self) -> dict:
        return {
            "code": self.code,
            "name": self.name,
            "roles": sorted(self.roles),
            "active": self.active,
        }

    @classmethod
    def from_dict(cls, row: dict) -> "Volunteer":
        return cls(
            code=row["code"],
            name=row["name"],
            roles=frozenset(row["roles"]),
            active=row.get("active", True),
        )


@dataclass(frozen=True)
class Shift:
    """One location and role at a fixed time on a single day."""

    code: str
    day: date
    start: time
    end: time
    role: str
    location: str
    capacity: int = 1

    def __post_init__(self):
        if not all(value.strip() for value in (self.code, self.role, self.location)):
            raise ValueError("Shift code, role and location are required")
        if self.start.tzinfo is not None or self.end.tzinfo is not None:
            raise ValueError("Use local times for shifts")
        if self.start >= self.end:
            raise ValueError("A shift must finish after it starts")
        if self.capacity <= 0:
            raise ValueError("Shift capacity must be positive")

    @property
    def minutes(self) -> int:
        start = datetime.combine(self.day, self.start)
        end = datetime.combine(self.day, self.end)
        return int((end - start).total_seconds() // 60)

    def overlaps(self, other: "Shift") -> bool:
        return self.day == other.day and self.start < other.end and other.start < self.end

    def sort_key(self) -> tuple:
        return self.day, self.start, self.code

    def as_dict(self) -> dict:
        return {
            "code": self.code,
            "day": self.day.isoformat(),
            "start": self.start.isoformat(),
            "end": self.end.isoformat(),
            "role": self.role,
            "location": self.location,
            "capacity": self.capacity,
        }

    @classmethod
    def from_dict(cls, row: dict) -> "Shift":
        return cls(
            code=row["code"],
            day=date.fromisoformat(row["day"]),
            start=time.fromisoformat(row["start"]),
            end=time.fromisoformat(row["end"]),
            role=row["role"],
            location=row["location"],
            capacity=row.get("capacity", 1),
        )


@dataclass(frozen=True, order=True)
class Assignment:
    """A volunteer's confirmed place on a shift."""

    shift_code: str
    volunteer_code: str

    def as_dict(self) -> dict:
        return {"shift": self.shift_code, "volunteer": self.volunteer_code}

    @classmethod
    def from_dict(cls, row: dict) -> "Assignment":
        return cls(row["shift"], row["volunteer"])


class RosterError(ValueError):
    """A requested roster change conflicts with the scheduling rules."""


class Roster:
    """An in-memory roster for a single community center."""

    def __init__(self) -> None:
        self._volunteers: dict[str, Volunteer] = {}
        self._shifts: dict[str, Shift] = {}
        self._assignments: set[Assignment] = set()

    def register(self, volunteer: Volunteer) -> None:
        """Add one volunteer. Registration codes are permanent."""
        if volunteer.code in self._volunteers:
            raise RosterError(f"Volunteer {volunteer.code} already exists")
        self._volunteers[volunteer.code] = volunteer

    def add_shift(self, shift: Shift) -> None:
        """Add an opening to the schedule."""
        if shift.code in self._shifts:
            raise RosterError(f"Shift {shift.code} already exists")
        self._shifts[shift.code] = shift

    def volunteer(self, code: str) -> Volunteer:
        """Find a volunteer by registration code."""
        try:
            return self._volunteers[code]
        except KeyError:
            raise RosterError(f"Unknown volunteer {code}") from None

    def shift(self, code: str) -> Shift:
        """Find a shift by its schedule code."""
        try:
            return self._shifts[code]
        except KeyError:
            raise RosterError(f"Unknown shift {code}") from None

    def set_active(self, code: str, active: bool) -> Volunteer:
        """Change eligibility for new assignments while retaining past records."""
        volunteer = replace(self.volunteer(code), active=active)
        self._volunteers[code] = volunteer
        return volunteer

    def volunteers(self, role: str | None = None) -> tuple[Volunteer, ...]:
        """List registrations in code order, optionally by eligible role."""
        matches = (person for person in self._volunteers.values()
                   if role is None or person.can_cover(role))
        return tuple(sorted(matches, key=lambda person: person.code))

    def shifts(self, *, first: date | None = None, last: date | None = None,
               location: str | None = None) -> tuple[Shift, ...]:
        """List shifts in calendar order with inclusive date bounds."""
        if first is not None and last is not None and first > last:
            raise RosterError("Invalid date range")
        matches = (
            shift for shift in self._shifts.values()
            if (first is None or shift.day >= first)
            and (last is None or shift.day <= last)
            and (location is None or shift.location == location)
        )
        return tuple(sorted(matches, key=Shift.sort_key))

    def assignments(self, *, shift: str | None = None,
                    volunteer: str | None = None) -> tuple[Assignment, ...]:
        """List confirmations in shift-code then volunteer-code order."""
        return tuple(sorted(
            item for item in self._assignments
            if (shift is None or item.shift_code == shift)
            and (volunteer is None or item.volunteer_code == volunteer)
        ))

    def remaining(self, shift_code: str) -> int:
        """Return open places for a shift."""
        shift = self.shift(shift_code)
        return shift.capacity - len(self.assignments(shift=shift_code))

    def _check_assignment(self, shift: Shift, person: Volunteer) -> None:
        if not person.can_cover(shift.role):
            raise RosterError(f"{person.code} is ineligible for {shift.role}")
        if self.remaining(shift.code) <= 0:
            raise RosterError(f"Shift {shift.code} is full")
        for item in self.assignments(volunteer=person.code):
            if shift.overlaps(self.shift(item.shift_code)):
                raise RosterError(f"Shift {shift.code} overlaps {item.shift_code}")

    def assign(self, shift_code: str, volunteer_code: str) -> Assignment:
        """Confirm a place. Repeating an existing confirmation is harmless."""
        shift = self.shift(shift_code)
        person = self.volunteer(volunteer_code)
        assignment = Assignment(shift_code, volunteer_code)
        if assignment not in self._assignments:
            self._check_assignment(shift, person)
            self._assignments.add(assignment)
        return assignment

    def restore(self, assignment: Assignment) -> None:
        """Restore a confirmation from a saved roster."""
        self.volunteer(assignment.volunteer_code)
        if self.remaining(assignment.shift_code) <= 0:
            raise RosterError(f"Shift {assignment.shift_code} is full")
        self._assignments.add(assignment)

    def withdraw(self, shift_code: str, volunteer_code: str) -> bool:
        """Remove a confirmation and say whether it existed."""
        item = Assignment(shift_code, volunteer_code)
        if item not in self._assignments:
            return False
        self._assignments.remove(item)
        return True

    def cancel(self, shift_code: str) -> tuple[Assignment, ...]:
        """Remove a shift and return the confirmations to notify."""
        self.shift(shift_code)
        affected = self.assignments(shift=shift_code)
        self._assignments.difference_update(affected)
        del self._shifts[shift_code]
        return affected

    def candidates(self, shift_code: str) -> tuple[Volunteer, ...]:
        """Return eligible volunteers with a free calendar for the shift."""
        shift = self.shift(shift_code)
        people = []
        confirmed = {item.volunteer_code for item in self.assignments(shift=shift_code)}
        for person in self.volunteers(shift.role):
            if person.code in confirmed:
                continue
            try:
                self._check_assignment(shift, person)
            except RosterError:
                continue
            people.append(person)
        return tuple(people)

    def minutes(self, volunteer_code: str, day: date | None = None) -> int:
        """Total the assigned minutes for a volunteer, optionally for one day."""
        self.volunteer(volunteer_code)
        shifts = (self.shift(item.shift_code)
                  for item in self.assignments(volunteer=volunteer_code))
        return sum(shift.minutes for shift in shifts if day is None or day == shift.day)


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
