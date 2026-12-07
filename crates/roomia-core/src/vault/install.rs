//! Installing the room-memory instruction block into the workspace's agent instruction files.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};

/// The line that opens the block.
const BEGIN: &str = "<!-- roomia:begin -->";
/// The line that closes the block.
const END: &str = "<!-- roomia:end -->";

/// The block written into each instruction file. `{vault_path}` is replaced by the vault's
/// absolute path.
const BLOCK: &str = r#"<!-- roomia:begin -->
## Room memory (vault)
`{vault_path}` is this project's wiki and log, shared by every agent: one note per file, command, setting, concept, decision and problem, and one note per job. Treat it as your memory of the project.
Before you change something or answer a question about it, look it up: `roomia vault find TERM` (a few lines per hit), `cat {vault_path}/files/NAME.md`, or `grep -ril TERM {vault_path}`. Notes marked [unverified] or out of date can be wrong; the code wins.
Do not edit vault files. Roomia files your final reply as the job's note. No secrets or personal data.
<!-- roomia:end -->
"#;

/// Instruction files and whether a missing one is created.
const FILES: [(&str, bool); 3] = [
    ("CLAUDE.md", true),
    ("AGENTS.md", true),
    ("GEMINI.md", false),
];

/// Adds the room-memory block to `CLAUDE.md`, `AGENTS.md` and, when it already exists,
/// `GEMINI.md` in `workspace`. A file without the block gets one appended; a file with both
/// markers has the text between them replaced. Returns the files that changed.
///
/// A file whose begin marker has no end marker after it is left as it is, and the error names
/// the file. Every file is checked before any is written.
pub fn install_block(workspace: &Path, vault: &Path) -> Result<Vec<PathBuf>> {
    let block = BLOCK.replace("{vault_path}", &absolute(vault).to_string_lossy());
    let mut planned = Vec::new();
    for (name, create) in FILES {
        let path = workspace.join(name);
        let Some(current) = read_optional(&path)? else {
            if create {
                planned.push((path, block.clone()));
            }
            continue;
        };
        let next = merge(&current, &block)
            .with_context(|| format!("could not update {}", path.display()))?;
        if next != current {
            planned.push((path, next));
        }
    }
    let mut updated = Vec::new();
    for (path, text) in planned {
        fs::write(&path, text).with_context(|| format!("could not write {}", path.display()))?;
        updated.push(path);
    }
    Ok(updated)
}

/// The file's text, or `None` when it does not exist.
fn read_optional(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("could not read {}", path.display())),
    }
}

/// `current` with the block added or replaced. Text outside the markers is copied unchanged.
fn merge(current: &str, block: &str) -> Result<String> {
    let Some(begin) = current.find(BEGIN) else {
        return Ok(append(current, block));
    };
    let after_begin = begin + BEGIN.len();
    let Some(offset) = current[after_begin..].find(END) else {
        bail!("the block starts with {BEGIN} but has no {END}");
    };
    let end = after_begin + offset + END.len();
    // Leave the newline that follows the end marker in place, so the text around the block keeps
    // its shape.
    let mut next = String::with_capacity(current.len() + block.len());
    next.push_str(&current[..begin]);
    next.push_str(block.trim_end_matches('\n'));
    next.push_str(&current[end..]);
    Ok(next)
}

/// `current` with `block` after it, on its own lines.
fn append(current: &str, block: &str) -> String {
    let mut next = String::with_capacity(current.len() + block.len() + 1);
    next.push_str(current);
    if !current.is_empty() && !current.ends_with('\n') {
        next.push('\n');
    }
    next.push_str(block);
    next
}

/// `path` made absolute against the current folder when it is relative.
fn absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_owned();
    }
    std::env::current_dir()
        .map(|dir| dir.join(path))
        .unwrap_or_else(|_| path.to_owned())
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    /// A workspace under /var/tmp, or the system temp folder when that one is not writable.
    fn workspace() -> TempDir {
        let base = Path::new("/var/tmp");
        let base = if base.is_dir() {
            base.to_owned()
        } else {
            std::env::temp_dir()
        };
        tempfile::Builder::new()
            .prefix("roomia-install-")
            .tempdir_in(base)
            .or_else(|_| tempfile::Builder::new().prefix("roomia-install-").tempdir())
            .expect("temporary folder")
    }

    fn read(dir: &TempDir, name: &str) -> String {
        fs::read_to_string(dir.path().join(name)).expect("read")
    }

    #[test]
    fn creates_the_instructions() -> Result<()> {
        let dir = workspace();
        let vault = dir.path().join(".roomia/vault");
        let updated = install_block(dir.path(), &vault)?;
        assert_eq!(updated.len(), 2);
        for name in ["CLAUDE.md", "AGENTS.md"] {
            let text = read(&dir, name);
            assert!(text.contains(BEGIN));
            assert!(text.contains(END));
            assert!(text.contains("## Room memory (vault)"));
            assert!(text.contains(&vault.display().to_string()));
        }
        Ok(())
    }

    #[test]
    fn appends_and_keeps_existing_text() -> Result<()> {
        let dir = workspace();
        let vault = dir.path().join(".roomia/vault");
        fs::write(dir.path().join("CLAUDE.md"), "# House rules\nBe kind.\n")?;
        install_block(dir.path(), &vault)?;
        let text = read(&dir, "CLAUDE.md");
        assert!(text.starts_with("# House rules\nBe kind.\n"));
        assert!(text.contains(BEGIN));
        Ok(())
    }

    #[test]
    fn replaces_an_old_block() -> Result<()> {
        let dir = workspace();
        let vault = dir.path().join(".roomia/vault");
        let old = format!("Before\n{BEGIN}\nold words\n{END}\nAfter\n");
        fs::write(dir.path().join("CLAUDE.md"), &old)?;
        install_block(dir.path(), &vault)?;
        let text = read(&dir, "CLAUDE.md");
        assert!(text.starts_with("Before\n"));
        assert!(text.ends_with("After\n"));
        assert!(!text.contains("old words"));
        assert!(text.contains("## Room memory (vault)"));
        assert_eq!(text.matches(BEGIN).count(), 1);
        Ok(())
    }

    #[test]
    fn running_twice_changes_nothing() -> Result<()> {
        let dir = workspace();
        let vault = dir.path().join(".roomia/vault");
        assert_eq!(install_block(dir.path(), &vault)?.len(), 2);
        let before = read(&dir, "CLAUDE.md");
        let second = install_block(dir.path(), &vault)?;
        assert!(second.is_empty());
        assert_eq!(read(&dir, "CLAUDE.md"), before);
        Ok(())
    }

    #[test]
    fn refuses_a_begin_without_an_end() -> Result<()> {
        let dir = workspace();
        let vault = dir.path().join(".roomia/vault");
        let broken = format!("Keep this\n{BEGIN}\ndangling words\n");
        fs::write(dir.path().join("CLAUDE.md"), &broken)?;
        let error = install_block(dir.path(), &vault).unwrap_err();
        assert!(format!("{error:#}").contains("CLAUDE.md"));
        assert_eq!(read(&dir, "CLAUDE.md"), broken);
        Ok(())
    }

    #[test]
    fn does_not_create_gemini() -> Result<()> {
        let dir = workspace();
        let vault = dir.path().join(".roomia/vault");
        install_block(dir.path(), &vault)?;
        assert!(!dir.path().join("GEMINI.md").exists());
        Ok(())
    }

    #[test]
    fn updates_an_existing_gemini() -> Result<()> {
        let dir = workspace();
        let vault = dir.path().join(".roomia/vault");
        fs::write(dir.path().join("GEMINI.md"), "Gemini notes\n")?;
        let updated = install_block(dir.path(), &vault)?;
        assert_eq!(updated.len(), 3);
        let text = read(&dir, "GEMINI.md");
        assert!(text.starts_with("Gemini notes\n"));
        assert!(text.contains(BEGIN));
        Ok(())
    }
}
