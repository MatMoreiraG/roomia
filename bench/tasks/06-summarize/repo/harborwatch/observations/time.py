"""Implementation of harborwatch.observations.time."""

from datetime import datetime, timezone


def to_utc(text):
    stamp = datetime.fromisoformat(text.replace("Z", "+00:00"))
    if stamp.tzinfo is None:
        raise ValueError("Observation timestamp needs an offset")
    return stamp.astimezone(timezone.utc)
