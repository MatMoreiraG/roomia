use roomia_platform::fs::FileLock as _;
use std::{
    collections::HashSet,
    fs::{File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::{
    registry,
    room::{Room, warn_corrupt},
    state,
};

#[derive(Clone, Debug, Eq, Hash, PartialEq, Deserialize, Serialize)]
pub(super) struct Approval {
    file: String,
    sha256: String,
}

impl Approval {
    pub(super) fn new(path: &Path, content: &[u8]) -> Result<Self> {
        Ok(Self {
            file: path
                .file_name()
                .and_then(|name| name.to_str())
                .context("backlog filename must be UTF-8")?
                .into(),
            sha256: state::digest(content),
        })
    }
}

pub(super) fn path(room: &Room) -> Result<PathBuf> {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    room.verify_directory()?;
    let dir = state::directory("approved")?;
    state::external(&dir, room)?;
    let key = registry::storage_key(&registry::directory()?, room)?;
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    room.verify_directory()?;
    Ok(dir.join(format!("{key}.jsonl")))
}

pub(super) fn read(path: &Path) -> Result<HashSet<Approval>> {
    let file = match open(path, false) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(HashSet::new()),
        Err(error) => return Err(error.into()),
    };
    file.lock_file_shared()?;
    entries(path, &file)
}

pub(super) fn record(path: &Path, approvals: impl IntoIterator<Item = Approval>) -> Result<bool> {
    let mut file = open(path, true)?;
    file.lock_file()?;
    let mut existing = entries(path, &file)?;
    let mut data = Vec::new();
    for approval in approvals {
        if !existing.contains(&approval) {
            serde_json::to_writer(&mut data, &approval)?;
            data.push(b'\n');
            existing.insert(approval);
        }
    }
    let changed = !data.is_empty();
    if changed {
        if file.metadata()?.len() > 0 {
            file.seek(SeekFrom::End(-1))?;
            let mut last = [0];
            file.read_exact(&mut last)?;
            if last != *b"\n" {
                file.write_all(b"\n")?;
            }
        }
        file.write_all(&data)?;
        file.sync_data()?;
    }
    Ok(changed)
}

fn open(path: &Path, write: bool) -> io::Result<File> {
    roomia_platform::fs::create_private(OpenOptions::new().read(true).append(write).create(write))
        .open(path)
}

fn entries(path: &Path, file: &File) -> Result<HashSet<Approval>> {
    let mut entries = HashSet::new();
    for (index, line) in BufReader::new(file).split(b'\n').enumerate() {
        let line = line?;
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match serde_json::from_slice(&line) {
            Ok(entry) => {
                entries.insert(entry);
            }
            Err(_) => warn_corrupt(path, Some(index + 1), "invalid backlog state record"),
        }
    }
    Ok(entries)
}
