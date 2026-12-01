import random
import sys
from pathlib import Path
from time import perf_counter

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
from v2_checks import grade


def baseline(boxes, points):
    return [sum(w for l, b, r, t, w in boxes if l <= x < r and b <= y < t) for x, y in points]


def check(work):
    from coverage import totals
    rng = random.Random(32519)
    def compare(boxes, points):
        original = boxes[:], points[:]
        start = perf_counter()
        expected = baseline(boxes, points)
        reference_time = perf_counter() - start
        start = perf_counter()
        actual = totals(boxes, points)
        elapsed = perf_counter() - start
        assert actual == expected, "incorrect totals or ordering"
        assert original == (boxes, points), "modified inputs"
        return reference_time / max(elapsed, 1e-9)

    big = 10**32
    for count in range(30):
        boxes = [tuple(rng.randint(-4, 4) * big for _ in range(5)) for _ in range(count)]
        compare(boxes, [(x * big, y * big) for x in range(-4, 5) for y in range(-4, 5)])
        compare(boxes, [])
    speeds = []
    for span in (100, 1000000):
        boxes = []
        for _ in range(6000):
            left, right = sorted(rng.choices(range(span), k=2))
            low, high = sorted(rng.choices(range(span), k=2))
            boxes.append((left, low, right, high, rng.randrange(-100, 101)))
        points = [tuple(rng.choices(range(span), k=2)) for _ in range(8000)]
        speeds.append(compare(boxes, points))
    assert min(speeds) >= 20, f"speedups {speeds}"
    return "speedups " + ", ".join(f"{s:.1f}x" for s in speeds)


grade(check)
