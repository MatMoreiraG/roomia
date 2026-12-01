"""Check admission quotes across several draft editing paths."""

from datetime import date
import unittest

from booking import Draft, Visit
from rates import QuoteEngine, Tariff


class QuoteTests(unittest.TestCase):
    def test_edits_match_a_fresh_quote(self):
        day = date(2025, 9, 14)
        draft = Draft("N15", Visit("GALLERY", day, 20), "online")
        engine = QuoteEngine(cache_size=2)
        fresh = QuoteEngine(cache_size=0)
        operations = (
            lambda: draft.change_count("adult", 2),
            lambda: draft.set_voucher("WEB5"),
            lambda: draft.move_to(Visit("LATE", day, 20, special=True)),
            lambda: draft.change_count("youth", 4),
            lambda: draft.change_count("adult", 0),
            lambda: draft.change_count("youth", 0),
        )
        for edit in operations:
            edit()
            self.assertEqual(engine.quote(draft), fresh.quote(draft))

    def test_tariff_update_reprices_open_draft(self):
        draft = Draft("N15", Visit("GALLERY", date(2025, 9, 14), 20))
        draft.change_count("adult", 1)
        engine = QuoteEngine()
        self.assertEqual(engine.quote(draft).total_cents, 1325)
        engine.set_tariff(Tariff(adult=900))
        self.assertEqual(engine.quote(draft).total_cents, 1025)
