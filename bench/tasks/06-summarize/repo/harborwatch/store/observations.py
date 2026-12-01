"""Implementation of harborwatch.store.observations."""

from ..observations.identity import identity
from .sql import INSERT


def insert(db, observation):
    cursor = db.execute(INSERT, (*identity(observation), observation.value))
    return cursor.rowcount == 1
