use nearpairs::count_close_pairs;
use std::hint::black_box;
use std::time::{Duration, Instant};

fn naive(values: &[u32], window: usize, tolerance: u32) -> u64 {
    let mut count = 0;
    for i in 0..values.len() {
        let end = values.len().min(i.saturating_add(window).saturating_add(1));
        for j in i + 1..end {
            if values[i].abs_diff(values[j]) <= tolerance {
                count += 1;
            }
        }
    }
    count
}

/// A small deterministic generator, so inputs are the same on every run.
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

    fn values(&mut self, len: usize, below: u64) -> Vec<u32> {
        (0..len).map(|_| self.below(below) as u32).collect()
    }
}

#[test]
fn matches_the_quadratic_version() {
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let windows = [0usize, 1, 2, 3, 7, 50, 199, 200, 1000, usize::MAX];
    for case in 0..600 {
        let len = rng.below(200) as usize;
        let spread = [1u64, 3, 20, 1000, 1 << 32][case % 5];
        let mut values = rng.values(len, spread);
        if case % 7 == 0 {
            for v in values.iter_mut() {
                *v = u32::MAX - (*v % 6);
            }
        }
        if case % 11 == 0 && len > 0 {
            values[0] = 0;
            values[len - 1] = u32::MAX;
        }
        let window = windows[case % windows.len()];
        let tolerance = match case % 6 {
            0 => 0,
            1 => u32::MAX,
            2 => u32::MAX - 1,
            3 => rng.below(4) as u32,
            4 => rng.below(1 << 31) as u32,
            _ => rng.below(spread.min(1 << 32)) as u32,
        };
        assert_eq!(
            count_close_pairs(&values, window, tolerance),
            naive(&values, window, tolerance),
            "case {case}: {values:?} window {window} tolerance {tolerance}"
        );
    }
}

#[test]
fn extremes() {
    let all = [0, u32::MAX, 0, u32::MAX];
    assert_eq!(count_close_pairs(&all, 3, u32::MAX), 6);
    assert_eq!(count_close_pairs(&all, 3, u32::MAX - 1), 2);
    assert_eq!(count_close_pairs(&all, usize::MAX, 0), 2);
    assert_eq!(count_close_pairs(&[u32::MAX - 1, u32::MAX], 1, 1), 1);
    assert_eq!(count_close_pairs(&[1, 0], 1, 1), 1);
}

fn best_of<T>(runs: usize, mut work: impl FnMut() -> T) -> (T, Duration) {
    let mut best = Duration::MAX;
    let mut out = None;
    for _ in 0..runs {
        let began = Instant::now();
        out = Some(work());
        best = best.min(began.elapsed());
    }
    (out.unwrap(), best)
}

#[test]
fn much_faster_than_quadratic() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let values = rng.values(30_000, 1_000_000);
    // Calls through opaque pointers, so the optimizer cannot move the work
    // out of the timed region.
    let slow_fn: fn(&[u32], usize, u32) -> u64 = black_box(naive);
    let fast_fn: fn(&[u32], usize, u32) -> u64 = black_box(count_close_pairs);
    let (expected, slow) = best_of(1, || slow_fn(&values, 30_000, 2_000));
    let (got, fast) = best_of(3, || fast_fn(&values, 30_000, 2_000));
    assert_eq!(got, expected);
    let ratio = slow.as_secs_f64() / fast.as_secs_f64().max(1e-9);
    println!("quadratic {slow:?}, new {fast:?}, {ratio:.0}x");
    assert!(ratio >= 20.0, "only {ratio:.1}x faster ({slow:?} vs {fast:?})");
}

/// Runs the count on another thread and gives up after `limit`, so slow code
/// fails fast instead of running for hours. The test process exits anyway.
fn within_limit(values: Vec<u32>, window: usize, tolerance: u32, limit: Duration) -> (u64, Duration) {
    let (done, wait) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let began = Instant::now();
        let got = count_close_pairs(&values, window, tolerance);
        let _ = done.send((got, began.elapsed()));
    });
    match wait.recv_timeout(limit) {
        Ok(result) => result,
        Err(_) => panic!("did not finish within {limit:?}"),
    }
}

#[test]
fn a_million_readings() {
    let mut rng = Rng(0xd1b5_4a32_d192_ed03);
    let values = rng.values(1_000_000, 10_000_000);
    let (got, took) = within_limit(values, 200_000, 5_000, Duration::from_secs(3));
    println!("a million readings: {took:?}");
    assert_eq!(got, 179_960_633);
}

#[test]
fn a_million_equal_readings() {
    let values = vec![42u32; 1_000_000];
    let window = 200_000u64;
    let n = values.len() as u64;
    // Position j pairs with min(j, window) earlier positions.
    let expected = window * (window - 1) / 2 + window + (n - window - 1) * window;
    let (got, took) = within_limit(values, window as usize, 0, Duration::from_secs(3));
    println!("a million equal readings: {took:?}");
    assert_eq!(got, expected);
}
