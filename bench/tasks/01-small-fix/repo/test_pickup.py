"""Tests for the bookshop counter's appointment calendar."""

import unittest
from datetime import date, time

from pickup import PickupPlanner, weekday_hours


class PickupTests(unittest.TestCase):
    def setUp(self):
        self.day = date(2025, 5, 5)
        self.planner = PickupPlanner(weekday_hours(time(9), time(10)))

    def test_closing_slot(self):
        self.assertIn(time(9, 45), self.planner.slots(self.day, 15))

    def test_reservation_and_cancellation(self):
        self.planner.reserve(self.day, time(9), 30, "B104")
        self.assertNotIn(time(9, 15), self.planner.slots(self.day, 15))
        self.planner.cancel("B104")
        self.assertIn(time(9, 15), self.planner.slots(self.day, 15))

    def test_holiday(self):
        self.planner.close(self.day)
        self.assertEqual(self.planner.slots(self.day, 15), ())
