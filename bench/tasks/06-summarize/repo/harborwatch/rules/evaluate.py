"""Implementation of harborwatch.rules.evaluate."""

from .model import Alert
from .severity import grade


def evaluate(observation, limits):
    threshold = limits.get(observation.kind)
    if threshold is None or observation.value < threshold:
        return None
    return Alert(observation, threshold, grade(observation.value, threshold))
