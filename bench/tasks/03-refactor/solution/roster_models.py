"""Domain records for the community center's volunteer roster."""

from dataclasses import dataclass
from datetime import date, datetime, time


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
