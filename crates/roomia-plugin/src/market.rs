//! Verification of detached signatures and rollback protection for marketplace feeds.
//!
//! Sign the exact UTF-8 TOML bytes. Required fields are `channel` ("verified" or
//! "community"), `generated` (u64), `timestamp` (quoted RFC 3339) and `[[entries]]`
//! with `id`, `name`, `version`, `source`, `commit` and `module_sha256`. Use `entries = []`
//! for an empty index. Only the counter determines ordering.

use roomia_core::platform::os::fs::FileLock as _;
use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use chrono::{DateTime, Utc};
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};

use crate::manifest::{is_hex, valid_id, valid_source};

pub mod client;
pub mod keys;
mod signing;
pub use signing::Command;

/// Expected signed channel. A community signature cannot promote a plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    Verified,
    Community,
}

impl Channel {
    fn feed(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Community => "community",
        }
    }
}

/// One plugin version and its immutable source and module pins.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub id: String,
    pub name: String,
    pub version: String,
    pub source: String,
    pub commit: String,
    pub module_sha256: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Document {
    channel: Channel,
    generated: u64,
    timestamp: DateTime<Utc>,
    entries: Vec<Entry>,
}

/// An authenticated index accepted against its channel's rollback state.
#[derive(Debug)]
pub struct Index(Document);

impl Index {
    /// Signed review status.
    pub fn channel(&self) -> Channel {
        self.0.channel
    }

    /// Monotonic publication counter.
    pub fn generated(&self) -> u64 {
        self.0.generated
    }

    /// Signed publication time, independent of local check time.
    pub fn timestamp(&self) -> DateTime<Utc> {
        self.0.timestamp
    }

    /// Validated pins in publication order.
    pub fn entries(&self) -> &[Entry] {
        &self.0.entries
    }
}

/// A dedicated file per feed, in a private directory controlled by the caller.
/// Reserve the sibling names `<state>.lock` and `<state>.tmp.<number>` for this file.
/// Never fall back to initialization on an error. Losing the file requires
/// trusted recovery, since an old signature alone cannot prove freshness.
#[derive(Debug, Clone, Copy)]
pub enum State<'a> {
    /// Provision once from a trusted baseline. Refuses to overwrite any file.
    Initialize(&'a Path),
    /// Require the previous checkpoint, including after a restart.
    Existing(&'a Path),
}

/// A refusal leaves the input untrusted. State I/O failures require recovery
/// before using the new document.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid Ed25519 signature")]
    Signature,
    #[error("expected UTF-8 TOML")]
    Encoding,
    #[error("invalid marketplace document: {0}")]
    Document(#[from] toml::de::Error),
    #[error("unexpected signed channel")]
    Channel,
    #[error("invalid plugin id")]
    Id,
    #[error("duplicate plugin id")]
    DuplicateId,
    #[error(
        "expected a display name of 1 to 64 characters without controls or surrounding whitespace"
    )]
    Name,
    #[error("invalid semantic version")]
    Version,
    #[error("invalid HTTPS source URL")]
    Source,
    #[error("expected a full Git commit")]
    Commit,
    #[error("invalid module SHA-256")]
    Hash,
    #[error("duplicate revoked module SHA-256")]
    DuplicateHash,
    #[error("invalid revocation reason")]
    Reason,
    #[error("generation {received} precedes accepted generation {accepted}")]
    Rollback { accepted: u64, received: u64 },
    #[error("different bytes for accepted generation {0}")]
    Conflict(u64),
    #[error("invalid rollback state or wrong feed")]
    State,
    #[error("rollback state I/O: {0}")]
    Io(#[from] io::Error),
}

/// Verify a raw detached signature with the caller's pinned key. Advance state
/// only after validating the entire index. Exact replays are idempotent.
pub fn verify(
    channel: Channel,
    key: &VerifyingKey,
    bytes: &[u8],
    signature: &[u8],
    state: State<'_>,
) -> Result<Index, Error> {
    verify_with_checkpoint(channel, key, bytes, signature, |generated| {
        state.accept(channel.feed(), key, generated, bytes)
    })
}

// Keep the signer's in-memory checkpoint private. Clients must still supply
// persistent rollback state, even on their first fetch after a restart.
fn verify_with_checkpoint(
    channel: Channel,
    key: &VerifyingKey,
    bytes: &[u8],
    signature: &[u8],
    accept: impl FnOnce(u64) -> Result<(), Error>,
) -> Result<Index, Error> {
    let mut doc: Document = authenticate(key, bytes, signature)?;
    if doc.channel != channel {
        return Err(Error::Channel);
    }
    validate_entries(&mut doc.entries)?;
    accept(doc.generated)?;
    Ok(Index(doc))
}

fn validate_entries(entries: &mut [Entry]) -> Result<(), Error> {
    let mut ids = BTreeSet::new();
    for entry in entries {
        valid_id(&entry.id).map_err(|_| Error::Id)?;
        if !ids.insert(&entry.id) {
            return Err(Error::DuplicateId);
        }
        if !(1..=64).contains(&entry.name.chars().count())
            || entry.name.chars().any(char::is_control)
            || entry.name.trim() != entry.name
        {
            return Err(Error::Name);
        }
        semver::Version::parse(&entry.version).map_err(|_| Error::Version)?;
        if !valid_source(&entry.source) {
            return Err(Error::Source);
        }
        if !is_hex(&entry.commit, 40) && !is_hex(&entry.commit, 64) {
            return Err(Error::Commit);
        }
        entry.commit.make_ascii_lowercase();
        normalize_hash(&mut entry.module_sha256)?;
    }
    Ok(())
}

pub(crate) fn normalize_hash(hash: &mut str) -> Result<(), Error> {
    if !is_hex(hash, 64) {
        return Err(Error::Hash);
    }
    hash.make_ascii_lowercase();
    Ok(())
}

pub(crate) fn authenticate<T: DeserializeOwned>(
    key: &VerifyingKey,
    bytes: &[u8],
    signature: &[u8],
) -> Result<T, Error> {
    let signature = Signature::from_slice(signature).map_err(|_| Error::Signature)?;
    key.verify_strict(bytes, &signature)
        .map_err(|_| Error::Signature)?;
    let text = std::str::from_utf8(bytes).map_err(|_| Error::Encoding)?;
    Ok(toml::from_str(text)?)
}

impl State<'_> {
    fn options() -> OpenOptions {
        let mut options = OpenOptions::new();
        options.read(true).write(true);
        #[cfg(unix)]
        {
            use rustix::fs::OFlags;
            use std::os::unix::fs::OpenOptionsExt;
            options
                .mode(0o600)
                .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
            options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        options
    }

    fn validate_file(file: &File) -> Result<fs::Metadata, Error> {
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(Error::State);
        }
        #[cfg(unix)]
        if std::os::unix::fs::MetadataExt::nlink(&metadata) != 1 {
            return Err(Error::State);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
            if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(Error::State);
            }
        }
        Ok(metadata)
    }

    // Keep the lock on a stable inode across checkpoint replacements.
    fn open_locked(path: &Path) -> Result<File, Error> {
        let mut lock = path.as_os_str().to_owned();
        lock.push(".lock");
        let file = Self::options().create(true).truncate(false).open(lock)?;
        Self::validate_file(&file)?;
        file.lock_file()?;
        Ok(file)
    }

    fn create_temp(path: &Path) -> io::Result<(PathBuf, File)> {
        let mut options = Self::options();
        options.create_new(true);
        // Skip files left by interrupted writes without opening or removing them.
        let mut attempt = 0u64;
        loop {
            let mut temp = path.as_os_str().to_owned();
            temp.push(format!(".tmp.{attempt}"));
            match options.open(&temp) {
                Ok(file) => return Ok((temp.into(), file)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => attempt += 1,
                Err(e) => return Err(e),
            }
        }
    }

    fn publish_new(temp: &Path, path: &Path) -> io::Result<()> {
        // Avoid even a brief second link where no-replace rename is available.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        #[cfg(unix)]
        {
            use rustix::fs::{CWD, RenameFlags, renameat_with};
            renameat_with(CWD, temp, CWD, path, RenameFlags::NOREPLACE)?;
            Ok(())
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            fs::hard_link(temp, path)?;
            if let Err(error) = fs::remove_file(temp) {
                let _ = fs::remove_file(path);
                return Err(error);
            }
            Ok(())
        }
    }

    pub(crate) fn accept(
        self,
        feed: &str,
        key: &VerifyingKey,
        generated: u64,
        bytes: &[u8],
    ) -> Result<(), Error> {
        // Fixed-size record containing counter, document digest and checksum.
        // The caller protects the directory against deliberate replacement.
        // The checksum detects torn writes, corruption and feed or key swaps.
        let digest: [u8; 32] = Sha256::digest(bytes).into();
        let checksum = |counter: &[u8; 8], digest: &[u8; 32]| -> [u8; 32] {
            Sha256::new()
                .chain_update(b"roomia-market-v1")
                .chain_update(feed.as_bytes())
                .chain_update(key.as_bytes())
                .chain_update(counter)
                .chain_update(digest)
                .finalize()
                .into()
        };

        let (Self::Initialize(path) | Self::Existing(path)) = self;
        let _lock = Self::open_locked(path)?;
        #[cfg(unix)]
        let directory = File::open(
            path.parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new(".")),
        )?;
        if matches!(self, Self::Existing(_)) {
            let mut file = Self::options().open(path)?;
            if Self::validate_file(&file)?.len() != 8 + 32 + 32 {
                return Err(Error::State);
            }
            let mut counter = [0; 8];
            let mut previous = [0; 32];
            let mut stored = [0; 32];
            file.read_exact(&mut counter)?;
            file.read_exact(&mut previous)?;
            file.read_exact(&mut stored)?;
            if checksum(&counter, &previous) != stored {
                return Err(Error::State);
            }
            let accepted = u64::from_le_bytes(counter);
            if generated < accepted {
                return Err(Error::Rollback {
                    accepted,
                    received: generated,
                });
            }
            if generated == accepted {
                if previous != digest {
                    return Err(Error::Conflict(generated));
                }
                // A previous publication may have failed its directory sync.
                #[cfg(unix)]
                directory.sync_all()?;
                return Ok(());
            }
        }
        let counter = generated.to_le_bytes();
        let record = [&counter[..], &digest, &checksum(&counter, &digest)].concat();
        Self::write_atomic(path, &record, matches!(self, Self::Initialize(_)))?;
        #[cfg(unix)]
        if let Err(error) = directory.sync_all() {
            // Only a new baseline can be undone safely under the lock.
            if matches!(self, Self::Initialize(_)) {
                let _ = fs::remove_file(path);
            }
            return Err(error.into());
        }
        Ok(())
    }

    // Caller holds the lock and syncs the parent after publication.
    fn write_atomic(path: &Path, bytes: &[u8], initialize: bool) -> Result<(), Error> {
        let (temp, mut file) = Self::create_temp(path)?;
        let result = (|| -> Result<(), Error> {
            Self::validate_file(&file)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            drop(file);
            if initialize {
                Self::publish_new(&temp, path)?;
            } else {
                fs::rename(&temp, path)?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            let _ = fs::remove_file(temp);
            return Err(error);
        }
        Ok(())
    }
}
