use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::Result;

/// The neutral OS layer, re-exported for crates that do not depend on it directly.
pub use roomia_platform as os;

#[cfg(any(target_os = "linux", windows, target_os = "macos", test))]
mod git_config;
#[cfg(target_os = "linux")]
mod git_gate;
#[cfg(target_os = "linux")]
pub(crate) mod keyring;
mod links;
#[cfg(target_os = "linux")]
pub mod linux;
pub use links::inspect as linked_cli_config;

#[cfg(any(windows, target_os = "macos", test))]
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
pub mod roomwrap;

#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code))]
mod console;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod terminal;

#[cfg(windows)]
pub use console::user_terminal;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use terminal::{user_terminal, user_terminal_piped};

/// Elsewhere [`user_terminal`] does not look at standard input, so a pipe changes nothing.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn user_terminal_piped() -> Result<()> {
    user_terminal().map(drop)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub fn user_terminal() -> Result<UserTerminal> {
    anyhow::bail!("verifying an interactive terminal requires Linux, macOS or Windows")
}

/// The terminal [`user_terminal`] verified: where its user types and reads.
pub struct UserTerminal {
    pub input: std::fs::File,
    pub output: Box<dyn std::io::Write>,
}

/// Program names of the agent CLIs; a terminal under one of them is not the user's.
const AGENTS: &[&str] = &[
    "claude",
    "codex",
    "agy",
    "opencode",
    "copilot",
    "gemini",
    "agent",
    "cursor-agent",
    "devin",
];

/// Variables, as `NAME=` prefixes, that mark a process as part of an agent session.
const AGENT_VARS: &[&str] = &[
    "ROOMIA_ROLE=",
    "ROOMIA_LEADER=",
    "CLAUDECODE=",
    "CODEX_THREAD_ID=",
];

/// User configuration to protect even on a writable root. Only the selected account
/// gets a writable bind, with its own inputs protected by `cli_input_mounts`.
pub(crate) const CLI_CONFIG: [&str; 4] = [".claude", ".claude.json", ".codex", ".agents"];

/// Paths below the home that a sandbox hides. Each agent's own state is here too: a call keeps
/// the folders its adapter declares writable and sees no other agent's. A new adapter adds its
/// state folders here, and to [`MOVED_STATE`] when its CLI follows the XDG variables.
pub(crate) const SECRET_PATHS: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".codex",
    ".claude",
    ".claude.json",
    // Where Claude Code keeps the output of its shell commands.
    ".cache/claude-tmp",
    ".gemini",
    ".config/gh",
    ".copilot",
    ".cursor",
    ".config/cursor",
    // Cursor's desktop app, with its own login.
    ".config/Cursor",
    ".grok",
    ".local/share/devin",
    ".config/devin",
    // OpenCode's logins and sessions, prompt history, settings (which can hold provider keys)
    // and cache.
    ".local/share/opencode",
    ".local/state/opencode",
    ".config/opencode",
    ".cache/opencode",
    ".config/roomia/accounts",
    ".config/roomia/worker-logins",
    ".aws",
    ".azure",
    ".config/gcloud",
    ".kube",
    ".docker",
    ".netrc",
    ".git-credentials",
    ".config/git/credentials",
    // The socket of git-credential-cache hands out the logins it holds.
    ".git-credential-cache",
    ".cache/git/credential",
    ".password-store",
    // Package registry logins.
    ".cargo/credentials.toml",
    ".cargo/credentials",
    ".npmrc",
    ".yarnrc.yml",
    ".pypirc",
    ".gem/credentials",
    ".m2/settings.xml",
    ".gradle/gradle.properties",
    ".config/pip/pip.conf",
    ".terraform.d/credentials.tfrc.json",
    ".config/hub",
    ".config/github-copilot",
    ".vault-token",
    ".pgpass",
];

/// Whether a secret path resolved to a device (a dotfile pointed at `/dev/null`): nothing to hide.
pub(crate) fn is_device(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        std::fs::metadata(path).is_ok_and(|meta| {
            meta.file_type().is_char_device() || meta.file_type().is_block_device()
        })
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

/// The agents' state folders under XDG folders the user moved: (variable, folder in it).
const MOVED_STATE: &[(&str, &str)] = &[
    ("XDG_CACHE_HOME", "claude-tmp"),
    ("XDG_CONFIG_HOME", "roomia/worker-logins"),
    ("XDG_CONFIG_HOME", "cursor"),
    ("XDG_CONFIG_HOME", "Cursor"),
    ("XDG_DATA_HOME", "devin"),
    ("XDG_CONFIG_HOME", "devin"),
    ("XDG_DATA_HOME", "opencode"),
    ("XDG_STATE_HOME", "opencode"),
    ("XDG_CONFIG_HOME", "opencode"),
    ("XDG_CACHE_HOME", "opencode"),
];

/// Variables that name an agent's whole state folder: the one of the session roomia runs in, or
/// the main login the user moved.
const STATE_VARS: &[&str] = &[
    "CLAUDE_CONFIG_DIR",
    "CODEX_HOME",
    "COPILOT_HOME",
    "ROOMIA_PRIMARY_CLAUDE_DIR",
    "ROOMIA_PRIMARY_CODEX_DIR",
];

/// Variables that name OpenCode's own config file and folder (they can hold provider keys).
/// OpenCode and `local`, which runs it, read them; every other sandbox hides them.
const OPENCODE_CONFIG_VARS: &[&str] = &["OPENCODE_CONFIG", "OPENCODE_CONFIG_DIR"];

/// Whether `cli` is an agent that runs OpenCode.
fn runs_opencode(cli: Option<&str>) -> bool {
    matches!(cli, Some("opencode" | "local"))
}

/// Secrets outside the home's usual places: Cargo's login under a custom `CARGO_HOME`,
/// git-credential-cache's socket under a custom `XDG_CACHE_HOME`, the agents' state folders
/// the user moved and, unless `cli` runs OpenCode, its custom config.
pub(crate) fn extra_secret_paths(cli: Option<&str>) -> Vec<PathBuf> {
    let opencode_config: &[&str] = if runs_opencode(cli) {
        &[]
    } else {
        OPENCODE_CONFIG_VARS
    };
    [
        ("CARGO_HOME", "credentials.toml"),
        ("CARGO_HOME", "credentials"),
        ("XDG_CACHE_HOME", "git/credential"),
    ]
    .iter()
    .chain(MOVED_STATE)
    .filter_map(|(var, name)| Some(PathBuf::from(std::env::var_os(var)?).join(name)))
    .chain(
        STATE_VARS
            .iter()
            .chain(opencode_config)
            .filter_map(std::env::var_os)
            .map(PathBuf::from),
    )
    .filter(|path| path.is_absolute())
    .collect()
}

/// The absolute folder `var` names when `home` is the user's own home. For any other home (a
/// fixture) the user's variables say nothing.
pub(crate) fn user_folder(home: &Path, var: &str) -> Option<PathBuf> {
    let own = roomia_platform::fs::canonicalize(roomia_platform::dirs::home()?).ok()?;
    let home = roomia_platform::fs::canonicalize(home).ok()?;
    if own != home {
        return None;
    }
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
}

/// The existing folders `names` (variable, folder in it) of a CLI that follows the XDG variables:
/// [`extra_secret_paths`] hides them from every other agent, so its adapter declares them. A link
/// is refused, so it can't widen what is bound, except to a folder of configuration, which the
/// sandbox then keeps read-only (see [`links`]).
pub(crate) fn moved_state(home: &Path, names: &[(&str, &str)]) -> Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    for (var, name) in names {
        let Some(path) = user_folder(home, var).map(|base| base.join(name)) else {
            continue;
        };
        if *var == "XDG_CONFIG_HOME"
            && let Some(linked) = linked_config_folder(&path)?
        {
            dirs.push(linked);
            continue;
        }
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) => anyhow::ensure!(
                metadata.is_dir(),
                "sandbox path must be a directory: {}",
                path.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        }
        dirs.push(roomia_platform::fs::canonicalize(&path)?);
    }
    Ok(dirs)
}

/// Where the configuration folder `path` leads when a link is on the way. Its adapter declares it,
/// so the sandbox shows it, and [`links::config_folders`] has it read-only.
pub(crate) fn linked_config_folder(path: &Path) -> Result<Option<PathBuf>> {
    Ok(links::follow(path, links::Kind::Folder)?.map(|linked| linked.target))
}

/// Every account folder of the user, none of which a test command may see: the room's
/// `config_dir`s and those of all registered accounts, their aliases included.
#[cfg_attr(
    not(any(target_os = "linux", windows, target_os = "macos")),
    allow(dead_code)
)]
fn account_dirs(settings: &crate::route::Settings) -> Vec<PathBuf> {
    settings
        .agents()
        .filter_map(|name| settings.config_dir(name).map(Path::to_owned))
        .chain(
            crate::accounts::all()
                .into_iter()
                .flat_map(|account| account.session_dirs()),
        )
        .collect()
}

/// Bytes of memory the system can give new work without swapping (`MemAvailable`), or `None`
/// where roomia cannot read it. Used by the chair memory admission (comms C12).
pub fn available_memory() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string("/proc/meminfo").ok()?;
        mem_available(&text)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Bytes of RAM in the machine (`MemTotal`), or `None` where roomia cannot read it.
pub fn total_memory() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string("/proc/meminfo").ok()?;
        mem_total(&text)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn mem_total(meminfo: &str) -> Option<u64> {
    let line = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))?;
    let kib = line.trim().strip_suffix("kB")?.trim().parse::<u64>().ok()?;
    kib.checked_mul(1024)
}

/// Resident memory in MB of process `pid` and its descendants, or `None` where roomia cannot
/// read it or the process is gone. Used to learn what a gate command costs (`admission_costs`).
pub fn process_tree_rss_mb(pid: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        linux::process_tree_rss_mb(pid)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

/// Resident memory in MB of the process tree of each of `pids`; a process below several of them
/// counts only for the nearest. A pid whose tree cannot be read is not in the map. Used to learn
/// how much of its reservation a running job already uses (`admission`).
pub fn separate_trees_rss_mb(pids: &[u32]) -> std::collections::BTreeMap<u32, u64> {
    #[cfg(target_os = "linux")]
    {
        linux::separate_trees_rss_mb(pids)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pids;
        std::collections::BTreeMap::new()
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn mem_available(meminfo: &str) -> Option<u64> {
    let line = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))?;
    let kib = line.trim().strip_suffix("kB")?.trim().parse::<u64>().ok()?;
    kib.checked_mul(1024)
}

/// Hand the terminal to an interactive CLI: replace this process with `cmd`, so the CLI gets the
/// terminal's signals directly. Returns only on failure.
pub fn exec(cmd: Command) -> std::io::Error {
    roomia_platform::process::exec_replace(cmd)
}

pub trait Platform {
    fn foreground_pid(&self, pty_leader_pid: u32) -> Option<u32>;
    fn freeze(&self, pid: u32) -> Result<()>;
    fn thaw(&self, pid: u32) -> Result<()>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum SandboxMode {
    Required,
    BestEffort,
    Off,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum SandboxHome {
    #[default]
    HideSecrets,
    Private,
    Real,
}

pub(crate) struct HomeMounts<'a> {
    pub home: &'a Path,
    pub mode: SandboxHome,
    pub hide: &'a [PathBuf],
}

#[cfg(any(target_os = "linux", test, feature = "test-support"))]
pub(crate) fn test_fixture_cache(home: &Path) -> PathBuf {
    home.join(".cache/roomia/test-fixtures")
}

/// Build variables of the toolchains: (marker files, variable, subfolder of the scratch folder).
/// A variable is exported only when one of its marker files is in the checkout. Another
/// language is one more row.
const BUILD_VARS: &[(&[&str], &str, &str)] = &[
    (&["Cargo.toml"], "CARGO_TARGET_DIR", "cargo-target"),
    (&["go.mod"], "GOCACHE", "go-cache"),
    (&["package.json"], "npm_config_cache", "npm-cache"),
    (&["CMakeLists.txt", "Makefile"], "CCACHE_DIR", "ccache"),
];

/// The build variables (and their scratch subfolders) of the toolchains `checkout` uses.
pub(crate) fn build_vars(checkout: &Path) -> Vec<(&'static str, &'static str)> {
    build_vars_in(BUILD_VARS, checkout)
}

fn build_vars_in(
    table: &[(&[&str], &'static str, &'static str)],
    checkout: &Path,
) -> Vec<(&'static str, &'static str)> {
    table
        .iter()
        .filter(|(markers, ..)| markers.iter().any(|marker| checkout.join(marker).is_file()))
        .map(|&(_, var, sub)| (var, sub))
        .collect()
}

/// Program code each CLI keeps in its own state, which user and roomia also run outside the sandbox, so it is bound
/// read-only: Cursor's (Grok Build) `agent` runs `~/.grok/downloads/agent-host-…`; agy keeps shims in `bin`, `builtin`
/// and `plugin_cli_shims`; Copilot imports a newer `pkg/*/index.js` and plugins; Claude its `local` install and
/// `plugins`; OpenCode installs packages and ripgrep and loads every `plugin`/`tool` script. Rows are (CLI, state
/// folder, names): empty state folder means the CLI's own (first writable one, second account included), `*` every
/// writable folder, else the named one. A missing name is not bound; adapters make empty the ones loaded once present
/// (Copilot `pkg`, Devin `plugins_cache`, OpenCode loaders).
const STATE_CODE: &[(&str, &str, &[&str])] = &[
    ("agy", "", &["bin", "builtin", "plugin_cli_shims"]),
    ("claude", "", &["local", "plugins"]),
    ("copilot", "", &["installed-plugins", "pkg"]),
    ("cursor", ".cursor", &["extensions"]),
    (
        "cursor",
        ".grok",
        // Not `agent-host`: it holds the background service's lock and settings, no program, and
        // the CLI must write it to start (#341).
        &["bin", "bundled", "downloads", "runtime", "versions"],
    ),
    ("devin", "devin", &["cli/plugins_cache"]),
    (
        "opencode",
        "*",
        &[
            "bin",
            "node_modules",
            "packages",
            "plugin",
            "plugins",
            "tool",
            "tools",
        ],
    ),
];

/// Folders, in the same form, whose files a running session of the CLI executes or trusts, shared
/// by every run: Claude's shell snapshot, sourced before each Bash command, its session
/// environment, the jobs and service its background service starts, and the editor lock files
/// holding the token of the editor's local server. Linux gives each sandboxed run an empty one of
/// its own; roomwrap can only deny them.
const STATE_PRIVATE: &[(&str, &str, &[&str])] = &[(
    "claude",
    "",
    &["daemon", "ide", "jobs", "session-env", "shell-snapshots"],
)];

/// Folders right below a state folder that hold both the CLI's program and state it writes: (CLI,
/// state folder, name). Devin runs `cli/_versions/current/bin/devin` and keeps its logs in
/// `cli/logs`, so only the entry of `cli` on the way to the program is read-only (#341).
const STATE_MIXED: &[(&str, &str, &str)] = &[("devin", "devin", "cli")];

/// Create each of `names` in `dir` that doesn't exist, as an empty folder: a CLI loads code from
/// it once present, so it must exist for the sandbox to bind it read-only. A link is left for the
/// sandbox to check.
pub(crate) fn make_missing(dir: &Path, names: &[&str]) -> Result<()> {
    for name in names {
        let folder = dir.join(name);
        match std::fs::symlink_metadata(&folder) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&folder)?
            }
            Err(error) => return Err(error.into()),
            Ok(_) => {}
        }
    }
    Ok(())
}

/// A layout the sandbox can't make safe: never run the CLI unsandboxed over it, even best-effort,
/// since the agent may have made it.
#[derive(Debug)]
pub(crate) struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// Whether `error` is a layout that must not run unsandboxed: the CLI's state or a program folder.
fn is_refusal(error: &anyhow::Error) -> bool {
    error.is::<Refused>() || error.is::<program_folders::Refused>()
}

/// Reserve a name even when the user has no configuration there yet. A missing name
/// would let the agent plant a file for the next CLI run. Never open an existing file. A new
/// JSON file holds `{}`, except Claude's older `.config.json`, which stays empty: Claude Code
/// (checked with 2.1.358; check again on upgrades) reads it in place of `.claude.json` whenever it
/// is not empty, or when `.claude.json` is missing (see `adapters::claude::reserve_global_file`).
/// A link is returned for the sandbox to protect, or refused (see [`links`]).
fn reserve_cli_file(path: &Path) -> Result<Option<links::Linked>> {
    use std::io::Write;

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    match roomia_platform::fs::create_private(&mut options).open(path) {
        Ok(mut file) => {
            if path.extension() == Some(OsStr::new("json"))
                && path.file_name() != Some(OsStr::new(".config.json"))
            {
                file.write_all(b"{}\n")?;
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.is_symlink() {
        return links::follow(path, links::Kind::File);
    }
    anyhow::ensure!(
        metadata.is_file(),
        "unsafe CLI configuration: {}",
        path.display()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        anyhow::ensure!(
            metadata.nlink() == 1,
            "linked CLI configuration: {}",
            path.display()
        );
    }
    Ok(None)
}

/// The files and folders of configuration `cli` obeys in its account folder.
pub(crate) fn cli_inputs(cli: Option<&str>) -> (&'static [&'static str], &'static [&'static str]) {
    match cli {
        Some("claude") => (
            &[
                ".claude.json",
                ".config.json",
                ".env",
                ".mcp.json",
                "CLAUDE.md",
                "settings.json",
                "settings.local.json",
            ],
            &["agents", "commands", "hooks", "plugins", "rules", "skills"],
        ),
        Some("codex" | "codex-worker") => (
            &[
                ".env",
                "AGENTS.md",
                "AGENTS.override.md",
                "config.toml",
                "hooks.json",
            ],
            &["agents", "hooks", "rules", "skills"],
        ),
        _ => (&[], &[]),
    }
}

/// The first writable directory is the selected account, including a worker login
/// or a custom config directory. Keep its CLI inputs fixed across calls. Returns what to bind
/// read-only, and the inputs that are links.
fn cli_input_mounts(
    cli: Option<&str>,
    writable: &[PathBuf],
) -> Result<(Vec<PathBuf>, Vec<links::Linked>)> {
    let (files, folders) = cli_inputs(cli);
    let mut mounts = Vec::new();
    let mut linked = Vec::new();
    if files.is_empty() {
        return Ok((mounts, linked));
    }
    if let Some(dir) = writable.first().filter(|dir| dir.is_dir()) {
        let dir = roomia_platform::fs::canonicalize(dir)?;
        for name in files {
            let path = dir.join(name);
            match reserve_cli_file(&path)? {
                Some(link) => linked.push(link),
                None => mounts.push(path),
            }
        }
        make_missing(&dir, folders)?;
        for name in folders {
            let path = dir.join(name);
            let metadata = std::fs::symlink_metadata(&path)?;
            if metadata.is_symlink() {
                linked.extend(links::follow(&path, links::Kind::Folder)?);
                continue;
            }
            anyhow::ensure!(
                metadata.is_dir(),
                "unsafe CLI directory: {}",
                path.display()
            );
            mounts.push(path);
        }
    }
    // Claude's primary account also has a separate global file holding MCP settings.
    if cli == Some("claude") {
        for path in writable
            .iter()
            .filter(|path| path.ends_with(".claude.json"))
        {
            match reserve_cli_file(path)? {
                Some(link) => linked.push(link),
                None => mounts.push(path.clone()),
            }
        }
    }
    ensure_inputs_protected(&linked, writable)?;
    Ok((mounts, linked))
}

/// Whether `path`, one of a CLI's writable ones, is Claude's global file and a link: it is no
/// folder the agent writes, since a linked one is protected.
fn is_linked_global_file(path: &Path) -> bool {
    path.ends_with(".claude.json") && path.is_symlink()
}

/// Refuse a linked input that leads into one of the CLI's `writable` folders. The sandbox checks
/// every writable mount again.
fn ensure_inputs_protected(linked: &[links::Linked], writable: &[PathBuf]) -> Result<()> {
    let folders: Vec<_> = writable
        .iter()
        .filter(|dir| !is_linked_global_file(dir))
        .map(|dir| roomia_platform::fs::canonicalize(dir).unwrap_or_else(|_| dir.clone()))
        .collect();
    linked
        .iter()
        .try_for_each(|found| links::ensure_protected(found, &folders, &[]))
}

/// The configuration that is a link among what [`installed_program_mounts`] protects in
/// `writable`: the inputs and the [`STATE_CODE`] folders. Only reads, for [`links::inspect`].
fn linked_state(cli: Option<&str>, writable: &[PathBuf]) -> Result<Vec<links::Linked>> {
    let (files, folders) = cli_inputs(cli);
    let code_of = if runs_opencode(cli) {
        Some("opencode")
    } else {
        cli
    };
    let mut names = Vec::new();
    for (index, dir) in writable.iter().enumerate() {
        let real = roomia_platform::fs::canonicalize(dir).unwrap_or_else(|_| dir.clone());
        if index == 0 && real.is_dir() {
            names.extend(
                files
                    .iter()
                    .map(|name| (real.join(name), links::Kind::File)),
            );
            names.extend(
                folders
                    .iter()
                    .map(|name| (real.join(name), links::Kind::Folder)),
            );
        }
        if cli == Some("claude") && dir.ends_with(".claude.json") {
            names.push((dir.clone(), links::Kind::File));
        }
        names.extend(
            STATE_CODE
                .iter()
                .filter(|(of, state, _)| {
                    code_of == Some(*of)
                        && match *state {
                            "" => index == 0,
                            "*" => true,
                            name => real.file_name() == Some(OsStr::new(name)),
                        }
                })
                .flat_map(|(_, _, subs)| subs.iter())
                .map(|sub| (real.join(sub), links::Kind::Folder)),
        );
    }
    let mut linked: Vec<links::Linked> = Vec::new();
    for (path, kind) in names {
        // `plugins` is both an input and code of Claude.
        if path.is_symlink() && !linked.iter().any(|found| found.path == path) {
            linked.extend(links::follow(&path, kind)?);
        }
    }
    Ok(linked)
}

/// What a sandbox binds over the CLI's writable state, see [`installed_program_mounts`].
#[derive(Debug, Default, PartialEq)]
pub(crate) struct StateMounts {
    /// Writable folders holding a `read_only` one (Devin's `cli`). Each needs a writable mount of
    /// its own, before the read-only ones: a mount point can't be renamed, while a plain folder
    /// could be moved away with the program in it and another put in its place.
    pub pinned: Vec<PathBuf>,
    pub read_only: Vec<PathBuf>,
    pub private: Vec<PathBuf>,
    /// Configuration reached through links, pinned and bound read-only (see [`links`]).
    pub linked: Vec<links::Linked>,
}

/// Keep code the user and roomia run outside the sandbox out of the agent's reach when it lies
/// in a writable folder: the [`STATE_CODE`] folders, the folder right below a writable folder
/// holding a PATH folder (created empty when missing, so no program of any name can be planted
/// there), and the one holding a file on the way from `program` (looked up in `path`, else this
/// process's PATH) to the file that runs, or that file itself. In a [`STATE_MIXED`] folder it is
/// the entry one level further down. A link at that level is refused: the agent could point it
/// elsewhere. A link to configuration or to a [`STATE_CODE`] folder is protected instead, where
/// [`links`] can.
pub(crate) fn installed_program_mounts(
    cli: Option<&str>,
    program: &OsStr,
    path: Option<&OsStr>,
    writable: &[PathBuf],
) -> Result<StateMounts> {
    let path = path
        .map(OsStr::to_owned)
        .or_else(|| std::env::var_os("PATH"));
    let mut path_dirs: Vec<PathBuf> = path
        .iter()
        .chain(std::env::var_os("PATH").iter())
        .flat_map(std::env::split_paths)
        .filter(|dir| dir.is_absolute())
        .collect();
    path_dirs.sort();
    path_dirs.dedup();
    let found = if Path::new(program).components().count() > 1 {
        Some(PathBuf::from(program))
    } else {
        path.as_deref().and_then(|path| {
            std::env::split_paths(path)
                .filter(|dir| dir.is_absolute())
                .find_map(|dir| roomia_platform::fs::program_in(&dir, program))
        })
    };
    let mut chain = Vec::new();
    let mut next = found;
    while let Some(link) = next.take() {
        if chain.len() > 100 || chain.contains(&link) {
            break;
        }
        next = std::fs::read_link(&link)
            .ok()
            .map(|target| link.parent().unwrap_or(Path::new("/")).join(target));
        chain.push(link);
    }
    let mut mounts = StateMounts::default();
    let (inputs, mut linked) = cli_input_mounts(cli, writable).map_err(refused)?;
    let mut read_only: std::collections::BTreeSet<_> = inputs.into_iter().collect();
    let mut pinned = std::collections::BTreeSet::new();
    let link_refused = |entry: &Path, why: &str| -> Result<()> {
        if std::fs::symlink_metadata(entry).is_ok_and(|meta| meta.is_symlink()) {
            return Err(Refused(format!(
                "{} is a link in a folder the sandboxed agent may write, so the agent could \
                 point it elsewhere ({why}); replace the link with the folder it points to",
                entry.display()
            ))
            .into());
        }
        Ok(())
    };
    // `local` runs OpenCode, so it loads code from the same folders.
    let code_of = if runs_opencode(cli) {
        Some("opencode")
    } else {
        cli
    };
    for (index, dir) in writable.iter().enumerate() {
        let real = roomia_platform::fs::canonicalize(dir).unwrap_or_else(|_| dir.clone());
        let named = |table: &[(&str, &str, &'static [&'static str])]| {
            table
                .iter()
                .filter(|(of, state, _)| {
                    code_of == Some(*of)
                        && match *state {
                            "" => index == 0 && real.is_dir(),
                            "*" => true,
                            name => real.file_name() == Some(OsStr::new(name)),
                        }
                })
                .flat_map(|(_, _, names)| names.iter())
                .map(|sub| real.join(sub))
                .collect::<Vec<_>>()
        };
        for folder in named(STATE_CODE) {
            // One further down (Devin's): the folder it is in must stay in place too.
            let above = folder.parent().filter(|parent| *parent != real);
            if let Some(above) = above {
                link_refused(above, "the CLI runs code from it")?;
            }
            if folder.is_symlink() {
                // `plugins` is both an input and code of Claude.
                if !linked.iter().any(|found| found.path == folder) {
                    let found: Vec<_> = links::follow(&folder, links::Kind::Folder)?
                        .into_iter()
                        .collect();
                    ensure_inputs_protected(&found, writable)?;
                    pinned.extend(above.map(Path::to_path_buf));
                    linked.extend(found);
                }
                continue;
            }
            if folder.exists() {
                pinned.extend(above.map(Path::to_path_buf));
                read_only.insert(folder);
            }
        }
        for folder in named(STATE_PRIVATE) {
            link_refused(&folder, "the CLI acts on what it finds there")?;
            std::fs::create_dir_all(&folder)?;
            mounts.private.push(folder);
        }
        // Each name as written, with its folders' links followed, and wholly resolved.
        let candidates = |name: &Path| {
            let parent = resolved(name.parent().unwrap_or(name))
                .zip(name.file_name())
                .map(|(dir, file)| dir.join(file));
            // `..` taken as written too: a folder roomia makes would change where it leads.
            let lexical = name.components().fold(PathBuf::new(), |mut path, part| {
                match part {
                    std::path::Component::ParentDir => _ = path.pop(),
                    part => path.push(part),
                }
                path
            });
            [Some(name.to_owned()), parent, resolved(name), Some(lexical)]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
        };
        let below = |candidate: &Path| {
            [&real, dir].into_iter().find_map(|base| {
                let rest = candidate.strip_prefix(base).ok()?;
                match rest.components().next() {
                    None | Some(std::path::Component::Normal(_)) => {
                        Some((base.clone(), rest.to_owned()))
                    }
                    // `..` names no folder below this one.
                    Some(_) => None,
                }
            })
        };
        let mixed = |first: &Path| {
            STATE_MIXED.iter().any(|(of, state, name)| {
                cli == Some(*of)
                    && real.file_name() == Some(OsStr::new(state))
                    && first == Path::new(name)
                    && real.join(first).is_dir()
            })
        };
        for (names, is_path) in [(&path_dirs, true), (&chain, false)] {
            for name in names {
                let writable_in_path = || {
                    Refused(format!(
                        "{} is in PATH but the sandboxed agent may write it, so it could plant \
                         a program there; take it out of PATH",
                        name.display()
                    ))
                };
                let why = format!("on the way to {}", name.display());
                for candidate in candidates(name) {
                    let Some((base, rest)) = below(&candidate) else {
                        continue;
                    };
                    let mut parts = rest.components();
                    let Some(first) = parts.next() else {
                        // The writable folder itself: only a CLI's own file may sit there.
                        if is_path {
                            return Err(writable_in_path().into());
                        }
                        continue;
                    };
                    let mut entry = PathBuf::from(first.as_os_str());
                    link_refused(&base.join(&entry), &why)?;
                    if mixed(&entry) {
                        pinned.insert(real.join(&entry));
                        match parts.next() {
                            Some(second @ std::path::Component::Normal(_)) => {
                                entry.push(second);
                                link_refused(&base.join(&entry), &why)?;
                            }
                            None if is_path => return Err(writable_in_path().into()),
                            // The folder itself, or `..` out of it: nothing further down.
                            _ => continue,
                        }
                    }
                    let entry = real.join(entry);
                    if is_path && !entry.exists() {
                        std::fs::create_dir(&entry)?;
                    }
                    if entry.exists() {
                        read_only.insert(entry);
                    }
                }
            }
        }
    }
    mounts.pinned = pinned.into_iter().collect();
    mounts.read_only = read_only.into_iter().collect();
    mounts.linked = linked;
    Ok(mounts)
}

/// `path` with links followed as far as it exists, the rest appended as written: a PATH folder
/// may not exist yet below a link.
fn resolved(path: &Path) -> Option<PathBuf> {
    let mut rest = Vec::new();
    let mut base = path;
    loop {
        if let Ok(real) = roomia_platform::fs::canonicalize(base) {
            return Some(rest.iter().rev().fold(real, |dir, name| dir.join(name)));
        }
        rest.push(base.file_name()?);
        base = base.parent()?;
    }
}

/// Any failure to make the CLI's state safe: the agent may have caused it, so it never falls back
/// to an unsandboxed run.
pub(crate) fn refused(error: anyhow::Error) -> anyhow::Error {
    if error.is::<Refused>() {
        error
    } else {
        Refused(format!("{error:#}")).into()
    }
}

/// [`installed_program_mounts`] for the program `cmd` runs, looked up in its PATH.
pub(crate) fn program_mounts(
    cli: Option<&str>,
    cmd: &Command,
    writable: &[PathBuf],
) -> Result<StateMounts> {
    let path = cmd
        .get_envs()
        .find(|(key, _)| {
            if cfg!(windows) {
                key.eq_ignore_ascii_case("PATH")
            } else {
                *key == "PATH"
            }
        })
        .and_then(|(_, value)| value);
    installed_program_mounts(cli, cmd.get_program(), path, writable).map_err(refused)
}

#[derive(Clone, Copy)]
pub(crate) struct SandboxPolicy<'a> {
    pub routing: &'a Path,
    pub role: Option<&'a crate::roles::Resolved>,
    pub hooks: Option<&'a Path>,
    pub native: bool,
    /// The agent reaches the desktop keyring over a filtered session bus (Linux only).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub keyring: bool,
    /// The CLI whose state the writable folders are, for [`STATE_CODE`].
    pub cli: Option<&'a str>,
}

/// The check that no sandbox can write where roomia runs programs from outside it, shared by
/// bubblewrap (Linux) and roomwrap (Windows, macOS), which take the same options.
#[cfg_attr(
    not(any(target_os = "linux", windows, target_os = "macos")),
    allow(dead_code)
)]
mod program_folders {
    use std::{
        ffi::OsStr,
        fmt,
        path::{Path, PathBuf},
    };

    use anyhow::Result;

    use crate::roles::{EditScope, Resolved};

    /// What a mount option makes of a folder and all below it (`rw`, `ro` or `hidden`).
    pub(super) type Rule = (&'static str, PathBuf);

    /// The sandbox would leave a program folder writable. Unlike a setup failure, this never
    /// makes a `best-effort` call run without the sandbox, where even more is writable.
    #[derive(Debug)]
    pub(super) struct Refused {
        dir: PathBuf,
        writable: PathBuf,
    }

    impl fmt::Display for Refused {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                f,
                "roomia looks in {} for programs it runs outside the sandbox, and {} would be \
                 writable inside it, so a program put there could run outside the sandbox on the \
                 next call; use a room and workspace that don't overlap that folder, or run \
                 roomia from a folder the call can't write",
                self.dir.display(),
                self.writable.display()
            )
        }
    }

    impl std::error::Error for Refused {}

    /// The error for a sandbox that could not be set up before its mounts were known: the refusal
    /// when a writable `workspace` alone calls for it, so that no other failure hides it from a
    /// `best-effort` call, else `error`.
    pub(super) fn refusal_or(
        error: anyhow::Error,
        sandbox: &Path,
        workspace: &Path,
        role: Option<&Resolved>,
    ) -> anyhow::Error {
        if role.is_some_and(|role| role.capabilities.scope() != EditScope::Workspace) {
            return error;
        }
        let workspace = workspace.as_os_str();
        ensure_stay_read_only(sandbox, [OsStr::new("--bind"), workspace, workspace])
            .err()
            .filter(|refusal| refusal.is::<Refused>())
            .unwrap_or(error)
    }

    /// The folders roomia runs programs from outside the sandbox (its own, the sandbox tool's,
    /// Git's and every folder searched for a program or a helper such as `gh`, see
    /// `roomia_platform::programs`) must not be writable from inside: a program put there would
    /// run outside the sandbox on the next call. `args` are the sandbox's options, `sandbox` the
    /// tool that takes them.
    pub(super) fn ensure_stay_read_only<'a>(
        sandbox: &Path,
        args: impl IntoIterator<Item = &'a OsStr>,
    ) -> Result<()> {
        let own = std::env::current_exe()?;
        let git = roomia_platform::programs::git_path();
        let beside = [Some(own.as_path()), Some(sandbox), git.as_deref()]
            .into_iter()
            .flatten()
            .filter_map(|program| program.parent().map(Path::to_path_buf));
        let home = roomia_platform::dirs::home()
            .and_then(|home| roomia_platform::fs::canonicalize(home).ok());
        let rules = mount_rules(args);
        // The helper folders include every install folder.
        for dir in beside.chain(roomia_platform::programs::helper_dirs()) {
            ensure_folder(&dir, home.as_deref(), &rules)?;
        }
        Ok(())
    }

    /// Refuse a program folder that is in a writable folder or holds one (programs also load
    /// files from the folders below their own). One that doesn't exist yet counts by the nearest
    /// folder above it, where it could be made, and a link also by the folder it is in, where it
    /// could be pointed elsewhere.
    pub(super) fn ensure_folder(dir: &Path, home: Option<&Path>, rules: &[Rule]) -> Result<()> {
        let nearest = dir
            .ancestors()
            .find_map(|dir| roomia_platform::fs::canonicalize(dir).ok());
        let links = dir
            .ancestors()
            .filter(|path| path.is_symlink())
            .filter_map(|link| roomia_platform::fs::canonicalize(link.parent()?).ok());
        let around = nearest
            .into_iter()
            .chain(links)
            .find_map(|folder| writable_at(rules, &folder));
        // A program dropped straight in the home (or above it) doesn't make every project there
        // part of a program folder.
        let inside = || {
            let real = roomia_platform::fs::canonicalize(dir)
                .ok()
                .filter(|real| home.is_none_or(|home| !home.starts_with(real)))?;
            rules
                .iter()
                .filter(|(_, target)| target.starts_with(&real))
                .find_map(|(_, target)| writable_at(rules, target))
        };
        if let Some(target) = around.or_else(inside) {
            return Err(Refused {
                dir: dir.to_path_buf(),
                writable: target.to_path_buf(),
            }
            .into());
        }
        Ok(())
    }

    /// The writable folder that makes `path` writable, if one does. As in bwrap, the last option
    /// that covers a path decides.
    fn writable_at<'a>(rules: &'a [Rule], path: &Path) -> Option<&'a Path> {
        rules
            .iter()
            .rfind(|(_, target)| path.starts_with(target))
            .filter(|(rule, _)| *rule == "rw")
            .map(|(_, target)| target.as_path())
    }

    /// The mounts in `args`, in order, by their real paths.
    ///
    /// A writable `/` is left out. Only the Linux sandbox of a provider that brings its own
    /// sandbox has one (`linux::sandbox_root`), every other mount of `/` being refused, and
    /// counting it would refuse all those calls.
    pub(super) fn mount_rules<'a>(args: impl IntoIterator<Item = &'a OsStr>) -> Vec<Rule> {
        let mut rules = Vec::new();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            let (rule, target) = match arg.to_str() {
                Some("--bind" | "--dev-bind") => ("rw", args.nth(1)),
                Some("--ro-bind") => ("ro", args.nth(1)),
                Some("--tmpfs" | "--dev" | "--proc") => ("hidden", args.next()),
                Some("--profile" | "--chdir" | "--perms" | "--size") => {
                    args.next();
                    continue;
                }
                _ => continue,
            };
            let Some(target) = target.map(Path::new) else {
                break;
            };
            if rule == "rw" && target.parent().is_none() {
                continue;
            }
            let real = roomia_platform::fs::canonicalize(target);
            rules.push((rule, real.unwrap_or_else(|_| target.to_path_buf())));
        }
        rules
    }
}

/// A role that is not a plain workspace editor with network and room writes always gets the
/// required sandbox.
pub(crate) fn effective_sandbox_mode(
    role: Option<&crate::roles::Resolved>,
    mode: SandboxMode,
) -> SandboxMode {
    if role.is_some_and(|role| {
        role.capabilities.scope() != crate::roles::EditScope::Workspace
            || !role.capabilities.network
            || !role.capabilities.room_writes
    }) {
        SandboxMode::Required
    } else {
        mode
    }
}

pub(crate) fn sandbox(
    cmd: Command,
    room: &Path,
    workspace: &Path,
    policy: SandboxPolicy<'_>,
    mode: SandboxMode,
    home: HomeMounts<'_>,
    writable_dirs: impl FnOnce() -> Result<Vec<PathBuf>>,
) -> Result<Command> {
    let mode = effective_sandbox_mode(policy.role, mode);
    if mode == SandboxMode::Off {
        return Ok(cmd);
    }
    #[cfg(target_os = "linux")]
    let result = linux::prepare_sandbox(room, workspace, policy, home, &cmd, writable_dirs)
        .map(|wrap| -> Box<dyn FnOnce(Command) -> Command> { Box::new(wrap) });
    #[cfg(any(windows, target_os = "macos"))]
    let result = roomwrap::prepare_sandbox(room, workspace, policy, home, &cmd, writable_dirs)
        .map(|wrap| -> Box<dyn FnOnce(Command) -> Command> { Box::new(wrap) });
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    let result: Result<Box<dyn FnOnce(Command) -> Command>> = {
        let _ = (room, workspace, policy, home, writable_dirs);
        Err(anyhow::anyhow!(
            "the OpenCode sandbox requires Linux, Windows or macOS"
        ))
    };
    let best_effort = mode == SandboxMode::BestEffort;
    match result {
        Ok(wrap) => Ok(wrap(cmd)),
        Err(error) if best_effort && !is_refusal(&error) => Ok(cmd),
        Err(error) if policy.native => Err(error.context("provider role sandbox unavailable")),
        Err(error) => Err(error.context("OpenCode sandbox unavailable")),
    }
}

/// The home mode `room.toml` sets and what a call of `agent` hides beyond [`SECRET_PATHS`]:
/// `[sandbox] hide` and the account folders.
pub(crate) fn call_hidden(
    room: &Path,
    settings: &crate::route::Settings,
    agent: &str,
    config: &crate::adapter::Config,
) -> Result<(SandboxHome, Vec<PathBuf>)> {
    let (mode, mut hide) = crate::call_policy::sandbox_home(room)?;
    hide.extend(settings.config_dirs());
    hide.extend(config.hidden_account_dirs.iter().cloned());
    if config.worker_login().is_some() && agent == "codex" {
        // Codex reads the user's own skills from here, whatever its home folder is.
        hide.push(".agents/skills".into());
    }
    Ok((mode, hide))
}

/// Refuse a room or workspace under a path the sandbox of this call hides, for the preflight.
/// The called agent's own state is no exception: its adapter may mount over it. Only a required
/// sandbox counts.
pub fn refuse_hidden_project(
    room: &crate::room::Room,
    agent: &str,
    config: &crate::adapter::Config,
    role: Option<&str>,
) -> Result<()> {
    let settings = crate::route::Settings::load(room.path())?;
    let policy = crate::roles::Policy::load(room)?;
    let restricted = role
        .and_then(|role| policy.capabilities(role).ok())
        .is_some_and(|capabilities| {
            capabilities.scope() != crate::roles::EditScope::Workspace || !capabilities.network
        });
    if !restricted
        && settings.sandbox_mode(config.agent(agent), policy.trusted) != SandboxMode::Required
    {
        return Ok(());
    }
    let (mut mode, hide) = call_hidden(room.path(), &settings, agent, config)?;
    if !policy.trusted {
        mode = SandboxHome::HideSecrets;
    }
    // A home that does not resolve hides nothing here; the sandbox reports it when it starts.
    if mode == SandboxHome::Real || roomia_platform::fs::canonicalize(&config.home).is_err() {
        return Ok(());
    }
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    {
        let cli = Some(if config.worker_login().is_some() && agent == "codex" {
            "codex-worker"
        } else {
            agent
        });
        let workspace = room.workspace();
        let required = [workspace.as_path(), room.path()];
        let home = HomeMounts {
            home: &config.home,
            mode,
            hide: &hide,
        };
        #[cfg(target_os = "linux")]
        linux::hidden_paths(home, &required, &[], cli)?;
        #[cfg(any(windows, target_os = "macos"))]
        roomwrap::hidden_paths(&home, &required, &[], cli)?;
    }
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    let _ = hide;
    Ok(())
}

/// Prepare the platform sandbox for all test commands in an integration checkout.
pub(crate) fn test_sandbox(
    room: &crate::room::Room,
    checkout: &Path,
) -> Result<impl Fn(Command) -> Command> {
    #[cfg(target_os = "linux")]
    {
        use anyhow::Context;

        let home = std::env::var_os("HOME").context("no home directory for the test sandbox")?;
        let (mode, mut hide) = crate::call_policy::sandbox_home(room.path())?;
        hide.extend(account_dirs(&crate::route::Settings::load(room.path())?));
        linux::prepare_test_sandbox(
            checkout,
            HomeMounts {
                home: Path::new(&home),
                mode,
                hide: &hide,
            },
        )
    }
    #[cfg(any(windows, target_os = "macos"))]
    {
        use anyhow::Context;

        let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .or_else(|| std::env::var_os("HOME"))
            .context("no home directory for the test sandbox")?;
        let (mode, mut hide) = crate::call_policy::sandbox_home(room.path())?;
        hide.extend(account_dirs(&crate::route::Settings::load(room.path())?));
        roomwrap::prepare_test_sandbox(
            checkout,
            HomeMounts {
                home: Path::new(&home),
                mode,
                hide: &hide,
            },
        )
    }
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    {
        let _ = (room, checkout);
        Err::<fn(Command) -> Command, _>(anyhow::anyhow!(
            "the test sandbox requires Linux, Windows or macOS"
        ))
    }
}

/// The primary account's state for a call without its own config dir; the leader session's
/// `CLAUDE_CONFIG_DIR` or `CODEX_HOME` never decides it.
pub(crate) fn native_state(agent: &str, home: &Path) -> Result<Vec<PathBuf>> {
    use std::io;
    let primary =
        |default: &str| crate::quota::primary_dir(agent).unwrap_or_else(|| home.join(default));
    let paths = match agent {
        "codex" => vec![primary(".codex")],
        "claude" => vec![primary(".claude"), home.join(".claude.json")],
        "agy" => vec![home.join(".gemini/antigravity-cli")],
        _ => Vec::new(),
    };
    paths
        .into_iter()
        .map(|path| {
            // Claude's global file, when a link, stays as named for the sandbox to protect it.
            let global = cfg!(target_os = "linux")
                && path.file_name() == Some(OsStr::new(".claude.json"))
                && path.is_symlink();
            (path, global)
        })
        .filter_map(
            |(path, global)| match roomia_platform::fs::canonicalize(&path) {
                _ if global => Some(
                    roomia_platform::fs::canonicalize(home)
                        .map(|home| home.join(".claude.json"))
                        .map_err(Into::into),
                ),
                Ok(path) => Some(Ok(path)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => Some(Err(error.into())),
            },
        )
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn cli_inputs_are_reserved_without_changing_existing_config() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let account = roomia_platform::fs::canonicalize(fixture.path())?;
        let config = account.join("config.toml");
        std::fs::write(&config, "model = 'fixture'")?;
        for cli in ["codex", "codex-worker"] {
            let mounts = program_mounts(
                Some(cli),
                &Command::new("codex"),
                std::slice::from_ref(&account),
            )?;
            for name in [
                ".env",
                "AGENTS.md",
                "AGENTS.override.md",
                "config.toml",
                "hooks.json",
                "hooks",
                "rules",
                "skills",
            ] {
                let path = account.join(name);
                assert!(path.exists() && mounts.read_only.contains(&path), "{name}");
            }
            assert!(!mounts.read_only.contains(&account.join("sessions")));
            assert_eq!(std::fs::read_to_string(&config)?, "model = 'fixture'");
        }
        // A user's own `.config.json` stays as it is, read-only.
        let claude = account.join("claude");
        std::fs::create_dir(&claude)?;
        let older = claude.join(".config.json");
        std::fs::write(&older, "{\"theme\":\"dark\"}")?;
        let mounts = program_mounts(
            Some("claude"),
            &Command::new("claude"),
            std::slice::from_ref(&claude),
        )?;
        assert!(mounts.read_only.contains(&older));
        assert_eq!(std::fs::read_to_string(&older)?, "{\"theme\":\"dark\"}");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn linked_cli_inputs_refuse_the_sandbox() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let account = fixture.path().join("account");
        std::fs::create_dir(&account)?;
        let outside = fixture.path().join("outside");
        std::fs::write(&outside, "fixture")?;
        let mounts = |cli| {
            program_mounts(
                Some(cli),
                &Command::new(cli),
                std::slice::from_ref(&account),
            )
        };
        std::fs::hard_link(&outside, account.join("config.toml"))?;
        assert!(mounts("codex").unwrap_err().is::<Refused>());
        std::os::unix::fs::symlink(&outside, account.join("settings.json"))?;
        assert!(mounts("claude").unwrap_err().is::<Refused>());
        assert_eq!(std::fs::read_to_string(outside)?, "fixture");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn links_the_sandbox_can_protect_are_accepted() -> Result<()> {
        use std::{fs, os::unix::fs::symlink};

        let fixture = tempfile::tempdir()?;
        let root = roomia_platform::fs::canonicalize(fixture.path())?;
        let (account, dots) = (root.join("account"), root.join("dotfiles"));
        let (skills, plugins) = (dots.join("skills"), dots.join("plugins"));
        for dir in [&account, &skills, &plugins] {
            fs::create_dir_all(dir)?;
        }
        let settings = dots.join("settings.json");
        fs::write(&settings, "{}")?;
        symlink(&settings, account.join("settings.json"))?;
        symlink("../dotfiles/skills", account.join("skills"))?;
        symlink(&plugins, account.join("plugins"))?;
        let mounts = program_mounts(
            Some("claude"),
            &Command::new("claude"),
            std::slice::from_ref(&account),
        )?;
        let mut linked: Vec<_> = mounts
            .linked
            .iter()
            .map(|found| (found.path.clone(), found.target.clone()))
            .collect();
        linked.sort();
        assert_eq!(
            linked,
            [
                (account.join("plugins"), plugins),
                (account.join("settings.json"), settings),
                (account.join("skills"), skills),
            ]
        );
        for (path, _) in &linked {
            assert!(!mounts.read_only.contains(path), "{}", path.display());
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn links_the_sandbox_cannot_protect_name_the_path_and_the_fix() -> Result<()> {
        use std::{fs, os::unix::fs::symlink};

        let fixture = tempfile::tempdir()?;
        let root = roomia_platform::fs::canonicalize(fixture.path())?;
        let folder = root.join("folder");
        fs::create_dir(&folder)?;
        let hard = root.join("hard.json");
        fs::write(&hard, "{}")?;
        fs::hard_link(&hard, root.join("other-name.json"))?;
        for (case, name, target) in [
            ("broken", "settings.json", root.join("missing.json")),
            ("kind", "settings.json", folder.clone()),
            ("hard", "settings.json", hard),
            // Into the account folder, which the agent writes.
            ("inside", "settings.json", root.join("inside/own.json")),
            ("around", "skills", root.clone()),
        ] {
            let account = root.join(case);
            fs::create_dir(&account)?;
            if case == "inside" {
                fs::write(account.join("own.json"), "{}")?;
            }
            let link = account.join(name);
            symlink(&target, &link)?;
            let error = program_mounts(
                Some("claude"),
                &Command::new("claude"),
                std::slice::from_ref(&account),
            )
            .unwrap_err();
            assert!(error.is::<Refused>(), "{case}");
            let text = error.to_string();
            assert!(
                text.contains(&format!("{} is a symbolic link", link.display()))
                    && text.contains("replace the link with the real"),
                "{case}: {text}"
            );
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_linked_config_folder_is_accepted_and_a_linked_state_folder_refused() -> Result<()> {
        use std::{fs, os::unix::fs::symlink};

        let fixture = tempfile::tempdir()?;
        let home = roomia_platform::fs::canonicalize(fixture.path())?;
        let config = home.join("dotfiles/opencode");
        fs::create_dir_all(&config)?;
        fs::create_dir(home.join(".config"))?;
        symlink(&config, home.join(".config/opencode"))?;
        let dirs = crate::adapters::opencode::state_dirs(&home)?;
        assert!(dirs.contains(&config) && config.join("plugins").is_dir());
        let linked = links::config_folders(Some("opencode"), &home)?;
        assert_eq!(linked.len(), 1);
        assert_eq!(linked[0].target, config);
        assert!(links::config_folders(Some("codex"), &home)?.is_empty());

        let data = home.join(".local/share/opencode");
        // A config folder linked into the CLI's own state can't be read-only.
        let link = home.join(".config/opencode");
        fs::remove_file(&link)?;
        symlink(home.join(".local/share/opencode"), &link)?;
        assert!(links::config_folders(Some("opencode"), &home).is_err());

        fs::remove_dir_all(&data)?;
        symlink(home.join("dotfiles"), &data)?;
        assert!(crate::adapters::opencode::state_dirs(&home).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_cli_installed_in_its_writable_state_is_bound_read_only() -> Result<()> {
        use std::{fs, os::unix::fs::symlink};
        let root = tempfile::tempdir()?;
        let root = roomia_platform::fs::canonicalize(root.path())?;
        let (bin, grok) = (root.join("bin"), root.join(".grok"));
        // `agent-host` holds only the background service's lock and settings (#341).
        for dir in ["versions/1", "sessions", "agent-host"] {
            fs::create_dir_all(grok.join(dir))?;
        }
        fs::create_dir(&bin)?;
        let writable = std::slice::from_ref(&grok);
        let mounts = |program: &OsStr, path: &OsStr| {
            installed_program_mounts(Some("cursor"), program, Some(path), writable)
                .map(|m| m.read_only)
        };
        let refused = |result: Result<Vec<PathBuf>>| result.is_err_and(|e| e.is::<Refused>());
        let path = bin.as_os_str();
        // The CLI's code folders by name, its state left writable, even with no CLI found.
        assert_eq!(mounts(OsStr::new("agent"), path)?, [grok.join("versions")]);
        // PATH's `agent` -> ~/.grok/odd/agent-host: a layout the names don't cover.
        fs::create_dir(grok.join("odd"))?;
        let real = grok.join("odd/agent-host");
        fs::write(&real, "")?;
        crate::make_test_program(&real)?;
        symlink(&real, bin.join("agent"))?;
        let both = [grok.join("odd"), grok.join("versions")];
        assert_eq!(mounts(OsStr::new("agent"), path)?, both);
        // A program right in the writable folder is bound itself.
        let direct = grok.join("direct");
        fs::write(&direct, "")?;
        assert!(mounts(direct.as_os_str(), path)?.contains(&direct));
        // A link in the writable folder on the way, or as a code folder, could be pointed
        // elsewhere: refused, even for a best-effort sandbox.
        symlink(grok.join("odd"), grok.join("current"))?;
        fs::remove_file(bin.join("agent"))?;
        symlink(grok.join("current/agent-host"), bin.join("agent"))?;
        assert!(refused(mounts(OsStr::new("agent"), path)));
        fs::remove_file(bin.join("agent"))?;
        symlink(grok.join("sessions"), grok.join("runtime"))?;
        assert!(refused(mounts(OsStr::new("agent"), path)));
        fs::remove_file(grok.join("runtime"))?;
        // A PATH folder in the writable folder, also through a link from outside, and also
        // before it exists: no program of any name may be planted there.
        let joined = |dirs: &[PathBuf]| std::env::join_paths(dirs).unwrap();
        let tools = grok.join("tools/bin");
        assert!(!tools.exists());
        let path = joined(&[bin.clone(), tools]);
        assert!(mounts(OsStr::new("agent"), &path)?.contains(&grok.join("tools")));
        assert!(grok.join("tools").is_dir());
        symlink(grok.join("odd"), root.join("bin2"))?;
        let path = joined(&[root.join("bin2")]);
        assert!(mounts(OsStr::new("agent"), &path)?.contains(&grok.join("odd")));
        // The writable folder itself in PATH can't be protected: refused.
        assert!(refused(mounts(
            OsStr::new("agent"),
            &joined(std::slice::from_ref(&grok))
        )));
        // A PATH folder below a link, not made yet: bound by where it would be.
        let path = joined(&[root.join("bin2/later/bin")]);
        assert!(mounts(OsStr::new("agent"), &path)?.contains(&grok.join("odd")));
        // `..` names no folder below the writable one.
        let up = joined(&[grok.join("../bin")]);
        assert!(
            !mounts(OsStr::new("agent"), &up)?
                .iter()
                .any(|dir| !dir.starts_with(&grok))
        );
        // A `..` past a folder roomia makes leads where it says.
        let back = joined(&[grok.join("made/../sessions")]);
        assert!(mounts(OsStr::new("agent"), &back)?.contains(&grok.join("sessions")));
        // Claude's own folder missing: its names go nowhere else, not into its file.
        let file = root.join(".claude.json");
        fs::write(&file, "{}")?;
        let state = installed_program_mounts(
            Some("claude"),
            OsStr::new("claude"),
            Some(bin.as_os_str()),
            &[file],
        )?;
        assert_eq!(
            state,
            StateMounts {
                read_only: vec![root.join(".claude.json")],
                ..StateMounts::default()
            }
        );
        // Claude's shell snapshots and the like are its own per sandboxed run, in whatever folder
        // its account keeps (a second account's `claude2`), and its plugins are read-only.
        let claude = root.join("claude2");
        fs::create_dir_all(claude.join("plugins"))?;
        let state = installed_program_mounts(
            Some("claude"),
            OsStr::new("claude"),
            Some(bin.as_os_str()),
            &[claude.clone(), grok.clone()],
        )?;
        assert!(state.read_only.contains(&claude.join("plugins")));
        for name in [
            ".claude.json",
            ".config.json",
            ".env",
            ".mcp.json",
            "CLAUDE.md",
            "agents",
            "commands",
            "hooks",
            "rules",
            "settings.json",
            "settings.local.json",
            "skills",
        ] {
            let path = claude.join(name);
            assert!(path.exists() && state.read_only.contains(&path), "{name}");
        }
        // Empty, so Claude keeps reading `.claude.json`.
        assert_eq!(fs::metadata(claude.join(".config.json"))?.len(), 0);
        assert!(!state.read_only.contains(&claude.join("sessions")));
        assert!(!state.read_only.contains(&grok.join("skills")));
        assert_eq!(state.private.len(), 5);
        assert!(
            state
                .private
                .iter()
                .all(|dir| dir.starts_with(&claude) && dir.is_dir())
        );
        // Another CLI's names, or no CLI: only what PATH and the program need.
        for cli in [None, Some("copilot")] {
            let other = installed_program_mounts(
                cli,
                OsStr::new("agent"),
                Some(bin.as_os_str()),
                std::slice::from_ref(&grok),
            )?;
            assert_eq!(other, StateMounts::default());
        }
        Ok(())
    }

    /// #341: Devin's program sits in `cli`, beside the logs it writes there.
    #[cfg(unix)]
    #[test]
    fn devins_program_is_read_only_and_its_state_beside_it_is_not() -> Result<()> {
        use std::{fs, os::unix::fs::symlink};
        let root = tempfile::tempdir()?;
        let root = roomia_platform::fs::canonicalize(root.path())?;
        let (bin, devin) = (root.join("bin"), root.join("devin"));
        let cli = devin.join("cli");
        let (versions, plugins) = (cli.join("_versions"), cli.join("plugins_cache"));
        for dir in [&bin, &versions.join("1/bin"), &plugins, &cli.join("logs")] {
            fs::create_dir_all(dir)?;
        }
        let real = versions.join("1/bin/devin");
        fs::write(&real, "")?;
        crate::make_test_program(&real)?;
        symlink("1", versions.join("current"))?;
        symlink(versions.join("current/bin/devin"), bin.join("devin"))?;
        let mounts = |path: &OsStr| {
            installed_program_mounts(
                Some("devin"),
                OsStr::new("devin"),
                Some(path),
                std::slice::from_ref(&devin),
            )
        };
        let expected = StateMounts {
            pinned: vec![cli.clone()],
            read_only: vec![versions.clone(), plugins.clone()],
            private: Vec::new(),
            linked: Vec::new(),
        };
        assert_eq!(mounts(bin.as_os_str())?, expected);
        // Installed elsewhere, `cli` is still kept in place for the plugins in it.
        let elsewhere = mounts(root.as_os_str())?;
        assert_eq!(elsewhere.pinned, expected.pinned);
        assert_eq!(elsewhere.read_only, [plugins]);
        // The program's own folder in PATH adds nothing; `cli` itself there can't be protected.
        let path = std::env::join_paths([&bin, &versions.join("current/bin")])?;
        assert_eq!(mounts(&path)?, expected);
        let path = std::env::join_paths([&bin, &cli])?;
        assert!(mounts(&path).is_err_and(|error| error.is::<Refused>()));
        // A link in the writable `cli` on the way to the program could be pointed elsewhere.
        symlink("_versions/1", cli.join("current"))?;
        fs::remove_file(bin.join("devin"))?;
        symlink(cli.join("current/bin/devin"), bin.join("devin"))?;
        assert!(mounts(bin.as_os_str()).is_err_and(|error| error.is::<Refused>()));
        Ok(())
    }

    #[test]
    fn build_vars_follow_the_marker_files_of_the_checkout() -> Result<()> {
        let dir = tempfile::tempdir()?;
        assert!(build_vars(dir.path()).is_empty());
        for (marker, var, sub) in [
            ("Cargo.toml", "CARGO_TARGET_DIR", "cargo-target"),
            ("go.mod", "GOCACHE", "go-cache"),
            ("package.json", "npm_config_cache", "npm-cache"),
            ("CMakeLists.txt", "CCACHE_DIR", "ccache"),
            ("Makefile", "CCACHE_DIR", "ccache"),
        ] {
            let checkout = tempfile::tempdir()?;
            std::fs::write(checkout.path().join(marker), "")?;
            assert_eq!(build_vars(checkout.path()), [(var, sub)], "{marker}");
        }
        let both = tempfile::tempdir()?;
        for marker in ["Cargo.toml", "package.json", "Makefile", "CMakeLists.txt"] {
            std::fs::write(both.path().join(marker), "")?;
        }
        let vars: Vec<_> = build_vars(both.path())
            .iter()
            .map(|(var, _)| *var)
            .collect();
        assert_eq!(vars, ["CARGO_TARGET_DIR", "npm_config_cache", "CCACHE_DIR"]);
        // A directory named like a marker is not one.
        let folder = tempfile::tempdir()?;
        std::fs::create_dir(folder.path().join("Cargo.toml"))?;
        assert!(build_vars(folder.path()).is_empty());
        // Another language is one more row.
        let table: &[(&[&str], &'static str, &'static str)] = &[
            (&["Cargo.toml"], "X", "x"),
            (&["mix.exs"], "MIX_BUILD_PATH", "mix"),
        ];
        std::fs::write(folder.path().join("mix.exs"), "")?;
        assert_eq!(
            build_vars_in(table, folder.path()),
            [("MIX_BUILD_PATH", "mix")]
        );
        Ok(())
    }

    use super::*;
    use crate::adapters::{claude, copilot, cursor, devin, opencode};

    /// Each agent's state folders below the home.
    const AGENT_STATE: &[(&str, &[&str])] = &[
        ("agy", &[".gemini/antigravity-cli"]),
        ("claude", &[".claude", ".cache/claude-tmp"]),
        ("codex", &[".codex"]),
        ("copilot", &[".copilot"]),
        ("cursor", &[".cursor", ".grok", ".config/cursor"]),
        ("devin", &[".local/share/devin", ".config/devin"]),
        (
            "opencode",
            &[
                ".local/share/opencode",
                ".local/state/opencode",
                ".config/opencode",
                ".cache/opencode",
            ],
        ),
    ];

    /// The mounts of roomwrap's sandbox and, on Linux, bubblewrap's: a call's with its `writable`
    /// folders, or a test command's without.
    fn plans(
        home: &Path,
        hide: &[PathBuf],
        writable: Option<&[PathBuf]>,
    ) -> Result<Vec<Vec<program_folders::Rule>>> {
        plans_for(None, home, hide, writable)
    }

    /// [`plans`] for a call of `cli`.
    fn plans_for(
        cli: Option<&str>,
        home: &Path,
        hide: &[PathBuf],
        writable: Option<&[PathBuf]>,
    ) -> Result<Vec<Vec<program_folders::Rule>>> {
        plans_in(SandboxHome::HideSecrets, cli, home, hide, writable)
    }

    /// [`plans_for`] with the sandbox home policy `mode`.
    fn plans_in(
        mode: SandboxHome,
        cli: Option<&str>,
        home: &Path,
        hide: &[PathBuf],
        writable: Option<&[PathBuf]>,
    ) -> Result<Vec<Vec<program_folders::Rule>>> {
        let (room, workspace) = (home.join("room"), home.join("project"));
        let routing = room.join("routing.toml");
        let policy = SandboxPolicy {
            routing: &routing,
            role: None,
            hooks: None,
            native: false,
            keyring: false,
            cli,
        };
        let mounts = || HomeMounts { home, mode, hide };
        let wrapped = match writable {
            Some(dirs) => roomwrap::sandbox_args(&room, &workspace, policy, mounts(), dirs)?,
            None => roomwrap::test_sandbox_args(&workspace, mounts())?,
        };
        let options = wrapped.args.iter().map(std::ffi::OsString::as_os_str);
        #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
        let mut plans = vec![program_folders::mount_rules(options)];
        #[cfg(target_os = "linux")]
        {
            let command = match writable {
                Some(dirs) => linux::sandbox_command(&room, &workspace, policy, mounts(), dirs)?,
                None => linux::test_sandbox_command(&workspace, mounts())?,
            };
            plans.push(program_folders::mount_rules(command.get_args()));
        }
        Ok(plans)
    }

    /// Every plan makes `expected` (`rw`, `ro` or `hidden`) of a file in `dir`.
    fn assert_rule(plans: &[Vec<program_folders::Rule>], dir: &Path, expected: &str, who: &str) {
        let file = dir.join("file");
        for rules in plans {
            let rule = rules
                .iter()
                .rfind(|(_, target)| file.starts_with(target))
                .map(|(rule, _)| *rule);
            assert_eq!(rule, Some(expected), "{who}: {}", dir.display());
        }
    }

    #[test]
    fn an_agent_sees_its_own_state_and_no_other_agents() -> Result<()> {
        let fixture = crate::sandbox_fixture_dir()?;
        let home = roomia_platform::fs::canonicalize(fixture.path())?;
        let listed = |agent: &str| -> Vec<PathBuf> {
            let row = AGENT_STATE.iter().find(|(name, _)| *name == agent);
            let (_, dirs) = row.expect("a listed agent");
            dirs.iter().map(|dir| home.join(dir)).collect()
        };
        for dir in ["room", "project"] {
            std::fs::create_dir(home.join(dir))?;
        }
        for (agent, _) in AGENT_STATE {
            for dir in listed(agent) {
                std::fs::create_dir_all(dir)?;
            }
        }
        for agent in [
            "agy", "claude", "codex", "copilot", "cursor", "devin", "opencode", "local",
        ] {
            // The `local` agent runs through OpenCode.
            let owner = if agent == "local" { "opencode" } else { agent };
            let state = match agent {
                "agy" => native_state(agent, &home)?,
                "copilot" => copilot::state_dirs(&home)?,
                "cursor" => cursor::state_dirs(&home)?,
                "devin" => devin::state_dirs(&home)?,
                "opencode" | "local" => opencode::state_dirs(&home)?,
                // Claude's and Codex's adapters ask for the real home's login.
                _ => listed(agent),
            };
            let plans = plans(&home, &[], Some(&state))?;
            for (name, _) in AGENT_STATE {
                let expected = if *name == owner { "rw" } else { "hidden" };
                for dir in listed(name) {
                    assert_rule(&plans, &dir, expected, agent);
                }
            }
        }
        let tests = plans(&home, &[], None)?;
        for (name, _) in AGENT_STATE {
            for dir in listed(name) {
                assert_rule(&tests, &dir, "hidden", "a test command");
            }
        }
        assert_rule(&tests, &home.join("project"), "rw", "a test command");
        Ok(())
    }

    /// #292: written out, not read from [`SECRET_PATHS`], so dropping an entry there fails here.
    #[test]
    fn every_secret_path_is_hidden_from_calls_and_test_commands() -> Result<()> {
        const EXPECTED: &[&str] = &[
            ".ssh",
            ".gnupg",
            ".codex",
            ".claude",
            ".claude.json",
            ".cache/claude-tmp",
            ".gemini",
            ".config/gh",
            ".copilot",
            ".cursor",
            ".config/cursor",
            ".config/Cursor",
            ".grok",
            ".local/share/devin",
            ".config/devin",
            ".local/share/opencode",
            ".local/state/opencode",
            ".config/opencode",
            ".cache/opencode",
            ".config/roomia/accounts",
            ".config/roomia/worker-logins",
            ".aws",
            ".azure",
            ".config/gcloud",
            ".kube",
            ".docker",
            ".netrc",
            ".git-credentials",
            ".config/git/credentials",
            ".git-credential-cache",
            ".cache/git/credential",
            ".password-store",
            ".cargo/credentials.toml",
            ".cargo/credentials",
            ".npmrc",
            ".yarnrc.yml",
            ".pypirc",
            ".gem/credentials",
            ".m2/settings.xml",
            ".gradle/gradle.properties",
            ".config/pip/pip.conf",
            ".terraform.d/credentials.tfrc.json",
            ".config/hub",
            ".config/github-copilot",
            ".vault-token",
            ".pgpass",
        ];
        let fixture = crate::sandbox_fixture_dir()?;
        let home = roomia_platform::fs::canonicalize(fixture.path())?;
        // All made as folders: the mask of a folder reads as `hidden` in every plan.
        for dir in ["room", "project"].iter().chain(EXPECTED) {
            std::fs::create_dir_all(home.join(dir))?;
        }
        let none: &[PathBuf] = &[];
        for (who, writable) in [("a call", Some(none)), ("a test command", None)] {
            let plans = plans(&home, &[], writable)?;
            for secret in EXPECTED {
                let dir = roomia_platform::fs::canonicalize(home.join(secret))?;
                assert_rule(&plans, &dir, "hidden", who);
            }
        }
        Ok(())
    }

    /// #292: secrets moved by the environment. It runs in a child process with its own.
    #[test]
    fn secrets_moved_by_variables_are_hidden() -> Result<()> {
        const CHILD: &str = "ROOMIA_MOVED_SECRETS_TEST_CHILD";
        const NAME: &str = "platform::tests::secrets_moved_by_variables_are_hidden";
        /// (variable, folder it names, secret in that folder)
        const MOVED: &[(&str, &str, &str)] = &[
            ("CARGO_HOME", "cargo", "credentials.toml"),
            ("CARGO_HOME", "cargo", "credentials"),
            ("XDG_CACHE_HOME", "cache", "git/credential"),
            ("XDG_CONFIG_HOME", "config", "roomia/worker-logins"),
            ("XDG_CONFIG_HOME", "config", "Cursor"),
            ("CLAUDE_CONFIG_DIR", "claude-session", ""),
            ("ROOMIA_PRIMARY_CODEX_DIR", "codex-main", ""),
        ];
        let Some(root) = std::env::var_os(CHILD) else {
            let root = crate::sandbox_fixture_dir()?;
            let mut child = Command::new(std::env::current_exe()?);
            child
                .args(["--exact", NAME, "--nocapture"])
                .env(CHILD, root.path())
                .env("HOME", root.path().join("home"));
            for (var, dir, _) in MOVED {
                child.env(var, root.path().join(dir));
            }
            let output = child.output()?;
            let stdout = String::from_utf8_lossy(&output.stdout);
            // The child must have run this test, not matched nothing and passed.
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return Ok(());
        };

        let root = roomia_platform::fs::canonicalize(PathBuf::from(root))?;
        let home = root.join("home");
        let secrets: Vec<PathBuf> = MOVED
            .iter()
            .map(|(_, dir, secret)| {
                secret
                    .split('/')
                    .filter(|part| !part.is_empty())
                    .fold(root.join(dir), |path, part| path.join(part))
            })
            .collect();
        for dir in [home.join("room"), home.join("project")]
            .iter()
            .chain(&secrets)
        {
            std::fs::create_dir_all(dir)?;
        }
        let none: &[PathBuf] = &[];
        for (who, writable) in [("a call", Some(none)), ("a test command", None)] {
            let plans = plans(&home, &[], writable)?;
            for secret in &secrets {
                assert_rule(&plans, secret, "hidden", who);
            }
        }
        Ok(())
    }

    /// The folders come from the environment, so this runs in a child process with its own.
    #[test]
    fn moved_state_and_accounts_are_hidden_from_other_agents() -> Result<()> {
        const CHILD: &str = "ROOMIA_AGENT_STATE_TEST_CHILD";
        const NAME: &str = "platform::tests::moved_state_and_accounts_are_hidden_from_other_agents";
        let Some(root) = std::env::var_os(CHILD) else {
            let root = crate::sandbox_fixture_dir()?;
            let mut child = Command::new(std::env::current_exe()?);
            child
                .args(["--exact", NAME, "--nocapture"])
                .env(CHILD, root.path());
            for var in [
                "CARGO_HOME",
                "CLAUDE_CONFIG_DIR",
                "ROOMIA_PRIMARY_CODEX_DIR",
            ] {
                child.env_remove(var);
            }
            for (var, dir) in [
                ("HOME", "home"),
                ("XDG_CONFIG_HOME", "config"),
                ("XDG_DATA_HOME", "data"),
                ("XDG_STATE_HOME", "state"),
                ("XDG_CACHE_HOME", "cache"),
                ("COPILOT_HOME", "copilot"),
                ("CODEX_HOME", "session"),
                ("ROOMIA_PRIMARY_CLAUDE_DIR", "claude"),
            ] {
                child.env(var, root.path().join(dir));
            }
            let output = child.output()?;
            let stdout = String::from_utf8_lossy(&output.stdout);
            // The child must have run this test, not matched nothing and passed.
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return Ok(());
        };

        let root = roomia_platform::fs::canonicalize(PathBuf::from(root))?;
        let home = root.join("home");
        let below =
            |dirs: &[&str]| -> Vec<PathBuf> { dirs.iter().map(|dir| root.join(dir)).collect() };
        let own = [
            ("claude", below(&["claude", "cache/claude-tmp"])),
            ("copilot", below(&["copilot"])),
            ("cursor", below(&["config/cursor"])),
            ("devin", below(&["data/devin", "config/devin"])),
            (
                "opencode",
                below(&[
                    "data/opencode",
                    "state/opencode",
                    "config/opencode",
                    "cache/opencode",
                ]),
            ),
        ];
        // A room's account, a registered one with an alias, and the Codex login of the session
        // roomia runs in.
        let second = root.join("accounts/opencode2");
        let (other, alias) = (root.join("accounts/claude2"), root.join("alias"));
        let accounts = [
            second.clone(),
            other.clone(),
            alias.clone(),
            root.join("session"),
        ];
        // `.ssh` is in the home, and the last is a hidden path inside the workspace.
        let base = below(&[
            "home/room",
            "home/project",
            "config/roomia",
            "home/.ssh",
            "home/project/secret",
        ]);
        let (in_home, in_workspace) = (home.join(".ssh"), home.join("project/secret"));
        for dir in own
            .iter()
            .flat_map(|(_, dirs)| dirs)
            .chain(&accounts)
            .chain(&base)
        {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(
            root.join("config/roomia/accounts.json"),
            serde_json::json!({
                "claude2": {"service": "claude", "dir": other, "aliases": [alias]}
            })
            .to_string(),
        )?;
        std::fs::write(
            home.join("room/routing.toml"),
            format!(
                "[opencode2]\nadapter = 'opencode'\nconfig_dir = '{}'\n",
                second.display()
            ),
        )?;
        let mut hide = account_dirs(&crate::route::Settings::load(&home.join("room"))?);
        hide.push(in_workspace.clone());

        // A private home replaces only HOME, so it needs the same masks outside it (#292).
        for mode in [SandboxHome::HideSecrets, SandboxHome::Private] {
            let plans = |writable: Option<&[PathBuf]>| -> Result<_> {
                let plans = plans_in(mode, None, &home, &hide, writable)?;
                assert_rule(&plans, &in_workspace, "hidden", "the workspace's");
                // The empty private HOME hides what is in it: a mount there would recreate it.
                if mode == SandboxHome::Private {
                    let mut targets = plans.iter().flatten().map(|(_, target)| target);
                    assert!(targets.all(|target| !target.starts_with(&in_home)));
                }
                Ok(plans)
            };
            for (agent, _) in &own {
                let state = match *agent {
                    "claude" => claude::state_dirs(&home)?,
                    "copilot" => copilot::state_dirs(&home)?,
                    "cursor" => cursor::state_dirs(&home)?,
                    "devin" => devin::state_dirs(&home)?,
                    _ => opencode::state_dirs(&home)?,
                };
                let plans = plans(Some(&state))?;
                for (name, dirs) in &own {
                    let expected = if name == agent { "rw" } else { "hidden" };
                    for dir in dirs {
                        assert_rule(&plans, dir, expected, agent);
                    }
                }
                for dir in &accounts {
                    assert_rule(&plans, dir, "hidden", agent);
                }
            }

            // An OpenCode account sees its own XDG folders, not the main login's or another's.
            let state = opencode::account_state(&second)?;
            let account = plans(Some(&state))?;
            for dir in &state {
                assert_rule(&account, dir, "rw", "opencode2");
            }
            let tests = plans(None)?;
            for dir in &state {
                assert_rule(&tests, dir, "hidden", "a test command");
            }
            for dir in own.iter().flat_map(|(_, dirs)| dirs).chain(&accounts) {
                assert_rule(&account, dir, "hidden", "opencode2");
                assert_rule(&tests, dir, "hidden", "a test command");
            }
        }
        Ok(())
    }

    /// #292: `local` runs OpenCode, so the code it loads is read-only for it too.
    #[test]
    fn local_gets_the_read_only_code_folders_of_opencode() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = roomia_platform::fs::canonicalize(temp.path())?;
        let (account, bin) = (root.join("account"), root.join("bin"));
        std::fs::create_dir_all(account.join("config/opencode"))?;
        std::fs::create_dir(&bin)?;
        let writable = opencode::account_state(&account)?;
        let mounts = |cli| {
            installed_program_mounts(
                Some(cli),
                OsStr::new("opencode"),
                Some(bin.as_os_str()),
                &writable,
            )
        };
        let local = mounts("local")?;
        assert_eq!(local, mounts("opencode")?);
        for code in [
            "config/opencode/plugin",
            "config/opencode/tools",
            "data/opencode/bin",
            "cache/opencode/node_modules",
        ] {
            let code = code
                .split('/')
                .fold(account.clone(), |dir, part| dir.join(part));
            assert!(local.read_only.contains(&code), "{}", code.display());
        }
        Ok(())
    }

    /// #292: the paths come from the environment, so this runs in a child process with its own.
    #[test]
    fn custom_opencode_config_is_hidden_from_other_agents() -> Result<()> {
        const CHILD: &str = "ROOMIA_OPENCODE_CONFIG_TEST_CHILD";
        const NAME: &str = "platform::tests::custom_opencode_config_is_hidden_from_other_agents";
        let Some(root) = std::env::var_os(CHILD) else {
            let root = crate::sandbox_fixture_dir()?;
            let output = Command::new(std::env::current_exe()?)
                .args(["--exact", NAME, "--nocapture"])
                .env(CHILD, root.path())
                .env("OPENCODE_CONFIG", root.path().join("file/opencode.json"))
                .env("OPENCODE_CONFIG_DIR", root.path().join("folder"))
                .output()?;
            let stdout = String::from_utf8_lossy(&output.stdout);
            // The child must have run this test, not matched nothing and passed.
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return Ok(());
        };

        let root = roomia_platform::fs::canonicalize(PathBuf::from(root))?;
        let home = root.join("home");
        let state = home.join("state");
        let (file, folder) = (root.join("file").join("opencode.json"), root.join("folder"));
        for dir in [
            &state,
            &home.join("room"),
            &home.join("project"),
            &folder,
            &root.join("file"),
        ] {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&file, "{}")?;

        // A file is masked by another kind of mount than a folder, so look for any rule on it.
        let check = |plans: Vec<Vec<program_folders::Rule>>, hidden: bool, who: &str| {
            for rules in plans {
                for path in [&file, &folder] {
                    let masked = rules.iter().any(|(_, target)| target == path);
                    assert_eq!(masked, hidden, "{who}: {}", path.display());
                }
            }
        };
        let writable = Some(std::slice::from_ref(&state));
        for cli in ["agy", "claude", "codex", "copilot", "cursor", "devin"] {
            check(plans_for(Some(cli), &home, &[], writable)?, true, cli);
        }
        for cli in ["opencode", "local"] {
            check(plans_for(Some(cli), &home, &[], writable)?, false, cli);
        }
        check(plans(&home, &[], None)?, true, "a test command");
        Ok(())
    }

    #[test]
    fn a_program_in_the_home_itself_does_not_refuse_the_projects_there() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = roomia_platform::fs::canonicalize(temp.path())?;
        let project = home.join("project");
        std::fs::create_dir(&project)?;
        let check = |dir: &Path, home: Option<&Path>, writable: &Path| {
            program_folders::ensure_folder(dir, home, &[("rw", writable.to_path_buf())])
        };
        check(&home, Some(&home), &project)?;
        // Any other program folder may hold no writable one, and the home must not be writable.
        assert!(check(&home, None, &project).is_err());
        assert!(check(&home, Some(&home), &home).is_err());
        Ok(())
    }

    #[test]
    fn mem_total_reads_kibibytes_from_meminfo() {
        assert_eq!(
            mem_total("MemTotal: 8388608 kB\nMemFree: 1 kB\n"),
            Some(8 << 30)
        );
        assert_eq!(mem_total("MemAvailable: 1 kB\n"), None);
    }

    #[test]
    fn mem_available_reads_kibibytes_from_meminfo() {
        let meminfo =
            "MemTotal:       32617516 kB\nMemFree:  1000 kB\nMemAvailable:    4194304 kB\n";
        assert_eq!(mem_available(meminfo), Some(4 << 30));
        assert_eq!(mem_available("MemTotal: 1 kB\n"), None);
        assert_eq!(mem_available("MemAvailable: lots\n"), None);
    }

    /// Here the program folder is the one roomia itself (the test) runs from.
    #[test]
    fn best_effort_refuses_a_writable_program_folder() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = roomia_platform::fs::canonicalize(temp.path())?;
        let room = home.join("room");
        let routing = room.join("routing.toml");
        let exe = roomia_platform::fs::canonicalize(std::env::current_exe()?)?;
        let own = exe.parent().unwrap();
        let run = |mode: SandboxMode, setup_fails: bool| {
            sandbox(
                Command::new("opencode"),
                &room,
                own,
                SandboxPolicy {
                    routing: &routing,
                    role: None,
                    hooks: None,
                    native: false,
                    keyring: false,
                    cli: None,
                },
                mode,
                HomeMounts {
                    home: &home,
                    mode: SandboxHome::Real,
                    hide: &[],
                },
                move || {
                    anyhow::ensure!(!setup_fails, "fixture setup failure");
                    Ok(Vec::new())
                },
            )
        };
        // Another failure on the way does not hide the refusal.
        for setup_fails in [false, true] {
            for mode in [SandboxMode::BestEffort, SandboxMode::Required] {
                let error = run(mode, setup_fails).expect_err("a writable program folder");
                assert!(error.is::<program_folders::Refused>(), "{error:#}");
            }
        }
        assert_eq!(run(SandboxMode::Off, false)?.get_program(), "opencode");
        Ok(())
    }

    #[test]
    fn sandbox_modes_control_setup_failure() -> Result<()> {
        let room = Path::new("/unused");
        let policy = room.join("routing.toml");
        let unavailable = || anyhow::bail!("fixture setup failure");
        let required = sandbox(
            Command::new("opencode"),
            room,
            room,
            SandboxPolicy {
                routing: &policy,
                role: None,
                hooks: None,
                native: false,
                keyring: false,
                cli: None,
            },
            SandboxMode::Required,
            HomeMounts {
                home: room,
                mode: SandboxHome::Real,
                hide: &[],
            },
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
            SandboxPolicy {
                routing: &policy,
                role: None,
                hooks: None,
                native: false,
                keyring: false,
                cli: None,
            },
            SandboxMode::BestEffort,
            HomeMounts {
                home: room,
                mode: SandboxHome::Real,
                hide: &[],
            },
            || Ok(Vec::new()),
        )?;
        assert_eq!(fallback.get_program(), "opencode");
        // The CLI's state that can't be made safe is refused even best-effort: the agent may
        // have caused it. (roomwrap is looked up first: with none, nothing runs sandboxed.)
        #[cfg(target_os = "linux")]
        let refused = sandbox(
            Command::new("opencode"),
            room,
            room,
            SandboxPolicy {
                routing: &policy,
                role: None,
                hooks: None,
                native: false,
                keyring: false,
                cli: None,
            },
            SandboxMode::BestEffort,
            HomeMounts {
                home: room,
                mode: SandboxHome::Real,
                hide: &[],
            },
            unavailable,
        );
        #[cfg(target_os = "linux")]
        assert!(refused.unwrap_err().is::<Refused>());
        let disabled = sandbox(
            Command::new("opencode"),
            room,
            room,
            SandboxPolicy {
                routing: &policy,
                role: None,
                hooks: None,
                native: false,
                keyring: false,
                cli: None,
            },
            SandboxMode::Off,
            HomeMounts {
                home: room,
                mode: SandboxHome::Real,
                hide: &[],
            },
            || panic!("disabled sandbox attempted setup"),
        )?;
        assert_eq!(disabled.get_program(), "opencode");
        Ok(())
    }
}
