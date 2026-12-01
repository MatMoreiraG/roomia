import unittest
from pathlib import Path
from ledger import load


class ArchiveTests(unittest.TestCase):
    def test_field_archive(self):
        records = load(Path(__file__).parent / "fixtures/field.v1")
        self.assertEqual(records, [{"id": "Å", "reading": 0}, {"id": "Å", "notes": ["snow", "line\nbreak"]}, {}])
