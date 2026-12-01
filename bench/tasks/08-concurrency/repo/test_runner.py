import unittest
from runner import Runner


class RunnerTests(unittest.TestCase):
    def test_cached_result(self):
        runner = Runner(2)
        first = runner.submit("one", int, "42")
        self.assertIs(first, runner.submit("one", int, "7"))
        runner.close()
        self.assertEqual(first.result(), 42)
