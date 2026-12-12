//! The trusted side of a plugin session. The runtime gets a grant decision for each import.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use chrono::Utc;
pub use roomia_plugin_host::frames;
use roomia_plugin_log::{Decision, Entry, Kind, Options, Plugin, Writer, sha256_hex};

use crate::{
    grants::{self, Grants},
    install::{self, Paths},
    manifest::{self, Manifest},
    room_status, secrets,
    settings::{self, Settings},
    storage::{self, Storage},
};
use frames::{
    Activity, Call, Capability, Event, HostError, Import, ImportValue, Limits, Load, Request,
    Response, Value, read_frame, write_frame,
};
use roomia_core::room::Room;

const CAPABILITIES: [Capability; 3] = [Capability::Settings, Capability::Timer, Capability::Net];
const REVOKE_POLL_INTERVAL: Duration = Duration::from_millis(100);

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
    let manifest = install::read_manifest(&dir)?;
    ensure!(
        manifest.id == id && manifest.version == version.to_string(),
        "manifest ID/version does not match {}",
        dir.display()
    );
    install::read_pin(&dir, &manifest)?;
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
    let dir = fs::canonicalize(dir)?;
    let path = fs::canonicalize(dir.join(name)).with_context(|| format!("locating {name}"))?;
    ensure!(
        path.starts_with(&dir),
        "component is outside {}",
        dir.display()
    );
    ensure!(path.is_file(), "{} is not a regular file", path.display());
    let bytes = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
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

/// Common imports supported by the broker. The host wire protocol currently carries settings.
pub enum CommonCall {
    SettingsGet(String),
    SettingsKeys,
    StorageGet(String),
    StorageSet(String, Vec<u8>),
    StorageDelete(String),
    StorageList(String),
    SecretGet(String),
    Room,
    Jobs(u16),
    Quotas,
}

impl CommonCall {
    fn permission(&self) -> &'static str {
        match self {
            Self::SettingsGet(_) | Self::SettingsKeys => "settings",
            Self::StorageGet(_)
            | Self::StorageSet(..)
            | Self::StorageDelete(_)
            | Self::StorageList(_) => "storage",
            Self::SecretGet(_) => "secrets",
            Self::Room | Self::Jobs(_) | Self::Quotas => "room-status",
        }
    }
}

pub enum CommonValue {
    Unit,
    Setting(Option<Value>),
    Keys(Vec<String>),
    Bytes(Option<Vec<u8>>),
    Secret(secrets::Secret),
    Room(room_status::Room),
    Jobs(Vec<room_status::Job>),
    Quotas(Vec<room_status::Quota>),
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

pub struct CommonCapabilities {
    grants: Snapshot,
    manifest: Manifest,
    settings: Settings,
    storage: PathBuf,
    room: Option<Room>,
}

impl CommonCapabilities {
    pub fn open(paths: &Paths, manifest: Manifest, room: Option<Room>) -> Result<Self> {
        let grants = Snapshot::read(paths.grants())?;
        let mut settings = Settings::new(
            settings::file_path(&paths.config, &manifest),
            settings::defaults(&manifest)?,
        );
        if let Err(error) = settings.refresh() {
            eprintln!("{error:#}");
        }
        Ok(Self {
            grants,
            manifest,
            settings,
            storage: paths.storage.clone(),
            room,
        })
    }

    pub fn refresh_settings(&mut self) -> Result<bool> {
        self.settings.refresh()
    }

    fn has_grant(&self, permission: &str) -> bool {
        self.grants
            .grants
            .is_granted(&self.manifest, permission, Utc::now())
    }

    pub fn import(&mut self, call: CommonCall) -> std::result::Result<CommonValue, CommonError> {
        if self.grants.refresh().is_err() || !self.has_grant(call.permission()) {
            return Err(CommonError::Denied);
        }
        let store = || Storage::new(&self.storage, &self.manifest.id);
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
            CommonCall::StorageList(prefix) => CommonValue::Keys(store()?.list(&prefix)?),
            CommonCall::SecretGet(name) => {
                let entry = secrets::Entry::new(&self.manifest, &name)
                    .map_err(|_| CommonError::Invalid("secret name is not declared"))?;
                CommonValue::Secret(entry.get().map_err(|_| {
                    CommonError::Failed("secret is missing or the keyring is unavailable")
                })?)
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

struct Broker {
    common: CommonCapabilities,
    settings_error: Option<String>,
    log: Writer,
}

impl Broker {
    fn effective(&mut self) -> Result<BTreeSet<Capability>> {
        self.common.grants.refresh()?;
        Ok(CAPABILITIES
            .into_iter()
            .filter(|capability| self.common.has_grant(capability.permission()))
            .collect())
    }

    fn import(&mut self, call: Import, output: &mut impl Write) -> Result<()> {
        let capability = call.capability();
        let grants = self.common.grants.refresh();
        let result = if grants.is_err() || !self.common.has_grant(capability.permission()) {
            self.refuse(&call, Decision::Denied, "denied")?;
            Err(HostError::Denied(capability))
        } else {
            match call {
                Import::SettingsGet(key) => Ok(ImportValue::Setting(self.common.setting(&key))),
                Import::SettingsKeys => Ok(ImportValue::Keys(self.common.setting_keys())),
                Import::TimerSetInterval | Import::TimerClear => Ok(ImportValue::Unit),
                Import::NetFetch => {
                    self.refuse(&call, Decision::Unavailable, "unavailable")?;
                    Err(HostError::Unavailable(capability))
                }
            }
        };
        write_frame(output, &Request::ImportResult(result))?;
        grants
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

    fn refuse(&mut self, call: &Import, decision: Decision, result: &str) -> Result<()> {
        self.log.append(
            Entry::new(Kind::Refuse, call.name())
                .decision(decision)
                .result(result),
        )?;
        self.log.flush()?;
        Ok(())
    }

    fn exchange(
        &mut self,
        input: &mut impl Read,
        output: &mut impl Write,
        request: Request,
    ) -> Result<Activity> {
        let loading = matches!(request, Request::BrokeredLoad(_));
        write_frame(output, &request)?;
        loop {
            match read_frame(input)? {
                Some(Response::Import(call)) => self.import(call, output)?,
                Some(Response::Loaded(reply)) if loading => {
                    return Ok(reply.map_err(|failure| failure.error)?);
                }
                Some(Response::Called(reply)) if !loading => {
                    reply.result?;
                    return Ok(reply.activity);
                }
                Some(_) => bail!("unexpected plugin host response"),
                None => bail!("plugin host closed its output before replying"),
            }
        }
    }

    fn session(
        &mut self,
        input: &mut impl Read,
        output: &mut impl Write,
        component_path: PathBuf,
    ) -> Result<()> {
        let mut effective = self.effective()?;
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
        self.exchange(input, output, Request::BrokeredLoad(load))?;
        let mut activity = self.exchange(input, output, Request::Call(Call::Init))?;
        let mut timers = BTreeMap::new();
        loop {
            for log in activity.logs.drain(..) {
                eprintln!("[{}] {:?}", self.common.manifest.id, log.message);
            }
            let current = self.effective()?;
            if let Some(revoked) = effective.difference(&current).next().copied() {
                effective.remove(&revoked);
                activity = self.exchange(
                    input,
                    output,
                    Request::Call(Call::OnEvent(Event::Revoked(revoked.permission().into()))),
                )?;
                continue;
            }
            effective = current;
            if effective.contains(&Capability::Settings) && self.refresh_settings() {
                activity = self.exchange(
                    input,
                    output,
                    Request::Call(Call::OnEvent(Event::SettingsChanged)),
                )?;
                continue;
            }
            if !effective.contains(&Capability::Timer) {
                break;
            }
            ensure!(
                activity.timers.len() <= 8 && activity.timers.values().all(|&ms| ms >= 1_000),
                "plugin host reported invalid timers"
            );
            timers.retain(|id, _| activity.timers.contains_key(id));
            for (&id, &ms) in &activity.timers {
                timers
                    .entry(id)
                    .or_insert_with(|| Instant::now() + Duration::from_millis(ms.into()));
            }
            let Some((&id, &due)) = timers.iter().min_by_key(|(_, due)| *due) else {
                break;
            };
            let remaining = due.saturating_duration_since(Instant::now());
            if !remaining.is_zero() {
                thread::sleep(remaining.min(REVOKE_POLL_INTERVAL));
                continue;
            }
            timers.remove(&id);
            activity = self.exchange(
                input,
                output,
                Request::Call(Call::OnEvent(Event::Timer(id))),
            )?;
        }
        self.exchange(input, output, Request::Call(Call::Shutdown))?;
        Ok(())
    }
}

pub fn run(
    host: &Path,
    dir: &Path,
    manifest: Manifest,
    grants_path: PathBuf,
    log_dir: &Path,
    settings: BTreeMap<String, Value>,
) -> Result<()> {
    roomia_plugin_log::check_id(&manifest.id)?;
    let path = verified_component(dir, &manifest)?;
    let config = grants_path.parent().unwrap_or(Path::new("."));
    let mut defaults = settings::defaults(&manifest)?;
    defaults.extend(settings);
    let settings = Settings::new(settings::file_path(config, &manifest), defaults);
    let grants = Snapshot::read(grants_path)?;
    fs::create_dir_all(log_dir)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(log_dir.join(format!("{}.lock", manifest.id)))?;
    lock.try_lock()
        .with_context(|| format!("locking the activity log for {}", manifest.id))?;
    let log = Writer::open(
        log_dir,
        Plugin {
            id: manifest.id.clone(),
            version: manifest.version.clone(),
            module: manifest
                .module_sha256
                .clone()
                .context("plugin has no module SHA-256")?,
        },
        Utc::now(),
        Options::default(),
    )?;
    let mut broker = Broker {
        common: CommonCapabilities {
            grants,
            manifest,
            settings,
            storage: Paths::user()?.storage,
            room: None,
        },
        settings_error: None,
        log,
    };
    broker.refresh_settings();
    let child = Command::new(host)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .with_context(|| format!("starting {}", host.display()));
    let mut child = match child {
        Ok(child) => child,
        Err(error) => {
            broker.log.close()?;
            return Err(error);
        }
    };
    let mut output = child.stdin.take().expect("child stdin is piped");
    let mut input = child.stdout.take().expect("child stdout is piped");
    let session = broker.session(&mut input, &mut output, path);
    drop(output);
    drop(input);
    if session.is_err() {
        let _ = child.kill();
    }
    let status = child.wait();
    let closed = broker.log.close();
    session?;
    ensure!(status?.success(), "plugin host exited unsuccessfully");
    closed?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grants::{
        By,
        tests::{MANIFEST, manifest},
    };
    use frames::{CallReply, MAX_FRAME_BYTES};
    use roomia_plugin_log::{Filter, show};
    use std::io::Cursor;

    fn broker(dir: &Path) -> Broker {
        let manifest = manifest();
        let path = dir.join(grants::FILE_NAME);
        Grants::update(&path, |grants| {
            grants.grant(&manifest, "timer", By::Terminal, Utc::now())?;
            grants.grant(&manifest, "net", By::Terminal, Utc::now())
        })
        .unwrap();
        let log = Writer::open(
            dir,
            Plugin {
                id: manifest.id.clone(),
                version: manifest.version.clone(),
                module: manifest.module_sha256.clone().unwrap(),
            },
            Utc::now(),
            Options::default(),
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
                room: None,
            },
            settings_error: None,
            log,
        }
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

    #[test]
    fn file_revocation_changes_the_next_frame_and_denials_are_logged() {
        let dir = tempfile::tempdir().unwrap();
        let mut broker = broker(dir.path());
        assert_eq!(
            call(&mut broker, Import::TimerClear),
            Request::ImportResult(Ok(ImportValue::Unit))
        );
        let path = dir.path().join(grants::FILE_NAME);
        Grants::update(&path, |grants| {
            assert_eq!(grants.revoke("hello", Some("timer")), 1);
            Ok(())
        })
        .unwrap();

        assert_eq!(
            call(&mut broker, Import::TimerClear),
            Request::ImportResult(Err(HostError::Denied(Capability::Timer)))
        );
        assert_eq!(
            call(&mut broker, Import::SettingsGet("name".into())),
            Request::ImportResult(Err(HostError::Denied(Capability::Settings)))
        );
        assert_eq!(
            call(&mut broker, Import::NetFetch),
            Request::ImportResult(Err(HostError::Unavailable(Capability::Net)))
        );
        let records = show(dir.path(), "hello", &Filter::default())
            .unwrap()
            .records;
        assert_eq!(
            records
                .iter()
                .map(|record| (record.kind, record.call.as_str(), record.decision))
                .collect::<Vec<_>>(),
            [
                (Kind::Refuse, "timer.clear", Some(Decision::Denied)),
                (Kind::Refuse, "settings.get", Some(Decision::Denied)),
                (Kind::Refuse, "net.fetch", Some(Decision::Unavailable)),
            ]
        );
        assert!(records.iter().all(|record| record.args.is_empty()));
        broker.log.close().unwrap();
    }

    #[test]
    fn broker_stops_after_an_oversized_header_without_reading_the_payload() {
        let dir = tempfile::tempdir().unwrap();
        let mut broker = broker(dir.path());
        let mut input = Cursor::new((MAX_FRAME_BYTES as u32 + 1).to_le_bytes());
        let error = broker
            .exchange(&mut input, &mut Vec::new(), Request::Call(Call::Init))
            .unwrap_err();
        assert_eq!(error.to_string(), "frame exceeds 4 MiB");
        assert_eq!(input.position(), 4);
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
            plugin.join("plugin.wasm").canonicalize().unwrap()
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
            "common = [\"settings\", \"storage\", \"room-status\", \"secrets\"]",
        );
        let manifest = Manifest::parse(
            Path::new("manifest.toml"),
            &format!("{text}\n[secrets.names]\ntoken = 'Token'\n[settings]\nsize = 2\n"),
        )
        .unwrap();
        let room = Room::init(dir.path().join("room"))?;
        let mut common = CommonCapabilities::open(&paths, manifest, Some(room))?;
        for call in [
            CommonCall::SettingsKeys,
            CommonCall::StorageSet("key".into(), b"value".to_vec()),
            CommonCall::SecretGet("token".into()),
            CommonCall::Room,
        ] {
            assert!(matches!(common.import(call), Err(CommonError::Denied)));
        }
        assert!(!paths.storage.exists());
        Grants::update(&paths.grants(), |grants| {
            for permission in ["settings", "storage", "secrets", "room-status"] {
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
            common.import(CommonCall::SecretGet("other".into())),
            Err(CommonError::Invalid(_))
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
            assert_eq!(grants.revoke("hello", Some("storage")), 1);
            assert_eq!(grants.revoke("hello", Some("room-status")), 1);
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
}
