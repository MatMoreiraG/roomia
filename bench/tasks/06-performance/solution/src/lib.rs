//! Counts pairs of readings that are close both in time and in value.

/// Counts pairs `(i, j)` with `i < j`, `j - i <= window` and
/// `|values[i] - values[j]| <= tolerance`.
///
/// Readings arrive once per tick, so `window` is a distance in positions.
///
/// Runs in O(n log n): values are ranked, and a Fenwick tree counts the
/// values in the last `window` positions that fall in a range of ranks.
pub fn count_close_pairs(values: &[u32], window: usize, tolerance: u32) -> u64 {
    let n = values.len();
    if n < 2 || window == 0 {
        return 0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let rank = |value: u32| sorted.partition_point(|&v| v < value);
    let mut tree = Fenwick::new(sorted.len());
    let mut count = 0;
    for (j, &value) in values.iter().enumerate() {
        if j > window {
            tree.add(rank(values[j - window - 1]), -1);
        }
        let low = sorted.partition_point(|&v| v < value.saturating_sub(tolerance));
        let high = sorted.partition_point(|&v| v <= value.saturating_add(tolerance));
        count += (tree.prefix(high) - tree.prefix(low)) as u64;
        tree.add(rank(value), 1);
    }
    count
}

/// A Fenwick (binary indexed) tree over counts.
struct Fenwick {
    sums: Vec<i64>,
}

impl Fenwick {
    fn new(len: usize) -> Self {
        Fenwick {
            sums: vec![0; len + 1],
        }
    }

    fn add(&mut self, index: usize, delta: i64) {
        let mut i = index + 1;
        while i < self.sums.len() {
            self.sums[i] += delta;
            i += i & i.wrapping_neg();
        }
    }

    /// Sum of the counts at indexes below `end`.
    fn prefix(&self, end: usize) -> i64 {
        let mut i = end;
        let mut sum = 0;
        while i > 0 {
            sum += self.sums[i];
            i -= i & i.wrapping_neg();
        }
        sum
    }
}
