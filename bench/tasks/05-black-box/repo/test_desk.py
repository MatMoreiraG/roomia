"""Integration tests for the admission desk."""

import unittest
from datetime import date

from booking import BookingBook, Visit
from desk import AdmissionDesk


class AdmissionsTests(unittest.TestCase):
    def setUp(self):
        self.day = date(2025, 9, 14)
        self.desk = AdmissionDesk(BookingBook([Visit("MAIN", self.day, 20)]))

    def test_final_register_receipt(self):
        self.desk.open_booking("M8", "MAIN", channel="online")
        self.desk.set_tickets("M8", "adult", 2)
        self.desk.print_preview("M8")
        self.desk.set_tickets("M8", "youth", 1)
        self.desk.set_voucher("M8", "friends15")
        self.desk.confirm("M8")
        self.assertEqual(self.desk.closing_totals(self.day).revenue_cents, 3125,
                         "Online register reconciliation has the wrong total")

    def test_confirmation_releases_draft_and_updates_manifest(self):
        self.desk.open_booking("M9", "MAIN")
        self.desk.set_tickets("M9", "member", 3)
        self.desk.confirm("M9", approved_cents=375)
        self.assertIn("MAIN,M9,0,0,3,3", self.desk.manifest_csv("MAIN"))
        self.assertEqual(self.desk.book.seats_left("MAIN"), 17)
        self.desk.cancel("M9")
        self.assertEqual(self.desk.book.seats_left("MAIN"), 20)
