"""Admissions desk workflow and printable booking documents."""

import csv
import io
from collections import Counter
from dataclasses import dataclass
from datetime import date

from booking import BookingBook, Draft, Reservation
from rates import Quote, QuoteEngine, Tariff

TICKET_LABELS = {"adult": "Adult", "youth": "Youth", "member": "Member"}


def money(cents: int) -> str:
    """Display integer cents as US currency."""
    prefix = "-" if cents < 0 else ""
    dollars, remainder = divmod(abs(cents), 100)
    return f"{prefix}${dollars:,}.{remainder:02}"


@dataclass(frozen=True)
class Preview:
    """The current booking selection and the quoted amount."""

    number: str
    visit_code: str
    day: date
    seats_left: int
    quote: Quote

    def as_dict(self) -> dict:
        return {
            "number": self.number,
            "visit_code": self.visit_code,
            "day": self.day.isoformat(),
            "seats_left": self.seats_left,
            "quote": self.quote.as_dict(),
        }


def format_preview(preview: Preview) -> str:
    """Render a draft quote for the visitor to approve at the desk."""
    quote = preview.quote
    lines = [
        f"Quote {preview.number}",
        f"Visit {preview.visit_code} on {preview.day.isoformat()}",
    ]
    for line in quote.lines:
        label = TICKET_LABELS[line.kind]
        lines.append(f"{label} x {line.count}: {money(line.subtotal)}")
    if quote.discount_cents:
        lines.append(f"{quote.discount_label}: {money(-quote.discount_cents)}")
    if quote.facility_cents:
        lines.append(f"Facility charge: {money(quote.facility_cents)}")
    if quote.booking_cents:
        lines.append(f"Booking fee: {money(quote.booking_cents)}")
    lines.append(f"Total: {money(quote.total_cents)}")
    if preview.seats_left < quote.headcount:
        lines.append("There are too few seats left to confirm this booking.")
    return "\n".join(lines) + "\n"


def format_confirmation(booking: Reservation) -> str:
    """Print an admission slip for a confirmed booking."""
    lines = [
        f"Admission {booking.number}",
        f"Visit {booking.visit.code} on {booking.visit.day.isoformat()}",
    ]
    lines.extend(f"{TICKET_LABELS[group.kind]}: {group.count}" for group in booking.groups)
    lines.append(f"Paid: {money(booking.total_cents)}")
    return "\n".join(lines) + "\n"


@dataclass(frozen=True)
class ClosingTotals:
    """Confirmed admissions and revenue by channel for the daily register."""

    day: date
    reservations: int
    admissions: int
    revenue_cents: int
    revenue_by_channel: tuple[tuple[str, int], ...]

    def as_csv(self) -> str:
        stream = io.StringIO(newline="")
        writer = csv.writer(stream, lineterminator="\n")
        writer.writerow(("date", "channel", "revenue_cents"))
        for channel, revenue in self.revenue_by_channel:
            writer.writerow((self.day.isoformat(), channel, revenue))
        return stream.getvalue()


class AdmissionDesk:
    """Coordinate draft edits, quotes and confirmations for desk operators."""

    def __init__(self, book: BookingBook, engine: QuoteEngine | None = None):
        self.book = book
        self.engine = QuoteEngine() if engine is None else engine

    def open_booking(self, number: str, visit_code: str, *, channel: str = "desk") -> Draft:
        return self.book.start(number, visit_code, channel)

    def set_tickets(self, number: str, kind: str, count: int) -> None:
        self.book.draft(number).change_count(kind, count)

    def set_voucher(self, number: str, voucher: str) -> None:
        self.book.draft(number).set_voucher(voucher)

    def move_booking(self, number: str, visit_code: str) -> None:
        self.book.draft(number).move_to(self.book.visit(visit_code))

    def abandon_booking(self, number: str) -> bool:
        return self.book.abandon(number)

    def revise_tariff(self, tariff: Tariff) -> None:
        self.engine.set_tariff(tariff)

    def preview(self, number: str) -> Preview:
        draft = self.book.draft(number)
        visit = draft.visit
        return Preview(draft.number, visit.code, visit.day,
                       self.book.seats_left(visit.code), self.engine.quote(draft))

    def print_preview(self, number: str) -> str:
        return format_preview(self.preview(number))

    def confirm(self, number: str, *, approved_cents: int | None = None) -> Reservation:
        """Confirm a booking after optionally verifying the amount approved."""
        draft = self.book.draft(number)
        total = self.engine.quote(draft).total_cents
        if approved_cents is not None and approved_cents != total:
            raise ValueError("Approved amount differs from the booking total")
        return self.book.confirm(number, total)

    def cancel(self, number: str) -> Reservation:
        return self.book.cancel(number)

    def closing_totals(self, day: date) -> ClosingTotals:
        """Reconcile bookings whose visit occurs on the chosen day."""
        records = [entry for entry in self.book.reservations() if entry.visit.day == day]
        channels = Counter()
        for entry in records:
            channels[entry.channel] += entry.total_cents
        return ClosingTotals(
            day, len(records), sum(item.headcount for item in records),
            sum(channels.values()), tuple(sorted(channels.items())),
        )

    def manifest_csv(self, visit_code: str) -> str:
        """Produce an admissions manifest for the door team."""
        visit = self.book.visit(visit_code)
        stream = io.StringIO(newline="")
        writer = csv.writer(stream, lineterminator="\n")
        writer.writerow(("visit", "booking", "adult", "youth", "member", "total"))
        for booking in self.book.reservations(visit.code):
            counts = {group.kind: group.count for group in booking.groups}
            writer.writerow((
                visit.code, booking.number, counts.get("adult", 0),
                counts.get("youth", 0), counts.get("member", 0), booking.headcount,
            ))
        return stream.getvalue()
