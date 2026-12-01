"""Coalesce keyed work within a batch."""
from concurrent.futures import ThreadPoolExecutor
from threading import Lock


class Runner:
    def __init__(self, workers):
        self.pool = ThreadPoolExecutor(workers)
        self.jobs = {}
        self.closed = False
        self.lock = Lock()

    def submit(self, key, function, *args):
        with self.lock:
            if self.closed:
                raise RuntimeError("runner closed")
            if key not in self.jobs:
                self.jobs[key] = self.pool.submit(function, *args)
            return self.jobs[key]

    def close(self):
        with self.lock:
            self.closed = True
        self.pool.shutdown(wait=True)
