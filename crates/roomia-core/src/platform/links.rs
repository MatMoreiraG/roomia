//! CLI configuration reached through symbolic links, which dotfile managers create: where each
//! leads, whether a sandbox can protect it, and how Linux does. The target is bound read-only,
//! and every link on the way gets a mount on the link itself, so the agent can't remove, rename
//! or repoint it, even in a folder it writes. Without that (roomwrap) every link is refused.

use std::path::{Path, PathBuf};

use anyhow::Result;

#[cfg(target_os = "linux")]
use super::SandboxHome;
use super::{Refused, SandboxMode, runs_opencode, user_folder};
use crate::{adapter::Config, room::Room, route::Settings};

/// The folders that hold only a CLI's configuration, under `~/.config` or `XDG_CONFIG_HOME`:
/// (CLI, folder). A link to one is accepted and what it leads to is read-only. The folders a CLI
/// keeps state in must be real, since it has to write them.
const CONFIG_FOLDERS: &[(&str, &str)] = &[
    ("cursor", "cursor"),
    ("devin", "devin"),
    ("opencode", "opencode"),
];

/// The CLIs' folders among the hidden ones, from which a linked instructions file may be shared.
const CLI_FOLDERS: &[&str] = &[
    ".claude",
    ".codex",
    ".config/cursor",
    ".config/devin",
    ".config/opencode",
    ".copilot",
    ".cursor",
    ".gemini",
    ".grok",
];

/// What a configuration name must lead to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    File,
    Folder,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::File => "file",
            Kind::Folder => "folder",
        }
    }
}

/// A configuration file or folder that a CLI reaches through symbolic links.
#[derive(Clone, Debug)]
pub(crate) struct Linked {
    /// As the CLI names it.
    pub path: PathBuf,
    /// The real file or folder it leads to.
    pub target: PathBuf,
    pub(super) kind: Kind,
    /// Every link on the way, by where it really is, with what it says.
    pub(super) links: Vec<(PathBuf, PathBuf)>,
    /// `target`, opened when it was checked: the sandbox binds this very file.
    #[cfg(target_os = "linux")]
    pub(super) file: super::linux::PinnedFile,
}

impl PartialEq for Linked {
    fn eq(&self, other: &Self) -> bool {
        (&self.path, &self.target, &self.links) == (&other.path, &other.target, &other.links)
    }
}

/// The refusal of the link at `path`: `why` completes "... is a symbolic link", and is empty
/// where no link can be protected.
pub(super) fn refusal(path: &Path, kind: Kind, why: &str) -> anyhow::Error {
    let what = match kind {
        Kind::File => "configuration",
        Kind::Folder => "directory",
    };
    Refused(format!(
        "unsafe CLI {what}: {} is a symbolic link{why}; replace the link with the real {}",
        path.display(),
        kind.name()
    ))
    .into()
}

/// Where `path` leads, when a link is on the way to it: resolved once, here. `None` when there
/// is no link, or when what a linked folder should hold is not there.
pub(crate) fn follow(path: &Path, kind: Kind) -> Result<Option<Linked>> {
    #[cfg(target_os = "linux")]
    {
        super::linux::follow_link(path, kind)
    }
    #[cfg(not(target_os = "linux"))]
    {
        match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_symlink() => Err(refusal(path, kind, "")),
            _ => Ok(None),
        }
    }
}

/// Refuse a link whose target the agent could write through one of the `writable` folders, or
/// whose read-only bind would show what the sandbox hides.
pub(crate) fn ensure_protected(
    linked: &Linked,
    writable: &[PathBuf],
    hidden: &[PathBuf],
) -> Result<()> {
    let target = &linked.target;
    let refused = |problem: String| {
        let why = format!(" to {}, which {problem}", target.display());
        Err(refusal(&linked.path, linked.kind, &why))
    };
    if ["/dev", "/proc", "/sys"]
        .iter()
        .any(|system| target.starts_with(system))
    {
        return refused("the sandbox replaces".into());
    }
    #[cfg(target_os = "linux")]
    if super::linux::valid_mount(target).is_err() {
        return refused("the sandbox can't use".into());
    }
    for folder in writable {
        if target.starts_with(folder) || folder.starts_with(target) {
            return refused(format!(
                "overlaps {}, a folder the agent may write",
                folder.display()
            ));
        }
    }
    // One instructions file shared between two CLIs, such as ~/.codex/AGENTS.md linked to
    // ~/.claude/CLAUDE.md, shows that file alone.
    let instructions = |path: &Path| path.extension().is_some_and(|ext| ext == "md");
    for mask in hidden {
        let shared = linked.kind == Kind::File
            && instructions(&linked.path)
            && instructions(target)
            && target != mask
            && CLI_FOLDERS.iter().any(|folder| mask.ends_with(folder));
        if mask.starts_with(target) || (target.starts_with(mask) && !shared) {
            return refused(format!(
                "overlaps {}, which the sandbox hides",
                mask.display()
            ));
        }
    }
    Ok(())
}

/// The linked configuration folders of `cli` in `home`.
pub(crate) fn config_folders(cli: Option<&str>, home: &Path) -> Result<Vec<Linked>> {
    let cli = if runs_opencode(cli) {
        Some("opencode")
    } else {
        cli
    };
    let moved = user_folder(home, "XDG_CONFIG_HOME")
        .and_then(|base| roomia_platform::fs::canonicalize(base).ok());
    let mut found: Vec<Linked> = Vec::new();
    for (_, name) in CONFIG_FOLDERS.iter().filter(|(of, _)| cli == Some(*of)) {
        for base in [Some(home.join(".config")), moved.clone()]
            .into_iter()
            .flatten()
        {
            if let Some(linked) = follow(&base.join(name), Kind::Folder)?
                && !found.iter().any(|known| known.target == linked.target)
            {
                ensure_apart_from_state(&linked, home, name)?;
                found.push(linked);
            }
        }
    }
    Ok(found)
}

/// Refuse a linked configuration folder that leads into the state its CLI writes: it could not
/// be both read-only and writable.
fn ensure_apart_from_state(linked: &Linked, home: &Path, name: &str) -> Result<()> {
    let mut state = Vec::new();
    for (var, default) in [
        ("XDG_DATA_HOME", ".local/share"),
        ("XDG_CACHE_HOME", ".cache"),
        ("XDG_STATE_HOME", ".local/state"),
    ] {
        state.push(home.join(default).join(name));
        state.extend(user_folder(home, var).map(|base| base.join(name)));
    }
    if name == "cursor" {
        state.extend([".cursor", ".grok"].map(|dir| home.join(dir)));
    }
    let state: Vec<_> = state
        .into_iter()
        .filter_map(|dir| roomia_platform::fs::canonicalize(dir).ok())
        .collect();
    ensure_protected(linked, &state, &[])
}

/// Refuse a link on the way to `base`/`tail`, a folder the CLI keeps state in and so writes.
fn ensure_real(base: &Path, tail: &Path) -> Result<()> {
    let mut path = base.to_path_buf();
    for part in tail.components() {
        path.push(part);
        if std::fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_symlink()) {
            return Err(refusal(
                &path,
                Kind::Folder,
                " in the way of a folder the agent writes",
            ));
        }
    }
    Ok(())
}

/// What the preflight of a call and `roomia doctor` say about the links in the CLI
/// configuration the call of `agent` (an adapter) would use: the accepted ones, or why the
/// sandbox can't protect one. Only reads; the sandbox checks again when the call starts.
pub fn inspect(
    room: &Room,
    agent: &str,
    config: &Config,
    role: Option<&str>,
) -> Result<Vec<String>> {
    let settings = Settings::load(room.path())?;
    let policy = crate::roles::Policy::load(room)?;
    let required = role
        .and_then(|role| policy.capabilities(role).ok())
        .is_some_and(|capabilities| {
            capabilities.scope() != crate::roles::EditScope::Workspace || !capabilities.network
        });
    if !required && settings.sandbox_mode(config.agent(agent), policy.trusted) == SandboxMode::Off {
        return Ok(Vec::new());
    }
    let home = roomia_platform::fs::canonicalize(&config.home).unwrap_or(config.home.clone());
    let worker = config.worker_login();
    let account = worker.or(config.config_dir.as_deref());
    let cli = Some(if worker.is_some() && agent == "codex" {
        "codex-worker"
    } else {
        agent
    });
    let xdg = |var: &str, default: &str| {
        user_folder(&home, var)
            .and_then(|base| roomia_platform::fs::canonicalize(base).ok())
            .unwrap_or_else(|| home.join(default))
    };
    // The folders the call writes, and the state folders among them that must be real.
    let mut state = Vec::new();
    let mut real: Vec<(PathBuf, PathBuf)> = Vec::new();
    match (account, agent) {
        // An account's folders are roomia's own: all of them must be real.
        (Some(dir), "opencode") => {
            for sub in ["data", "cache", "state", "config"] {
                real.push((dir.to_owned(), Path::new(sub).join("opencode")));
                state.push(dir.join(sub).join("opencode"));
            }
        }
        (Some(dir), _) => state.push(dir.to_owned()),
        (None, "opencode" | "local") => {
            for (var, default) in [
                ("XDG_DATA_HOME", ".local/share"),
                ("XDG_CACHE_HOME", ".cache"),
                ("XDG_STATE_HOME", ".local/state"),
            ] {
                match user_folder(&home, var) {
                    Some(_) => real.push((xdg(var, default), "opencode".into())),
                    None => real.push((home.clone(), Path::new(default).join("opencode"))),
                }
                state.push(xdg(var, default).join("opencode"));
            }
        }
        (None, "cursor") => {
            for name in [".cursor", ".grok"] {
                real.push((home.clone(), name.into()));
                state.push(home.join(name));
            }
        }
        (None, "copilot") => {
            let dir = user_folder(&home, "COPILOT_HOME");
            if dir.is_none() {
                real.push((home.clone(), ".copilot".into()));
            }
            state.push(dir.unwrap_or_else(|| home.join(".copilot")));
        }
        (None, "devin") => {
            real.push((home.clone(), ".local/share/devin".into()));
            state.push(home.join(".local/share/devin"));
        }
        (None, _) => state.extend(super::native_state(agent, &home)?),
    }
    if agent == "claude" {
        let cache = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .unwrap_or_else(|| home.join(".cache"));
        real.push((cache.clone(), "claude-tmp".into()));
        state.push(cache.join("claude-tmp"));
    }
    for (base, tail) in &real {
        ensure_real(base, tail)?;
    }
    let mut linked = Vec::new();
    if account.is_none() {
        linked.extend(config_folders(cli, &home)?);
    }
    linked.extend(super::linked_state(cli, &state)?);
    if linked.is_empty() {
        return Ok(Vec::new());
    }
    let mut writable: Vec<_> = state
        .iter()
        .filter(|dir| !super::is_linked_global_file(dir))
        .map(|dir| roomia_platform::fs::canonicalize(dir).unwrap_or_else(|_| dir.clone()))
        .collect();
    for dir in [
        room.workspace(),
        room.path().to_path_buf(),
        crate::state::base()?,
    ] {
        writable.push(roomia_platform::fs::canonicalize(&dir).unwrap_or(dir));
    }
    #[cfg(target_os = "linux")]
    let hidden = {
        let (mut mode, mut hide) = crate::call_policy::sandbox_home(room.path())?;
        if !policy.trusted {
            mode = SandboxHome::HideSecrets;
        }
        hide.extend(
            settings
                .agents()
                .filter_map(|name| settings.config_dir(name).map(Path::to_owned)),
        );
        hide.extend(config.hidden_account_dirs.iter().cloned());
        if mode == SandboxHome::Real {
            Vec::new()
        } else {
            let mut agent_dirs = state.clone();
            agent_dirs.extend(linked.iter().map(|found| found.target.clone()));
            let home = super::HomeMounts {
                home: &home,
                mode,
                hide: &hide,
            };
            super::linux::hidden_paths(home, &[], &agent_dirs, cli)?
                .into_keys()
                .collect()
        }
    };
    // Elsewhere `follow` has refused every link.
    #[cfg(not(target_os = "linux"))]
    let hidden: Vec<PathBuf> = Vec::new();
    for found in &linked {
        ensure_protected(found, &writable, &hidden)?;
    }
    #[cfg(target_os = "linux")]
    super::linux::probe(&linked)?;
    Ok(linked
        .iter()
        .map(|found| {
            format!(
                "{} -> {} (read-only for the agent)",
                found.path.display(),
                found.target.display()
            )
        })
        .collect())
}
