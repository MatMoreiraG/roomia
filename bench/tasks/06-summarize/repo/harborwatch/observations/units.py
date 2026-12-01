"""Implementation of harborwatch.observations.units."""

from math import isfinite

SCALE = {("wind", "kn"): 1.0, ("wind", "m/s"): 1.94384,
         ("water", "m"): 1.0, ("water", "cm"): 0.01}


def canonical_value(kind, unit, value):
    reading = float(value) * SCALE[kind, unit]
    if not isfinite(reading):
        raise ValueError("Observation must be finite")
    return reading
