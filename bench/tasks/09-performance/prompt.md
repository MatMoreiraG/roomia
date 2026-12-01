Optimize coverage.totals(rectangles, points). Each (left, low, right, high, weight)
adds its signed integer weight exactly when left <= x < right and low <= y < high.
Empty or reversed rectangles contribute nothing. Return a list in input point order.
Inputs are lists of integer tuples and must remain unchanged. Coordinates and
weights may exceed 64 bits. Handle empty lists, coincident edges and duplicate points.

The time target is at most 1/20 of the original implementation's wall time on the
same inputs and machine. Each timed batch has 6,000 rectangles and 8,000 points,
including dense overlaps. Both results must match the original exactly. Use only
the standard library. Preprocessing is included in the timing.
