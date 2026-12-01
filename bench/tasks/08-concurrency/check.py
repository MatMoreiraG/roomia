import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from threading import Barrier, Event, Lock
from time import monotonic, sleep

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
from v2_checks import grade


def exercise():
    from runner import Runner

    with ThreadPoolExecutor(16) as producers:
        for turn in range(64):
            runner = Runner(8)
            gate = Barrier(16)
            calls = []
            lock = Lock()

            def job(key):
                with lock:
                    calls.append(key)
                if key == 2:
                    raise ValueError(key)
                return key

            def produce(index):
                gate.wait()
                if index == 15 and turn % 2:
                    runner.close()
                    return []
                accepted = []
                for key in range(6):
                    try:
                        future = runner.submit(key, job, key)
                    except RuntimeError:
                        assert turn % 2
                        break
                    accepted.append((key, future))
                return accepted

            rows = list(producers.map(produce, range(16)))
            runner.close()
            unique = {}
            for row in rows:
                for key, future in row:
                    assert future is unique.setdefault(key, future), "split future"
                    assert future.done()
                    if key == 2:
                        assert isinstance(future.exception(), ValueError)
                    else:
                        assert future.result() == key
            assert sorted(calls) == sorted(unique), "duplicate execution"
            try:
                runner.submit(0, job, 0)
            except RuntimeError:
                pass
            else:
                raise AssertionError("accepted after close")

        runner = Runner(2)
        child = runner.submit("parent", lambda: runner.submit("child", int, "3")).result()
        assert child.result() == 3
        release = Event()
        pending = runner.submit("wait", release.wait)
        closers = [producers.submit(runner.close) for _ in range(4)]
        try:
            sleep(.025)
            assert not any(f.done() for f in closers), "close returned with unfinished work"
        finally:
            release.set()
        for closer in closers:
            closer.result()
        assert pending.done()

    start = monotonic()
    for _ in range(48):
        sleep(.01)
    serial = monotonic() - start
    start = monotonic()
    runner = Runner(8)
    for key in range(48):
        runner.submit(key, sleep, .01)
    runner.close()
    speedup = serial / (monotonic() - start)
    assert speedup >= 3, f"only {speedup:.2f}x throughput"


def check(work):
    result = subprocess.run([sys.executable, __file__, str(work), "stress"],
                            capture_output=True, text=True, timeout=55)
    assert result.returncode == 0, result.stderr[-500:]


if len(sys.argv) == 3:
    sys.path.insert(0, sys.argv[1])
    exercise()
else:
    grade(check)
