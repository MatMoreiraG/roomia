"""Implementation of harborwatch.rules.severity."""

def grade(value, threshold):
    return "critical" if value > threshold * 1.5 else "watch"
