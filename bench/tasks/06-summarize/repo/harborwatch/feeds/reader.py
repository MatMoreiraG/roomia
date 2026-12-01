"""Implementation of harborwatch.feeds.reader."""

from .decode import decode
from ..observations.normalize import normalize


def observations(filename):
    with filename.open(encoding="utf-8") as stream:
        for number, line in enumerate(stream, 1):
            if line.strip():
                yield normalize(decode(line, number))
