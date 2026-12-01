use anyhow::Result;

#[cfg(target_os = "linux")]
pub mod linux;

pub trait Platform {
    fn foreground_pid(&self, pty_leader_pid: u32) -> Option<u32>;
    fn freeze(&self, pid: u32) -> Result<()>;
    fn thaw(&self, pid: u32) -> Result<()>;
}
