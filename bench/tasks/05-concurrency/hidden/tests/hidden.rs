use ledger::{Ledger, TransferError};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

/// Runs `work` on another thread and fails if it takes longer than `limit`
/// (a deadlock). Stuck threads are left behind; the test process still exits.
fn within<T: Send + 'static>(limit: Duration, work: impl FnOnce() -> T + Send + 'static) -> T {
    let (done, wait) = mpsc::channel();
    thread::spawn(move || {
        let _ = done.send(work());
    });
    match wait.recv_timeout(limit) {
        Ok(value) => value,
        Err(mpsc::RecvTimeoutError::Timeout) => panic!("did not finish in {limit:?}: deadlock?"),
        Err(mpsc::RecvTimeoutError::Disconnected) => panic!("worker panicked"),
    }
}

/// A small deterministic generator, so runs are repeatable.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

#[test]
fn concurrent_debits_never_overdraw() {
    within(Duration::from_secs(60), || {
        // Without a hook the gap between a separate check and the debit is
        // short, so race many times.
        for round in 0..3_000 {
            let ledger = Arc::new(Ledger::new(&[100, 0, 0, 0, 0]));
            let start = Arc::new(Barrier::new(4));
            let handles: Vec<_> = (1..=4)
                .map(|to| {
                    let ledger = Arc::clone(&ledger);
                    let start = Arc::clone(&start);
                    thread::spawn(move || {
                        start.wait();
                        ledger.transfer(0, to, 60)
                    })
                })
                .collect();
            let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
            let ok = results.iter().filter(|r| r.is_ok()).count();
            assert_eq!(ok, 1, "round {round}: {results:?}");
            for result in results.iter().filter(|r| r.is_err()) {
                assert_eq!(result, &Err(TransferError::InsufficientFunds { available: 40 }));
            }
            assert_eq!(ledger.balance(0), Some(40));
            assert_eq!(ledger.total(), 100);
        }
    });
}

#[test]
fn slow_debits_never_overdraw() {
    within(Duration::from_secs(30), || {
        let mut ledger = Ledger::new(&[100, 0, 0, 0]);
        ledger.set_debit_hook(|_| thread::sleep(Duration::from_millis(20)));
        let ledger = Arc::new(ledger);
        let start = Arc::new(Barrier::new(3));
        let handles: Vec<_> = (1..=3)
            .map(|to| {
                let ledger = Arc::clone(&ledger);
                let start = Arc::clone(&start);
                thread::spawn(move || {
                    start.wait();
                    ledger.transfer(0, to, 30)
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap().unwrap();
        }
        assert_eq!(ledger.balance(0), Some(10));
        assert_eq!(ledger.total(), 100);
    });
}


#[test]
fn opposite_directions_do_not_deadlock() {
    within(Duration::from_secs(30), || {
        let mut ledger = Ledger::new(&[1_000, 1_000, 1_000]);
        ledger.set_debit_hook(|_| thread::sleep(Duration::from_millis(2)));
        let ledger = Arc::new(ledger);
        let start = Arc::new(Barrier::new(6));
        let pairs = [(0, 1), (1, 0), (1, 2), (2, 1), (2, 0), (0, 2)];
        let handles: Vec<_> = pairs
            .iter()
            .map(|&(from, to)| {
                let ledger = Arc::clone(&ledger);
                let start = Arc::clone(&start);
                thread::spawn(move || {
                    start.wait();
                    for _ in 0..40 {
                        ledger.transfer(from, to, 7).unwrap();
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(ledger.total(), 3_000);
    });
}

#[test]
fn total_is_always_consistent() {
    within(Duration::from_secs(60), || {
        let balances = [500i64; 8];
        let expected: i64 = balances.iter().sum();
        let ledger = Arc::new(Ledger::new(&balances));
        let stop = Arc::new(AtomicBool::new(false));
        let audits = Arc::new(AtomicUsize::new(0));
        let auditor = {
            let ledger = Arc::clone(&ledger);
            let stop = Arc::clone(&stop);
            let audits = Arc::clone(&audits);
            thread::spawn(move || {
                let mut wrong = Vec::new();
                while !stop.load(Ordering::SeqCst) {
                    let total = ledger.total();
                    if total != expected && wrong.len() < 5 {
                        wrong.push(total);
                    }
                    audits.fetch_add(1, Ordering::SeqCst);
                }
                wrong
            })
        };
        let workers: Vec<_> = (0..4)
            .map(|seed| {
                let ledger = Arc::clone(&ledger);
                thread::spawn(move || {
                    let mut rng = Rng(0x9e37_79b9_7f4a_7c15 ^ (seed + 1));
                    for _ in 0..20_000 {
                        let from = rng.below(8) as usize;
                        let to = (from + 1 + rng.below(7) as usize) % 8;
                        let _ = ledger.transfer(from, to, 1 + rng.below(50) as i64);
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        while audits.load(Ordering::SeqCst) < 1_000 {
            thread::yield_now();
        }
        stop.store(true, Ordering::SeqCst);
        let wrong = auditor.join().unwrap();
        assert!(wrong.is_empty(), "total() returned {wrong:?}, expected {expected}");
        assert_eq!(ledger.total(), expected);
        for account in 0..8 {
            assert!(ledger.balance(account).unwrap() >= 0);
        }
    });
}

#[test]
fn unrelated_transfers_run_in_parallel() {
    within(Duration::from_secs(30), || {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut ledger = Ledger::new(&[10; 16]);
        let counter = Arc::clone(&calls);
        ledger.set_debit_hook(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
            thread::sleep(Duration::from_millis(100));
        });
        let ledger = Arc::new(ledger);
        let start = Arc::new(Barrier::new(8));
        let began = Instant::now();
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let ledger = Arc::clone(&ledger);
                let start = Arc::clone(&start);
                thread::spawn(move || {
                    start.wait();
                    ledger.transfer(2 * i, 2 * i + 1, 3).unwrap();
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        let elapsed = began.elapsed();
        assert_eq!(calls.load(Ordering::SeqCst), 8);
        // Serial would take 800 ms.
        assert!(elapsed < Duration::from_millis(400), "8 unrelated transfers took {elapsed:?}");
    });
}

#[test]
fn hook_sees_the_source_locked_and_not_yet_debited() {
    within(Duration::from_secs(30), || {
        let ledger = Arc::new(std::sync::OnceLock::<Ledger>::new());
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut inner = Ledger::new(&[50, 0, 0]);
        let probe = Arc::clone(&ledger);
        let log = Arc::clone(&seen);
        inner.set_debit_hook(move |from| {
            // While the source is locked, a second transfer from it must wait;
            // run one on another thread and check it has not finished yet.
            let ledger = Arc::clone(&probe);
            let other = thread::spawn(move || ledger.get().unwrap().balance(from));
            thread::sleep(Duration::from_millis(50));
            log.lock().unwrap().push((from, other.is_finished()));
            // Not joined: it finishes once this transfer releases the lock.
        });
        assert!(ledger.set(inner).is_ok());
        let l = ledger.get().unwrap();
        l.transfer(0, 2, 20).unwrap();
        l.transfer(2, 1, 5).unwrap();
        assert!(l.transfer(1, 0, 6).is_err());
        assert_eq!(*seen.lock().unwrap(), vec![(0, false), (2, false)]);
        assert_eq!((l.balance(0), l.balance(1), l.balance(2)), (Some(30), Some(5), Some(15)));
    });
}

#[test]
fn refused_transfers_change_nothing() {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut ledger = Ledger::new(&[10, 20]);
    let counter = Arc::clone(&calls);
    ledger.set_debit_hook(move |_| {
        counter.fetch_add(1, Ordering::SeqCst);
    });
    assert_eq!(ledger.transfer(1, 0, 21), Err(TransferError::InsufficientFunds { available: 20 }));
    assert_eq!(ledger.transfer(1, 1, 1), Err(TransferError::SameAccount));
    assert_eq!(ledger.transfer(5, 0, 1), Err(TransferError::NoSuchAccount(5)));
    assert_eq!(ledger.transfer(0, 1, -3), Err(TransferError::NotPositive));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!((ledger.balance(0), ledger.balance(1)), (Some(10), Some(20)));
    ledger.transfer(1, 0, 20).unwrap();
    assert_eq!((ledger.balance(0), ledger.balance(1)), (Some(30), Some(0)));
}
