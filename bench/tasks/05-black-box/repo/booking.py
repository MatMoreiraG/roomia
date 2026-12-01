"""Domain models and in-memory storage for museum visit bookings."""

from dataclasses import dataclass, field
from datetime import date
from typing import Iterable

TICKET_KINDS = ("adult", "youth", "member")
CHANNELS = ("desk", "online", "partner")


def normalized_code(text: str) -> str:
    """Normalize a staff-entered identifier for a lookup."""
    return text.strip().upper()


@dataclass(frozen=True)
class TicketGroup:
    """A positive number of tickets at the same admission rate."""

    kind: str
    count: int

    def __post_init__(self):
        if self.kind not in TICKET_KINDS:
            raise ValueError(f"Unknown ticket kind: {self.kind}")
        if type(self.count) is not int or self.count < 1:
            raise ValueError("Ticket count must be a positive integer")


@dataclass(frozen=True)
class Visit:
    """A published visit with a date and a finite admission capacity."""

    code: str
    day: date
    capacity: int
    special: bool = False

    def __post_init__(self):
        code = normalized_code(self.code)
        if not code:
            raise ValueError("Visit code is required")
        if self.capacity < 1:
            raise ValueError("Capacity must be positive")
        object.__setattr__(self, "code", code)


@dataclass(eq=False)
class Draft:
    """The editable booking kept open by the admissions desk."""

    number: str
    visit: Visit
    channel: str = "desk"
    voucher: str = ""
    groups: list[TicketGroup] = field(default_factory=list)

    def __post_init__(self):
        if self.channel not in CHANNELS:
            raise ValueError(f"Unknown channel: {self.channel}")
        self.voucher = normalized_code(self.voucher)
        self.replace_groups(self.groups)

    @property
    def headcount(self) -> int:
        return sum(group.count for group in self.groups)

    def count(self, kind: str) -> int:
        """Count tickets of one kind in the current draft."""
        if kind not in TICKET_KINDS:
            raise ValueError(f"Unknown ticket kind: {kind}")
        return sum(group.count for group in self.groups if group.kind == kind)

    def replace_groups(self, groups: Iterable[TicketGroup]) -> None:
        """Replace the draft's ticket selections as one edit."""
        counts = dict.fromkeys(TICKET_KINDS, 0)
        for group in groups:
            counts[group.kind] += group.count
        if sum(counts.values()) > self.visit.capacity:
            raise ValueError("Draft exceeds visit capacity")
        self.groups = [TicketGroup(kind, count) for kind, count in counts.items() if count]

    def change_count(self, kind: str, count: int) -> None:
        """Edit one ticket count. A count of zero removes that ticket kind."""
        if kind not in TICKET_KINDS or type(count) is not int or count < 0:
            raise ValueError("Invalid ticket kind or count")
        groups = [group for group in self.groups if group.kind != kind]
        if count:
            groups.append(TicketGroup(kind, count))
        self.replace_groups(groups)

    def set_voucher(self, code: str) -> None:
        self.voucher = normalized_code(code)

    def move_to(self, visit: Visit) -> None:
        if self.headcount > visit.capacity:
            raise ValueError("Draft exceeds visit capacity")
        self.visit = visit


@dataclass(frozen=True)
class Reservation:
    """An immutable admission record issued when a draft is confirmed."""

    number: str
    visit: Visit
    groups: tuple[TicketGroup, ...]
    channel: str
    voucher: str
    total_cents: int

    @property
    def headcount(self) -> int:
        return sum(group.count for group in self.groups)


class BookingBook:
    """Store visits, editable drafts and confirmed admissions by number."""

    def __init__(self, visits: Iterable[Visit] = ()):
        self._visits: dict[str, Visit] = {}
        self._drafts: dict[str, Draft] = {}
        self._reservations: dict[str, Reservation] = {}
        for visit in visits:
            self.publish(visit)

    def publish(self, visit: Visit) -> None:
        if visit.code in self._visits:
            raise ValueError(f"Visit already published: {visit.code}")
        self._visits[visit.code] = visit

    def visit(self, code: str) -> Visit:
        return self._visits[normalized_code(code)]

    def visits(self, first: date | None = None) -> tuple[Visit, ...]:
        """List published visits in calendar order."""
        visits = (visit for visit in self._visits.values()
                  if first is None or visit.day >= first)
        return tuple(sorted(visits, key=lambda visit: (visit.day, visit.code)))

    def start(self, number: str, visit_code: str, channel: str) -> Draft:
        number = normalized_code(number)
        if not number:
            raise ValueError("Booking number is required")
        if number in self._drafts or number in self._reservations:
            raise ValueError(f"Booking already exists: {number}")
        draft = Draft(number, self.visit(visit_code), channel)
        self._drafts[number] = draft
        return draft

    def draft(self, number: str) -> Draft:
        return self._drafts[normalized_code(number)]

    def abandon(self, number: str) -> bool:
        return self._drafts.pop(normalized_code(number), None) is not None

    def reservations(self, visit_code: str | None = None) -> tuple[Reservation, ...]:
        """List confirmed bookings, optionally for just one visit."""
        code = normalized_code(visit_code) if visit_code is not None else None
        return tuple(
            booking for _, booking in sorted(self._reservations.items())
            if code is None or booking.visit.code == code
        )

    def seats_left(self, visit_code: str) -> int:
        visit = self.visit(visit_code)
        return visit.capacity - sum(item.headcount for item in self.reservations(visit_code))

    def confirm(self, number: str, total_cents: int) -> Reservation:
        draft = self.draft(number)
        if draft.headcount == 0:
            raise ValueError("A booking must contain tickets")
        if self.seats_left(draft.visit.code) < draft.headcount:
            raise ValueError("Visit does not have enough seats")
        booking = Reservation(draft.number, draft.visit, tuple(draft.groups),
                              draft.channel, draft.voucher, total_cents)
        self._reservations[booking.number] = booking
        del self._drafts[booking.number]
        return booking

    def cancel(self, number: str) -> Reservation:
        """Remove an admission record and release its seats."""
        return self._reservations.pop(normalized_code(number))
