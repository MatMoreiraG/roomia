//! Signed revocations apply to every origin and channel. The TOML document
//! contains `generated`, a quoted RFC 3339 `timestamp` and `[[revocations]]`.
//! Each record has a `reason` and exactly one of `id` or `module_sha256`.
//! An empty list must explicitly say `revocations = []`.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use ed25519_dalek::VerifyingKey;
use serde::Deserialize;

use crate::{
    grants::Grants,
    manifest::{Manifest, valid_id},
    market::{Error, State, authenticate, normalize_hash},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    generated: u64,
    timestamp: DateTime<Utc>,
    revocations: Vec<Record>,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Record {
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
    let doc: Document = authenticate(key, bytes, signature)?;
    let mut list = Revocations {
        generated: doc.generated,
        timestamp: doc.timestamp,
        ids: BTreeMap::new(),
        hashes: BTreeMap::new(),
    };
    for record in doc.revocations {
        let (map, target, reason, duplicate) = match record {
            Record::Plugin { id, reason } => {
                valid_id(&id).map_err(|_| Error::Id)?;
                (&mut list.ids, id, reason, Error::DuplicateId)
            }
            Record::Module {
                mut module_sha256,
                reason,
            } => {
                normalize_hash(&mut module_sha256)?;
                (
                    &mut list.hashes,
                    module_sha256,
                    reason,
                    Error::DuplicateHash,
                )
            }
        };
        if reason.trim().is_empty() || reason.chars().any(char::is_control) {
            return Err(Error::Reason);
        }
        if map.insert(target, reason).is_some() {
            return Err(duplicate);
        }
    }
    state.accept("revoked", key, doc.generated, bytes)?;
    Ok(list)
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
