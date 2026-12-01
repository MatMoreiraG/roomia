use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    process::Command,
    time::{Duration, Instant},
};

use anyhow::{Result, bail};

use super::opencode;
use crate::{
    adapter::{Adapter, Config, ProcessLimits, Turn, spawn},
    quota::Quota,
    room::Room,
};

pub(crate) const DEFAULT_MODEL: &str = "local/local";

const UNAVAILABLE: &str = "local model unavailable: on battery / lid closed / hot";

#[derive(Default)]
pub struct Local(pub Config);

#[derive(Debug)]
pub struct LocalPowerUnavailable;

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

    fn ctl(&self, room: &Room, action: &str, timeout: impl Into<ProcessLimits>) -> Result<bool> {
        let mut cmd = Command::new(&self.0.local_ctl);
        cmd.arg(action).current_dir(room.workspace());
        Ok(spawn(cmd, timeout, |_| Ok(()))?.status.success())
    }

    pub fn available(&self, room: &Room) -> bool {
        self.ctl(room, "ok", Duration::from_secs(5))
            .unwrap_or(false)
    }

    fn check_power(&self, room: &Room) -> Result<()> {
        if !self.available(room) {
            return Err(LocalPowerUnavailable.into());
        }
        Ok(())
    }
}

impl Adapter for Local {
    fn name(&self) -> &str {
        "local"
    }

    fn call(&self, room: &Room, prompt: &str) -> Result<Turn> {
        let mut last_check = Instant::now();
        let mut power_lost = false;
        let result = opencode::call(
            self.name(),
            &self.config(),
            room,
            prompt,
            |limits| {
                let began = Instant::now();
                self.check_power(room)?;
                if !healthy().unwrap_or(false)
                    && !self.ctl(room, "start", limits.remaining(began.elapsed())?)?
                {
                    self.check_power(room)?;
                    bail!("{UNAVAILABLE} (local control start failed)");
                }
                self.check_power(room)
            },
            || {
                if last_check.elapsed() >= Duration::from_secs(1) {
                    if !self.available(room) {
                        power_lost = true;
                        bail!("{UNAVAILABLE} (interrupted active call)");
                    }
                    last_check = Instant::now();
                }
                Ok(())
            },
        );
        if power_lost {
            let _ = self.ctl(room, "stop", Duration::from_secs(5));
        }
        result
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
    let addr = SocketAddr::from(([127, 0, 0, 1], 8085));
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
    fn checks_control_command_and_refuses_calls_when_unavailable() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let ctl = dir.path().join("fake-ctl");
        let local = Local(Config {
            local_ctl: ctl.clone(),
            ..Config::default()
        });
        fs::write(&ctl, "#!/bin/sh\n[ \"$1\" = ok ]\n")?;
        fs::set_permissions(&ctl, fs::Permissions::from_mode(0o700))?;
        assert!(local.available(&room));
        fs::write(&ctl, "#!/bin/sh\nexit 1\n")?;
        assert!(!local.available(&room));
        assert_eq!(
            local.call(&room, "fixture").unwrap_err().to_string(),
            UNAVAILABLE
        );
        Ok(())
    }
}
