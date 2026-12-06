//! One TOML settings file changed one key at a time, for the files the app edits other than
//! `settings.json` (today the theme file; later `room.toml`, `routing.toml` and `budgets.toml`).
//!
//! The text is edited with `toml_edit`, so comments, blank lines and key order survive. Before a
//! write the new text goes through the caller's reader (`check`): the real parser of that file,
//! such as the app's theme parser, which core does not have. Nothing is written when it fails, or
//! when the file changed on disk since it was read ([`SaveError::ChangedOnDisk`]).

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use toml_edit::{DocumentMut, Item};

use super::SaveError;
use crate::{
    profile::leader::{remove_item, set_item},
    room::atomic_write,
};

#[derive(Clone, Debug)]
pub struct TomlFile {
    path: PathBuf,
    /// The text read, `None` when there was no file. A save compares it with the disk.
    read: Option<String>,
    document: DocumentMut,
}

impl TomlFile {
    /// Reads the file at `path`; a missing file is an empty document. Text that is not TOML is
    /// an error. Whether the settings in it are valid is the caller's reader's business.
    pub fn load(path: &Path) -> Result<Self> {
        let read = match fs::read_to_string(path) {
            Ok(text) => Some(text),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
        };
        let document = read
            .as_deref()
            .unwrap_or_default()
            .parse::<DocumentMut>()
            .with_context(|| path.display().to_string())?;
        Ok(Self {
            path: path.to_owned(),
            read,
            document,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn exists(&self) -> bool {
        self.read.is_some()
    }

    /// The text as read or last saved; empty when there is no file.
    pub fn text(&self) -> &str {
        self.read.as_deref().unwrap_or_default()
    }

    /// Whether the file on disk differs from what was read.
    pub fn changed_on_disk(&self) -> Result<bool> {
        Ok(read_disk(&self.path)? != self.read)
    }

    /// The value the file gives a dotted key (`layout.sidebar_open`), `None` when it is not set.
    pub fn get(&self, key: &str) -> Option<&Item> {
        let mut item = self.document.as_item();
        for part in key.split('.') {
            item = item.as_table_like()?.get(part)?;
        }
        Some(item)
    }

    /// Sets a dotted key and saves, when `check` accepts the new text.
    pub fn set(
        &mut self,
        key: &str,
        value: toml_edit::Value,
        check: impl Fn(&str) -> Result<(), String>,
    ) -> Result<(), SaveError> {
        let mut document = self.document.clone();
        set_item(&mut document, &keys(key), Item::Value(value))
            .map_err(|error| SaveError::Invalid(format!("{error:#}")))?;
        self.save(document, check)
    }

    /// Applies `apply` to a copy of the document and saves, when `check` accepts the new text.
    pub fn edit(
        &mut self,
        apply: impl FnOnce(&mut DocumentMut) -> Result<(), String>,
        check: impl Fn(&str) -> Result<(), String>,
    ) -> Result<(), SaveError> {
        let mut document = self.document.clone();
        apply(&mut document).map_err(SaveError::Invalid)?;
        self.save(document, check)
    }

    /// [`Self::edit`] for a caller that already holds the lock of the file's folder
    /// ([`super::lock_parent`] or its own), which a second lock in the same process would wait
    /// on forever.
    pub(crate) fn edit_locked(
        &mut self,
        apply: impl FnOnce(&mut DocumentMut) -> Result<(), String>,
        check: impl Fn(&str) -> Result<(), String>,
    ) -> Result<(), SaveError> {
        let mut document = self.document.clone();
        apply(&mut document).map_err(SaveError::Invalid)?;
        self.save_locked(document, check)
    }

    /// Removes a dotted key so the reader's default applies, and saves, when `check` accepts
    /// the new text.
    pub fn unset(
        &mut self,
        key: &str,
        check: impl Fn(&str) -> Result<(), String>,
    ) -> Result<(), SaveError> {
        if self.get(key).is_none() {
            return Ok(());
        }
        let mut document = self.document.clone();
        remove_item(&mut document, &keys(key));
        self.save(document, check)
    }

    pub(crate) fn set_initial_document(&mut self, document: DocumentMut) {
        self.document = document;
    }

    fn save(
        &mut self,
        document: DocumentMut,
        check: impl Fn(&str) -> Result<(), String>,
    ) -> Result<(), SaveError> {
        // Held from the changed-on-disk check to the rename, so another writer cannot slip in.
        let _lock = super::lock_parent(&self.path)?;
        self.save_locked(document, check)
    }

    fn save_locked(
        &mut self,
        document: DocumentMut,
        check: impl Fn(&str) -> Result<(), String>,
    ) -> Result<(), SaveError> {
        let text = document.to_string();
        check(&text).map_err(SaveError::Invalid)?;
        let disk = read_disk(&self.path).map_err(|error| SaveError::Io(format!("{error:#}")))?;
        if disk != self.read {
            return Err(SaveError::ChangedOnDisk);
        }
        let io = |error: String| SaveError::Io(format!("writing {}: {error}", self.path.display()));
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(|error| io(error.to_string()))?;
        }
        atomic_write(&self.path, text.as_bytes()).map_err(|error| io(format!("{error:#}")))?;
        self.document = document;
        self.read = Some(text);
        Ok(())
    }
}

fn read_disk(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

fn keys(key: &str) -> Vec<String> {
    key.split('.').map(str::to_owned).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn accept(_: &str) -> Result<(), String> {
        Ok(())
    }

    #[test]
    fn keeps_comments_and_order_and_runs_the_reader_first() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("theme.toml");
        fs::write(&path, "# mine\n[colors]\naccent = \"#ff0000\" # red\n").unwrap();
        let mut file = TomlFile::load(&path).unwrap();
        file.set("layout.sidebar_open", false.into(), accept)
            .unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# mine\n[colors]\naccent = \"#ff0000\" # red\n\n[layout]\nsidebar_open = false\n"
        );
        assert_eq!(
            file.get("layout.sidebar_open").and_then(Item::as_bool),
            Some(false)
        );
        let refuse = |text: &str| {
            if text.contains("blue") {
                Err("accent: not a colour".to_owned())
            } else {
                Ok(())
            }
        };
        assert_eq!(
            file.set("colors.accent", "blue".into(), refuse),
            Err(SaveError::Invalid("accent: not a colour".into()))
        );
        file.unset("layout.sidebar_open", accept).unwrap();
        assert!(file.get("layout.sidebar_open").is_none());
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .contains("accent = \"#ff0000\" # red")
        );
    }

    #[test]
    fn refuses_to_overwrite_an_edit_made_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("theme.toml");
        let mut file = TomlFile::load(&path).unwrap();
        assert!(!file.exists());
        fs::write(&path, "name = \"mine\"\n").unwrap();
        assert_eq!(
            file.set("name", "other".into(), accept),
            Err(SaveError::ChangedOnDisk)
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "name = \"mine\"\n");
        let mut file = TomlFile::load(&path).unwrap();
        file.set("name", "other".into(), accept).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "name = \"other\"\n");
    }

    /// W8: the changed-on-disk check and the write run under the folder lock, so a write
    /// waits for another writer holding it instead of racing it; settings.json likewise.
    #[test]
    fn saves_wait_for_the_folder_lock() {
        use std::{sync::mpsc, thread, time::Duration};

        let dir = tempfile::tempdir().unwrap();
        let theme = dir.path().join("theme.toml");
        let settings = dir.path().join(crate::settings::FILE_NAME);
        let held = crate::settings::lock_parent(&theme).unwrap();
        let (done, finished) = mpsc::channel();
        let writer = thread::spawn(move || {
            let mut file = TomlFile::load(&theme).unwrap();
            let toml = file.set("name", "other".into(), accept);
            let mut json = crate::settings::SettingsFile::load(&settings).unwrap();
            let json = json.set("profile.default", serde_json::json!("mine"));
            let _ = done.send(());
            (toml, json)
        });
        assert!(
            finished.recv_timeout(Duration::from_millis(300)).is_err(),
            "saved while another writer held the folder lock"
        );
        assert!(!dir.path().join("theme.toml").exists());
        drop(held);
        finished.recv_timeout(Duration::from_secs(10)).unwrap();
        let (toml, json) = writer.join().unwrap();
        assert_eq!(toml, Ok(()));
        assert_ne!(json, Err(SaveError::ChangedOnDisk));
        assert!(dir.path().join("theme.toml").exists());
    }
}
