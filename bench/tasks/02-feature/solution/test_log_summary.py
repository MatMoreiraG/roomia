"""Tests for the log summary command."""

import io
import json
import unittest

from log_summary import main


def record(timestamp, level="INFO", service="dispatch", **fields):
    return json.dumps(dict(timestamp=timestamp, level=level, service=service,
                           message="processed", **fields))


class CommandTests(unittest.TestCase):
    def test_json_summary(self):
        source = io.StringIO(record("2025-05-01T10:00:00Z", duration_ms=25))
        output = io.StringIO()
        self.assertEqual(main(["--format", "json"], stdin=source, stdout=output), 0)
        result = json.loads(output.getvalue())
        self.assertEqual(result["total"], 1)
        self.assertEqual(result["services"]["dispatch"]["average_ms"], 25)

    def test_existing_filters(self):
        source = io.StringIO("\n".join([record("2025-05-01", "INFO"),
                                       record("2025-05-01", "ERROR", "queue")]))
        output = io.StringIO()
        self.assertEqual(main(["--level", "error", "--service", "queue"],
                              stdin=source, stdout=output), 0)
        self.assertIn("Entries: 1", output.getvalue())

    def test_bad_record(self):
        errors = io.StringIO()
        self.assertEqual(main([], stdin=io.StringIO("\n{}"), stderr=errors), 1)
        self.assertIn("<stdin>:2", errors.getvalue())

    def test_since_includes_the_requested_day(self):
        source = io.StringIO("\n".join([record("2025-04-30T23:59:59-03:00"),
                                       record("2025-05-01T00:00:00+09:00")]))
        output = io.StringIO()
        self.assertEqual(main(["--since", "2025-05-01"], stdin=source, stdout=output), 0)
        self.assertIn("Entries: 1", output.getvalue())
        self.assertIn("2025-05-01: 1", output.getvalue())
