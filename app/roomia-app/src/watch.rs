//! Watching a file by its modification time and size, so an edit made outside the app is picked up
//! without a restart. The theme and the settings file use it; a background task polls each one
//! every `poll.files_ms`.

use std::{
    fs,
    path::{Path, PathBuf},
    time::SystemTime,
};

#[derive(Clone, Debug)]
pub struct FileWatch {
    path: Option<PathBuf>,
    /// The stamp at the last check: `None` before the first, `Some(None)` for no file.
    seen: Option<Option<(SystemTime, u64)>>,
}

impl FileWatch {
    pub fn new(path: Option<PathBuf>) -> Self {
        Self { path, seen: None }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Whether the file changed since the last call (always true on the first call). A file that
    /// appears or disappears counts as a change.
    pub fn changed(&mut self) -> bool {
        let stamp = self.path.as_deref().and_then(|path| {
            let meta = fs::metadata(path).ok()?;
            Some((meta.modified().ok()?, meta.len()))
        });
        if self.seen == Some(stamp) {
            return false;
        }
        self.seen = Some(stamp);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_each_change_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let mut watch = FileWatch::new(Some(path.clone()));
        assert!(watch.changed());
        assert!(!watch.changed());
        fs::write(&path, "{}").unwrap();
        assert!(watch.changed());
        assert!(!watch.changed());
        fs::write(&path, "{\"a\": 1}").unwrap();
        assert!(watch.changed());
        fs::remove_file(&path).unwrap();
        assert!(watch.changed());
        assert!(!watch.changed());
        let mut none = FileWatch::new(None);
        assert!(none.changed());
        assert!(!none.changed());
    }
}
