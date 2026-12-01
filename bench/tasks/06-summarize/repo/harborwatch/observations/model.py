"""Implementation of harborwatch.observations.model."""

from dataclasses import dataclass
from datetime import datetime


@dataclass(frozen=True)
class Observation:
    station: str
    kind: str
    recorded_at: datetime
    value: float
