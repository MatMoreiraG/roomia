//! Verification of detached signatures and rollback protection for marketplace feeds.
//!
//! Sign the exact UTF-8 TOML bytes. Required fields are `channel` ("verified" or
//! "community"), `generated` (u64), `timestamp` (quoted RFC 3339) and `[[entries]]`
//! with `id`, `version`, `source`, `commit` and `module_sha256`. Use `entries = []`
//! for an empty index. Only the counter determines ordering.

use roomia_core::platform::os::fs::FileLock as _;
use std::{
    collections::BTreeSet,
    fs::{File, OpenOptions},
    io::{self, Read, Seek, Write},
    path::Path,
};

use chrono::{DateTime, Utc};
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};

use crate::manifest::{is_hex, valid_id, valid_source};

/// Expected signed channel. A community signature cannot promote a plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    Verified,
    Community,
}

/// One plugin version and its immutable source and module pins.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub id: String,
    pub version: String,
    pub source: String,
    pub commit: String,
    pub module_sha256: String,
}

#[derive(Debug, Deserialize)]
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
    let mut doc: Document = authenticate(key, bytes, signature)?;
    if doc.channel != channel {
        return Err(Error::Channel);
    }
    let mut ids = BTreeSet::new();
    for entry in &mut doc.entries {
        valid_id(&entry.id).map_err(|_| Error::Id)?;
        if !ids.insert(&entry.id) {
            return Err(Error::DuplicateId);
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
    let feed = match channel {
        Channel::Verified => "verified",
        Channel::Community => "community",
    };
    state.accept(feed, key, doc.generated, bytes)?;
    Ok(Index(doc))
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
    // The file itself is the lock. Never rename or truncate it.
    fn open_locked(self) -> Result<File, Error> {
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
        let file = match self {
            Self::Initialize(path) => options.create_new(true).open(path)?,
            Self::Existing(path) => options.open(path)?,
        };
        file.lock_file()?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(Error::State);
        }
        if matches!(self, Self::Existing(_)) && metadata.len() != 8 + 32 + 32 {
            return Err(Error::State);
        }
        #[cfg(unix)]
        if std::os::unix::fs::MetadataExt::nlink(&metadata) != 1 {
            return Err(Error::State);
        }
        Ok(file)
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

        let mut file = self.open_locked()?;
        if matches!(self, Self::Existing(_)) {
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
                file.sync_all()?;
                return Ok(());
            }
            file.rewind()?;
        }
        let counter = generated.to_le_bytes();
        file.write_all(&counter)?;
        file.write_all(&digest)?;
        file.write_all(&checksum(&counter, &digest))?;
        file.sync_all()?;
        Ok(())
    }
}
