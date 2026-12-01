"""Implementation of harborwatch.store.db."""

import sqlite3
from contextlib import contextmanager

from .schema import SCHEMA


@contextmanager
def open_store(path):
    connection = sqlite3.connect(path)
    try:
        with connection:
            connection.executescript(SCHEMA)
            yield connection
    finally:
        connection.close()
