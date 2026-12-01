Fix runner.Runner without changing its constructor or submit/close signatures. Many producers
submit the same hashable key. For the lifetime of one runner exactly one callable per key
runs, and every accepted submit for that key returns the same concurrent.futures.Future,
including after success or failure. Concurrent contenders may choose either callable.
Different keys run in parallel. A running job may submit another key (without waiting for it).

Shutdown races with producers: every submit either returns an accepted future or raises
RuntimeError. Once shutdown starts rejecting submissions it must reject even cached keys.
Every close, including concurrent and repeated calls from producers, waits for all accepted
jobs to finish. No deadlock. Worker functions never call close. Keep scheduling overhead low:
with eight workers on 48 independent 10ms sleeps, achieve at least 3x the measured serial speed.
The stress check repeats overlapping submissions and shutdown for up to 55 seconds.
