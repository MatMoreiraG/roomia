//! What a called agent runs with, instead of the user's own setup: a login folder per account,
//! where the user signs in once, and a worker folder of plain files with the instructions,
//! permissions, MCP servers and skills of the call (#330). Each role has a worker folder of its
//! own (#384). Agents whose CLI cannot use one get its instructions in the prompt.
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
    names::Names,
    quota,
    roles::Role,
    room::Room,
};

/// The worker folder of a call that names none and whose role has none.
pub const DEFAULT: &str = "default";
/// The folder that holds worker folders, in the room folder and in roomia's config folder.
pub const FOLDERS: &str = "workers";
/// The folder in roomia's config folder that holds one login folder per account.
const LOGINS: &str = "worker-logins";

const INSTRUCTIONS: &str = "instructions.md";
/// What [`reset`] keeps of the instructions it replaces.
const PREVIOUS: &str = "instructions.old.md";
const CLAUDE_SETTINGS: &str = "claude-settings.json";
const MCP: &str = "mcp.json";
const SKILLS: &str = "skills";
const PLUGINS: &str = "plugins";

/// The most a file of a worker folder may hold.
const FILE_LIMIT: u64 = 64 * 1024;
/// Linux's cap on one argument, its ending NUL included. Codex gets the instructions as one
/// argument, escaped, so a file within [`FILE_LIMIT`] can still be too long for it.
const ARG_LIMIT: usize = 128 * 1024;

/// The files of a built-in worker folder besides its instructions. The role sets the permissions of
/// a call, so they are the same for every role.
const SHARED_FILES: [(&str, &str); 2] = [
    (
        CLAUDE_SETTINGS,
        include_str!("worker_folders/claude-settings.json"),
    ),
    (MCP, "{\n  \"mcpServers\": {}\n}\n"),
];

/// The built-in instructions of the worker folder `name`: one per role, and `default`.
pub(crate) fn built_in(name: &str) -> Option<&'static str> {
    if name == DEFAULT {
        // Never change this text: `Places::own_default` compares folders of older versions with it.
        return Some(include_str!("worker_folders/instructions.md"));
    }
    let role = Role::ALL.into_iter().find(|role| role.name() == name)?;
    Some(match role {
        Role::Viewer => include_str!("worker_folders/intern.md"),
        Role::Contributor => include_str!("worker_folders/junior.md"),
        Role::Operator => include_str!("worker_folders/senior.md"),
    })
}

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
    /// The worker folder of the call. Without `login` the call uses only its instructions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<Folder>,
    /// Whether the caller named the folder. Otherwise it follows from the role.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub named: bool,
    /// The file with the instructions the agent got, or `None` when the folder gives none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<PathBuf>,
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
        if let Some(instructions) = &self.instructions {
            record["instructions"] = instructions.display().to_string().into();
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

/// A private sibling of the worker logins, hidden by the sandbox even when a separate
/// account directory is writable. A leading dot keeps it out of the account namespace.
pub fn stage_login() -> Result<tempfile::TempDir> {
    let root = config_root()?.join(LOGINS);
    roomia_platform::fs::create_private_dir(&root)?;
    ensure!(
        fs::symlink_metadata(&root)?.is_dir(),
        "unsafe worker login directory"
    );
    let mut builder = tempfile::Builder::new();
    builder.prefix(".login-");
    if let Some(private) = roomia_platform::fs::private_dir_permissions() {
        builder.permissions(private);
    }
    Ok(builder.tempdir_in(roomia_platform::fs::canonicalize(&root)?)?)
}

/// Claude on macOS keys its Keychain entry by the config path. Park the inputs the
/// sandbox protects while both login and status use that path. Send the newly written
/// inputs through the same installation checks as a file login, including its identity.
pub fn with_claude_keychain(
    dir: &Path,
    fresh: &Path,
    run: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let destination = roomia_platform::fs::path_key(dir, false)?;
    // A Keychain change cannot be rolled back by restoring files. Refuse a linked
    // identity before sign-in, since install_login cannot replace it afterwards.
    match fs::symlink_metadata(dir.join(".claude.json")) {
        Ok(meta) => ensure!(meta.is_file(), "unsafe Claude login destination"),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let mut saved = stage_login()?;
    // Never let temporary-directory cleanup remove originals if restoration fails.
    saved.disable_cleanup(true);
    let check_directory = || -> Result<()> {
        ensure!(
            roomia_platform::fs::path_key(dir, false)? == destination,
            "the account directory changed during login"
        );
        Ok(())
    };
    let (files, folders) = crate::platform::cli_inputs(Some("claude"));
    let mut parked = Vec::new();
    let result = (|| {
        for &name in files.iter().chain(folders).chain(&["local", "backups"]) {
            let existed = match fs::rename(dir.join(name), saved.path().join(name)) {
                Ok(()) => true,
                Err(error) if error.kind() == ErrorKind::NotFound => false,
                Err(error) => return Err(error.into()),
            };
            parked.push((name, existed));
        }
        check_directory()?;
        run()
    })();

    // Also restore after partial setup, cancellation or a failed status check. Try every
    // name even when one cannot be restored, and report where the originals remain.
    let restore = || -> Result<()> {
        check_directory()?;
        let mut failure = None;
        for (name, existed) in parked {
            let path = dir.join(name);
            match fs::rename(&path, fresh.join(name)) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => {
                    failure.get_or_insert(error);
                    continue;
                }
            }
            if existed && let Err(error) = fs::rename(saved.path().join(name), path) {
                failure.get_or_insert(error);
            }
        }
        if let Some(error) = failure {
            return Err(error.into());
        }
        Ok(())
    };
    restore().with_context(|| {
        format!(
            "could not restore Claude configuration after login; recover the originals in {}",
            saved.path().display()
        )
    })?;
    saved.disable_cleanup(false);
    result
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

/// The Claude or Codex account `name`, which may be a built-in agent, by the id its worker login
/// folder has.
pub fn worker_account(name: &str) -> Result<(String, Agent)> {
    if let Some(account) = accounts::find(name)? {
        ensure!(
            supports(&account.service),
            "worker logins are for Claude and Codex accounts, and {name} is a {} account",
            account.service
        );
        return Ok((account.name, Agent::parse(&account.service)?));
    }
    let id = Names::load().id(name).to_owned();
    ensure!(supports(&id), "no Claude or Codex account named {name}");
    let agent = Agent::parse(&id)?;
    Ok((login_account(&id, None).unwrap_or(id), agent))
}

/// Every account that can have a worker login, as [`worker_account`] gives it: the primary ones,
/// then the registered ones, each once.
pub fn worker_accounts() -> Result<Vec<(String, Agent)>> {
    let registered = accounts::all()
        .into_iter()
        .filter(|account| supports(&account.service))
        .map(|account| account.name);
    let mut found: Vec<(String, Agent)> = Vec::new();
    for name in ["claude", "codex"]
        .map(str::to_owned)
        .into_iter()
        .chain(registered)
    {
        let (account, agent) = worker_account(&name)?;
        if !found.iter().any(|(each, _)| *each == account) {
            found.push((account, agent));
        }
    }
    Ok(found)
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

/// Where the worker folders of a call are looked up.
struct Places {
    /// The room's own `workers` folder.
    room: PathBuf,
    /// Whether the room is trusted. The folders of an untrusted room are never used.
    trusted: bool,
    global: PathBuf,
}

impl Places {
    fn of(room: &Room, trusted: bool) -> Result<Self> {
        Ok(Self {
            room: room.path().join(FOLDERS),
            trusted,
            global: global_dir()?,
        })
    }

    /// The worker folder `name`: the room's own in a trusted room, else the global one.
    fn find(&self, name: &str) -> Result<Option<Folder>> {
        check_name(name)?;
        if self.trusted
            && let Some(folder) = folder_in(&self.room, name, false)?
        {
            return Ok(Some(folder));
        }
        folder_in(&self.global, name, true)
    }

    /// The folder of a call that names none: the one of its role, then `default`, in the room and
    /// then in the config folder. The global folder of a role is made when it is missing, unless
    /// the user has made the global `default` their own: then that one stays in use.
    fn for_role(&self, role: Role) -> Result<&'static str> {
        let role = role.name();
        if self.trusted {
            for name in [role, DEFAULT] {
                if folder_in(&self.room, name, false)?.is_some() {
                    return Ok(name);
                }
            }
        }
        if folder_in(&self.global, role, true)?.is_none() && self.own_default()? {
            return Ok(DEFAULT);
        }
        Ok(role)
    }

    /// Whether the global `default` exists and differs from the one roomia makes.
    fn own_default(&self) -> Result<bool> {
        let Some(folder) = folder_in(&self.global, DEFAULT, true)? else {
            return Ok(false);
        };
        let mut files = children(&folder.path)?;
        files.retain(|path| !path.ends_with(PREVIOUS));
        let same = |name: &str, text: &str| {
            fs::read(folder.path.join(name)).is_ok_and(|bytes| bytes == text.as_bytes())
        };
        Ok(files.len() != SHARED_FILES.len() + 1
            || !built_in(DEFAULT).is_some_and(|text| same(INSTRUCTIONS, text))
            || !SHARED_FILES.iter().all(|(name, text)| same(name, text)))
    }

    /// The folder `name` and its instructions. A built-in folder that is missing is returned as
    /// `bind` makes it, so that planning a call writes nothing.
    fn plan(&self, name: &str) -> Result<(Folder, Option<PathBuf>)> {
        if let Some(folder) = self.find(name)? {
            let instructions = instructions(&folder.path)?;
            return Ok((folder, instructions));
        }
        ensure!(built_in(name).is_some(), self.unknown(name));
        let path = self.global.join(name);
        let instructions = Some(path.join(INSTRUCTIONS));
        let name = name.into();
        Ok((Folder { name, path }, instructions))
    }

    fn unknown(&self, name: &str) -> String {
        let (local, global) = (self.room.join(name), self.global.join(name));
        if !self.trusted && fs::symlink_metadata(&local).is_ok() {
            return format!(
                "worker folder {name} is in the room, and an untrusted room cannot give one. \
                 Trust the room or create {}",
                global.display()
            );
        }
        format!(
            "unknown worker folder {name}: neither {} nor {} exists",
            local.display(),
            global.display()
        )
    }

    /// Looks the folder of a call that is about to run up again, and makes it when it is a
    /// built-in one that is missing.
    fn settle(&self, worker: &mut WorkerCall) -> Result<()> {
        let Some(Folder { name, .. }) = worker.folder.take() else {
            return Ok(());
        };
        worker.instructions = None;
        if self.find(&name)?.is_none()
            && let Some(text) = built_in(&name)
            && let Err(error) = create(&self.global, &name, text)
        {
            // Without the worker login only the instructions are missing, and the job says so.
            if worker.login.is_some() {
                return Err(error);
            }
            let lost = format!("The agent got no instructions for its role: {error:#}.");
            worker.note = Some(match worker.note.take() {
                Some(note) => format!("{note} {lost}"),
                None => lost,
            });
            return Ok(());
        }
        let folder = self.find(&name)?.with_context(|| self.unknown(&name))?;
        worker.instructions = instructions(&folder.path)?;
        worker.folder = Some(folder);
        Ok(())
    }
}

/// The instructions file of `folder`, or `None` when it is missing or empty.
fn instructions(folder: &Path) -> Result<Option<PathBuf>> {
    let path = folder.join(INSTRUCTIONS);
    let text = read_text(&path)?;
    Ok(text.filter(|text| !text.trim().is_empty()).map(|_| path))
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

/// Creates the global worker folders of the roles that are missing and returns the folder that
/// holds them. An existing one is never changed, whatever it holds. While the user has made
/// `default` their own, it stays in use for every role without a folder, and none is made.
pub fn ensure_role_folders() -> Result<PathBuf> {
    let places = Places {
        room: PathBuf::new(),
        trusted: false,
        global: global_dir()?,
    };
    if !places.own_default()? {
        for name in Role::ALL.map(Role::name) {
            if let Some(text) = built_in(name) {
                create(&places.global, name, text)?;
            }
        }
    }
    Ok(places.global)
}

/// Creates the built-in worker folder `name` below `global` when it is missing.
fn create(global: &Path, name: &str, instructions: &str) -> Result<()> {
    let path = global.join(name);
    if fs::symlink_metadata(&path).is_ok() {
        return Ok(());
    }
    roomia_platform::fs::create_private_dir(global)
        .with_context(|| format!("cannot create {}", global.display()))?;
    // Built beside its final place, so a call never sees half of it.
    let draft = tempfile::Builder::new()
        .prefix(&format!(".{name}-"))
        .tempdir_in(global)
        .with_context(|| format!("cannot create {}", path.display()))?;
    for (file, text) in [(INSTRUCTIONS, instructions)]
        .into_iter()
        .chain(SHARED_FILES)
    {
        fs::write(draft.path().join(file), text)?;
    }
    if let Err(error) = fs::rename(draft.path(), &path) {
        // Another call may have created it meanwhile.
        if !path.is_dir() {
            return Err(error).with_context(|| format!("cannot create {}", path.display()));
        }
    }
    Ok(())
}

/// The instructions [`reset`] put back, and where it kept the ones it replaced.
#[derive(Debug, PartialEq, Eq)]
pub struct Reset {
    pub instructions: PathBuf,
    pub previous: Option<PathBuf>,
}

/// Puts the built-in instructions back into the global worker folder `name`, a role or `default`,
/// and creates that folder when it is missing. Its other files stay as they are.
pub fn reset(name: &str) -> Result<Reset> {
    reset_in(&global_dir()?, name)
}

fn reset_in(global: &Path, name: &str) -> Result<Reset> {
    let text = built_in(name).with_context(|| {
        format!(
            "roomia has no built-in instructions for {name:?}, only for intern, junior, senior and \
             {DEFAULT}"
        )
    })?;
    create(global, name, text)?;
    let folder = folder_in(global, name, true)?
        .with_context(|| format!("cannot create {}", global.join(name).display()))?;
    let path = folder.path.join(INSTRUCTIONS);
    let old = match fs::read(&path) {
        Ok(old) => Some(old),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => {
            return Err(error).with_context(|| format!("cannot read {}", path.display()));
        }
    };
    let write = |path: &Path, bytes: &[u8]| {
        fs::write(path, bytes).with_context(|| format!("cannot write {}", path.display()))
    };
    let mut previous = None;
    if old.as_deref() != Some(text.as_bytes()) {
        if let Some(old) = old {
            let kept = folder.path.join(PREVIOUS);
            write(&kept, &old)?;
            previous = Some(kept);
        }
        write(&path, text.as_bytes())?;
    }
    Ok(Reset {
        instructions: path,
        previous,
    })
}

/// Decides what a call of `agent` as `role` runs with, before anything is spent. It writes nothing.
/// A bad `name` is refused even while the worker login is not in use. A worker login folder whose
/// status cannot be checked refuses the call.
pub fn for_call(
    agent: Agent,
    config: &Config,
    role: Role,
    room: &Room,
    trusted: bool,
    name: Option<&str>,
    check: LoginCheck,
) -> Result<WorkerCall> {
    let adapter = agent.name();
    if let Some(name) = name {
        check_name(name)?;
        ensure!(
            supports(adapter),
            "worker folders are for Claude and Codex, and this call goes to {}",
            config.agent(adapter)
        );
    }
    let places = Places::of(room, trusted)?;
    let (folder, instructions) = places.plan(match name {
        Some(name) => name,
        None => places.for_role(role)?,
    })?;
    let mut worker = WorkerCall {
        named: name.is_some(),
        instructions,
        ..WorkerCall::default()
    };
    if !supports(adapter) {
        worker.folder = Some(folder);
        worker.note = personal_files(adapter, &config.args);
        return Ok(worker);
    }
    let workspace = room.workspace();
    if name.is_some() {
        options(adapter, &folder.path, &workspace, trusted)?;
    }
    let login = match login_account(adapter, config.config_dir.as_deref()) {
        Some(account) => {
            let dir = login_dir(&account)?;
            match agent.login_state_in(&dir, &workspace, check) {
                LoginState::LoggedIn => Ok(roomia_platform::fs::canonicalize(&dir)?),
                LoginState::LoggedOut => Err(not_signed_in(&account)),
                LoginState::Unknown => bail!(unchecked(&account, adapter)),
            }
        }
        None => Err(format!(
            "This call used the config folder of {} because that folder is not a registered \
             account, and only an account has a worker login.",
            config.agent(adapter)
        )),
    };
    match login {
        Ok(login) => {
            options(adapter, &folder.path, &workspace, trusted)?;
            worker.note = unused_parts(adapter, &folder)?;
            worker.login = Some(login);
        }
        Err(note) => {
            worker.note = Some(match personal_files(adapter, &config.args) {
                Some(personal) => format!("{note} {personal}"),
                None => note,
            });
        }
    }
    worker.folder = Some(folder);
    Ok(worker)
}

fn not_signed_in(account: &str) -> String {
    format!("Optional: {account} has no worker login (`roomia worker login {account}`).")
}

/// Says that the user's own instructions may load in a call without a worker login, or `None` when
/// roomia leaves them out.
fn personal_files(adapter: &str, args: &[String]) -> Option<String> {
    match adapter {
        "claude" => sets_claude_sources(args).then(|| {
            "Your routing args set --settings or --setting-sources, so your personal CLAUDE.md may \
             load."
                .into()
        }),
        "codex" => Some(
            "Your personal AGENTS.md may load, because roomia knows no Codex option that leaves \
             it out."
                .into(),
        ),
        _ => Some(format!(
            "Your personal instruction files for {adapter} may load, because roomia knows no \
             option of its CLI that leaves them out."
        )),
    }
}

/// Whether the routing args already set an option that [`account_options`] needs.
fn sets_claude_sources(args: &[String]) -> bool {
    args.iter().any(|arg| {
        matches!(
            arg.split('=').next(),
            Some("--settings" | "--setting-sources")
        )
    })
}

/// Why a call is refused when the account has a worker login folder and its state is unknown.
fn unchecked(account: &str, adapter: &str) -> String {
    format!(
        "The call was refused: the worker login of {account} could not be checked. The status \
         command of the {adapter} CLI could not run, took more than 10 s, or exited with a code \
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
/// call planner gets the folder of its role; one that did has its folder looked up again, because
/// the folder, its links or the room's trust may have changed while the call waited. A fresh call
/// planned without the worker login is decided again, because the login may have been signed in
/// meanwhile. A resumed session or a review round keeps the folder it was planned or ran with.
pub(crate) fn bind(
    config: &mut Config,
    adapter: &str,
    role: Role,
    room: &Room,
    trusted: bool,
) -> Result<()> {
    let fresh = config.sessions.continuation == Continue::Latest(false);
    let decide = config
        .worker
        .as_ref()
        .is_none_or(|worker| worker.login.is_none() && fresh);
    // Unit tests never run the user's installed CLI.
    if decide && !cfg!(test) {
        let name = config
            .worker
            .as_ref()
            .filter(|worker| worker.named)
            .and_then(|worker| Some(worker.folder.as_ref()?.name.clone()));
        config.worker = Some(for_call(
            Agent::parse(adapter)?,
            config,
            role,
            room,
            trusted,
            name.as_deref(),
            LoginCheck::UseCache,
        )?);
    }
    match &mut config.worker {
        Some(worker) if worker.folder.is_some() => Places::of(room, trusted)?.settle(worker),
        _ => Ok(()),
    }
}

/// Builds the CLI options of the call from its worker folder. `workspace` is the checkout the
/// agent runs in.
pub(crate) fn prepare(
    config: &mut Config,
    adapter: &str,
    workspace: &Path,
    trusted: bool,
) -> Result<()> {
    let Some(worker) = &config.worker else {
        return Ok(());
    };
    let args = match (&worker.login, &worker.folder) {
        (Some(login), Some(folder)) => {
            if adapter == "codex" {
                reserve_codex_files(login)?;
            }
            options(adapter, &folder.path, workspace, trusted)?
        }
        (None, _) => account_options(adapter, config, worker.instructions.as_deref())?,
        (Some(_), None) => return Ok(()),
    };
    if let Some(worker) = &mut config.worker {
        worker.args = args;
    }
    Ok(())
}

/// The options of a call in the account's own folder: the instructions of its worker folder, and
/// what leaves the user's own ones out. The login, the settings and the permissions stay those of
/// the account.
fn account_options(
    adapter: &str,
    config: &Config,
    instructions: Option<&Path>,
) -> Result<Vec<String>> {
    let mut args = Vec::new();
    if adapter == "claude" {
        if !sets_claude_sources(&config.args) {
            let settings_dir = config
                .config_dir
                .clone()
                .or_else(|| quota::primary_override(adapter))
                .unwrap_or_else(|| config.home.join(".claude"));
            args.extend(claude_source_options(&config.home, &settings_dir)?);
        }
        if let Some(path) = instructions {
            args.extend(["--append-system-prompt-file".into(), path_text(path)?]);
        }
    } else if adapter == "codex"
        && let Some(path) = instructions
        && let Some(setting) = codex_instructions(path)?
    {
        args.extend(["-c".into(), setting]);
    }
    Ok(args)
}

/// The options that leave the user's own CLAUDE.md out of a call in the account's own folder.
/// It belongs to the `user` source, and so do the account's settings, which may hold sign-in and permissions, so they
/// are passed again as a path; roomia does not read them.
/// Claude Code also finds `~/.claude/CLAUDE.md` while walking up from a checkout below home when `~/.claude` is the
/// config folder, and dropping the `user` source does not leave it out; only `claudeMdExcludes` does. The CLI keeps
/// the last `--settings` it gets, so then the account's settings stay in the `user` source and `--settings` holds it.
fn claude_source_options(home: &Path, settings_dir: &Path) -> Result<Vec<String>> {
    let user = home.join(".claude");
    let real = |path: &Path| fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    if real(settings_dir) == real(&user) {
        let mut excludes = Vec::new();
        for file in ["CLAUDE.md", "rules/**"] {
            excludes.push(path_text(&user.join(file))?.replace('\\', "/"));
        }
        return Ok(vec![
            "--setting-sources".into(),
            "user,project,local".into(),
            "--settings".into(),
            serde_json::json!({ "claudeMdExcludes": excludes }).to_string(),
        ]);
    }
    let mut args = vec!["--setting-sources".to_owned(), "project,local".to_owned()];
    let settings = settings_dir.join("settings.json");
    if settings.is_file() {
        args.extend(["--settings".into(), path_text(&settings)?]);
    }
    Ok(args)
}

/// The instructions of the call as a part of its prompt, for an agent that gets no worker folder.
pub(crate) fn prompt_text(adapter: &str, config: &Config) -> Result<Option<String>> {
    if supports(adapter) {
        return Ok(None);
    }
    let Some(path) = config
        .worker
        .as_ref()
        .and_then(|worker| worker.instructions.as_deref())
    else {
        return Ok(None);
    };
    let text = read_text(path)?.unwrap_or_default();
    let text = text.trim();
    Ok((!text.is_empty()).then(|| format!("Instructions for your role:\n\n{text}")))
}

/// The role whose built-in instructions the call's instructions file holds, ignoring surrounding
/// whitespace. `None` for a custom, missing, empty or `default` file: its text does not carry the
/// fixed parts of the prompt, so they stay there (#384).
pub(crate) fn builtin_role(worker: Option<&WorkerCall>) -> Option<Role> {
    let text = read_text(worker?.instructions.as_ref()?).ok()??;
    let text = text.trim();
    Role::ALL
        .into_iter()
        .find(|role| built_in(role.name()).is_some_and(|built| built.trim() == text))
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
    if let Some(path) = instructions(folder)? {
        args.extend(["--append-system-prompt-file".into(), path_text(&path)?]);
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
    if trusted {
        // Codex reads a project's `.codex/config.toml` only when the user config trusts it, and
        // the line above drops the user config.
        let workspace = quoted(&path_text(workspace)?);
        args.extend([
            "-c".into(),
            format!("projects={{{workspace}={{trust_level=\"trusted\"}}}}"),
        ]);
    }
    if let Some(setting) = codex_instructions(&folder.join(INSTRUCTIONS))? {
        args.extend(["-c".into(), setting]);
    }
    let mcp = folder.join(MCP);
    for (name, server) in mcp_servers(&mcp)?.unwrap_or_default() {
        let server = codex_server(&server)
            .with_context(|| format!("{}: MCP server {name}", mcp.display()))?;
        args.extend(["-c".into(), format!("mcp_servers.{name}={server}")]);
    }
    Ok(args)
}

/// The Codex setting with the instructions in the file `path`, or `None` when it has none.
fn codex_instructions(path: &Path) -> Result<Option<String>> {
    let text = read_text(path)?.unwrap_or_default();
    if text.trim().is_empty() {
        return Ok(None);
    }
    let setting = format!("developer_instructions={}", quoted(text.trim()));
    ensure!(
        setting.len() < ARG_LIMIT,
        "{} is too long for Codex: escaped into one argument it must stay under {} KiB. Shorten it.",
        path.display(),
        ARG_LIMIT / 1024
    );
    Ok(Some(setting))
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

    fn places(dir: &Path) -> Places {
        Places {
            room: dir.join("room/workers"),
            trusted: true,
            global: dir.join("global/workers"),
        }
    }

    #[test]
    fn a_built_in_folder_is_created_once_and_never_overwritten() -> Result<()> {
        let dir = crate::canonical_tempdir()?;
        let global = dir.path().join(FOLDERS);
        for name in ["intern", "junior", "senior", DEFAULT] {
            let text = built_in(name).context("no built-in instructions")?;
            create(&global, name, text)?;
            let found = folder_in(&global, name, true)?.context("missing folder")?;
            for adapter in ["claude", "codex"] {
                options(adapter, &found.path, dir.path(), true)?;
            }
            let instructions = found.path.join(INSTRUCTIONS);
            assert_eq!(fs::read_to_string(&instructions)?, text);
            fs::write(&instructions, "mine")?;
            fs::remove_file(found.path.join(MCP))?;
            create(&global, name, text)?;
            assert_eq!(fs::read_to_string(&instructions)?, "mine");
            assert!(!found.path.join(MCP).exists());
        }
        assert_eq!(fs::read_dir(&global)?.count(), 4);
        assert!(built_in("strict").is_none());
        Ok(())
    }

    /// #384: only a senior has a shell, and each text says what is true for its role.
    #[test]
    fn built_in_instructions_fit_their_role() {
        for role in Role::ALL {
            let text = built_in(role.name()).unwrap();
            let shell = role.capabilities().unrestricted_shell();
            assert_eq!(text.contains("You have no shell."), !shell, "{role}");
            assert_eq!(text.contains("Use the shell"), shell, "{role}");
            assert_eq!(text.contains("test suite or clippy"), shell, "{role}");
            assert!(text.contains("## When to stop"), "{role}");
            assert!(text.contains("## What to report"), "{role}");
        }
    }

    /// #384: the role's folder, then `default`, and the room's own ones before the global ones.
    #[test]
    fn a_call_without_a_name_takes_the_folder_of_its_role_then_default() -> Result<()> {
        let dir = crate::canonical_tempdir()?;
        let mut places = places(dir.path());
        let add = |path: PathBuf| -> Result<()> {
            fs::create_dir_all(&path)?;
            Ok(fs::write(path.join(INSTRUCTIONS), "Mine.")?)
        };
        let found = |places: &Places, role: Role| -> Result<PathBuf> {
            Ok(places.plan(places.for_role(role)?)?.0.path)
        };
        let junior = Role::Contributor;

        // Nothing is there yet: the built-in folder of the role, which planning does not make.
        let global = places.global.clone();
        assert_eq!(found(&places, junior)?, global.join("junior"));
        assert!(!global.exists());

        // The `default` of an older version, unchanged, has nothing of the user's in it.
        create(&global, DEFAULT, built_in(DEFAULT).unwrap())?;
        assert_eq!(found(&places, junior)?, global.join("junior"));
        // One the user edited is used until the role has a folder.
        add(global.join(DEFAULT))?;
        assert_eq!(found(&places, junior)?, global.join(DEFAULT));
        add(global.join("junior"))?;
        assert_eq!(found(&places, junior)?, global.join("junior"));
        assert_eq!(found(&places, Role::Operator)?, global.join(DEFAULT));

        // The room's own folders win, in the same order.
        let room = places.room.clone();
        add(room.join(DEFAULT))?;
        assert_eq!(found(&places, junior)?, room.join(DEFAULT));
        add(room.join("junior"))?;
        assert_eq!(found(&places, junior)?, room.join("junior"));
        assert_eq!(found(&places, Role::Operator)?, room.join(DEFAULT));

        // A named folder wins over both, and is itself the room's one first.
        add(global.join("strict"))?;
        assert_eq!(places.plan("strict")?.0.path, global.join("strict"));
        add(room.join("strict"))?;
        assert_eq!(places.plan("strict")?.0.path, room.join("strict"));

        // An untrusted room gives none.
        places.trusted = false;
        assert_eq!(found(&places, junior)?, global.join("junior"));
        assert_eq!(places.plan("strict")?.0.path, global.join("strict"));
        assert!(places.plan("nope").is_err());
        Ok(())
    }

    #[test]
    fn a_call_makes_the_built_in_folder_it_needs() -> Result<()> {
        let dir = crate::canonical_tempdir()?;
        let places = places(dir.path());
        let (folder, instructions) = places.plan("senior")?;
        let mut worker = WorkerCall {
            folder: Some(folder.clone()),
            ..WorkerCall::default()
        };
        places.settle(&mut worker)?;
        assert_eq!(worker.folder, Some(folder));
        assert_eq!(worker.instructions, instructions);
        assert_eq!(
            fs::read_to_string(places.global.join("senior").join(INSTRUCTIONS))?,
            built_in("senior").unwrap()
        );
        Ok(())
    }

    /// Without the worker login a folder that cannot be made does not stop the call.
    #[cfg(unix)]
    #[test]
    fn a_folder_that_cannot_be_made_only_loses_the_instructions() -> Result<()> {
        let dir = crate::canonical_tempdir()?;
        let places = places(dir.path());
        fs::create_dir(dir.path().join("global"))?;
        std::os::unix::fs::symlink(dir.path().join("gone"), &places.global)?;
        let mut worker = WorkerCall {
            folder: Some(places.plan("senior")?.0),
            note: Some("Not signed in.".into()),
            ..WorkerCall::default()
        };
        let mut signed_in = WorkerCall {
            login: Some("/logins/claude".into()),
            ..worker.clone()
        };
        places.settle(&mut worker)?;
        assert_eq!((worker.folder, worker.instructions), (None, None));
        let note = worker.note.unwrap_or_default();
        assert!(note.starts_with("Not signed in. "), "{note}");
        assert!(note.contains("got no instructions"), "{note}");
        assert!(places.settle(&mut signed_in).is_err());
        Ok(())
    }

    #[test]
    fn reset_goes_back_to_the_built_in_instructions() -> Result<()> {
        let dir = crate::canonical_tempdir()?;
        let global = dir.path().join(FOLDERS);
        // A missing folder is made, so there is nothing to keep.
        let made = reset_in(&global, "junior")?;
        assert_eq!(made.previous, None);
        let text = built_in("junior").unwrap();
        assert_eq!(fs::read_to_string(&made.instructions)?, text);

        fs::write(&made.instructions, "Mine.")?;
        let mcp = global.join("junior").join(MCP);
        fs::write(&mcp, "{\"mcpServers\": {} }")?;
        let back = reset_in(&global, "junior")?;
        assert_eq!(fs::read_to_string(&back.instructions)?, text);
        let previous = back.previous.context("the edited text is gone")?;
        assert_eq!(fs::read_to_string(previous)?, "Mine.");
        assert_eq!(fs::read_to_string(mcp)?, "{\"mcpServers\": {} }");

        assert_eq!(reset_in(&global, "junior")?.previous, None);
        assert!(reset_in(&global, "strict").is_err());
        Ok(())
    }

    /// #384: without the worker login a call still gets its instructions, and Claude leaves the
    /// user's own CLAUDE.md out while it keeps the account's settings.
    #[test]
    fn a_call_without_the_worker_login_gets_only_the_instructions() -> Result<()> {
        let dir = folder(&[
            ("role/instructions.md", "Be brief."),
            ("role/mcp.json", "not read"),
            ("account/settings.json", "not read"),
        ])?;
        let path = |name: &str| dir.path().join(name).display().to_string();
        let role = dir.path().join("role").join(INSTRUCTIONS);
        let mut config = Config {
            config_dir: Some(dir.path().join("account")),
            ..Config::default()
        };
        let instructions = ["--append-system-prompt-file".to_owned(), path_text(&role)?];
        let mut expected = vec!["--setting-sources".to_owned(), "project,local".to_owned()];
        assert_eq!(
            account_options("claude", &config, None)?,
            [
                &expected[..],
                &[
                    "--settings".to_owned(),
                    path_text(&dir.path().join("account").join("settings.json"))?
                ]
            ]
            .concat()
        );
        config.config_dir = Some(path("other").into());
        expected.extend(instructions.clone());
        assert_eq!(account_options("claude", &config, Some(&role))?, expected);
        assert_eq!(personal_files("claude", &config.args), None);

        // The user's own choice of settings in the routing args wins, and the job says so.
        for args in [
            vec!["--settings".to_owned(), "x".to_owned()],
            vec!["--setting-sources=user".to_owned()],
        ] {
            config.args = args;
            assert_eq!(
                account_options("claude", &config, Some(&role))?,
                instructions
            );
            let note = personal_files("claude", &config.args).context("no note")?;
            assert!(note.contains("CLAUDE.md may load"), "{note}");
        }
        config.args.clear();

        assert_eq!(
            account_options("codex", &config, Some(&role))?,
            ["-c", "developer_instructions=\"Be brief.\""]
        );
        for adapter in ["codex", "agy", "opencode", "copilot", "cursor", "devin"] {
            let note = personal_files(adapter, &[]).context("no note")?;
            assert!(note.contains("may load"), "{adapter}: {note}");
            assert!(!note.contains('\n'), "{adapter}: {note}");
        }
        Ok(())
    }

    #[test]
    fn only_agents_without_worker_folders_get_the_instructions_in_the_prompt() -> Result<()> {
        let dir = folder(&[(INSTRUCTIONS, "Be brief.\n"), ("empty.md", " \n")])?;
        let mut config = Config {
            worker: Some(WorkerCall {
                instructions: Some(dir.path().join(INSTRUCTIONS)),
                ..WorkerCall::default()
            }),
            ..Config::default()
        };
        for adapter in ["agy", "opencode", "copilot", "cursor", "devin", "local"] {
            assert_eq!(
                prompt_text(adapter, &config)?.as_deref(),
                Some("Instructions for your role:\n\nBe brief."),
                "{adapter}"
            );
        }
        for adapter in ["claude", "codex"] {
            assert_eq!(prompt_text(adapter, &config)?, None, "{adapter}");
        }
        config.worker = Some(WorkerCall {
            instructions: Some(dir.path().join("empty.md")),
            ..WorkerCall::default()
        });
        assert_eq!(prompt_text("agy", &config)?, None);
        config.worker = None;
        assert_eq!(prompt_text("agy", &config)?, None);
        Ok(())
    }

    /// #384: the prompt drops its fixed parts only for the built-in role texts; a custom,
    /// missing, empty or `default` file keeps them.
    #[test]
    fn builtin_role_matches_only_built_in_role_texts() -> Result<()> {
        let dir = folder(&[
            ("junior.md", built_in("junior").unwrap()),
            ("edited.md", "Be brief."),
            ("default.md", built_in(DEFAULT).unwrap()),
        ])?;
        let worker = |name: &str| WorkerCall {
            instructions: Some(dir.path().join(name)),
            ..WorkerCall::default()
        };
        assert_eq!(
            builtin_role(Some(&worker("junior.md"))),
            Some(Role::Contributor)
        );
        assert_eq!(builtin_role(Some(&worker("edited.md"))), None);
        assert_eq!(builtin_role(Some(&worker("default.md"))), None);
        assert_eq!(builtin_role(None), None);
        // Surrounding whitespace does not make a built-in text custom.
        fs::write(
            dir.path().join("junior.md"),
            format!("{}\n", built_in("junior").unwrap()),
        )?;
        assert_eq!(
            builtin_role(Some(&worker("junior.md"))),
            Some(Role::Contributor)
        );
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
        let note = not_signed_in("claude2");
        assert!(note.contains("`roomia worker login claude2`"), "{note}");
        // Without the worker login only the instructions of the folder were used.
        let call = WorkerCall {
            note: Some(note.clone()),
            folder: Some(Folder {
                name: "junior".into(),
                path: "/workers/junior".into(),
            }),
            instructions: Some("/workers/junior/instructions.md".into()),
            ..WorkerCall::default()
        };
        assert_eq!(
            call.record(),
            Some(json!({
                "login": "account",
                "instructions": "/workers/junior/instructions.md",
                "note": note,
            }))
        );
        let call = WorkerCall {
            login: Some("/logins/claude2".into()),
            folder: Some(Folder {
                name: "a".into(),
                path: "/workers/a".into(),
            }),
            named: true,
            instructions: Some("/workers/a/instructions.md".into()),
            note: None,
            args: vec!["--x".into()],
        };
        assert_eq!(
            call.record(),
            Some(json!({
                "login": "worker",
                "folder": "a",
                "path": "/workers/a",
                "instructions": "/workers/a/instructions.md",
            }))
        );
    }
}
