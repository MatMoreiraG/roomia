"""Implementation of harborwatch.feeds.decode."""

import json

from .errors import FeedError


def decode(line, number):
    try:
        record = json.loads(line)
        if not isinstance(record, dict):
            raise ValueError("expected a JSON object")
        return record
    except ValueError as error:
        raise FeedError(f"Invalid feed at line {number}: {error}") from error
