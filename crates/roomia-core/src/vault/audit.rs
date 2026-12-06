use std::{fs, io, path::Path};

use anyhow::{Context, Result, ensure};
use chrono::Local;
use serde::Serialize;

use super::{Vault, note::Note, write::write_numbered};
use crate::jobs::Jobs;

#[derive(Serialize)]
struct AuditEvent<'a> {
    event: &'static str,
    at: chrono::DateTime<Local>,
    path: &'a str,
    running_jobs: &'a [String],
    quarantine: Vec<String>,
}

impl Vault {
    pub(crate) fn audit_before_job(&self, id: &str) -> Result<()> {
        let _lock = self.lock()?;
        self.audit_locked(Some(id), None)
    }

    pub(crate) fn audit_after_job(&self, id: &str) -> Result<()> {
        let _lock = self.lock()?;
        self.audit_locked(None, Some(id))
    }

    /// Check the worktree and index before any trusted write. The caller holds the vault lock.
    pub(super) fn audit_locked(
        &self,
        starting: Option<&str>,
        finishing: Option<&str>,
    ) -> Result<()> {
        let room = self.root.parent().context("missing room directory")?;
        let mut running = Jobs::vault_running(room, starting)?;
        if let Some(id) = finishing.filter(|id| !running.iter().any(|job| job == *id)) {
            running.push(id.to_owned());
            running.sort();
        }
        let status = self.git_bytes(&[
            "status",
            "--porcelain=v1",
            "-z",
            "--no-renames",
            "--untracked-files=all",
        ])?;
        for entry in status
            .split(|byte| *byte == 0)
            .filter(|entry| !entry.is_empty())
        {
            let Ok(path) = std::str::from_utf8(&entry[3..]) else {
                continue;
            };
            if path.starts_with('.') || !path.ends_with(".md") {
                continue;
            }
            self.audit_note(room, path, &entry[..2], &running)?;
        }
        Ok(())
    }

    fn audit_note(&self, room: &Path, path: &str, status: &[u8], running: &[String]) -> Result<()> {
        let tree = self.git_bytes(&["ls-tree", "-z", "HEAD", "--", path])?;
        let tracked = !tree.is_empty();
        let before = if tracked {
            if !tree.starts_with(b"100") {
                return Ok(());
            }
            let before = self.git_bytes(&["show", &format!("HEAD:{path}")])?;
            if !has_writer(&before) {
                return Ok(());
            }
            Some(before)
        } else {
            if path.starts_with("user/") {
                return Ok(());
            }
            None
        };

        let worktree = self.read_vault_file(path)?;
        let staged = if matches!(status[0], b'A' | b'M' | b'T') {
            Some(self.git_bytes(&["show", &format!(":{path}")])?)
        } else {
            None
        };
        if !tracked
            && ![&worktree, &staged]
                .into_iter()
                .flatten()
                .any(|bytes| has_writer(bytes))
        {
            return Ok(());
        }

        let mut quarantine = Vec::new();
        let stem = Path::new(path)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .context("missing note name")?;
        let mut edits = Vec::new();
        for bytes in [worktree.as_deref(), staged.as_deref()]
            .into_iter()
            .flatten()
        {
            if Some(bytes) != before.as_deref() && !edits.contains(&bytes) {
                edits.push(bytes);
            }
        }
        for bytes in edits {
            if running.is_empty() {
                self.save_copy(path, &String::from_utf8_lossy(bytes))?;
            } else {
                let folder = room.join("vault-quarantine");
                match fs::create_dir(&folder) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                        ensure!(
                            fs::symlink_metadata(&folder)?.is_dir(),
                            "invalid quarantine directory"
                        );
                    }
                    Err(error) => return Err(error.into()),
                }
                quarantine.push(write_numbered(&folder, stem, bytes)?);
            }
        }
        if !running.is_empty() {
            super::metrics::append_record(
                room,
                &AuditEvent {
                    event: "vault_edit_quarantined",
                    at: Local::now(),
                    path,
                    running_jobs: running,
                    quarantine,
                },
            )?;
        }
        if tracked {
            self.git(&[
                "restore",
                "--source=HEAD",
                "--staged",
                "--worktree",
                "--",
                path,
            ])?;
        } else {
            self.git(&["reset", "--quiet", "HEAD", "--", path])?;
            if worktree.is_some() {
                fs::remove_file(self.root.join(path))?;
            }
        }
        Ok(())
    }

    fn git_bytes(&self, args: &[&str]) -> Result<Vec<u8>> {
        let out = self.vault_git().args(args).output()?;
        ensure!(
            out.status.success(),
            "vault git {:?}: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(out.stdout)
    }
}

fn has_writer(bytes: &[u8]) -> bool {
    !Note::parse(&String::from_utf8_lossy(bytes)).belongs_to_user()
}
