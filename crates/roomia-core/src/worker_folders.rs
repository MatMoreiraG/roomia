//! What a called Claude or Codex agent runs with, instead of the user's own setup: a login folder
//! per account, where the user signs in once, and a worker folder of plain files with the
//! instructions, permissions, MCP servers and skills of the call (#330).
//!
//! roomia never opens the files the CLI keeps in a login folder. It asks the CLI's own status
//! command and uses only the exit status.

use std::{
    fs,
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::{
    accounts,
    adapter::Config,
    call_policy::Continue,
    instances::{Agent, LoginCheck, LoginState},
    quota,
    room::Room,
};

/// The worker folder of a call that names none.
pub const DEFAULT: &str = "default";
/// The folder that holds worker folders, in the room folder and in roomia's config folder.
pub const FOLDERS: &str = "workers";
/// The folder in roomia's config folder that holds one login folder per account.
const LOGINS: &str = "worker-logins";

const INSTRUCTIONS: &str = "instructions.md";
const CLAUDE_SETTINGS: &str = "claude-settings.json";
const MCP: &str = "mcp.json";
const SKILLS: &str = "skills";
const PLUGINS: &str = "plugins";

/// The most a file of a worker folder may hold.
const FILE_LIMIT: u64 = 64 * 1024;
/// Linux's cap on one argument, its ending NUL included. Codex gets the instructions as one
/// argument, escaped, so a file within [`FILE_LIMIT`] can still be too long for it.
const ARG_LIMIT: usize = 128 * 1024;

const DEFAULT_FILES: [(&str, &str); 3] = [
    (INSTRUCTIONS, include_str!("worker_folders/instructions.md")),
    (
        CLAUDE_SETTINGS,
        include_str!("worker_folders/claude-settings.json"),
    ),
    (MCP, "{\n  \"mcpServers\": {}\n}\n"),
];

/// Added to a call that would resume a session saved under another login folder.
pub(crate) const LOGIN_CHANGED: &str = "Started a fresh session with a summary because the \
     previous session was saved under another login folder of this account, and its CLI cannot \
     resume it from this one.";

/// A worker folder, resolved: its name and its real path.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Folder {
    pub name: String,
    pub path: PathBuf,
}

/// The login folder and the worker folder of one call.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct WorkerCall {
    /// The account's worker login folder, or `None` when the call uses the account's own folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<PathBuf>,
    /// The worker folder of the call. Without `login` it is only the folder the caller named,
    /// which is neither used nor recorded; `bind` needs it if the login is signed in later.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<Folder>,
    /// One line for the caller, such as how to sign the worker login in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// The CLI options built from the folder just before the CLI starts.
    #[serde(skip)]
    pub(crate) args: Vec<String>,
}

impl WorkerCall {
    /// The CLI run in the login folder `dir`, without a worker folder: its login and its status.
    pub fn login_only(dir: PathBuf) -> Self {
        Self {
            login: Some(dir),
            ..Self::default()
        }
    }

    /// The `worker` field of a job, a result or a dry run; `None` when there is nothing to say.
    pub fn record(&self) -> Option<Value> {
        if self.login.is_none() && self.folder.is_none() && self.note.is_none() {
            return None;
        }
        let login = if self.login.is_some() {
            "worker"
        } else {
            "account"
        };
        let mut record = json!({ "login": login });
        if let Some(folder) = self.folder.as_ref().filter(|_| self.login.is_some()) {
            record["folder"] = folder.name.as_str().into();
            record["path"] = folder.path.display().to_string().into();
        }
        if let Some(note) = &self.note {
            record["note"] = note.as_str().into();
        }
        Some(record)
    }
}

/// Whether calls of `adapter` can use a worker login and a worker folder.
pub fn supports(adapter: &str) -> bool {
    matches!(adapter, "claude" | "codex")
}

fn config_root() -> Result<PathBuf> {
    quota::config_root().context("HOME is not set")
}

/// The folder of the worker folders every room can use.
pub fn global_dir() -> Result<PathBuf> {
    Ok(config_root()?.join(FOLDERS))
}

/// The worker login folder of `account`, whether it exists or not.
pub fn login_dir(account: &str) -> Result<PathBuf> {
    check_name(account)?;
    Ok(config_root()?.join(LOGINS).join(account))
}

/// The account whose worker login a call from the config folder `dir` uses (`None` is the
/// primary one): the registered account, else the built-in agent's name for the primary folder.
/// A folder that belongs to no account has none.
pub fn login_account(adapter: &str, dir: Option<&Path>) -> Option<String> {
    let dir = quota::account_dir(adapter, dir)?;
    if let Some(account) = accounts::owner(adapter, &dir) {
        return Some(account.name);
    }
    (quota::primary_dir(adapter).as_deref() == Some(dir.as_path())).then(|| adapter.to_owned())
}

/// The worker login folder of the account behind `dir`, when it exists.
pub(crate) fn existing_login(adapter: &str, dir: Option<&Path>) -> Option<PathBuf> {
    login_dir(&login_account(adapter, dir)?)
        .ok()
        .filter(|dir| dir.is_dir())
}

/// Refuses a name that could point anywhere but at a direct child of a `workers` folder.
pub fn check_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 64
            && !name.starts_with('.')
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')),
        "invalid worker folder name {name:?}: use letters, digits, `-`, `_` and `.`, with no path \
         separator and no leading dot"
    );
    Ok(())
}

/// Finds the worker folder `name`: the room's own in a trusted room, else the global one.
pub fn resolve(room: &Room, trusted: bool, name: &str) -> Result<Folder> {
    check_name(name)?;
    let global = global_dir()?;
    let local = room.path().join(FOLDERS);
    if trusted && let Some(folder) = folder_in(&local, name, false)? {
        return Ok(folder);
    }
    if name == DEFAULT {
        create_default(&global)?;
    }
    if let Some(folder) = folder_in(&global, name, true)? {
        return Ok(folder);
    }
    if !trusted && fs::symlink_metadata(local.join(name)).is_ok() {
        bail!(
            "worker folder {name} is in the room, and an untrusted room cannot give one. Trust the \
             room or create {}",
            global.join(name).display()
        );
    }
    bail!(
        "unknown worker folder {name}: neither {} nor {} exists",
        local.join(name).display(),
        global.join(name).display()
    );
}

/// The folder `name` below `parent`, or `None` when it does not exist. Only the global parent,
/// which no agent can write, may itself be a link.
fn folder_in(parent: &Path, name: &str, linked_parent: bool) -> Result<Option<Folder>> {
    match fs::symlink_metadata(parent) {
        Ok(meta) => ensure!(
            linked_parent || !meta.file_type().is_symlink(),
            "{} must be a folder, not a link",
            parent.display()
        ),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("cannot read {}", parent.display()));
        }
    }
    let path = parent.join(name);
    match fs::symlink_metadata(&path) {
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("cannot read {}", path.display())),
    }
    let root = roomia_platform::fs::canonicalize(parent)?;
    let real = roomia_platform::fs::canonicalize(&path)
        .with_context(|| format!("worker folder {} is a broken link", path.display()))?;
    ensure!(
        real != root && real.starts_with(&root),
        "worker folder {} links to a place outside {}",
        path.display(),
        parent.display()
    );
    ensure!(
        real.is_dir(),
        "worker folder {} is not a folder",
        path.display()
    );
    check_links(&real, &real)?;
    Ok(Some(Folder {
        name: name.into(),
        path: real,
    }))
}

/// Refuses anything below `dir` that resolves to a place outside the worker folder `root`.
fn check_links(root: &Path, dir: &Path) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("cannot read {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        let real = roomia_platform::fs::canonicalize(&path)
            .with_context(|| format!("{} is a broken link", path.display()))?;
        ensure!(
            real.starts_with(root),
            "{} links to a place outside its worker folder",
            path.display()
        );
        if entry.file_type()?.is_dir() {
            check_links(root, &path)?;
        }
    }
    Ok(())
}

/// Creates the global `default` worker folder when it is missing and returns its path. An
/// existing one is never changed, whatever it holds.
pub fn ensure_default() -> Result<PathBuf> {
    let global = global_dir()?;
    create_default(&global)?;
    Ok(global.join(DEFAULT))
}

fn create_default(global: &Path) -> Result<()> {
    let path = global.join(DEFAULT);
    if fs::symlink_metadata(&path).is_ok() {
        return Ok(());
    }
    roomia_platform::fs::create_private_dir(global)
        .with_context(|| format!("cannot create {}", global.display()))?;
    // Built beside its final place, so a call never sees half of it.
    let draft = global.join(format!(
        ".{DEFAULT}-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
    ));
    let created = fs::create_dir(&draft)
        .and_then(|()| {
            DEFAULT_FILES
                .iter()
                .try_for_each(|(name, text)| fs::write(draft.join(name), text))
        })
        .and_then(|()| fs::rename(&draft, &path));
    if let Err(error) = created {
        let _ = fs::remove_dir_all(&draft);
        // Another call may have created it first.
        if !path.is_dir() {
            return Err(error).with_context(|| format!("cannot create {}", path.display()));
        }
    }
    Ok(())
}

/// Decides what a call of `agent` runs with, before anything is spent. `None` means the agent
/// has no worker folders. A bad `name` is refused even while the worker login is not in use. A
/// worker login folder whose status cannot be checked refuses the call.
pub fn for_call(
    agent: Agent,
    config: &Config,
    room: &Room,
    trusted: bool,
    name: Option<&str>,
    check: LoginCheck,
) -> Result<Option<WorkerCall>> {
    let adapter = agent.name();
    if let Some(name) = name {
        check_name(name)?;
        ensure!(
            supports(adapter),
            "worker folders are for Claude and Codex, and this call goes to {}",
            config.agent(adapter)
        );
    }
    if !supports(adapter) {
        return Ok(None);
    }
    let workspace = room.workspace();
    let named = name
        .map(|name| {
            let folder = resolve(room, trusted, name)?;
            options(adapter, &folder.path, &workspace, trusted)?;
            anyhow::Ok(folder)
        })
        .transpose()?;
    let login = match login_account(adapter, config.config_dir.as_deref()) {
        Some(account) => {
            let dir = login_dir(&account)?;
            match agent.login_state_in(&dir, &workspace, check) {
                LoginState::LoggedIn => Ok(roomia_platform::fs::canonicalize(&dir)?),
                LoginState::LoggedOut => Err(not_signed_in(&account, named.as_ref())),
                LoginState::Unknown => bail!(unchecked(&account, adapter)),
            }
        }
        None => Err(format!(
            "This call used the config folder of {} because that folder is not a registered \
             account, and only an account has a worker login.",
            config.agent(adapter)
        )),
    };
    let login = match login {
        Ok(login) => login,
        Err(note) => {
            return Ok(Some(WorkerCall {
                note: Some(note),
                folder: named,
                ..WorkerCall::default()
            }));
        }
    };
    let folder = match named {
        Some(folder) => folder,
        None => {
            let folder = resolve(room, trusted, DEFAULT)?;
            options(adapter, &folder.path, &workspace, trusted)?;
            folder
        }
    };
    Ok(Some(WorkerCall {
        login: Some(login),
        note: unused_parts(adapter, &folder)?,
        folder: Some(folder),
        args: Vec::new(),
    }))
}

fn not_signed_in(account: &str, named: Option<&Folder>) -> String {
    let unused = named.map_or_else(String::new, |folder| {
        format!(" and worker folder {} was not used", folder.name)
    });
    format!(
        "The worker login of {account} is not signed in, so the call uses the account's own \
         folder, settings and MCP servers{unused}. To change that, run \
         `roomia worker login {account}` once in a terminal."
    )
}

/// Why a call is refused when the account has a worker login folder and its state is unknown.
fn unchecked(account: &str, adapter: &str) -> String {
    format!(
        "The call was refused: the worker login of {account} could not be checked. The status \
         command of the {adapter} CLI could not run in the sandbox, took more than 10 s, or exited with a code \
         other than 0 and 1. The call does not fall back to the account's own folder, because it \
         could then change your own setup. Run `roomia worker logins` to check again, or \
         `roomia worker login {account}` to sign in again."
    )
}

/// What `folder` holds that `adapter` has no option for.
fn unused_parts(adapter: &str, folder: &Folder) -> Result<Option<String>> {
    if adapter != "codex" {
        return Ok(None);
    }
    let unused = [SKILLS, PLUGINS]
        .into_iter()
        .map(|part| Ok((part, !children(&folder.path.join(part))?.is_empty())))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .filter_map(|(part, used)| used.then_some(part))
        .collect::<Vec<_>>();
    Ok((!unused.is_empty()).then(|| {
        format!(
            "Codex has no option for the {} of worker folder {}, so the agent did not get them.",
            unused.join(" and "),
            folder.name
        )
    }))
}

/// Settles the worker part of a call that is about to run. A call that did not go through the
/// call planner gets the default; one that did has its folder looked up again, because the
/// folder, its links or the room's trust may have changed while the call waited. A fresh call
/// planned without the worker login is decided again, because the login may have been signed in
/// meanwhile. A resumed session or a review round keeps the folder it was planned or ran with.
pub(crate) fn bind(config: &mut Config, adapter: &str, room: &Room, trusted: bool) -> Result<()> {
    if !supports(adapter) {
        return Ok(());
    }
    let Some(worker) = &mut config.worker else {
        // Unit tests never run the user's installed CLI.
        if !cfg!(test) {
            config.worker = for_call(
                Agent::parse(adapter)?,
                config,
                room,
                trusted,
                None,
                LoginCheck::UseCache,
            )?;
        }
        return Ok(());
    };
    if worker.login.is_some() {
        if let Some(folder) = &mut worker.folder {
            *folder = resolve(room, trusted, &folder.name)?;
        }
    } else if config.sessions.continuation == Continue::Latest(false) && !cfg!(test) {
        let name = worker.folder.as_ref().map(|folder| folder.name.clone());
        config.worker = for_call(
            Agent::parse(adapter)?,
            config,
            room,
            trusted,
            name.as_deref(),
            LoginCheck::UseCache,
        )?;
    }
    Ok(())
}

/// Builds the CLI options of the call from its worker folder. `workspace` is the checkout the
/// agent runs in.
pub(crate) fn prepare(
    config: &mut Config,
    adapter: &str,
    workspace: &Path,
    trusted: bool,
) -> Result<()> {
    if let Some(worker) = &mut config.worker
        && let Some(login) = &worker.login
        && let Some(folder) = &worker.folder
    {
        if adapter == "codex" {
            reserve_codex_files(login)?;
        }
        worker.args = options(adapter, &folder.path, workspace, trusted)?;
    }
    Ok(())
}

/// Codex follows the global instructions and command rules it finds in its home folder, whatever
/// the options say. The sandbox binds them read-only, which needs them to exist, so that one
/// call cannot leave some for the next. Existing ones are never changed.
fn reserve_codex_files(login: &Path) -> Result<()> {
    let created = |path: PathBuf, result: std::io::Result<()>| match result {
        Err(error) if error.kind() != ErrorKind::AlreadyExists => {
            Err(error).with_context(|| format!("cannot create {}", path.display()))
        }
        _ => Ok(()),
    };
    for name in ["AGENTS.md", "AGENTS.override.md"] {
        let path = login.join(name);
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path);
        created(path, file.map(drop))?;
    }
    let rules = login.join("rules");
    let made = fs::create_dir(&rules);
    created(rules, made)
}

fn options(adapter: &str, folder: &Path, workspace: &Path, trusted: bool) -> Result<Vec<String>> {
    match adapter {
        "claude" => claude_options(folder),
        "codex" => codex_options(folder, workspace, trusted),
        _ => Ok(Vec::new()),
    }
}

fn claude_options(folder: &Path) -> Result<Vec<String>> {
    // The user's own settings, hooks and instructions are the `user` source. The project's
    // `local` source is the user's private file for their own sessions.
    let mut args = vec!["--setting-sources".to_owned(), "project".to_owned()];
    let settings = folder.join(CLAUDE_SETTINGS);
    if let Some(text) = read_text(&settings)? {
        check_claude_settings(&settings, &text)?;
        args.extend(["--settings".into(), path_text(&settings)?]);
    }
    let instructions = folder.join(INSTRUCTIONS);
    if read_text(&instructions)?.is_some_and(|text| !text.trim().is_empty()) {
        args.extend([
            "--append-system-prompt-file".into(),
            path_text(&instructions)?,
        ]);
    }
    // A plugin keeps its skills in `skills/`, so the worker folder itself is one.
    if !children(&folder.join(SKILLS))?.is_empty() {
        args.extend(["--plugin-dir".into(), path_text(folder)?]);
    }
    for plugin in children(&folder.join(PLUGINS))? {
        if plugin.is_dir() {
            args.extend(["--plugin-dir".into(), path_text(&plugin)?]);
        }
    }
    let mcp = folder.join(MCP);
    if mcp_servers(&mcp)?.is_some() {
        args.extend(["--mcp-config".into(), path_text(&mcp)?]);
    }
    // After `--mcp-config`, which takes every value up to the next option.
    args.push("--strict-mcp-config".into());
    Ok(args)
}

fn check_claude_settings(path: &Path, text: &str) -> Result<()> {
    let settings = parse_object(path, text)?;
    ensure!(
        settings
            .get("permissions")
            .is_none_or(|permissions| permissions["defaultMode"] != "bypassPermissions"),
        "{}: remove defaultMode \"bypassPermissions\". Roomia sets permissions from the role.",
        path.display()
    );
    Ok(())
}

fn codex_options(folder: &Path, workspace: &Path, trusted: bool) -> Result<Vec<String>> {
    let mut args = vec!["--ignore-user-config".to_owned()];
    let mut set = |key: &str, value: String| args.extend(["-c".into(), format!("{key}={value}")]);
    if trusted {
        // Codex reads a project's `.codex/config.toml` only when the user config trusts it, and
        // the line above drops the user config.
        set(
            "projects",
            format!(
                "{{{}={{trust_level=\"trusted\"}}}}",
                quoted(&path_text(workspace)?)
            ),
        );
    }
    let instructions = folder.join(INSTRUCTIONS);
    if let Some(text) = read_text(&instructions)?
        && !text.trim().is_empty()
    {
        let key = "developer_instructions";
        let value = quoted(text.trim());
        ensure!(
            key.len() + "=".len() + value.len() < ARG_LIMIT,
            "{} is too long for Codex: escaped into one argument it must stay under {} KiB. \
             Shorten it.",
            instructions.display(),
            ARG_LIMIT / 1024
        );
        set(key, value);
    }
    let mcp = folder.join(MCP);
    for (name, server) in mcp_servers(&mcp)?.unwrap_or_default() {
        set(
            &format!("mcp_servers.{name}"),
            codex_server(&server)
                .with_context(|| format!("{}: MCP server {name}", mcp.display()))?,
        );
    }
    Ok(args)
}

/// One `mcpServers` entry as the TOML table Codex keeps under `mcp_servers`.
fn codex_server(server: &Value) -> Result<String> {
    let server = server.as_object().context("must be an object")?;
    let mut table = Map::new();
    for (key, value) in server {
        let key = match key.as_str() {
            // Codex tells the transports apart by `command` and `url`.
            "type" => continue,
            "headers" => "http_headers",
            "command" | "args" | "env" | "cwd" | "url" => key,
            _ => bail!("Codex does not take the key {key:?}"),
        };
        table.insert(key.into(), value.clone());
    }
    ensure!(
        table.contains_key("command") != table.contains_key("url"),
        "needs either a command or a url"
    );
    toml_value(&Value::Object(table))
}

fn toml_value(value: &Value) -> Result<String> {
    Ok(match value {
        Value::Null => bail!("null has no place in a Codex setting"),
        Value::Bool(value) => value.to_string(),
        Value::Number(value) => value.to_string(),
        Value::String(value) => quoted(value),
        Value::Array(values) => format!(
            "[{}]",
            values
                .iter()
                .map(toml_value)
                .collect::<Result<Vec<_>>>()?
                .join(",")
        ),
        Value::Object(values) => format!(
            "{{{}}}",
            values
                .iter()
                .map(|(key, value)| Ok(format!("{}={}", quoted(key), toml_value(value)?)))
                .collect::<Result<Vec<_>>>()?
                .join(",")
        ),
    })
}

/// A JSON string is also a TOML basic string, except for the delete character, which TOML wants
/// escaped.
fn quoted(text: &str) -> String {
    Value::from(text).to_string().replace('\u{7f}', "\\u007F")
}

fn mcp_servers(path: &Path) -> Result<Option<Map<String, Value>>> {
    let Some(text) = read_text(path)? else {
        return Ok(None);
    };
    let mut file = parse_object(path, &text)?;
    let servers = match file.remove("mcpServers") {
        Some(Value::Object(servers)) => servers,
        _ => bail!("{} must have an `mcpServers` object", path.display()),
    };
    for name in servers.keys() {
        ensure!(
            !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')),
            "{}: MCP server name {name:?} may only have letters, digits, `-` and `_`",
            path.display()
        );
    }
    Ok(Some(servers))
}

fn parse_object(path: &Path, text: &str) -> Result<Map<String, Value>> {
    match serde_json::from_str(text)
        .with_context(|| format!("{} is not valid JSON", path.display()))?
    {
        Value::Object(object) => Ok(object),
        _ => bail!("{} must be a JSON object", path.display()),
    }
}

/// The text of a file of a worker folder, or `None` when it does not exist.
fn read_text(path: &Path) -> Result<Option<String>> {
    let context = || format!("cannot read {}", path.display());
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(context),
    };
    ensure!(meta.is_file(), "{} must be a file", path.display());
    let mut text = String::new();
    fs::File::open(path)
        .and_then(|file| file.take(FILE_LIMIT + 1).read_to_string(&mut text))
        .with_context(context)?;
    ensure!(
        text.len() as u64 <= FILE_LIMIT,
        "{} is larger than {} KiB",
        path.display(),
        FILE_LIMIT / 1024
    );
    Ok(Some(text))
}

/// The entries of an optional folder, sorted, without hidden ones.
fn children(dir: &Path) -> Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("cannot read {}", dir.display())),
    };
    let mut paths = entries
        .map(|entry| Ok(entry?.path()))
        .collect::<Result<Vec<_>>>()?;
    paths.retain(|path| {
        path.file_name()
            .is_some_and(|name| !name.as_encoded_bytes().starts_with(b"."))
    });
    paths.sort();
    Ok(paths)
}

fn path_text(path: &Path) -> Result<String> {
    path.to_str()
        .map(str::to_owned)
        .with_context(|| format!("{} is not valid UTF-8", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(files: &[(&str, &str)]) -> Result<tempfile::TempDir> {
        let dir = crate::canonical_tempdir()?;
        for (name, text) in files {
            let path = dir.path().join(name);
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, text)?;
        }
        Ok(dir)
    }

    #[test]
    fn names_stay_inside_the_workers_folder() {
        for name in ["default", "tests-only", "a.b_2"] {
            check_name(name).unwrap();
        }
        for name in ["", ".", "..", "../x", "a/b", "a\\b", "/x", ".git", "c:x"] {
            assert!(check_name(name).is_err(), "{name:?}");
        }
        assert!(check_name(&"a".repeat(65)).is_err());
    }

    #[test]
    fn the_default_folder_is_created_once_and_never_overwritten() -> Result<()> {
        let dir = crate::canonical_tempdir()?;
        let global = dir.path().join(FOLDERS);
        create_default(&global)?;
        let found = folder_in(&global, DEFAULT, true)?.context("missing default")?;
        for adapter in ["claude", "codex"] {
            options(adapter, &found.path, dir.path(), true)?;
        }
        let instructions = found.path.join(INSTRUCTIONS);
        fs::write(&instructions, "mine")?;
        fs::remove_file(found.path.join(MCP))?;
        create_default(&global)?;
        assert_eq!(fs::read_to_string(&instructions)?, "mine");
        assert!(!found.path.join(MCP).exists());
        assert_eq!(fs::read_dir(&global)?.count(), 1);
        Ok(())
    }

    #[test]
    fn a_missing_folder_is_not_found() -> Result<()> {
        let dir = folder(&[("workers/a/instructions.md", "")])?;
        let parent = dir.path().join(FOLDERS);
        assert!(folder_in(&parent, "a", false)?.is_some());
        assert!(folder_in(&parent, "b", false)?.is_none());
        assert!(folder_in(&dir.path().join("none"), "a", false)?.is_none());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn links_may_not_leave_the_folder() -> Result<()> {
        use std::os::unix::fs::symlink;

        let dir = folder(&[
            ("outside/instructions.md", "x"),
            ("workers/a/instructions.md", "x"),
            ("workers/b/instructions.md", "x"),
            ("workers/c/instructions.md", "x"),
            ("workers/d/skills/one/SKILL.md", "x"),
        ])?;
        let root = dir.path();
        let parent = root.join(FOLDERS);
        symlink(root.join("outside"), parent.join("linked"))?;
        symlink(root.join("outside"), parent.join("a/skills"))?;
        symlink(root.join("gone"), parent.join("b/mcp.json"))?;
        symlink(parent.join("c/instructions.md"), parent.join("c/copy.md"))?;
        symlink(root.join("outside"), parent.join("d/skills/one/deep"))?;
        symlink(&parent, root.join("alias"))?;
        for name in ["linked", "a", "b", "d"] {
            assert!(folder_in(&parent, name, false).is_err(), "{name}");
        }
        assert!(folder_in(&parent, "c", false)?.is_some());
        assert!(folder_in(&root.join("alias"), "c", false).is_err());
        assert!(folder_in(&root.join("alias"), "c", true)?.is_some());
        Ok(())
    }

    #[test]
    fn claude_gets_only_real_options_and_the_files_that_exist() -> Result<()> {
        let empty = folder(&[])?;
        assert_eq!(
            claude_options(empty.path())?,
            ["--setting-sources", "project", "--strict-mcp-config"]
        );
        let full = folder(&[
            (INSTRUCTIONS, "Be brief."),
            (CLAUDE_SETTINGS, "{}"),
            (MCP, r#"{"mcpServers": {}}"#),
            ("skills/one/SKILL.md", "x"),
            ("plugins/two/skills/three/SKILL.md", "x"),
        ])?;
        let path = |name: &str| full.path().join(name).display().to_string();
        assert_eq!(
            claude_options(full.path())?,
            [
                "--setting-sources".into(),
                "project".into(),
                "--settings".into(),
                path(CLAUDE_SETTINGS),
                "--append-system-prompt-file".into(),
                path(INSTRUCTIONS),
                "--plugin-dir".into(),
                full.path().display().to_string(),
                "--plugin-dir".into(),
                full.path()
                    .join("plugins")
                    .join("two")
                    .display()
                    .to_string(),
                "--mcp-config".into(),
                path(MCP),
                "--strict-mcp-config".into(),
            ]
        );
        Ok(())
    }

    #[test]
    fn codex_gets_the_folder_as_config_overrides() -> Result<()> {
        let dir = folder(&[
            (INSTRUCTIONS, "Say \"hi\"\nand stop.\n"),
            (
                MCP,
                r#"{"mcpServers": {"docs": {"type": "stdio", "command": "docs", "args": ["a b"],
                    "env": {"MODE": "x"}}}}"#,
            ),
        ])?;
        let workspace = Path::new("/work/my.room");
        let args = codex_options(dir.path(), workspace, true)?;
        assert_eq!(args[0], "--ignore-user-config");
        let mut settings = toml::Table::new();
        for pair in args[1..].chunks(2) {
            assert_eq!(pair[0], "-c");
            let (key, value) = pair[1].split_once('=').unwrap();
            let parsed: toml::Table = toml::from_str(&format!("value = {value}"))?;
            settings.insert(key.into(), parsed["value"].clone());
        }
        assert_eq!(
            settings["projects"]["/work/my.room"]["trust_level"].as_str(),
            Some("trusted")
        );
        assert_eq!(
            settings["developer_instructions"].as_str(),
            Some("Say \"hi\"\nand stop.")
        );
        let docs = &settings["mcp_servers.docs"];
        assert_eq!(docs["command"].as_str(), Some("docs"));
        assert_eq!(docs["args"][0].as_str(), Some("a b"));
        assert_eq!(docs["env"]["MODE"].as_str(), Some("x"));
        assert!(docs.get("type").is_none());
        // An untrusted room does not make its own project settings load.
        assert!(
            !codex_options(dir.path(), workspace, false)?
                .iter()
                .any(|arg| arg.starts_with("projects="))
        );
        Ok(())
    }

    #[test]
    fn broken_files_are_refused() -> Result<()> {
        for (name, text) in [
            (CLAUDE_SETTINGS, "{"),
            (CLAUDE_SETTINGS, "[]"),
            (
                CLAUDE_SETTINGS,
                r#"{"permissions": {"defaultMode": "bypassPermissions"}}"#,
            ),
            (MCP, "{}"),
            (MCP, r#"{"mcpServers": {"a.b": {"command": "x"}}}"#),
        ] {
            let dir = folder(&[(name, text)])?;
            assert!(claude_options(dir.path()).is_err(), "{name}: {text}");
        }
        for server in ["{}", r#"{"command": null}"#, r#"{"command": "x", "b": 1}"#] {
            let text = format!(r#"{{"mcpServers": {{"a": {server}}}}}"#);
            let dir = folder(&[(MCP, &text)])?;
            assert!(
                codex_options(dir.path(), dir.path(), true).is_err(),
                "{server}"
            );
        }
        let large = "x".repeat(FILE_LIMIT as usize + 1);
        let dir = folder(&[(INSTRUCTIONS, &large)])?;
        assert!(claude_options(dir.path()).is_err());
        assert!(codex_options(dir.path(), dir.path(), true).is_err());
        Ok(())
    }

    #[test]
    fn codex_instructions_must_fit_in_one_argument() -> Result<()> {
        // Each inner newline is escaped to two bytes.
        let longest = format!("a{}a", "\n".repeat(65_522));
        let dir = folder(&[(INSTRUCTIONS, &longest)])?;
        let args = codex_options(dir.path(), dir.path(), false)?;
        assert_eq!(args.last().map(String::len), Some(ARG_LIMIT - 1));

        let path = dir.path().join(INSTRUCTIONS);
        fs::write(&path, format!("{longest}a"))?;
        let error = codex_options(dir.path(), dir.path(), false).unwrap_err();
        assert!(
            error.to_string().contains(&path.display().to_string()),
            "{error}"
        );
        // Claude reads the file itself.
        claude_options(dir.path())?;
        Ok(())
    }

    #[test]
    fn codex_says_which_parts_it_cannot_use() -> Result<()> {
        let dir = folder(&[("skills/one/SKILL.md", "x")])?;
        let folder = Folder {
            name: "a".into(),
            path: dir.path().to_owned(),
        };
        assert!(unused_parts("claude", &folder)?.is_none());
        let note = unused_parts("codex", &folder)?.context("missing note")?;
        assert!(note.contains("skills of worker folder a"), "{note}");
        Ok(())
    }

    #[test]
    fn codex_files_of_the_login_folder_are_made_once() -> Result<()> {
        let dir = folder(&[("AGENTS.md", "mine")])?;
        reserve_codex_files(dir.path())?;
        reserve_codex_files(dir.path())?;
        assert_eq!(fs::read_to_string(dir.path().join("AGENTS.md"))?, "mine");
        assert_eq!(
            fs::read_to_string(dir.path().join("AGENTS.override.md"))?,
            ""
        );
        assert!(dir.path().join("rules").is_dir());
        Ok(())
    }

    #[test]
    fn a_call_records_only_what_it_used() {
        assert_eq!(WorkerCall::default().record(), None);
        let note = not_signed_in("claude2", None);
        assert!(note.contains("`roomia worker login claude2`"), "{note}");
        let call = WorkerCall {
            note: Some(note.clone()),
            ..WorkerCall::default()
        };
        assert_eq!(
            call.record(),
            Some(json!({"login": "account", "note": note}))
        );
        let call = WorkerCall {
            login: Some("/logins/claude2".into()),
            folder: Some(Folder {
                name: "a".into(),
                path: "/workers/a".into(),
            }),
            note: None,
            args: vec!["--x".into()],
        };
        assert_eq!(
            call.record(),
            Some(json!({"login": "worker", "folder": "a", "path": "/workers/a"}))
        );
    }
}
