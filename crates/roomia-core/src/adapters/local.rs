use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    process::Command,
    time::{Duration, Instant},
};

use anyhow::Result;

use super::opencode;
use crate::{
    adapter::{Adapter, Config, Output, ProcessLimits, Turn, spawn},
    jobs::Jobs,
    quota::Quota,
    room::Room,
};

pub(crate) const DEFAULT_MODEL: &str = "local/local";

const UNAVAILABLE: &str = "local model unavailable: on battery / lid closed / hot";

const SERVER: ([u8; 4], u16) = ([127, 0, 0, 1], 8085);

#[derive(Default)]
pub struct Local(pub Config);

#[derive(Debug)]
pub struct LocalPowerUnavailable;

#[derive(Clone, Debug, Default)]
pub struct LocalStatus {
    pub ready: bool,
    pub server_online: bool,
    pub reason: String,
    pub busy: Busy,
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

    fn control(
        &self,
        room: &Room,
        action: &str,
        timeout: impl Into<ProcessLimits>,
    ) -> Result<Output> {
        let mut cmd = Command::new(&self.0.local_ctl);
        cmd.arg(action).current_dir(room.workspace());
        let limits = timeout.into().silent();
        spawn(cmd, limits, |_| Ok(()))
    }

    fn ctl(&self, room: &Room, action: &str, timeout: impl Into<ProcessLimits>) -> Result<bool> {
        Ok(self.control(room, action, timeout)?.status.success())
    }

    pub fn available(&self, room: &Room) -> bool {
        self.ctl(room, "ok", Duration::from_secs(5))
            .unwrap_or(false)
    }

    /// Cheap readiness snapshot for posture and leader briefings.
    pub fn status(&self, room: &Room) -> Result<LocalStatus> {
        let ready = self.available(room);
        let busy = busy(room)?;
        let server_online = busy.slots_processing.is_some() || healthy().unwrap_or(false);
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
        })
    }

    fn check_power(&self, room: &Room) -> Result<()> {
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
                    if !self.available(room) {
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
    fn stop_server(&self, room: &Room, busy: &Busy) -> Result<bool> {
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
    Ok(Busy {
        slots_processing: slots_processing(SocketAddr::from(SERVER)).ok(),
        jobs: Jobs::new(room).seated_for("local")?,
    })
}

/// `GET /slots` on a llama.cpp server: true when any slot reports `is_processing`.
fn slots_processing(addr: SocketAddr) -> Result<bool> {
    let timeout = Duration::from_secs(1);
    let mut stream = TcpStream::connect_timeout(&addr, timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    // HTTP/1.0 keeps the body unchunked.
    stream.write_all(b"GET /slots HTTP/1.0\r\nConnection: close\r\n\r\n")?;
    read_slots_response(stream)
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
        self.call_with_health(room, prompt, healthy)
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

fn healthy() -> std::io::Result<bool> {
    let timeout = Duration::from_secs(1);
    let addr = SocketAddr::from(SERVER);
    let mut stream = TcpStream::connect_timeout(&addr, timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    stream
        .write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1:8085\r\nConnection: close\r\n\r\n")?;
    let mut status = [0; 13];
    stream.read_exact(&mut status)?;
    Ok(&status[..7] == b"HTTP/1." && &status[8..13] == b" 200 ")
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt};

    use super::*;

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
            local_ctl: "/bin/sh".into(),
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
            local_ctl: "/bin/sh".into(),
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
            local_ctl: "/bin/sh".into(),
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
}
