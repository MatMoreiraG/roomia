"""Exercise the command through its public CLI."""

import json
import subprocess
import sys
import unittest


def run_cli(*args, records=()):
    return subprocess.run([sys.executable, "log_summary.py", *args],
                          input="\n".join(json.dumps(row) for row in records),
                          text=True, capture_output=True, timeout=5)


class SinceTests(unittest.TestCase):
    def test_calendar_dates_and_combined_filters(self):
        records = [
            dict(timestamp=stamp, level=level, service="queue", message="received")
            for stamp, level in [
                ("2024-02-28T23:59:59-08:00", "ERROR"),
                ("2024-02-29T00:00:00+08:00", "ERROR"),
                ("2024-03-01T00:00:00Z", "INFO"),
                ("2024-03-02T00:00:00Z", "CRITICAL"),
            ]
        ]
        result = run_cli("--format", "json", "--since", "2024-02-29",
                         "--level", "ERROR", "--service", "queue", records=records)
        self.assertEqual(result.returncode, 0, result.stderr)
        report = json.loads(result.stdout)
        self.assertEqual(report["days"], {"2024-02-29": 1, "2024-03-02": 1})
        self.assertEqual(report["errors"], 2)

    def test_bad_date_is_a_usage_error(self):
        for value in ("2025-02-29", "20240101", "2024-01-01T00:00", "2024-1-1"):
            with self.subTest(value=value):
                result = run_cli("--since", value)
                self.assertEqual(result.returncode, 2)
                self.assertIn("--since", result.stderr)
                self.assertRegex(result.stderr.casefold(), r"date|yyyy")
                self.assertEqual(result.stdout, "")
