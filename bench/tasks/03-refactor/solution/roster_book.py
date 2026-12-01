"""Schedule volunteers and query the current roster."""

from dataclasses import replace
from datetime import date

from roster_models import Assignment, RosterError, Shift, Volunteer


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
