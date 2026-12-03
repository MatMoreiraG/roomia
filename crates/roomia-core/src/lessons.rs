use std::{
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read},
    path::Path,
};

#[cfg(target_os = "linux")]
use std::os::unix::fs::OpenOptionsExt;

use anyhow::{Context, Result, ensure};
use chrono::NaiveDate;

use crate::{quota::config_root, room::atomic_write, route::valid_agent_name, state};

pub const KEPT_LESSONS: usize = 100;
pub const LESSON_CHARS: usize = 300;
const KEPT_FACTS: usize = 40;
const FACT_CHARS: usize = 400;
const TAG: &str = "<!-- roomia-job:";
pub const FILE_BYTES: u64 =
    (KEPT_LESSONS * (LESSON_CHARS * 4 + 16) + KEPT_FACTS * (FACT_CHARS * 4 + 180)) as u64;

pub fn add_judgment(agent: &str, lesson: &str) -> Result<()> {
    let dir = config_root().context("no config directory (set HOME)")?;
    write_judgment(&dir.join("agents"), agent, lesson)
}

pub(crate) fn add_fact(
    room: &Path,
    agent: &str,
    id: &str,
    date: NaiveDate,
    lesson: &str,
) -> Result<()> {
    let dir = config_root().context("no config directory (set HOME)")?;
    // Job IDs are local to their room.
    let key = format!(
        "{}:{id}",
        state::digest(room.as_os_str().as_encoded_bytes())
    );
    write(&dir.join("agents"), agent, date, Some(&key), lesson)
}

fn fact(line: &str) -> Option<(&str, &str)> {
    let body = line.strip_prefix("- ")?.strip_prefix(TAG)?;
    body.split_once(" --> ")
}

/// Display the lesson without its on-disk deduplication key.
pub fn display(line: &str) -> String {
    fact(line).map_or_else(|| line.to_owned(), |(_, text)| format!("- {text}"))
}

pub fn write_judgment(dir: &Path, agent: &str, lesson: &str) -> Result<()> {
    write(dir, agent, chrono::Local::now().date_naive(), None, lesson)
}

fn write(dir: &Path, agent: &str, date: NaiveDate, key: Option<&str>, lesson: &str) -> Result<()> {
    ensure!(valid_agent_name(agent), "invalid lesson agent {agent:?}");
    fs::create_dir_all(dir)?;
    // Two leaders must see each other's update before replacing the file.
    let lock = File::open(dir)?;
    lock.lock()?;
    let _lock = state::UnlockOnDrop(lock);
    let path = dir.join(format!("{agent}.lessons.md"));
    let mut current = String::new();
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(target_os = "linux")]
    options.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
    #[cfg(not(target_os = "linux"))]
    if let Ok(metadata) = fs::symlink_metadata(&path) {
        ensure!(
            metadata.is_file(),
            "{} is not a regular file",
            path.display()
        );
    }
    match options.open(&path) {
        Ok(file) => {
            let metadata = file.metadata()?;
            ensure!(
                metadata.is_file(),
                "{} is not a regular file",
                path.display()
            );
            ensure!(
                metadata.len() <= FILE_BYTES,
                "{} exceeds the lesson file limit",
                path.display()
            );
            file.take(FILE_BYTES + 1).read_to_string(&mut current)?;
            ensure!(
                current.len() as u64 <= FILE_BYTES,
                "{} exceeds the lesson file limit",
                path.display()
            );
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    }
    if let Some(key) = key
        && current.lines().filter_map(fact).any(|(id, _)| id == key)
    {
        return Ok(());
    }
    let limit = if key.is_some() {
        FACT_CHARS
    } else {
        LESSON_CHARS
    };
    let lesson: String = lesson.chars().take(limit).collect();
    let line = match key {
        Some(key) => format!("- {TAG}{key} --> {date}: {lesson}"),
        None => format!("- {date}: {lesson}"),
    };
    let mut facts = 0;
    let mut judgments = 0;
    let mut kept = Vec::new();
    for line in std::iter::once(line.as_str()).chain(current.lines().rev()) {
        let (count, limit) = if fact(line).is_some() {
            (&mut facts, KEPT_FACTS)
        } else {
            (&mut judgments, KEPT_LESSONS)
        };
        if *count < limit && !line.trim().is_empty() {
            kept.push(line);
            *count += 1;
        }
    }
    kept.reverse();
    let mut text = kept.join("\n");
    text.push('\n');
    atomic_write(&path, text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn factual_lines_dedupe_and_rotate_without_evicting_judgment() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let date = chrono::Local::now().date_naive();
        write_judgment(dir.path(), "codex", "use it for reviews")?;
        for i in 0..=KEPT_FACTS {
            let key = i.to_string();
            write(dir.path(), "codex", date, Some(&key), "measured")?;
            write(dir.path(), "codex", date, Some(&key), "duplicate")?;
        }
        let text = fs::read_to_string(dir.path().join("codex.lessons.md"))?;
        assert_eq!(text.lines().count(), KEPT_FACTS + 1);
        assert!(!text.contains("duplicate") && !text.contains("roomia-job:0 "));
        assert!(text.contains("use it for reviews"));
        assert_eq!(
            display(text.lines().last().unwrap()),
            format!("- {date}: measured")
        );
        Ok(())
    }
}
