"""Implementation of harborwatch.reports.console."""

from .plural import count


def render(result):
    return ", ".join((count(result.added, "new observation"),
                      count(result.duplicates, "duplicate"),
                      count(result.alerts, "alert")))
