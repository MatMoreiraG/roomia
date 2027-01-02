//! The trusted side of a plugin session. The runtime gets a grant decision for each import.

use roomia_core::platform::os::fs::FileLock as _;
use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use chrono::Utc;
pub use roomia_plugin_host::frames;
use roomia_plugin_log::{Decision, Entry, Kind, Plugin, sha256_hex};

use crate::{
    approval::{Approvals, Approver, Decision as ApprovalDecision},
    grants::{self, Grants},
    install::{self, Paths},
    manifest::{self, Manifest},
    net,
    revocation::Revocations,
    room_status,
    session_log::{SessionLog, one_line},
    settings::{self, Settings},
    storage::{self, Storage},
};
use frames::{
    Activity, Call, Capability, Event, HostError, Import, ImportValue, Limits, Load,
    MAX_NET_REQUEST_BODY_BYTES, NetRequest, Request, Response, Value, read_frame, write_frame,
};
use roomia_core::room::Room;

const CAPABILITIES: [Capability; 5] = [
    Capability::Settings,
    Capability::Timer,
    Capability::Net,
    Capability::Storage,
    Capability::RoomStatus,
];
const LATEST_SEEN_FILE: &str = "latest-seen";
const REVOKE_POLL_INTERVAL: Duration = Duration::from_millis(100);
const MIN_TIMER_INTERVAL: Duration = Duration::from_secs(1);
const MAX_TIMERS: usize = 8;
/// `result` of the record written before a `net.fetch` starts.
const NET_STARTED: &str = "started";
const MAX_RUNTIME_STDERR_BYTES: usize = 4096;
/// Restarts of a crashing runtime within `RESTART_WINDOW` before the plugin is quarantined.
const MAX_RESTARTS: usize = 3;
const RESTART_WINDOW: Duration = Duration::from_secs(10 * 60);

pub fn default_log_dir() -> Option<PathBuf> {
    roomia_plugin_log::default_dir()
}

/// Select the newest installed version. The directory and manifest must name the same version.
pub fn installed(plugins: &Path, id: &str) -> Result<(PathBuf, Manifest)> {
    manifest::valid_id(id).map_err(|err| anyhow::anyhow!("invalid plugin ID {id:?}: {err}"))?;
    let _lock = install::read_lock(plugins)?;
    let root = plugins.join(id);
    ensure!(
        fs::symlink_metadata(&root)?.is_dir(),
        "invalid installed plugin directory"
    );
    let version = install::installed_versions(&root)?
        .into_iter()
        .max()
        .with_context(|| format!("no installed version of {id}"))?;
    let dir = root.join(version.to_string());
    let manifest = install::read_installed(&dir, id, &version)?;
    Ok((dir, manifest))
}

pub fn verified_component(dir: &Path, manifest: &Manifest) -> Result<PathBuf> {
    let name = manifest
        .module
        .as_ref()
        .context("plugin has no component")?;
    let expected = manifest
        .module_sha256
        .as_ref()
        .context("plugin has no module SHA-256")?;
    let dir = roomia_core::platform::os::fs::canonicalize(dir)?;
    let path = roomia_core::platform::os::fs::canonicalize(dir.join(name))
        .with_context(|| format!("locating {name}"))?;
    ensure!(
        path.starts_with(&dir),
        "component is outside {}",
        dir.display()
    );
    ensure!(path.is_file(), "{} is not a regular file", path.display());
    let bytes = roomia_plugin_host::read_component(&path)
        .with_context(|| format!("reading {}", path.display()))?;
    ensure!(
        sha256_hex(&bytes).eq_ignore_ascii_case(expected),
        "module SHA-256 mismatch for {}",
        path.display()
    );
    Ok(path)
}

struct Snapshot {
    path: PathBuf,
    text: String,
    grants: Grants,
}

impl Snapshot {
    fn read(path: PathBuf) -> Result<Self> {
        let text = grants::read_text(&path)?;
        let grants = Grants::parse(&path, &text)?;
        Ok(Self { path, text, grants })
    }

    fn refresh(&mut self) -> Result<()> {
        // A separate CLI process can replace grants.toml between any two imports.
        // Read each time, but only parse when the contents change.
        let text = grants::read_text(&self.path)?;
        if self.text != text {
            self.grants = Grants::parse(&self.path, &text)?;
            self.text = text;
        }
        Ok(())
    }
}

/// Refuse a plugin whose module hash or ID the marketplace revoked (design load check, step 2).
/// Every start checks this. Call it earlier to refuse before asking the user anything.
pub fn check_not_revoked(paths: &Paths, manifest: &Manifest) -> Result<()> {
    let revocations = crate::market::client::revocations_for(paths)?;
    refuse_revoked(revocations.as_ref(), manifest)
}

/// Refuse a plugin the user disabled. Every start checks this. Call it earlier to refuse before
/// asking the user anything.
pub fn check_enabled(paths: &Paths, manifest: &Manifest) -> Result<()> {
    ensure!(
        !install::is_disabled(&paths.plugins, &manifest.id),
        "plugin {id} is disabled. Run `roomia plugin enable {id}` to use it",
        id = manifest.id
    );
    Ok(())
}

fn refuse_revoked(revocations: Option<&Revocations>, manifest: &Manifest) -> Result<()> {
    if let Some(list) = revocations
        && let Err(revoked) = list.check(manifest)
    {
        bail!(
            "plugin {} is revoked by the marketplace and does not load: {}",
            manifest.id,
            revoked.reason()
        );
    }
    Ok(())
}

/// The runtime process died, broke the protocol, or was stopped by a trap or a limit. Errors of
/// the broker itself and errors the plugin returned are never this type.
#[derive(Debug, thiserror::Error)]
#[error("{reason}")]
struct Crash {
    reason: String,
    /// The process went away without an answer. Only then does its exit status say why.
    died: bool,
    /// The plugin used up its fuel, time, memory or stack.
    limit: bool,
}

impl Crash {
    fn died(reason: impl ToString) -> Self {
        Self {
            reason: reason.to_string(),
            died: true,
            limit: false,
        }
    }

    fn answered(reason: impl ToString) -> Self {
        Self {
            reason: reason.to_string(),
            died: false,
            limit: false,
        }
    }
}

fn send(output: &mut impl Write, request: &Request) -> Result<()> {
    write_frame(output, request).map_err(|error| match error.kind() {
        // The broker's own frame is too large. The runtime did nothing wrong.
        io::ErrorKind::InvalidData => error.into(),
        _ => Crash::died(error).into(),
    })
}

fn receive(input: &mut impl Read) -> Result<Response> {
    match read_frame(input) {
        Ok(Some(response)) => Ok(response),
        Ok(None) => Err(Crash::died("plugin host closed its output before replying").into()),
        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
            Err(Crash::answered(error).into())
        }
        Err(error) => Err(Crash::died(error).into()),
    }
}

/// The plugin cannot go on after a trap or a limit. Any other error is an answer.
fn host_failure(error: HostError) -> anyhow::Error {
    match error {
        HostError::Trap(_) => Crash::answered(error).into(),
        HostError::Limit(_) => Crash {
            limit: true,
            ..Crash::answered(error)
        }
        .into(),
        _ => error.into(),
    }
}

/// Why a capability is denied before the grants are consulted. `Disabled` and `Revoked` deny
/// every capability, the others only the dangerous ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Block {
    Disabled,
    Revoked,
    LeaseExpired,
    ClockBack,
}

impl Block {
    fn message(self) -> &'static str {
        match self {
            Self::Disabled => "denied: plugin is disabled",
            Self::Revoked => "denied: plugin is revoked by the marketplace",
            Self::LeaseExpired => "denied: lease expired, consent is needed again",
            Self::ClockBack => "denied: clock moved back, consent is needed again",
        }
    }
}

/// Load the current revocation index at the runtime launch boundary and enforce it. `held` is
/// the one the broker was built with, kept when none is found now.
fn revocations_before_launch(
    paths: &Paths,
    manifest: &Manifest,
    held: Option<Revocations>,
    load: impl FnOnce(&Paths) -> Result<Option<Revocations>>,
) -> Result<Option<Revocations>> {
    let revocations = load(paths)?.or(held);
    refuse_revoked(revocations.as_ref(), manifest)?;
    Ok(revocations)
}

/// Common imports backed by broker state.
pub enum CommonCall {
    SettingsGet(String),
    SettingsKeys,
    StorageGet(String),
    StorageSet(String, Vec<u8>),
    StorageDelete(String),
    StorageList(String),
    Room,
    Jobs(u16),
    Quotas,
}

impl CommonCall {
    fn from_import(call: Import) -> Option<Self> {
        Some(match call {
            Import::SettingsGet(key) => Self::SettingsGet(key),
            Import::SettingsKeys => Self::SettingsKeys,
            Import::StorageGet(key) => Self::StorageGet(key),
            Import::StorageSet(key, bytes) => Self::StorageSet(key, bytes),
            Import::StorageDelete(key) => Self::StorageDelete(key),
            Import::StorageList(prefix) => Self::StorageList(prefix),
            Import::Room => Self::Room,
            Import::Jobs(limit) => Self::Jobs(limit),
            Import::Quotas => Self::Quotas,
            Import::TimerSet { .. }
            | Import::TimerClear(_)
            | Import::NetFetch(_)
            | Import::NetFetchOversized { .. } => return None,
        })
    }

    fn permission(&self) -> &'static str {
        match self {
            Self::SettingsGet(_) | Self::SettingsKeys => "settings",
            Self::StorageGet(_)
            | Self::StorageSet(..)
            | Self::StorageDelete(_)
            | Self::StorageList(_) => "storage",
            Self::Room | Self::Jobs(_) | Self::Quotas => "room-status",
        }
    }
}

pub enum CommonValue {
    Unit,
    Setting(Option<Value>),
    Keys(Vec<String>),
    Bytes(Option<Vec<u8>>),
    Room(room_status::Room),
    Jobs(Vec<room_status::Job>),
    Quotas(Vec<room_status::Quota>),
}

impl From<CommonValue> for ImportValue {
    fn from(value: CommonValue) -> Self {
        match value {
            CommonValue::Unit => Self::Unit,
            CommonValue::Setting(value) => Self::Setting(value),
            CommonValue::Keys(keys) => Self::Keys(keys),
            CommonValue::Bytes(bytes) => Self::Bytes(bytes),
            CommonValue::Room(room) => Self::Room(room),
            CommonValue::Jobs(jobs) => Self::Jobs(jobs),
            CommonValue::Quotas(quotas) => Self::Quotas(quotas),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum CommonError {
    Denied,
    Invalid(&'static str),
    Limit(&'static str),
    Unavailable,
    Failed(&'static str),
}

impl From<storage::Error> for CommonError {
    fn from(error: storage::Error) -> Self {
        match error {
            storage::Error::Invalid(message) => Self::Invalid(message),
            storage::Error::Limit(message) => Self::Limit(message),
            storage::Error::Io(_) => Self::Failed("plugin storage operation failed"),
        }
    }
}

impl CommonError {
    fn host_error(self, capability: Capability) -> HostError {
        match self {
            Self::Denied => HostError::Denied(capability),
            Self::Invalid(message) => HostError::Invalid(message.into()),
            Self::Limit(message) => HostError::CapabilityLimit(message.into()),
            Self::Unavailable => HostError::Unavailable(capability),
            Self::Failed(message) => HostError::Failed(message.into()),
        }
    }
}

pub struct CommonCapabilities {
    grants: Snapshot,
    manifest: Manifest,
    settings: Settings,
    storage: PathBuf,
    paths: Paths,
    room: Option<Room>,
    /// Greatest clock reading this broker has seen, for the lease clock-regression check.
    /// The `latest-seen` file next to the grants keeps it across boots and brokers.
    latest_seen: Cell<Option<chrono::DateTime<Utc>>>,
    /// The latest verified revocation index, when the host has one. None means no check.
    revocations: Option<Revocations>,
    origin: install::OriginWatch,
}

impl CommonCapabilities {
    pub fn open(paths: &Paths, manifest: Manifest, room: Option<Room>) -> Result<Self> {
        let mut common = Self::new(paths, manifest, room)?;
        if let Err(error) = common.refresh_settings() {
            eprintln!("{error:#}");
        }
        Ok(common)
    }

    fn new(paths: &Paths, manifest: Manifest, room: Option<Room>) -> Result<Self> {
        let revocations = crate::market::client::revocations_for(paths)?;
        let grants = Snapshot::read(paths.grants())?;
        let settings = Settings::new(
            settings::file_path(&paths.config, &manifest),
            settings::defaults(&manifest)?,
        );
        Ok(Self {
            grants,
            manifest,
            settings,
            storage: paths.storage.clone(),
            paths: paths.clone(),
            room,
            latest_seen: Cell::new(None),
            revocations,
            origin: install::OriginWatch::default(),
        })
    }

    /// Use a verified revocation index for every later request.
    pub fn set_revocations(&mut self, revocations: Revocations) {
        self.revocations = Some(revocations);
    }

    pub fn refresh_settings(&mut self) -> Result<bool> {
        self.settings.refresh()
    }

    /// Advance the greatest clock reading seen, from memory and the `latest-seen` file.
    /// Returns the value from before this reading. Writing is best effort.
    fn observe(&self, now: chrono::DateTime<Utc>) -> chrono::DateTime<Utc> {
        let path = self.grants.path.with_file_name(LATEST_SEEN_FILE);
        let stored = fs::read_to_string(&path)
            .ok()
            .and_then(|text| chrono::DateTime::parse_from_rfc3339(text.trim()).ok())
            .map(|time| time.with_timezone(&Utc));
        let latest_seen = [self.latest_seen.get(), stored]
            .into_iter()
            .flatten()
            .max()
            .unwrap_or(now);
        let advanced = latest_seen.max(now);
        self.latest_seen.set(Some(advanced));
        if stored != Some(advanced) {
            let _ = fs::write(&path, advanced.to_rfc3339());
        }
        latest_seen
    }

    /// A disabled or revoked plugin is blocked from everything. An expired lease or a clock
    /// that went back blocks the dangerous permissions only, and the common ones keep working.
    /// A runtime request cannot ask the user, so it fails closed.
    fn block(&self, permission: &str) -> Option<Block> {
        let now = Utc::now();
        let latest_seen = self.observe(now);
        if self.disabled() {
            return Some(Block::Disabled);
        }
        if self
            .revocations
            .as_ref()
            .is_some_and(|list| list.check(&self.manifest).is_err())
        {
            return Some(Block::Revoked);
        }
        if !crate::manifest::DANGEROUS.contains(&permission) {
            return None;
        }
        match crate::lease::check(
            std::slice::from_ref(&self.manifest),
            &self.grants.grants,
            now,
            latest_seen,
        ) {
            crate::lease::Outcome::Valid => None,
            crate::lease::Outcome::Expired { .. } if now < latest_seen => Some(Block::ClockBack),
            crate::lease::Outcome::Expired { .. } => Some(Block::LeaseExpired),
        }
    }

    fn has_grant(&self, permission: &str) -> bool {
        self.block(permission).is_none()
            && self
                .grants
                .grants
                .is_granted(&self.manifest, permission, Utc::now())
    }

    /// `has_grant` for one call. Every capability is also refused once the plugin is installed
    /// from another origin, or an adoption that replaces it is unfinished, even if something
    /// granted the old one again.
    fn may_call(&self, permission: &str) -> bool {
        self.has_grant(permission) && !self.origin_replaced()
    }

    /// Read from disk every time: another process disables a running plugin.
    fn disabled(&self) -> bool {
        install::is_disabled(&self.paths.plugins, &self.manifest.id)
    }

    fn origin_replaced(&self) -> bool {
        self.origin.replaced(&self.paths.plugins, &self.manifest)
    }

    /// Capabilities the user has granted, also while their lease is expired.
    fn consents(&self) -> BTreeSet<Capability> {
        CAPABILITIES
            .into_iter()
            .filter(|capability| {
                self.grants
                    .grants
                    .has_consent(&self.manifest, capability.permission())
            })
            .collect()
    }

    /// The error for a refused import. A blocked capability names its cause.
    fn denial(&self, capability: Capability) -> HostError {
        match self.block(capability.permission()) {
            Some(block) => HostError::DeniedWithReason(block.message().into()),
            None => HostError::Denied(capability),
        }
    }

    pub fn import(&mut self, call: CommonCall) -> std::result::Result<CommonValue, CommonError> {
        let Ok(_held) = self.refresh_grants(call.permission()) else {
            return Err(CommonError::Denied);
        };
        if !self.may_call(call.permission()) {
            return Err(CommonError::Denied);
        }
        self.import_granted(call)
    }

    /// Reload the grants for one call. For storage, keep the returned file until the call is
    /// done: `install::remove` and an origin adoption revoke the grants and then delete or move
    /// the storage, and a write that was allowed just before would bring the folder back.
    fn refresh_grants(&mut self, permission: &str) -> Result<Option<File>> {
        let held = if permission == "storage" {
            Grants::hold(&self.grants.path)?
        } else {
            None
        };
        self.grants.refresh()?;
        Ok(held)
    }

    fn import_granted(&self, call: CommonCall) -> std::result::Result<CommonValue, CommonError> {
        let store = || Storage::new(&self.storage, &self.manifest);
        let room = |limit| {
            room_status::Snapshot::read(self.room.as_ref().ok_or(CommonError::Unavailable)?, limit)
                .map_err(|_| CommonError::Failed("could not read the room status"))
        };
        Ok(match call {
            CommonCall::SettingsGet(key) => CommonValue::Setting(self.setting(&key)),
            CommonCall::SettingsKeys => CommonValue::Keys(self.setting_keys()),
            CommonCall::StorageGet(key) => CommonValue::Bytes(store()?.get(&key)?),
            CommonCall::StorageSet(key, bytes) => {
                store()?.set(&key, &bytes)?;
                CommonValue::Unit
            }
            CommonCall::StorageDelete(key) => {
                store()?.delete(&key)?;
                CommonValue::Unit
            }
            CommonCall::StorageList(prefix) => {
                let keys = store()?.list(&prefix, frames::MAX_KEYS)?;
                // The runtime refuses a longer list as a protocol fault.
                if keys.len() > frames::MAX_KEYS {
                    return Err(CommonError::Limit("storage.list matches over 16384 keys"));
                }
                CommonValue::Keys(keys)
            }
            CommonCall::Room => CommonValue::Room(room(0)?.room),
            CommonCall::Jobs(limit) => CommonValue::Jobs(room(limit)?.jobs),
            CommonCall::Quotas => CommonValue::Quotas(room(0)?.quotas),
        })
    }

    fn setting(&self, key: &str) -> Option<Value> {
        self.settings.values.get(key).cloned()
    }

    fn setting_keys(&self) -> Vec<String> {
        self.settings.values.keys().cloned().collect()
    }
}

/// The record of one call that is not `net.fetch`. A storage key can hold what the user would not
/// want in a log, so only its size and the digest of the arguments are kept.
fn call_entry(call: &Import) -> Entry {
    let entry = Entry::new(Kind::Call, call.name()).decision(Decision::Allowed);
    match call {
        Import::SettingsGet(key) => entry.args(one_line(format!("key={key}")), key.as_bytes()),
        Import::StorageGet(key) | Import::StorageDelete(key) | Import::StorageList(key) => {
            entry.args("", key.as_bytes()).bytes(key.len() as u64, 0)
        }
        Import::StorageSet(key, value) => {
            let arguments = [key.as_bytes(), b"\0", value].concat();
            entry
                .args("", &arguments)
                .bytes((key.len() + value.len()) as u64, 0)
        }
        Import::TimerSet { id, ms } => {
            let summary = format!("id={id} ms={ms}");
            entry.args(summary.as_str(), summary.as_bytes())
        }
        Import::TimerClear(id) => {
            let summary = format!("id={id}");
            entry.args(summary.as_str(), summary.as_bytes())
        }
        Import::Jobs(limit) => {
            let summary = format!("limit={limit}");
            entry.args(summary.as_str(), summary.as_bytes())
        }
        Import::SettingsKeys
        | Import::Room
        | Import::Quotas
        | Import::NetFetch(_)
        | Import::NetFetchOversized { .. } => entry,
    }
}

/// Bytes of stored data and keys in a reply.
fn value_bytes(value: &ImportValue) -> u64 {
    match value {
        ImportValue::Bytes(Some(bytes)) => bytes.len() as u64,
        ImportValue::Keys(keys) => keys.iter().map(|key| key.len() as u64).sum(),
        _ => 0,
    }
}

fn micros(since: Instant) -> u64 {
    u64::try_from(since.elapsed().as_micros()).unwrap_or(u64::MAX)
}

/// `error`, which stays the one to report, with what went wrong while recording it.
fn with_log_result(error: anyhow::Error, logged: Result<()>) -> anyhow::Error {
    match logged {
        Ok(()) => error,
        Err(log) => error.context(format!("the activity log could not be written: {log:#}")),
    }
}

fn refused_load(error: &anyhow::Error) -> Entry {
    Entry::new(Kind::Refuse, "runtime.load")
        .decision(Decision::Denied)
        .result(one_line(format!("{error:#}")))
}

/// A timer the runtime asked for. The broker sends its events.
struct Timer {
    interval: Duration,
    due: Instant,
}

struct Broker {
    common: CommonCapabilities,
    approvals: Approvals,
    settings_error: Option<String>,
    log: SessionLog,
    net: net::Client,
    timers: BTreeMap<u32, Timer>,
    /// The grants the log says are in effect.
    logged_grants: BTreeSet<Capability>,
    /// The grants the running process knows of. One missing from disk was revoked since.
    consents: BTreeSet<Capability>,
    /// Whether the running process answered at all. Before that, bwrap itself may have failed.
    answered: bool,
}

impl Broker {
    /// Whether the user took a grant away and the plugin has not dealt with it yet.
    fn revoked_meanwhile(&mut self) -> Result<bool> {
        self.common.grants.refresh()?;
        Ok(!self.consents.is_subset(&self.common.consents()))
    }

    /// Take every grant away, as `Revoked::quarantine` does for a marketplace ban. The runtime
    /// process is already gone.
    fn quarantine(&mut self, reason: &str) -> Result<()> {
        let manifest = &self.common.manifest;
        Grants::update(&self.common.grants.path, |grants| {
            Ok(grants.revoke(manifest, None))
        })?;
        self.log.append(
            Entry::new(Kind::Quarantine, "runtime.crash")
                .decision(Decision::Denied)
                .result(reason),
        )
    }

    fn effective(&mut self) -> Result<BTreeSet<Capability>> {
        self.common.grants.refresh()?;
        let mut effective: BTreeSet<_> = CAPABILITIES
            .into_iter()
            .filter(|capability| self.common.has_grant(capability.permission()))
            .collect();
        if !effective.is_empty() && self.common.origin_replaced() {
            effective.clear();
        }
        for capability in CAPABILITIES {
            self.log_grant(capability, effective.contains(&capability))?;
        }
        Ok(effective)
    }

    /// Record a grant that took effect or ended since the last look. The app and the CLI change
    /// grants, also while no broker runs, but only the broker writes the log.
    fn log_grant(&mut self, capability: Capability, granted: bool) -> Result<()> {
        if granted == self.logged_grants.contains(&capability) {
            return Ok(());
        }
        let permission = capability.permission();
        let (kind, args) = if granted {
            self.logged_grants.insert(capability);
            let scope = grants::requested_scope(&self.common.manifest, permission);
            let scope = (!scope.is_empty()).then(|| scope.to_string());
            (Kind::Grant, scope)
        } else {
            self.logged_grants.remove(&capability);
            let block = self.common.block(permission);
            (Kind::Revoke, block.map(|block| block.message().into()))
        };
        let args = args.unwrap_or_default();
        self.log
            .append(Entry::new(kind, permission).args(args.as_str(), args.as_bytes()))
    }

    fn import(&mut self, call: Import, output: &mut impl Write) -> Result<()> {
        let started = Instant::now();
        let capability = call.capability();
        let name = call.name();
        let grants = self.common.refresh_grants(capability.permission());
        let granted = grants.is_ok() && self.common.may_call(capability.permission());
        self.log_grant(capability, granted)?;
        if capability == Capability::Net {
            self.net_import(call, granted, output)?;
            return grants.map(drop);
        }
        let entry = call_entry(&call);
        let result = if !granted {
            Err(self.common.denial(capability))
        } else if capability == Capability::Timer {
            self.timer(call)
        } else {
            match CommonCall::from_import(call) {
                Some(call) => self
                    .common
                    .import_granted(call)
                    .map(ImportValue::from)
                    .map_err(|error| error.host_error(capability)),
                None => Err(HostError::Unavailable(capability)),
            }
        };
        // Release the grants before the reply: the runtime may be slow to read it.
        let grants = grants.map(drop);
        match &result {
            Err(HostError::Denied(_) | HostError::DeniedWithReason(_)) => {
                self.refuse(name, Decision::Denied, "denied")?
            }
            Err(HostError::Unavailable(_)) => {
                self.refuse(name, Decision::Unavailable, "unavailable")?
            }
            result => {
                let mut entry = entry.micros(micros(started));
                match result {
                    Ok(value) => entry.bytes_out = value_bytes(value),
                    Err(error) => {
                        if matches!(error, HostError::CapabilityLimit(_)) {
                            entry.kind = Kind::Limit;
                        }
                        entry.result = one_line(error);
                    }
                }
                self.log.call(entry)?;
            }
        }
        send(output, &Request::ImportResult(result))?;
        grants
    }

    /// The broker keeps the timer table. It applies the 1 s minimum and the
    /// limit of 8 whatever the runtime sends.
    fn timer(&mut self, call: Import) -> std::result::Result<ImportValue, HostError> {
        match call {
            Import::TimerSet { id, ms } => {
                let interval = Duration::from_millis(ms.into());
                if interval < MIN_TIMER_INTERVAL {
                    return Err(HostError::Invalid(
                        "minimum timer interval is 1000 ms".into(),
                    ));
                }
                if self.timers.contains_key(&id) {
                    return Err(HostError::Invalid(format!("timer {id} is already set")));
                }
                if self.timers.len() >= MAX_TIMERS {
                    return Err(HostError::CapabilityLimit("at most 8 active timers".into()));
                }
                let due = Instant::now() + interval;
                self.timers.insert(id, Timer { interval, due });
            }
            Import::TimerClear(id) => {
                self.timers.remove(&id);
            }
            _ => return Err(HostError::Unavailable(Capability::Timer)),
        }
        Ok(ImportValue::Unit)
    }

    fn net_import(&mut self, call: Import, granted: bool, output: &mut impl Write) -> Result<()> {
        let started = Instant::now();
        let (mut audit, request) = match call {
            Import::NetFetch(request) => (
                net::Audit::new(&request.method, &request.url, request.body.len() as u64),
                Ok(request),
            ),
            Import::NetFetchOversized {
                method,
                url,
                body_bytes,
            } => (
                net::Audit::new(&method, &url, body_bytes),
                Err(HostError::CapabilityLimit(
                    if body_bytes > MAX_NET_REQUEST_BODY_BYTES as u64 {
                        "request body exceeds 1 MiB".into()
                    } else {
                        "request metadata exceeds 64 KiB".into()
                    },
                )),
            ),
            _ => unreachable!("only net.fetch frames use the network broker"),
        };
        let permission = Capability::Net.permission();
        let plugin_id = &self.common.manifest.id;
        let summary = audit.approval_summary();
        let approval = if granted {
            self.log.flush()?;
            self.approvals.decide(plugin_id, permission, &summary)
        } else {
            None
        };
        // Grants may be revoked or expire while the approver is waiting.
        let refresh = match approval {
            Some(ApprovalDecision::AllowOnce | ApprovalDecision::AllowForSession) => {
                self.common.grants.refresh()
            }
            _ => Ok(()),
        };
        let allowed = match approval {
            None => granted,
            Some(ApprovalDecision::Deny) => false,
            Some(ApprovalDecision::AllowOnce | ApprovalDecision::AllowForSession) => {
                refresh.is_ok() && self.common.may_call(permission)
            }
        };
        let decision = approval.map(|decision| {
            let decision = match decision {
                ApprovalDecision::AllowOnce => Decision::AskedYes,
                ApprovalDecision::Deny => Decision::AskedNo,
                ApprovalDecision::AllowForSession => Decision::AskedSession,
            };
            (decision, summary.clone())
        });
        let mut sent = false;
        let mut log_error = None;
        let result = if !allowed {
            Err(self.common.denial(Capability::Net))
        } else {
            if approval == Some(ApprovalDecision::AllowForSession) {
                self.approvals.allow_for_session(plugin_id, permission);
            }
            request.and_then(|request: NetRequest| {
                let manifest = &self.common.manifest;
                let scope = manifest
                    .permissions
                    .net
                    .as_ref()
                    .ok_or(HostError::Unavailable(Capability::Net))?;
                let grants = &self.common.grants.path;
                let config = grants.parent().unwrap_or(Path::new("."));
                let live = || {
                    Grants::read(grants)
                        .is_ok_and(|grants| grants.is_granted(manifest, permission, Utc::now()))
                        && !self.common.disabled()
                        && !self.common.origin_replaced()
                };
                // Written and flushed before the request leaves, so a crash or kill during it
                // still leaves a record.
                let log = &mut self.log;
                let mut start = || {
                    let entry = Entry::new(Kind::Call, "net.fetch")
                        .decision(decision.as_ref().map_or(Decision::Allowed, |(d, _)| *d))
                        .args(summary.as_str(), summary.as_bytes())
                        .result(NET_STARTED);
                    log.append(entry).map_err(|error| {
                        log_error = Some(error);
                        HostError::Failed("could not write the activity log".into())
                    })?;
                    sent = true;
                    Ok(())
                };
                let result = self.net.fetch(
                    scope,
                    &manifest.id,
                    config,
                    request,
                    &mut audit,
                    &live,
                    &mut start,
                );
                // A response that came in as the grant went away is not delivered either.
                if live() {
                    result
                } else {
                    Err(self.common.denial(Capability::Net))
                }
            })
        };
        // No plugin runs without its log.
        if let Some(error) = log_error {
            return Err(error);
        }
        let entry = audit.entry(&result, decision);
        let entry = entry.micros(micros(started));
        if sent {
            self.log.append(entry)?;
        } else if entry.kind == Kind::Refuse {
            self.log.refuse(entry)?;
        } else {
            self.log.call(entry)?;
        }
        send(
            output,
            &Request::ImportResult(result.map(ImportValue::NetResponse)),
        )?;
        refresh
    }

    fn refresh_settings(&mut self) -> bool {
        match self.common.refresh_settings() {
            Ok(changed) => {
                self.settings_error = None;
                changed
            }
            Err(error) => {
                let error = format!("{error:#}");
                if self.settings_error.as_ref() != Some(&error) {
                    eprintln!("{error}");
                    self.settings_error = Some(error);
                }
                false
            }
        }
    }

    fn refuse(&mut self, call: &str, decision: Decision, result: &str) -> Result<()> {
        self.log.refuse(
            Entry::new(Kind::Refuse, call)
                .decision(decision)
                .result(result),
        )
    }

    /// Call the guest and record how it went.
    fn call_guest(
        &mut self,
        input: &mut impl Read,
        output: &mut impl Write,
        call: Call,
    ) -> Result<()> {
        let (name, event) = match &call {
            Call::Init => ("guest.init", String::new()),
            Call::Shutdown => ("guest.shutdown", String::new()),
            Call::OnEvent(event) => (
                "guest.on-event",
                match event {
                    Event::Timer(id) => format!("timer id={id}"),
                    Event::RoomChanged => "room-changed".into(),
                    Event::SettingsChanged => "settings-changed".into(),
                    Event::Granted(permission) => format!("granted {permission}"),
                    Event::Revoked(permission) => format!("revoked {permission}"),
                },
            ),
        };
        let mut entry = Entry::new(Kind::Export, name).args(event.as_str(), event.as_bytes());
        let started = Instant::now();
        let result = self.exchange(input, output, Request::Call(call));
        entry.micros = micros(started);
        match result {
            Ok(activity) => {
                for log in &activity.logs {
                    eprintln!("[{}] {:?}", self.common.manifest.id, log.message);
                }
                entry.fuel = activity.fuel;
                self.log.call(entry)
            }
            Err(error) => {
                if error
                    .downcast_ref()
                    .is_some_and(|crash: &Crash| crash.limit)
                {
                    entry.kind = Kind::Limit;
                }
                // A plugin words its own error, and must not word it as a success.
                let entry = entry.result(one_line(format!("error: {error:#}")));
                Err(with_log_result(error, self.log.append(entry)))
            }
        }
    }

    fn exchange(
        &mut self,
        input: &mut impl Read,
        output: &mut impl Write,
        request: Request,
    ) -> Result<Activity> {
        let loading = matches!(request, Request::BrokeredLoad(_));
        send(output, &request)?;
        loop {
            let response = receive(input).map_err(|error| match error.downcast_ref::<Crash>() {
                // The first answer ever, so no plugin code had a part in it.
                Some(crash) if loading && !self.answered && !crash.died => anyhow::anyhow!(
                    "roomia-plugin-host answered in a way this Roomia does not know. Install both \
                     from the same version ({error:#})"
                ),
                _ => error,
            })?;
            self.answered = true;
            match response {
                Response::Import(call) => self.import(call, output)?,
                Response::Loaded(reply) if loading => {
                    return reply.map_err(|failure| host_failure(failure.error));
                }
                Response::Called(reply) if !loading => {
                    reply.result.map_err(host_failure)?;
                    return Ok(reply.activity);
                }
                _ => return Err(Crash::answered("unexpected plugin host response").into()),
            }
        }
    }

    fn session(
        &mut self,
        input: &mut impl Read,
        output: &mut impl Write,
        component_path: PathBuf,
    ) -> Result<()> {
        // A restarted runtime starts with no timers and has not answered yet.
        self.timers.clear();
        self.answered = false;
        let mut effective = self.effective()?;
        self.consents = self.common.consents();
        let declared = CAPABILITIES
            .into_iter()
            .filter(|capability| grants::declared(&self.common.manifest, capability.permission()))
            .collect();
        let load = Load {
            component_path,
            plugin_id: self.common.manifest.id.clone(),
            api: self.common.manifest.api.clone(),
            limits: Limits {
                memory_mib: self.common.manifest.limits.memory_mib,
                call_ms: self.common.manifest.limits.call_ms,
                fuel_per_call: self.common.manifest.limits.call_ms * 100_000,
            },
            declared,
            granted: BTreeSet::new(),
            settings: BTreeMap::new(),
        };
        if let Err(error) = self.exchange(input, output, Request::BrokeredLoad(load)) {
            let logged = self.log.append(refused_load(&error));
            return Err(with_log_result(error, logged));
        }
        self.log.append(Entry::new(Kind::Load, "runtime.load"))?;
        self.call_guest(input, output, Call::Init)?;
        loop {
            self.log.tick()?;
            // An error, not a shutdown call: a disabled plugin gets no more time to run.
            check_enabled(&self.common.paths, &self.common.manifest)?;
            let current = self.effective()?;
            if let Some(revoked) = effective.difference(&current).next().copied() {
                effective.remove(&revoked);
                let event = Event::Revoked(revoked.permission().into());
                self.call_guest(input, output, Call::OnEvent(event))?;
                continue;
            }
            effective = current;
            // The plugin has handled every revocation so far, so a later crash is its own.
            self.consents = self.common.consents();
            if effective.contains(&Capability::Settings) && self.refresh_settings() {
                self.call_guest(input, output, Call::OnEvent(Event::SettingsChanged))?;
                continue;
            }
            if !effective.contains(&Capability::Timer) {
                break;
            }
            let Some((id, due)) = self
                .timers
                .iter()
                .min_by_key(|(_, timer)| timer.due)
                .map(|(&id, timer)| (id, timer.due))
            else {
                break;
            };
            let remaining = due.saturating_duration_since(Instant::now());
            if !remaining.is_zero() {
                thread::sleep(remaining.min(REVOKE_POLL_INTERVAL));
                continue;
            }
            // Due again one interval later, unless the plugin clears it meanwhile.
            if let Some(timer) = self.timers.get_mut(&id) {
                timer.due = Instant::now() + timer.interval;
            }
            self.call_guest(input, output, Call::OnEvent(Event::Timer(id)))?;
        }
        // The broker is stopping the plugin, so dying now is an error but not a `Crash`.
        self.call_guest(input, output, Call::Shutdown)
            .map_err(|error| anyhow::anyhow!("{error:#}"))?;
        Ok(())
    }
}

/// Run with an optional approver for dangerous calls from unverified plugins.
pub fn run_in_room_with_approver(
    host: &Path,
    dir: &Path,
    manifest: Manifest,
    paths: &Paths,
    log_dir: &Path,
    room: Option<Room>,
    approver: Option<Arc<dyn Approver>>,
) -> Result<()> {
    run_session(
        host,
        dir,
        CommonCapabilities::new(paths, manifest, room)?,
        log_dir,
        |_| {},
        approver,
    )
}

/// A notice for the app. Stderr is bounded and escaped before it reaches this API.
#[derive(Debug, PartialEq, Eq)]
pub enum RuntimeNotice {
    Stderr(String),
}

struct RuntimeLaunch {
    command: Command,
    component_path: PathBuf,
}

#[cfg(target_os = "linux")]
fn runtime_launch(host: &Path, dir: &Path, component_path: PathBuf) -> Result<RuntimeLaunch> {
    linux_runtime_launch(
        host,
        dir,
        component_path,
        roomia_core::platform::linux::find_bwrap(),
    )
}

#[cfg(target_os = "linux")]
fn linux_runtime_launch(
    host: &Path,
    dir: &Path,
    component_path: PathBuf,
    bwrap: Option<PathBuf>,
) -> Result<RuntimeLaunch> {
    use roomia_core::platform::linux::{PLUGIN_SANDBOX_DIR, plugin_sandbox_command};

    let bwrap = bwrap.context(
        "plugins require an OS sandbox. Install bubblewrap (bwrap) from your system's packages",
    )?;
    let relative = component_path.strip_prefix(dir)?;
    Ok(RuntimeLaunch {
        command: plugin_sandbox_command(&bwrap, dir, host)?,
        component_path: Path::new(PLUGIN_SANDBOX_DIR).join(relative),
    })
}

#[cfg(not(target_os = "linux"))]
fn runtime_launch(_host: &Path, _dir: &Path, _component_path: PathBuf) -> Result<RuntimeLaunch> {
    bail!(
        "plugins require an OS sandbox, which is unavailable on {}",
        std::env::consts::OS
    )
}

fn read_runtime_stderr(mut input: impl Read) -> Option<String> {
    let mut excerpt = Vec::new();
    let _ = input
        .by_ref()
        .take(MAX_RUNTIME_STDERR_BYTES as u64 + 1)
        .read_to_end(&mut excerpt);
    // Keep draining after the excerpt is full so stderr cannot block the runtime.
    let _ = std::io::copy(&mut input, &mut std::io::sink());
    let truncated = excerpt.len() > MAX_RUNTIME_STDERR_BYTES;
    excerpt.truncate(MAX_RUNTIME_STDERR_BYTES);
    let mut text = String::from_utf8_lossy(excerpt.trim_ascii())
        .escape_default()
        .to_string();
    if truncated {
        text.push_str(" [truncated]");
    }
    (!text.is_empty()).then_some(text)
}

/// Start times of the restarts within the last `RESTART_WINDOW`.
#[derive(Default)]
struct Restarts(Vec<Instant>);

impl Restarts {
    /// Whether a crash at `now` is answered with a restart, which then counts.
    fn allow(&mut self, now: Instant) -> bool {
        self.0.retain(|&t| now.duration_since(t) < RESTART_WINDOW);
        if self.0.len() >= MAX_RESTARTS {
            return false;
        }
        self.0.push(now);
        true
    }
}

/// How one runtime process ended. An error that is not a crash is returned as an error.
enum Exit {
    Clean,
    Crashed(anyhow::Error),
}

/// Whether `program` was told to stop from outside, as a logout or `kill` does: by SIGHUP, SIGINT
/// or SIGTERM. When such a signal reaches the runtime inside the sandbox and not bwrap itself,
/// bwrap exits with 128 + the signal. SIGKILL stays a crash in both forms: the kernel also sends
/// it when the plugin uses up the memory.
///
/// Ask only about a process that died without an answer (`Crash::died`). A plugin cannot cause
/// one of these ends: its component may import nothing that exits or signals (the runtime refuses
/// WASI), a trap or a limit is an answer, and the runtime's own exit codes are 0, 1 and, for a
/// panic, 101. An abort or a fault is another signal.
#[cfg(unix)]
fn told_to_stop(program: &OsStr, status: &ExitStatus) -> bool {
    use std::os::unix::process::ExitStatusExt as _;
    let bwrap = Path::new(program)
        .file_name()
        .is_some_and(|name| name == "bwrap");
    let signal = status
        .signal()
        .or_else(|| status.code().filter(|_| bwrap).map(|code| code - 128));
    matches!(signal, Some(1 | 2 | 15))
}

#[cfg(not(unix))]
fn told_to_stop(_program: &OsStr, _status: &ExitStatus) -> bool {
    false
}

/// Whether a session that ended with `error` counts as a crash of the plugin.
fn is_crash(error: &anyhow::Error, program: &OsStr, status: &ExitStatus) -> bool {
    error
        .downcast_ref::<Crash>()
        .is_some_and(|crash| !(crash.died && told_to_stop(program, status)))
}

/// Run the plugin until it ends. A crash is answered with a restart, at most `MAX_RESTARTS`
/// times within `RESTART_WINDOW`, and then with quarantine. `relaunch` repeats the launch checks
/// before each restart, and its error ends the run. A normal end, a stop from outside and a crash
/// after a revocation never restart. Closing the app ends this thread and, through
/// bwrap's `--die-with-parent`, the runtime.
fn supervise(
    broker: &mut Broker,
    mut launch: RuntimeLaunch,
    mut relaunch: impl FnMut(&mut Broker) -> Result<RuntimeLaunch>,
    report: &mut impl FnMut(RuntimeNotice),
) -> Result<()> {
    let id = broker.common.manifest.id.clone();
    let mut restarts = Restarts::default();
    loop {
        let error = match run_process(broker, &mut launch, report)? {
            Exit::Clean => return Ok(()),
            Exit::Crashed(error) => error,
        };
        if broker.revoked_meanwhile()? {
            return Err(error.context(format!(
                "plugin {id} stopped after a permission was revoked and was not restarted"
            )));
        }
        let reason = one_line(format!("{error:#}"));
        if !restarts.allow(Instant::now()) {
            let crashes = MAX_RESTARTS + 1;
            broker.quarantine(&reason).with_context(|| {
                format!("plugin {id} crashed {crashes} times and could not be quarantined")
            })?;
            bail!(
                "plugin {id} crashed {crashes} times within 10 minutes and was quarantined: all \
                 its grants were removed. Grant its permissions again to use it. Last crash: \
                 {reason}"
            );
        }
        launch = relaunch(broker)
            .with_context(|| format!("plugin {id} crashed and was not restarted ({reason})"))?;
        eprintln!("plugin {id} crashed and is restarted: {reason}");
        broker
            .log
            .append(Entry::new(Kind::Load, "runtime.restart").result(reason))?;
    }
}

/// Check again after setup, as a ban can arrive while the broker is preparing the runtime.
fn spawn_runtime(
    common: &mut CommonCapabilities,
    command: &mut Command,
    load: impl FnOnce(&Paths) -> Result<Option<Revocations>>,
) -> Result<std::process::Child> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    check_enabled(&common.paths, &common.manifest)?;
    common.revocations = revocations_before_launch(
        &common.paths,
        &common.manifest,
        common.revocations.take(),
        load,
    )?;
    command
        .spawn()
        .with_context(|| format!("starting {}", command.get_program().to_string_lossy()))
}

/// Start one runtime process and drive it from load to shutdown.
fn run_process(
    broker: &mut Broker,
    launch: &mut RuntimeLaunch,
    report: &mut impl FnMut(RuntimeNotice),
) -> Result<Exit> {
    let mut child = spawn_runtime(
        &mut broker.common,
        &mut launch.command,
        crate::market::client::revocations_for,
    )
    .map_err(|error| {
        let logged = broker.log.append(refused_load(&error));
        with_log_result(error, logged)
    })?;
    let mut output = child.stdin.take().expect("child stdin is piped");
    let mut input = child.stdout.take().expect("child stdout is piped");
    let stderr = child.stderr.take().expect("child stderr is piped");
    let reader = match thread::Builder::new().spawn(move || read_runtime_stderr(stderr)) {
        Ok(reader) => reader,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error).context("starting plugin stderr reader");
        }
    };
    let mut session = broker.session(&mut input, &mut output, launch.component_path.clone());
    drop(output);
    drop(input);
    if session.is_err() {
        let _ = child.kill();
    }
    let status = child.wait();
    let stderr = reader
        .join()
        .map_err(|_| anyhow::anyhow!("plugin stderr reader panicked"))?;
    let status = status?;
    let mut sandbox_failed = false;
    if let Some(stderr) = stderr {
        // Not the plugin's fault: bwrap could not set the sandbox up, and will not next time.
        sandbox_failed = !broker.answered && stderr.starts_with("bwrap:");
        if !status.success() {
            let message = format!("plugin sandbox or host failed: {stderr}");
            session = match session {
                Ok(()) => Err(anyhow::anyhow!(message)),
                Err(error) => Err(error.context(message)),
            };
        }
        report(RuntimeNotice::Stderr(stderr));
    }
    match session {
        Ok(()) => {
            ensure!(status.success(), "plugin host exited unsuccessfully");
            Ok(Exit::Clean)
        }
        Err(error)
            if !sandbox_failed && is_crash(&error, launch.command.get_program(), &status) =>
        {
            Ok(Exit::Crashed(error))
        }
        Err(error) => Err(error),
    }
}

/// A package that passed the launch checks.
struct Checked {
    /// The canonical package folder.
    dir: PathBuf,
    component: PathBuf,
    verified: bool,
}

/// What must hold before every start of the runtime, restarts included: the plugin is not on the
/// revocation list found now, and its module and origin on disk are still those of the manifest.
fn check_launch(
    common: &mut CommonCapabilities,
    dir: &Path,
    load: impl FnOnce(&Paths) -> Result<Option<Revocations>>,
) -> Result<Checked> {
    let manifest = &common.manifest;
    check_enabled(&common.paths, manifest)?;
    common.revocations =
        revocations_before_launch(&common.paths, manifest, common.revocations.take(), load)?;
    roomia_plugin_log::check_id(&manifest.id)?;
    let dir = roomia_core::platform::os::fs::canonicalize(dir)?;
    let component = verified_component(&dir, manifest)?;
    let pin = install::read_pin(&dir, manifest)?;
    ensure!(
        pin.as_ref()
            .map_or(manifest::LEGACY_ORIGIN, |pin| pin.origin.as_str())
            == manifest.origin(),
        "plugin {} changed origin on disk",
        manifest.id
    );
    Ok(Checked {
        dir,
        component,
        verified: pin.is_some_and(|pin| pin.verified),
    })
}

fn run_session(
    host: &Path,
    dir: &Path,
    common: CommonCapabilities,
    log_dir: &Path,
    mut report: impl FnMut(RuntimeNotice),
    approver: Option<Arc<dyn Approver>>,
) -> Result<()> {
    let manifest = &common.manifest;
    roomia_plugin_log::check_id(&manifest.id)?;
    fs::create_dir_all(log_dir)?;
    let lock = crate::open_lock_file(log_dir.join(format!("{}.lock", manifest.id)))?;
    lock.try_lock_file()
        .with_context(|| format!("locking the activity log for {}", manifest.id))?;
    let log = SessionLog::open(
        log_dir,
        Plugin {
            id: manifest.id.clone(),
            version: manifest.version.clone(),
            module: manifest
                .module_sha256
                .clone()
                .context("plugin has no module SHA-256")?,
        },
    )?;
    let mut broker = Broker {
        common,
        approvals: Approvals::new(false, approver),
        settings_error: None,
        log,
        net: net::Client::default(),
        timers: BTreeMap::new(),
        logged_grants: BTreeSet::new(),
        consents: BTreeSet::new(),
        answered: false,
    };
    let launch = |broker: &mut Broker| {
        let load = crate::market::client::revocations_for;
        let launch = check_launch(&mut broker.common, dir, load).and_then(|checked| {
            broker.approvals.set_verified(checked.verified);
            runtime_launch(host, &checked.dir, checked.component)
        });
        launch.map_err(|error| {
            let logged = broker.log.append(refused_load(&error));
            with_log_result(error, logged)
        })
    };
    let result = launch(&mut broker).and_then(|first| {
        broker.refresh_settings();
        supervise(&mut broker, first, launch, &mut report)
    });
    // A grant taken away during the last call is recorded too.
    let looked = if broker.logged_grants.is_empty() {
        Ok(())
    } else {
        broker.effective().map(drop)
    };
    let closed = looked.and(broker.log.close());
    result?;
    closed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approval::DenyAll;
    use crate::grants::{
        By,
        tests::{MANIFEST, manifest},
    };
    use crate::session_log::MAX_REFUSALS;
    use frames::{CallReply, MAX_RESPONSE_FRAME_BYTES};
    use roomia_plugin_log::{Filter, Record, show, verify};
    use std::{cell::RefCell, io::Cursor, sync::Mutex};

    #[cfg(target_os = "linux")]
    #[test]
    fn missing_bwrap_refuses_runtime_even_with_old_opt_in() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::from_roots(root.path(), root.path());
        let host = root.path().join("roomia-plugin-host");
        let dir = paths.plugins.join("hello");
        let component = dir.join("plugin.wasm");
        fs::create_dir_all(&paths.config).unwrap();
        fs::write(
            paths.config.join("host.toml"),
            "[plugins]\nallow_without_bwrap = true",
        )
        .unwrap();
        let error = linux_runtime_launch(&host, &dir, component, None)
            .err()
            .unwrap();
        assert!(error.to_string().contains("Install bubblewrap (bwrap)"));
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn unavailable_platform_sandbox_refuses_runtime() {
        let error = runtime_launch(
            Path::new("host"),
            Path::new("plugin"),
            "plugin/plugin.wasm".into(),
        )
        .err()
        .unwrap();
        assert!(error.to_string().contains("OS sandbox"));
        assert!(error.to_string().contains(std::env::consts::OS));
    }

    #[test]
    fn runtime_stderr_is_escaped_bounded_and_drained() {
        let mut bytes = b"start\x1b[31m\n\xff".to_vec();
        bytes.resize(MAX_RUNTIME_STDERR_BYTES * 2, b'x');
        let mut input = Cursor::new(bytes);
        let stderr = read_runtime_stderr(&mut input).unwrap();
        assert!(stderr.starts_with(r"start\u{1b}[31m\n\u{fffd}"));
        assert!(stderr.ends_with(" [truncated]"));
        assert_eq!(input.position(), (MAX_RUNTIME_STDERR_BYTES * 2) as u64);
        assert_eq!(read_runtime_stderr(b"".as_slice()), None);
    }

    /// What the log holds, without the anchors.
    fn all_records(dir: &Path) -> Vec<Record> {
        let mut records = show(dir, "hello", &Filter::default()).unwrap().records;
        records.retain(|record| record.kind != Kind::Anchor);
        records
    }

    /// What the plugin did or tried, without the grants.
    fn records(dir: &Path) -> Vec<Record> {
        let mut records = all_records(dir);
        records.retain(|record| !matches!(record.kind, Kind::Grant | Kind::Revoke));
        records
    }

    fn broker(dir: &Path) -> Broker {
        let manifest = manifest();
        let path = dir.join(grants::FILE_NAME);
        Grants::update(&path, |grants| {
            grants.grant(&manifest, "timer", By::Terminal, Utc::now())?;
            grants.grant(&manifest, "net", By::Terminal, Utc::now())
        })
        .unwrap();
        let log = SessionLog::open(
            dir,
            Plugin {
                id: manifest.id.clone(),
                version: manifest.version.clone(),
                module: manifest.module_sha256.clone().unwrap(),
            },
        )
        .unwrap();
        Broker {
            common: CommonCapabilities {
                grants: Snapshot::read(path).unwrap(),
                manifest,
                settings: Settings::new(
                    dir.join("hello.toml"),
                    BTreeMap::from([("name".into(), Value::Str("private-value".into()))]),
                ),
                storage: dir.join("plugin-data"),
                paths: Paths::from_roots(dir, dir),
                room: None,
                latest_seen: Cell::new(None),
                revocations: None,
                origin: install::OriginWatch::default(),
            },
            approvals: Approvals::new(true, None),
            settings_error: None,
            log,
            net: net::Client::default(),
            timers: BTreeMap::new(),
            logged_grants: BTreeSet::new(),
            consents: BTreeSet::new(),
            answered: false,
        }
    }

    #[test]
    fn a_disabled_plugin_does_not_launch_and_gets_nothing_but_keeps_its_grants() {
        let dir = tempfile::tempdir().unwrap();
        let mut broker = broker(dir.path());
        assert!(broker.common.has_grant("timer"));
        let plugin = broker.common.paths.plugins.join("hello");
        fs::create_dir_all(&plugin).unwrap();
        fs::write(plugin.join(".disabled"), "").unwrap();

        assert!(!broker.common.has_grant("timer"));
        assert_eq!(broker.common.block("timer"), Some(Block::Disabled));
        let error = check_launch(&mut broker.common, &plugin, |_| Ok(None))
            .err()
            .unwrap();
        assert!(error.to_string().contains("is disabled"), "{error}");

        fs::remove_file(plugin.join(".disabled")).unwrap();
        assert!(broker.common.has_grant("timer"));
    }

    /// Supervise a shell script in place of the runtime. Returns how often it was started.
    #[cfg(unix)]
    fn supervised(broker: &mut Broker, dir: &Path, body: &str) -> (Result<()>, usize) {
        supervised_with(broker, dir, body, |_| Ok(()))
    }

    /// `supervised` with `check` before each restart.
    #[cfg(unix)]
    fn supervised_with(
        broker: &mut Broker,
        dir: &Path,
        body: &str,
        mut check: impl FnMut(&mut Broker) -> Result<()>,
    ) -> (Result<()>, usize) {
        let launch = || {
            let mut command = Command::new("/bin/sh");
            command
                .arg("-c")
                .arg(format!("echo start >> starts\n{body}"))
                .current_dir(dir);
            RuntimeLaunch {
                command,
                component_path: "plugin.wasm".into(),
            }
        };
        let relaunch = |broker: &mut Broker| check(broker).map(|()| launch());
        let result = supervise(broker, launch(), relaunch, &mut |_| {});
        let starts = fs::read_to_string(dir.join("starts")).unwrap();
        (result, starts.lines().count())
    }

    /// Supervise a runtime that loads, sends one reply per call and waits for its input to end.
    #[cfg(unix)]
    fn answered(
        broker: &mut Broker,
        dir: &Path,
        replies: Vec<std::result::Result<(), HostError>>,
    ) -> (Result<()>, usize) {
        let mut frames = Vec::new();
        write_frame(&mut frames, &Response::Loaded(Ok(Activity::default()))).unwrap();
        for result in replies {
            let reply = CallReply {
                result,
                activity: Activity::default(),
            };
            write_frame(&mut frames, &Response::Called(reply)).unwrap();
        }
        fs::write(dir.join("replies"), frames).unwrap();
        supervised(broker, dir, "cat replies\ncat > /dev/null")
    }

    #[cfg(unix)]
    fn grant_count(dir: &Path) -> usize {
        Grants::read(&dir.join(grants::FILE_NAME))
            .unwrap()
            .grant_count("hello")
    }

    #[cfg(unix)]
    #[test]
    fn a_crashing_runtime_is_restarted_three_times_and_then_quarantined() {
        let dir = tempfile::tempdir().unwrap();
        let mut broker = broker(dir.path());
        let (result, starts) = supervised(&mut broker, dir.path(), "echo broken >&2\nexit 3");
        let error = result.unwrap_err().to_string();
        assert_eq!(starts, 1 + MAX_RESTARTS);
        assert!(error.contains("quarantined"), "{error}");
        assert!(error.contains("broken"), "{error}");
        assert_eq!(grant_count(dir.path()), 0);
        broker.log.close().unwrap();
        let mut records = records(dir.path());
        // Each start failed to load.
        records.retain(|record| record.kind != Kind::Refuse);
        assert_eq!(
            records.iter().map(|record| record.kind).collect::<Vec<_>>(),
            [Kind::Load, Kind::Load, Kind::Load, Kind::Quarantine]
        );
        assert!(
            records
                .iter()
                .all(|record| record.result.contains("broken"))
        );
        let report = verify(dir.path(), "hello").unwrap();
        assert!(report.is_intact());
        assert_eq!(report.anchors, 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_trap_is_a_crash_but_a_plugin_error_and_a_normal_end_are_not() {
        let trap = || Err(HostError::Trap("unreachable".into()));
        for (replies, expected_starts, fails) in [
            // Init, then shutdown because the plugin set no timer.
            (vec![Ok(()), Ok(())], 1, false),
            (vec![trap()], 1 + MAX_RESTARTS, true),
            (vec![Err(HostError::Guest("no room".into()))], 1, true),
            // The broker was already stopping the plugin.
            (vec![Ok(()), trap()], 1, true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut broker = broker(dir.path());
            let (result, starts) = answered(&mut broker, dir.path(), replies);
            assert_eq!(result.is_err(), fails, "{result:?}");
            assert_eq!(starts, expected_starts, "{result:?}");
            let quarantined = expected_starts > 1;
            assert_eq!(grant_count(dir.path()) == 0, quarantined, "{result:?}");
            broker.log.close().unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_runtime_that_dies_after_a_revocation_is_not_restarted() {
        let dir = tempfile::tempdir().unwrap();
        let mut broker = broker(dir.path());
        let after = dir.path().join("after.toml");
        fs::copy(dir.path().join(grants::FILE_NAME), &after).unwrap();
        Grants::update(&after, |grants| {
            assert_eq!(grants.revoke(&manifest(), Some("net")), 1);
            Ok(())
        })
        .unwrap();
        // The first request comes once the broker has read the grants.
        let body = format!(
            "head -c 1 > /dev/null\ncp after.toml {}\nexit 3",
            grants::FILE_NAME
        );
        let (result, starts) = supervised(&mut broker, dir.path(), &body);
        let error = result.unwrap_err().to_string();
        assert!(error.contains("was not restarted"), "{error}");
        assert_eq!(starts, 1);
        assert_eq!(grant_count(dir.path()), 1);
        broker.log.close().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_stop_from_outside_and_a_sandbox_failure_are_not_crashes() {
        for body in [
            "kill -TERM $$",
            "echo 'bwrap: No permissions to create new namespace' >&2\nexit 1",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut broker = broker(dir.path());
            let (result, starts) = supervised(&mut broker, dir.path(), body);
            assert!(result.is_err(), "{body}");
            assert_eq!(starts, 1, "{body}");
            assert_eq!(grant_count(dir.path()), 2, "{body}");
            broker.log.close().unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn only_bwrap_reports_a_stop_from_outside_by_its_exit_code() {
        use std::os::unix::process::ExitStatusExt as _;
        let exit = |code: i32| ExitStatus::from_raw(code << 8);
        let bwrap = OsStr::new("/usr/bin/bwrap");
        let other = OsStr::new("/usr/bin/roomia-plugin-host");
        for signal in [1, 2, 15] {
            assert!(told_to_stop(bwrap, &ExitStatus::from_raw(signal)));
            assert!(told_to_stop(other, &ExitStatus::from_raw(signal)));
            assert!(told_to_stop(bwrap, &exit(128 + signal)));
            assert!(!told_to_stop(other, &exit(128 + signal)));
            assert!(!told_to_stop(bwrap, &exit(signal)));
        }
        // The runtime's own codes, an abort, SIGKILL and a fault.
        for code in [0, 1, 101, 134, 137, 139] {
            assert!(!told_to_stop(bwrap, &exit(code)), "{code}");
        }
        assert!(!told_to_stop(bwrap, &ExitStatus::from_raw(9)));
    }

    /// A trap or a broken frame comes from a runtime that is still there, so no exit status
    /// afterwards turns it into a stop from outside.
    #[cfg(unix)]
    #[test]
    fn a_plugin_that_traps_or_breaks_the_protocol_crashed_whatever_the_exit_status() {
        use std::os::unix::process::ExitStatusExt as _;
        let bwrap = OsStr::new("bwrap");
        let mut truncated = Vec::new();
        write_frame(&mut truncated, &Response::Loaded(Ok(Activity::default()))).unwrap();
        truncated.pop();
        for status in [143 << 8, 15].map(ExitStatus::from_raw) {
            for error in [
                host_failure(HostError::Trap("unreachable".into())),
                host_failure(HostError::Limit(frames::Limit::Fuel)),
                receive(&mut [1, 0, 0, 0, 0xff].as_slice()).unwrap_err(),
            ] {
                assert!(is_crash(&error, bwrap, &status), "{error}");
            }
            for input in [&[][..], &truncated] {
                let error = receive(&mut &*input).unwrap_err().context("stderr");
                assert!(!is_crash(&error, bwrap, &status), "{error:#}");
                assert!(is_crash(&error, bwrap, &ExitStatus::from_raw(137 << 8)));
            }
            let answer = host_failure(HostError::Guest("no room".into()));
            assert!(!is_crash(&answer, bwrap, &status));
        }
    }

    /// `hello` as it is on disk after an install, with `manifest()` as its manifest.
    #[cfg(unix)]
    fn package(dir: &Path, common: &mut CommonCapabilities) -> PathBuf {
        let package = dir.join("package");
        fs::create_dir(&package).unwrap();
        let module = b"module";
        fs::write(package.join("plugin.wasm"), module).unwrap();
        common.manifest.module = Some("plugin.wasm".into());
        common.manifest.module_sha256 = Some(sha256_hex(module));
        package
    }

    #[cfg(unix)]
    #[test]
    fn a_ban_after_launch_checks_prevents_the_runtime_from_starting() {
        let dir = tempfile::tempdir().unwrap();
        let mut broker = broker(dir.path());
        let package = package(dir.path(), &mut broker.common);
        check_launch(&mut broker.common, &package, |_| Ok(None)).unwrap();

        let marker = dir.path().join("started");
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg("touch started")
            .current_dir(dir.path());
        let error = spawn_runtime(&mut broker.common, &mut command, |_| {
            Ok(Some(revoked_index(dir.path())))
        })
        .unwrap_err();
        assert!(error.to_string().contains("does not load: withdrawn"));
        assert!(!marker.exists());
        broker.log.close().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_restart_repeats_the_launch_checks_and_stops_when_one_fails() {
        for (broken, reason) in [
            ("nothing", "quarantined"),
            ("module", "module SHA-256 mismatch"),
            ("origin", "changed origin on disk"),
            ("revoked", "does not load: withdrawn"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut broker = broker(dir.path());
            let package = package(dir.path(), &mut broker.common);
            check_launch(&mut broker.common, &package, |_| Ok(None)).unwrap();
            match broken {
                "module" => fs::write(package.join("plugin.wasm"), b"other").unwrap(),
                "origin" => {
                    let hash = broker.common.manifest.module_sha256.as_ref().unwrap();
                    let commit = "a".repeat(40);
                    let origin = format!("folder-{}", "b".repeat(64));
                    let pin = format!(
                        "commit = '{commit}'\nmodule_sha256 = '{hash}'\norigin = '{origin}'\n"
                    );
                    fs::write(package.join(".roomia-pin.toml"), pin).unwrap();
                }
                _ => {}
            }
            let (result, starts) =
                supervised_with(&mut broker, dir.path(), "exit 3", |broker: &mut Broker| {
                    let load =
                        |_: &Paths| Ok((broken == "revoked").then(|| revoked_index(dir.path())));
                    check_launch(&mut broker.common, &package, load).map(drop)
                });
            let error = format!("{:#}", result.unwrap_err());
            assert!(error.contains(reason), "{broken}: {error}");
            let restarts = if broken == "nothing" { MAX_RESTARTS } else { 0 };
            assert_eq!(starts, 1 + restarts, "{broken}");
            broker.log.close().unwrap();
        }
    }

    /// The real sandbox around a script in place of the runtime. `None` where it cannot start.
    #[cfg(target_os = "linux")]
    fn sandboxed(body: &str, after_exit: impl Fn(&Path)) -> Option<(String, usize, usize)> {
        let bwrap = roomia_core::platform::linux::find_bwrap()?;
        let works = Command::new(bwrap)
            .args(["--unshare-all", "--ro-bind", "/", "/", "true"])
            .output()
            .is_ok_and(|output| output.status.success());
        if !works {
            eprintln!("skipped: bwrap cannot start here");
            return None;
        }
        let dir = tempfile::tempdir().unwrap();
        let Broker {
            mut common, log, ..
        } = broker(dir.path());
        log.close().unwrap();
        let package = package(dir.path(), &mut common);
        // The grants belong to the module hash.
        Grants::update(&common.grants.path, |grants| {
            grants.grant(&common.manifest, "timer", By::Terminal, Utc::now())
        })
        .unwrap();
        common.grants.refresh().unwrap();
        let host = dir.path().join("host");
        // Written by another process: a test that forks meanwhile would inherit a file open for
        // writing here, and running it would fail with ETXTBSY.
        let write = r#"printf '%s\n' '#!/usr/bin/sh' 'echo ran >&2' "$1" > "$2" && chmod 755 "$2""#;
        let written = Command::new("/bin/sh")
            .args(["-c", write, "sh", body])
            .arg(&host)
            .status()
            .unwrap();
        assert!(written.success());
        let mut starts = 0;
        let report = |_| {
            starts += 1;
            after_exit(&package);
        };
        let logs = dir.path().join("run-log");
        let error = run_session(&host, &package, common, &logs, report, None).unwrap_err();
        Some((format!("{error:#}"), starts, grant_count(dir.path())))
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_signal_from_outside_to_the_sandboxed_runtime_is_not_a_crash() {
        // Not HUP and INT: a test started in the background may inherit them as ignored.
        for (signal, expected_starts) in [("TERM", 1), ("KILL", 1 + MAX_RESTARTS)] {
            let Some((error, starts, grants)) = sandboxed(&format!("kill -{signal} $$"), |_| {})
            else {
                return;
            };
            assert_eq!(starts, expected_starts, "{signal}: {error}");
            assert_eq!(grants == 0, signal == "KILL", "{signal}: {error}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_module_changed_while_the_plugin_ran_is_not_started_again() {
        let change = |package: &Path| fs::write(package.join("plugin.wasm"), b"other").unwrap();
        let Some((error, starts, grants)) = sandboxed("exit 3", change) else {
            return;
        };
        assert!(error.contains("was not restarted"), "{error}");
        assert!(error.contains("module SHA-256 mismatch"), "{error}");
        assert_eq!(starts, 1);
        assert!(grants > 0);
    }

    #[test]
    fn restarts_older_than_the_window_do_not_count() {
        let start = Instant::now();
        let mut restarts = Restarts::default();
        for minute in 0..MAX_RESTARTS as u64 {
            assert!(restarts.allow(start + Duration::from_secs(60 * minute)));
        }
        assert!(!restarts.allow(start + RESTART_WINDOW - Duration::from_secs(1)));
        assert!(restarts.allow(start + RESTART_WINDOW));
        assert!(!restarts.allow(start + RESTART_WINDOW));
    }

    #[test]
    fn a_revoked_id_or_module_does_not_load() {
        let hash = format!("module_sha256 = '{}'", "a".repeat(64));
        for target in ["id = 'hello'", hash.as_str()] {
            let dir = tempfile::tempdir().unwrap();
            let Broker {
                mut common, log, ..
            } = broker(dir.path());
            log.close().unwrap();
            common.set_revocations(revoked_index_of(dir.path(), target));
            let log_dir = dir.path().join("run-log");
            // Neither the host nor the component exists, so only the ban can be the reason.
            let error = run_session(
                Path::new("missing-host"),
                &dir.path().join("missing-plugin"),
                common,
                &log_dir,
                |_| {},
                None,
            )
            .unwrap_err()
            .to_string();
            assert!(error.contains("does not load: withdrawn"), "{error}");
            let records = records(&log_dir);
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].kind, Kind::Refuse);
            assert_eq!(records[0].call, "runtime.load");
            assert!(records[0].result.ends_with("does not load: withdrawn"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_session_is_recorded_from_the_grants_to_the_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let mut broker = broker(dir.path());
        let used = |fuel| CallReply {
            result: Ok(()),
            activity: Activity {
                fuel,
                ..Activity::default()
            },
        };
        let mut frames = Vec::new();
        write_frame(&mut frames, &Response::Loaded(Ok(Activity::default()))).unwrap();
        for call in [Import::TimerSet { id: 1, ms: 1000 }, Import::TimerClear(1)] {
            write_frame(&mut frames, &Response::Import(call)).unwrap();
        }
        write_frame(&mut frames, &Response::Called(used(7))).unwrap();
        write_frame(&mut frames, &Response::Called(used(8))).unwrap();
        fs::write(dir.path().join("replies"), frames).unwrap();
        let (result, _) = supervised(&mut broker, dir.path(), "cat replies\ncat > /dev/null");
        result.unwrap();
        Grants::update(&dir.path().join(grants::FILE_NAME), |grants| {
            Ok(grants.revoke(&manifest(), Some("net")))
        })
        .unwrap();
        broker.effective().unwrap();
        broker.log.close().unwrap();
        let scope =
            "{ hosts = [\"example.test\"], megabytes_per_day = 2, requests_per_minute = 10 }";
        assert_eq!(
            all_records(dir.path())
                .iter()
                .map(|r| (r.kind, r.call.as_str(), r.args.as_str(), r.fuel))
                .collect::<Vec<_>>(),
            [
                (Kind::Grant, "timer", "", 0),
                (Kind::Grant, "net", scope, 0),
                (Kind::Load, "runtime.load", "", 0),
                (Kind::Call, "timer.set-interval", "id=1 ms=1000", 0),
                (Kind::Call, "timer.clear", "id=1", 0),
                (Kind::Export, "guest.init", "", 7),
                (Kind::Export, "guest.shutdown", "", 8),
                (Kind::Revoke, "net", "", 0),
            ]
        );
    }

    fn call(broker: &mut Broker, call: Import) -> Request {
        let mut input = Vec::new();
        write_frame(&mut input, &Response::Import(call)).unwrap();
        write_frame(
            &mut input,
            &Response::Called(CallReply {
                result: Ok(()),
                activity: Activity::default(),
            }),
        )
        .unwrap();
        let mut output = Vec::new();
        broker
            .exchange(
                &mut input.as_slice(),
                &mut output,
                Request::Call(Call::Init),
            )
            .unwrap();
        let mut output = output.as_slice();
        assert_eq!(
            read_frame(&mut output).unwrap(),
            Some(Request::Call(Call::Init))
        );
        let reply = read_frame(&mut output).unwrap().unwrap();
        assert!(output.is_empty());
        reply
    }

    const POST_SUMMARY: &str = "method=POST host=off-list.example request_bytes=2048";

    fn post(broker: &mut Broker) -> Request {
        call(
            broker,
            Import::NetFetch(NetRequest {
                method: "POST".into(),
                url: "https://off-list.example/do-not-log".into(),
                headers: vec![("Authorization".into(), "do-not-log".into())],
                body: vec![0; 2048],
            }),
        )
    }

    struct RecordingApprover {
        decision: ApprovalDecision,
        requests: Mutex<Vec<(String, String, String)>>,
    }

    impl RecordingApprover {
        fn new(decision: ApprovalDecision) -> Arc<Self> {
            Arc::new(Self {
                decision,
                requests: Mutex::default(),
            })
        }
    }

    impl Approver for RecordingApprover {
        fn approve(&self, id: &str, permission: &str, summary: &str) -> Result<ApprovalDecision> {
            self.requests.lock().unwrap().push((
                id.to_owned(),
                permission.to_owned(),
                summary.to_owned(),
            ));
            Ok(self.decision)
        }
    }

    #[test]
    fn verified_plugin_does_not_ask() {
        let dir = tempfile::tempdir().unwrap();
        let mut broker = broker(dir.path());
        let approver = RecordingApprover::new(ApprovalDecision::Deny);
        broker.approvals = Approvals::new(true, Some(approver.clone()));
        assert!(matches!(
            post(&mut broker),
            Request::ImportResult(Err(HostError::DeniedWithReason(_)))
        ));
        assert!(approver.requests.lock().unwrap().is_empty());
        broker.log.close().unwrap();
    }

    #[test]
    fn unverified_plugin_asks_for_every_dangerous_call_after_allow_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut broker = broker(dir.path());
        let approver = RecordingApprover::new(ApprovalDecision::AllowOnce);
        broker.approvals = Approvals::new(false, Some(approver.clone()));
        assert_eq!(
            call(&mut broker, Import::TimerClear(1)),
            Request::ImportResult(Ok(ImportValue::Unit))
        );
        for _ in 0..2 {
            assert!(matches!(
                post(&mut broker),
                Request::ImportResult(Err(HostError::DeniedWithReason(_)))
            ));
        }
        let requests = approver.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        for (id, permission, summary) in requests.iter() {
            assert_eq!(
                (id.as_str(), permission.as_str(), summary.as_str()),
                ("hello", "net", POST_SUMMARY)
            );
        }
        broker.log.close().unwrap();
    }

    #[test]
    fn session_approval_is_scoped_to_plugin_and_permission_and_stays_in_memory() {
        let dir = tempfile::tempdir().unwrap();
        let mut broker = broker(dir.path());
        let approver = RecordingApprover::new(ApprovalDecision::AllowForSession);
        broker.approvals = Approvals::new(false, Some(approver.clone()));
        let grants_path = dir.path().join(grants::FILE_NAME);
        let grants_before = fs::read(&grants_path).unwrap();

        for _ in 0..2 {
            assert!(matches!(
                post(&mut broker),
                Request::ImportResult(Err(HostError::DeniedWithReason(_)))
            ));
        }
        assert_eq!(approver.requests.lock().unwrap().len(), 1);
        // net is the only implemented dangerous import. Exercise the same approval state
        // with another permission and plugin to check both parts of the key.
        for (id, permission) in [("hello", "files"), ("other", "net")] {
            assert_eq!(
                broker.approvals.decide(id, permission, "another request"),
                Some(ApprovalDecision::AllowForSession)
            );
        }
        assert_eq!(approver.requests.lock().unwrap().len(), 3);

        broker.approvals = Approvals::new(false, Some(approver.clone()));
        assert!(matches!(
            post(&mut broker),
            Request::ImportResult(Err(HostError::DeniedWithReason(_)))
        ));
        assert_eq!(approver.requests.lock().unwrap().len(), 4);
        assert_eq!(fs::read(grants_path).unwrap(), grants_before);
        broker.log.close().unwrap();
        let records = records(dir.path());
        assert_eq!(records[0].decision, Some(Decision::AskedSession));
        assert_eq!(records[0].args, POST_SUMMARY);
    }

    #[test]
    fn net_fetch_logs_started_before_the_final_record_and_refusals_only_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut broker = broker(dir.path());
        broker.net = net::Client::with_resolver(|_, _| Vec::new());
        let get = NetRequest {
            method: "GET".into(),
            url: "https://example.test/".into(),
            headers: Vec::new(),
            body: Vec::new(),
        };
        // This one reaches the network, where the host has no address.
        call(&mut broker, Import::NetFetch(get));
        // These are refused before it, as off the list and as revoked.
        post(&mut broker);
        broker.common.set_revocations(revoked_index(dir.path()));
        assert!(denial_text(post(&mut broker)).contains("revoked"));
        broker.log.close().unwrap();
        let records = records(dir.path());
        assert_eq!(
            records
                .iter()
                .map(|record| (record.kind, record.decision, record.result.as_str()))
                .collect::<Vec<_>>(),
            [
                (Kind::Call, Some(Decision::Allowed), NET_STARTED),
                (
                    Kind::Refuse,
                    Some(Decision::Denied),
                    "host has no addresses"
                ),
                (
                    Kind::Refuse,
                    Some(Decision::Denied),
                    "host is not listed in the manifest"
                ),
                (
                    Kind::Refuse,
                    Some(Decision::Denied),
                    Block::Revoked.message()
                ),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_request_that_cannot_be_logged_never_leaves_and_ends_the_session() {
        let dir = tempfile::tempdir().unwrap();
        let mut broker = broker(dir.path());
        broker.net = net::Client::with_resolver(|_, _| panic!("the request left"));
        // From here on, no refusal is written that would fail as well.
        for _ in 0..=MAX_REFUSALS {
            post(&mut broker);
        }
        // The next head cannot replace a directory.
        let head = roomia_plugin_log::head_path(dir.path(), "hello");
        fs::remove_file(&head).ok();
        fs::create_dir_all(head.join("x")).unwrap();
        let mut input = Vec::new();
        let get = NetRequest {
            method: "GET".into(),
            url: "https://example.test/".into(),
            headers: Vec::new(),
            body: Vec::new(),
        };
        write_frame(&mut input, &Response::Import(Import::NetFetch(get))).unwrap();
        let mut output = Vec::new();
        let init = Request::Call(Call::Init);
        let error = broker
            .exchange(&mut input.as_slice(), &mut output, init)
            .unwrap_err();
        assert!(!error.is::<Crash>(), "{error:#}");
        let mut output = output.as_slice();
        assert!(matches!(
            read_frame(&mut output).unwrap(),
            Some(Request::Call(Call::Init))
        ));
        assert_eq!(read_frame::<Request>(&mut output).unwrap(), None);
    }

    #[test]
    fn earlier_calls_are_on_disk_while_a_person_is_asked() {
        struct Reads(PathBuf, Mutex<Vec<String>>);
        impl Approver for Reads {
            fn approve(&self, _: &str, _: &str, _: &str) -> Result<ApprovalDecision> {
                let calls = records(&self.0).into_iter().map(|record| record.call);
                self.1.lock().unwrap().extend(calls);
                Ok(ApprovalDecision::Deny)
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let mut broker = broker(dir.path());
        let approver = Arc::new(Reads(dir.path().into(), Mutex::default()));
        broker.approvals = Approvals::new(false, Some(approver.clone()));
        // The first use of a grant is written at once, with all before it.
        post(&mut broker);
        call(&mut broker, Import::TimerClear(1));
        approver.1.lock().unwrap().clear();
        post(&mut broker);
        assert_eq!(*approver.1.lock().unwrap(), ["net.fetch", "timer.clear"]);
        broker.log.close().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_export_never_reads_as_a_success() {
        for (error, kind, result) in [
            (HostError::Guest("ok".into()), Kind::Export, "error: ok"),
            (
                HostError::Limit(frames::Limit::Fuel),
                Kind::Limit,
                "error: Fuel limit exceeded",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut broker = broker(dir.path());
            answered(&mut broker, dir.path(), vec![Err(error)])
                .0
                .unwrap_err();
            broker.log.close().unwrap();
            let records = records(dir.path());
            assert_eq!(records[1].call, "guest.init");
            assert_eq!(
                (records[1].kind, records[1].result.as_str()),
                (kind, result)
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_host_of_another_version_is_named_and_costs_the_plugin_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut broker = broker(dir.path());
        // An activity without the last field that this version reads.
        fs::write(dir.path().join("replies"), [4, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        let (result, starts) = supervised(&mut broker, dir.path(), "cat replies\ncat > /dev/null");
        let error = format!("{:#}", result.unwrap_err());
        assert!(error.contains("from the same version"), "{error}");
        assert_eq!(starts, 1);
        assert_eq!(grant_count(dir.path()), 2);
        broker.log.close().unwrap();
        assert_eq!(records(dir.path())[0].kind, Kind::Refuse);

        // Once it answered in a way this version knows, a broken frame is a crash.
        let dir = tempfile::tempdir().unwrap();
        let mut broker = self::broker(dir.path());
        let mut frames = Vec::new();
        write_frame(&mut frames, &Response::Import(Import::TimerClear(1))).unwrap();
        frames.extend([1, 0, 0, 0, 0xff]);
        fs::write(dir.path().join("replies"), frames).unwrap();
        let (_, starts) = supervised(&mut broker, dir.path(), "cat replies\ncat > /dev/null");
        assert_eq!(starts, 1 + MAX_RESTARTS);
        assert_eq!(grant_count(dir.path()), 0);
        broker.log.close().unwrap();
    }

    fn revoked_index(dir: &Path) -> Revocations {
        revoked_index_of(dir, "id = 'hello'")
    }

    fn revoked_index_of(dir: &Path, target: &str) -> Revocations {
        use ed25519_dalek::{Signer, SigningKey};
        let key = SigningKey::from_bytes(&[7; 32]);
        let text = format!(
            "generated = 1\ntimestamp = '2026-12-12T10:04:00Z'\n\
             [[revocations]]\n{target}\nreason = 'withdrawn'\n"
        );
        crate::revocation::verify(
            &key.verifying_key(),
            text.as_bytes(),
            &key.sign(text.as_bytes()).to_bytes(),
            crate::market::State::Initialize(&dir.join("revoked-state")),
        )
        .unwrap()
    }

    fn denial_text(reply: Request) -> String {
        match reply {
            Request::ImportResult(Err(HostError::DeniedWithReason(text))) => text,
            other => panic!("expected a denial with a reason, got {other:?}"),
        }
    }

    fn recording_approver(broker: &mut Broker) -> Arc<RecordingApprover> {
        let approver = RecordingApprover::new(ApprovalDecision::Deny);
        broker.approvals = Approvals::new(false, Some(approver.clone()));
        approver
    }

    const TIMER_OK: Request = Request::ImportResult(Ok(ImportValue::Unit));

    #[test]
    fn healthy_plugin_reaches_the_approval_and_the_clock_is_persisted() {
        let dir = tempfile::tempdir().unwrap();
        let mut broker = broker(dir.path());
        let approver = recording_approver(&mut broker);
        assert_eq!(
            post(&mut broker),
            Request::ImportResult(Err(HostError::Denied(Capability::Net)))
        );
        assert_eq!(approver.requests.lock().unwrap().len(), 1);
        assert_eq!(call(&mut broker, Import::TimerClear(1)), TIMER_OK);
        let text = fs::read_to_string(dir.path().join(LATEST_SEEN_FILE)).unwrap();
        assert!(chrono::DateTime::parse_from_rfc3339(text.trim()).is_ok());
        broker.log.close().unwrap();
    }

    #[test]
    fn revoked_plugin_is_denied_every_capability() {
        let dir = tempfile::tempdir().unwrap();
        let mut broker = broker(dir.path());
        let approver = recording_approver(&mut broker);
        broker.common.set_revocations(revoked_index(dir.path()));
        assert!(denial_text(post(&mut broker)).contains("revoked"));
        assert!(approver.requests.lock().unwrap().is_empty());
        assert!(denial_text(call(&mut broker, Import::TimerClear(1))).contains("revoked"));
        // An expired lease keeps the common permissions, but not those of a revoked plugin.
        Grants::update(&dir.path().join(grants::FILE_NAME), |grants| {
            grants.renew(&manifest(), Utc::now() - chrono::TimeDelta::days(10))
        })
        .unwrap();
        assert!(denial_text(call(&mut broker, Import::TimerClear(1))).contains("revoked"));
        broker.log.close().unwrap();
        let records = records(dir.path());
        assert_eq!(records[0].decision, Some(Decision::Denied));
    }

    #[test]
    fn expired_lease_is_denied_a_dangerous_capability_only() {
        let dir = tempfile::tempdir().unwrap();
        let mut broker = broker(dir.path());
        let approver = recording_approver(&mut broker);
        Grants::update(&dir.path().join(grants::FILE_NAME), |grants| {
            grants.renew(&manifest(), Utc::now() - chrono::TimeDelta::days(10))
        })
        .unwrap();
        assert!(denial_text(post(&mut broker)).contains("lease expired"));
        assert!(approver.requests.lock().unwrap().is_empty());
        assert_eq!(call(&mut broker, Import::TimerClear(1)), TIMER_OK);
        broker.log.close().unwrap();
    }

    #[test]
    fn clock_regression_is_denied_a_dangerous_capability_only() {
        let dir = tempfile::tempdir().unwrap();
        let mut broker = broker(dir.path());
        let approver = recording_approver(&mut broker);
        // Another boot saw a later clock than this one.
        fs::write(
            dir.path().join(LATEST_SEEN_FILE),
            (Utc::now() + chrono::TimeDelta::days(1)).to_rfc3339(),
        )
        .unwrap();
        assert!(denial_text(post(&mut broker)).contains("clock moved back"));
        assert!(approver.requests.lock().unwrap().is_empty());
        assert_eq!(call(&mut broker, Import::TimerClear(1)), TIMER_OK);
        broker.log.close().unwrap();
    }

    #[test]
    fn approval_denial_matches_missing_grant_and_preserves_the_log_chain() {
        let dir = tempfile::tempdir().unwrap();
        let mut broker = broker(dir.path());
        broker.approvals = Approvals::new(false, Some(Arc::new(DenyAll)));
        let denied = post(&mut broker);
        Grants::update(&dir.path().join(grants::FILE_NAME), |grants| {
            assert_eq!(grants.revoke(&manifest(), Some("net")), 1);
            Ok(())
        })
        .unwrap();
        assert_eq!(denied, post(&mut broker));
        assert_eq!(
            denied,
            Request::ImportResult(Err(HostError::Denied(Capability::Net)))
        );

        broker.log.close().unwrap();
        let records = records(dir.path());
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].kind, Kind::Refuse);
        assert_eq!(records[0].call, "net.fetch");
        assert_eq!(records[0].decision, Some(Decision::AskedNo));
        assert_eq!(records[0].args, POST_SUMMARY);
        assert_eq!(records[1].decision, Some(Decision::Denied));
        assert_eq!(records[0].result, records[1].result);
        assert!(verify(dir.path(), "hello").unwrap().is_intact());
    }

    #[test]
    fn approval_cannot_restore_a_grant_revoked_while_waiting() {
        struct RevokeOnApproval(PathBuf);

        impl Approver for RevokeOnApproval {
            fn approve(&self, id: &str, permission: &str, _: &str) -> Result<ApprovalDecision> {
                Grants::update(&self.0, |grants| {
                    assert_eq!(id, "hello");
                    grants.revoke(&manifest(), Some(permission));
                    Ok(ApprovalDecision::AllowForSession)
                })
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let mut broker = broker(dir.path());
        broker.approvals = Approvals::new(
            false,
            Some(Arc::new(RevokeOnApproval(
                dir.path().join(grants::FILE_NAME),
            ))),
        );
        assert_eq!(
            post(&mut broker),
            Request::ImportResult(Err(HostError::Denied(Capability::Net)))
        );
        assert_eq!(
            broker.approvals.decide("hello", "net", POST_SUMMARY),
            Some(ApprovalDecision::AllowForSession)
        );
        broker.log.close().unwrap();
    }

    #[test]
    fn revoking_net_during_a_fetch_denies_it() {
        thread_local! {
            static GRANTS: RefCell<PathBuf> = RefCell::default();
        }
        let dir = tempfile::tempdir().unwrap();
        let mut broker = broker(dir.path());
        GRANTS.set(dir.path().join(grants::FILE_NAME));
        // The lookup runs inside the fetch, after every check that comes before it.
        broker.net = net::Client::with_resolver(|_, _| {
            GRANTS.with_borrow(|path| {
                Grants::update(path, |grants| {
                    assert_eq!(grants.revoke(&manifest(), Some("net")), 1);
                    Ok(())
                })
                .unwrap()
            });
            Vec::new()
        });
        assert_eq!(
            call(
                &mut broker,
                Import::NetFetch(NetRequest {
                    method: "GET".into(),
                    url: "https://example.test/".into(),
                    headers: Vec::new(),
                    body: Vec::new(),
                })
            ),
            Request::ImportResult(Err(HostError::Denied(Capability::Net)))
        );
        broker.log.close().unwrap();
        let records = records(dir.path());
        assert_eq!(records[0].result, NET_STARTED);
        assert_eq!(records[1].decision, Some(Decision::Denied));
    }

    /// Install a later version of `hello` from another origin, as an adoption does. The grants
    /// of the running plugin's origin stay, like ones made again afterwards.
    fn install_from_another_origin(paths: &Paths) {
        let dir = paths.plugins.join("hello/0.2.0");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(manifest::FILE_NAME),
            MANIFEST.replace("version = \"0.1.0\"", "version = \"0.2.0\""),
        )
        .unwrap();
        fs::write(
            dir.join(".roomia-pin.toml"),
            format!(
                "commit = '{}'\nmodule_sha256 = '{}'\norigin = 'folder-{}'\n",
                "b".repeat(40),
                "a".repeat(64),
                "c".repeat(64),
            ),
        )
        .unwrap();
    }

    #[test]
    fn a_replaced_origin_is_refused_every_capability() {
        let dir = tempfile::tempdir().unwrap();
        let mut broker = broker(dir.path());
        let approver = recording_approver(&mut broker);
        assert_eq!(call(&mut broker, Import::TimerClear(1)), TIMER_OK);
        assert!(!broker.effective().unwrap().is_empty());

        install_from_another_origin(&broker.common.paths);
        assert_eq!(
            post(&mut broker),
            Request::ImportResult(Err(HostError::Denied(Capability::Net)))
        );
        assert!(approver.requests.lock().unwrap().is_empty());
        assert_eq!(
            call(&mut broker, Import::TimerClear(1)),
            Request::ImportResult(Err(HostError::Denied(Capability::Timer)))
        );
        // No timer or settings events either.
        assert!(broker.effective().unwrap().is_empty());
        broker.log.close().unwrap();
    }

    #[test]
    fn replacing_the_origin_during_a_fetch_denies_it() {
        thread_local! {
            static PATHS: RefCell<Option<Paths>> = RefCell::default();
        }
        let dir = tempfile::tempdir().unwrap();
        let mut broker = broker(dir.path());
        PATHS.set(Some(broker.common.paths.clone()));
        // The lookup runs inside the fetch, after every check that comes before it.
        broker.net = net::Client::with_resolver(|_, _| {
            PATHS.with_borrow(|paths| install_from_another_origin(paths.as_ref().unwrap()));
            Vec::new()
        });
        assert_eq!(
            call(
                &mut broker,
                Import::NetFetch(NetRequest {
                    method: "GET".into(),
                    url: "https://example.test/".into(),
                    headers: Vec::new(),
                    body: Vec::new(),
                })
            ),
            Request::ImportResult(Err(HostError::Denied(Capability::Net)))
        );
        broker.log.close().unwrap();
    }

    #[test]
    fn a_storage_call_waits_for_a_revocation_in_progress() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = Paths::from_roots(&dir.path().join("data"), &dir.path().join("config"));
        let text = MANIFEST.replace(
            "common = [\"settings\", \"timer\"]",
            "common = [\"storage\"]",
        );
        let parse = || Manifest::parse(Path::new("manifest.toml"), &text).unwrap();
        let manifest = parse();
        Grants::update(&paths.grants(), |grants| {
            grants.grant(&manifest, "storage", By::Terminal, Utc::now())
        })?;
        let mut common = CommonCapabilities::open(&paths, parse(), None)?;
        let (started, revoking) = std::sync::mpsc::channel();
        let (path, manifest) = (paths.grants(), &manifest);
        thread::scope(|scope| {
            scope.spawn(move || {
                Grants::update(&path, |grants| {
                    started.send(()).unwrap();
                    thread::sleep(Duration::from_millis(200));
                    assert_eq!(grants.revoke(manifest, Some("storage")), 1);
                    Ok(())
                })
                .unwrap();
            });
            revoking.recv().unwrap();
            assert!(matches!(
                common.import(CommonCall::StorageSet("key".into(), b"value".to_vec())),
                Err(CommonError::Denied)
            ));
        });
        assert!(!paths.storage.exists());
        Ok(())
    }

    #[test]
    fn file_revocation_changes_the_next_frame_and_denials_are_logged() {
        let dir = tempfile::tempdir().unwrap();
        let mut broker = broker(dir.path());
        assert_eq!(
            call(&mut broker, Import::TimerClear(1)),
            Request::ImportResult(Ok(ImportValue::Unit))
        );
        let path = dir.path().join(grants::FILE_NAME);
        Grants::update(&path, |grants| {
            assert_eq!(grants.revoke(&manifest(), Some("timer")), 1);
            Ok(())
        })
        .unwrap();

        assert_eq!(
            call(&mut broker, Import::TimerClear(1)),
            Request::ImportResult(Err(HostError::Denied(Capability::Timer)))
        );
        assert_eq!(
            call(&mut broker, Import::SettingsGet("name".into())),
            Request::ImportResult(Err(HostError::Denied(Capability::Settings)))
        );
        assert!(matches!(
            call(
                &mut broker,
                Import::NetFetch(NetRequest {
                    method: "GET".into(),
                    url: "https://off-list.example/do-not-log".into(),
                    headers: vec![("Authorization".into(), "sensitive-header".into())],
                    body: b"sensitive-body".to_vec(),
                })
            ),
            Request::ImportResult(Err(HostError::DeniedWithReason(_)))
        ));
        Grants::update(&path, |grants| {
            assert_eq!(grants.revoke(&manifest(), Some("net")), 1);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            call(
                &mut broker,
                Import::NetFetchOversized {
                    method: "POST".into(),
                    url: "https://off-list.example/do-not-log".into(),
                    body_bytes: MAX_NET_REQUEST_BODY_BYTES as u64 + 1,
                }
            ),
            Request::ImportResult(Err(HostError::Denied(Capability::Net)))
        );
        let records = records(dir.path());
        assert_eq!(
            records
                .iter()
                .map(|record| (record.kind, record.call.as_str(), record.decision))
                .collect::<Vec<_>>(),
            [
                (Kind::Call, "timer.clear", Some(Decision::Allowed)),
                (Kind::Refuse, "timer.clear", Some(Decision::Denied)),
                (Kind::Refuse, "settings.get", Some(Decision::Denied)),
                (Kind::Refuse, "net.fetch", Some(Decision::Denied)),
                (Kind::Refuse, "net.fetch", Some(Decision::Denied)),
            ]
        );
        assert!(records[1..3].iter().all(|record| record.args.is_empty()));
        assert_eq!(records[3].args, "method=GET host=off-list.example");
        assert_eq!(records[3].bytes_in, 14);
        assert_eq!(records[3].bytes_out, 0);
        assert_eq!(records[4].args, "method=POST host=off-list.example");
        broker.log.close().unwrap();
    }

    #[test]
    fn common_import_frames_require_a_live_grant_and_a_declaration() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut broker = broker(dir.path());
        let path = dir.path().join(grants::FILE_NAME);
        let text = MANIFEST.replace(
            "common = [\"settings\", \"timer\"]",
            "common = [\"storage\", \"room-status\"]",
        );
        broker.common.manifest = Manifest::parse(Path::new("manifest.toml"), &text).unwrap();
        let _state = roomia_core::TestStateHome::set(dir.path().join("state"));
        broker.common.room = Some(Room::init(dir.path().join("room"))?);

        for import in [
            Import::StorageSet("key".into(), b"value".to_vec()),
            Import::Room,
        ] {
            let capability = import.capability();
            assert_eq!(
                call(&mut broker, import),
                Request::ImportResult(Err(HostError::Denied(capability)))
            );
        }
        assert!(!broker.common.storage.exists());
        Grants::update(&path, |grants| {
            for permission in ["storage", "room-status"] {
                grants.grant(
                    &broker.common.manifest,
                    permission,
                    By::Terminal,
                    Utc::now(),
                )?;
            }
            Ok(())
        })?;
        for (import, value) in [
            (
                Import::StorageSet("key".into(), b"value".to_vec()),
                ImportValue::Unit,
            ),
            (
                Import::StorageGet("key".into()),
                ImportValue::Bytes(Some(b"value".to_vec())),
            ),
            (
                Import::StorageList("k".into()),
                ImportValue::Keys(vec!["key".into()]),
            ),
            (Import::StorageDelete("key".into()), ImportValue::Unit),
            (Import::StorageGet("key".into()), ImportValue::Bytes(None)),
            (Import::Jobs(5), ImportValue::Jobs(vec![])),
        ] {
            assert_eq!(call(&mut broker, import), Request::ImportResult(Ok(value)));
        }
        assert!(matches!(
            call(&mut broker, Import::Room),
            Request::ImportResult(Ok(ImportValue::Room(_)))
        ));
        assert!(matches!(
            call(&mut broker, Import::Quotas),
            Request::ImportResult(Ok(ImportValue::Quotas(_)))
        ));

        // A grant remains on disk for the same ID and module hash.
        broker.common.manifest = manifest();
        assert_eq!(
            call(&mut broker, Import::StorageGet("key".into())),
            Request::ImportResult(Err(HostError::Denied(Capability::Storage)))
        );
        broker.log.close()?;
        let mut records = records(dir.path());
        let refused: Vec<_> = records
            .extract_if(.., |record| record.kind == Kind::Refuse)
            .map(|record| (record.call, record.args))
            .collect();
        assert_eq!(
            refused,
            ["storage.set", "room-status.room", "storage.get"]
                .map(|call| (call.to_string(), String::new()))
        );
        // The key and the value stay out of the log. Their sizes are in it.
        assert_eq!(
            records
                .iter()
                .map(|r| (r.call.as_str(), r.args.as_str(), r.bytes_in, r.bytes_out))
                .collect::<Vec<_>>(),
            [
                ("storage.set", "", 8, 0),
                ("storage.get", "", 3, 5),
                ("storage.list", "", 1, 3),
                ("storage.delete", "", 3, 0),
                ("storage.get", "", 3, 0),
                ("room-status.jobs", "limit=5", 0, 0),
                ("room-status.room", "", 0, 0),
                ("room-status.quotas", "", 0, 0),
            ]
        );
        assert_eq!(records[0].args_sha256, sha256_hex(b"key\0value"));
        Ok(())
    }

    #[test]
    fn broker_stops_after_an_oversized_header_without_reading_the_payload() {
        let dir = tempfile::tempdir().unwrap();
        let mut broker = broker(dir.path());
        // The runtime's frames have the smaller cap.
        let mut input = Cursor::new((MAX_RESPONSE_FRAME_BYTES as u32 + 1).to_le_bytes());
        let error = broker
            .exchange(&mut input, &mut Vec::new(), Request::Call(Call::Init))
            .unwrap_err();
        assert_eq!(error.to_string(), "frame exceeds 2 MiB");
        assert_eq!(input.position(), 4);
        broker.log.close().unwrap();
    }

    #[test]
    fn broker_keeps_the_timer_table_and_applies_its_limits() {
        let dir = tempfile::tempdir().unwrap();
        let mut broker = broker(dir.path());
        assert_eq!(
            call(&mut broker, Import::TimerSet { id: 1, ms: 999 }),
            Request::ImportResult(Err(HostError::Invalid(
                "minimum timer interval is 1000 ms".into()
            )))
        );
        for id in 1..=8 {
            assert_eq!(
                call(&mut broker, Import::TimerSet { id, ms: 1_000 }),
                Request::ImportResult(Ok(ImportValue::Unit))
            );
        }
        assert_eq!(
            call(&mut broker, Import::TimerSet { id: 8, ms: 1_000 }),
            Request::ImportResult(Err(HostError::Invalid("timer 8 is already set".into())))
        );
        assert_eq!(
            call(&mut broker, Import::TimerSet { id: 9, ms: 1_000 }),
            Request::ImportResult(Err(HostError::CapabilityLimit(
                "at most 8 active timers".into()
            )))
        );
        assert_eq!(
            call(&mut broker, Import::TimerClear(3)),
            Request::ImportResult(Ok(ImportValue::Unit))
        );
        assert_eq!(
            call(&mut broker, Import::TimerSet { id: 9, ms: 2_000 }),
            Request::ImportResult(Ok(ImportValue::Unit))
        );
        assert_eq!(
            broker.timers.keys().copied().collect::<Vec<_>>(),
            [1, 2, 4, 5, 6, 7, 8, 9]
        );
        assert_eq!(broker.timers[&9].interval, Duration::from_secs(2));
        broker.log.close().unwrap();
    }

    #[test]
    fn installed_component_must_match_manifest_identity_and_hash() {
        let dir = tempfile::tempdir().unwrap();
        let plugin = dir.path().join("hello/0.1.0");
        fs::create_dir_all(&plugin).unwrap();
        fs::write(plugin.join("plugin.wasm"), b"component").unwrap();
        fs::write(
            plugin.join(manifest::FILE_NAME),
            MANIFEST.replace(&"a".repeat(64), &sha256_hex(b"component")),
        )
        .unwrap();
        let (path, installed) = installed(dir.path(), "hello").unwrap();
        assert_eq!(
            verified_component(&path, &installed).unwrap(),
            roomia_core::platform::os::fs::canonicalize(plugin.join("plugin.wasm")).unwrap()
        );
        fs::write(plugin.join("plugin.wasm"), b"changed").unwrap();
        assert!(
            verified_component(&path, &installed)
                .unwrap_err()
                .to_string()
                .contains("SHA-256 mismatch")
        );
    }

    #[test]
    fn common_capabilities_check_live_grants_before_effects() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = Paths::from_roots(&dir.path().join("data"), &dir.path().join("config"));
        let text = MANIFEST.replace(
            "common = [\"settings\", \"timer\"]",
            "common = [\"settings\", \"storage\", \"room-status\"]",
        );
        let manifest = Manifest::parse(
            Path::new("manifest.toml"),
            &format!("{text}\n[settings]\nsize = 2\n"),
        )
        .unwrap();
        let _state = roomia_core::TestStateHome::set(dir.path().join("state"));
        let room = Room::init(dir.path().join("room"))?;
        let mut common = CommonCapabilities::open(&paths, manifest, Some(room))?;
        for call in [
            CommonCall::SettingsKeys,
            CommonCall::StorageSet("key".into(), b"value".to_vec()),
            CommonCall::Room,
        ] {
            assert!(matches!(common.import(call), Err(CommonError::Denied)));
        }
        assert!(!paths.storage.exists());
        Grants::update(&paths.grants(), |grants| {
            for permission in ["settings", "storage", "room-status"] {
                grants.grant(&common.manifest, permission, By::Terminal, Utc::now())?;
            }
            Ok(())
        })?;
        assert!(matches!(
            common.import(CommonCall::SettingsGet("size".into())),
            Ok(CommonValue::Setting(Some(Value::Int(2))))
        ));
        assert!(matches!(
            common.import(CommonCall::StorageSet("key".into(), b"value".to_vec())),
            Ok(CommonValue::Unit)
        ));
        assert!(matches!(
            common.import(CommonCall::StorageGet("key".into())),
            Ok(CommonValue::Bytes(Some(bytes))) if bytes == b"value"
        ));
        assert!(matches!(
            common.import(CommonCall::Room),
            Ok(CommonValue::Room(_))
        ));
        assert!(matches!(
            common.import(CommonCall::Jobs(5)),
            Ok(CommonValue::Jobs(_))
        ));
        assert!(matches!(
            common.import(CommonCall::Quotas),
            Ok(CommonValue::Quotas(_))
        ));
        Grants::update(&paths.grants(), |grants| {
            assert_eq!(grants.revoke(&common.manifest, Some("storage")), 1);
            assert_eq!(grants.revoke(&common.manifest, Some("room-status")), 1);
            Ok(())
        })?;
        assert!(matches!(
            common.import(CommonCall::StorageDelete("key".into())),
            Err(CommonError::Denied)
        ));
        assert!(matches!(
            common.import(CommonCall::Room),
            Err(CommonError::Denied)
        ));
        Ok(())
    }

    #[test]
    fn refusal_records_are_capped_per_session() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut broker = broker(dir.path());
        for _ in 0..MAX_REFUSALS + 10 {
            broker.refuse("net.fetch", Decision::Denied, "denied")?;
        }
        broker.log.close()?;
        let records = records(dir.path());
        assert_eq!(records.len(), MAX_REFUSALS + 1);
        assert!(
            records[..MAX_REFUSALS]
                .iter()
                .all(|record| record.kind == Kind::Refuse && record.result == "denied")
        );
        assert_eq!(records[MAX_REFUSALS].kind, Kind::Refuse);
        assert_eq!(records[MAX_REFUSALS].result, "further refusals dropped");
        Ok(())
    }

    #[test]
    fn net_refusals_share_the_refusal_cap_per_session() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut broker = broker(dir.path());
        // One refusal through the broker path, then the rest through the net path.
        broker.refuse("net.fetch", Decision::Denied, "denied")?;
        broker.common.set_revocations(revoked_index(dir.path()));
        for _ in 0..MAX_REFUSALS + 10 {
            assert!(denial_text(post(&mut broker)).contains("revoked"));
        }
        broker.log.close()?;
        let records = records(dir.path());
        assert_eq!(records.len(), MAX_REFUSALS + 1);
        assert_eq!(records[0].result, "denied");
        assert!(
            records[..MAX_REFUSALS]
                .iter()
                .all(|record| record.kind == Kind::Refuse)
        );
        assert_eq!(records[1].args, "method=POST host=off-list.example");
        assert_eq!(records[MAX_REFUSALS].kind, Kind::Refuse);
        assert_eq!(records[MAX_REFUSALS].result, "further refusals dropped");
        Ok(())
    }
}
