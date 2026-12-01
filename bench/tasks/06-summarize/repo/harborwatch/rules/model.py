"""Implementation of harborwatch.rules.model."""

from dataclasses import dataclass


@dataclass(frozen=True)
class Alert:
    observation: object
    limit: float
    severity: str
