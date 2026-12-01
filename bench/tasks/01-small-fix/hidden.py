"""Additional pickup planner scenarios."""

import unittest
from datetime import date, time

from pickup import PickupPlanner, weekday_hours


class ClosingTests(unittest.TestCase):
    def test_full_opening_period(self):
        day = date(2025, 5, 5)
        planner = PickupPlanner(weekday_hours(time(9), time(10)))
        planner.reserve(day, time(9), 60, "B204")
        self.assertEqual(planner.slots(day, 60), ())

    def test_unaligned_closing_time(self):
        day = date(2025, 5, 5)
        planner = PickupPlanner(weekday_hours(time(9, 2), time(10)), interval=20)
        self.assertEqual(planner.slots(day, 19), (time(9, 2), time(9, 22)))
