use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::adapter::{CallMetrics, Effort, Usage};

#[derive(Debug, Serialize, Deserialize)]
pub struct CostEntry {
    pub time: DateTime<Utc>,
    pub agent: String,
    pub model: Option<String>,
    pub effort: Option<Effort>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
    pub seconds: f64,
    pub session: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job: Option<String>,
    #[serde(flatten)]
    pub metrics: CallMetrics,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_totals: Option<Usage>,
}

impl CostEntry {
    pub(crate) fn usage(&self) -> Usage {
        Usage {
            input_tokens: self.input_tokens,
            cached_tokens: self.cached_tokens,
            output_tokens: self.output_tokens,
        }
    }
}

pub struct Room {
    path: PathBuf,
    workspace: PathBuf,
}

impl Room {
    pub fn init(path: impl AsRef<Path>) -> Result<Self> {
        Self::init_with_workspace(path, None)
    }

    pub fn init_with_workspace(path: impl AsRef<Path>, workspace: Option<&Path>) -> Result<Self> {
        let setting = workspace
            .map(|dir| -> Result<String> {
                let dir = dir.canonicalize().context("could not resolve workspace")?;
                anyhow::ensure!(dir.is_dir(), "workspace path is not a directory");
                Ok(format!("workspace = {}\n", serde_json::to_string(&dir)?))
            })
            .transpose()?;
        let path = path.as_ref();
        fs::create_dir_all(path.join("memory"))?;
        fs::create_dir_all(path.join("deliverables"))?;
        let lock = File::open(path)?;
        lock.lock()?;
        let routing = crate::route::DEFAULT_CONFIG.replacen(
            "[opencode]\n",
            "[opencode]\nmodel = \"opencode/deepseek-v4.1-flash-free\"\n",
            1,
        );
        for (name, contents) in [
            ("minutes.md", ""),
            ("board.md", ""),
            ("costs.log", ""),
            ("sessions.json", "{}\n"),
            ("routing.toml", &routing),
        ] {
            let file = path.join(name);
            if !file.try_exists()? {
                atomic_write(&file, contents.as_bytes())?;
            }
        }
        if let Some(mut setting) = setting {
            let config = path.join("room.toml");
            match fs::read_to_string(&config) {
                Ok(existing) => {
                    let mut top_level = true;
                    for line in existing.split_inclusive('\n') {
                        top_level &= !line.trim_start().starts_with('[');
                        if !top_level
                            || !line
                                .split_once('=')
                                .is_some_and(|(key, _)| key.trim() == "workspace")
                        {
                            setting.push_str(line);
                        }
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            atomic_write(&config, setting.as_bytes())?;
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
        let workspace = match fs::read_to_string(path.join("room.toml")) {
            Ok(text) => parse_workspace(&text).context("could not parse room.toml")?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        let workspace = workspace.unwrap_or_else(|| path.clone());
        Ok(Self { path, workspace })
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
                // Keep the CLI default when creating a sandbox policy for an existing room.
                atomic_write(&path, crate::route::DEFAULT_CONFIG.as_bytes())?;
            }
            Err(error) => return Err(error.into()),
        }
        Ok(path)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn workspace(&self) -> PathBuf {
        self.workspace.clone()
    }

    pub(crate) fn notes_dir(&self) -> Option<&Path> {
        (self.workspace != self.path).then_some(&self.path)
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

    pub(crate) fn costs(&self) -> Result<Vec<CostEntry>> {
        let file = File::open(self.path.join("costs.log"))?;
        file.lock_shared()?;
        BufReader::new(file)
            .lines()
            .enumerate()
            .filter_map(|(index, line)| match line {
                Ok(line) if line.trim().is_empty() => None,
                Ok(line) => Some(
                    serde_json::from_str(&line)
                        .with_context(|| format!("reading costs.log line {}", index + 1)),
                ),
                Err(error) => Some(Err(error.into())),
            })
            .collect()
    }

    pub fn cost_history(&self) -> Result<Vec<CostEntry>> {
        let mut history = self.costs()?;
        let mut previous = BTreeMap::new();
        for entry in &mut history {
            if entry.agent != "codex" || entry.job.is_some() {
                continue;
            }
            let total = entry.usage();
            if let Some(baseline) = previous.insert(entry.session.clone(), total) {
                let delta = total.since(baseline);
                entry.input_tokens = delta.input_tokens;
                entry.cached_tokens = delta.cached_tokens;
                entry.output_tokens = delta.output_tokens;
            }
        }
        Ok(history)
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

fn parse_workspace(text: &str) -> Result<Option<PathBuf>> {
    let mut workspace = None;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            break; // Only a top-level workspace setting applies to the room.
        }
        let Some(("workspace", value)) = line
            .split_once('=')
            .map(|(key, value)| (key.trim(), value.trim()))
        else {
            continue;
        };
        anyhow::ensure!(workspace.is_none(), "duplicate workspace setting");
        let (dir, rest) = if let Some(literal) = value.strip_prefix('\'') {
            let (dir, rest) = literal
                .split_once('\'')
                .context("unclosed workspace string")?;
            (PathBuf::from(dir), rest)
        } else {
            anyhow::ensure!(value.starts_with('"'), "expected a quoted workspace path");
            let mut values = serde_json::Deserializer::from_str(value).into_iter::<PathBuf>();
            let dir = values.next().context("missing workspace path")??;
            (dir, &value[values.byte_offset()..])
        };
        let rest = rest.trim_start();
        anyhow::ensure!(
            rest.is_empty() || rest.starts_with('#'),
            "unexpected text after workspace path"
        );
        anyhow::ensure!(dir.is_absolute(), "workspace path must be absolute");
        workspace = Some(dir);
    }
    Ok(workspace)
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
    fn reads_room_workspace_or_defaults_to_room() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        assert_eq!(room.workspace(), room.path());

        let config = room.path().join("room.toml");
        fs::write(&config, "# No workspace set\n")?;
        assert_eq!(Room::open(room.path())?.workspace(), room.path());

        let workspace = room.path().join("a # workspace");
        fs::create_dir(&workspace)?;
        fs::write(
            &config,
            format!(
                "# Room config\nworkspace = {} # project\n",
                serde_json::to_string(&workspace)?
            ),
        )?;
        assert_eq!(Room::open(room.path())?.workspace(), workspace);
        let mut existing = fs::read_to_string(&config)?;
        existing.push_str("[calls]\ntimeout = '30m'\n");
        fs::write(&config, existing)?;
        let room = Room::init_with_workspace(room.path(), Some(dir.path()))?;
        assert_eq!(room.workspace(), dir.path().canonicalize()?);
        assert_eq!(
            crate::call_policy::RoomPolicy::load(room.path())?.timeout,
            std::time::Duration::from_secs(1800)
        );
        Ok(())
    }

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
