//! Source ranges: the repository cut into pieces a writer can read in one go.
//!
//! [`split`] takes every path git tracks and puts it either in ranges or in the skipped list,
//! with the reason. The ranges of a file follow each other and hold each of its lines exactly
//! once. Files are read from the working tree, as [`Vault::quote`](super::Vault::quote) reads
//! them. No model is involved, and the same tree gives the same split.

use std::{collections::BTreeMap, fmt, fs, io, path::Path, sync::Arc};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::{
    inventory::{self, Ignored},
    project_git,
};
use crate::languages::LanguageSet;

/// The most bytes of one range. A file is cut only between lines.
pub const RANGE_BYTES: usize = 32 << 10;
/// Larger files are data or generated code, not something to explain line by line.
pub const FILE_BYTES: u64 = 1 << 20;

/// Consecutive lines of one file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceRange {
    /// Relative to the workspace.
    pub file: String,
    /// 1-based, inclusive.
    pub first: usize,
    /// 1-based, inclusive.
    pub last: usize,
    pub bytes: usize,
}

/// A tracked path that no range holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skipped {
    pub file: String,
    pub reason: SkipReason,
}

/// Why a tracked path is in no range.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SkipReason {
    Symlink,
    Submodule,
    /// A part of the path is a name the inventory skips, such as `fixtures`.
    IgnoredName(String),
    LockFile,
    /// A binary or media extension.
    Media(String),
    /// A `[vault] ignore` pattern.
    Configured,
    /// Tracked, but not a file in the working tree.
    Missing,
    Unreadable(io::ErrorKind),
    /// Its size in bytes, over [`FILE_BYTES`].
    TooLarge(u64),
    Binary,
    Empty,
    /// The first line that does not fit in a range: minified or generated text.
    LongLine(usize),
    /// The name is not UTF-8, so it is listed with the odd bytes replaced.
    BadName,
    /// A line seems to hold a secret, so no part of the file goes into a prompt.
    Secret {
        kind: &'static str,
        line: usize,
    },
    /// The file no longer holds the planned lines.
    Changed,
}

impl fmt::Display for SkipReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Symlink => f.write_str("a symbolic link"),
            Self::Submodule => f.write_str("a submodule"),
            Self::IgnoredName(name) => write!(f, "`{name}` is an ignored name"),
            Self::LockFile => f.write_str("a lock file"),
            Self::Media(extension) => write!(f, "a binary or media file (.{extension})"),
            Self::Configured => f.write_str("ignored by the vault settings"),
            Self::Missing => f.write_str("not in the working tree"),
            Self::Unreadable(kind) => write!(f, "could not be read: {kind}"),
            Self::TooLarge(bytes) => write!(f, "too large ({bytes} bytes)"),
            Self::Binary => f.write_str("binary content"),
            Self::Empty => f.write_str("empty"),
            Self::LongLine(line) => write!(f, "line {line} is too long: minified or generated"),
            Self::BadName => f.write_str("its name is not UTF-8"),
            Self::Secret { kind, line } => {
                write!(f, "line {line} seems to hold a secret ({kind})")
            }
            Self::Changed => f.write_str("changed since the plan"),
        }
    }
}

impl From<Ignored<'_>> for SkipReason {
    fn from(ignored: Ignored<'_>) -> Self {
        match ignored {
            Ignored::Name(name) => Self::IgnoredName(name.to_owned()),
            Ignored::LockFile => Self::LockFile,
            Ignored::Media(extension) => Self::Media(extension.to_owned()),
            Ignored::Configured => Self::Configured,
        }
    }
}

/// Every tracked path, in ranges or skipped, ordered by path and line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Split {
    pub ranges: Vec<SourceRange>,
    pub skipped: Vec<Skipped>,
}

impl Split {
    /// How many files the ranges hold.
    pub fn files(&self) -> usize {
        self.ranges.iter().filter(|range| range.first == 1).count()
    }

    fn skip(&mut self, file: String, reason: SkipReason) {
        self.skipped.push(Skipped { file, reason });
    }
}

/// Splits the paths git tracks in `workspace`. Of `options`, only the ignore patterns, the room
/// and the languages count.
pub fn split(workspace: &Path, options: &inventory::Options) -> Result<Split> {
    let langs = options.languages.clone().unwrap_or_else(|| {
        Arc::new(match options.room.as_deref() {
            Some(room) => LanguageSet::load(Some(room)),
            None => LanguageSet::built_in(),
        })
    });
    let ignores = inventory::compile_ignore_patterns(&options.ignore);
    let root = roomia_platform::fs::canonicalize(workspace)
        .with_context(|| format!("could not open {}", workspace.display()))?;
    let out = project_git(workspace)
        .args(["ls-files", "-z", "--stage"])
        .output()
        .context("could not run git")?;
    ensure!(
        out.status.success(),
        "git ls-files failed: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );

    // `MODE OBJECT STAGE\tPATH`; a path in conflict is listed once per stage.
    let mut paths: BTreeMap<&[u8], &[u8]> = BTreeMap::new();
    for entry in out.stdout.split(|byte| *byte == 0) {
        if entry.is_empty() {
            continue;
        }
        let tab = entry
            .iter()
            .position(|byte| *byte == b'\t')
            .context("unexpected git ls-files output")?;
        paths.insert(&entry[tab + 1..], &entry[..tab]);
    }

    let mut split = Split::default();
    for (raw, stage) in paths {
        let Ok(rel) = std::str::from_utf8(raw) else {
            let lossy = String::from_utf8_lossy(raw).into_owned();
            split.skip(lossy, SkipReason::BadName);
            continue;
        };
        let text = if stage.starts_with(b"120000") {
            Err(SkipReason::Symlink)
        } else if stage.starts_with(b"160000") {
            Err(SkipReason::Submodule)
        } else if let Some(ignored) = inventory::ignored(rel, &ignores, &langs) {
            Err(ignored.into())
        } else {
            read(&root, rel)
        };
        match text.and_then(|text| cut(rel, &text)) {
            Ok(ranges) => split.ranges.extend(ranges),
            Err(reason) => split.skip(rel.to_owned(), reason),
        }
    }
    Ok(split)
}

/// The text of a tracked file, never read from outside `root`.
pub(super) fn read(root: &Path, rel: &str) -> Result<String, SkipReason> {
    let path = root.join(rel);
    let failed = |error: io::Error| match error.kind() {
        io::ErrorKind::NotFound => SkipReason::Missing,
        kind => SkipReason::Unreadable(kind),
    };
    let meta = fs::symlink_metadata(&path).map_err(failed)?;
    if meta.is_symlink() {
        return Err(SkipReason::Symlink);
    }
    if !meta.is_file() {
        return Err(SkipReason::Missing);
    }
    // A folder on the way may have become a link.
    let real = roomia_platform::fs::canonicalize(&path).map_err(failed)?;
    if !real.starts_with(root) {
        return Err(SkipReason::Symlink);
    }
    if meta.len() > FILE_BYTES {
        return Err(SkipReason::TooLarge(meta.len()));
    }
    let bytes = fs::read(&path).map_err(failed)?;
    if bytes.contains(&0) {
        return Err(SkipReason::Binary);
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Cuts a file into ranges of at most [`RANGE_BYTES`], after a blank line when one falls in the
/// second half of a range.
fn cut(rel: &str, text: &str) -> Result<Vec<SourceRange>, SkipReason> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    if lines.is_empty() {
        return Err(SkipReason::Empty);
    }
    if let Some(at) = lines.iter().position(|line| line.len() > RANGE_BYTES) {
        return Err(SkipReason::LongLine(at + 1));
    }
    let mut ranges = Vec::new();
    let mut start = 0;
    while start < lines.len() {
        let mut end = start;
        let mut bytes = 0;
        let mut blank = None;
        while end < lines.len() && bytes + lines[end].len() <= RANGE_BYTES {
            bytes += lines[end].len();
            if bytes > RANGE_BYTES / 2 && lines[end].trim().is_empty() {
                blank = Some((end + 1, bytes));
            }
            end += 1;
        }
        if end < lines.len()
            && let Some((after, kept)) = blank
        {
            (end, bytes) = (after, kept);
        }
        ranges.push(SourceRange {
            file: rel.to_owned(),
            first: start + 1,
            last: end,
            bytes,
        });
        start = end;
    }
    Ok(ranges)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    fn git(workspace: &Path, args: &[&str]) -> Result<()> {
        let out = project_git(workspace).args(args).output()?;
        ensure!(out.status.success(), "git {args:?} failed");
        Ok(())
    }

    fn repository(files: &[(&str, &[u8])]) -> Result<tempfile::TempDir> {
        let temp = tempfile::tempdir()?;
        git(temp.path(), &["init", "-q"])?;
        for (path, content) in files {
            let path = temp.path().join(path);
            fs::create_dir_all(path.parent().context("no parent")?)?;
            fs::write(path, content)?;
        }
        git(temp.path(), &["add", "-A", "-f"])?;
        Ok(temp)
    }

    fn reasons(split: &Split) -> Vec<(&str, SkipReason)> {
        split
            .skipped
            .iter()
            .map(|skipped| (skipped.file.as_str(), skipped.reason.clone()))
            .collect()
    }

    /// The ranges of `file` start at line 1, leave no gap and no overlap, and end at its end.
    fn assert_covers(split: &Split, file: &str, text: &str) {
        let lines: Vec<&str> = text.split_inclusive('\n').collect();
        let mut next = 1;
        for range in split.ranges.iter().filter(|range| range.file == file) {
            assert_eq!(range.first, next, "{file}");
            assert!(range.last >= range.first, "{file}");
            let bytes: usize = lines[range.first - 1..range.last]
                .iter()
                .map(|line| line.len())
                .sum();
            assert_eq!(range.bytes, bytes, "{file}");
            assert!(range.bytes <= RANGE_BYTES, "{file}");
            next = range.last + 1;
        }
        assert_eq!(next, lines.len() + 1, "{file}");
    }

    #[test]
    fn every_tracked_path_is_in_ranges_or_skipped_with_its_reason() -> Result<()> {
        let big: String = (0..5_000)
            .map(|n| format!("line {n} of the big file\n"))
            .collect();
        let minified = format!("ok\n{}\n", "x".repeat(RANGE_BYTES + 1));
        let huge = "0123456789\n".repeat(100_000);
        let temp = repository(&[
            ("Cargo.lock", b"lock\n"),
            ("assets/logo.PNG", b"png\n"),
            ("big.txt", big.as_bytes()),
            ("blob.dat", b"a\0b\n"),
            ("empty", b""),
            ("generated/out.rs", b"fn out() {}\n"),
            ("gone.txt", b"gone\n"),
            ("huge.sql", huge.as_bytes()),
            ("min.js", minified.as_bytes()),
            ("src/a.rs", b"fn a() {}\n\nfn b() {}"),
            ("tests/fixtures/case.txt", b"case\n"),
        ])?;
        let oid = "1234567890123456789012345678901234567890";
        let submodule = format!("160000,{oid},sub");
        git(
            temp.path(),
            &["update-index", "--add", "--cacheinfo", &submodule],
        )?;
        fs::remove_file(temp.path().join("gone.txt"))?;
        fs::write(temp.path().join("untracked.txt"), "not listed\n")?;

        let options = inventory::Options {
            ignore: vec!["generated/".to_owned()],
            ..inventory::Options::default()
        };
        let found = split(temp.path(), &options)?;

        assert_eq!(
            reasons(&found),
            [
                ("Cargo.lock", SkipReason::LockFile),
                ("assets/logo.PNG", SkipReason::Media("PNG".to_owned())),
                ("blob.dat", SkipReason::Binary),
                ("empty", SkipReason::Empty),
                ("generated/out.rs", SkipReason::Configured),
                ("gone.txt", SkipReason::Missing),
                ("huge.sql", SkipReason::TooLarge(1_100_000)),
                ("min.js", SkipReason::LongLine(2)),
                ("sub", SkipReason::Submodule),
                (
                    "tests/fixtures/case.txt",
                    SkipReason::IgnoredName("fixtures".to_owned()),
                ),
            ]
        );
        let ranged: BTreeSet<&str> = found.ranges.iter().map(|r| r.file.as_str()).collect();
        assert_eq!(ranged, BTreeSet::from(["big.txt", "src/a.rs"]));
        assert_eq!(found.files(), 2);
        let parts = found.ranges.iter().filter(|r| r.file == "big.txt");
        assert!(parts.count() > 1);
        assert_covers(&found, "big.txt", &big);
        assert_covers(&found, "src/a.rs", "fn a() {}\n\nfn b() {}");
        assert_eq!(split(temp.path(), &options)?, found);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn links_are_never_followed() -> Result<()> {
        let outside = tempfile::tempdir()?;
        fs::write(outside.path().join("secret.txt"), "outside\n")?;
        let temp = repository(&[("dir/secret.txt", b"inside\n")])?;
        std::os::unix::fs::symlink(outside.path().join("secret.txt"), temp.path().join("link"))?;
        git(temp.path(), &["add", "link"])?;
        fs::remove_dir_all(temp.path().join("dir"))?;
        std::os::unix::fs::symlink(outside.path(), temp.path().join("dir"))?;

        let found = split(temp.path(), &inventory::Options::default())?;

        assert_eq!(found.ranges, []);
        assert_eq!(
            reasons(&found),
            [
                ("dir/secret.txt", SkipReason::Symlink),
                ("link", SkipReason::Symlink),
            ]
        );
        Ok(())
    }

    #[test]
    fn line_numbers_and_bytes_hold_at_the_boundaries() {
        let cut = |text: &str| {
            cut("a.txt", text).map(|ranges| {
                ranges
                    .iter()
                    .map(|range| (range.first, range.last, range.bytes))
                    .collect::<Vec<_>>()
            })
        };

        // A final newline ends the last line; it does not start another.
        for (text, last) in [("a", 1), ("a\n", 1), ("a\r\n", 1), ("a\r\n\r\nb", 3)] {
            assert_eq!(cut(text), Ok(vec![(1, last, text.len())]), "{text:?}");
        }

        // The limit counts bytes, with the CRLF and without a final newline.
        let full = format!("{}\r\n", "é".repeat(RANGE_BYTES / 2 - 1));
        assert_eq!(
            cut(&format!("{full}x")),
            Ok(vec![(1, 1, RANGE_BYTES), (2, 2, 1)])
        );
        let filled = format!("a\r\n{}", "x".repeat(RANGE_BYTES - 3));
        assert_eq!(cut(&filled), Ok(vec![(1, 2, RANGE_BYTES)]));
        let wide = "é".repeat(RANGE_BYTES / 2);
        assert_eq!(cut(&format!("{wide}\n")), Err(SkipReason::LongLine(1)));
        assert_eq!(cut(&format!("a\r\n{wide}x")), Err(SkipReason::LongLine(2)));

        // A CRLF blank line is a place to cut.
        let (head, tail) = ("a".repeat(RANGE_BYTES / 4 * 3), "b".repeat(RANGE_BYTES / 2));
        assert_eq!(
            cut(&format!("{head}\r\n\r\n{tail}")),
            Ok(vec![(1, 2, head.len() + 4), (3, 3, tail.len())])
        );
    }

    #[test]
    fn a_long_file_is_cut_after_a_blank_line() -> Result<()> {
        let block = format!("{}\n\n", "word ".repeat(199));
        let text = block.repeat(80);
        let ranges = cut("a.txt", &text).unwrap();
        assert!(ranges.len() > 1);
        let lines: Vec<&str> = text.lines().collect();
        for range in &ranges {
            assert_eq!(lines[range.last - 1], "");
        }
        let split = Split {
            ranges,
            skipped: Vec::new(),
        };
        assert_covers(&split, "a.txt", &text);
        Ok(())
    }
}
