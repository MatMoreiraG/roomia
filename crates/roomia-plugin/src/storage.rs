//! A private file-backed key-value store with atomic replacement and a per-plugin quota.

use roomia_core::platform::os::fs::FileLock as _;
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use roomia_plugin_log::sha256_hex;
use tempfile::NamedTempFile;

use crate::manifest::{Manifest, valid_id};

pub const QUOTA: u64 = 10 * 1024 * 1024;
pub const MAX_VALUE: usize = 1024 * 1024;
pub const MAX_KEY: usize = 256;
pub const MAX_RECORDS: usize = 4096;

#[derive(Debug)]
pub enum Error {
    Invalid(&'static str),
    Limit(&'static str),
    Io(io::Error),
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

type Result<T> = std::result::Result<T, Error>;

pub struct Storage {
    dir: PathBuf,
}

impl Storage {
    pub fn new(root: &Path, manifest: &Manifest) -> Result<Self> {
        valid_id(&manifest.id).map_err(|_| Error::Invalid("invalid plugin ID"))?;
        Ok(Self {
            dir: root.join(manifest.state_key().as_ref()),
        })
    }

    pub fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        validate(key, false)?;
        let Some(_lock) = self.lock(false)? else {
            return Ok(None);
        };
        let path = self.path(key);
        let Some(mut file) = open(&path)? else {
            return Ok(None);
        };
        if read_key(&mut file)? != key {
            return Err(corrupt().into());
        }
        let mut bytes = Vec::new();
        file.take((MAX_VALUE + 1) as u64).read_to_end(&mut bytes)?;
        if bytes.len() > MAX_VALUE {
            return Err(corrupt().into());
        }
        Ok(Some(bytes))
    }

    pub fn set(&self, key: &str, bytes: &[u8]) -> Result<()> {
        validate(key, false)?;
        if bytes.len() > MAX_VALUE {
            return Err(Error::Limit("storage value exceeds 1 MiB"));
        }
        let _lock = self.lock(true)?;
        let path = self.path(key);
        let mut total = (2 + key.len() + bytes.len()) as u64;
        // The new record counts toward the record cap; the record it replaces, if any,
        // does not, so replacement stays allowed at the cap.
        let mut records = 1usize;
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            if is_record(&entry)? && entry.path() != path {
                records = records.saturating_add(1);
                total = total.saturating_add(entry.metadata()?.len());
            }
        }
        if total > QUOTA {
            return Err(Error::Limit("plugin storage exceeds 10 MiB"));
        }
        if records > MAX_RECORDS {
            return Err(Error::Limit("plugin storage exceeds 4096 records"));
        }
        let mut file = NamedTempFile::new_in(&self.dir)?;
        file.write_all(&(key.len() as u16).to_le_bytes())?;
        file.write_all(key.as_bytes())?;
        file.write_all(bytes)?;
        file.as_file().sync_all()?;
        file.persist(path).map_err(|error| error.error)?;
        self.sync()?;
        Ok(())
    }

    pub fn delete(&self, key: &str) -> Result<()> {
        validate(key, false)?;
        let Some(_lock) = self.lock(false)? else {
            return Ok(());
        };
        match fs::remove_file(self.path(key)) {
            Ok(()) => self.sync()?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }

    /// The matching keys, sorted. Stops once it has one more than `max`, which is all a caller
    /// needs to detect an over-limit list without reading every record.
    pub fn list(&self, prefix: &str, max: usize) -> Result<Vec<String>> {
        validate(prefix, true)?;
        let Some(_lock) = self.lock(false)? else {
            return Ok(Vec::new());
        };
        let mut keys = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            if is_record(&entry)? {
                let key = read_key(&mut File::open(entry.path())?)?;
                if self.path(&key) != entry.path() {
                    return Err(corrupt().into());
                }
                if key.starts_with(prefix) {
                    keys.push(key);
                    if keys.len() > max {
                        break;
                    }
                }
            }
        }
        keys.sort_unstable();
        Ok(keys)
    }

    fn path(&self, key: &str) -> PathBuf {
        self.dir.join(sha256_hex(key.as_bytes()))
    }

    fn lock(&self, create: bool) -> Result<Option<File>> {
        if create {
            let mut builder = DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(&self.dir)?;
        }
        match fs::symlink_metadata(&self.dir) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Err(corrupt().into()),
            Err(error) if !create && error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        }
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.dir.join(".lock"))?;
        lock.lock_file()?;
        Ok(Some(lock))
    }

    fn sync(&self) -> io::Result<()> {
        #[cfg(unix)]
        File::open(&self.dir)?.sync_all()?;
        Ok(())
    }
}

fn validate(key: &str, prefix: bool) -> Result<()> {
    if key.len() > MAX_KEY || (!prefix && key.is_empty()) {
        return Err(Error::Invalid("storage keys must have 1 to 256 bytes"));
    }
    Ok(())
}

fn is_record(entry: &fs::DirEntry) -> io::Result<bool> {
    let name = entry.file_name();
    let record = name
        .to_str()
        .is_some_and(|name| name.len() == 64 && name.bytes().all(|byte| byte.is_ascii_hexdigit()));
    if record && !entry.file_type()?.is_file() {
        return Err(corrupt());
    }
    Ok(record)
}

fn open(path: &Path) -> io::Result<Option<File>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(Some(File::open(path)?)),
        Ok(_) => Err(corrupt()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn read_key(file: &mut File) -> io::Result<String> {
    let mut len = [0; 2];
    file.read_exact(&mut len)?;
    let len = u16::from_le_bytes(len) as usize;
    if !(1..=MAX_KEY).contains(&len) {
        return Err(corrupt());
    }
    let mut key = vec![0; len];
    file.read_exact(&mut key)?;
    String::from_utf8(key).map_err(|_| corrupt())
}

fn corrupt() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid plugin storage record")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grants::tests::manifest;

    #[test]
    fn isolated_hashed_keys_and_atomic_replacement() {
        let temp = tempfile::tempdir().unwrap();
        let mut plugin = manifest();
        let a = Storage::new(temp.path(), &plugin).unwrap();
        assert_eq!(a.dir, temp.path().join("hello"));
        plugin.origin = format!("folder-{}", "a".repeat(64));
        let b = Storage::new(temp.path(), &plugin).unwrap();
        plugin.origin = format!("folder-{}", "b".repeat(64));
        let c = Storage::new(temp.path(), &plugin).unwrap();
        a.set("../user/note", b"hi").unwrap();
        a.set("other", b"one").unwrap();
        a.set("other", b"two").unwrap();
        assert_eq!(a.list("../", usize::MAX).unwrap(), ["../user/note"]);
        assert_eq!(a.get("other").unwrap().unwrap(), b"two");
        assert_eq!(b.get("other").unwrap(), None);
        b.set("other", b"from a different source").unwrap();
        assert_eq!(c.get("other").unwrap(), None);
        assert_eq!(a.get("other").unwrap().unwrap(), b"two");
        assert!(a.path("../user/note").is_file());
        a.delete("other").unwrap();
        assert_eq!(a.get("other").unwrap(), None);
    }

    #[test]
    fn list_stops_once_over_the_key_limit() {
        let temp = tempfile::tempdir().unwrap();
        let storage = Storage::new(temp.path(), &manifest()).unwrap();
        for n in 0..5 {
            storage.set(&format!("key-{n}"), b"x").unwrap();
        }
        let all = storage.list("key-", usize::MAX).unwrap();
        assert_eq!(all, ["key-0", "key-1", "key-2", "key-3", "key-4"]);
        // One key past `max` is enough to prove the list is over the limit.
        assert_eq!(storage.list("key-", 3).unwrap().len(), 4);
        assert_eq!(storage.list("key-", 5).unwrap(), all);
    }

    #[test]
    fn concurrent_writes_respect_quota_and_failed_replacement_keeps_value() {
        let temp = tempfile::tempdir().unwrap();
        let storage = Storage::new(temp.path(), &manifest()).unwrap();
        let data = vec![42; MAX_VALUE - 16];
        std::thread::scope(|scope| {
            let data = &data;
            let storage = &storage;
            let threads: Vec<_> = (0..12)
                .map(|n| scope.spawn(move || storage.set(&n.to_string(), data)))
                .collect();
            assert_eq!(
                threads
                    .into_iter()
                    .map(|thread| thread.join().unwrap())
                    .filter(Result::is_ok)
                    .count(),
                10
            );
        });
        let key = storage.list("", usize::MAX).unwrap().pop().unwrap();
        assert!(matches!(
            storage.set(&key, &vec![0; MAX_VALUE + 1]),
            Err(Error::Limit(_))
        ));
        assert_eq!(storage.get(&key).unwrap().unwrap(), data);
        storage.set(&key, &[]).unwrap();
        storage.set("freed", &data).unwrap();
    }

    #[test]
    fn record_count_is_capped_but_replacement_still_works_at_the_cap() {
        let temp = tempfile::tempdir().unwrap();
        let storage = Storage::new(temp.path(), &manifest()).unwrap();
        for n in 0..MAX_RECORDS {
            storage.set(&format!("key-{n}"), b"x").unwrap();
        }
        assert!(matches!(
            storage.set("one-too-many", b"x"),
            Err(Error::Limit(message)) if message.contains("record")
        ));
        // Replacing an existing key stays allowed at the record cap.
        storage.set("key-0", b"y").unwrap();
        assert_eq!(storage.get("key-0").unwrap().unwrap(), b"y");
    }
}
