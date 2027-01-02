use anyhow::{Context, Result, ensure};
use nix::{
    libc,
    sys::signal::{Signal, killpg},
    unistd::Pid,
};
use std::{
    ffi::{CString, OsStr},
    fs, io,
    ops::Deref,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, LazyLock},
    time::Duration,
};

use super::{
    HomeMounts, Platform, Refused, SECRET_PATHS, SandboxHome, SandboxPolicy, StateMounts,
    build_vars, cli_input_mounts, extra_secret_paths,
    git_config::{self, Cover},
    is_device, is_linked_global_file,
    keyring::{self, Proxy},
    links, program_folders, program_mounts, refused, test_fixture_cache,
};
use crate::{
    roles::{Action, EditScope},
    settings::BuildScratch,
};

mod codex;
mod command;
mod git;
mod login;
mod mounts;
#[cfg(test)]
mod nested;
mod pins;
mod plugin;
mod prepare;
mod probe;
mod resources;
mod test_sandbox;
#[cfg(test)]
mod test_support;

pub use plugin::plugin_sandbox_command;

pub(crate) use codex::{codex_review, review_home, sandbox_init, set_nonblocking};
pub(crate) use command::sandbox_command;
pub(crate) use login::{
    CLAUDE_TOKEN_HOSTS, CODEX_TOKEN_HOSTS, LoginProbe, bind_login, block_login_refresh,
};
pub(crate) use resources::{process_tree_rss_mb, read_resource_counters, separate_trees_rss_mb};

pub(super) use git::piped_option;
pub(super) use mounts::{hidden_paths, valid_mount};
pub(super) use pins::{PinnedFile, follow_link, probe};
pub(super) use prepare::prepare_sandbox;
pub(super) use test_sandbox::prepare_test_sandbox;
#[cfg(test)]
pub(super) use test_sandbox::test_sandbox_command;

use codex::*;
use git::*;
use login::*;
use mounts::*;
use pins::*;
#[cfg(test)]
use plugin::*;
#[cfg(test)]
use prepare::*;
use probe::*;
use test_sandbox::*;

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
    let group = roomia_platform::process::checked_group(i64::from(pid))?;
    killpg(Pid::from_raw(group), signal)?;
    Ok(())
}

/// Where bubblewrap is run from: one of two fixed root-owned paths, chosen once. It reads as a
/// `str` and as a program path.
#[derive(Debug)]
pub(crate) struct Bwrap;

pub(crate) const BWRAP: &Bwrap = &Bwrap;

const USR_BWRAP: &str = "/usr/bin/bwrap";
/// A standard NixOS has no `/usr/bin/bwrap`.
const NIXOS_BWRAP: &str = "/run/current-system/sw/bin/bwrap";

fn choose_bwrap(exists: impl Fn(&str) -> bool) -> &'static str {
    if exists(USR_BWRAP) {
        USR_BWRAP
    } else {
        NIXOS_BWRAP
    }
}

impl Deref for Bwrap {
    type Target = str;

    fn deref(&self) -> &str {
        static PATH: LazyLock<&str> =
            LazyLock::new(|| choose_bwrap(|path| Path::new(path).exists()));
        *PATH
    }
}

impl AsRef<OsStr> for Bwrap {
    fn as_ref(&self) -> &OsStr {
        OsStr::new(&**self)
    }
}

impl PartialEq<Bwrap> for OsStr {
    fn eq(&self, other: &Bwrap) -> bool {
        self == other.as_ref()
    }
}

const RUN: &str = "/run";
const VAR_RUN: &str = "/var/run";
const PLUGIN_SANDBOX_HOST: &str = "/run/roomia-plugin-host";
pub const PLUGIN_SANDBOX_DIR: &str = "/plugin";

/// Bubblewrap from [`BWRAP`]'s fixed paths, never from `PATH`, where a folder an agent can
/// write could hold another one.
pub fn find_bwrap() -> Option<PathBuf> {
    roomia_platform::fs::canonicalize(Path::new(BWRAP))
        .ok()
        .filter(|path| path.is_file())
}

pub fn worker_stop_requested() -> bool {
    roomia_platform::process::stop_requested()
}

#[cfg(test)]
pub(crate) fn set_worker_stop(stop: bool) {
    roomia_platform::process::set_stop_requested(stop);
}

pub fn install_worker_shutdown() -> Result<()> {
    Ok(roomia_platform::process::install_stop_flag()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bwrap_comes_from_usr_bin_else_from_the_nixos_system_profile() {
        assert_eq!(choose_bwrap(|_| true), "/usr/bin/bwrap");
        assert_eq!(
            choose_bwrap(|path| path == "/usr/bin/bwrap"),
            "/usr/bin/bwrap"
        );
        assert_eq!(
            choose_bwrap(|path| path != "/usr/bin/bwrap"),
            "/run/current-system/sw/bin/bwrap"
        );
        assert_eq!(choose_bwrap(|_| false), "/run/current-system/sw/bin/bwrap");
    }
}
