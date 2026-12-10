//! Where Auto remembers its dials between launches: `hardware-auto.toml` in the roomia cache
//! folder (`$XDG_CACHE_HOME/roomia`, default `~/.cache/roomia`). Never `hardware.toml`: that file
//! is the owner's, and Auto leaves it alone so it never churns.
//!
//! A missing, unreadable or malformed file is simply "nothing remembered"; a failed write is
//! ignored. Writes go to a temp file in the same folder and are renamed over the old one.

use std::{
    io::Write,
    path::{Path, PathBuf},
};

use super::hardware_auto::AutoDials;

/// The file's name inside `<cache>/roomia`.
pub const FILE_NAME: &str = "hardware-auto.toml";

/// Least seconds between two writes; a change inside the gap waits for a later call.
pub const MIN_SAVE_GAP_S: f64 = 5.0;

/// `$XDG_CACHE_HOME/roomia/hardware-auto.toml`, else `$HOME/.cache/roomia/hardware-auto.toml`.
pub fn default_path() -> Option<PathBuf> {
    super::vault_index::cache_root().map(|root| root.join("roomia").join(FILE_NAME))
}

/// The remembered dials, or `None` when the file is missing, unreadable or malformed.
pub fn load(path: &Path) -> Option<AutoDials> {
    let text = std::fs::read_to_string(path).ok()?;
    toml::from_str(&text).ok()
}

/// Writes `dials` to `path` atomically (temp file in the same folder, then rename), creating the
/// folder when needed. It is a cache, so the data is not synced to disk: a crash at worst loses
/// the last dials, and the next launch starts from the probe.
pub fn save(path: &Path, dials: &AutoDials) -> std::io::Result<()> {
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    std::fs::create_dir_all(dir)?;
    let body = toml::to_string(dials).map_err(std::io::Error::other)?;
    let mut temp = tempfile::Builder::new()
        .prefix(".hardware-auto-")
        .suffix(".tmp")
        .tempfile_in(dir)?;
    temp.write_all(b"# Auto mode's last dials; roomia rewrites this file. Safe to delete.\n")?;
    temp.write_all(body.as_bytes())?;
    temp.persist(path).map_err(|error| error.error)?;
    Ok(())
}

/// The cache file plus what it holds as far as this run knows, so unchanged dials are never
/// written again and writes are spaced at least [`MIN_SAVE_GAP_S`] apart.
#[derive(Clone, Debug)]
pub struct AutoStore {
    path: PathBuf,
    /// The dials the file holds: read at [`AutoStore::open`], then the last ones written.
    stored: Option<AutoDials>,
    last_write_at: f64,
}

impl AutoStore {
    /// Reads the file at `path` once; the store remembers what it held.
    pub fn open(path: PathBuf) -> Self {
        let stored = load(&path);
        Self {
            path,
            stored,
            last_write_at: f64::NEG_INFINITY,
        }
    }

    /// The remembered dials, if the file held valid ones or this run wrote some.
    pub fn stored(&self) -> Option<AutoDials> {
        self.stored
    }

    /// Writes `dials` when they differ from the stored ones and the last write is at least
    /// [`MIN_SAVE_GAP_S`] old (`now_s` on the caller's monotonic clock). Returns whether a write
    /// was attempted. A failed write is ignored; the same dials are not retried until they
    /// change, so a read-only cache costs one attempt per change, not one per call.
    pub fn save_if_changed(&mut self, dials: AutoDials, now_s: f64) -> bool {
        if self.stored == Some(dials) || now_s - self.last_write_at < MIN_SAVE_GAP_S {
            return false;
        }
        let _ = save(&self.path, &dials);
        self.stored = Some(dials);
        self.last_write_at = now_s;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::hardware::Preset;

    fn dials(graph: Preset, motion: Preset, live: Preset) -> AutoDials {
        AutoDials {
            graph,
            motion,
            live,
        }
    }

    #[test]
    fn save_then_load_round_trips_and_leaves_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join(FILE_NAME);
        let wanted = dials(Preset::Medium, Preset::Light, Preset::High);
        save(&path, &wanted).unwrap();
        assert_eq!(load(&path), Some(wanted));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("graph = \"medium\""), "{text}");
        // Overwrite in place.
        let next = dials(Preset::Light, Preset::Light, Preset::Light);
        save(&path, &next).unwrap();
        assert_eq!(load(&path), Some(next));
        let names: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from(FILE_NAME)]);
    }

    #[test]
    fn a_missing_or_corrupt_file_remembers_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        assert_eq!(load(&path), None);
        for bad in [
            "not toml at all [[[",
            "graph = \"medium\"\n",
            "graph = \"turbo\"\nmotion = \"high\"\nlive = \"high\"\n",
            "graph = 3\nmotion = \"high\"\nlive = \"high\"\n",
        ] {
            std::fs::write(&path, bad).unwrap();
            assert_eq!(load(&path), None, "{bad}");
            assert_eq!(AutoStore::open(path.clone()).stored(), None, "{bad}");
        }
        // A folder where the file should be is unreadable too.
        let folder = dir.path().join("as-dir");
        std::fs::create_dir(&folder).unwrap();
        assert_eq!(load(&folder), None);
    }

    #[test]
    fn the_store_writes_only_changes_and_spaces_them_out() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let first = dials(Preset::High, Preset::High, Preset::High);
        save(&path, &first).unwrap();
        let mut store = AutoStore::open(path.clone());
        assert_eq!(store.stored(), Some(first));
        let modified = || std::fs::metadata(&path).unwrap().modified().unwrap();
        let before = modified();
        let bytes = std::fs::read(&path).unwrap();
        // The dials the file already holds are not written again.
        assert!(!store.save_if_changed(first, 100.0));
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(modified(), before);

        let lower = dials(Preset::Medium, Preset::High, Preset::High);
        assert!(store.save_if_changed(lower, 100.0));
        assert_eq!(load(&path), Some(lower));
        // Unchanged: no write, however much time passes.
        assert!(!store.save_if_changed(lower, 1_000.0));
        // A change inside the gap waits; after the gap it is written.
        let lowest = dials(Preset::Light, Preset::High, Preset::High);
        assert!(!store.save_if_changed(lowest, 100.0 + MIN_SAVE_GAP_S / 2.0));
        assert_eq!(load(&path), Some(lower));
        assert!(store.save_if_changed(lowest, 100.0 + MIN_SAVE_GAP_S));
        assert_eq!(load(&path), Some(lowest));
    }

    #[test]
    fn a_failed_write_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        // The parent "folder" is a file, so the write cannot succeed.
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, "x").unwrap();
        let path = blocker.join(FILE_NAME);
        let mut store = AutoStore::open(path.clone());
        let wanted = dials(Preset::Light, Preset::Light, Preset::Light);
        assert!(store.save_if_changed(wanted, 0.0));
        assert_eq!(load(&path), None);
        assert_eq!(std::fs::read_to_string(&blocker).unwrap(), "x");
    }

    #[test]
    fn the_default_path_is_in_the_cache_folder() {
        if let Some(path) = default_path() {
            assert!(path.ends_with(Path::new("roomia").join(FILE_NAME)));
            assert!(!path.to_string_lossy().contains("hardware.toml"));
        }
    }
}
