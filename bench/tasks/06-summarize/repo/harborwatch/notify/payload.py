"""Implementation of harborwatch.notify.payload."""

from ..observations.identity import identity


def payload(alert):
    station, kind, recorded_at = identity(alert.observation)
    return {"station": station, "kind": kind, "recorded_at": recorded_at,
            "value": alert.observation.value, "limit": alert.limit,
            "severity": alert.severity}
