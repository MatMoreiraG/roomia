"""Implementation of harborwatch.jobs.process."""

from ..rules.evaluate import evaluate
from ..store.observations import insert


def ingest(db, observations, limits):
    added = duplicates = 0
    alerts = []
    for observation in observations:
        if not insert(db, observation):
            duplicates += 1
            continue
        added += 1
        alert = evaluate(observation, limits)
        if alert is not None:
            alerts.append(alert)
    return added, duplicates, alerts
