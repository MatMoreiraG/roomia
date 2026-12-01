"""Museum admission tariffs, concessions and quote calculations.

All values use integer cents. The tariff first computes admission, applies the
best eligible promotion, then adds the per-ticket facility charge and the
channel's fixed booking fee.
"""

from dataclasses import dataclass

from booking import CHANNELS, TICKET_KINDS, Draft, TicketGroup


def percent_of(cents: int, percent: int) -> int:
    """Round a percentage of a nonnegative cent amount to the nearest cent."""
    return (cents * percent + 50) // 100


@dataclass(frozen=True)
class Promotion:
    """A voucher available for one or more channels."""

    code: str
    percent: int
    channels: tuple[str, ...] = CHANNELS
    minimum_tickets: int = 1
    special_allowed: bool = True

    def __post_init__(self):
        if not self.code or not 1 <= self.percent <= 100:
            raise ValueError("Invalid promotion code or percentage")
        if not self.channels or any(channel not in CHANNELS for channel in self.channels):
            raise ValueError("Invalid promotion channels")
        if self.minimum_tickets < 1:
            raise ValueError("Invalid promotion minimum")

    def applies_to(self, draft: Draft) -> bool:
        return (draft.channel in self.channels
                and draft.headcount >= self.minimum_tickets
                and (self.special_allowed or not draft.visit.special))


@dataclass(frozen=True)
class Tariff:
    """The current admission price and fee schedule."""

    adult: int = 1200
    youth: int = 600
    member: int = 0
    special_surcharge: int = 400
    facility_fee: int = 125
    online_fee: int = 200
    partner_fee: int = 0
    group_minimum: int = 6
    group_percent: int = 10
    promotions: tuple[Promotion, ...] = (
        Promotion("FRIENDS15", 15, minimum_tickets=2),
        Promotion("WEB5", 5, ("online",), special_allowed=False),
    )

    def __post_init__(self):
        amounts = (self.adult, self.youth, self.member, self.special_surcharge,
                   self.facility_fee, self.online_fee, self.partner_fee)
        if any(type(amount) is not int or amount < 0 for amount in amounts):
            raise ValueError("Tariff prices must be nonnegative integer cents")
        if self.group_minimum < 1 or not 0 <= self.group_percent <= 100:
            raise ValueError("Invalid group discount")
        if len({item.code for item in self.promotions}) != len(self.promotions):
            raise ValueError("Duplicate promotion code")

    def unit_price(self, kind: str, *, special: bool) -> int:
        if kind not in TICKET_KINDS:
            raise ValueError(f"Unknown ticket kind: {kind}")
        price = getattr(self, kind)
        if special and kind != "member":
            price += self.special_surcharge
        return price

    def booking_fee(self, channel: str) -> int:
        return {"desk": 0, "online": self.online_fee,
                "partner": self.partner_fee}[channel]

    def promotion(self, code: str) -> Promotion | None:
        return next((item for item in self.promotions if item.code == code), None)


@dataclass(frozen=True)
class QuoteLine:
    """A priced ticket group as shown on the admissions receipt."""

    kind: str
    count: int
    unit_cents: int

    @property
    def subtotal(self) -> int:
        return self.count * self.unit_cents


@dataclass(frozen=True)
class Quote:
    """An immutable price breakdown for one state of a booking draft."""

    lines: tuple[QuoteLine, ...]
    discount_cents: int
    discount_label: str
    facility_cents: int
    booking_cents: int

    @property
    def admission_cents(self) -> int:
        return sum(line.subtotal for line in self.lines)

    @property
    def total_cents(self) -> int:
        return (self.admission_cents - self.discount_cents
                + self.facility_cents + self.booking_cents)

    @property
    def headcount(self) -> int:
        return sum(line.count for line in self.lines)

    def as_dict(self) -> dict:
        """Return a structured view suitable for the ticket desk client."""
        return {
            "lines": [
                {"kind": line.kind, "count": line.count,
                 "unit_cents": line.unit_cents, "subtotal": line.subtotal}
                for line in self.lines
            ],
            "headcount": self.headcount,
            "admission_cents": self.admission_cents,
            "discount_cents": self.discount_cents,
            "discount_label": self.discount_label,
            "facility_cents": self.facility_cents,
            "booking_cents": self.booking_cents,
            "total_cents": self.total_cents,
        }


class QuoteEngine:
    """Price drafts against the tariff and retain recently computed quotes."""

    def __init__(self, tariff: Tariff | None = None, *, cache_size: int = 64):
        if cache_size < 0:
            raise ValueError("Cache size cannot be negative")
        self.tariff = Tariff() if tariff is None else tariff
        self.cache_size = cache_size
        self._quotes: dict[tuple, Quote] = {}

    def set_tariff(self, tariff: Tariff) -> None:
        """Publish the new tariff and retire prior quote entries."""
        self.tariff = tariff
        self._quotes.clear()

    def quote(self, draft: Draft) -> Quote:
        key = (self.tariff, draft.visit, draft.channel, draft.voucher, tuple(draft.groups))
        cached = self._quotes.get(key)
        if cached is not None:
            return cached
        result = self._calculate(draft)
        if self.cache_size:
            if len(self._quotes) >= self.cache_size:
                del self._quotes[next(iter(self._quotes))]
            self._quotes[key] = result
        return result

    def _line(self, draft: Draft, group: TicketGroup) -> QuoteLine:
        unit = self.tariff.unit_price(group.kind, special=draft.visit.special)
        return QuoteLine(group.kind, group.count, unit)

    def _discount(self, draft: Draft, admission: int) -> tuple[int, str]:
        group = 0
        if draft.headcount >= self.tariff.group_minimum:
            group = percent_of(admission, self.tariff.group_percent)
        promotion = self.tariff.promotion(draft.voucher)
        if promotion is not None and promotion.applies_to(draft):
            voucher = percent_of(admission, promotion.percent)
            if voucher > 0 and voucher >= group:
                return voucher, promotion.code
        return (group, "Group admission") if group else (0, "")

    def _calculate(self, draft: Draft) -> Quote:
        lines = tuple(self._line(draft, group) for group in draft.groups)
        admission = sum(line.subtotal for line in lines)
        discount, label = self._discount(draft, admission)
        count = draft.headcount
        return Quote(
            lines,
            discount,
            label,
            count * self.tariff.facility_fee,
            self.tariff.booking_fee(draft.channel) if count else 0,
        )
