"""Plan collection appointments for a small neighborhood bookshop."""

from dataclasses import dataclass
from datetime import date, time, timedelta
from typing import Iterator

MINUTES_PER_DAY = 24 * 60
WEEKDAYS = ("Monday", "Tuesday", "Wednesday", "Thursday", "Friday",
            "Saturday", "Sunday")


def minute_of_day(value: time) -> int:
    """Convert a local store time to a whole minute."""
    if value.second or value.microsecond or value.tzinfo is not None:
        raise ValueError("Use a local time with minute precision")
    return value.hour * 60 + value.minute


def as_time(minute: int) -> time:
    """Convert a minute offset to a local store time."""
    if not 0 <= minute < MINUTES_PER_DAY:
        raise ValueError("Minute is outside the day")
    return time(minute // 60, minute % 60)


@dataclass(frozen=True)
class Period:
    """A half-open opening or reservation period on a single day."""

    start: int
    end: int

    def __post_init__(self):
        if not 0 <= self.start < self.end <= MINUTES_PER_DAY:
            raise ValueError("Invalid period")

    @classmethod
    def from_times(cls, start: time, end: time) -> "Period":
        return cls(minute_of_day(start), minute_of_day(end))

    def overlaps(self, other: "Period") -> bool:
        return self.start < other.end and other.start < self.end

    @property
    def duration(self) -> int:
        return self.end - self.start


@dataclass(frozen=True)
class Pickup:
    """An existing reservation identified by the customer's order number."""

    day: date
    period: Period
    order_number: str


class PickupPlanner:
    """Manage weekly shop hours, holiday closures and existing pickups."""

    def __init__(self, hours: dict[int, Period], *, interval: int = 15):
        if interval <= 0:
            raise ValueError("Interval must be positive")
        if any(day not in range(len(WEEKDAYS)) for day in hours):
            raise ValueError("Invalid weekday")
        self.hours = dict(hours)
        self.interval = interval
        self._closed: set[date] = set()
        self._pickups: dict[str, Pickup] = {}

    def close(self, day: date) -> None:
        """Suspend new bookings for a date without deleting reservations."""
        self._closed.add(day)

    def reopen(self, day: date) -> None:
        """Remove a holiday override and restore the normal weekly hours."""
        self._closed.discard(day)

    def opening_period(self, day: date) -> Period | None:
        if day in self._closed:
            return None
        return self.hours.get(day.weekday())

    def reservations(self, day: date) -> tuple[Pickup, ...]:
        entries = (pickup for pickup in self._pickups.values() if pickup.day == day)
        return tuple(sorted(entries, key=lambda pickup: pickup.period.start))

    def slots(self, day: date, duration: int) -> tuple[time, ...]:
        """Return available start times for a pickup of the given length."""
        if duration <= 0:
            raise ValueError("Pickup duration must be positive")
        hours = self.opening_period(day)
        if hours is None:
            return ()
        taken = self.reservations(day)
        available = []
        for start in range(hours.start, hours.end - duration + 1, self.interval):
            candidate = Period(start, start + duration)
            if all(not candidate.overlaps(pickup.period) for pickup in taken):
                available.append(as_time(start))
        return tuple(available)

    def reserve(self, day: date, start: time, duration: int, order_number: str) -> Pickup:
        """Book one offered start time for an order."""
        if order_number in self._pickups:
            raise ValueError("Order already has a pickup")
        if start not in self.slots(day, duration):
            raise ValueError("Pickup slot is unavailable")
        minute = minute_of_day(start)
        pickup = Pickup(day, Period(minute, minute + duration), order_number)
        self._pickups[order_number] = pickup
        return pickup

    def cancel(self, order_number: str) -> Pickup | None:
        return self._pickups.pop(order_number, None)

    def upcoming(self, first: date, days: int, duration: int) -> Iterator[tuple[date, time]]:
        """Yield available appointments in chronological order."""
        if days < 0:
            raise ValueError("Day count must be nonnegative")
        for offset in range(days):
            day = first + timedelta(days=offset)
            for start in self.slots(day, duration):
                yield day, start

    def schedule_for_week(self, first: date) -> dict[date, tuple[Pickup, ...]]:
        """Return existing pickups grouped by date for the counter staff."""
        return {
            first + timedelta(days=offset): self.reservations(first + timedelta(days=offset))
            for offset in range(7)
        }


def format_pickup(pickup: Pickup) -> str:
    """Format a receipt line without relying on locale-specific weekdays."""
    day = pickup.day
    start = as_time(pickup.period.start)
    return f"{pickup.order_number} · {WEEKDAYS[day.weekday()]} {day.isoformat()} {start:%H:%M}"


def weekday_hours(start: time, end: time) -> dict[int, Period]:
    """Build opening hours for a shop open Monday through Friday."""
    period = Period.from_times(start, end)
    return dict.fromkeys(range(5), period)
