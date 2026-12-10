//! Caches for parsed blames (`roomia_core::blame::BlameMap`): a memory LRU and a disk store.
//!
//! **Key.** `(repo id, last commit that touched the path, path, options version)`. Unrelated
//! commits never invalidate an entry; a history rewrite only orphans old keys.
//!
//! **Disk.** `<cache>/roomia/blame/<repo-id>/<2-hex>/<key>.bin`. Each file starts with a header
//! (magic, format version, payload length, payload checksum). Writes go to a temp file in the same
//! folder and are renamed over the target. After a write the store is trimmed to its byte cap,
//! oldest atime first. A bad header, a bad checksum or an unreadable body deletes the file and
//! counts as a miss. A `VERSION` file at the store root records the format version; when it
//! differs from this build's, the whole store is wiped on open. It is a cache: anything can be
//! recomputed.
//!
//! **Privacy.** The disk holds only shas, line ranges, file names and commit times. Never the
//! commit summary, author or any task text, so a map read back from disk has empty `summary`,
//! `author` and `author_mail`; the caller refills them from git or the job records.
//!
//! **Dirty files.** A blame of uncommitted content is never written to disk. It lives only in the
//! memory LRU, under `(key, content hash)`.

// No caller until the Project view (P9c) lands.
#![allow(dead_code)]

use std::{
    collections::HashMap,
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};

use roomia_core::blame::{BlameCommit, BlameEvent, BlameHunk, BlameMap};
use serde::{Deserialize, Serialize};

use super::vault_index::hash64;

/// First bytes of every blame file.
pub const MAGIC: &[u8; 4] = b"RBLM";
/// The on-disk format version. Bump it when the header or body changes; the store is wiped.
/// 2: `previous` moved from the commit to each hunk, and file names became paths.
pub const FORMAT_VERSION: u32 = 2;
/// The folder under the roomia cache root.
pub const DIR_NAME: &str = "blame";
/// Marker file at the store root holding the format version.
const VERSION_FILE: &str = "VERSION";
/// magic + version + payload length + payload checksum.
const HEADER_LEN: usize = 4 + 4 + 8 + 8;

/// What one cached blame is for. `options_version` changes when the git flags change.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct BlameKey {
    pub repo_id: u64,
    /// `git log -1 --format=%H REV -- PATH`.
    pub last_commit: String,
    pub path: String,
    pub options_version: u32,
}

impl BlameKey {
    /// The file stem: 16 hex digits of a hash of the key's parts after the repo id.
    fn stem(&self) -> String {
        let mut bytes = self.last_commit.as_bytes().to_vec();
        bytes.push(0);
        bytes.extend_from_slice(self.path.as_bytes());
        bytes.push(0);
        bytes.extend_from_slice(&self.options_version.to_le_bytes());
        format!("{:016x}", hash64(&bytes))
    }
}

/// `$XDG_CACHE_HOME/roomia/blame`, else `$HOME/.cache/roomia/blame`.
pub fn default_root() -> Option<PathBuf> {
    super::vault_index::cache_root().map(|root| root.join("roomia").join(DIR_NAME))
}

// ---------------------------------------------------------------------------------------------
// Disk

#[derive(Serialize, Deserialize)]
struct DiskCommit {
    sha: String,
    author_time: i64,
    boundary: bool,
}

#[derive(Serialize, Deserialize)]
struct DiskBody {
    last_commit: String,
    path: String,
    options_version: u32,
    hunks: Vec<BlameHunk>,
    commits: Vec<DiskCommit>,
}

fn encode(key: &BlameKey, map: &BlameMap, version: u32) -> Option<Vec<u8>> {
    let mut commits: Vec<DiskCommit> = map
        .commits
        .values()
        .map(|commit| DiskCommit {
            sha: commit.sha.clone(),
            author_time: commit.author_time,
            boundary: commit.boundary,
        })
        .collect();
    commits.sort_by(|a, b| a.sha.cmp(&b.sha));
    let body = DiskBody {
        last_commit: key.last_commit.clone(),
        path: key.path.clone(),
        options_version: key.options_version,
        hunks: map.hunks.clone(),
        commits,
    };
    let payload = serde_json::to_vec(&body).ok()?;
    let mut bytes = Vec::with_capacity(HEADER_LEN + payload.len());
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(&version.to_le_bytes());
    bytes.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    bytes.extend_from_slice(&hash64(&payload).to_le_bytes());
    bytes.extend_from_slice(&payload);
    Some(bytes)
}

fn decode(key: &BlameKey, bytes: &[u8], version: u32) -> Option<BlameMap> {
    let header = bytes.get(..HEADER_LEN)?;
    if &header[..4] != MAGIC || header[4..8] != version.to_le_bytes() {
        return None;
    }
    let len = u64::from_le_bytes(header[8..16].try_into().ok()?);
    let checksum = u64::from_le_bytes(header[16..24].try_into().ok()?);
    let payload = bytes.get(HEADER_LEN..)?;
    if payload.len() as u64 != len || hash64(payload) != checksum {
        return None;
    }
    let body: DiskBody = serde_json::from_slice(payload).ok()?;
    if body.last_commit != key.last_commit
        || body.path != key.path
        || body.options_version != key.options_version
    {
        return None;
    }
    let mut map = BlameMap::default();
    for commit in body.commits {
        map.apply(BlameEvent::Commit(BlameCommit {
            sha: commit.sha,
            author_time: commit.author_time,
            boundary: commit.boundary,
            ..BlameCommit::default()
        }));
    }
    for hunk in body.hunks {
        map.apply(BlameEvent::Hunk(hunk));
    }
    Some(map)
}

/// The disk half: files under the store root, with a byte cap.
#[derive(Clone, Debug)]
pub struct DiskStore {
    root: PathBuf,
    version: u32,
    cap_bytes: u64,
}

impl DiskStore {
    /// Opens the store at `root` (creating it), wiping it first when its `VERSION` file differs
    /// from [`FORMAT_VERSION`]. `cap_mb` is `blame_disk_mb`.
    pub fn open(root: &Path, cap_mb: u64) -> Self {
        Self::open_with(root, FORMAT_VERSION, cap_mb.saturating_mul(1024 * 1024))
    }

    /// As [`DiskStore::open`] with an explicit format version and a cap in bytes.
    pub fn open_with(root: &Path, version: u32, cap_bytes: u64) -> Self {
        let store = Self {
            root: root.to_path_buf(),
            version,
            cap_bytes,
        };
        let marker = root.join(VERSION_FILE);
        let current = std::fs::read_to_string(&marker).ok();
        if current.as_deref().map(str::trim) != Some(version.to_string().as_str()) {
            if root.exists() {
                wipe_dir(root);
            }
            if std::fs::create_dir_all(root).is_ok() {
                let _ = std::fs::write(&marker, version.to_string());
            }
        }
        store
    }

    fn file_path(&self, key: &BlameKey) -> PathBuf {
        let stem = key.stem();
        self.root
            .join(format!("{:016x}", key.repo_id))
            .join(&stem[..2])
            .join(format!("{stem}.bin"))
    }

    /// The stored blame, or `None` on a miss. A damaged file is deleted. A hit refreshes the
    /// file's atime so the cap evicts the least recently used.
    pub fn get(&self, key: &BlameKey) -> Option<BlameMap> {
        let path = self.file_path(key);
        let bytes = std::fs::read(&path).ok()?;
        match decode(key, &bytes, self.version) {
            Some(map) => {
                set_atime(&path, SystemTime::now());
                Some(map)
            }
            None => {
                let _ = std::fs::remove_file(&path);
                None
            }
        }
    }

    /// Writes `map` atomically, then trims the store to the cap.
    pub fn put(&self, key: &BlameKey, map: &BlameMap) -> std::io::Result<()> {
        let bytes = encode(key, map, self.version)
            .ok_or_else(|| std::io::Error::other("blame not serialisable"))?;
        let path = self.file_path(key);
        let dir = path.parent().expect("file path has a parent");
        std::fs::create_dir_all(dir)?;
        let mut temp = tempfile::Builder::new()
            .prefix(".blame-")
            .suffix(".tmp")
            .tempfile_in(dir)?;
        temp.write_all(&bytes)?;
        temp.persist(&path).map_err(|error| error.error)?;
        self.trim();
        Ok(())
    }

    /// Deletes `.bin` files, oldest atime first, until the total is within the cap.
    pub fn trim(&self) {
        let mut files = Vec::new();
        collect_bins(&self.root, &mut files);
        let mut total: u64 = files.iter().map(|file| file.size).sum();
        if total <= self.cap_bytes {
            return;
        }
        files.sort_by(|a, b| (a.atime, &a.path).cmp(&(b.atime, &b.path)));
        for file in files {
            if total <= self.cap_bytes {
                break;
            }
            if std::fs::remove_file(&file.path).is_ok() {
                total = total.saturating_sub(file.size);
            }
        }
    }

    /// Total bytes of blame files held.
    pub fn size_bytes(&self) -> u64 {
        let mut files = Vec::new();
        collect_bins(&self.root, &mut files);
        files.iter().map(|file| file.size).sum()
    }
}

struct BinFile {
    path: PathBuf,
    size: u64,
    atime: SystemTime,
}

fn collect_bins(dir: &Path, out: &mut Vec<BinFile>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            collect_bins(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "bin") {
            let atime = meta
                .accessed()
                .or_else(|_| meta.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            out.push(BinFile {
                path,
                size: meta.len(),
                atime,
            });
        }
    }
}

/// Removes everything inside `dir`, keeping `dir` itself.
fn wipe_dir(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let _ = std::fs::remove_dir_all(&path);
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// Sets a file's atime (a read alone may not on a relatime mount).
fn set_atime(path: &Path, time: SystemTime) {
    if let Ok(file) = std::fs::File::options().write(true).open(path) {
        let _ = file.set_times(std::fs::FileTimes::new().set_accessed(time));
    }
}

// ---------------------------------------------------------------------------------------------
// Memory

/// Memory entries are keyed by the disk key plus, for a dirty file, a hash of its content.
type MemKey = (BlameKey, Option<u64>);

/// An LRU of parsed blames with a fixed entry count (`blame_mem_files`).
#[derive(Debug)]
pub struct MemoryLru {
    cap: usize,
    tick: u64,
    entries: HashMap<MemKey, (Arc<BlameMap>, u64)>,
}

impl MemoryLru {
    pub fn new(cap: usize) -> Self {
        Self {
            cap,
            tick: 0,
            entries: HashMap::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn get(&mut self, key: &MemKey) -> Option<Arc<BlameMap>> {
        self.tick += 1;
        let tick = self.tick;
        let entry = self.entries.get_mut(key)?;
        entry.1 = tick;
        Some(entry.0.clone())
    }

    fn put(&mut self, key: MemKey, map: Arc<BlameMap>) {
        if self.cap == 0 {
            return;
        }
        self.tick += 1;
        self.entries.insert(key, (map, self.tick));
        while self.entries.len() > self.cap {
            let oldest = self
                .entries
                .iter()
                .min_by_key(|(_, (_, tick))| *tick)
                .map(|(key, _)| key.clone());
            match oldest {
                Some(key) => {
                    self.entries.remove(&key);
                }
                None => break,
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Both together

/// The blame cache the Project tab uses: memory first, then disk for committed blames.
#[derive(Debug)]
pub struct BlameCache {
    memory: MemoryLru,
    disk: Option<DiskStore>,
}

impl BlameCache {
    pub fn new(mem_files: usize, disk: Option<DiskStore>) -> Self {
        Self {
            memory: MemoryLru::new(mem_files),
            disk,
        }
    }

    /// A committed blame: memory, then disk (a disk hit is promoted into memory).
    pub fn get(&mut self, key: &BlameKey) -> Option<Arc<BlameMap>> {
        let mem_key = (key.clone(), None);
        if let Some(map) = self.memory.get(&mem_key) {
            return Some(map);
        }
        let map = Arc::new(self.disk.as_ref()?.get(key)?);
        self.memory.put(mem_key, map.clone());
        Some(map)
    }

    /// Stores a committed blame in memory and on disk.
    pub fn put(&mut self, key: &BlameKey, map: BlameMap) -> Arc<BlameMap> {
        let map = Arc::new(map);
        if let Some(disk) = &self.disk {
            let _ = disk.put(key, &map);
        }
        self.memory.put((key.clone(), None), map.clone());
        map
    }

    /// A blame of a dirty (uncommitted) file, by its content hash. Memory only.
    pub fn get_dirty(&mut self, key: &BlameKey, content_hash: u64) -> Option<Arc<BlameMap>> {
        self.memory.get(&(key.clone(), Some(content_hash)))
    }

    /// Stores a dirty blame in memory only. It never reaches the disk.
    pub fn put_dirty(&mut self, key: &BlameKey, content_hash: u64, map: BlameMap) -> Arc<BlameMap> {
        let map = Arc::new(map);
        self.memory
            .put((key.clone(), Some(content_hash)), map.clone());
        map
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use roomia_core::blame::Previous;

    use super::*;

    const TASK_TEXT: &str = "Refactor the secret billing pipeline for ACME";

    fn key(path: &str) -> BlameKey {
        BlameKey {
            repo_id: 7,
            last_commit: "a".repeat(40),
            path: path.to_string(),
            options_version: 1,
        }
    }

    fn map(lines: u32) -> BlameMap {
        let sha = "b".repeat(40);
        let mut map = BlameMap::default();
        map.apply(BlameEvent::Commit(BlameCommit {
            sha: sha.clone(),
            author: "Roomia".into(),
            author_mail: "roomia@example.com".into(),
            author_time: 1_700_000_000,
            summary: TASK_TEXT.into(),
            boundary: false,
        }));
        map.apply(BlameEvent::Hunk(BlameHunk {
            sha,
            orig_line: 1,
            final_line: 1,
            count: lines,
            filename: "src/lib.rs".into(),
            previous: Some(Previous {
                sha: "c".repeat(40),
                path: "src/old lib.rs".into(),
            }),
        }));
        map
    }

    fn bin_files(root: &Path) -> Vec<BinFile> {
        let mut files = Vec::new();
        collect_bins(root, &mut files);
        files
    }

    #[test]
    fn hit_after_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let k = key("src/lib.rs");
        {
            let mut cache = BlameCache::new(4, Some(DiskStore::open(dir.path(), 1)));
            cache.put(&k, map(10));
        }
        let mut cache = BlameCache::new(4, Some(DiskStore::open(dir.path(), 1)));
        let got = cache.get(&k).expect("hit after reopen");
        assert_eq!(got.hunks, map(10).hunks);
        let (hunk, commit) = got.line(5).unwrap();
        assert_eq!(hunk.count, 10);
        assert_eq!(commit.author_time, 1_700_000_000);
        assert_eq!(commit.summary, "");
        assert!(cache.get(&key("other.rs")).is_none());
    }

    #[test]
    fn bad_header_deletes_and_misses() {
        let dir = tempfile::tempdir().unwrap();
        let store = DiskStore::open(dir.path(), 1);
        let k = key("src/lib.rs");
        store.put(&k, &map(3)).unwrap();
        let path = store.file_path(&k);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[0] = b'X';
        std::fs::write(&path, bytes).unwrap();
        assert!(store.get(&k).is_none());
        assert!(!path.exists());
        // A truncated file behaves the same.
        store.put(&k, &map(3)).unwrap();
        std::fs::write(&path, b"RB").unwrap();
        assert!(store.get(&k).is_none());
        assert!(!path.exists());
    }

    #[test]
    fn cap_evicts_the_oldest() {
        let dir = tempfile::tempdir().unwrap();
        let probe = DiskStore::open_with(dir.path(), FORMAT_VERSION, u64::MAX);
        let (a, b, c) = (key("a.rs"), key("b.rs"), key("c.rs"));
        probe.put(&a, &map(3)).unwrap();
        let one = probe.size_bytes();
        // Room for two files, not three.
        let store = DiskStore::open_with(dir.path(), FORMAT_VERSION, one * 2 + one / 2);
        store.put(&b, &map(3)).unwrap();
        let old = SystemTime::now() - Duration::from_secs(3600);
        set_atime(&store.file_path(&a), old);
        set_atime(&store.file_path(&b), old + Duration::from_secs(60));
        store.put(&c, &map(3)).unwrap();
        assert!(store.get(&a).is_none(), "oldest atime evicted");
        assert!(store.get(&b).is_some());
        assert!(store.get(&c).is_some());
    }

    #[test]
    fn dirty_never_reaches_disk() {
        let dir = tempfile::tempdir().unwrap();
        let mut cache = BlameCache::new(4, Some(DiskStore::open(dir.path(), 1)));
        let k = key("src/lib.rs");
        cache.put_dirty(&k, 99, map(5));
        assert!(bin_files(dir.path()).is_empty());
        assert!(cache.get_dirty(&k, 99).is_some());
        assert!(cache.get_dirty(&k, 100).is_none());
        assert!(cache.get(&k).is_none(), "dirty is not a committed hit");
    }

    #[test]
    fn no_task_text_in_file_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let store = DiskStore::open(dir.path(), 1);
        store.put(&key("src/lib.rs"), &map(5)).unwrap();
        let files = bin_files(dir.path());
        assert_eq!(files.len(), 1);
        let bytes = std::fs::read(&files[0].path).unwrap();
        let hay = String::from_utf8_lossy(&bytes);
        assert!(!hay.contains(TASK_TEXT));
        assert!(!hay.contains("Refactor"));
        assert!(!hay.contains("roomia@example.com"));
    }

    #[test]
    fn version_change_wipes_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let k = key("src/lib.rs");
        let v1 = DiskStore::open_with(dir.path(), 1, u64::MAX);
        v1.put(&k, &map(3)).unwrap();
        assert!(v1.get(&k).is_some());
        let v2 = DiskStore::open_with(dir.path(), 2, u64::MAX);
        assert!(bin_files(dir.path()).is_empty());
        assert!(v2.get(&k).is_none());
        v2.put(&k, &map(3)).unwrap();
        // The same version again keeps the files.
        let again = DiskStore::open_with(dir.path(), 2, u64::MAX);
        assert!(again.get(&k).is_some());
    }

    #[test]
    fn memory_lru_evicts_least_recently_used() {
        let mut lru = MemoryLru::new(2);
        let (a, b, c) = ((key("a"), None), (key("b"), None), (key("c"), None));
        lru.put(a.clone(), Arc::new(map(1)));
        lru.put(b.clone(), Arc::new(map(1)));
        assert!(lru.get(&a).is_some());
        lru.put(c.clone(), Arc::new(map(1)));
        assert_eq!(lru.len(), 2);
        assert!(lru.get(&b).is_none());
        assert!(lru.get(&a).is_some() && lru.get(&c).is_some());
    }
}
