use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

use anyhow::{Result, ensure};

use crate::{room::Room, state};

pub fn path() -> Result<PathBuf> {
    Ok(state::base_path()?.join("trusted.json"))
}

pub fn entries() -> Result<BTreeSet<PathBuf>> {
    state::read_json(&path()?)
}

pub fn is_trusted(room: &Room) -> Result<bool> {
    let base = match state::base_path()?.canonicalize() {
        Ok(base) => base,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let workspace = room.workspace().canonicalize()?;
    if base.starts_with(&workspace) || base.starts_with(room.path()) {
        return Ok(false);
    }
    Ok(entries()?.contains(&workspace))
}

pub fn set(path: &Path, trusted: bool) -> Result<PathBuf> {
    let path = path.canonicalize()?;
    ensure!(path.is_dir(), "trust path must be a directory");
    let base = state::base()?;
    ensure!(
        !base.starts_with(&path),
        "roomia trust state must be outside the workspace"
    );
    state::edit_json(
        &base.join("trusted.json"),
        |paths: &mut BTreeSet<PathBuf>| {
            if trusted {
                paths.insert(path.clone());
            } else {
                paths.remove(&path);
            }
            Ok(())
        },
    )?;
    Ok(path)
}

pub fn question(path: &Path) -> String {
    format!(
        "Trust {}? roomia will apply its room settings, run backlog verify commands and pass extra CLI args.",
        path.display()
    )
}

pub fn notice(room: &Room) -> String {
    format!(
        "untrusted: ask the user to run `roomia trust {}`",
        shell_quote(&room.workspace().to_string_lossy())
    )
}

pub(crate) fn shell_quote(text: &str) -> String {
    if !text.is_empty()
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-./".contains(&byte))
    {
        text.to_owned()
    } else {
        format!("'{}'", text.replace('\'', "'\"'\"'"))
    }
}
