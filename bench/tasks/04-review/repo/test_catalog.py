"""Tests for workshop registration."""

import sqlite3
import unittest

from catalog import Workshop, patron_by_name, qualifies, send_confirmation


class WorkshopTests(unittest.TestCase):
    def test_enrollment_limit(self):
        workshop = Workshop(1)
        self.assertTrue(workshop.enroll("A1", "Ana"))
        self.assertTrue(workshop.enroll("A1", "Ana"))
        self.assertFalse(workshop.enroll("A2", "Lis"))
        self.assertEqual(workshop.guest_list(), ("Ana",))

    def test_patron_name(self):
        db = sqlite3.connect(":memory:")
        self.addCleanup(db.close)
        db.execute("CREATE TABLE patrons (card TEXT, name TEXT)")
        db.execute("INSERT INTO patrons VALUES (?, ?)", ("A1", "D'Arcy"))
        self.assertEqual(patron_by_name(db, "D'Arcy"), ("A1", "D'Arcy"))

    def test_minimum_age(self):
        self.assertTrue(qualifies(12, 12))

    def test_delivery_error(self):
        class UnavailableMailer:
            def send(self, address, subject):
                raise OSError("disconnected")

        with self.assertRaises(OSError):
            send_confirmation(UnavailableMailer(), "ana@example.org", "Bookbinding")
