//! Room profiles (#67): a named set of room settings that a new room is made from.
//!
//! A profile is one TOML file, `profiles/NAME.toml` under the user's roomia config directory
//! ([`crate::quota::config_root`], so `$XDG_CONFIG_HOME/roomia` or `~/.config/roomia`), plus the
//! built-in [`STANDARD`] profile shipped in `profiles/standard.toml`. It holds every room setting:
//!
//! - `description`: one line for `roomia profile list`.
//! - `agents = ["claude", "codex"]`: the agents in the room. Each must be installed, or the room
//!   refuses to start; built-in agents left out are written to routing.toml as disabled. Without
//!   the list every built-in agent is in and routing skips the missing ones, as before profiles.
//! - the room.toml tables ([`ROOM_TABLES`]) with the room.toml keys, including `[workspace] path`,
//!   `[tests]`, `[check]`, `[posture] leader`, `[limits.AGENT]` and `[vault]`.
//! - `[routing.AGENT]`: the routing.toml keys of an agent. A registered account (`claude2`) needs
//!   no `adapter`; its adapter and directory come from the user's account list at `roomia init`.
//! - `leader_may_change = ["room.chairs"]`: the 'leader may change' checkbox of each setting
//!   ([`leader`]). Each named setting must have a value in the profile. Quota, folder trust and
//!   the sandbox, commit or push permission, `[tests]`, the workspace path and `[posture] leader`
//!   are never offered to the leader even though a profile may set them.
//!
//! The room keeps its own `profile` link and `[languages]` approvals and proposals. Profiles
//! also refuse an account's `config_dir` (derived from `roomia account`) and legacy
//! `routing.AGENT.limits` (use `[limits.AGENT]`).
//!
//! `roomia init [NAME]` renders the profile into the new room's room.toml and routing.toml
//! ([`Profile::render`]) and records the profile in room.toml as `[profile] name = "NAME"`
//! (top-level `profile = "NAME"` is also accepted). The room files stay the place every reader
//! looks, so nothing else changes; the profile file is never rewritten. Before a room comes up,
//! [`check`] runs every room configuration reader and loads the room's profile, and the CLI adds
//! [`Profile::missing_agents`].
//!
//! Part 2:
//! - [`setup`]: the install questionnaire's files: `profiles/NAME.toml` and
//!   `profile.default` in `settings.json`, which [`default_name`] reads (with `config.toml` as a
//!   fallback).
//! - [`leader`]: a leader change to a marked setting, written to the room file and logged (what,
//!   when, why, by whom) in the room's `profile-changes.jsonl`; a fixed setting is refused.
//! - [`custom`]: compares the room files with [`Profile::render`]. Differences in fixed settings
//!   make the room 'profile X (custom)'; they are kept in the room's `profile-custom.toml`, which
//!   links to the profile, and `reset` goes back. The app's Room tab writes one setting at a time
//!   through it (`set_one`, `reset_one`, `link`, `apply`), and [`save_as`] keeps a room's settings
//!   as a new profile.
//! - [`fields`]: the Room tab's field list and values compared against the room's profile.

pub mod custom;
pub mod fields;
pub mod leader;
pub mod setup;

use std::{
    collections::BTreeSet,
    fmt, fs, io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};

use crate::{
    call_policy::{RoomPolicy, field, known_fields},
    instances::Instance,
    quota::config_root,
    roles,
    room::Room,
    route::{self, Settings, valid_agent_name},
    settings::{self, SettingsFile},
    vault::Vault,
};

/// The profile roomia ships; it gives the settings a room had before profiles existed.
pub const STANDARD: &str = "standard";
const STANDARD_TEXT: &str = include_str!("../profiles/standard.toml");

/// The room.toml tables a profile may set.
pub const ROOM_TABLES: [&str; 18] = [
    "room",
    "workspace",
    "calls",
    "mcp",
    "merge",
    "tests",
    "check",
    "leader",
    "accounts",
    "limits",
    "lessons",
    "statusline",
    "on_finish",
    "posture",
    "sandbox",
    "protect",
    "roles",
    Vault::SETTINGS_TABLE,
];

/// Top-level names accepted by the room.toml readers, including room-owned tables.
pub(crate) const ROOM_TOML_TABLES: [&str; 20] = [
    "room",
    "workspace",
    "calls",
    "mcp",
    "merge",
    "tests",
    "check",
    "leader",
    "accounts",
    "limits",
    "lessons",
    "statusline",
    "on_finish",
    "posture",
    "sandbox",
    "protect",
    "roles",
    Vault::SETTINGS_TABLE,
    "profile",
    "languages",
];

const NOT_IN_PROFILES: [(&str, &str); 2] = [
    (
        "profile",
        "profile belongs in a room's room.toml, not in a profile",
    ),
    (
        "languages",
        "[languages] holds local test command approvals and proposals",
    ),
];

/// The 'leader may change' checkbox: the settings (`room.chairs`) the leader may change.
pub const LEADER_MAY_CHANGE: &str = "leader_may_change";

const ROUTING_LIMITS: &str =
    "legacy routing limits are not part of a profile: set [limits.ACCOUNT] instead";
const ACCOUNTS: &str = "an account's directory is not part of a profile: name the account (for \
                        example claude2) and roomia takes its directory from `roomia account`";

/// Whether `name` can name a profile file: lowercase letters, digits, `-` and `_`.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"-_".contains(&byte))
}

/// The folder of the user's profiles.
pub fn dir() -> Result<PathBuf> {
    Ok(config_root()
        .context("HOME or XDG_CONFIG_HOME is required to find profiles")?
        .join("profiles"))
}

/// Where a profile's text came from: the built-in standard profile or a file in the profiles
/// folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    Builtin,
    File(PathBuf),
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Builtin => f.write_str("built into roomia"),
            Self::File(path) => write!(f, "{}", path.display()),
        }
    }
}

/// A profile's text and where it came from, without checking its settings.
pub fn read(name: &str) -> Result<(Source, String)> {
    ensure!(
        valid_name(name),
        "invalid profile name {name:?}: use lowercase letters, digits, - and _"
    );
    if name == STANDARD {
        return Ok((Source::Builtin, STANDARD_TEXT.to_owned()));
    }
    let path = dir()?.join(format!("{name}.toml"));
    match fs::read_to_string(&path) {
        Ok(text) => Ok((Source::File(path), text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => bail!(
            "no profile named {name}: {} does not exist (`roomia profile list` shows the profiles)",
            path.display()
        ),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

/// The user's default profile: `profile.default` in `settings.json`, falling back to
/// `[profile] default` in `config.toml`, else [`STANDARD`]. The install questionnaire
/// ([`setup`]) sets it.
pub fn default_name() -> Result<String> {
    Ok(configured_default()?.unwrap_or_else(|| STANDARD.into()))
}

/// The user `config.toml`, kept as a fallback for `[profile] default`.
pub fn config_file() -> Option<PathBuf> {
    config_root().map(|root| root.join("config.toml"))
}

/// `profile.default` in `settings.json`, falling back to `[profile] default` in `config.toml`,
/// when set.
pub fn configured_default() -> Result<Option<String>> {
    let Some(dir) = config_root() else {
        return Ok(None);
    };
    configured_default_in(&dir)
}

pub(crate) fn configured_default_in(dir: &Path) -> Result<Option<String>> {
    let settings_path = dir.join(settings::FILE_NAME);
    let file = SettingsFile::load(&settings_path)?;
    if file.explicit("profile.default").is_some() {
        return Ok(Some(file.settings().profile.default.clone()));
    }
    let path = dir.join("config.toml");
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    let default = (|| -> Result<Option<String>> {
        let mut root: toml::Table = toml::from_str(&text)?;
        let Some(mut table) = field::<toml::Table>(&mut root, "profile")? else {
            return Ok(None);
        };
        let name = field::<String>(&mut table, "default")?;
        known_fields(&table, "profile")?;
        if let Some(name) = &name {
            ensure!(
                valid_name(name),
                "invalid profile name {name:?} in profile.default"
            );
        }
        Ok(name)
    })()
    .with_context(|| format!("reading {}", path.display()))?;
    Ok(default)
}

/// One line of `roomia profile list`.
pub struct Entry {
    pub name: String,
    pub source: Source,
    pub description: Option<String>,
    /// Why the profile cannot be used, when it cannot.
    pub error: Option<String>,
}

/// The standard profile, then the user's profiles by name, each checked.
pub fn list() -> Result<Vec<Entry>> {
    list_in(&dir()?)
}

/// [`list`] for the profiles folder `dir`.
pub fn list_in(dir: &Path) -> Result<Vec<Entry>> {
    let entry = |name: String, source: Source, checked: Result<Option<String>>| {
        let (description, error) = match checked {
            Ok(description) => (description, None),
            Err(error) => (None, Some(format!("{error:#}"))),
        };
        Entry {
            name,
            source,
            description,
            error,
        }
    };
    let describe = |name: &str, source: Source, text: &str| {
        Profile::parse(name, source, text).map(|profile| profile.description)
    };
    let mut entries = vec![entry(
        STANDARD.into(),
        Source::Builtin,
        describe(STANDARD, Source::Builtin, STANDARD_TEXT),
    )];
    let mut files = match fs::read_dir(dir) {
        Ok(files) => files
            .map(|file| Ok(file?.path()))
            .collect::<io::Result<Vec<_>>>()?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error).with_context(|| format!("reading {}", dir.display())),
    };
    files.retain(|path| path.extension().is_some_and(|ext| ext == "toml"));
    files.sort();
    for path in files {
        let name = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default();
        let source = Source::File(path.clone());
        let checked = if !valid_name(&name) {
            Err(anyhow::anyhow!(
                "not a valid profile name: use lowercase letters, digits, - and _"
            ))
        } else if name == STANDARD {
            Err(anyhow::anyhow!(
                "standard is roomia's own profile; give this file another name"
            ))
        } else {
            fs::read_to_string(&path)
                .map_err(anyhow::Error::from)
                .and_then(|text| describe(&name, source.clone(), &text))
        };
        entries.push(entry(name, source, checked));
    }
    Ok(entries)
}

impl Entry {
    /// Whether the profile file is valid: it parses and every setting passes its check.
    pub fn valid(&self) -> bool {
        self.error.is_none()
    }
}

/// One profile in the folder and whether its file is valid.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State {
    pub name: String,
    pub valid: bool,
    /// Why the file is invalid (a parse error keeps its line and column); `None` when valid.
    pub reason: Option<String>,
}

/// The name, valid flag and reason of every profile, in [`list`] order (standard, then the
/// user's by name), so a caller can show invalid profiles with their reason instead of leaving
/// them out. It only reads files; "ready here" (accounts, installed agents) is not part of it.
pub fn states() -> Result<Vec<State>> {
    states_in(&dir()?)
}

/// [`states`] for the profiles folder `dir`.
pub fn states_in(dir: &Path) -> Result<Vec<State>> {
    Ok(list_in(dir)?
        .into_iter()
        .map(|entry| State {
            valid: entry.valid(),
            name: entry.name,
            reason: entry.error,
        })
        .collect())
}

/// A checked profile.
#[derive(Debug)]
pub struct Profile {
    pub name: String,
    pub source: Source,
    pub description: Option<String>,
    /// The agents in the room; `None` keeps every built-in agent.
    pub agents: Option<Vec<String>>,
    /// The settings the leader may change (`room.chairs`); every other setting is fixed.
    pub leader_may_change: Vec<String>,
    /// The room.toml tables.
    room: toml::Table,
    /// `[routing.AGENT]` tables by agent.
    routing: toml::Table,
}

/// A registered account a profile names, as `roomia account` knows it.
pub struct AccountDir {
    pub service: String,
    pub dir: PathBuf,
}

/// The files a new room gets from a profile.
pub struct Rendered {
    pub room: String,
    pub routing: String,
}

fn built_in(agent: &str) -> bool {
    Settings::default().adapter(agent) == Some(agent)
}

/// An agent table without `adapter` whose name is not a built-in agent names a registered account.
fn names_account(agent: &str, table: Option<&toml::Table>) -> bool {
    !built_in(agent) && table.is_none_or(|table| !table.contains_key("adapter"))
}

impl Profile {
    /// Reads and checks the profile named `name`, from the built-in standard text or the user's
    /// profile folder.
    pub fn load(name: &str) -> Result<Self> {
        let (source, text) = read(name)?;
        Self::parse(name, source, &text)
    }

    /// Checks profile text already at hand, with errors prefixed by the profile name.
    pub fn parse(name: &str, source: Source, text: &str) -> Result<Self> {
        Self::parse_text(name, source, text).with_context(|| format!("profile {name}"))
    }

    fn parse_text(name: &str, source: Source, text: &str) -> Result<Self> {
        let mut root: toml::Table = toml::from_str(text)?;
        let description = field::<String>(&mut root, "description")?;
        let agents = field::<Vec<String>>(&mut root, "agents")
            .context("agents must be an array of agent names")?;
        if let Some(agents) = &agents {
            ensure!(!agents.is_empty(), "agents must name at least one agent");
            let mut seen = BTreeSet::new();
            for agent in agents {
                ensure!(
                    valid_agent_name(agent),
                    "invalid agent name {agent:?} in agents"
                );
                ensure!(seen.insert(agent), "agents names {agent} twice");
            }
        }
        let leader_may_change = field::<Vec<String>>(&mut root, LEADER_MAY_CHANGE)
            .with_context(|| {
                format!("{LEADER_MAY_CHANGE} must be an array of settings such as \"room.chairs\"")
            })?
            .unwrap_or_default();
        for (table, reason) in NOT_IN_PROFILES {
            ensure!(!root.contains_key(table), "{reason}");
        }
        if let Some(value) = root.get("workspace") {
            ensure!(
                value.is_table(),
                "workspace must be a table; use [workspace] path = \"...\""
            );
        }
        let routing: toml::Table = field(&mut root, "routing")
            .context("routing must hold one table per agent")?
            .unwrap_or_default();
        for (key, value) in &root {
            ensure!(
                ROOM_TABLES.contains(&key.as_str()),
                "unknown setting {key}; a profile takes description, agents, [routing.AGENT] and \
                 the room.toml tables {}",
                ROOM_TABLES.join(", ")
            );
            ensure!(value.is_table(), "{key} must be a table");
        }
        // The room settings go through the readers the room uses.
        check_room_settings(&root)?;
        let mut own = toml::Table::new();
        for (agent, value) in &routing {
            let table = value
                .as_table()
                .with_context(|| format!("routing.{agent} must be a table"))?;
            ensure!(
                valid_agent_name(agent),
                "invalid agent name {agent:?} in routing"
            );
            ensure!(
                !table.contains_key("limits"),
                "routing.{agent}.limits: {ROUTING_LIMITS}"
            );
            ensure!(
                !table.contains_key("config_dir"),
                "routing.{agent}.config_dir: {ACCOUNTS}"
            );
            if let Some(agents) = &agents {
                ensure!(
                    agents.contains(agent),
                    "[routing.{agent}] is for an agent missing from agents"
                );
                ensure!(
                    table.get("enabled") != Some(&toml::Value::Boolean(false)),
                    "routing.{agent}.enabled = false contradicts agents, which puts {agent} in \
                     the room"
                );
            }
            if !names_account(agent, Some(table)) {
                own.insert(agent.clone(), value.clone());
            }
        }
        // Account tables are checked by `render`, once the account's adapter is known.
        Settings::parse_at(&toml::to_string(&own)?, Path::new("/"))?;
        leader::check_marks(&leader_may_change, &root, &routing)?;
        Ok(Self {
            name: name.into(),
            source,
            description,
            agents,
            leader_may_change,
            room: root,
            routing,
        })
    }

    /// Whether the profile marks `setting` as one the leader may change.
    pub fn leader_may_change(&self, setting: &str) -> bool {
        self.leader_may_change
            .iter()
            .any(|marked| marked == setting)
    }

    /// The value this profile sets for a dotted room setting (e.g. `"room.chairs"`), if set.
    pub fn room_value(&self, setting: &str) -> Option<&toml::Value> {
        let keys: Vec<&str> = setting.split('.').collect();
        leader::lookup(&self.room, &keys)
    }

    pub(crate) fn room_table(&self) -> &toml::Table {
        &self.room
    }

    pub(crate) fn routing_table(&self) -> &toml::Table {
        &self.routing
    }

    /// One line per explicitly listed agent that cannot run here. With `readonly`, the login of
    /// Cursor and Devin is probed every time without using the status cache. Otherwise the
    /// answer may come from, and go to, that cache.
    pub fn missing_agents(
        &self,
        room: &Path,
        workspace: &Path,
        settings: &Settings,
        readonly: bool,
    ) -> Vec<String> {
        let Some(agents) = &self.agents else {
            return Vec::new();
        };
        let name = &self.name;
        agents
            .iter()
            .filter_map(|agent| {
                let instance = match Instance::resolve_at(room, settings, agent) {
                    Ok(instance) => instance,
                    Err(error) => {
                        return Some(format!("profile {name} names agent {agent}: {error:#}"));
                    }
                };
                let logged_out = if readonly {
                    instance.logged_out_readonly(workspace)
                } else {
                    instance.logged_out(workspace)
                };
                if logged_out {
                    return Some(format!(
                        "profile {name} names agent {agent}, which is not logged in: `agent status` \
                         failed. Log in with `agent login`, or remove {agent} from the profile's agents"
                    ));
                }
                let installed = if readonly {
                    instance.commands_found(workspace)
                } else {
                    instance.installed_in(workspace)
                };
                (!installed).then(|| {
                    let commands = instance
                        .commands()
                        .iter()
                        .map(|command| format!("`{}`", command.to_string_lossy()))
                        .collect::<Vec<_>>()
                        .join(" and ");
                    format!(
                        "profile {name} names agent {agent}, which is not installed: {commands} not \
                         found on PATH. Install it, or remove {agent} from the profile's agents"
                    )
                })
            })
            .collect()
    }

    /// The room.toml and routing.toml of a new room at `room`. `account` looks up an agent the
    /// profile names that is neither built in nor given an adapter.
    pub fn render(
        &self,
        room: &Path,
        account: impl Fn(&str) -> Result<Option<AccountDir>>,
    ) -> Result<Rendered> {
        let name = &self.name;
        let mut room_text = roles::ROOM_DEFAULTS.to_owned();
        room_text.push_str(&format!(
            "\n# This room was created from profile {name} ({}).\n# The settings below come \
             from it; the commented ones above are the defaults.\n",
            self.source
        ));
        let mut pointer = toml::Table::new();
        pointer.insert(
            "profile".into(),
            toml::Value::Table(toml::Table::from_iter([(
                "name".to_owned(),
                toml::Value::String(name.clone()),
            )])),
        );
        room_text.push_str(&toml::to_string(&pointer)?);
        if !self.room.is_empty() {
            room_text.push('\n');
            room_text.push_str(&toml::to_string(&self.room)?);
        }
        RoomPolicy::parse(&room_text).context("room.toml from the profile")?;

        let mut document: toml_edit::DocumentMut = route::DEFAULT_CONFIG.parse()?;
        let listed = self.agents.iter().flatten();
        let accounts: BTreeSet<&String> = self
            .routing
            .iter()
            .filter(|(agent, value)| names_account(agent, value.as_table()))
            .map(|(agent, _)| agent)
            .chain(listed.filter(|agent| names_account(agent, None)))
            .collect();
        for agent in accounts {
            let found = account(agent)?.with_context(|| {
                format!(
                    "profile {name} names {agent}, which is neither a built-in agent nor an \
                     account on this machine: add it with `roomia account add SERVICE --name \
                     {agent}` or give [routing.{agent}] an adapter"
                )
            })?;
            let table = table_mut(&mut document, agent)?;
            table.insert("adapter", toml_edit::value(found.service));
            table.insert(
                "config_dir",
                toml_edit::value(
                    found
                        .dir
                        .to_str()
                        .context("account directory is not UTF-8")?,
                ),
            );
        }
        for (agent, value) in &self.routing {
            let settings = value.as_table().context("routing entry must be a table")?;
            let table = table_mut(&mut document, agent)?;
            for (key, value) in settings {
                table.insert(key, edit_item(value)?);
            }
        }
        if let Some(agents) = &self.agents {
            for agent in Settings::default().agents() {
                if !agents.iter().any(|listed| listed == agent) {
                    table_mut(&mut document, agent)?.insert("enabled", toml_edit::value(false));
                }
            }
        }
        let routing = document.to_string();
        Settings::parse_at(&routing, room).context("routing.toml from the profile")?;
        Ok(Rendered {
            room: room_text,
            routing,
        })
    }
}

/// "Save as profile": writes the room's settings ([`custom::profile_text`]: `base`, the room's
/// profile, with the room's differences) as the new profile `name`, through [`setup::save`], which
/// never replaces a profile. The room itself is not changed; [`custom::link`] moves it to the new
/// profile. Returns the new file.
pub fn save_as(
    room: &Path,
    base: &Profile,
    account: impl Fn(&str) -> Result<Option<AccountDir>>,
    name: &str,
    description: Option<&str>,
) -> Result<PathBuf> {
    save_as_in(&dir()?, room, base, account, name, description)
}

pub(crate) fn save_as_in(
    profiles: &Path,
    room: &Path,
    base: &Profile,
    account: impl Fn(&str) -> Result<Option<AccountDir>>,
    name: &str,
    description: Option<&str>,
) -> Result<PathBuf> {
    let text = custom::profile_text(room, base, account, description)?;
    setup::save_in(profiles, name, &text)
}

/// Runs the room.toml readers over a parsed room.toml or a profile's room tables.
fn check_room_settings(root: &toml::Table) -> Result<()> {
    let text = toml::to_string(root)?;
    RoomPolicy::parse(&text)?;
    roles::Policy::from_table(root.clone(), true)?;
    crate::call_policy::sandbox_settings(&mut root.clone())?;
    crate::lessons::max_lines_in(&text)?;
    crate::quota::limits::validate_room_limits(root)?;
    Vault::validate_settings(root)?;
    if let Some(toml::Value::Table(posture)) = root.get("posture")
        && let Some(value) = posture.get("leader")
    {
        ensure!(value.is_str(), "invalid posture.leader: expected a string");
    }
    Ok(())
}

fn table_mut<'a>(
    document: &'a mut toml_edit::DocumentMut,
    agent: &str,
) -> Result<&'a mut dyn toml_edit::TableLike> {
    document
        .entry(agent)
        .or_insert(toml_edit::Item::Table(toml_edit::Table::new()))
        .as_table_like_mut()
        .with_context(|| format!("[{agent}] must be a table"))
}

fn edit_item(value: &toml::Value) -> Result<toml_edit::Item> {
    let mut wrapper = toml::Table::new();
    wrapper.insert("value".into(), value.clone());
    let mut document: toml_edit::DocumentMut = toml::to_string(&wrapper)?.parse()?;
    document
        .remove("value")
        .context("could not convert a profile value")
}

/// The profile a room.toml points to with `profile = "NAME"` or `[profile] name = "NAME"`.
pub fn room_profile(text: &str) -> Result<Option<String>> {
    let mut root: toml::Table = toml::from_str(text)?;
    let Some(value) = root.remove("profile") else {
        return Ok(None);
    };
    let name = match value {
        toml::Value::String(name) => name,
        toml::Value::Table(mut table) => {
            let name = field::<String>(&mut table, "name")?
                .context("[profile] needs name = \"PROFILE\"")?;
            known_fields(&table, "profile")?;
            name
        }
        _ => bail!("profile must be a profile name string or a [profile] table"),
    };
    ensure!(
        valid_name(&name),
        "invalid profile name {name:?} in [profile]"
    );
    Ok(Some(name))
}

/// What [`check`] found.
pub struct Check {
    /// Every problem that keeps the room from starting, one line each.
    pub problems: Vec<String>,
    /// The room's profile, when it points to one that loads.
    pub profile: Option<Profile>,
    /// routing.toml, when it reads.
    pub settings: Option<Settings>,
}

/// Runs every reader of the room's configuration and loads its profile, collecting all problems
/// instead of stopping at the first. The CLI adds the check that the profile's agents are
/// installed, which needs the account list.
pub fn check(room: &Room) -> Check {
    let path = room.path();
    let mut problems = Vec::new();
    let mut note = |result: Result<()>| {
        if let Err(error) = result {
            problems.push(format!("{error:#}"));
        }
    };
    let config = path.join("room.toml");
    let parsed = match fs::read_to_string(&config) {
        Ok(text) => match toml::from_str::<toml::Table>(&text) {
            Ok(table) => Some((text, table)),
            Err(error) => {
                note(Err(error).with_context(|| format!("reading {}", config.display())));
                None
            }
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Some((String::new(), toml::Table::new()))
        }
        Err(error) => {
            note(Err(error).with_context(|| format!("reading {}", config.display())));
            None
        }
    };
    let mut profile = None;
    if let Some((text, table)) = parsed {
        let context = || format!("reading {}", config.display());
        note(RoomPolicy::load(path).map(drop));
        note(roles::Policy::load(room).map(drop).with_context(context));
        note(
            crate::call_policy::sandbox_home(path)
                .map(drop)
                .with_context(context),
        );
        note(
            crate::lessons::max_lines_in(&text)
                .map(drop)
                .with_context(context),
        );
        note(crate::quota::limits::validate_room_limits(&table).with_context(context));
        match room_profile(&text).with_context(context) {
            Ok(Some(name)) => match Profile::load(&name) {
                Ok(loaded) => profile = Some(loaded),
                Err(error) => note(Err(error).with_context(|| {
                    format!(
                        "room.toml points to profile {name}; restore the profile or remove \
                         [profile] from room.toml"
                    )
                })),
            },
            Ok(None) => {}
            Err(error) => note(Err(error)),
        }
    }
    let settings = match Settings::load(path) {
        Ok(settings) => Some(settings),
        Err(error) => {
            note(Err(error));
            None
        }
    };
    Check {
        problems,
        profile,
        settings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<Profile> {
        Profile::parse("test", Source::Builtin, text)
    }

    #[test]
    fn states_give_each_profile_its_valid_flag_and_reason() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join("good.toml"), "description = \"ok\"\n")?;
        fs::write(
            dir.path().join("typo.toml"),
            "description = \"ok\"\nbogus = 1\n",
        )?;
        fs::write(
            dir.path().join("syntax.toml"),
            "description = \"ok\"\nagents = [\n",
        )?;
        fs::write(dir.path().join("Bad Name.toml"), "")?;
        fs::write(dir.path().join("notes.txt"), "not a profile")?;
        let states = states_in(dir.path())?;
        let state = |name: &str| {
            states
                .iter()
                .find(|state| state.name == name)
                .unwrap_or_else(|| panic!("{name} missing from {states:?}"))
        };
        assert!(state(STANDARD).valid && state(STANDARD).reason.is_none());
        assert!(state("good").valid && state("good").reason.is_none());
        for name in ["typo", "syntax", "Bad Name"] {
            assert!(!state(name).valid, "{name} should be invalid");
            assert!(state(name).reason.is_some(), "{name} has no reason");
        }
        // The parse error keeps its line.
        let reason = state("syntax").reason.as_deref().unwrap_or_default();
        assert!(
            reason.contains("line 3") || reason.contains("line 2"),
            "{reason}"
        );
        assert!(reason.starts_with("profile syntax"), "{reason}");
        assert_eq!(states.len(), 5, "{states:?}");
        Ok(())
    }

    fn no_accounts(_: &str) -> Result<Option<AccountDir>> {
        Ok(None)
    }

    #[test]
    fn room_toml_tables_are_profile_settings_or_documented_exceptions() {
        for table in ROOM_TOML_TABLES {
            let excepted = NOT_IN_PROFILES.iter().any(|(name, _)| *name == table);
            assert_ne!(
                ROOM_TABLES.contains(&table),
                excepted,
                "{table} must be in ROOM_TABLES or have a reason in NOT_IN_PROFILES"
            );
        }
        for table in ROOM_TABLES {
            assert!(
                ROOM_TOML_TABLES.contains(&table),
                "unknown room table {table}"
            );
        }
        for (table, reason) in NOT_IN_PROFILES {
            assert!(
                ROOM_TOML_TABLES.contains(&table),
                "unknown exception {table}"
            );
            assert!(!reason.trim().is_empty(), "missing reason for {table}");
        }
    }

    #[test]
    fn standard_renders_the_files_a_room_had_before_profiles() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let legacy = Room::init(dir.path().join("legacy"))?;
        let profile = Profile::load(STANDARD)?;
        assert_eq!(profile.source, Source::Builtin);
        assert!(profile.agents.is_none());
        let rendered = profile.render(dir.path(), no_accounts)?;
        assert_eq!(
            rendered.routing,
            fs::read_to_string(legacy.path().join("routing.toml"))?
        );
        assert!(rendered.room.starts_with(roles::ROOM_DEFAULTS));
        assert_eq!(room_profile(&rendered.room)?.as_deref(), Some(STANDARD));
        Ok(())
    }

    #[test]
    fn renders_room_settings_agents_and_accounts() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let login = dir.path().join("claude2-login");
        fs::create_dir(&login)?;
        let profile = parse(
            r#"
description = "small"
agents = ["claude", "claude2", "opencode"]
[room]
chairs = 2
[workspace]
worktrees = false
[roles]
operator = false
[routing.claude]
weight = 5
tiers = ["junior", "senior"]
[routing.claude2]
weight = 3
"#,
        )?;
        assert_eq!(profile.description.as_deref(), Some("small"));
        let rendered = profile.render(dir.path(), |agent| {
            Ok((agent == "claude2").then(|| AccountDir {
                service: "claude".into(),
                dir: login.clone(),
            }))
        })?;
        let policy = RoomPolicy::parse(&rendered.room)?;
        assert_eq!(policy.chairs, 2);
        assert_eq!(policy.worktrees, Some(false));
        assert!(!roles::Policy::from_table(toml::from_str(&rendered.room)?, true)?.operator);
        assert_eq!(room_profile(&rendered.room)?.as_deref(), Some("test"));
        let settings = Settings::parse_at(&rendered.routing, dir.path())?;
        assert_eq!(settings.ranking("claude").map(|(_, _, w)| w), Some(5));
        assert_eq!(settings.adapter("claude2"), Some("claude"));
        assert_eq!(settings.ranking("claude2").map(|(_, _, w)| w), Some(3));
        assert_eq!(
            settings.config_dir("claude2"),
            Some(login.canonicalize()?.as_path())
        );
        let routing: toml::Table = toml::from_str(&rendered.routing)?;
        for agent in ["codex", "agy", "copilot", "cursor", "devin", "local"] {
            assert_eq!(
                routing[agent]["enabled"],
                toml::Value::Boolean(false),
                "{agent} is out"
            );
        }
        assert!(routing["claude"].get("enabled").is_none());
        // The commented defaults stay in routing.toml for reference.
        assert!(rendered.routing.contains("# weight = 3"));
        Ok(())
    }

    #[test]
    fn unknown_account_is_refused_at_render() -> Result<()> {
        let profile = parse("agents = [\"claude9\"]\n")?;
        let error = profile
            .render(Path::new("/"), no_accounts)
            .err()
            .context("should fail")?;
        assert!(
            format!("{error:#}").contains("roomia account add"),
            "{error:#}"
        );
        Ok(())
    }

    #[test]
    fn accepts_workspace_path_tests_check_limits_and_posture_leader() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let profile = parse(
            r#"
[workspace]
path = "."
[tests]
command = "cargo test --workspace"
[check]
enabled = true
max_resumes = 3
stop_without_progress = false
token_budget = false
error_lines = 5
[posture]
leader = "claude2"
[limits.claude]
five_hour_cap = 60
weekly_cap = 80
"#,
        )?;
        let rendered = profile.render(dir.path(), no_accounts)?;
        let policy = RoomPolicy::parse(&rendered.room)?;
        assert_eq!(policy.tests.command, "cargo test --workspace");
        assert!(policy.check.enabled);
        assert_eq!(policy.check.max_resumes, 3);
        assert!(!policy.check.stop_without_progress);
        assert!(!policy.check.token_budget);
        assert_eq!(policy.check.error_lines, 5);
        assert_eq!(
            profile.room_value("workspace.path"),
            Some(&toml::Value::String(".".into()))
        );
        assert_eq!(
            profile.room_value("posture.leader"),
            Some(&toml::Value::String("claude2".into()))
        );
        assert_eq!(
            profile.room_value("limits.claude.weekly_cap"),
            Some(&toml::Value::Integer(80))
        );
        Ok(())
    }

    #[test]
    fn refuses_invalid_and_disallowed_settings_with_reasons() {
        for (text, reason) in [
            (
                "[routing.codex]\nlimits = { weekly = 50 }\n",
                "legacy routing limits",
            ),
            ("workspace = \"/x\"\n", "[workspace] path"),
            ("[workspace]\npath = \"\"\n", "must not be empty"),
            ("[limits.claude]\nweekly_cap = 101\n", "1 to 100"),
            ("[limits.claude]\nunknown = 1\n", "unknown key"),
            ("[check]\nerror_lines = 0\n", "error_lines"),
            ("[posture]\nleader = 123\n", "posture.leader"),
            (
                "[routing.claude2]\nconfig_dir = \"/x\"\n",
                "account's directory",
            ),
            ("[rooom]\nchairs = 2\n", "unknown setting rooom"),
            (
                "[languages.approved]\nrust = 'cargo check'\n",
                "local test command approvals and proposals",
            ),
            ("[room]\nchairs = 0\n", "chairs must be positive"),
            ("[room]\nchair = 2\n", "unknown setting room.chair"),
            (
                "[vault]\ngarden_daily_token = 20000000\n",
                "unknown setting vault.garden_daily_token",
            ),
            ("[calls]\ntimeout = \"soon\"\n", "timeout"),
            ("[routing.codex]\nweight = \"high\"\n", "weight"),
            ("[routing.nope]\nadapter = \"nope\"\n", "unknown adapter"),
            ("[sandbox]\nhome = \"open\"\n", "home"),
            ("[lessons]\nmax_lines = 0\n", "max_lines"),
            ("[roles]\noperator = \"yes\"\n", "roles.operator"),
            ("agents = []\n", "at least one"),
            ("agents = [\"codex\", \"codex\"]\n", "twice"),
            (
                "agents = [\"codex\"]\n[routing.claude]\nweight = 5\n",
                "missing from agents",
            ),
            (
                "agents = [\"codex\"]\n[routing.codex]\nenabled = false\n",
                "contradicts agents",
            ),
            (
                "leader_may_change = [\"room.chairs\"]\n",
                "which the profile does not set",
            ),
            ("leader_may_change = \"room.chairs\"\n", "must be an array"),
            (
                "leader_may_change = [\"merge.sandbox_tests\"]\n[merge]\nsandbox_tests = true\n",
                "never offered",
            ),
            (
                "leader_may_change = [\"roles.operator\"]\n[roles]\noperator = true\n",
                "user's trust choices",
            ),
            (
                "leader_may_change = [\"limits.claude.weekly_cap\"]\n[limits.claude]\nweekly_cap = 50\n",
                "quota",
            ),
            (
                "leader_may_change = [\"tests.command\"]\n[tests]\ncommand = \"cargo test\"\n",
                "never offered",
            ),
            (
                "leader_may_change = [\"workspace.path\"]\n[workspace]\npath = \".\"\n",
                "never offered",
            ),
            (
                "leader_may_change = [\"posture.leader\"]\n[posture]\nleader = \"claude2\"\n",
                "never offered",
            ),
            (
                "leader_may_change = [\"room\"]\n[room]\nchairs = 2\n",
                "is not a setting",
            ),
            ("[profile]\nname = \"x\"\n", "room.toml"),
            ("profile = \"x\"\n", "room.toml"),
            ("[room\n", "TOML"),
        ] {
            let error = format!("{:#}", parse(text).expect_err(text));
            assert!(
                error.to_lowercase().contains(&reason.to_lowercase()),
                "{text:?} gave {error:?}"
            );
            assert!(error.starts_with("profile test"), "{error}");
        }
    }

    #[test]
    fn room_pointer_takes_only_a_valid_name() -> Result<()> {
        assert_eq!(room_profile("[room]\nchairs = 2\n")?, None);
        assert_eq!(
            room_profile("[profile]\nname = \"mine\"\n")?.as_deref(),
            Some("mine")
        );
        assert_eq!(
            room_profile("profile = \"mine\"\n[room]\nchairs = 2\n")?.as_deref(),
            Some("mine")
        );
        assert!(room_profile("profile = \"../x\"\n").is_err());
        assert!(room_profile("profile = 123\n").is_err());
        assert!(room_profile("[profile]\n").is_err());
        assert!(room_profile("[profile]\nname = \"../x\"\n").is_err());
        assert!(room_profile("[profile]\nname = \"x\"\ncustom = \"d.toml\"\n").is_err());
        Ok(())
    }

    #[test]
    fn names_are_file_safe() {
        for good in ["standard", "issue-67-part1", "a_b", "9"] {
            assert!(valid_name(good), "{good}");
        }
        for bad in ["", "-x", "_x", "A", "a/b", "a.b", "..", &"x".repeat(65)] {
            assert!(!valid_name(bad), "{bad}");
        }
    }

    #[test]
    fn configured_default_reads_settings_json_before_config_toml() -> Result<()> {
        // Only settings.json.
        let json_only = tempfile::tempdir()?;
        fs::write(
            json_only.path().join("settings.json"),
            r#"{"profile": {"default": "from-json"}}"#,
        )?;
        assert_eq!(
            configured_default_in(json_only.path())?.as_deref(),
            Some("from-json")
        );

        // Only config.toml.
        let toml_only = tempfile::tempdir()?;
        fs::write(
            toml_only.path().join("config.toml"),
            "[profile]\ndefault = \"from-toml\"\n",
        )?;
        assert_eq!(
            configured_default_in(toml_only.path())?.as_deref(),
            Some("from-toml")
        );

        // Both present with a conflict: settings.json wins.
        let both = tempfile::tempdir()?;
        fs::write(
            both.path().join("config.toml"),
            "[profile]\ndefault = \"from-toml\"\n",
        )?;
        fs::write(
            both.path().join("settings.json"),
            r#"{"profile": {"default": "from-json"}}"#,
        )?;
        assert_eq!(
            configured_default_in(both.path())?.as_deref(),
            Some("from-json")
        );

        // settings.json without profile.default falls back to config.toml.
        fs::write(
            both.path().join("settings.json"),
            r#"{"poll": {"room_ms": 500}}"#,
        )?;
        assert_eq!(
            configured_default_in(both.path())?.as_deref(),
            Some("from-toml")
        );
        Ok(())
    }
}
