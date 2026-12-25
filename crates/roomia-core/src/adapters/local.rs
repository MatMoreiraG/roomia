//! The `local` agent: OpenCode on a model served from this machine.
//!
//! With the helper command (`local_ctl`, `llm-local` by default) configured and found, the helper
//! decides availability and starts and stops the server, as before. Without it, roomia checks the
//! documented setup ([`LocalSetup`], docs/local-models.md): a server answers (the `url` of
//! `[local]` in routing.toml, else LM Studio or llama-server on their usual ports), OpenCode lists
//! a `local/` model, and the `power` rule passes. Roomia never starts or stops a server and never
//! writes OpenCode's config.

use std::{
    env,
    io::{Read, Write},
    net::{SocketAddr, TcpStream, ToSocketAddrs},
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};

use super::opencode;
use crate::{
    adapter::{Adapter, Config, Output, ProcessLimits, Turn, spawn},
    jobs::Jobs,
    power::{self, Power},
    quota::Quota,
    room::Room,
    route::{self, LocalPower},
};

pub(crate) const DEFAULT_MODEL: &str = "local/local";

const UNAVAILABLE: &str = "local model unavailable: on battery / lid closed / hot";

const NO_SERVER: &str =
    "no local server found (tried LM Studio on :1234, llama.cpp on :8080 and :8085)";

const ON_BATTERY: &str = "on battery";

const NO_PROVIDER: &str = "OpenCode has no `local` provider; see docs/local-models.md";

const NO_OPENCODE: &str = "OpenCode or its sandbox is not installed, or `opencode models` failed; see docs/local-models.md";

/// What answered a probe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServerKind {
    /// LM Studio: `GET /v1/models` answered 200.
    LmStudio,
    /// llama.cpp `llama-server`: `GET /health` answered 200.
    LlamaCpp,
    /// The `url` set in routing.toml: `GET /v1/models` answered 200.
    Configured,
}

impl ServerKind {
    fn label(self) -> &'static str {
        match self {
            Self::LmStudio => "LM Studio",
            Self::LlamaCpp => "llama.cpp",
            Self::Configured => "the configured server",
        }
    }
}

/// One fact of [`LocalSetup`]: whether it holds, and a short English line saying what was found.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct SetupCheck {
    pub ok: bool,
    pub line: String,
}

impl SetupCheck {
    fn pass(line: impl Into<String>) -> Self {
        Self {
            ok: true,
            line: line.into(),
        }
    }

    fn fail(line: impl Into<String>) -> Self {
        Self {
            ok: false,
            line: line.into(),
        }
    }
}

/// The documented local setup (docs/local-models.md) as three separate facts. Roomia only looks;
/// it configures nothing.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct LocalSetup {
    /// A server answers its probe: which kind and URL, or what was tried.
    pub server: SetupCheck,
    /// `opencode models` lists an id starting with `local/`.
    pub opencode: SetupCheck,
    /// The `power` rule of `[local]` passes now.
    pub power: SetupCheck,
}

impl LocalSetup {
    /// The three facts from what was read: the server search, the ids `opencode models` gave
    /// (`None` when it gave none), and the power rule with the machine's power now.
    pub fn from_parts(
        server: Result<Server, String>,
        models: Option<&[String]>,
        rule: LocalPower,
        power: Power,
    ) -> Self {
        let server = match server {
            Ok(server) => SetupCheck::pass(format!("{} at {}", server.kind.label(), server.url)),
            Err(reason) => SetupCheck::fail(reason),
        };
        let opencode = match models {
            None => SetupCheck::fail(NO_OPENCODE),
            Some(models) => {
                let local: Vec<&str> = models
                    .iter()
                    .map(String::as_str)
                    .filter(|id| id.starts_with("local/"))
                    .collect();
                if local.is_empty() {
                    SetupCheck::fail(NO_PROVIDER)
                } else {
                    SetupCheck::pass(format!("OpenCode lists {}", local.join(", ")))
                }
            }
        };
        let power = match (rule, power) {
            (LocalPower::BatteryPauses, Power::Battery) => SetupCheck::fail(ON_BATTERY),
            (LocalPower::Always, _) => SetupCheck::pass("power rule `always`"),
            (_, Power::Mains) => SetupCheck::pass("on mains power"),
            (_, Power::Unknown) => SetupCheck::pass("power source unknown; not paused"),
        };
        Self {
            server,
            opencode,
            power,
        }
    }

    /// True only when all three facts hold.
    pub fn ready(&self) -> bool {
        self.checks().iter().all(|check| check.ok)
    }

    /// The facts in the order they are reported: server, OpenCode, power.
    pub fn checks(&self) -> [&SetupCheck; 3] {
        [&self.server, &self.opencode, &self.power]
    }

    /// The first failing line; `None` when the setup is ready.
    pub fn reason(&self) -> Option<&str> {
        self.checks()
            .into_iter()
            .find(|check| !check.ok)
            .map(|check| check.line.as_str())
    }
}

/// The documented setup checked for `room`, with OpenCode's model list read from the default
/// home. This is what the local agent's status uses when no helper command is found.
pub fn setup(room: &Room) -> LocalSetup {
    Local::default().setup(room)
}

/// An OpenAI-compatible server on this machine (or wherever `url` points).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Server {
    /// `http://host:port` and any path the user gave, without a trailing `/` or `/v1`.
    pub url: String,
    pub kind: ServerKind,
    /// `host:port`, also sent as the Host header.
    authority: String,
    /// The path in front of `/v1`: empty, or starting with `/`.
    prefix: String,
}

impl Server {
    /// A server on `127.0.0.1:port`.
    fn loopback(kind: ServerKind, port: u16) -> Self {
        let authority = format!("127.0.0.1:{port}");
        Self {
            url: format!("http://{authority}"),
            kind,
            authority,
            prefix: String::new(),
        }
    }

    /// Checks a `url` setting: `http://host[:port][/path]`; a trailing `/v1` is dropped.
    pub fn parse(url: &str) -> Result<Self> {
        let url = url.trim();
        let rest = url
            .strip_prefix("http://")
            .with_context(|| format!("url {url:?} must start with http://"))?;
        let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        let plain = |text: &str| {
            !text.contains(['?', '#', '@'])
                && !text.chars().any(|ch| ch.is_whitespace() || ch.is_control())
        };
        ensure!(
            !authority.is_empty() && plain(authority),
            "url {url:?} must name a host"
        );
        ensure!(plain(path), "url {url:?} must not have a query or spaces");
        let port = authority
            .rsplit_once(':')
            .filter(|(host, _)| !host.is_empty() && !authority.ends_with(']'))
            .map(|(_, port)| port);
        if let Some(port) = port
            && port.parse::<u16>().is_err()
        {
            bail!("url {url:?} has an invalid port");
        }
        let authority = if port.is_some() {
            authority.to_owned()
        } else {
            format!("{authority}:80")
        };
        let path = path.trim_end_matches('/');
        let prefix = path.strip_suffix("/v1").unwrap_or(path).to_owned();
        Ok(Self {
            url: format!("http://{authority}{prefix}"),
            kind: ServerKind::Configured,
            authority,
            prefix,
        })
    }

    fn probe_path(&self) -> String {
        match self.kind {
            ServerKind::LlamaCpp => "/health".into(),
            ServerKind::LmStudio | ServerKind::Configured => format!("{}/v1/models", self.prefix),
        }
    }

    fn connect(&self) -> std::io::Result<TcpStream> {
        let timeout = Duration::from_secs(1);
        let addr: SocketAddr =
            self.authority.to_socket_addrs()?.next().ok_or_else(|| {
                std::io::Error::other(format!("{} has no address", self.authority))
            })?;
        let stream = TcpStream::connect_timeout(&addr, timeout)?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        Ok(stream)
    }

    /// `GET path` answered 200.
    fn get_ok(&self, path: &str) -> std::io::Result<bool> {
        let mut stream = self.connect()?;
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            self.authority
        );
        stream.write_all(request.as_bytes())?;
        let mut status = [0; 13];
        stream.read_exact(&mut status)?;
        Ok(&status[..7] == b"HTTP/1." && &status[8..13] == b" 200 ")
    }

    /// The server's probe answered 200 within a second.
    pub fn answers(&self) -> bool {
        self.get_ok(&self.probe_path()).unwrap_or(false)
    }

    /// `GET /slots` on a llama.cpp server: true when any slot reports `is_processing`.
    fn slots_processing(&self) -> Result<bool> {
        ensure!(self.kind != ServerKind::LmStudio, "LM Studio has no /slots");
        let mut stream = self.connect()?;
        // HTTP/1.0 keeps the body unchunked.
        let request = format!(
            "GET {}/slots HTTP/1.0\r\nHost: {}\r\nConnection: close\r\n\r\n",
            self.prefix, self.authority
        );
        stream.write_all(request.as_bytes())?;
        read_slots_response(stream)
    }
}

/// The servers roomia looks for without a `url`, in order.
pub fn default_candidates() -> Vec<Server> {
    vec![
        Server::loopback(ServerKind::LmStudio, 1234),
        Server::loopback(ServerKind::LlamaCpp, 8080),
        Server::loopback(ServerKind::LlamaCpp, 8085),
    ]
}

/// The first candidate whose probe answers 200; each probe waits at most 1 s.
pub fn detect(candidates: &[Server]) -> Option<Server> {
    candidates.iter().find(|server| server.answers()).cloned()
}

/// The server at `url`, else the first of [`default_candidates`] that answers; otherwise the
/// reason, as a short sentence.
pub fn find_server(url: Option<&str>) -> Result<Server, String> {
    match url {
        Some(url) => {
            let server = Server::parse(url).map_err(|error| format!("{error:#}"))?;
            if server.answers() {
                Ok(server)
            } else {
                Err(format!("no local server answers at {}", server.url))
            }
        }
        None => detect(&default_candidates()).ok_or_else(|| NO_SERVER.into()),
    }
}

fn local_settings(room: &Room) -> Result<route::Settings, String> {
    route::Settings::load(room.path()).map_err(|error| format!("{error:#}"))
}

/// The power rule alone: what an active call rechecks every second without the helper. A busy
/// server may answer its probe late, and the call fails anyway if the server goes away.
fn own_power_ok(room: &Room) -> bool {
    let rule =
        local_settings(room).map_or(LocalPower::default(), |settings| settings.local_power());
    !(rule == LocalPower::BatteryPauses && power::current() == Power::Battery)
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

#[derive(Default)]
pub struct Local(pub Config);

#[derive(Debug)]
pub struct LocalPowerUnavailable;

#[derive(Clone, Debug, Default)]
pub struct LocalStatus {
    pub ready: bool,
    pub server_online: bool,
    /// Without the helper: the first failing line of `setup`, or `ready`. With it: the helper's
    /// own words.
    pub reason: String,
    pub busy: Busy,
    /// Roomia's own check; `None` when the helper command decides.
    pub setup: Option<LocalSetup>,
}

impl std::fmt::Display for LocalPowerUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(UNAVAILABLE)
    }
}

impl std::error::Error for LocalPowerUnavailable {}

impl Local {
    fn config(&self) -> Config {
        let mut config = self.0.clone();
        config.model.get_or_insert_with(|| DEFAULT_MODEL.into());
        config
    }

    /// The helper command, when it is configured and found (a path, or a name on `PATH`).
    fn helper(&self) -> Option<PathBuf> {
        let ctl = &self.0.local_ctl;
        if ctl.as_os_str().is_empty() {
            return None;
        }
        if ctl.components().count() > 1 {
            return is_executable(ctl).then(|| ctl.clone());
        }
        env::split_paths(&env::var_os("PATH")?)
            .find_map(|dir| roomia_platform::fs::program_in(&dir, ctl.as_os_str()))
    }

    fn control(
        &self,
        room: &Room,
        action: &str,
        timeout: impl Into<ProcessLimits>,
    ) -> Result<Output> {
        let mut cmd = Command::new(&self.0.local_ctl);
        cmd.arg(action).current_dir(room.workspace());
        crate::adapter::restrict_for(&mut cmd, "local");
        let limits = timeout.into().silent();
        spawn(cmd, limits, |_| Ok(()))
    }

    fn ctl(&self, room: &Room, action: &str, timeout: impl Into<ProcessLimits>) -> Result<bool> {
        Ok(self.control(room, action, timeout)?.status.success())
    }

    /// The documented setup for `room`: the server search (the `url` of `[local]`, else the
    /// default candidates), the `local/` ids of `opencode models`, and the `power` rule now.
    pub fn setup(&self, room: &Room) -> LocalSetup {
        let models = opencode::models_for_local(&self.0.home);
        let (server, rule) = match local_settings(room) {
            Ok(settings) => (find_server(settings.local_url()), settings.local_power()),
            Err(reason) => (Err(reason), LocalPower::default()),
        };
        LocalSetup::from_parts(server, models.as_deref(), rule, power::current())
    }

    pub fn available(&self, room: &Room) -> bool {
        self.available_via(room, || self.setup(room))
    }

    /// The helper's `ok` when the helper is found, else `setup` (roomia's own check).
    fn available_via(&self, room: &Room, setup: impl FnOnce() -> LocalSetup) -> bool {
        if self.helper().is_some() {
            self.ctl(room, "ok", Duration::from_secs(5))
                .unwrap_or(false)
        } else {
            setup().ready()
        }
    }

    /// What an active call rechecks every second.
    fn still_available(&self, room: &Room) -> bool {
        if self.helper().is_some() {
            self.available(room)
        } else {
            own_power_ok(room)
        }
    }

    /// Cheap readiness snapshot for posture and leader briefings.
    pub fn status(&self, room: &Room) -> Result<LocalStatus> {
        if self.helper().is_none() {
            let setup = self.setup(room);
            let busy = busy(room)?;
            return Ok(LocalStatus {
                ready: setup.ready(),
                server_online: setup.server.ok || busy.slots_processing.is_some(),
                reason: setup.reason().unwrap_or("ready").to_owned(),
                busy,
                setup: Some(setup),
            });
        }
        let ready = self.available(room);
        let busy = busy(room)?;
        let server_online = busy.slots_processing.is_some() || healthy(room).unwrap_or(false);
        Ok(LocalStatus {
            ready,
            server_online,
            reason: if ready {
                if server_online {
                    "ready"
                } else {
                    "server offline, starts on demand"
                }
                .into()
            } else {
                self.control(room, "status", Duration::from_secs(1))
                    .ok()
                    .filter(|output| output.status.success())
                    .and_then(|output| {
                        let output = String::from_utf8_lossy(&output.stdout);
                        output
                            .lines()
                            .find(|line| !line.trim().is_empty())
                            .map(|line| {
                                line.chars()
                                    .filter(|ch| !ch.is_control())
                                    .take(160)
                                    .collect()
                            })
                    })
                    .unwrap_or_else(|| UNAVAILABLE.into())
            },
            busy,
            setup: None,
        })
    }

    fn check_power(&self, room: &Room) -> Result<()> {
        if self.helper().is_none() {
            let setup = self.setup(room);
            return match setup.reason() {
                None => Ok(()),
                Some(reason) => {
                    Err(anyhow::Error::new(LocalPowerUnavailable).context(reason.to_owned()))
                }
            };
        }
        if !self.available(room) {
            return Err(LocalPowerUnavailable.into());
        }
        Ok(())
    }

    fn ensure_server_started(
        &self,
        room: &Room,
        limits: ProcessLimits,
        server_healthy: impl Fn() -> std::io::Result<bool>,
    ) -> Result<()> {
        let began = Instant::now();
        self.check_power(room)?;
        if self.helper().is_none() {
            // check_power found a running server; roomia never starts one itself.
            return Ok(());
        }
        if !server_healthy().unwrap_or(false)
            && !self.ctl(room, "start", limits.remaining(began.elapsed())?)?
        {
            self.check_power(room)?;
            return Err(
                anyhow::Error::new(LocalPowerUnavailable).context("local control start failed")
            );
        }
        self.check_power(room)
    }

    fn call_with_health(
        &self,
        room: &Room,
        prompt: &str,
        server_healthy: impl Fn() -> std::io::Result<bool>,
    ) -> Result<Turn> {
        self.check_power(room)?;
        let mut last_check = Instant::now();
        let mut power_lost = false;
        let result = opencode::call(
            self.name(),
            &self.config(),
            room,
            prompt,
            |limits| self.ensure_server_started(room, limits, &server_healthy),
            || {
                if last_check.elapsed() >= Duration::from_secs(1) {
                    if !self.still_available(room) {
                        power_lost = true;
                        return Err(anyhow::Error::new(LocalPowerUnavailable)
                            .context("interrupted active call"));
                    }
                    last_check = Instant::now();
                }
                Ok(())
            },
        );
        if power_lost {
            // This call's own request was just aborted; only other roomia jobs still hold the server.
            let busy = Busy {
                slots_processing: None,
                jobs: Jobs::new(room).seated_for("local").unwrap_or_default(),
            };
            let _ = self.stop_server(room, &busy);
        }
        result
    }

    /// Stops the local server unless `busy` shows something still using it.
    /// Without the helper, roomia never stops the server.
    fn stop_server(&self, room: &Room, busy: &Busy) -> Result<bool> {
        if self.helper().is_none() {
            return Ok(false);
        }
        if busy.is_busy() {
            eprintln!("left the local server running: {busy}");
            return Ok(false);
        }
        self.ctl(room, "stop", Duration::from_secs(5))
    }
}

/// What holds the local server: a slot it is processing, or roomia jobs seated on `local`.
#[derive(Clone, Debug, Default)]
pub struct Busy {
    /// `None` when the server did not answer `/slots`.
    pub slots_processing: Option<bool>,
    pub jobs: Vec<String>,
}

impl Busy {
    pub fn is_busy(&self) -> bool {
        self.slots_processing == Some(true) || !self.jobs.is_empty()
    }
}

impl std::fmt::Display for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self.slots_processing {
            Some(true) => "a slot is processing",
            Some(false) => "no slot is processing",
            None => "the server did not answer /slots",
        })?;
        if self.jobs.is_empty() {
            f.write_str("; no local job is running")
        } else {
            write!(f, "; local jobs running: {}", self.jobs.join(", "))
        }
    }
}

/// Asks the local server and the room's jobs whether the local model is in use.
pub fn busy(room: &Room) -> Result<Busy> {
    let url = local_settings(room)
        .ok()
        .and_then(|settings| settings.local_url().map(str::to_owned));
    Ok(Busy {
        slots_processing: find_server(url.as_deref())
            .ok()
            .and_then(|server| server.slots_processing().ok()),
        jobs: Jobs::new(room).seated_for("local")?,
    })
}

fn read_slots_response(response: impl Read) -> Result<bool> {
    let mut bytes = Vec::new();
    response.take(1 << 20).read_to_end(&mut bytes)?;
    let response = String::from_utf8_lossy(&bytes);
    let (head, body) = response
        .split_once("\r\n\r\n")
        .ok_or_else(|| anyhow::anyhow!("malformed /slots response"))?;
    anyhow::ensure!(
        head.starts_with("HTTP/1.") && head.get(8..13) == Some(" 200 "),
        "/slots answered {}",
        head.lines().next().unwrap_or_default()
    );
    let slots: Vec<serde_json::Value> = serde_json::from_str(body)?;
    Ok(slots.iter().any(|slot| slot["is_processing"] == true))
}

impl Adapter for Local {
    fn name(&self) -> &str {
        "local"
    }

    fn call(&self, room: &Room, prompt: &str) -> Result<Turn> {
        // Refuse before a job record exists, so a temporary power state never shows as a failed job.
        self.call_with_health(room, prompt, || healthy(room))
    }

    fn interactive_cmd(&self, room: &Room) -> Option<Command> {
        opencode::interactive_cmd(self.name(), &self.config(), room)
    }

    fn quota(&self, _room: &Room) -> Quota {
        quota()
    }
}

pub fn quota() -> Quota {
    Quota {
        agent: "local".into(),
        windows: Vec::new(),
        limits: Default::default(),
        plan: Some("local".into()),
        error: None,
    }
}

/// A server answers: the `url` of `[local]`, else a detected one.
fn healthy(room: &Room) -> std::io::Result<bool> {
    let settings = local_settings(room).map_err(std::io::Error::other)?;
    Ok(find_server(settings.local_url()).is_ok())
}

#[cfg(test)]
mod tests {
    use std::fs;

    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    /// The POSIX shell, run as the helper: `/bin/sh`, or Git's `sh.exe` on Windows.
    fn sh() -> PathBuf {
        PathBuf::from(roomia_platform::shell::posix().get_program())
    }

    #[test]
    fn checks_control_command_and_reports_unavailable_power() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let workspace = room.workspace();
        // Execute the existing shell so parallel forks cannot keep a new executable open for writing.
        fs::write(workspace.join("ok"), "[ -f available ]\n")?;
        let available = workspace.join("available");
        fs::write(&available, "")?;
        let local = Local(Config {
            local_ctl: sh(),
            ..Config::default()
        });
        assert!(local.available(&room));
        assert!(local.status(&room)?.ready);
        fs::remove_file(available)?;
        assert!(!local.available(&room));
        assert!(!local.status(&room)?.ready);
        assert_eq!(
            local.check_power(&room).unwrap_err().to_string(),
            UNAVAILABLE
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_refused_call_leaves_no_failed_job() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let ctl = dir.path().join("fake-ctl");
        fs::write(&ctl, "#!/bin/sh\nexit 1\n")?;
        fs::set_permissions(&ctl, fs::Permissions::from_mode(0o700))?;
        let local = Local(Config {
            local_ctl: ctl,
            ..Config::default()
        });
        let error = local
            .call_with_health(&room, "fixture", || Ok(false))
            .unwrap_err();
        assert!(error.is::<LocalPowerUnavailable>());
        assert_eq!(
            Jobs::new(&room).status(None)?["jobs"],
            serde_json::json!([])
        );
        Ok(())
    }

    #[test]
    fn reads_is_processing_from_a_slots_response() -> Result<()> {
        let ok = |body| {
            let response =
                format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{body}");
            read_slots_response(response.as_bytes())
        };
        assert!(ok(
            r#"[{"id":0,"is_processing":false},{"id":1,"is_processing":true}]"#
        )?);
        assert!(!ok(r#"[{"id":0,"is_processing":false}]"#)?);
        assert!(read_slots_response(&b"HTTP/1.1 503 Unavailable\r\n\r\n[]"[..]).is_err());
        assert!(read_slots_response(&b""[..]).is_err());
        Ok(())
    }

    #[test]
    fn does_not_stop_the_server_while_something_holds_it() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        // `/bin/sh stop` runs the script named `stop` in the workspace. Executing a file this test
        // just wrote could fail with ETXTBSY while another test thread forks.
        let workspace = room.workspace();
        fs::write(workspace.join("stop"), ": > stopped\n")?;
        let stopped = workspace.join("stopped");
        let local = Local(Config {
            local_ctl: sh(),
            ..Config::default()
        });
        let held = Busy {
            slots_processing: None,
            jobs: vec!["job1 (chair 1)".into()],
        };
        assert!(!local.stop_server(&room, &held)?);
        let processing = Busy {
            slots_processing: Some(true),
            jobs: Vec::new(),
        };
        assert!(!local.stop_server(&room, &processing)?);
        assert!(!stopped.exists());
        assert!(local.stop_server(&room, &Busy::default())?);
        assert!(stopped.exists());
        assert!(busy(&room)?.jobs.is_empty());
        Ok(())
    }

    #[test]
    fn control_does_not_log_into_active_job_and_start_failure_is_power_unavailable() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let workspace = room.workspace();
        // `/bin/sh ok` runs the `ok` script in the workspace; prints noise on stdout and stderr.
        fs::write(
            workspace.join("ok"),
            "echo poll-noise; echo err-noise >&2\n",
        )?;
        // `/bin/sh start` fails with exit 1.
        fs::write(workspace.join("start"), "exit 1\n")?;
        let local = Local(Config {
            local_ctl: sh(),
            ..Config::default()
        });
        let log_path = dir.path().join("job.log");
        let log_file = fs::File::create(&log_path)?;
        let ok = crate::jobs::with_test_output("t1", log_file, false, || local.available(&room));
        assert!(ok);
        let log = fs::read_to_string(&log_path)?;
        assert!(
            !log.contains("poll-noise") && !log.contains("err-noise"),
            "control poll leaked into job log: {log}"
        );

        let error = local
            .ensure_server_started(&room, Duration::from_secs(5).into(), || Ok(false))
            .unwrap_err();
        assert!(
            error.is::<LocalPowerUnavailable>(),
            "expected LocalPowerUnavailable, got: {error:#}"
        );
        Ok(())
    }

    /// An HTTP server on a free loopback port that answers `status` to `GET path` and 404 to
    /// anything else; `None` closes every connection without an answer.
    fn fake_server(path: &'static str, status: Option<u16>) -> std::io::Result<u16> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let Some(status) = status else { continue };
                let mut request = Vec::new();
                let mut byte = [0; 1];
                while !request.ends_with(b"\r\n\r\n")
                    && stream.read(&mut byte).is_ok_and(|read| read == 1)
                {
                    request.push(byte[0]);
                }
                let wanted = format!("GET {path} ");
                let code = if request.starts_with(wanted.as_bytes()) {
                    status
                } else {
                    404
                };
                let _ = stream.write_all(
                    format!("HTTP/1.1 {code} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .as_bytes(),
                );
            }
        });
        Ok(port)
    }

    #[test]
    fn detects_the_first_candidate_that_answers_its_probe() -> Result<()> {
        let silent = Server::loopback(ServerKind::LmStudio, fake_server("/v1/models", None)?);
        // LM Studio is probed at /v1/models, so a server that only answers /health is not it.
        let not_lm = Server::loopback(ServerKind::LmStudio, fake_server("/health", Some(200))?);
        let llama = Server::loopback(ServerKind::LlamaCpp, fake_server("/health", Some(200))?);
        let later = Server::loopback(ServerKind::LlamaCpp, fake_server("/health", Some(200))?);
        let found = detect(&[silent.clone(), not_lm, llama.clone(), later]);
        assert_eq!(found, Some(llama.clone()));

        let lm = Server::loopback(ServerKind::LmStudio, fake_server("/v1/models", Some(200))?);
        assert_eq!(detect(&[lm.clone(), llama]), Some(lm));

        let loading = Server::loopback(ServerKind::LlamaCpp, fake_server("/health", Some(503))?);
        assert_eq!(detect(&[silent.clone(), loading]), None);

        // A configured url is probed alone, at its own `/v1/models`.
        let port = fake_server("/llm/v1/models", Some(200))?;
        let server = find_server(Some(&format!("http://127.0.0.1:{port}/llm/v1/")))
            .map_err(anyhow::Error::msg)?;
        assert_eq!(server.url, format!("http://127.0.0.1:{port}/llm"));
        assert_eq!(server.kind, ServerKind::Configured);
        assert_eq!(
            find_server(Some(&silent.url)),
            Err(format!("no local server answers at {}", silent.url))
        );
        Ok(())
    }

    #[test]
    fn parses_the_url_setting() -> Result<()> {
        let server = Server::parse("http://localhost:1234/v1")?;
        assert_eq!(server.url, "http://localhost:1234");
        assert_eq!(server.probe_path(), "/v1/models");
        let server = Server::parse("http://box/llm/")?;
        assert_eq!(server.url, "http://box:80/llm");
        assert_eq!(server.probe_path(), "/llm/v1/models");
        assert_eq!(Server::parse("http://[::1]:8080")?.url, "http://[::1]:8080");
        for bad in [
            "https://localhost:1234",
            "localhost:1234",
            "http://",
            "http://host:port",
            "http://user@host",
            "http://host/a b",
        ] {
            assert!(Server::parse(bad).is_err(), "{bad} was accepted");
        }
        Ok(())
    }

    #[test]
    fn without_the_helper_roomia_decides_and_never_stops_the_server() -> Result<()> {
        let dir = crate::sandbox_fixture_dir()?;
        let room = Room::init(dir.path())?;
        let local = Local(Config {
            local_ctl: dir.path().join("no-such-helper"),
            ..Config::default()
        });
        assert!(local.helper().is_none());
        assert!(local.available_via(&room, || all_set(LocalPower::BatteryPauses, Power::Mains)));
        assert!(!local.available_via(&room, || LocalSetup::from_parts(
            Err(NO_SERVER.into()),
            Some(&models()),
            LocalPower::BatteryPauses,
            Power::Mains,
        )));
        assert!(!local.stop_server(&room, &Busy::default())?);
        Ok(())
    }

    fn models() -> Vec<String> {
        vec!["opencode/big-pickle".into(), "local/local".into()]
    }

    fn all_set(rule: LocalPower, power: Power) -> LocalSetup {
        let lm = Server::loopback(ServerKind::LmStudio, 1234);
        LocalSetup::from_parts(Ok(lm), Some(&models()), rule, power)
    }

    #[test]
    fn the_setup_is_ready_only_when_all_three_facts_hold() {
        let ready = all_set(LocalPower::BatteryPauses, Power::Mains);
        assert!(ready.ready());
        assert_eq!(ready.reason(), None);
        assert_eq!(ready.server.line, "LM Studio at http://127.0.0.1:1234");
        assert_eq!(ready.opencode.line, "OpenCode lists local/local");
        assert_eq!(ready.power.line, "on mains power");
        for (rule, power) in [
            (LocalPower::Always, Power::Battery),
            (LocalPower::BatteryPauses, Power::Unknown),
        ] {
            assert!(all_set(rule, power).ready(), "{rule:?} {power:?}");
        }

        // Each fact failing alone names itself and leaves the other two passing.
        let no_server = LocalSetup::from_parts(
            Err(NO_SERVER.into()),
            Some(&models()),
            LocalPower::BatteryPauses,
            Power::Mains,
        );
        let no_provider = LocalSetup::from_parts(
            Ok(Server::loopback(ServerKind::LlamaCpp, 8080)),
            Some(&[
                "opencode/big-pickle".to_owned(),
                "lmstudio/local".to_owned(),
            ]),
            LocalPower::BatteryPauses,
            Power::Mains,
        );
        let battery = all_set(LocalPower::BatteryPauses, Power::Battery);
        for (setup, reason, failing) in [
            (&no_server, NO_SERVER, 0),
            (&no_provider, NO_PROVIDER, 1),
            (&battery, ON_BATTERY, 2),
        ] {
            assert!(!setup.ready());
            assert_eq!(setup.reason(), Some(reason));
            let ok: Vec<bool> = setup.checks().iter().map(|check| check.ok).collect();
            let mut expected = [true; 3];
            expected[failing] = false;
            assert_eq!(ok, expected, "{reason}");
        }
        assert_eq!(
            no_provider.server.line,
            "llama.cpp at http://127.0.0.1:8080"
        );

        // OpenCode missing (or `opencode models` failing) is its own line.
        let missing = LocalSetup::from_parts(
            Ok(Server::loopback(ServerKind::LmStudio, 1234)),
            None,
            LocalPower::BatteryPauses,
            Power::Mains,
        );
        assert!(!missing.ready());
        assert_eq!(missing.reason(), Some(NO_OPENCODE));
        assert!(missing.server.ok && missing.power.ok);

        // The first failing line is the reason: server, then OpenCode, then power.
        let none = LocalSetup::from_parts(
            Err(NO_SERVER.into()),
            None,
            LocalPower::BatteryPauses,
            Power::Battery,
        );
        assert_eq!(none.reason(), Some(NO_SERVER));
        assert!(none.checks().iter().all(|check| !check.ok));
    }

    #[test]
    fn a_found_helper_still_decides_alone() -> Result<()> {
        let dir = crate::sandbox_fixture_dir()?;
        let room = Room::init(dir.path())?;
        let workspace = room.workspace();
        // `/bin/sh ok` runs the `ok` script in the workspace.
        fs::write(workspace.join("ok"), "exit 1\n")?;
        let local = Local(Config {
            local_ctl: sh(),
            ..Config::default()
        });
        assert!(local.helper().is_some());
        assert!(!local.available_via(&room, || all_set(LocalPower::Always, Power::Mains)));
        fs::write(workspace.join("ok"), "exit 0\n")?;
        assert!(local.available_via(&room, || LocalSetup::from_parts(
            Err(NO_SERVER.into()),
            None,
            LocalPower::BatteryPauses,
            Power::Battery,
        )));
        // A bare name is looked up on PATH.
        let on_path = Local(Config {
            local_ctl: "sh".into(),
            ..Config::default()
        });
        assert!(on_path.helper().is_some());
        Ok(())
    }
}
