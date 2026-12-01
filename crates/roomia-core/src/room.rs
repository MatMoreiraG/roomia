use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
pub struct CostEntry {
    pub time: DateTime<Utc>,
    pub agent: String,
    pub model: Option<String>,
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
    pub seconds: f64,
    pub session: String,
}

pub struct Room {
    path: PathBuf,
}

impl Room {
    pub fn init(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        fs::create_dir_all(path.join("memory"))?;
        fs::create_dir_all(path.join("deliverables"))?;
        let lock = File::open(path)?;
        lock.lock()?;
        for (name, contents) in [
            ("minutes.md", ""),
            ("board.md", ""),
            ("costs.log", ""),
            ("sessions.json", "{}\n"),
            ("routing.toml", crate::route::DEFAULT_CONFIG),
        ] {
            let file = path.join(name);
            if !file.try_exists()? {
                atomic_write(&file, contents.as_bytes())?;
            }
        }
        Self::open(path)
    }

    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path
            .as_ref()
            .canonicalize()
            .context("could not open room")?;
        anyhow::ensure!(path.is_dir(), "room path is not a directory");
        anyhow::ensure!(
            path.join("sessions.json").is_file(),
            "room is not initialized"
        );
        Ok(Self { path })
    }

    pub(crate) fn ensure_routing_config(&self) -> Result<PathBuf> {
        let path = self.path.join("routing.toml");
        let lock = File::open(&self.path)?;
        lock.lock()?;
        match fs::symlink_metadata(&path) {
            Ok(metadata) => {
                anyhow::ensure!(metadata.is_file(), "routing.toml must be a regular file")
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                atomic_write(&path, crate::route::DEFAULT_CONFIG.as_bytes())?;
            }
            Err(error) => return Err(error.into()),
        }
        Ok(path)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn append_minutes(&self, author: &str, text: &str) -> Result<()> {
        self.append(
            "minutes.md",
            &format!("\n## {} — {author}\n\n{text}\n", Utc::now().to_rfc3339()),
        )
    }

    pub fn recent_minutes(&self, n: usize) -> Result<String> {
        if n == 0 {
            return Ok(String::new());
        }

        let mut file = File::open(self.path.join("minutes.md"))?;
        file.lock_shared()?;
        let mut text = String::new();
        file.read_to_string(&mut text)?;

        let start = text
            .rmatch_indices("\n## ")
            .filter(|&(index, heading)| {
                text[index + heading.len()..]
                    .lines()
                    .next()
                    .and_then(|line| line.split_once(" — "))
                    .is_some_and(|(time, _)| DateTime::parse_from_rfc3339(time).is_ok())
            })
            .nth(n - 1)
            .map_or(0, |(index, _)| index + 1);
        Ok(text[start..].trim_start_matches('\n').to_owned())
    }

    pub fn read_board(&self) -> Result<String> {
        Ok(fs::read_to_string(self.path.join("board.md"))?)
    }

    pub fn write_board(&self, text: &str) -> Result<()> {
        atomic_write(&self.path.join("board.md"), text.as_bytes())
    }

    pub fn log_cost(&self, entry: CostEntry) -> Result<()> {
        self.append(
            "costs.log",
            &format!("{}\n", serde_json::to_string(&entry)?),
        )
    }

    pub fn session(&self, agent: &str) -> Option<String> {
        self.read_session(agent).ok().flatten()
    }

    pub(crate) fn read_session(&self, agent: &str) -> Result<Option<String>> {
        Ok(self.sessions()?.remove(agent))
    }

    pub fn set_session(&self, agent: &str, id: &str) -> Result<()> {
        let lock = File::open(&self.path)?;
        lock.lock()?;
        let mut sessions = self.sessions()?;
        sessions.insert(agent.to_owned(), id.to_owned());
        atomic_write(
            &self.path.join("sessions.json"),
            &serde_json::to_vec(&sessions)?,
        )
    }

    pub fn sessions(&self) -> Result<BTreeMap<String, String>> {
        let file = File::open(self.path.join("sessions.json"))?;
        serde_json::from_reader(file).context("could not parse sessions.json")
    }

    pub(crate) fn append(&self, name: &str, text: &str) -> Result<()> {
        let mut file = OpenOptions::new().append(true).open(self.path.join(name))?;
        file.lock()?;
        file.write_all(text.as_bytes())?;
        Ok(())
    }
}

pub(crate) fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let parent = path.parent().context("file has no parent directory")?;
    let (temporary, mut file) = loop {
        let serial = NEXT.fetch_add(1, Ordering::Relaxed);
        let temporary = parent.join(format!(".roomia-{}-{serial}.tmp", std::process::id()));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
        {
            Ok(file) => break (temporary, file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    };
    let result = (|| {
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_preserves_state_and_sessions_round_trip() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("room");
        let room = Room::init(&path)?;
        assert!(path.join("memory").is_dir());
        assert!(path.join("deliverables").is_dir());
        room.write_board("Fixture board")?;
        room.append_minutes("tester", "Fixture entry")?;
        room.set_session("codex", "thread-1")?;
        room.set_session("claude", "thread-2")?;
        Room::init(&path)?;
        let room = Room::open(&path)?;
        assert_eq!(room.read_board()?, "Fixture board");
        assert!(fs::read_to_string(path.join("minutes.md"))?.contains("Fixture entry"));
        assert_eq!(room.session("codex").as_deref(), Some("thread-1"));
        assert_eq!(room.session("claude").as_deref(), Some("thread-2"));
        assert_eq!(room.session("agy"), None);
        Ok(())
    }
}
