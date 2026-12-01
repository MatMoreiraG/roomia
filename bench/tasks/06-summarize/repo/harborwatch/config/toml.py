"""Implementation of harborwatch.config.toml."""

import tomllib


def read(filename):
    with filename.open("rb") as stream:
        return tomllib.load(stream)
