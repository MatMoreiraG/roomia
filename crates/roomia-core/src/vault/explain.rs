//! The plan of an explain run: source ranges packed into writer calls, and what the run is
//! expected to make and cost. No model is involved, and the same split gives the same plan.
//!
//! The estimate is calibrated on one run, the bubblewrap wiki (58 files, 68 notes, about 270
//! links). Its writers match that run. Its joining and review assume short calls that are given
//! the pages, not the long sessions of that run.

use super::ranges::{Skipped, SourceRange, Split};

/// The most source one writer call reads.
pub const CALL_BYTES: usize = 72 << 10;
/// The most ranges of one writer call, so that many small files do not make a huge reply.
pub const CALL_RANGES: usize = 20;

/// Home, the list of all files, and the decisions.
const INDEX_NOTES: usize = 3;
const LINKS_PER_NOTE: usize = 4;
const WRITERS_PER_EDITOR: usize = 4;
const WRITERS_PER_REVIEW: usize = 8;
/// As [`crate::contract::prompt_tokens`] counts them.
const BYTES_PER_TOKEN: u64 = 4;
/// Tokens a call reads besides what it is about: instructions and the agent's own prompt.
const CALL_TOKENS: u64 = 10_000;
/// Tokens written for one note.
const NOTE_TOKENS: u64 = 1_500;

/// The ranges one writer call reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Call {
    pub ranges: Vec<SourceRange>,
    pub bytes: usize,
}

/// Tokens read and written.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tokens {
    pub read: u64,
    pub written: u64,
}

/// What a run is expected to make and cost. Orders of magnitude, not a price.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Estimate {
    /// One per tracked file, one per subject, and the index pages.
    pub notes: usize,
    pub links: usize,
    pub writer_calls: usize,
    /// Calls that join the pages into subjects and index pages.
    pub editor_calls: usize,
    pub review_calls: usize,
    /// Tokens of the writer calls.
    pub writing: Tokens,
    /// Tokens of the editor and review calls.
    pub checking: Tokens,
}

impl Estimate {
    /// All the model calls of the run.
    pub fn calls(&self) -> usize {
        self.writer_calls + self.editor_calls + self.review_calls
    }
}

/// The writer calls, the paths left out, and the estimate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub calls: Vec<Call>,
    pub skipped: Vec<Skipped>,
    pub estimate: Estimate,
}

/// Plans an explain run of everything in `split`.
pub fn plan(split: Split) -> Plan {
    let files = split.files();
    let calls = pack(split.ranges);
    let estimate = estimate(files, files + split.skipped.len(), &calls);
    Plan {
        calls,
        skipped: split.skipped,
        estimate,
    }
}

/// Fills one call after another in the order given, so neighbouring files stay together.
fn pack(ranges: Vec<SourceRange>) -> Vec<Call> {
    let mut calls: Vec<Call> = Vec::new();
    for range in ranges {
        match calls.last_mut() {
            Some(call)
                if call.ranges.len() < CALL_RANGES && call.bytes + range.bytes <= CALL_BYTES =>
            {
                call.bytes += range.bytes;
                call.ranges.push(range);
            }
            _ => calls.push(Call {
                bytes: range.bytes,
                ranges: vec![range],
            }),
        }
    }
    calls
}

/// `explained` files are read by the writers; every one of the `tracked` files gets a note.
fn estimate(explained: usize, tracked: usize, calls: &[Call]) -> Estimate {
    if calls.is_empty() {
        return Estimate::default();
    }
    // About as many subjects as the square root of the files: 7 for bubblewrap's 58.
    let subjects = tracked.isqrt();
    let notes = tracked + subjects + INDEX_NOTES;
    let writer_calls = calls.len();
    let editor_calls = writer_calls.div_ceil(WRITERS_PER_EDITOR);
    let review_calls = writer_calls.div_ceil(WRITERS_PER_REVIEW);
    let source: usize = calls.iter().map(|call| call.bytes).sum();
    let pages = explained as u64 * NOTE_TOKENS;
    Estimate {
        notes,
        links: notes * LINKS_PER_NOTE,
        writer_calls,
        editor_calls,
        review_calls,
        writing: Tokens {
            read: (source as u64).div_ceil(BYTES_PER_TOKEN) + writer_calls as u64 * CALL_TOKENS,
            written: pages,
        },
        checking: Tokens {
            read: pages + (editor_calls + review_calls) as u64 * CALL_TOKENS,
            written: (subjects + INDEX_NOTES) as u64 * NOTE_TOKENS,
        },
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use anyhow::Result;

    use super::*;
    use crate::vault::{
        inventory, project_git,
        ranges::{self, SkipReason},
    };

    fn range(file: usize, bytes: usize) -> SourceRange {
        SourceRange {
            file: format!("{file:03}.c"),
            first: 1,
            last: 10,
            bytes,
        }
    }

    #[test]
    fn packing_keeps_every_range_once_in_order_and_within_limits() {
        let ranges: Vec<SourceRange> = (0..100)
            .map(|n| range(n, if n < 40 { 100 } else { 30_000 }))
            .collect();
        let calls = pack(ranges.clone());

        assert_eq!(calls[0].ranges.len(), CALL_RANGES);
        for call in &calls {
            assert!(call.ranges.len() <= CALL_RANGES);
            assert!(call.bytes <= CALL_BYTES);
            let bytes: usize = call.ranges.iter().map(|r| r.bytes).sum();
            assert_eq!(call.bytes, bytes);
        }
        let packed: Vec<SourceRange> = calls.into_iter().flat_map(|call| call.ranges).collect();
        assert_eq!(packed, ranges);
    }

    #[test]
    fn a_repository_shaped_like_bubblewrap_gets_its_notes_and_links() {
        let split = Split {
            ranges: (0..54).map(|n| range(n, 7_700)).collect(),
            skipped: (0..4)
                .map(|n| Skipped {
                    file: format!("{n}.png"),
                    reason: SkipReason::Media("png".to_owned()),
                })
                .collect(),
        };
        let found = plan(split).estimate;

        assert_eq!((found.notes, found.links), (68, 272));
        assert_eq!(
            (found.writer_calls, found.editor_calls, found.review_calls),
            (6, 2, 1)
        );
        assert_eq!(found.calls(), 9);
    }

    #[test]
    fn nothing_to_read_costs_nothing() {
        let found = plan(Split::default());
        assert_eq!(found.calls, []);
        assert_eq!(found.estimate, Estimate::default());
    }

    #[test]
    fn the_same_tree_gives_the_same_plan() -> Result<()> {
        let temp = tempfile::tempdir()?;
        for n in 0..30 {
            fs::write(temp.path().join(format!("{n}.rs")), "fn f() {}\n")?;
        }
        for args in [["init", "-q"], ["add", "-A"]] {
            let out = project_git(temp.path()).args(args).output()?;
            assert!(out.status.success());
        }
        let split = || ranges::split(temp.path(), &inventory::Options::default());
        let first = plan(split()?);
        assert_eq!(first.calls.len(), 2);
        assert_eq!(plan(split()?), first);
        Ok(())
    }

    /// `ROOMIA_EXPLAIN_REPO=DIR cargo test -p roomia-core real_run -- --ignored --nocapture`
    #[test]
    #[ignore = "needs a bubblewrap checkout in ROOMIA_EXPLAIN_REPO"]
    fn the_bubblewrap_estimate_next_to_the_real_run() -> Result<()> {
        let repository = std::env::var("ROOMIA_EXPLAIN_REPO")?;
        let split = ranges::split(Path::new(&repository), &inventory::Options::default())?;
        assert_eq!(split.files() + split.skipped.len(), 58);
        let found = plan(split);
        for skipped in &found.skipped {
            println!("skipped {}: {}", skipped.file, skipped.reason);
        }
        println!(
            "estimate: {} calls, {:#?}",
            found.estimate.calls(),
            found.estimate
        );
        println!(
            "real run: 68 notes, about 270 links, 10 calls (7 writing, 2 joining, 1 review); \
             writers read 177k and wrote 85k; joining and review read about 16.5M, almost all \
             cache, and wrote about 150k"
        );
        Ok(())
    }
}
