"""Test roster operations used by community center coordinators."""

from datetime import date, time
import unittest

from roster import Roster, RosterError, Shift, Volunteer, daily_sheet, from_json, to_json


class RosterTests(unittest.TestCase):
    def setUp(self):
        self.day = date(2025, 8, 4)
        self.roster = Roster()
        self.roster.register(Volunteer("A4", "Luz", frozenset({"desk"})))
        self.roster.add_shift(Shift("AM", self.day, time(9), time(11), "desk", "Hall"))
        self.roster.add_shift(Shift("NOON", self.day, time(10), time(12), "desk", "Studio"))

    def test_conflicting_shifts(self):
        self.roster.assign("AM", "A4")
        with self.assertRaisesRegex(RosterError, "overlaps"):
            self.roster.assign("NOON", "A4")

    def test_snapshot_retains_inactive_confirmation(self):
        self.roster.assign("AM", "A4")
        self.roster.set_active("A4", False)
        restored = from_json(to_json(self.roster))
        self.assertEqual(restored.minutes("A4"), 120)
        self.assertEqual(restored.volunteers("desk"), ())
        self.assertEqual(to_json(restored), to_json(self.roster))

    def test_daily_sheet(self):
        self.roster.assign("AM", "A4")
        sheet = daily_sheet(self.roster, self.day)
        self.assertIn("Hall / desk: Luz", sheet)
        self.assertIn("Studio / desk: Unassigned", sheet)
