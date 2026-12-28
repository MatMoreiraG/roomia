//! The wiki's parts list: the project cut into parts a person can pick, each with what writing
//! it is expected to cost and whether its pages are still current. No model is involved, and the
//! same tree, history and record give the same list.
//!
//! A part is a crate (a folder below the root with a tracked `Cargo.toml`), else a top folder,
//! else [`ROOT_PART`] for the files at the root.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::Path,
    sync::Arc,
};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{
    explain, inventory, output, project_git,
    ranges::{self, SourceRange, Split},
    text,
};
use crate::{languages::LanguageSet, room::atomic_write};

/// The name of the record file; the caller chooses its folder.
pub const RECORDS_FILE: &str = "wiki-parts.json";
/// The part of the files that are in no folder.
pub const ROOT_PART: &str = ".";

/// When the pages of a part were last written.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Written {
    /// When the writing read the project.
    pub at: DateTime<Utc>,
    /// The project's HEAD at that moment; none before the first commit.
    pub commit: Option<String>,
}

/// Whether the pages of a part are current.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    NeverDone,
    UpToDate,
    /// The first change after the part was last written.
    OutOfDate {
        since: DateTime<Utc>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Part {
    /// A folder relative to the workspace, or [`ROOT_PART`].
    pub name: String,
    /// Tokens read and written, writing and checking together, as [`explain::plan`] estimates
    /// a run of this part alone.
    pub tokens: u64,
    pub state: State,
}

/// The parts, ordered by name, and the HEAD they were read at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listing {
    pub parts: Vec<Part>,
    /// Pass it to [`set_written`] when a writing that started from this listing is done.
    pub head: Option<String>,
}

/// Lists the parts of `workspace` that have source to explain. `records` is the record file; a
/// missing one means nothing was written.
pub fn list(workspace: &Path, records: &Path, options: &inventory::Options) -> Result<Listing> {
    let written = load(records)?;
    let head = output(project_git(workspace).args(["rev-parse", "--verify", "-q", "HEAD"]))
        .map(|out| text(&out));
    let split = ranges::split(workspace, options)?;
    let crates = crate_roots(&split.ranges);

    let mut splits: BTreeMap<String, Split> = BTreeMap::new();
    for range in split.ranges {
        let name = part_of(&range.file, &crates).to_owned();
        splits.entry(name).or_default().ranges.push(range);
    }
    for skipped in split.skipped {
        // A part with nothing to read is not listed.
        if let Some(part) = splits.get_mut(part_of(&skipped.file, &crates)) {
            part.skipped.push(skipped);
        }
    }

    let langs = options.languages.clone().unwrap_or_else(|| {
        Arc::new(match options.room.as_deref() {
            Some(room) => LanguageSet::load(Some(room)),
            None => LanguageSet::built_in(),
        })
    });
    let ignores = inventory::compile_ignore_patterns(&options.ignore);
    // Parts written together share a commit, so git is asked once for each.
    let mut histories = BTreeMap::new();
    let uncommitted = uncommitted(workspace);

    let mut parts = Vec::new();
    for (name, split) in splits {
        let state = match written.get(&name) {
            None => State::NeverDone,
            Some(record) => {
                let ours = |path: &str| {
                    part_of(path, &crates) == name
                        && inventory::ignored(path, &ignores, &langs).is_none()
                };
                let committed = histories
                    .entry(record.commit.clone())
                    .or_insert_with(|| history(workspace, record.commit.as_deref(), &head));
                let first = match committed {
                    Some(changes) => changes
                        .iter()
                        // Without a commit to start from, only the time tells old from new.
                        .filter(|(at, path)| {
                            (record.commit.is_some() || *at > record.at) && ours(path)
                        })
                        .map(|(at, _)| (*at).max(record.at))
                        .min(),
                    // The recorded commit is gone: something changed, at an unknown time.
                    None => Some(record.at),
                };
                let edited = uncommitted
                    .iter()
                    .filter(|(at, path)| *at > record.at && ours(path))
                    .map(|(at, _)| *at);
                match first.into_iter().chain(edited).min() {
                    Some(since) => State::OutOfDate { since },
                    None => State::UpToDate,
                }
            }
        };
        let estimate = explain::plan(split).estimate;
        let tokens = estimate.writing.read
            + estimate.writing.written
            + estimate.checking.read
            + estimate.checking.written;
        parts.push(Part {
            name,
            tokens,
            state,
        });
    }
    Ok(Listing { parts, head })
}

/// Records that the pages of `names` were written from the project as it was `at` that time,
/// with HEAD at `commit` ([`Listing::head`]). Other parts keep their records.
pub fn set_written(
    records: &Path,
    names: &[&str],
    at: DateTime<Utc>,
    commit: Option<&str>,
) -> Result<()> {
    let mut written = load(records)?;
    for name in names {
        let record = Written {
            at,
            commit: commit.map(str::to_owned),
        };
        written.insert((*name).to_owned(), record);
    }
    let data = serde_json::to_vec_pretty(&written)?;
    atomic_write(records, &data).with_context(|| format!("could not write {}", records.display()))
}

/// The estimated tokens of the chosen parts. It adds the rows as listed; one run over all of
/// them would share index pages and cost somewhat less.
pub fn total(parts: &[Part], chosen: &BTreeSet<String>) -> u64 {
    parts
        .iter()
        .filter(|part| chosen.contains(&part.name))
        .map(|part| part.tokens)
        .sum()
}

/// The currently listed explainable parts of `workspace` that `paths` (workspace-relative paths a
/// landed job changed, added or removed) belong to. Files the writers never read, and parts with
/// no explainable source left in `workspace`, are skipped.
pub fn changed(
    workspace: &Path,
    paths: &[String],
    options: &inventory::Options,
) -> Result<BTreeSet<String>> {
    if paths.is_empty() {
        return Ok(BTreeSet::new());
    }
    let split = ranges::split(workspace, options)?;
    let crates = crate_roots(&split.ranges);
    let listed: BTreeSet<&str> = split
        .ranges
        .iter()
        .map(|range| part_of(&range.file, &crates))
        .collect();
    if listed.is_empty() {
        return Ok(BTreeSet::new());
    }
    let langs = options.languages.clone().unwrap_or_else(|| {
        Arc::new(match options.room.as_deref() {
            Some(room) => LanguageSet::load(Some(room)),
            None => LanguageSet::built_in(),
        })
    });
    let ignores = inventory::compile_ignore_patterns(&options.ignore);
    let mut out = BTreeSet::new();
    for raw in paths {
        let normalized = raw.replace('\\', "/");
        let path = normalized.trim().trim_start_matches("./").trim_matches('/');
        if path.is_empty() || inventory::ignored(path, &ignores, &langs).is_some() {
            continue;
        }
        let part = part_of(path, &crates);
        if listed.contains(part) {
            out.insert(part.to_owned());
        }
    }
    Ok(out)
}

fn load(records: &Path) -> Result<BTreeMap<String, Written>> {
    let data = match fs::read(records) {
        Ok(data) => data,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => {
            return Err(error).with_context(|| format!("could not read {}", records.display()));
        }
    };
    serde_json::from_slice(&data).with_context(|| format!("could not read {}", records.display()))
}

/// The ranges and skipped paths of the parts named. A name that no listed part has is an error.
pub(super) fn only(split: &Split, names: &BTreeSet<String>) -> Result<Split> {
    ensure!(!names.is_empty(), "name at least one part");
    let crates = crate_roots(&split.ranges);
    let listed: BTreeSet<&str> = split
        .ranges
        .iter()
        .map(|range| part_of(&range.file, &crates))
        .collect();
    if let Some(unknown) = names.iter().find(|name| !listed.contains(name.as_str())) {
        let listed: Vec<&str> = listed.into_iter().collect();
        bail!(
            "no part named {unknown}; the parts are: {}",
            listed.join(", ")
        );
    }
    let chosen = |path: &str| names.contains(part_of(path, &crates));
    Ok(Split {
        ranges: split
            .ranges
            .iter()
            .filter(|range| chosen(&range.file))
            .cloned()
            .collect(),
        skipped: split
            .skipped
            .iter()
            .filter(|skipped| chosen(&skipped.file))
            .cloned()
            .collect(),
    })
}

/// The folders below the root with a `Cargo.toml` that is explained.
pub(super) fn crate_roots<'a>(
    ranges: impl IntoIterator<Item = &'a SourceRange>,
) -> BTreeSet<String> {
    ranges
        .into_iter()
        .filter_map(|range| range.file.strip_suffix("/Cargo.toml"))
        .map(str::to_owned)
        .collect()
}

/// The part of a path: its nearest crate, else its top folder.
pub(super) fn part_of<'a>(path: &'a str, crates: &BTreeSet<String>) -> &'a str {
    let mut folder = path;
    while let Some((parent, _)) = folder.rsplit_once('/') {
        if crates.contains(parent) {
            return parent;
        }
        folder = parent;
    }
    path.split_once('/').map_or(ROOT_PART, |(top, _)| top)
}

/// Each path changed on the main line after `since` (all of it without one), with the time the
/// change arrived: a merge counts when it was merged, not when its commits were made. `None`
/// when git does not know `since`.
fn history(
    workspace: &Path,
    since: Option<&str>,
    head: &Option<String>,
) -> Option<Vec<(DateTime<Utc>, String)>> {
    if head.is_none() {
        return since.is_none().then(Vec::new);
    }
    let range = since.map_or_else(|| "HEAD".to_owned(), |since| format!("{since}..HEAD"));
    let out = output(project_git(workspace).args([
        "log",
        "--first-parent",
        "--diff-merges=first-parent",
        "--no-renames",
        "--relative",
        "--name-only",
        "-z",
        "--format=%x01%ct",
        &range,
        "--",
    ]))?;
    let mut changes = Vec::new();
    let mut time = None;
    // Git puts a NUL or a newline between the time and the names.
    for field in out.split(|byte| matches!(byte, 0 | b'\n')) {
        if let Some(seconds) = field.strip_prefix(b"\x01") {
            time = std::str::from_utf8(seconds)
                .ok()
                .and_then(|seconds| seconds.parse().ok())
                .and_then(|seconds| DateTime::from_timestamp(seconds, 0));
        } else if !field.is_empty()
            && let Some(time) = time
        {
            changes.push((time, String::from_utf8_lossy(field).into_owned()));
        }
    }
    Some(changes)
}

/// Tracked files that differ from HEAD, with their modification time. A deleted file has none
/// and counts once it is committed.
fn uncommitted(workspace: &Path) -> Vec<(DateTime<Utc>, String)> {
    let Some(out) = output(project_git(workspace).args([
        "diff",
        "--name-only",
        "--no-renames",
        "--relative",
        "-z",
        "HEAD",
        "--",
    ])) else {
        return Vec::new();
    };
    out.split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .filter_map(|path| {
            let path = String::from_utf8_lossy(path).into_owned();
            let meta = fs::symlink_metadata(workspace.join(&path)).ok()?;
            Some((DateTime::from(meta.modified().ok()?), path))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const WRITTEN: &str = "2020-01-01T00:00:00Z";

    fn time(text: &str) -> DateTime<Utc> {
        text.parse().unwrap()
    }

    fn git(workspace: &Path, date: &str, args: &[&str]) -> Result<()> {
        let out = project_git(workspace)
            .env("GIT_COMMITTER_DATE", date)
            .env("GIT_AUTHOR_DATE", date)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output()?;
        ensure!(out.status.success(), "git {args:?} failed");
        Ok(())
    }

    fn put(workspace: &Path, file: &str, content: &str) -> Result<()> {
        let path = workspace.join(file);
        fs::create_dir_all(path.parent().context("no parent")?)?;
        fs::write(path, content)?;
        Ok(())
    }

    fn commit(workspace: &Path, date: &str, file: &str, content: &str) -> Result<()> {
        put(workspace, file, content)?;
        git(workspace, date, &["add", "-A"])?;
        git(workspace, date, &["commit", "-q", "-m", file])
    }

    fn repository() -> Result<tempfile::TempDir> {
        let temp = tempfile::tempdir()?;
        git(temp.path(), WRITTEN, &["init", "-q"])?;
        for (file, content) in [
            ("README.md", "read me\n"),
            ("crates/one/Cargo.toml", "[package]\n"),
            ("crates/one/src/lib.rs", "fn one() {}\n"),
            ("crates/two/Cargo.toml", "[package]\n"),
            ("crates/two/src/lib.rs", "fn two() {}\n"),
            ("crates/notes.md", "notes\n"),
            ("docs/guide.md", "guide\n"),
            ("pictures/logo.png", "png\n"),
        ] {
            put(temp.path(), file, content)?;
        }
        git(temp.path(), WRITTEN, &["add", "-A"])?;
        git(temp.path(), WRITTEN, &["commit", "-q", "-m", "start"])?;
        Ok(temp)
    }

    fn states(listing: &Listing) -> Vec<(&str, State)> {
        listing
            .parts
            .iter()
            .map(|part| (part.name.as_str(), part.state))
            .collect()
    }

    #[test]
    fn parts_are_crates_then_top_folders_and_their_tokens_add_up() -> Result<()> {
        let temp = repository()?;
        let records = tempfile::tempdir()?;
        let records = records.path().join(RECORDS_FILE);
        let options = inventory::Options::default();
        let found = list(temp.path(), &records, &options)?;

        assert_eq!(
            states(&found),
            [
                (ROOT_PART, State::NeverDone),
                ("crates", State::NeverDone),
                ("crates/one", State::NeverDone),
                ("crates/two", State::NeverDone),
                ("docs", State::NeverDone),
            ]
        );
        assert!(found.parts.iter().all(|part| part.tokens > 0));
        let chosen = BTreeSet::from(["crates/one".to_owned(), "docs".to_owned()]);
        assert_eq!(
            total(&found.parts, &chosen),
            found.parts[2].tokens + found.parts[4].tokens
        );
        assert_eq!(total(&found.parts, &BTreeSet::new()), 0);
        assert_eq!(list(temp.path(), &records, &options)?, found);
        Ok(())
    }

    #[test]
    fn a_part_is_out_of_date_since_the_first_change_after_it_was_written() -> Result<()> {
        let temp = repository()?;
        let records = tempfile::tempdir()?;
        let records = records.path().join(RECORDS_FILE);
        let options = inventory::Options::default();
        let head = list(temp.path(), &records, &options)?.head;
        let names = ["crates/one", "crates/two"];
        set_written(&records, &names, time(WRITTEN), head.as_deref())?;

        commit(
            temp.path(),
            "2021-02-01T00:00:00Z",
            "crates/one/src/lib.rs",
            "fn a() {}\n",
        )?;
        commit(
            temp.path(),
            "2021-03-01T00:00:00Z",
            "crates/one/src/lib.rs",
            "fn b() {}\n",
        )?;
        // A file the writers never read changes nothing.
        commit(
            temp.path(),
            "2021-04-01T00:00:00Z",
            "crates/two/Cargo.lock",
            "lock\n",
        )?;
        let found = list(temp.path(), &records, &options)?;

        assert_eq!(
            states(&found)[2..4],
            [
                (
                    "crates/one",
                    State::OutOfDate {
                        since: time("2021-02-01T00:00:00Z")
                    }
                ),
                ("crates/two", State::UpToDate),
            ]
        );

        set_written(&records, &["crates/one"], Utc::now(), found.head.as_deref())?;
        let found = list(temp.path(), &records, &options)?;
        assert_eq!(states(&found)[2], ("crates/one", State::UpToDate));
        Ok(())
    }

    #[test]
    fn a_merged_change_counts_from_the_merge_and_an_uncommitted_one_counts_too() -> Result<()> {
        let temp = repository()?;
        let records = tempfile::tempdir()?;
        let records = records.path().join(RECORDS_FILE);
        let options = inventory::Options::default();
        let head = list(temp.path(), &records, &options)?.head;
        let names = ["crates/one", "docs"];
        set_written(&records, &names, time(WRITTEN), head.as_deref())?;

        git(temp.path(), WRITTEN, &["checkout", "-q", "-b", "side"])?;
        commit(
            temp.path(),
            "2019-01-01T00:00:00Z",
            "crates/one/src/lib.rs",
            "fn a() {}\n",
        )?;
        git(temp.path(), WRITTEN, &["checkout", "-q", "-"])?;
        let merged = "2021-05-01T00:00:00Z";
        git(
            temp.path(),
            merged,
            &["merge", "-q", "--no-ff", "-m", "m", "side"],
        )?;
        put(temp.path(), "docs/guide.md", "edited\n")?;
        let found = list(temp.path(), &records, &options)?;

        let states = states(&found);
        assert_eq!(
            states[2],
            (
                "crates/one",
                State::OutOfDate {
                    since: time(merged)
                }
            )
        );
        assert!(matches!(states[4], ("docs", State::OutOfDate { .. })));
        Ok(())
    }

    #[test]
    fn changed_names_only_the_explainable_parts_a_landing_touched() -> Result<()> {
        let temp = repository()?;
        let options = inventory::Options::default();
        let paths = vec![
            "crates/one/src/lib.rs".to_owned(),
            "crates/two/Cargo.lock".to_owned(),
            "pictures/logo.png".to_owned(),
            "gone/removed.rs".to_owned(),
            "./README.md".to_owned(),
        ];
        assert_eq!(
            changed(temp.path(), &paths, &options)?,
            BTreeSet::from([ROOT_PART.to_owned(), "crates/one".to_owned()])
        );
        assert!(
            changed(
                temp.path(),
                &[
                    "crates/two/Cargo.lock".to_owned(),
                    "pictures/logo.png".to_owned()
                ],
                &options
            )?
            .is_empty()
        );
        Ok(())
    }
}
