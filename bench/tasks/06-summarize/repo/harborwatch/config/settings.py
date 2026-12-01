"""Implementation of harborwatch.config.settings."""

from dataclasses import dataclass
from pathlib import Path

from .paths import resolve
from .thresholds import limits
from .toml import read


@dataclass(frozen=True)
class Settings:
    database: Path
    outbox: Path
    limits: dict

    @classmethod
    def load(cls, filename):
        values = read(filename)
        return cls(resolve(filename, values["database"]),
                   resolve(filename, values["outbox"]), limits(values["limits"]))
