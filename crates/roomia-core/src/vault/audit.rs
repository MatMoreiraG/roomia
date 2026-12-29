use std::{fs, io, path::Path};

use anyhow::{Context, Result, ensure};
use chrono::Local;
use serde::Serialize;

#[cfg(test)]
use super::CODE_WRITER;
use super::{Vault, generated, note::Note, write::write_numbered};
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
        // A wiki page a stopped build left uncommitted: the next build commits it.
        if running.is_empty()
            && worktree
                .as_deref()
                .is_some_and(|bytes| super::pages::is_untouched(path, bytes))
        {
            return Ok(());
        }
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
        if let Some(before) = before.as_deref()
            && running.is_empty()
            && worktree.is_some()
            && !edits.is_empty()
            && edits_only_touch_regions(before, &edits)
        {
            return Ok(());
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

    #[cfg(test)]
    /// Check whether vault commit `rev` respects note ownership for `path`.
    ///
    /// A commit authored by `roomia` may update an agent-written note only when the change is
    /// confined to generated regions (identical once generated regions are stripped).
    pub(crate) fn audit_commit_note(&self, rev: &str, path: &str) -> Result<bool> {
        let author = String::from_utf8(self.git_bytes(&["log", "-1", "--format=%an", rev])?)?;
        let author = author.trim();

        let parent_spec = format!("{rev}^:{path}");
        let parent = self.vault_git().args(["show", &parent_spec]).output()?;
        if !parent.status.success() {
            return Ok(true);
        }
        let before = parent.stdout;
        if !has_writer(&before) {
            return Ok(true);
        }
        let Ok(before_str) = std::str::from_utf8(&before) else {
            return Ok(false);
        };
        let before_note = Note::parse(before_str);
        if before_note.writer() == Some(author)
            || (author == CODE_WRITER && super::is_code_writer(before_note.writer()))
        {
            return Ok(true);
        }

        let after_out = self
            .vault_git()
            .args(["show", &format!("{rev}:{path}")])
            .output()?;
        if !after_out.status.success() {
            return Ok(false);
        }
        let Ok(after_str) = std::str::from_utf8(&after_out.stdout) else {
            return Ok(false);
        };
        Ok(allows_region_edit(author, before_str, after_str))
    }

    fn git_bytes(&self, args: &[&str]) -> Result<Vec<u8>> {
        let out = self.vault_git().args(args).output()?;
        ensure!(
            out.status.success(),
            "vault git {:?} ({}): {}",
            args,
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(out.stdout)
    }
}

#[cfg(test)]
/// Whether `author` may replace `before` with `after` via a region-only edit on a tracked note.
pub(crate) fn allows_region_edit(author: &str, before: &str, after: &str) -> bool {
    author == CODE_WRITER
        && has_writer(before.as_bytes())
        && generated::is_region_only_edit(before, after)
}

fn edits_only_touch_regions(before: &[u8], edits: &[&[u8]]) -> bool {
    let Ok(before) = std::str::from_utf8(before) else {
        return false;
    };
    edits.iter().all(|bytes| {
        std::str::from_utf8(bytes).is_ok_and(|after| generated::is_region_only_edit(before, after))
    })
}

fn has_writer(bytes: &[u8]) -> bool {
    !Note::parse(&String::from_utf8_lossy(bytes)).belongs_to_user()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use tempfile::TempDir;

    use super::*;

    struct TestVault {
        _dir: TempDir,
        room: PathBuf,
        vault: Vault,
    }

    impl TestVault {
        fn new() -> Result<Self> {
            let dir = tempfile::Builder::new().prefix("roomia-audit-").tempdir()?;
            let workspace = roomia_platform::fs::canonicalize(dir.path())?;
            let room = workspace.join(".roomia");
            fs::create_dir_all(&room)?;
            let vault = Vault::init(&room, &workspace)?;
            Ok(Self {
                _dir: dir,
                room,
                vault,
            })
        }

        fn write_note(&self, rel: &str, text: &str) -> Result<()> {
            let path = self.vault.root().join(rel);
            fs::create_dir_all(path.parent().context("missing parent")?)?;
            fs::write(path, text)?;
            Ok(())
        }

        fn read_note(&self, rel: &str) -> Result<String> {
            Ok(fs::read_to_string(self.vault.root().join(rel))?)
        }
    }

    #[test]
    fn region_only_edit_on_agent_note_is_allowed() -> Result<()> {
        let env = TestVault::new()?;
        let path = "decisions/use-regions.md";
        let original = "\
---
type: decision
summary: Keep generated regions separate from prose.
writer: codex
status: accepted
---
Keep generated regions separate from prose.

## Decision
Code only touches generated regions.

## Related
- [[vault.rs]]
";
        env.write_note(path, original)?;
        env.vault.commit("codex", "File agent note")?;

        // Inserting a generated region on disk when no job is running is accepted.
        let with_region = generated::set_region(original, "sessions", "- [[Job a1 (2026-12-06)]]");
        env.write_note(path, &with_region)?;
        env.vault.audit_locked(None, None)?;
        assert_eq!(env.read_note(path)?, with_region);
        assert!(!env.vault.root().join("user/use-regions-copy.md").exists());

        // Committing as roomia passes commit audit too.
        env.vault
            .commit_paths(CODE_WRITER, "Update generated region", &[path])?;
        assert!(env.vault.audit_commit_note("HEAD", path)?);

        // Updating the existing region is also accepted.
        let updated = generated::set_region(
            &with_region,
            "sessions",
            "- [[Job b2 (2026-12-07)]]\n- [[Job a1 (2026-12-06)]]",
        );
        env.write_note(path, &updated)?;
        env.vault.audit_locked(None, None)?;
        assert_eq!(env.read_note(path)?, updated);

        env.vault
            .commit_paths(CODE_WRITER, "Refresh generated region", &[path])?;
        assert!(env.vault.audit_commit_note("HEAD", path)?);
        Ok(())
    }

    #[test]
    fn prose_edit_outside_regions_is_detected_and_restored() -> Result<()> {
        let env = TestVault::new()?;
        let path = "decisions/use-regions.md";
        let base = "\
---
type: decision
summary: Keep generated regions separate from prose.
writer: codex
status: accepted
---
Keep generated regions separate from prose.

## Decision
Original prose.

<!-- roomia:gen sessions -->
- [[Job a1 (2026-12-06)]]
<!-- roomia:end sessions -->

## Related
- [[vault.rs]]
";
        env.write_note(path, base)?;
        env.vault.commit("codex", "File agent note")?;

        // Editing prose alongside a region edit must still be restored.
        let edited = generated::set_region(
            &base.replace("Original prose.", "Tampered prose."),
            "sessions",
            "- [[Job b2 (2026-12-07)]]",
        );
        env.write_note(path, &edited)?;
        env.vault.audit_locked(None, None)?;
        assert_eq!(env.read_note(path)?, base);
        assert!(env.vault.root().join("user/use-regions-copy.md").exists());

        // A roomia commit that changes prose fails commit audit.
        env.write_note(path, &edited)?;
        env.vault
            .commit_paths(CODE_WRITER, "Bad roomia prose edit", &[path])?;
        assert!(!env.vault.audit_commit_note("HEAD", path)?);
        Ok(())
    }

    #[test]
    fn region_edit_during_running_job_is_quarantined_and_restored() -> Result<()> {
        let env = TestVault::new()?;
        let path = "decisions/use-regions.md";
        let base = "---\ntype: decision\nsummary: Keep regions safe.\nwriter: codex\n---\nProse.\n";
        env.write_note(path, base)?;
        env.vault.commit("codex", "File agent note")?;

        let region_edit = generated::set_region(base, "sessions", "- [[Job rogue]]");
        env.write_note(path, &region_edit)?;
        env.vault.audit_after_job("job1")?;

        assert_eq!(env.read_note(path)?, base);
        assert_eq!(
            fs::read_to_string(env.room.join("vault-quarantine/use-regions.md"))?,
            region_edit
        );
        Ok(())
    }

    #[test]
    fn damaged_marker_cannot_mask_prose_edit_in_audit() -> Result<()> {
        let env = TestVault::new()?;
        let path = "decisions/use-regions.md";
        let base =
            "---\ntype: decision\nsummary: Guard markers.\nwriter: codex\n---\nOriginal prose.\n";
        env.write_note(path, base)?;
        env.vault.commit("codex", "File agent note")?;

        let disguised = "\
---
type: decision
summary: Guard markers.
writer: codex
---
<!-- roomia:gen disguise -->
Tampered prose.
";
        env.write_note(path, disguised)?;
        env.vault.audit_locked(None, None)?;
        assert_eq!(env.read_note(path)?, base);
        Ok(())
    }

    #[test]
    fn frontmatter_edit_with_region_update_is_restored() -> Result<()> {
        let env = TestVault::new()?;
        let path = "decisions/use-regions.md";
        let base = "---\ntype: decision\nsummary: Guard frontmatter.\nwriter: codex\n---\nProse.\n";
        env.write_note(path, base)?;
        env.vault.commit("codex", "File agent note")?;

        let forged = generated::set_region(
            &base.replace("writer: codex", "writer: roomia"),
            "sessions",
            "- [[Job 1]]",
        );
        env.write_note(path, &forged)?;
        env.vault.audit_locked(None, None)?;
        assert_eq!(env.read_note(path)?, base);
        Ok(())
    }
}
