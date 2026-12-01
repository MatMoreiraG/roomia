import unittest
from pathlib import Path
from unittest.mock import patch
from tempfile import TemporaryDirectory
from platformdirs.unix import Unix


class ConfigTests(unittest.TestCase):
    def test_existing_file_lookup(self):
        with TemporaryDirectory() as tmp, patch.dict("os.environ", XDG_CONFIG_HOME=tmp):
            base = Path(tmp) / "demo"
            base.mkdir()
            file = base / "settings.toml"
            file.write_text("port = 80")
            self.assertEqual(Unix("demo").find_config_file(file.name), file)
