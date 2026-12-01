"""Implementation of test_refresh."""

import json
import shutil
import tempfile
import unittest
from pathlib import Path

from harborwatch.config.settings import Settings
from harborwatch.jobs.refresh import refresh
from harborwatch.reports.console import render


class RefreshTests(unittest.TestCase):
    def test_repeated_feed(self):
        source = Path(__file__).parent
        with tempfile.TemporaryDirectory() as directory:
            temporary = Path(directory)
            config = temporary / "settings.toml"
            shutil.copy(source / "example.toml", config)
            settings = Settings.load(config)
            first = refresh(source / "sample.ndjson", settings)
            self.assertEqual(render(first), "2 new observations, 1 duplicate, 1 alert")
            second = refresh(source / "sample.ndjson", settings)
            self.assertEqual(render(second), "0 new observations, 3 duplicates, 0 alerts")
            alert = json.loads(settings.outbox.read_text())
            self.assertEqual(alert["station"], "PIER-1")
            self.assertEqual(alert["recorded_at"], "2025-11-02T01:00:00+00:00")
