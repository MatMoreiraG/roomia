import unittest
from coverage import totals


class CoverageTests(unittest.TestCase):
    def test_overlap_and_right_edge(self):
        boxes = [(0, 0, 4, 3, 7), (1, 2, 6, 8, -2)]
        self.assertEqual(totals(boxes, [(1, 2), (4, 2), (1, 3), (6, 8)]), [5, -2, -2, 0])
