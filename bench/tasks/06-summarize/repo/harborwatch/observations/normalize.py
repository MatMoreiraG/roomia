"""Implementation of harborwatch.observations.normalize."""

from .model import Observation
from .station import normalize_station
from .time import to_utc
from .units import canonical_value


def normalize(record):
    kind = record["kind"].strip().lower()
    return Observation(normalize_station(record["station"]), kind,
                       to_utc(record["recorded_at"]),
                       canonical_value(kind, record["unit"], record["value"]))
