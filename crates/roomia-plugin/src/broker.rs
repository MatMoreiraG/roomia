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
    manifest::{self, Manifest},
};
use frames::{
    Activity, Call, Capability, Event, HostError, Import, ImportValue, Limits, Load, Request,
    Response, Value, read_frame, write_frame,
};

const CAPABILITIES: [Capability; 3] = [Capability::Settings, Capability::Timer, Capability::Net];
const REVOKE_POLL_INTERVAL: Duration = Duration::from_millis(100);

pub fn default_log_dir() -> Option<PathBuf> {
    roomia_plugin_log::default_dir()
}

/// Select the newest installed version. The directory and manifest must name the same version.
pub fn installed(plugins: &Path, id: &str) -> Result<(PathBuf, Manifest)> {
    manifest::valid_id(id).map_err(|err| anyhow::anyhow!("invalid plugin ID {id:?}: {err}"))?;
    let root = plugins.join(id);
    let mut versions = Vec::new();
    for entry in fs::read_dir(&root).with_context(|| format!("reading {}", root.display()))? {
        let entry = entry?;
        if entry.file_type()?.is_dir()
            && let Some(version) = entry
                .file_name()
                .to_str()
                .and_then(|s| s.parse::<semver::Version>().ok())
        {
            versions.push((version, entry.path()));
        }
    }
    let (version, dir) = versions
        .into_iter()
        .max()
        .with_context(|| format!("no installed version of {id}"))?;
    let manifest = Manifest::read(&dir.join(manifest::FILE_NAME)).map_err(|problems| {
        anyhow::anyhow!(
            problems
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        )
    })?;
    ensure!(
        manifest.id == id && manifest.version == version.to_string(),
        "manifest ID/version does not match {}",
        dir.display()
    );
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

struct Broker {
    grants: Snapshot,
    manifest: Manifest,
    settings: BTreeMap<String, Value>,
    log: Writer,
}

impl Broker {
    fn effective(&mut self) -> Result<BTreeSet<Capability>> {
        self.grants.refresh()?;
        let now = Utc::now();
        Ok(CAPABILITIES
            .into_iter()
            .filter(|capability| {
                self.grants
                    .grants
                    .is_granted(&self.manifest, capability.permission(), now)
            })
            .collect())
    }

    fn import(&mut self, call: Import, output: &mut impl Write) -> Result<()> {
        let capability = call.capability();
        let grants = self.grants.refresh();
        let result = if grants.is_err()
            || !self
                .grants
                .grants
                .is_granted(&self.manifest, capability.permission(), Utc::now())
        {
            self.refuse(&call, Decision::Denied, "denied")?;
            Err(HostError::Denied(capability))
        } else {
            match call {
                Import::SettingsGet(key) => {
                    Ok(ImportValue::Setting(self.settings.get(&key).cloned()))
                }
                Import::SettingsKeys => {
                    Ok(ImportValue::Keys(self.settings.keys().cloned().collect()))
                }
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
            .filter(|capability| grants::declared(&self.manifest, capability.permission()))
            .collect();
        let load = Load {
            component_path,
            plugin_id: self.manifest.id.clone(),
            api: self.manifest.api.clone(),
            limits: Limits {
                memory_mib: self.manifest.limits.memory_mib,
                call_ms: self.manifest.limits.call_ms,
                fuel_per_call: self.manifest.limits.call_ms * 100_000,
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
                eprintln!("[{}] {:?}", self.manifest.id, log.message);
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
        grants,
        manifest,
        settings,
        log,
    };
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
            grants: Snapshot::read(path).unwrap(),
            manifest,
            settings: BTreeMap::from([("name".into(), Value::Str("private-value".into()))]),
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
}
