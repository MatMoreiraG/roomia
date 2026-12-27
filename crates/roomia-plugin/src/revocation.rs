//! Signed revocations apply to every origin and channel. The TOML document
//! contains `generated`, a quoted RFC 3339 `timestamp` and `[[revocations]]`.
//! Each record has a `reason` and exactly one of `id` or `module_sha256`.
//! An empty list must explicitly say `revocations = []`.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use ed25519_dalek::VerifyingKey;
use serde::{Deserialize, Serialize};

use crate::{
    grants::Grants,
    manifest::{Manifest, valid_id},
    market::{Error, State, authenticate, normalize_hash},
};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Document {
    pub(crate) generated: u64,
    pub(crate) timestamp: DateTime<Utc>,
    pub(crate) revocations: Vec<Record>,
}

#[derive(Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields)]
pub(crate) enum Record {
    Plugin {
        id: String,
        reason: String,
    },
    Module {
        module_sha256: String,
        reason: String,
    },
}

/// A complete authenticated deny list. Keep enforcing it across reinstalls.
#[derive(Debug)]
pub struct Revocations {
    generated: u64,
    timestamp: DateTime<Utc>,
    ids: BTreeMap<String, String>,
    hashes: BTreeMap<String, String>,
}

/// Authenticate and validate the entire list before advancing its own checkpoint.
pub fn verify(
    key: &VerifyingKey,
    bytes: &[u8],
    signature: &[u8],
    state: State<'_>,
) -> Result<Revocations, Error> {
    verify_with_checkpoint(key, bytes, signature, |generated| {
        state.accept("revoked", key, generated, bytes)
    })
}

// Keep the signer's in-memory checkpoint private, as market::verify does.
pub(crate) fn verify_with_checkpoint(
    key: &VerifyingKey,
    bytes: &[u8],
    signature: &[u8],
    accept: impl FnOnce(u64) -> Result<(), Error>,
) -> Result<Revocations, Error> {
    let mut doc: Document = authenticate(key, bytes, signature)?;
    let (ids, hashes) = validate(&mut doc.revocations)?;
    accept(doc.generated)?;
    Ok(Revocations {
        generated: doc.generated,
        timestamp: doc.timestamp,
        ids,
        hashes,
    })
}

type Targets = BTreeMap<String, String>;

/// Check every record and lowercase module hashes in place. The verifier and
/// the signer share this, so both apply the same rules.
pub(crate) fn validate(records: &mut [Record]) -> Result<(Targets, Targets), Error> {
    let mut ids = Targets::new();
    let mut hashes = Targets::new();
    for record in records {
        let (map, target, reason, duplicate) = match record {
            Record::Plugin { id, reason } => {
                valid_id(id).map_err(|_| Error::Id)?;
                (&mut ids, id.clone(), reason, Error::DuplicateId)
            }
            Record::Module {
                module_sha256,
                reason,
            } => {
                normalize_hash(module_sha256)?;
                (
                    &mut hashes,
                    module_sha256.clone(),
                    reason,
                    Error::DuplicateHash,
                )
            }
        };
        if reason.trim().is_empty() || reason.chars().any(char::is_control) {
            return Err(Error::Reason);
        }
        if map.insert(target, reason.clone()).is_some() {
            return Err(duplicate);
        }
    }
    Ok((ids, hashes))
}

impl Revocations {
    /// Monotonic publication counter.
    pub fn generated(&self) -> u64 {
        self.generated
    }

    /// Signed publication time. A cached replay alone is not a fresh check.
    pub fn timestamp(&self) -> DateTime<Utc> {
        self.timestamp
    }

    /// Gate every install and launch using the validated, payload-checked manifest.
    /// A hash ban follows the module across id, origin and version changes.
    pub fn check<'a>(&'a self, plugin: &'a Manifest) -> Result<(), Revoked<'a>> {
        let reason = self.ids.get(&plugin.id).or_else(|| {
            let hash = plugin.module_sha256.as_ref()?;
            self.hashes.get(&hash.to_ascii_lowercase())
        });
        match reason {
            Some(reason) => Err(Revoked { plugin, reason }),
            None => Ok(()),
        }
    }

    /// The reason `id` itself is banned, for an install whose manifest cannot be read. A hash
    /// ban cannot be checked without the manifest.
    pub(crate) fn banned_id(&self, id: &str) -> Option<&str> {
        self.ids.get(id).map(String::as_str)
    }

    /// All matches in install order, with full-id bans taking precedence.
    pub fn revoked<'a>(&'a self, installed: &'a [Manifest]) -> Vec<Revoked<'a>> {
        installed
            .iter()
            .filter_map(|plugin| self.check(plugin).err())
            .collect()
    }
}

/// A verified match and the signed reason to show the user.
#[derive(Debug)]
#[must_use]
pub struct Revoked<'a> {
    plugin: &'a Manifest,
    reason: &'a str,
}

impl<'a> Revoked<'a> {
    /// The affected installation, including its origin.
    pub fn plugin(&self) -> &'a Manifest {
        self.plugin
    }

    /// The publisher's explanation for this ban.
    pub fn reason(&self) -> &'a str {
        self.reason
    }

    /// Revoke all grants for this installation and ask the runtime to stop it.
    /// The caller must persist the changed grants even if stopping fails.
    /// This never removes data or consumes the ban.
    pub fn quarantine<E>(
        &self,
        grants: &mut Grants,
        stop: impl FnOnce(&Manifest) -> Result<(), E>,
    ) -> Result<(), E> {
        grants.revoke(self.plugin, None);
        stop(self.plugin)
    }
}
