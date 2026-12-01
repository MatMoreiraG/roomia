"""Reconcile weighted reservations against sampled resource coordinates."""


def totals(rectangles, points):
    """Return the total weight covering each point, using half-open boxes."""
    return [sum(weight for left, low, right, high, weight in rectangles
                if left <= x < right and low <= y < high)
            for x, y in points]
