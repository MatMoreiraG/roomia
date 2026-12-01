"""Implementation of harborwatch.jobs.refresh."""

from ..feeds.reader import observations
from ..notify.outbox import append
from ..store.db import open_store
from .process import ingest
from .result import RefreshResult


def refresh(feed, settings):
    with open_store(settings.database) as db:
        added, duplicates, alerts = ingest(db, observations(feed), settings.limits)
    append(settings.outbox, alerts)
    return RefreshResult(added, duplicates, len(alerts))
