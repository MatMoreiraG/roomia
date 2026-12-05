//! Counts pairs of readings that are close both in time and in value.

/// Counts pairs `(i, j)` with `i < j`, `j - i <= window` and
/// `|values[i] - values[j]| <= tolerance`.
///
/// Readings arrive once per tick, so `window` is a distance in positions.
pub fn count_close_pairs(values: &[u32], window: usize, tolerance: u32) -> u64 {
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
