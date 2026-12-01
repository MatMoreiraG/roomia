"""Implementation of harborwatch.reports.plural."""

def count(number, label):
    suffix = "" if number == 1 else "s"
    return f"{number} {label}{suffix}"
