"""Coalesce keyed work within a batch."""
from concurrent.futures import ThreadPoolExecutor


class Runner:
    def __init__(self, workers):
        self.pool = ThreadPoolExecutor(workers)
        self.jobs = {}
        self.closed = False

    def submit(self, key, function, *args):
        if self.closed:
            raise RuntimeError("runner closed")
        if key not in self.jobs:
            self.jobs[key] = self.pool.submit(function, *args)
        return self.jobs[key]

    def close(self):
        self.closed = True
        self.pool.shutdown(wait=True)
