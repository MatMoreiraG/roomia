"""Check public compatibility and the new module layout."""

import importlib
import unittest
from datetime import date, time
from pathlib import Path

import roster


class CompatibilityTests(unittest.TestCase):
    def test_layout(self):
        for name, public in (
            ("roster_models", "Shift"), ("roster_book", "Roster"), ("roster_io", "save"),
        ):
            with self.subTest(module=name):
                path = Path(f"{name}.py")
                self.assertTrue(path.is_file())
                self.assertLess(len(path.read_text(encoding="utf-8").splitlines()), 200)
                self.assertIs(getattr(importlib.import_module(name), public),
                              getattr(roster, public))
        self.assertLess(len(Path("roster.py").read_text(encoding="utf-8").splitlines()), 200)

    def test_public_names_and_reports(self):
        self.assertEqual(set(roster.__all__), {
            "Assignment", "FORMAT_VERSION", "Roster", "RosterError", "Shift",
            "Volunteer", "coverage_csv", "daily_sheet", "from_json", "load",
            "open_by_role", "save", "to_json", "volunteer_totals",
        })
        book = roster.Roster()
        day = date(2025, 8, 4)
        book.add_shift(roster.Shift("A", day, time(8), time(9), "greeter", "Lobby", 2))
        self.assertEqual(roster.open_by_role(book, day, day), {"greeter": 2})
        self.assertTrue(roster.coverage_csv(book).endswith(
            "2025-08-04,08:00,09:00,Lobby,greeter,2,0\n"))
