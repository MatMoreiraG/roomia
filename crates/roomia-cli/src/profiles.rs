//! `roomia profile list/show`, `roomia init [NAME]` and the check that runs before a room comes
//! up. The profile format and the configuration readers live in `roomia_core::profile`; this
//! module adds what needs the user's accounts: resolving the accounts a profile names and
//! checking that its agents are installed.

use std::path::Path;

use anyhow::{Result, bail};
use roomia_core::{
    profile::{self, AccountDir, Check, Profile, Rendered},
    room::Room,
    route::Settings,
};

use crate::{account, instances::Instance};

/// The registered account `agent` names, by its id.
fn account_dir(agent: &str) -> Result<Option<AccountDir>> {
    Ok(account::find(agent)?
        .filter(|account| account.name == agent)
        .map(|account| AccountDir {
            service: account.service,
            dir: account.dir,
        }))
}

/// One line per agent of `profile` that cannot run here.
fn missing_agents(
    profile: &Profile,
    room: &Path,
    workspace: &Path,
    settings: &Settings,
) -> Vec<String> {
    let Some(agents) = &profile.agents else {
        return Vec::new();
    };
    let name = &profile.name;
    agents
        .iter()
        .filter_map(|agent| match Instance::resolve_at(room, settings, agent) {
            Err(error) => Some(format!("profile {name} names agent {agent}: {error:#}")),
            Ok(instance) if !instance.installed_in(workspace) => {
                let commands = instance
                    .commands()
                    .iter()
                    .map(|command| format!("`{}`", command.to_string_lossy()))
                    .collect::<Vec<_>>()
                    .join(" and ");
                Some(format!(
                    "profile {name} names agent {agent}, which is not installed: {commands} not \
                     found on PATH. Install it, or remove {agent} from the profile's agents"
                ))
            }
            Ok(_) => None,
        })
        .collect()
}

fn refuse(what: String, problems: &[String]) -> Result<()> {
    if problems.is_empty() {
        return Ok(());
    }
    let list = problems
        .iter()
        .map(|problem| format!("- {problem}"))
        .collect::<Vec<_>>()
        .join("\n");
    bail!("{what}:\n{list}")
}

/// Refuses to bring a room up while its configuration is invalid, listing every problem: the
/// room's files, its profile, and the profile's agents being installed.
pub fn ensure_room_valid(room: &Room) -> Result<()> {
    let Check {
        mut problems,
        profile,
        settings,
    } = profile::check(room);
    if let (Some(profile), Some(settings)) = (&profile, &settings) {
        problems.extend(missing_agents(
            profile,
            room.path(),
            &room.workspace(),
            settings,
        ));
    }
    refuse(
        format!(
            "the room at {} cannot start until its configuration is fixed",
            room.path().display()
        ),
        &problems,
    )
}

/// The files of a new room at `room` from profile `name`, checked before anything is written.
pub fn render_for_init(name: &str, room: &Path, workspace: &Path) -> Result<Rendered> {
    let profile = Profile::load(name)?;
    let rendered = profile.render(room, account_dir)?;
    let settings = Settings::parse_at(&rendered.routing, room)?;
    refuse(
        format!("profile {name} cannot make a room here"),
        &missing_agents(&profile, room, workspace, &settings),
    )?;
    Ok(rendered)
}

pub fn list() -> Result<()> {
    let default = profile::default_name()?;
    let entries = profile::list()?;
    let width = entries
        .iter()
        .map(|entry| entry.name.len())
        .max()
        .unwrap_or(0);
    for entry in &entries {
        let mark = if entry.name == default { '*' } else { ' ' };
        let text = match (&entry.error, &entry.description) {
            (Some(error), _) => format!("invalid: {error}"),
            (None, Some(description)) => description.clone(),
            (None, None) => String::new(),
        };
        let name = &entry.name;
        let source = &entry.source;
        println!("{mark} {name:width$}  {text} ({source})");
    }
    if !entries.iter().any(|entry| entry.name == default) {
        println!("  default profile {default} was not found");
    }
    println!(
        "* is the default. Profiles live in {}; `roomia init NAME` creates a room.",
        profile::dir()?.display()
    );
    Ok(())
}

pub fn show(name: Option<&str>) -> Result<()> {
    let default = profile::default_name()?;
    let name = name.unwrap_or(&default);
    let (source, text) = profile::read(name)?;
    let note = if name == default { ", the default" } else { "" };
    println!("# profile {name} ({source}{note})");
    print!("{text}");
    if !text.ends_with('\n') {
        println!();
    }
    Profile::parse(name, source, &text)?;
    Ok(())
}
