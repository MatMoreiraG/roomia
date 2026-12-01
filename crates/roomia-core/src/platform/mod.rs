use std::{
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::Result;

#[cfg(target_os = "linux")]
pub mod linux;

pub trait Platform {
    fn foreground_pid(&self, pty_leader_pid: u32) -> Option<u32>;
    fn freeze(&self, pid: u32) -> Result<()>;
    fn thaw(&self, pid: u32) -> Result<()>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SandboxMode {
    Required,
    BestEffort,
    Off,
}

pub(crate) fn sandbox(
    cmd: Command,
    room: &Path,
    workspace: &Path,
    policy: &Path,
    mode: SandboxMode,
    writable_dirs: impl FnOnce() -> Result<Vec<PathBuf>>,
) -> Result<Command> {
    if mode == SandboxMode::Off {
        return Ok(cmd);
    }
    #[cfg(target_os = "linux")]
    let result = linux::prepare_sandbox(room, workspace, policy, writable_dirs);
    #[cfg(not(target_os = "linux"))]
    let result: Result<fn(Command) -> Command> = {
        let _ = (room, workspace, policy, writable_dirs);
        Err(anyhow::anyhow!("the OpenCode sandbox requires Linux"))
    };
    match result {
        Ok(wrap) => Ok(wrap(cmd)),
        Err(_) if mode == SandboxMode::BestEffort => Ok(cmd),
        Err(error) => Err(error.context(
            "OpenCode sandbox unavailable (set sandbox = \"off\" in [opencode] in routing.toml to disable)",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sandbox_modes_control_setup_failure() -> Result<()> {
        let room = Path::new("/unused");
        let policy = room.join("routing.toml");
        let unavailable = || anyhow::bail!("fixture setup failure");
        let required = sandbox(
            Command::new("opencode"),
            room,
            room,
            &policy,
            SandboxMode::Required,
            unavailable,
        )
        .unwrap_err();
        assert!(
            required
                .to_string()
                .contains("OpenCode sandbox unavailable")
        );
        let fallback = sandbox(
            Command::new("opencode"),
            room,
            room,
            &policy,
            SandboxMode::BestEffort,
            unavailable,
        )?;
        assert_eq!(fallback.get_program(), "opencode");
        let disabled = sandbox(
            Command::new("opencode"),
            room,
            room,
            &policy,
            SandboxMode::Off,
            || panic!("disabled sandbox attempted setup"),
        )?;
        assert_eq!(disabled.get_program(), "opencode");
        Ok(())
    }
}
