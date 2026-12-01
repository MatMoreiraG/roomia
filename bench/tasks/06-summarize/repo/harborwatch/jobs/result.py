"""Implementation of harborwatch.jobs.result."""

from dataclasses import dataclass


@dataclass(frozen=True)
class RefreshResult:
    added: int
    duplicates: int
    alerts: int
