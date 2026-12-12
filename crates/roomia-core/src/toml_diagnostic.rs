//! Source locations and key suggestions for TOML readers.

/// The 1-based line containing a byte offset in TOML source.
pub fn line_of(text: &str, at: usize) -> usize {
    text.as_bytes()[..at.min(text.len())]
        .iter()
        .filter(|b| **b == b'\n')
        .count()
        + 1
}

/// Rank keys by the theme checker's edit distance, counting a swap of neighbours as one edit.
pub fn nearest_key<'a>(unknown: &str, known: &'a [&str]) -> Option<&'a str> {
    known
        .iter()
        .copied()
        .min_by_key(|name| edit_distance(unknown, name))
}

// The theme checker's edit distance, keeping just the three rows needed for a swap.
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    let mut older = previous.clone();
    let mut row = previous.clone();
    let mut last = None;
    for (i, letter) in a.chars().enumerate() {
        row[0] = i + 1;
        for (j, &other) in b.iter().enumerate() {
            let cost = usize::from(letter != other);
            row[j + 1] = (previous[j + 1] + 1)
                .min(row[j] + 1)
                .min(previous[j] + cost);
            if j > 0 && letter == b[j - 1] && last == Some(other) {
                row[j + 1] = row[j + 1].min(older[j - 1] + 1);
            }
        }
        std::mem::swap(&mut older, &mut previous);
        std::mem::swap(&mut previous, &mut row);
        last = Some(letter);
    }
    previous[b.len()]
}
