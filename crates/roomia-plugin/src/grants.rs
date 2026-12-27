//! Consent and lease data stored in grants.toml.

use roomia_core::platform::os::fs::FileLock as _;
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, TimeDelta, Utc};
use roomia_core::toml_diagnostic::line_of;
use tempfile::NamedTempFile;
use toml_edit::{Document, DocumentMut, InlineTable, Item, Table, TableLike, Value};

use crate::manifest::{
    COMMON, DANGEROUS, DEFAULT_LEASE_DAYS, LEGACY_ORIGIN, Manifest, REMOVED_SECRETS, valid_id,
    valid_origin,
};

pub const FILE_NAME: &str = "grants.toml";
const LEASE_KEYS: &[&str] = &["last_check", "lease_days", "expiry"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum By {
    App,
    Terminal,
}

impl By {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::App => "app",
            Self::Terminal => "terminal",
        }
    }

    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "app" => Some(Self::App),
            "terminal" => Some(Self::Terminal),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ScopeValue {
    Text(String),
    Number(i64),
    List(Vec<String>),
}

impl ScopeValue {
    fn parse(key: &str, value: &Value) -> Option<Self> {
        match key {
            "hosts" | "folders" | "agents" | "paths" => Some(Self::List(
                value
                    .as_array()?
                    .iter()
                    .map(|item| item.as_str().map(str::to_owned))
                    .collect::<Option<_>>()?,
            )),
            "requests_per_minute"
            | "megabytes_per_day"
            | "max_per_day"
            | "min_width"
            | "min_height" => value.as_integer().filter(|v| *v > 0).map(Self::Number),
            _ => Some(Self::Text(value.as_str()?.to_owned())),
        }
    }

    fn to_toml(&self) -> Value {
        match self {
            Self::Text(text) => Value::from(text.as_str()),
            Self::Number(number) => Value::from(*number),
            Self::List(items) => Value::Array(items.iter().map(String::as_str).collect()),
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Scope(BTreeMap<String, ScopeValue>);

impl Scope {
    fn to_toml(&self) -> InlineTable {
        self.0
            .iter()
            .map(|(key, value)| (key, value.to_toml()))
            .collect()
    }
}

fn scope_keys(permission: &str) -> &[&str] {
    match permission {
        "net" => &["hosts", "requests_per_minute", "megabytes_per_day"],
        "notes" => &["folders"],
        "jobs" => &["agents", "max_per_day"],
        "files" => &["paths"],
        "surface" => &["title", "min_width", "min_height"],
        "data" => &["theme", "icons", "planet", "continents"],
        _ => &[],
    }
}

fn available(permission: &str) -> bool {
    matches!(
        permission,
        "settings" | "storage" | "timer" | "room-status" | "net"
    )
}

pub fn declared(manifest: &Manifest, permission: &str) -> bool {
    available(permission)
        && if permission == "net" {
            manifest
                .permissions
                .dangerous
                .iter()
                .any(|p| p == permission)
        } else {
            manifest.permissions.common.iter().any(|p| p == permission)
        }
}

fn manifest_scope(manifest: &Manifest, permission: &str) -> Scope {
    let mut scope = BTreeMap::new();
    if permission == "net"
        && let Some(net) = &manifest.permissions.net
    {
        scope.insert("hosts".into(), ScopeValue::List(net.hosts.clone()));
        scope.insert(
            "requests_per_minute".into(),
            ScopeValue::Number(net.requests_per_minute as i64),
        );
        scope.insert(
            "megabytes_per_day".into(),
            ScopeValue::Number(net.megabytes_per_day as i64),
        );
    }
    Scope(scope)
}

pub fn requested_scope(manifest: &Manifest, permission: &str) -> InlineTable {
    manifest_scope(manifest, permission).to_toml()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Grant {
    scope: Scope,
    module_sha256: String,
    at: DateTime<Utc>,
    by: By,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lease {
    pub last_check: DateTime<Utc>,
    pub lease_days: u64,
    pub expiry: DateTime<Utc>,
}

impl Lease {
    fn new(last_check: DateTime<Utc>, lease_days: u64) -> Result<Self> {
        ensure!(
            (1..=DEFAULT_LEASE_DAYS).contains(&lease_days),
            "lease_days must be between 1 and {DEFAULT_LEASE_DAYS}"
        );
        let expiry = last_check
            .checked_add_signed(TimeDelta::days(lease_days as i64))
            .context("lease expiry is out of range")?;
        Ok(Self {
            last_check,
            lease_days,
            expiry,
        })
    }

    pub fn expired(&self, now: DateTime<Utc>) -> bool {
        now < self.last_check || now >= self.expiry
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PluginGrants {
    lease: Lease,
    grants: BTreeMap<String, Grant>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Grants(BTreeMap<String, PluginGrants>);

impl Grants {
    pub fn read(path: &Path) -> Result<Self> {
        Self::parse(path, &read_text(path)?)
    }

    pub fn parse(path: &Path, text: &str) -> Result<Self> {
        let source = Source { path, text };
        let document = Document::parse(text)
            .map_err(|error| source.error(error.span().map(|span| span.start), error.message()))?;
        let mut plugins = BTreeMap::new();
        for (key, item) in document.iter() {
            let offset = key_offset(document.as_table(), key);
            let id = if let Some((id, origin)) = key.split_once('.') {
                if origin == LEGACY_ORIGIN || !valid_origin(origin) {
                    return Err(source.error(offset, format!("invalid plugin origin {origin:?}")));
                }
                id
            } else {
                key
            };
            valid_id(id)
                .map_err(|err| source.error(offset, format!("invalid plugin ID {id:?}: {err}")))?;
            let table = item
                .as_table()
                .ok_or_else(|| source.error(offset, "expected a plugin table"))?;
            plugins.insert(key.to_owned(), source.plugin(table, offset)?);
        }
        Ok(Self(plugins))
    }

    /// Atomically replace the file. Use update for read-modify-write operations.
    pub fn write(&self, path: &Path) -> Result<()> {
        let parent = parent(path);
        fs::create_dir_all(parent)?;
        let mut temp = NamedTempFile::new_in(parent)?;
        temp.write_all(self.to_toml().as_bytes())?;
        temp.as_file().sync_all()?;
        temp.persist(path)
            .with_context(|| format!("replacing {}", path.display()))?;
        roomia_core::platform::os::fs::sync_dir(parent)?;
        Ok(())
    }

    /// Serialize changes from separate terminal and app processes.
    pub fn update<T>(path: &Path, change: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        fs::create_dir_all(parent(path))?;
        let lock = open_lock(path)?;
        lock.lock_file()?;
        let mut grants = Self::read(path)?;
        let result = change(&mut grants)?;
        grants.write(path)?;
        Ok(result)
    }

    /// Make `update` wait while the returned file lives, so a grant that was read holds until
    /// the work it allows is done. `None` when there is no config folder, so no grant either.
    pub(crate) fn hold(path: &Path) -> Result<Option<File>> {
        match open_lock(path) {
            Ok(lock) => {
                lock.lock_file_shared()?;
                Ok(Some(lock))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) fn has_entry(&self, key: &str) -> bool {
        self.0.contains_key(key)
    }

    pub(crate) fn has_active_grants(&self, key: &str) -> bool {
        self.0
            .get(key)
            .is_some_and(|plugin| !plugin.grants.is_empty())
    }

    pub(crate) fn grant_count(&self, key: &str) -> usize {
        self.0.get(key).map_or(0, |plugin| plugin.grants.len())
    }

    /// Re-key a plugin's grants table entry from `old_key` to `new_key`.
    /// Preserves the lease and each grant's `module_sha256`, `scope`, `at`, and `by`.
    /// Returns `Ok(true)` if an entry moved, or `Ok(false)` if `old_key` was absent or equal.
    pub fn rekey(&mut self, old_key: &str, new_key: &str) -> Result<bool> {
        let (old_id, _) = parse_state_key(old_key)?;
        let (new_id, new_origin) = parse_state_key(new_key)?;
        ensure!(
            old_id == new_id,
            "cannot re-key grants across different plugin IDs ({old_id} -> {new_id})"
        );
        ensure!(
            new_origin.is_some(),
            "cannot re-key grants back to a legacy key ({new_key})"
        );
        if old_key == new_key {
            return Ok(false);
        }
        ensure!(
            !self.has_active_grants(new_key),
            "grants already exist for {new_key}"
        );
        let Some(entry) = self.0.remove(old_key) else {
            return Ok(false);
        };
        self.0.insert(new_key.to_owned(), entry);
        Ok(true)
    }

    pub fn lease(&self, manifest: &Manifest) -> Option<&Lease> {
        self.0
            .get(manifest.state_key().as_ref())
            .map(|plugin| &plugin.lease)
    }

    pub fn lease_expired(&self, manifest: &Manifest, now: DateTime<Utc>) -> bool {
        self.lease(manifest).is_some_and(|lease| {
            lease.expired(now)
                || now.signed_duration_since(lease.last_check)
                    >= TimeDelta::days(manifest.lease_days as i64)
        })
    }

    /// Record a new successful lease check without changing any of the grants.
    pub fn renew(&mut self, manifest: &Manifest, now: DateTime<Utc>) -> Result<()> {
        let lease = Lease::new(now, manifest.lease_days)?;
        self.0
            .entry(manifest.state_key().into_owned())
            .and_modify(|plugin| plugin.lease = lease.clone())
            .or_insert_with(|| PluginGrants {
                lease,
                grants: BTreeMap::new(),
            });
        Ok(())
    }

    pub fn grant(
        &mut self,
        manifest: &Manifest,
        permission: &str,
        by: By,
        at: DateTime<Utc>,
    ) -> Result<()> {
        ensure!(
            declared(manifest, permission),
            "{} does not declare an available {permission} permission",
            manifest.id
        );
        let hash = manifest
            .module_sha256
            .as_deref()
            .context("plugin has no module SHA-256")?;
        // An explicit grant renews the lease from `at`. Callers must reach this only from a
        // person at a terminal or the app switch, never from a plugin call or a roomia call.
        // On an expired lease the other dangerous grants are off, and this consent is not
        // about them, so they are dropped instead of coming back with the renewed lease.
        if self.lease_expired(manifest, at) {
            for &other in DANGEROUS.iter().filter(|&&other| other != permission) {
                self.revoke(manifest, Some(other));
            }
        }
        self.renew(manifest, at)?;
        self.0
            .get_mut(manifest.state_key().as_ref())
            .expect("lease exists")
            .grants
            .insert(
                permission.to_owned(),
                Grant {
                    scope: manifest_scope(manifest, permission),
                    module_sha256: hash.to_ascii_lowercase(),
                    at,
                    by,
                },
            );
        Ok(())
    }

    pub fn revoke(&mut self, manifest: &Manifest, permission: Option<&str>) -> usize {
        let Some(plugin) = self.0.get_mut(manifest.state_key().as_ref()) else {
            return 0;
        };
        revoke(plugin, permission)
    }

    /// Revoke every grant of exactly one state key. Its lease stays.
    pub(crate) fn revoke_key(&mut self, key: &str) {
        if let Some(plugin) = self.0.get_mut(key) {
            revoke(plugin, None);
        }
    }

    /// Administrative revocation by ID, including records left by removed or damaged installs.
    pub fn revoke_id(&mut self, id: &str, permission: Option<&str>) -> usize {
        if valid_id(id).is_err() {
            return 0;
        }
        self.0
            .iter_mut()
            .filter(|(key, _)| key.split('.').next() == Some(id))
            .map(|(_, plugin)| revoke(plugin, permission))
            .sum()
    }

    /// Grants under every state key of `id`, the ones `revoke_id` would remove.
    pub(crate) fn id_grant_count(&self, id: &str) -> usize {
        if valid_id(id).is_err() {
            return 0;
        }
        self.0
            .iter()
            .filter(|(key, _)| key.split('.').next() == Some(id))
            .map(|(_, plugin)| plugin.grants.len())
            .sum()
    }

    /// The lease limits dangerous permissions only. Common ones hold until they are revoked.
    pub fn is_granted(&self, manifest: &Manifest, permission: &str, now: DateTime<Utc>) -> bool {
        self.has_consent(manifest, permission)
            && !(DANGEROUS.contains(&permission) && self.lease_expired(manifest, now))
    }

    // Boot prompts need to identify matching grants even after their leases expire.
    // This alone must never authorize a broker call.
    pub(crate) fn has_consent(&self, manifest: &Manifest, permission: &str) -> bool {
        let Some(plugin) = self.0.get(manifest.state_key().as_ref()) else {
            return false;
        };
        if !declared(manifest, permission) {
            return false;
        }
        plugin.grants.get(permission).is_some_and(|grant| {
            manifest
                .module_sha256
                .as_deref()
                .is_some_and(|hash| hash.eq_ignore_ascii_case(&grant.module_sha256))
                && grant.scope == manifest_scope(manifest, permission)
        })
    }

    fn to_toml(&self) -> String {
        let mut document = DocumentMut::new();
        for (id, plugin) in &self.0 {
            let mut table = Table::new();
            table.insert(
                "last_check",
                toml_edit::value(plugin.lease.last_check.to_rfc3339()),
            );
            table.insert(
                "lease_days",
                toml_edit::value(plugin.lease.lease_days as i64),
            );
            table.insert("expiry", toml_edit::value(plugin.lease.expiry.to_rfc3339()));
            for (permission, grant) in &plugin.grants {
                let mut record = Table::new();
                if !grant.scope.0.is_empty() {
                    record.insert("scope", toml_edit::value(grant.scope.to_toml()));
                }
                record.insert("module_sha256", toml_edit::value(&grant.module_sha256));
                record.insert("at", toml_edit::value(grant.at.to_rfc3339()));
                record.insert("by", toml_edit::value(grant.by.as_str()));
                table.insert(permission, Item::Table(record));
            }
            document.insert(id, Item::Table(table));
        }
        document.to_string()
    }
}

pub(crate) fn parse_state_key(key: &str) -> Result<(&str, Option<&str>)> {
    let (id, origin) = match key.split_once('.') {
        Some((id, origin)) => {
            ensure!(
                origin != LEGACY_ORIGIN && valid_origin(origin),
                "invalid plugin origin {origin:?}"
            );
            (id, Some(origin))
        }
        None => (key, None),
    };
    valid_id(id).map_err(|err| anyhow::anyhow!("invalid plugin ID {id:?}: {err}"))?;
    Ok((id, origin))
}

fn revoke(plugin: &mut PluginGrants, permission: Option<&str>) -> usize {
    match permission {
        Some(permission) => usize::from(plugin.grants.remove(permission).is_some()),
        None => {
            let count = plugin.grants.len();
            plugin.grants.clear();
            count
        }
    }
}

fn open_lock(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path.with_extension("lock"))
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

pub(crate) fn read_text(path: &Path) -> Result<String> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

fn key_offset(table: &dyn TableLike, key: &str) -> Option<usize> {
    table
        .key(key)
        .and_then(|key| key.span())
        .map(|span| span.start)
}

struct Source<'a> {
    path: &'a Path,
    text: &'a str,
}

impl Source<'_> {
    fn error(&self, offset: Option<usize>, message: impl std::fmt::Display) -> anyhow::Error {
        anyhow::anyhow!(
            "{}:{}: {message}",
            self.path.display(),
            offset.map_or(1, |at| line_of(self.text, at))
        )
    }

    fn plugin(&self, table: &Table, offset: Option<usize>) -> Result<PluginGrants> {
        let mut grants = BTreeMap::new();
        // An earlier Roomia could grant plugin secrets. Such a record is read past and the next
        // write drops it; only its time still counts for a table without lease data.
        let mut removed_at = None;
        for (permission, item) in table.iter() {
            if LEASE_KEYS.contains(&permission) {
                continue;
            }
            let at = key_offset(table, permission);
            if permission == REMOVED_SECRETS {
                let grant = item
                    .as_table()
                    .ok_or_else(|| self.error(at, "expected a permission table"))?;
                removed_at = Some(self.timestamp(grant, "at", at)?);
                continue;
            }
            if !COMMON.contains(&permission) && !DANGEROUS.contains(&permission) {
                return Err(self.error(at, format!("unknown permission or key {permission:?}")));
            }
            let grant = item
                .as_table()
                .ok_or_else(|| self.error(at, "expected a permission table"))?;
            grants.insert(permission.to_owned(), self.grant(permission, grant, at)?);
        }
        let lease = if LEASE_KEYS.iter().any(|key| table.contains_key(key)) {
            let last_check = self.timestamp(table, "last_check", offset)?;
            let days_at = key_offset(table, "lease_days").or(offset);
            let days = table
                .get("lease_days")
                .and_then(Item::as_integer)
                .and_then(|days| u64::try_from(days).ok())
                .ok_or_else(|| self.error(days_at, "expected an integer lease_days"))?;
            let lease = Lease::new(last_check, days).map_err(|err| self.error(days_at, err))?;
            if self.timestamp(table, "expiry", offset)? != lease.expiry {
                return Err(self.error(
                    key_offset(table, "expiry"),
                    "expiry must equal last_check plus lease_days",
                ));
            }
            lease
        } else {
            let first = grants
                .values()
                .map(|grant| grant.at)
                .chain(removed_at)
                .min()
                .ok_or_else(|| self.error(offset, "expected lease or grant data"))?;
            Lease::new(first, DEFAULT_LEASE_DAYS).map_err(|err| self.error(offset, err))?
        };
        Ok(PluginGrants { lease, grants })
    }

    fn grant(&self, permission: &str, table: &Table, offset: Option<usize>) -> Result<Grant> {
        for (key, _) in table.iter() {
            if !["scope", "module_sha256", "at", "by"].contains(&key) {
                return Err(
                    self.error(key_offset(table, key), format!("unknown grant key {key:?}"))
                );
            }
        }
        let mut scope = BTreeMap::new();
        if let Some(item) = table.get("scope") {
            let at = key_offset(table, "scope");
            let inline = item
                .as_inline_table()
                .ok_or_else(|| self.error(at, "expected an inline scope table"))?;
            for (key, value) in inline.iter() {
                let at = key_offset(inline, key).or(at);
                if !scope_keys(permission).contains(&key) {
                    return Err(self.error(at, format!("unknown scope key {key:?}")));
                }
                let value = ScopeValue::parse(key, value).ok_or_else(|| {
                    self.error(at, format!("invalid value for scope key {key:?}"))
                })?;
                scope.insert(key.to_owned(), value);
            }
        }
        let hash = self.string(table, "module_sha256", offset)?;
        if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(self.error(
                key_offset(table, "module_sha256"),
                "expected a hexadecimal SHA-256",
            ));
        }
        let by = match self.string(table, "by", offset)? {
            "app" => By::App,
            "terminal" => By::Terminal,
            _ => {
                return Err(
                    self.error(key_offset(table, "by"), "expected by to be app or terminal")
                );
            }
        };
        Ok(Grant {
            scope: Scope(scope),
            module_sha256: hash.to_ascii_lowercase(),
            at: self.timestamp(table, "at", offset)?,
            by,
        })
    }

    fn string<'a>(&self, table: &'a Table, key: &str, offset: Option<usize>) -> Result<&'a str> {
        table.get(key).and_then(Item::as_str).ok_or_else(|| {
            self.error(
                key_offset(table, key).or(offset),
                format!("expected a string for {key}"),
            )
        })
    }

    fn timestamp(&self, table: &Table, key: &str, offset: Option<usize>) -> Result<DateTime<Utc>> {
        self.string(table, key, offset)?.parse().map_err(|err| {
            self.error(
                key_offset(table, key),
                format!("invalid {key} timestamp: {err}"),
            )
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const MANIFEST: &str = r#"schema = 1
id = "hello"
name = "Hello"
version = "0.1.0"
kind = "plugin"
description = "Greets the room."
code_license = "MIT"
api = "0.1"
platforms = ["linux"]
module = "plugin.wasm"
module_sha256 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"

[permissions]
common = ["settings", "timer"]
dangerous = ["net"]

[permissions.net]
hosts = ["example.test"]
requests_per_minute = 10
megabytes_per_day = 2
"#;

    pub(crate) fn manifest() -> Manifest {
        Manifest::parse(Path::new("manifest.toml"), MANIFEST).unwrap()
    }

    fn time() -> DateTime<Utc> {
        "2026-12-12T10:04:00Z".parse().unwrap()
    }

    #[test]
    fn reserved_anchors_id_reports_the_manifest_line() {
        let text = MANIFEST.replace("id = \"hello\"", "id = \"anchors\"");
        let problems = Manifest::parse(Path::new("manifest.toml"), &text).unwrap_err();
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].line, 2);
        assert!(problems[0].suggestion.contains("reserved name anchors"));
    }

    #[test]
    fn grant_round_trip_preserves_identity_scope_time_and_author() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let manifest = manifest();
        let mut grants = Grants::read(&path).unwrap();
        grants.grant(&manifest, "net", By::App, time()).unwrap();
        grants
            .grant(&manifest, "settings", By::Terminal, time())
            .unwrap();
        grants.write(&path).unwrap();

        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("[hello.net]"));
        assert!(text.contains("hosts = [\"example.test\"]"));
        assert!(text.contains("lease_days = 3"));
        assert_eq!(Grants::read(&path).unwrap(), grants);
        assert!(grants.is_granted(&manifest, "net", time()));
        assert!(grants.is_granted(&manifest, "settings", time()));
        assert!(!grants.is_granted(&manifest, "timer", time()));
    }

    #[test]
    fn grants_are_bound_to_the_module_and_scope() {
        let mut manifest = manifest();
        let mut grants = Grants::default();
        grants
            .grant(&manifest, "net", By::Terminal, time())
            .unwrap();
        manifest
            .permissions
            .net
            .as_mut()
            .unwrap()
            .hosts
            .push("more.test".into());
        assert!(!grants.is_granted(&manifest, "net", time()));
        manifest.permissions.net.as_mut().unwrap().hosts.pop();
        manifest.module_sha256 = Some("b".repeat(64));
        assert!(!grants.is_granted(&manifest, "net", time()));
    }

    #[test]
    fn unknown_keys_report_the_line_at_each_level() {
        let path = Path::new(FILE_NAME);
        let mut grants = Grants::default();
        grants.grant(&manifest(), "net", By::App, time()).unwrap();
        let text = grants.to_toml();
        for (field, typo) in [
            ("lease_days", "lease_day"),
            ("[hello.net]", "[hello.nte]"),
            ("module_sha256", "module_sha25"),
            ("requests_per_minute", "request_per_minute"),
        ] {
            let line = 1 + text.lines().position(|line| line.contains(field)).unwrap();
            let error = Grants::parse(path, &text.replace(field, typo)).unwrap_err();
            assert!(
                error
                    .to_string()
                    .starts_with(&format!("grants.toml:{line}: unknown")),
                "{error}"
            );
        }
    }

    #[test]
    fn old_grant_layout_uses_a_three_day_lease() {
        let text = format!(
            "[hello.timer]\nmodule_sha256 = \"{}\"\nat = \"2026-12-12T10:04:00Z\"\nby = \"terminal\"\n",
            "a".repeat(64),
        );
        let grants = Grants::parse(Path::new(FILE_NAME), &text).unwrap();
        assert_eq!(grants.lease(&manifest()).unwrap().lease_days, 3);
        assert!(!grants.lease_expired(&manifest(), time() + TimeDelta::days(2)));
        assert!(grants.lease_expired(&manifest(), time() + TimeDelta::days(3)));
    }

    #[test]
    fn a_secrets_grant_from_an_earlier_roomia_is_dropped_and_blocks_nothing() {
        let record = |permission: &str, scope: &str| {
            format!(
                "[hello.{permission}]\n{scope}module_sha256 = \"{}\"\n\
                 at = \"2026-12-12T10:04:00Z\"\nby = \"terminal\"\n",
                "a".repeat(64),
            )
        };
        let secrets = record("secrets", "scope = { names = { api_key = \"API key\" } }\n");
        let text = format!("{secrets}{}", record("timer", ""));
        let grants = Grants::parse(Path::new(FILE_NAME), &text).unwrap();
        assert_eq!(grants.grant_count("hello"), 1);
        assert!(grants.is_granted(&manifest(), "timer", time()));
        assert!(!grants.is_granted(&manifest(), "secrets", time()));
        assert!(!grants.to_toml().contains("secrets"));

        let alone = Grants::parse(Path::new(FILE_NAME), &secrets).unwrap();
        assert_eq!(alone.grant_count("hello"), 0);
        assert!(!alone.to_toml().contains("secrets"));
    }

    #[test]
    fn grants_and_leases_are_scoped_to_the_origin() {
        let mut first = manifest();
        first.origin = format!("url-{}", "0".repeat(64));
        let mut second = manifest();
        second.origin = format!("url-{}", "1".repeat(64));
        let mut grants = Grants::default();
        let now = time();
        grants.grant(&first, "timer", By::App, now).unwrap();
        assert!(grants.lease(&second).is_none());
        assert!(!grants.is_granted(&second, "timer", now));
        assert!(!grants.is_granted(&manifest(), "timer", now));
        grants.grant(&second, "timer", By::App, now).unwrap();
        let mut grants = Grants::parse(Path::new(FILE_NAME), &grants.to_toml()).unwrap();
        assert_eq!(grants.revoke(&second, Some("timer")), 1);
        assert!(!grants.is_granted(&second, "timer", now));
        assert!(grants.is_granted(&first, "timer", now));
        assert_eq!(grants.revoke_id("hello", None), 1);
        assert!(!grants.is_granted(&first, "timer", now));
    }

    #[test]
    fn expired_lease_denies_only_dangerous_grants_until_renewal() {
        let text = MANIFEST.replace("schema = 1", "schema = 1\nlease_days = 1");
        let manifest = Manifest::parse(Path::new("manifest.toml"), &text).unwrap();
        let mut grants = Grants::default();
        let at = time();
        for permission in ["timer", "net"] {
            grants
                .grant(&manifest, permission, By::Terminal, at)
                .unwrap();
        }
        let expiry = at + TimeDelta::days(1);
        assert_eq!(grants.lease(&manifest).unwrap().expiry, expiry);
        assert!(grants.is_granted(&manifest, "net", expiry - TimeDelta::nanoseconds(1)));
        assert!(!grants.is_granted(&manifest, "net", expiry));
        assert!(grants.is_granted(&manifest, "timer", expiry));
        grants.renew(&manifest, expiry).unwrap();
        let lease = grants.lease(&manifest).unwrap();
        assert_eq!(lease.last_check, expiry);
        assert_eq!(lease.lease_days, 1);
        assert_eq!(lease.expiry, expiry + TimeDelta::days(1));
        assert!(grants.is_granted(&manifest, "net", expiry));
        assert!(grants.is_granted(&manifest, "timer", expiry));
    }

    #[test]
    fn explicit_grant_renews_an_expired_lease() {
        let manifest = manifest();
        let mut grants = Grants::default();
        grants.grant(&manifest, "net", By::App, time()).unwrap();
        let late = time() + TimeDelta::days(5);
        assert!(grants.lease_expired(&manifest, late));
        assert!(!grants.is_granted(&manifest, "net", late));
        grants.grant(&manifest, "net", By::App, late).unwrap();
        let lease = grants.lease(&manifest).unwrap();
        assert_eq!(lease.last_check, late);
        assert_eq!(lease.expiry, late + TimeDelta::days(3));
        assert!(grants.is_granted(&manifest, "net", late));
    }

    #[test]
    fn granting_on_an_expired_lease_does_not_revive_other_dangerous_grants() {
        let manifest = manifest();
        let mut grants = Grants::default();
        for permission in ["net", "settings"] {
            grants
                .grant(&manifest, permission, By::App, time())
                .unwrap();
        }
        // While the lease holds, another grant leaves net alone.
        let soon = time() + TimeDelta::days(1);
        grants.grant(&manifest, "timer", By::App, soon).unwrap();
        assert!(grants.is_granted(&manifest, "net", soon));

        let late = soon + TimeDelta::days(5);
        assert!(!grants.is_granted(&manifest, "net", late));
        grants.grant(&manifest, "timer", By::App, late).unwrap();
        assert!(!grants.lease_expired(&manifest, late));
        assert!(!grants.is_granted(&manifest, "net", late));
        assert!(!grants.has_consent(&manifest, "net"));
        for permission in ["timer", "settings"] {
            assert!(grants.is_granted(&manifest, permission, late));
        }
    }

    #[test]
    fn revoke_leaves_the_lease_unchanged() {
        let manifest = manifest();
        let mut grants = Grants::default();
        grants.grant(&manifest, "timer", By::App, time()).unwrap();
        let before = grants.lease(&manifest).cloned();
        assert_eq!(grants.revoke(&manifest, Some("timer")), 1);
        assert_eq!(grants.lease(&manifest).cloned(), before);
        grants.grant(&manifest, "net", By::App, time()).unwrap();
        assert_eq!(grants.revoke(&manifest, None), 1);
        assert_eq!(grants.lease(&manifest).cloned(), before);
    }

    #[test]
    fn updates_serialize_and_failed_changes_leave_the_file_intact() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        std::thread::scope(|thread| {
            for permission in ["settings", "timer", "net"] {
                let path = &path;
                thread.spawn(move || {
                    Grants::update(path, |grants| {
                        grants.grant(&manifest(), permission, By::App, time())
                    })
                    .unwrap();
                });
            }
        });

        let before = fs::read(&path).unwrap();
        let error = Grants::update(&path, |grants| -> Result<()> {
            assert_eq!(grants.revoke(&manifest(), None), 3);
            anyhow::bail!("aborted grant update");
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "aborted grant update");
        assert_eq!(fs::read(&path).unwrap(), before);
        Grants::update(&path, |grants| {
            assert_eq!(grants.revoke(&manifest(), Some("settings")), 1);
            assert!(grants.is_granted(&manifest(), "timer", time()));
            assert_eq!(grants.revoke(&manifest(), None), 2);
            Ok(())
        })
        .unwrap();
        assert!(
            !Grants::read(&path)
                .unwrap()
                .is_granted(&manifest(), "timer", time())
        );
    }

    #[test]
    fn rekey_moves_grants_changed_hash_makes_them_inert_and_revoke_id_cleans_both() {
        let legacy = manifest();
        let mut adopted = manifest();
        adopted.origin = format!("url-{}", "1".repeat(64));
        let mut other_origin = manifest();
        other_origin.origin = format!("folder-{}", "2".repeat(64));
        let mut grants = Grants::default();
        let now = time();
        grants
            .grant(&legacy, "settings", By::Terminal, now)
            .unwrap();
        grants.grant(&legacy, "net", By::Terminal, now).unwrap();
        let old_key = legacy.state_key().into_owned();
        let new_key = adopted.state_key().into_owned();

        // One-way: rekeying back to a legacy key is refused.
        assert!(grants.rekey(&new_key, &old_key).is_err());

        assert!(grants.rekey(&old_key, &new_key).unwrap());
        assert!(!grants.has_entry(&old_key));
        assert!(grants.has_entry(&new_key));
        assert!(grants.is_granted(&adopted, "settings", now));
        assert!(grants.is_granted(&adopted, "net", now));

        // Changed module hash makes re-keyed grants inert as today.
        let mut changed = manifest();
        changed.origin = adopted.origin.clone();
        changed.module_sha256 = Some("b".repeat(64));
        assert!(!grants.is_granted(&changed, "settings", now));
        assert!(!grants.is_granted(&changed, "net", now));

        // Re-keying when target already has active grants is refused.
        grants
            .grant(&other_origin, "timer", By::Terminal, now)
            .unwrap();
        assert!(
            grants
                .rekey(other_origin.state_key().as_ref(), &new_key)
                .is_err()
        );

        // revoke_id cleans both old/other and new keys for the plugin ID.
        grants.grant(&legacy, "timer", By::Terminal, now).unwrap();
        assert_eq!(grants.revoke_id("hello", None), 4);
        assert!(!grants.is_granted(&legacy, "timer", now));
        assert!(!grants.is_granted(&adopted, "settings", now));
        assert!(!grants.is_granted(&adopted, "net", now));
        assert!(!grants.is_granted(&other_origin, "timer", now));
    }
}
