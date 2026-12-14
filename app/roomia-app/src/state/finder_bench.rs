//! Latency benchmark for the Finder (`finder::search`) on a synthetic vault (issue #201).
//!
//! `finder_latency` builds deterministic candidates at 10k, 100k and 1M notes, types a few
//! queries one character at a time — an exact one, a subsequence, a typo and one that matches
//! nothing — and times every keystroke. It prints p50 and worst latency per keystroke and per
//! size, next to the core count of the machine it ran on.
//!
//! `cargo test --release --manifest-path app/roomia-app/Cargo.toml finder_latency -- --ignored --nocapture`.

use std::time::Instant;

use super::finder::{self, Candidate, Recents};
use super::memory::FINDER_ROWS;
use crate::state::memory::tests::print_table;

/// One note's owned text; `Candidate`s borrow from these so the vault lives in one place.
struct Owned {
    path: String,
    title: String,
    aliases: Vec<String>,
    link_target: String,
    links: Vec<String>,
    author: Option<String>,
    tags: Vec<String>,
    summary: Option<String>,
    body: String,
    date: Option<String>,
    written: bool,
}

/// A deterministic xorshift64* so every run builds the same vault.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, below: usize) -> usize {
        (self.next() % below.max(1) as u64) as usize
    }
}

const FOLDERS: [&str; 6] = [
    "files",
    "concepts",
    "decisions",
    "traps",
    "rules",
    "sessions",
];
const WORDS: [&str; 16] = [
    "alpha", "bravo", "cedar", "delta", "ember", "fjord", "gamma", "harbor", "iris", "jade",
    "kilo", "lumen", "maple", "nimbus", "onyx", "prism",
];

/// A synthetic vault of `n` notes. Every 499th note is a "Zephyr Compass" page so the queries
/// below have real hits at every size; the rest get word-pair titles and short bodies with a
/// few wikilinks, like `memory::tests::lite_vault` but sized for the Finder's fields.
fn vault(n: usize) -> Vec<Owned> {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15 ^ n as u64);
    (0..n)
        .map(|i| {
            let folder = FOLDERS[i % FOLDERS.len()];
            let stem = format!("note-{i}");
            let path = format!("{folder}/{stem}.md");
            let title = if i % 499 == 0 {
                format!("Zephyr Compass Ledger {i}")
            } else {
                format!(
                    "{} {} {}",
                    WORDS[i % WORDS.len()],
                    WORDS[(i / WORDS.len() + i) % WORDS.len()],
                    WORDS[rng.below(WORDS.len())]
                )
            };
            let mut body = String::new();
            for line in 0..8 {
                body.push_str(&format!(
                    "Line {line} of {stem} mixes {} words with filler text for search.\n",
                    WORDS[(i + line * 3) % WORDS.len()]
                ));
            }
            if i % 499 == 0 {
                body.push_str("The zephyr compass ledger tracks the quarter.\n");
            }
            let links: Vec<String> = (0..3).map(|_| format!("note-{}", rng.below(n))).collect();
            let aliases: Vec<String> = if i % 37 == 0 {
                vec![format!("alias-{i}")]
            } else {
                Vec::new()
            };
            let tags: Vec<String> = match i % 11 {
                0 => vec!["rebuild".to_owned()],
                1 => vec!["x".to_owned(), "rebuild".to_owned()],
                _ => Vec::new(),
            };
            Owned {
                path,
                title,
                aliases,
                link_target: stem,
                links,
                author: (i % 5 == 0).then(|| "ada".to_owned()),
                tags,
                summary: (i % 3 == 0).then(|| format!("Summary of note {i}")),
                body,
                date: Some(format!("2024-{:02}-{:02}", i % 12 + 1, i % 28 + 1)),
                written: i % 7 == 0,
            }
        })
        .collect()
}

/// Times every query at vault size `n` and returns the table rows. The owned vault, its `&str`
/// views and the `Candidate`s all live in this scope, the way `MemoryTab::finder_hits` builds
/// them on the UI thread.
fn bench_size(n: usize, queries: &[(&str, &str)]) -> Vec<Vec<String>> {
    let owned = vault(n);
    let aliases: Vec<Vec<&str>> = owned
        .iter()
        .map(|note| note.aliases.iter().map(String::as_str).collect())
        .collect();
    let tags: Vec<Vec<&str>> = owned
        .iter()
        .map(|note| note.tags.iter().map(String::as_str).collect())
        .collect();
    let notes: Vec<Candidate<'_>> = owned
        .iter()
        .enumerate()
        .map(|(i, note)| Candidate {
            path: &note.path,
            title: &note.title,
            aliases: &aliases[i],
            link_target: &note.link_target,
            links: &note.links,
            author: note.author.as_deref(),
            tags: &tags[i],
            summary: note.summary.as_deref(),
            body: &note.body,
            date: note.date.as_deref(),
            written: note.written,
        })
        .collect();
    // Warm the allocator and page the vault in before the first timed keystroke.
    let _ = finder::search("zephyr", &notes, &Recents::default(), FINDER_ROWS);
    let mut rows = Vec::new();
    let mut all = Vec::new();
    for &(label, query) in queries {
        let samples = type_query(&notes, query);
        all.extend_from_slice(&samples);
        rows.push(vec![
            n.to_string(),
            label.to_owned(),
            query.to_owned(),
            samples.len().to_string(),
            format!("{:.2}", p50(samples.clone())),
            format!("{:.2}", samples.iter().copied().fold(0.0, f64::max)),
        ]);
    }
    rows.push(vec![
        n.to_string(),
        "all".to_owned(),
        String::new(),
        all.len().to_string(),
        format!("{:.2}", p50(all.clone())),
        format!("{:.2}", all.iter().copied().fold(0.0, f64::max)),
    ]);
    eprintln!("finder_latency: {n} notes done");
    rows
}

fn ms(at: Instant) -> f64 {
    at.elapsed().as_secs_f64() * 1e3
}

fn p50(mut samples: Vec<f64>) -> f64 {
    samples.sort_by(|a, b| a.total_cmp(b));
    samples[samples.len() / 2]
}

/// Times `finder::search` for every prefix of `query`, one keystroke at a time.
fn type_query(notes: &[Candidate<'_>], query: &str) -> Vec<f64> {
    let recents = Recents::default();
    query
        .char_indices()
        .map(|(start, c)| &query[..start + c.len_utf8()])
        .map(|typed| {
            let at = Instant::now();
            let _ = finder::search(typed, notes, &recents, FINDER_ROWS);
            ms(at)
        })
        .collect()
}

#[test]
#[ignore]
fn finder_latency() {
    let queries: [(&str, &str); 4] = [
        ("exact", "Zephyr Compass"),
        ("subsequence", "zphrcmp"),
        ("typo", "compaas"),
        ("no match", "qzxjkvbnm"),
    ];
    let mut rows = Vec::new();
    for n in [10_000usize, 100_000, 1_000_000] {
        rows.extend(bench_size(n, &queries));
    }
    eprintln!(
        "finder_latency: {} cores",
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(0)
    );
    print_table(
        "finder search latency per keystroke (ms)",
        2,
        &["notes", "query", "typed", "keys", "p50 ms", "worst ms"],
        &rows,
    );
}
