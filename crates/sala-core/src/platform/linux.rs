use std::fs;

use anyhow::Result;
use nix::{
    sys::signal::{Signal, killpg},
    unistd::Pid,
};

use super::Platform;

pub struct Linux;

impl Platform for Linux {
    fn foreground_pid(&self, pty_leader_pid: u32) -> Option<u32> {
        let stat = fs::read_to_string(format!("/proc/{pty_leader_pid}/stat")).ok()?;
        let (_, fields) = stat.rsplit_once(')')?;
        let group: i32 = fields.split_whitespace().nth(5)?.parse().ok()?;
        (group > 0).then_some(group as u32)
    }

    fn freeze(&self, pid: u32) -> Result<()> {
        signal_group(pid, Signal::SIGSTOP)
    }

    fn thaw(&self, pid: u32) -> Result<()> {
        signal_group(pid, Signal::SIGCONT)
    }
}

fn signal_group(pid: u32, signal: Signal) -> Result<()> {
    anyhow::ensure!(pid > 0, "process group must be positive");
    killpg(Pid::from_raw(i32::try_from(pid)?), signal)?;
    Ok(())
}
