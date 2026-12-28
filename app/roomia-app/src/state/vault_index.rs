//! Disk index v1 for big vaults (plan H12, pure part): one versioned binary file per vault that
//! holds what the graph and the map need of every note, so the Memory tab can open without
//! reading a single `.md`. The `.md` files stay the truth; this file is a discardable cache under
//! `$XDG_CACHE_HOME/roomia/vault-index/<vault-id>/`.
//!
//! Format (all integers little endian):
//! - header: magic, schema, app version, vault id, git HEAD, build time, note count, `map_seed`,
//!   hash of `critical_paths`, body length, body hash, header hash;
//! - body: an interned string table (end offsets + one UTF-8 blob), one fixed 64-byte record per
//!   note sorted by path, then the aliases and the link targets as CSR arrays of string ids.
//!
//! Schema 2 (plan H13) adds each note's raw frontmatter block (fences included) as a string, so
//! the Memory tab can answer every frontmatter question (writer, outcome, session fields...) from
//! the index and read a note's body only when it is opened or searched. Schema 4 adds, right after
//! the schema, whether the index holds the wiki's pages ([`BuildMeta::wiki`]).
//!
//! Open reads the file once, checks both hashes and every offset and id, and then serves the
//! records straight from the bytes: there is no per-note decode or allocation, which is what makes
//! a 1M-note open cost one read plus one linear check. Anything wrong is an [`Invalid`], and the
//! caller rebuilds ([`open_or_rebuild`]); a bad file never panics and is never partly trusted.
//!
//! The wiring (lock, stat walk, git diff, which paths to read again) is `vault_index_sync.rs`;
//! `memory_read.rs` opens the Memory tab from it and keeps it current.

use std::{
    collections::{BTreeSet, HashMap},
    fmt,
    io::{Read as _, Write as _},
    path::{Path, PathBuf},
};

use roomia_core::vault::{note::Note, stale::Staleness};

use super::memory::{GraphFacts, GraphNote, MemoryNote};

/// Bump on any change to the layout or to what a record means; an older file is rebuilt.
pub const SCHEMA_VERSION: u32 = 4;
const MAGIC: [u8; 8] = *b"RMVXIDX\0";
/// "No string" in an optional string slot.
const NONE: u32 = u32::MAX;
const RECORD_LEN: usize = 64;
/// Offset in a record of the frontmatter's optional string id (schema 2).
const FRONT_AT: usize = 36;
/// A stat-walk mtime this close to the index build time may hide a same-second edit.
pub const UNTRUSTED_MTIME_NS: i64 = 2_000_000_000;

const FLAG_ENTRY: u8 = 1;
const FLAG_FADED: u8 = 2;
const FLAG_THICK: u8 = 4;
const FLAG_REBUILT: u8 = 8;
const FLAG_UNFILLED: u8 = 16;
const FLAGS_ALL: u8 = FLAG_ENTRY | FLAG_FADED | FLAG_THICK | FLAG_REBUILT | FLAG_UNFILLED;

/// Why a file on disk cannot be used. Every case means: delete and rebuild.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Invalid {
    Io(String),
    Truncated,
    TrailingBytes,
    BadMagic,
    Schema(u32),
    AppVersion(String),
    OtherVault(u64),
    HeaderChecksum,
    BodyChecksum,
    Malformed(&'static str),
    /// Building only: more strings or text than the u32 offsets can address.
    TooLarge,
}

impl fmt::Display for Invalid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "cannot read the index: {error}"),
            Self::Truncated => f.write_str("the index file is truncated"),
            Self::TrailingBytes => f.write_str("the index file has extra bytes"),
            Self::BadMagic => f.write_str("not a vault index file"),
            Self::Schema(found) => write!(f, "index schema {found}, expected {SCHEMA_VERSION}"),
            Self::AppVersion(found) => write!(f, "index from app version {found}"),
            Self::OtherVault(found) => write!(f, "index of another vault ({found:016x})"),
            Self::HeaderChecksum => f.write_str("the index header checksum does not match"),
            Self::BodyChecksum => f.write_str("the index body checksum does not match"),
            Self::Malformed(what) => write!(f, "malformed index: {what}"),
            Self::TooLarge => f.write_str("the vault is too large for the index"),
        }
    }
}

/// What the caller knows when it builds an index; stored as the header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildMeta {
    pub app_version: String,
    /// See [`vault_id`].
    pub vault_id: u64,
    /// `git rev-parse HEAD` of the vault at build time; `None` outside git.
    pub head: Option<String>,
    /// Unix time in ns. An input, so the same vault and meta give byte-identical files.
    pub built_at_ns: i64,
    /// `memory_read::map_seed` of the vault.
    pub map_seed: u64,
    /// See [`critical_hash`].
    pub critical_hash: u64,
    /// Whether the wiki's pages were indexed: the room's `[vault] wiki` at build time.
    pub wiki: bool,
}

/// The header of a valid index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Header {
    pub schema: u32,
    pub meta: BuildMeta,
    pub note_count: u64,
}

/// What `open` must find in the header; anything else is rebuilt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Expect {
    pub vault_id: u64,
    pub app_version: String,
}

/// One `.md` as read from disk, the input of a parse.
#[derive(Clone, Debug, PartialEq)]
pub struct SourceNote {
    /// Vault-relative, `/`-separated.
    pub path: String,
    pub text: String,
    pub state: Staleness,
    pub size: u64,
    pub mtime_ns: i64,
}

/// One note's record as owned values: what an update carries over or replaces.
#[derive(Clone, Debug, PartialEq)]
pub struct IndexEntry {
    pub note: GraphNote,
    /// The parent folder of `note.path`; "" at the vault root.
    pub folder: String,
    /// Frontmatter `status`.
    pub status: Option<String>,
    pub state: Staleness,
    pub size: u64,
    pub mtime_ns: i64,
    /// [`hash64`] of the file's bytes.
    pub content_hash: u64,
    /// The file's frontmatter block as written, `---` fences included; `None` without one.
    pub front: Option<String>,
}

impl IndexEntry {
    /// Parses one note. The only place a note's text is read.
    pub fn parse(source: &SourceNote) -> Self {
        let parsed = Note::parse(&source.text);
        let status = parsed.field("status").map(str::to_owned);
        // `Note::parse` keeps the body as the text's tail, so what precedes it is the block.
        let front = parsed
            .frontmatter
            .is_some()
            .then(|| source.text[..source.text.len() - parsed.body.len()].to_owned());
        let memory = MemoryNote {
            path: source.path.clone(),
            note: parsed,
            state: source.state,
        };
        Self {
            note: GraphNote::new(&memory),
            folder: folder_of(&source.path).to_owned(),
            status,
            state: source.state,
            size: source.size,
            mtime_ns: source.mtime_ns,
            content_hash: hash64(source.text.as_bytes()),
            front,
        }
    }
}

/// Where an update reads changed notes from. `None` means the file is gone.
pub trait NoteSource {
    fn read(&mut self, path: &str) -> Option<SourceNote>;
}

/// What an update did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UpdateStats {
    /// Notes parsed again (new or with new content).
    pub reparsed: usize,
    /// Notes read whose content hash had not changed: record kept, only stat fields refreshed.
    pub unchanged: usize,
    pub removed: usize,
}

/// One file from a stat walk of the vault.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatRow {
    pub path: String,
    pub size: u64,
    pub mtime_ns: i64,
}

/// A valid index: the file's bytes plus the offsets checked at open.
#[derive(Clone)]
pub struct VaultIndex {
    header: Header,
    bytes: Vec<u8>,
    /// Offset of the `u32` end offsets of the strings.
    str_ends: usize,
    blob: usize,
    records: usize,
    len: usize,
    alias_starts: usize,
    alias_ids: usize,
    link_starts: usize,
    link_ids: usize,
    /// The body checksum from the header: equal bodies mean equal notes and records.
    body_hash: u64,
}

impl fmt::Debug for VaultIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VaultIndex")
            .field("header", &self.header)
            .field("bytes", &self.bytes.len())
            .finish()
    }
}

/// A note read from the index without copying; answers the graph like a [`GraphNote`].
#[derive(Clone, Copy)]
pub struct NoteRef<'a> {
    index: &'a VaultIndex,
    at: usize,
}

/// How [`open_or_rebuild`] got its index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Opened {
    Loaded,
    /// The file was missing or bad; it was rebuilt. `write_error` is set if the new file could
    /// not be saved (the index in memory is still good).
    Rebuilt {
        reason: Invalid,
        write_error: Option<String>,
    },
}

impl VaultIndex {
    /// Builds from parsed notes; input order and duplicates do not matter (first one per path
    /// wins). Same entries and meta give byte-identical bytes.
    pub fn from_entries(meta: &BuildMeta, mut entries: Vec<IndexEntry>) -> Result<Self, Invalid> {
        entries.sort_by(|a, b| a.note.path.cmp(&b.note.path));
        entries.dedup_by(|later, first| later.note.path == first.note.path);
        let bytes = encode(meta, &entries)?;
        Self::decode(bytes, None)
    }

    /// Reads and checks `path`; any problem is an [`Invalid`].
    pub fn open(path: &Path, expect: &Expect) -> Result<Self, Invalid> {
        let bytes = std::fs::read(path).map_err(|error| Invalid::Io(error.to_string()))?;
        Self::decode(bytes, Some(expect))
    }

    pub fn header(&self) -> &Header {
        &self.header
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The checksum of everything but the header: it changes exactly when a record, a string or a
    /// list changes, not when only the build time or HEAD moved.
    pub fn checksum(&self) -> u64 {
        self.body_hash
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The note at `at` (sorted by path), or `None` past the end.
    pub fn get(&self, at: usize) -> Option<NoteRef<'_>> {
        (at < self.len).then_some(NoteRef { index: self, at })
    }

    pub fn notes(&self) -> impl Iterator<Item = NoteRef<'_>> {
        (0..self.len).map(move |at| NoteRef { index: self, at })
    }

    /// Position of `path`, by binary search.
    pub fn find(&self, path: &str) -> Option<usize> {
        let (mut low, mut high) = (0, self.len);
        while low < high {
            let mid = low + (high - low) / 2;
            match self.record_str(mid, 0).cmp(path) {
                std::cmp::Ordering::Less => low = mid + 1,
                std::cmp::Ordering::Greater => high = mid,
                std::cmp::Ordering::Equal => return Some(mid),
            }
        }
        None
    }

    /// Rebuilds with only `changed` read again from `source`; every other record is carried
    /// over without reading its file. A changed path the source no longer has is removed.
    pub fn update(
        &self,
        meta: &BuildMeta,
        changed: &[String],
        source: &mut impl NoteSource,
    ) -> Result<(Self, UpdateStats), Invalid> {
        let changed: BTreeSet<&str> = changed.iter().map(String::as_str).collect();
        let mut stats = UpdateStats::default();
        let mut entries: Vec<IndexEntry> = self
            .notes()
            .filter(|note| !changed.contains(note.path()))
            .map(|note| note.entry())
            .collect();
        for path in changed {
            let old = self.find(path).and_then(|at| self.get(at));
            match source.read(path) {
                None => stats.removed += usize::from(old.is_some()),
                Some(found) => {
                    let hash = hash64(found.text.as_bytes());
                    match old {
                        // A new staleness changes the `faded` fact, so only the same content
                        // in the same state keeps the record.
                        Some(old) if old.content_hash() == hash && old.state() == found.state => {
                            let mut entry = old.entry();
                            entry.size = found.size;
                            entry.mtime_ns = found.mtime_ns;
                            entries.push(entry);
                            stats.unchanged += 1;
                        }
                        _ => {
                            entries.push(IndexEntry::parse(&found));
                            stats.reparsed += 1;
                        }
                    }
                }
            }
        }
        Ok((Self::from_entries(meta, entries)?, stats))
    }

    fn decode(bytes: Vec<u8>, expect: Option<&Expect>) -> Result<Self, Invalid> {
        let mut cursor = Cursor::new(&bytes);
        if cursor.take(8)? != MAGIC {
            return Err(Invalid::BadMagic);
        }
        let schema = cursor.u32()?;
        if schema != SCHEMA_VERSION {
            return Err(Invalid::Schema(schema));
        }
        let wiki = cursor.take(1)?[0] != 0;
        let app_version = cursor.short_str()?;
        let vault_id = cursor.u64()?;
        let head = cursor.short_str()?;
        let built_at_ns = cursor.i64()?;
        let note_count = cursor.u64()?;
        let map_seed = cursor.u64()?;
        let critical_hash = cursor.u64()?;
        let body_len = cursor.u64()?;
        let body_hash = cursor.u64()?;
        let header_end = cursor.at;
        if cursor.u64()? != hash64(&bytes[..header_end]) {
            return Err(Invalid::HeaderChecksum);
        }
        let header = Header {
            schema,
            meta: BuildMeta {
                app_version: app_version.to_owned(),
                vault_id,
                head: (!head.is_empty()).then(|| head.to_owned()),
                built_at_ns,
                map_seed,
                critical_hash,
                wiki,
            },
            note_count,
        };
        if let Some(expect) = expect {
            if header.meta.app_version != expect.app_version {
                return Err(Invalid::AppVersion(header.meta.app_version));
            }
            if vault_id != expect.vault_id {
                return Err(Invalid::OtherVault(vault_id));
            }
        }
        let body = cursor.at;
        let remaining = (bytes.len() - body) as u64;
        if remaining < body_len {
            return Err(Invalid::Truncated);
        }
        if remaining > body_len {
            return Err(Invalid::TrailingBytes);
        }
        if hash64(&bytes[body..]) != body_hash {
            return Err(Invalid::BodyChecksum);
        }
        let layout = Layout::check(&bytes, body, note_count)?;
        Ok(Self {
            header,
            str_ends: layout.str_ends,
            blob: layout.blob,
            records: layout.records,
            len: layout.len,
            alias_starts: layout.alias_starts,
            alias_ids: layout.alias_ids,
            link_starts: layout.link_starts,
            link_ids: layout.link_ids,
            body_hash,
            bytes,
        })
    }

    fn u32_at(&self, at: usize) -> u32 {
        read_u32(&self.bytes, at)
    }

    fn u64_at(&self, at: usize) -> u64 {
        let mut word = [0; 8];
        word.copy_from_slice(&self.bytes[at..at + 8]);
        u64::from_le_bytes(word)
    }

    /// String `id`, or `None` for [`NONE`]. Ids and boundaries were checked at open.
    fn string(&self, id: u32) -> Option<&str> {
        if id == NONE {
            return None;
        }
        let id = id as usize;
        let start = match id {
            0 => 0,
            _ => self.u32_at(self.str_ends + 4 * (id - 1)) as usize,
        };
        let end = self.u32_at(self.str_ends + 4 * id) as usize;
        let text = &self.bytes[self.blob + start..self.blob + end];
        // Validated once at open; a failure here is impossible, so an empty string is fine.
        Some(std::str::from_utf8(text).unwrap_or_default())
    }

    fn record(&self, at: usize) -> usize {
        self.records + at * RECORD_LEN
    }

    /// Required string slot `slot` (0 path, 1 folder, 2 title) of record `at`.
    fn record_str(&self, at: usize, slot: usize) -> &str {
        self.string(self.u32_at(self.record(at) + 4 * slot))
            .unwrap_or_default()
    }

    fn csr(&self, starts: usize, ids: usize, at: usize) -> impl Iterator<Item = &str> {
        let from = self.u32_at(starts + 4 * at) as usize;
        let to = self.u32_at(starts + 4 * (at + 1)) as usize;
        (from..to).filter_map(move |k| self.string(self.u32_at(ids + 4 * k)))
    }
}

/// Section offsets of a checked body.
struct Layout {
    str_ends: usize,
    blob: usize,
    records: usize,
    len: usize,
    alias_starts: usize,
    alias_ids: usize,
    link_starts: usize,
    link_ids: usize,
}

impl Layout {
    /// Bounds, ids, UTF-8, sort order and CSR offsets: everything later reads rely on.
    fn check(bytes: &[u8], body: usize, note_count: u64) -> Result<Self, Invalid> {
        let mut cursor = Cursor::new(bytes);
        cursor.at = body;
        let str_count = cursor.u32()? as usize;
        let str_ends = cursor.at;
        cursor.take(str_count.checked_mul(4).ok_or(Invalid::Truncated)?)?;
        let blob_len = cursor.u32()? as usize;
        let blob = cursor.at;
        let text = std::str::from_utf8(cursor.take(blob_len)?)
            .map_err(|_| Invalid::Malformed("string table is not UTF-8"))?;
        let mut previous = 0;
        for id in 0..str_count {
            let end = read_u32(bytes, str_ends + 4 * id) as usize;
            if end < previous || end > blob_len || !text.is_char_boundary(end) {
                return Err(Invalid::Malformed("string offsets"));
            }
            previous = end;
        }
        if previous != blob_len {
            return Err(Invalid::Malformed("string table length"));
        }
        let len = cursor.u32()? as usize;
        if len as u64 != note_count {
            return Err(Invalid::Malformed("note count"));
        }
        let records = cursor.at;
        cursor.take(len.checked_mul(RECORD_LEN).ok_or(Invalid::Truncated)?)?;
        let string_ok =
            |id: u32, optional: bool| (id as usize) < str_count || (optional && id == NONE);
        let string_at = |id: u32| {
            let id = id as usize;
            let start = match id {
                0 => 0,
                _ => read_u32(bytes, str_ends + 4 * (id - 1)) as usize,
            };
            &text[start..read_u32(bytes, str_ends + 4 * id) as usize]
        };
        let mut previous_path: Option<&str> = None;
        for at in 0..len {
            let record = &bytes[records + at * RECORD_LEN..records + (at + 1) * RECORD_LEN];
            for slot in 0..8 {
                if !string_ok(read_u32(record, 4 * slot), slot >= 3) {
                    return Err(Invalid::Malformed("string id"));
                }
            }
            if decode_state(record[32]).is_none() {
                return Err(Invalid::Malformed("state"));
            }
            if record[33] & !FLAGS_ALL != 0 || record[34..36].iter().any(|byte| *byte != 0) {
                return Err(Invalid::Malformed("flags"));
            }
            if !string_ok(read_u32(record, FRONT_AT), true) {
                return Err(Invalid::Malformed("frontmatter id"));
            }
            let path = string_at(read_u32(record, 0));
            if previous_path.is_some_and(|previous| previous >= path) {
                return Err(Invalid::Malformed("paths not sorted and unique"));
            }
            previous_path = Some(path);
        }
        let (alias_starts, alias_ids) = check_csr(&mut cursor, len, str_count)?;
        let (link_starts, link_ids) = check_csr(&mut cursor, len, str_count)?;
        if cursor.at != bytes.len() {
            return Err(Invalid::TrailingBytes);
        }
        Ok(Self {
            str_ends,
            blob,
            records,
            len,
            alias_starts,
            alias_ids,
            link_starts,
            link_ids,
        })
    }
}

/// Checks one CSR pair (`len + 1` starts, then the ids) and returns both offsets.
fn check_csr(cursor: &mut Cursor, len: usize, str_count: usize) -> Result<(usize, usize), Invalid> {
    let starts = cursor.at;
    let starts_len = (len + 1).checked_mul(4).ok_or(Invalid::Truncated)?;
    let raw = cursor.take(starts_len)?;
    let mut previous = 0;
    for at in 0..=len {
        let start = read_u32(raw, 4 * at);
        if (at == 0 && start != 0) || start < previous {
            return Err(Invalid::Malformed("list offsets"));
        }
        previous = start;
    }
    let ids = cursor.at;
    let raw = cursor.take(
        (previous as usize)
            .checked_mul(4)
            .ok_or(Invalid::Truncated)?,
    )?;
    for k in 0..previous as usize {
        if read_u32(raw, 4 * k) as usize >= str_count {
            return Err(Invalid::Malformed("list string id"));
        }
    }
    Ok((starts, ids))
}

impl<'a> NoteRef<'a> {
    fn slot(&self, slot: usize) -> Option<&'a str> {
        let index = self.index;
        index.string(index.u32_at(index.record(self.at) + 4 * slot))
    }

    pub fn folder(&self) -> &'a str {
        self.slot(1).unwrap_or_default()
    }

    pub fn status(&self) -> Option<&'a str> {
        self.slot(4)
    }

    /// The raw frontmatter block, fences included (see [`IndexEntry::front`]).
    pub fn front(&self) -> Option<&'a str> {
        let index = self.index;
        index.string(index.u32_at(index.record(self.at) + FRONT_AT))
    }

    pub fn state(&self) -> Staleness {
        let byte = self.index.bytes[self.index.record(self.at) + 32];
        decode_state(byte).unwrap_or(Staleness::Unknown)
    }

    fn flag(&self, flag: u8) -> bool {
        self.index.bytes[self.index.record(self.at) + 33] & flag != 0
    }

    pub fn size(&self) -> u64 {
        self.index.u64_at(self.index.record(self.at) + 40)
    }

    pub fn mtime_ns(&self) -> i64 {
        self.index.u64_at(self.index.record(self.at) + 48) as i64
    }

    pub fn content_hash(&self) -> u64 {
        self.index.u64_at(self.index.record(self.at) + 56)
    }

    pub fn alias_list(&self) -> impl Iterator<Item = &'a str> {
        let index = self.index;
        index.csr(index.alias_starts, index.alias_ids, self.at)
    }

    pub fn link_list(&self) -> impl Iterator<Item = &'a str> {
        let index = self.index;
        index.csr(index.link_starts, index.link_ids, self.at)
    }

    /// The owned record, as `update` carries it over.
    pub fn entry(&self) -> IndexEntry {
        IndexEntry {
            note: self.graph_note(),
            folder: self.folder().to_owned(),
            status: self.status().map(str::to_owned),
            state: self.state(),
            size: self.size(),
            mtime_ns: self.mtime_ns(),
            content_hash: self.content_hash(),
            front: self.front().map(str::to_owned),
        }
    }

    pub fn graph_note(&self) -> GraphNote {
        GraphNote {
            path: self.path().to_owned(),
            note_type: self.note_type().map(str::to_owned),
            entry: self.entry_flag(),
            aliases: self.alias_list().map(str::to_owned).collect(),
            summary: self.summary().map(str::to_owned),
            links: self.links(),
            created: self.created().map(str::to_owned),
            checked: self.checked().map(str::to_owned),
            title: self.title(),
            faded: self.faded(),
            thick: self.thick(),
            rebuilt: self.rebuilt(),
            unfilled: self.unfilled(),
        }
    }

    /// [`GraphNote::unfilled`].
    pub fn unfilled(&self) -> bool {
        self.flag(FLAG_UNFILLED)
    }
}

impl GraphFacts for NoteRef<'_> {
    fn path(&self) -> &str {
        self.slot(0).unwrap_or_default()
    }
    fn note_type(&self) -> Option<&str> {
        self.slot(3)
    }
    fn entry_flag(&self) -> bool {
        self.flag(FLAG_ENTRY)
    }
    fn aliases(&self) -> Vec<&str> {
        self.alias_list().collect()
    }
    fn summary(&self) -> Option<&str> {
        self.slot(5)
    }
    fn links(&self) -> Vec<String> {
        self.link_list().map(str::to_owned).collect()
    }
    fn created(&self) -> Option<&str> {
        self.slot(6)
    }
    fn checked(&self) -> Option<&str> {
        self.slot(7)
    }
    fn title(&self) -> String {
        self.slot(2).unwrap_or_default().to_owned()
    }
    fn faded(&self) -> bool {
        self.flag(FLAG_FADED)
    }
    fn thick(&self) -> bool {
        self.flag(FLAG_THICK)
    }
    fn rebuilt(&self) -> bool {
        self.flag(FLAG_REBUILT)
    }
}

/// Builds the index for a whole vault from its notes, parsing each once. The tests' reference;
/// the app rebuilds through [`VaultIndex::from_entries`] so it never holds every note's text.
#[cfg(test)]
pub fn build(meta: &BuildMeta, notes: &[SourceNote]) -> Result<VaultIndex, Invalid> {
    VaultIndex::from_entries(meta, notes.iter().map(IndexEntry::parse).collect())
}

/// Opens `path`; if it is missing or bad, deletes it, rebuilds with `rebuild` and saves the new
/// file atomically. Errors only when `rebuild` itself fails.
pub fn open_or_rebuild(
    path: &Path,
    expect: &Expect,
    rebuild: impl FnOnce() -> Result<VaultIndex, Invalid>,
) -> Result<(VaultIndex, Opened), Invalid> {
    let reason = match VaultIndex::open(path, expect) {
        Ok(index) => return Ok((index, Opened::Loaded)),
        Err(reason) => reason,
    };
    let _ = std::fs::remove_file(path);
    let index = rebuild()?;
    let write_error = write_atomic(path, &index)
        .err()
        .map(|error| error.to_string());
    Ok((
        index,
        Opened::Rebuilt {
            reason,
            write_error,
        },
    ))
}

/// Writes `index` to a temp file in the same folder, syncs it and renames it over `path`, so a
/// reader sees the old file or the new one, never half of one. The temp file is removed on error.
pub fn write_atomic(path: &Path, index: &VaultIndex) -> std::io::Result<()> {
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    std::fs::create_dir_all(dir)?;
    let mut temp = tempfile::Builder::new()
        .prefix(".index-")
        .suffix(".tmp")
        .tempfile_in(dir)?;
    temp.write_all(index.bytes())?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|error| error.error)?;
    // Best effort: make the rename itself durable.
    if let Ok(folder) = std::fs::File::open(dir) {
        let _ = folder.sync_all();
    }
    Ok(())
}

/// Whether the index at `path` holds the wiki's pages, from its first bytes: cheap enough to ask at
/// every poll. `None` when there is no index of this schema.
pub fn built_with_wiki(path: &Path) -> Option<bool> {
    let mut start = [0; 13];
    std::fs::File::open(path)
        .and_then(|mut file| file.read_exact(&mut start))
        .ok()?;
    (start[..8] == MAGIC && read_u32(&start, 8) == SCHEMA_VERSION).then_some(start[12] != 0)
}

/// `<cache>/roomia/vault-index/<vault-id>/index.bin`, never inside the vault.
pub fn index_path(cache_root: &Path, vault_id: u64) -> PathBuf {
    cache_root
        .join("roomia")
        .join("vault-index")
        .join(format!("{vault_id:016x}"))
        .join("index.bin")
}

/// `$XDG_CACHE_HOME`, else `$HOME/.cache`.
pub fn cache_root() -> Option<PathBuf> {
    match std::env::var_os("XDG_CACHE_HOME") {
        Some(dir) if !dir.is_empty() => Some(PathBuf::from(dir)),
        _ => std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")),
    }
}

/// The vault's identity: its root path plus its first commit (so a re-cloned vault at the same
/// path, or the same history at another path, gets its own index).
pub fn vault_id(root: &Path, first_commit: Option<&str>) -> u64 {
    let mut bytes = root.as_os_str().as_encoded_bytes().to_vec();
    bytes.push(0);
    bytes.extend_from_slice(first_commit.unwrap_or("").as_bytes());
    hash64(&bytes)
}

/// Order-free hash of `[vault] critical_paths`.
pub fn critical_hash(paths: &[String]) -> u64 {
    let mut sorted: Vec<&str> = paths.iter().map(String::as_str).collect();
    sorted.sort_unstable();
    sorted.dedup();
    hash64(sorted.join("\0").as_bytes())
}

/// The `.md` paths of `git diff --name-status old..new` (run with `-c core.quotePath=false`),
/// made vault-relative by stripping `vault_prefix` (e.g. `".roomia/vault/"`, or `""`). Renames
/// and copies give both paths, so the old one is dropped and the new one parsed.
pub fn paths_from_name_status(output: &str, vault_prefix: &str) -> Vec<String> {
    let mut paths = BTreeSet::new();
    for line in output.lines() {
        let mut fields = line.split('\t');
        let Some(status) = fields.next() else {
            continue;
        };
        if status.is_empty() {
            continue;
        }
        for path in fields {
            if let Some(relative) = path.strip_prefix(vault_prefix)
                && relative.ends_with(".md")
            {
                paths.insert(relative.to_owned());
            }
        }
    }
    paths.into_iter().collect()
}

/// The paths a stat walk says may have changed: new files, files whose size or mtime differs,
/// files whose mtime is within [`UNTRUSTED_MTIME_NS`] of the index build time (a same-second
/// edit can keep both), and indexed files the walk no longer saw.
pub fn paths_from_stat_walk(index: &VaultIndex, rows: &[StatRow]) -> Vec<String> {
    let built = index.header().meta.built_at_ns;
    let mut seen = vec![false; index.len()];
    let mut paths = BTreeSet::new();
    for row in rows {
        let Some(at) = index.find(&row.path) else {
            paths.insert(row.path.clone());
            continue;
        };
        seen[at] = true;
        let Some(note) = index.get(at) else {
            continue;
        };
        let untrusted = row.mtime_ns.abs_diff(built) <= UNTRUSTED_MTIME_NS.unsigned_abs();
        if untrusted || note.size() != row.size || note.mtime_ns() != row.mtime_ns {
            paths.insert(row.path.clone());
        }
    }
    for (at, seen) in seen.into_iter().enumerate() {
        if !seen && let Some(note) = index.get(at) {
            paths.insert(note.path().to_owned());
        }
    }
    paths.into_iter().collect()
}

/// A fast 64-bit hash (word-at-a-time multiply-rotate with a murmur finaliser): the content hash
/// and the file checksums. Not cryptographic; it only has to catch edits and damage.
pub fn hash64(bytes: &[u8]) -> u64 {
    const K0: u64 = 0x9E37_79B9_7F4A_7C15;
    const K1: u64 = 0xC2B2_AE3D_27D4_EB4F;
    let mut hash = K0 ^ (bytes.len() as u64).wrapping_mul(K1);
    let (chunks, tail) = bytes.as_chunks::<8>();
    let mut mix = |word: u64| {
        hash = (hash ^ word.wrapping_mul(K1))
            .rotate_left(29)
            .wrapping_mul(K0);
    };
    for chunk in chunks {
        mix(u64::from_le_bytes(*chunk));
    }
    let mut word = [0; 8];
    word[..tail.len()].copy_from_slice(tail);
    mix(u64::from_le_bytes(word) ^ ((tail.len() as u64) << 56));
    hash ^= hash >> 33;
    hash = hash.wrapping_mul(0xFF51_AFD7_ED55_8CCD);
    hash ^= hash >> 33;
    hash = hash.wrapping_mul(0xC4CE_B9FE_1A85_EC53);
    hash ^ (hash >> 33)
}

fn folder_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(folder, _)| folder)
}

fn encode_state(state: Staleness) -> u8 {
    match state {
        Staleness::Fresh => 0,
        Staleness::Drift => 1,
        Staleness::Unknown => 2,
        Staleness::MaybeOutdated => 3,
        Staleness::AnchorLost => 4,
    }
}

fn decode_state(byte: u8) -> Option<Staleness> {
    Some(match byte {
        0 => Staleness::Fresh,
        1 => Staleness::Drift,
        2 => Staleness::Unknown,
        3 => Staleness::MaybeOutdated,
        4 => Staleness::AnchorLost,
        _ => return None,
    })
}

fn read_u32(bytes: &[u8], at: usize) -> u32 {
    let mut word = [0; 4];
    word.copy_from_slice(&bytes[at..at + 4]);
    u32::from_le_bytes(word)
}

/// Bounds-checked reads; running off the end is [`Invalid::Truncated`].
struct Cursor<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, at: 0 }
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], Invalid> {
        let end = self.at.checked_add(len).ok_or(Invalid::Truncated)?;
        let slice = self.bytes.get(self.at..end).ok_or(Invalid::Truncated)?;
        self.at = end;
        Ok(slice)
    }

    fn u32(&mut self) -> Result<u32, Invalid> {
        Ok(read_u32(self.take(4)?, 0))
    }

    fn u64(&mut self) -> Result<u64, Invalid> {
        let mut word = [0; 8];
        word.copy_from_slice(self.take(8)?);
        Ok(u64::from_le_bytes(word))
    }

    fn i64(&mut self) -> Result<i64, Invalid> {
        Ok(self.u64()? as i64)
    }

    fn short_str(&mut self) -> Result<&'a str, Invalid> {
        let mut len = [0; 2];
        len.copy_from_slice(self.take(2)?);
        let raw = self.take(usize::from(u16::from_le_bytes(len)))?;
        std::str::from_utf8(raw).map_err(|_| Invalid::Malformed("header text"))
    }
}

/// Interns strings in first-use order, so the table is deterministic.
#[derive(Default)]
struct Strings {
    ids: HashMap<String, u32>,
    ends: Vec<u32>,
    blob: Vec<u8>,
}

impl Strings {
    fn id(&mut self, text: &str) -> Result<u32, Invalid> {
        if let Some(id) = self.ids.get(text) {
            return Ok(*id);
        }
        let id = u32::try_from(self.ends.len()).map_err(|_| Invalid::TooLarge)?;
        if id == NONE {
            return Err(Invalid::TooLarge);
        }
        self.blob.extend_from_slice(text.as_bytes());
        self.ends
            .push(u32::try_from(self.blob.len()).map_err(|_| Invalid::TooLarge)?);
        self.ids.insert(text.to_owned(), id);
        Ok(id)
    }

    fn optional(&mut self, text: Option<&str>) -> Result<u32, Invalid> {
        text.map_or(Ok(NONE), |text| self.id(text))
    }
}

fn push_short_str(out: &mut Vec<u8>, text: &str) -> Result<(), Invalid> {
    let len = u16::try_from(text.len()).map_err(|_| Invalid::TooLarge)?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(text.as_bytes());
    Ok(())
}

/// `entries` must be sorted by path and unique.
fn encode(meta: &BuildMeta, entries: &[IndexEntry]) -> Result<Vec<u8>, Invalid> {
    let too_large = |_| Invalid::TooLarge;
    let mut strings = Strings::default();
    let mut records = Vec::with_capacity(entries.len() * RECORD_LEN);
    let mut alias_starts = vec![0u32];
    let mut alias_ids = Vec::new();
    let mut link_starts = vec![0u32];
    let mut link_ids = Vec::new();
    for entry in entries {
        let note = &entry.note;
        let slots = [
            strings.id(&note.path)?,
            strings.id(&entry.folder)?,
            strings.id(&note.title)?,
            strings.optional(note.note_type.as_deref())?,
            strings.optional(entry.status.as_deref())?,
            strings.optional(note.summary.as_deref())?,
            strings.optional(note.created.as_deref())?,
            strings.optional(note.checked.as_deref())?,
        ];
        for id in slots {
            records.extend_from_slice(&id.to_le_bytes());
        }
        let flags = [
            (note.entry, FLAG_ENTRY),
            (note.faded, FLAG_FADED),
            (note.thick, FLAG_THICK),
            (note.rebuilt, FLAG_REBUILT),
            (note.unfilled, FLAG_UNFILLED),
        ]
        .into_iter()
        .filter(|(on, _)| *on)
        .fold(0, |all, (_, flag)| all | flag);
        records.push(encode_state(entry.state));
        records.push(flags);
        records.extend_from_slice(&[0; 2]);
        records.extend_from_slice(&strings.optional(entry.front.as_deref())?.to_le_bytes());
        records.extend_from_slice(&entry.size.to_le_bytes());
        records.extend_from_slice(&entry.mtime_ns.to_le_bytes());
        records.extend_from_slice(&entry.content_hash.to_le_bytes());
        for alias in &note.aliases {
            alias_ids.push(strings.id(alias)?);
        }
        alias_starts.push(u32::try_from(alias_ids.len()).map_err(too_large)?);
        for link in &note.links {
            link_ids.push(strings.id(link)?);
        }
        link_starts.push(u32::try_from(link_ids.len()).map_err(too_large)?);
    }

    let mut body = Vec::with_capacity(records.len() + strings.blob.len() + 64);
    body.extend_from_slice(
        &u32::try_from(strings.ends.len())
            .map_err(too_large)?
            .to_le_bytes(),
    );
    for end in &strings.ends {
        body.extend_from_slice(&end.to_le_bytes());
    }
    body.extend_from_slice(
        &u32::try_from(strings.blob.len())
            .map_err(too_large)?
            .to_le_bytes(),
    );
    body.extend_from_slice(&strings.blob);
    body.extend_from_slice(
        &u32::try_from(entries.len())
            .map_err(too_large)?
            .to_le_bytes(),
    );
    body.extend_from_slice(&records);
    for list in [&alias_starts, &alias_ids, &link_starts, &link_ids] {
        for value in list {
            body.extend_from_slice(&value.to_le_bytes());
        }
    }

    let mut out = Vec::with_capacity(body.len() + 128);
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&SCHEMA_VERSION.to_le_bytes());
    out.push(u8::from(meta.wiki));
    push_short_str(&mut out, &meta.app_version)?;
    out.extend_from_slice(&meta.vault_id.to_le_bytes());
    push_short_str(&mut out, meta.head.as_deref().unwrap_or(""))?;
    out.extend_from_slice(&meta.built_at_ns.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u64).to_le_bytes());
    out.extend_from_slice(&meta.map_seed.to_le_bytes());
    out.extend_from_slice(&meta.critical_hash.to_le_bytes());
    out.extend_from_slice(&(body.len() as u64).to_le_bytes());
    out.extend_from_slice(&hash64(&body).to_le_bytes());
    let header_hash = hash64(&out);
    out.extend_from_slice(&header_hash.to_le_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

#[cfg(test)]
#[path = "vault_index_tests.rs"]
mod tests;
