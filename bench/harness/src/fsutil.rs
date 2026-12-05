//! Copying trees and noticing changes to them.

use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};

/// Directory names never copied: build output and version control.
pub const SKIPPED: &[&str] = &["target", ".git"];

/// Copies `src` into `dst` (created if needed), overwriting files and
/// skipping `SKIPPED` directories. Symbolic links are copied as links.
pub fn copy_tree(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        let from = entry.path();
        let to = dst.join(&name);
        let kind = entry.file_type()?;
        if kind.is_dir() {
            if SKIPPED.iter().any(|s| name == *s) {
                continue;
            }
            copy_tree(&from, &to)?;
        } else if kind.is_symlink() {
            let target = fs::read_link(&from)?;
            if fs::symlink_metadata(&to).is_ok() {
                fs::remove_file(&to)?;
            }
            std::os::unix::fs::symlink(target, &to)?;
        } else {
            if fs::symlink_metadata(&to).is_ok_and(|m| m.file_type().is_symlink()) {
                fs::remove_file(&to)?;
            }
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// Copies the listed paths (relative to both roots) from `src` to `dst`.
pub fn restore(src: &Path, dst: &Path, paths: &[String]) -> io::Result<()> {
    for path in paths {
        let relative = Path::new(path);
        if relative.is_absolute() || relative.components().any(|c| c.as_os_str() == "..") {
            return Err(io::Error::other(format!(
                "restore path {path:?} must stay inside the repo"
            )));
        }
        let from = src.join(relative);
        let to = dst.join(relative);
        if from.is_dir() {
            if to.exists() {
                fs::remove_dir_all(&to)?;
            }
            copy_tree(&from, &to)?;
        } else {
            if let Some(parent) = to.parent() {
                fs::create_dir_all(parent)?;
            }
            if fs::symlink_metadata(&to).is_ok_and(|m| m.is_dir()) {
                fs::remove_dir_all(&to)?;
            } else if fs::symlink_metadata(&to).is_ok() {
                fs::remove_file(&to)?;
            }
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

fn walk(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            walk(root, &path, out)?;
        } else {
            out.push(path.strip_prefix(root).unwrap_or(&path).to_path_buf());
        }
    }
    Ok(())
}

/// A hash of every path and file content under `dir`. Any added, removed
/// or edited file changes it. Not cryptographic; it detects accidents and
/// careless agents, not a determined attacker.
pub fn fingerprint(dir: &Path) -> io::Result<u64> {
    let mut files = Vec::new();
    walk(dir, dir, &mut files)?;
    files.sort();
    let mut hasher = DefaultHasher::new();
    for file in files {
        file.hash(&mut hasher);
        let full = dir.join(&file);
        match fs::symlink_metadata(&full)?.file_type().is_symlink() {
            true => fs::read_link(&full)?.hash(&mut hasher),
            false => fs::read(&full)?.hash(&mut hasher),
        }
    }
    Ok(hasher.finish())
}

/// A fresh, empty directory under `root` named `prefix-PID-N`.
pub fn fresh_dir(root: &Path, prefix: &str) -> io::Result<PathBuf> {
    fs::create_dir_all(root)?;
    for n in 0.. {
        let dir = root.join(format!("{prefix}-{}-{n}", std::process::id()));
        match fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    unreachable!("ran out of directory names")
}
