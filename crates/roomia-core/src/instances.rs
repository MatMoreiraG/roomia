use std::{env, ffi::OsStr, fs, os::unix::fs::PermissionsExt, path::Path};

use anyhow::{Result, anyhow};

use crate::{
    adapter::{Adapter, Config},
    adapters::{Agy, Claude, Codex, Copilot, Cursor, Devin, Local, OpenCode},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Agent {
    Codex,
    Claude,
    Agy,
    /// Free models through OpenCode (configure the model in OpenCode or pass --model).
    Opencode,
    /// GitHub Copilot CLI.
    Copilot,
    /// Cursor CLI (`agent`), headless calls only.
    Cursor,
    /// Devin CLI (`devin`), headless calls only.
    Devin,
    Local,
}

impl Agent {
    pub const ALL: [Self; 8] = [
        Self::Codex,
        Self::Claude,
        Self::Agy,
        Self::Opencode,
        Self::Copilot,
        Self::Cursor,
        Self::Devin,
        Self::Local,
    ];

    pub fn parse(name: &str) -> Result<Self> {
        Ok(match name {
            "codex" => Self::Codex,
            "claude" => Self::Claude,
            "agy" => Self::Agy,
            "opencode" => Self::Opencode,
            "copilot" => Self::Copilot,
            "cursor" => Self::Cursor,
            "devin" => Self::Devin,
            "local" => Self::Local,
            _ => return Err(anyhow!("invalid variant: {name}")),
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Agy => "agy",
            Self::Opencode => "opencode",
            Self::Copilot => "copilot",
            Self::Cursor => "cursor",
            Self::Devin => "devin",
            Self::Local => "local",
        }
    }

    pub fn adapter(self, config: Config) -> Box<dyn Adapter> {
        match self {
            Self::Codex => Box::new(Codex(config)),
            Self::Claude => Box::new(Claude(config)),
            Self::Agy => Box::new(Agy(config)),
            Self::Opencode => Box::new(OpenCode(config)),
            Self::Copilot => Box::new(Copilot(config)),
            Self::Cursor => Box::new(Cursor(config)),
            Self::Devin => Box::new(Devin(config)),
            Self::Local => Box::new(Local(config)),
        }
    }
}

pub fn executable(room: &Path, name: &OsStr) -> bool {
    let is_executable = |path: &Path| {
        fs::metadata(path)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    };
    if name.as_encoded_bytes().contains(&b'/') {
        return is_executable(&room.join(name));
    }
    env::var_os("PATH").is_some_and(|path| {
        env::split_paths(&path).any(|dir| is_executable(&room.join(dir).join(name)))
    })
}
