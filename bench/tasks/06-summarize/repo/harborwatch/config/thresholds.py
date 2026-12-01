"""Implementation of harborwatch.config.thresholds."""

import math


def limits(values):
    result = {kind: float(threshold) for kind, threshold in values.items()}
    if any(not math.isfinite(threshold) or threshold < 0 for threshold in result.values()):
        raise ValueError("Limits must be finite and nonnegative")
    return result
