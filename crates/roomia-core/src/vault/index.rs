//! `.roomia/vault-index.json`: what roomia keeps about each note outside the vault. Anchors as
//! read from `paths` (and where a rename took them), the writer, the commit the note was checked
//! at, per-file hashes for projects without git, and the staleness and claim caches. Everything
//! but the hashes can be rebuilt from the notes and claim records.

use std::{
    collections::BTreeMap,
    path::{Component, Path},
};

use serde::{Deserialize, Serialize};

use super::{claims::Verdict, note::Note, stale::Staleness};

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct VaultIndex {
    /// By note path inside the vault, such as `knowledge/merge-lock.md`.
    #[serde(default)]
    pub notes: BTreeMap<String, Entry>,
    /// The vault commit the last writers were read at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vault_head: Option<String>,
    #[serde(default)]
    pub cache: Cache,
    #[serde(default, skip_serializing_if = "ClaimCache::is_empty")]
    pub claims: ClaimCache,
    /// The number of the room's latest leader session note (`Session N (date)`).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub leader_sessions: u32,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    #[serde(default)]
    pub anchors: Vec<Anchor>,
    /// The note's `writer` field; none for the user's notes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writer: Option<String>,
    /// The author of the vault commit that last changed the note.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_writer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked: Option<String>,
    /// SHA-256 of the note file when this entry was built.
    #[serde(default)]
    pub digest: String,
    /// The cache key the anchors' renames were last followed at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub followed: Option<String>,
    /// Projects without git: what each anchor looked like when the note was filed, by raw anchor.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub baseline: BTreeMap<String, Baseline>,
}

impl Entry {
    /// An entry for `note`, keeping what `old` knew about anchors that did not change.
    pub(super) fn build(
        note: &Note,
        workspace: &Path,
        old: Entry,
        digest: String,
        last_writer: Option<String>,
    ) -> Self {
        let anchors: Vec<Anchor> = note
            .paths()
            .into_iter()
            .filter_map(|raw| {
                old.anchors
                    .iter()
                    .find(|anchor| anchor.raw == raw.trim())
                    .cloned()
                    .or_else(|| Anchor::parse(raw, workspace))
            })
            .collect();
        let mut baseline = old.baseline;
        baseline.retain(|raw, _| anchors.iter().any(|anchor| &anchor.raw == raw));
        Self {
            anchors,
            writer: note.writer().map(str::to_owned),
            last_writer,
            checked: note.checked().map(str::to_owned),
            digest,
            followed: None,
            baseline,
        }
    }

    /// What the cached staleness depends on besides the project: `checked` and the anchors.
    pub(super) fn anchors_key(&self) -> String {
        let mut key = self.checked.clone().unwrap_or_default();
        for anchor in &self.anchors {
            key.push('\n');
            key.push_str(&anchor.raw);
        }
        key
    }
}

/// One entry of a note's `paths`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Anchor {
    /// As written in the note.
    pub raw: String,
    /// Relative to the workspace, without a trailing `/` or the needle.
    pub path: String,
    /// The text after `#`: the anchor covers the lines around its first match.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needle: Option<String>,
    /// A folder anchor covers everything under it.
    #[serde(default)]
    pub folder: bool,
    /// Where renames since `checked` took `path`, when it moved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<String>,
}

impl Anchor {
    /// Reads `file`, `folder/` or `file#needle`. `auto`, empty entries and paths that leave the
    /// workspace are not anchors. A path without a trailing `/` is a folder when it is one now.
    pub fn parse(raw: &str, workspace: &Path) -> Option<Self> {
        let raw = raw.trim();
        if raw.is_empty() || raw == "auto" {
            return None;
        }
        let (path, needle) = match raw.split_once('#') {
            Some((path, needle)) => (path.trim(), Some(needle.trim()).filter(|n| !n.is_empty())),
            None => (raw, None),
        };
        let marked = path.ends_with('/');
        let path = normalize(path)?;
        if path.is_empty() {
            return None;
        }
        let folder = needle.is_none() && (marked || workspace.join(&path).is_dir());
        Some(Self {
            raw: raw.to_owned(),
            path,
            needle: needle.map(str::to_owned),
            folder,
            current: None,
        })
    }

    /// The path the anchor points at now.
    pub fn current_path(&self) -> &str {
        self.current.as_deref().unwrap_or(self.path.as_str())
    }
}

/// What an anchor looked like, for projects without git: a SHA-256 of the file, folder or needle
/// window and its line count.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Baseline {
    pub hash: String,
    pub lines: usize,
}

/// Staleness computed on read, valid while the project's HEAD and uncommitted changes stay the
/// same (`key`) and the note's anchors do (`Cached::anchors`).
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Cache {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default)]
    pub states: BTreeMap<String, Cached>,
    /// Set by whatever changes the index after it was loaded (a scan, the cache key, a followed
    /// rename, a new staleness), so callers save it only then instead of serializing the whole
    /// index twice to compare. Never written to the file.
    #[serde(skip)]
    pub dirty: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Cached {
    pub anchors: String,
    pub state: Staleness,
}

/// Claim verdicts, valid while the project stays the same (`key`: HEAD, uncommitted changes and
/// what else the check depends on).
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ClaimCache {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// By a digest of what the record says about one piece of evidence.
    #[serde(default)]
    pub verdicts: BTreeMap<String, CachedVerdict>,
}

impl ClaimCache {
    fn is_empty(&self) -> bool {
        self.verdicts.is_empty()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CachedVerdict {
    /// Size and modification time of the quoted file.
    pub stamp: String,
    pub verdict: Verdict,
}

/// A relative path as `a/b/c`: `.` parts dropped, `None` when it is absolute or uses `..`.
pub(super) fn normalize(path: &str) -> Option<String> {
    let mut parts = Vec::new();
    for component in Path::new(path).components() {
        match component {
            Component::Normal(part) => parts.push(part.to_str()?),
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(parts.join("/"))
}
