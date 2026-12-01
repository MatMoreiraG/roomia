"""Sweep half-open rectangles across a compressed set of sample ordinates."""
from bisect import bisect_left


def totals(rectangles, points):
    levels = sorted({y for x, y in points})
    tree = [0] * (len(levels) + 1)
    events = []
    for left, low, right, high, weight in rectangles:
        if left < right and low < high:
            start = bisect_left(levels, low) + 1
            stop = bisect_left(levels, high) + 1
            events.extend(((left, start, stop, weight), (right, start, stop, -weight)))
    events.sort()
    cursor = 0
    result = [0] * len(points)

    def add(index, amount):
        while index < len(tree):
            tree[index] += amount
            index += index & -index

    for i in sorted(range(len(points)), key=points.__getitem__):
        x, y = points[i]
        while cursor < len(events) and events[cursor][0] <= x:
            _, start, stop, delta = events[cursor]
            add(start, delta)
            add(stop, -delta)
            cursor += 1
        index = bisect_left(levels, y) + 1
        while index:
            result[i] += tree[index]
            index -= index & -index
    return result
