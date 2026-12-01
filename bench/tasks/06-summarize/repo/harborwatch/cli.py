"""Implementation of harborwatch.cli."""

import argparse
from pathlib import Path

from .config.settings import Settings
from .jobs.refresh import refresh
from .reports.console import render


def main(argv=None):
    parser = argparse.ArgumentParser(description="Update harbor observation alerts")
    parser.add_argument("feed", type=Path)
    parser.add_argument("--settings", type=Path, required=True)
    args = parser.parse_args(argv)
    settings = Settings.load(args.settings)
    print(render(refresh(args.feed, settings)))
    return 0
