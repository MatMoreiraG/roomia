use crate::{Limits, Runtime};
use anyhow::{Context, Result, ensure};
use serde::Serialize;

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod linux;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub(crate) use linux::Sandbox;

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
mod unavailable {
    use super::*;
    use std::{collections::BTreeMap, path::Path};
    pub(crate) struct Sandbox {
        pub version: String,
        pub environment: BTreeMap<String, String>,
    }
    impl Sandbox {
        pub fn new(_: &Runtime) -> Result<Self> {
            anyhow::bail!(
                "isolation unavailable: roomwrap grading backend not implemented for this platform"
            )
        }
        pub fn run(
            &self,
            _: &Path,
            _: &Path,
            _: Option<&str>,
            _: &[u8],
            _: &Limits,
        ) -> Result<Execution> {
            anyhow::bail!("isolation unavailable: no grading backend on this platform")
        }
    }
}
#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
pub(crate) use unavailable::Sandbox;

#[derive(Serialize, Debug, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Stop {
    #[default]
    Exited,
    Wall,
    Cpu,
    Output,
}

#[derive(Serialize, Debug, Default)]
pub struct Execution {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stop: Stop,
    pub code: Option<i32>,
    pub pid: Option<i32>,
}

pub(crate) fn open(runtime: &Runtime) -> Result<Sandbox> {
    Sandbox::new(runtime).context("isolation unavailable")
}

/// Test the actual mount and execution policy with a trusted no-op, without
/// executing a submission. An error never permits an unsandboxed retry.
pub fn probe(runtime: &Runtime) -> Result<String> {
    let sandbox = open(runtime)?;
    let limits = Limits {
        wall_ms: 5000,
        cpu_ms: 3000,
        // V8 reserves far more address space than it uses.
        memory_mib: if runtime.name == "node" { 4096 } else { 256 },
        pids: 1,
        output_bytes: 8192,
    };
    let source = tempfile::tempdir()?;
    let scratch = tempfile::tempdir()?;
    let result = sandbox
        .run(source.path(), scratch.path(), None, &[], &limits)
        .context("isolation unavailable")?;
    ensure!(
        result.code == Some(0),
        "isolation unavailable: {:?} {:?} {}",
        result.stop,
        result.code,
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(sandbox.version)
}
