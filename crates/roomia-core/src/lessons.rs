use roomia_platform::fs::FileLock as _;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, OpenOptions},
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

use crate::{
    adapter::{Effort, Usage},
    cost_summary::MedianComparison,
    room::{atomic_write, warn_corrupt},
    route::valid_agent_name,
    state::UnlockOnDrop,
};

const DEFAULT_MAX_LINES: usize = 100;
const LESSON_CHARS: usize = 300;
const LOG_SUFFIX: &str = ".lessons.log";
const HEADER: &str = "# Roomia lessons v1";
const NOTIFIED_HEADER: &str = "# Roomia lessons v1 (leader notified)";

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct JobContext {
    pub job: String,
    pub model: Option<String>,
    pub effort: Option<Effort>,
    pub role: Option<String>,
    pub seconds: Option<f64>,
    #[serde(flatten)]
    pub usage: Option<Usage>,
    pub median: Option<MedianComparison>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Entry {
    pub date: NaiveDate,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub job: Option<JobContext>,
    pub text: String,
    pub automatic: bool,
}

#[derive(Serialize)]
pub struct Group {
    pub text: String,
    pub occurrences: usize,
    pub by_agent: BTreeMap<String, usize>,
    pub lines: usize,
    pub estimated_tokens: usize,
    pub card_keyword_match: bool,
    pub entries: Vec<Entry>,
}

#[derive(Serialize)]
pub struct Review {
    pub groups: Vec<Group>,
    pub lines: usize,
    pub max_lines: usize,
    pub archived: bool,
}

pub fn lesson_text(text: &str) -> Result<String> {
    let text: String = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(LESSON_CHARS)
        .collect();
    ensure!(!text.is_empty(), "the lesson is empty");
    Ok(text)
}

fn max_lines(room: &Path) -> Result<usize> {
    let text = match fs::read_to_string(room.join("room.toml")) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(DEFAULT_MAX_LINES),
        Err(error) => return Err(error.into()),
    };
    max_lines_in(&text)
}

/// `[lessons] max_lines` of room.toml `text` (or a profile's room settings).
pub(crate) fn max_lines_in(text: &str) -> Result<usize> {
    let document: toml_edit::DocumentMut = text.parse().context("could not parse room.toml")?;
    let Some(lessons) = document.get("lessons") else {
        return Ok(DEFAULT_MAX_LINES);
    };
    let table = lessons
        .as_table_like()
        .context("[lessons] must be a table")?;
    let Some(limit) = table.get("max_lines") else {
        return Ok(DEFAULT_MAX_LINES);
    };
    limit
        .as_integer()
        .and_then(|value| usize::try_from(value).ok())
        .filter(|value| *value > 0)
        .context("lessons.max_lines must be a positive integer")
}

fn read_regular(path: &Path) -> Result<Option<String>> {
    let file = match roomia_platform::fs::open_nofollow(path, OpenOptions::new().read(true)) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        file.metadata()?.is_file(),
        "{} must be a regular file",
        path.display()
    );
    let mut text = String::new();
    (&file).read_to_string(&mut text)?;
    Ok(Some(text))
}

struct AgentsDir {
    path: PathBuf,
    _lock: UnlockOnDrop,
}

impl AgentsDir {
    fn open(root: &Path, create: bool) -> Result<Option<Self>> {
        let path = root.join("agents");
        if create {
            fs::create_dir_all(root)?;
            match fs::create_dir(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
        }
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        ensure!(metadata.is_dir(), "{} must be a directory", path.display());
        let dir = roomia_platform::fs::open_dir_nofollow(&path)?;
        // Windows cannot lock a directory handle; it locks the directory's lock stream.
        #[cfg(not(windows))]
        let lock = dir;
        #[cfg(windows)]
        let lock = {
            drop(dir);
            roomia_platform::fs::open_dir_lock(&path)?
        };
        lock.lock_file()?;
        Ok(Some(Self {
            path,
            _lock: UnlockOnDrop(lock),
        }))
    }

    fn create(root: &Path) -> Result<Self> {
        Self::open(root, true)?.context("agents directory disappeared")
    }

    fn log_names(&self) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in fs::read_dir(&self.path)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            if let Some(name) = entry
                .file_name()
                .to_str()
                .and_then(|file| file.strip_suffix(LOG_SUFFIX))
                && valid_agent_name(name)
            {
                names.push(name.to_owned());
            }
        }
        names.sort_unstable();
        Ok(names)
    }

    fn log(&self, agent: &str) -> PathBuf {
        self.path.join(format!("{agent}{LOG_SUFFIX}"))
    }

    fn archive(&self, agent: &str) -> PathBuf {
        self.path.join(format!("{agent}{LOG_SUFFIX}.old"))
    }
}

#[derive(Default)]
struct Log {
    entries: Vec<Entry>,
    text: String,
    notified: bool,
}

impl Log {
    fn read(path: &Path) -> Result<Self> {
        let Some(text) = read_regular(path).with_context(|| format!("read {}", path.display()))?
        else {
            return Ok(Self::default());
        };
        let mut lines = text.lines();
        let header = lines.next();
        ensure!(
            matches!(header, Some(HEADER | NOTIFIED_HEADER)),
            "{} has an invalid lesson header",
            path.display()
        );
        // A blank or broken line (a hand edit) is skipped with a warning, so one bad line does
        // not stop every later lesson from being logged. The line stays in the file.
        let mut entries = Vec::new();
        for (index, line) in lines.enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str(line) {
                Ok(entry) => entries.push(entry),
                Err(error) => warn_corrupt(path, Some(index + 2), &format!("{error}")),
            }
        }
        let notified = header == Some(NOTIFIED_HEADER);
        Ok(Self {
            entries,
            text,
            notified,
        })
    }
}

pub fn append(room: &Path, agent: &str, entry: Entry) -> Result<()> {
    append_entries(room, agent, vec![entry])
}

pub(crate) fn append_entries(room: &Path, agent: &str, entries: Vec<Entry>) -> Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    ensure!(valid_agent_name(agent), "invalid lesson agent {agent:?}");
    let dir = AgentsDir::create(room)?;
    let path = dir.log(agent);
    let mut log = Log::read(&path)?;
    let archived = if entries.iter().any(|entry| entry.automatic) {
        let path = dir.archive(agent);
        Log::read(&path).unwrap_or_else(|error| {
            warn_corrupt(&path, None, &format!("{error:#}"));
            Log::default()
        })
    } else {
        Log::default()
    };
    let mut facts: BTreeSet<_> = log
        .entries
        .iter()
        .chain(&archived.entries)
        .filter_map(fact_key)
        .collect();
    if log.text.is_empty() {
        log.text = format!("{HEADER}\n");
    } else if !log.text.ends_with('\n') {
        log.text.push('\n');
    }
    let before = log.text.len();
    for entry in &entries {
        if let Some(key) = fact_key(entry)
            && !facts.insert(key)
        {
            continue;
        }
        log.text.push_str(&serde_json::to_string(entry)?);
        log.text.push('\n');
    }
    if log.text.len() != before {
        atomic_write(&path, log.text.as_bytes())?;
    }
    Ok(())
}

fn fact_key(entry: &Entry) -> Option<(&str, &str)> {
    let job = entry.job.as_ref()?;
    entry.automatic.then_some((&job.job, &entry.text))
}

fn normalized(text: &str) -> String {
    text.split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

fn group_key(text: &str) -> String {
    let words = normalized(text);
    if words.is_empty() {
        text.to_lowercase()
    } else {
        words
    }
}

fn keywords(normalized: &str) -> BTreeSet<&str> {
    normalized
        .split_whitespace()
        .filter(|word| {
            word.chars().count() >= 3
                && !matches!(
                    *word,
                    "and"
                        | "but"
                        | "for"
                        | "the"
                        | "this"
                        | "that"
                        | "with"
                        | "was"
                        | "were"
                        | "from"
                )
        })
        .collect()
}

pub fn review(room: &Path, agent: &str, card: &str) -> Result<Review> {
    ensure!(valid_agent_name(agent), "invalid lesson agent {agent:?}");
    let max_lines = max_lines(room)?;
    let mut review = Review {
        groups: Vec::new(),
        lines: 0,
        max_lines,
        archived: false,
    };
    let Some(dir) = AgentsDir::open(room, false)? else {
        return Ok(review);
    };
    let path = dir.log(agent);
    let log = Log::read(&path)?;
    review.lines = log.entries.len();
    let card_lines: Vec<_> = card.lines().map(normalized).collect();
    let card_words: Vec<_> = card_lines.iter().map(|line| keywords(line)).collect();
    let mut groups = BTreeMap::new();
    for entry in log.entries {
        let key = group_key(&entry.text);
        let group = groups.entry(key.clone()).or_insert_with(|| {
            let words = keywords(&key);
            Group {
                text: entry.text.clone(),
                occurrences: 0,
                by_agent: BTreeMap::new(),
                lines: 1,
                estimated_tokens: (entry.text.len() + "- \n".len()).div_ceil(4),
                card_keyword_match: !words.is_empty()
                    && card_words.iter().any(|line| words.is_subset(line)),
                entries: Vec::new(),
            }
        });
        group.entries.push(entry);
    }
    for group in groups.values_mut() {
        group.occurrences = group.entries.len();
        group.by_agent.insert(agent.to_owned(), group.occurrences);
    }
    if !groups.is_empty() {
        for name in dir.log_names()?.into_iter().filter(|name| name != agent) {
            let path = dir.log(&name);
            match Log::read(&path) {
                Ok(other) => {
                    for entry in other.entries {
                        if let Some(group) = groups.get_mut(&group_key(&entry.text)) {
                            *group.by_agent.entry(name.clone()).or_default() += 1;
                        }
                    }
                }
                Err(error) => warn_corrupt(&path, None, &format!("{error:#}")),
            }
        }
    }
    review.groups = groups.into_values().collect();
    review
        .groups
        .sort_by_key(|group| std::cmp::Reverse(group.occurrences));
    // At the limit, the same point at which `take_notices` calls the log full.
    if review.lines >= max_lines {
        // Earlier archives are kept: the active entries are appended after them.
        let archive = dir.archive(agent);
        let text = match read_regular(&archive)? {
            Some(mut old) if !old.is_empty() => {
                if !old.ends_with('\n') {
                    old.push('\n');
                }
                let entries = log.text.split_once('\n').map_or("", |(_, rest)| rest);
                old.push_str(entries);
                old
            }
            _ => log.text,
        };
        atomic_write(&archive, text.as_bytes())?;
        atomic_write(&path, format!("{HEADER}\n").as_bytes())?;
        review.archived = true;
    }
    Ok(review)
}

pub fn promote(root: &Path, agent: &str, text: &str) -> Result<PathBuf> {
    ensure!(valid_agent_name(agent), "invalid lesson agent {agent:?}");
    let text = lesson_text(text)?;
    let bullet = format!("- {text}");
    let dir = AgentsDir::create(root)?;
    let path = dir.path.join(format!("{agent}.md"));
    let mut notes = read_regular(&path)?.unwrap_or_default();
    if !notes.lines().any(|line| line == bullet) {
        if !notes.is_empty() && !notes.ends_with('\n') {
            notes.push('\n');
        }
        notes.push_str(&bullet);
        notes.push('\n');
        atomic_write(&path, notes.as_bytes())?;
    }
    Ok(path)
}

/// Claims one notice per log between rotations, shared by CLI and MCP processes.
pub fn take_notices(room: &Path) -> Result<Vec<String>> {
    let Some(dir) = AgentsDir::open(room, false)? else {
        return Ok(Vec::new());
    };
    let max_lines = max_lines(room)?;
    let mut notices = Vec::new();
    for name in dir.log_names()? {
        let path = dir.log(&name);
        let notice = (|| {
            let log = Log::read(&path)?;
            let count = log.entries.len();
            if log.notified || count < max_lines {
                return Ok(None);
            }
            let suffix = log
                .text
                .strip_prefix(HEADER)
                .context("missing lesson header")?;
            atomic_write(&path, format!("{NOTIFIED_HEADER}{suffix}").as_bytes())?;
            Ok::<_, anyhow::Error>(Some(format!(
                "{name}'s lesson log is full ({count}/{max_lines} lines). Run roomia lessons review {name}."
            )))
        })();
        match notice {
            Ok(Some(notice)) => notices.push(notice),
            Ok(None) => {}
            Err(error) => warn_corrupt(&path, None, &format!("{error:#}")),
        }
    }
    Ok(notices)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_appends_keep_every_line_and_claim_one_notice() -> Result<()> {
        let room = tempfile::tempdir()?;
        let path = room.path();
        fs::write(path.join("room.toml"), "[lessons]\nmax_lines = 1\n")?;
        std::thread::scope(|threads| -> Result<()> {
            let writers: Vec<_> = (0..8)
                .map(|index| {
                    threads.spawn(move || -> Result<Vec<String>> {
                        append(
                            path,
                            "codex",
                            Entry {
                                date: chrono::Local::now().date_naive(),
                                job: None,
                                text: format!("Observation {index}"),
                                automatic: false,
                            },
                        )?;
                        take_notices(path)
                    })
                })
                .collect();
            let mut notices = Vec::new();
            for writer in writers {
                notices.extend(writer.join().unwrap()?);
            }
            assert_eq!(notices.len(), 1);
            Ok(())
        })?;
        let reviewed = review(path, "codex", "")?;
        assert_eq!(reviewed.lines, 8);
        assert_eq!(reviewed.groups.len(), 8);
        assert!(reviewed.archived);
        Ok(())
    }

    fn entry(text: &str) -> Entry {
        Entry {
            date: chrono::Local::now().date_naive(),
            job: None,
            text: text.into(),
            automatic: false,
        }
    }

    #[test]
    fn a_bad_line_is_skipped_and_logging_goes_on() -> Result<()> {
        let room = tempfile::tempdir()?;
        let path = room.path();
        append(path, "codex", entry("First"))?;
        let log = path.join("agents/codex.lessons.log");
        let mut text = fs::read_to_string(&log)?;
        text.push_str("\nnot json\n");
        fs::write(&log, text)?;
        append(path, "codex", entry("Second"))?;
        let reviewed = review(path, "codex", "")?;
        assert_eq!(reviewed.lines, 2);
        assert!(fs::read_to_string(&log)?.contains("not json"));
        Ok(())
    }

    #[test]
    fn review_archives_at_the_notice_limit_and_keeps_older_archives() -> Result<()> {
        let room = tempfile::tempdir()?;
        let path = room.path();
        fs::write(path.join("room.toml"), "[lessons]\nmax_lines = 2\n")?;
        append(path, "codex", entry("One"))?;
        append(path, "codex", entry("Two"))?;
        assert_eq!(take_notices(path)?.len(), 1);
        // The notice said full at 2 of 2, so the review right after it archives.
        assert!(review(path, "codex", "")?.archived);
        append(path, "codex", entry("Three"))?;
        append(path, "codex", entry("Four"))?;
        assert!(review(path, "codex", "")?.archived);
        let archive = fs::read_to_string(path.join("agents/codex.lessons.log.old"))?;
        for text in ["One", "Two", "Three", "Four"] {
            assert!(archive.contains(text), "{text} missing from {archive}");
        }
        let archived = Log::read(&path.join("agents/codex.lessons.log.old"))?;
        assert_eq!(archived.entries.len(), 4);
        Ok(())
    }
}
