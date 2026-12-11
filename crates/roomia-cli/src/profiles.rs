//! `roomia profile list/show/set/diff/reset`, `roomia setup`, `roomia init [NAME]` and the check
//! that runs before a room comes up. The profile format and the configuration readers live in
//! `roomia_core::profile`; this module adds what needs the user's accounts (resolving the
//! accounts a profile names, checking that its agents are installed) and the terminal.

use std::{
    io::{BufRead, Write},
    path::Path,
};

use anyhow::{Context, Result, bail};
use roomia_core::{
    accounts::account_dir,
    instances::Instance,
    profile::{
        self, Check, Profile, Rendered,
        custom::{self, shown},
        leader,
        setup::{self, Answer, Draft},
    },
    room::Room,
    route::Settings,
};

/// One line per agent of `profile` that cannot run here. With `readonly`, the login of Cursor and
/// Devin is probed every time and nothing is written (`profile check`); otherwise the answer may
/// come from, and go to, the agent status cache.
fn missing_agents(
    profile: &Profile,
    room: &Path,
    workspace: &Path,
    settings: &Settings,
    readonly: bool,
) -> Vec<String> {
    let Some(agents) = &profile.agents else {
        return Vec::new();
    };
    let name = &profile.name;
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
            false,
        ));
    }
    refuse(
        format!(
            "the room at {} cannot start until its configuration is fixed (roomia did not start \
             it and did not fall back to another profile or to defaults)",
            room.path().display()
        ),
        &problems,
    )?;
    // Keep the difference file current; a room that cannot write it still starts.
    if let Some(profile) = &profile {
        let _ = custom::compare(room.path(), profile, account_dir)
            .and_then(|difference| custom::record(room.path(), &difference));
    }
    Ok(())
}

/// The room's difference from its profile, with the file kept current.
fn difference(room: &Room) -> Result<Option<(Profile, custom::Difference)>> {
    let Some(profile) = leader::room_profile_of(room.path())? else {
        return Ok(None);
    };
    let difference = custom::compare(room.path(), &profile, account_dir)?;
    custom::record(room.path(), &difference)?;
    Ok(Some((profile, difference)))
}

/// `roomia profile diff`: the room's label, then each setting that differs from the profile.
pub fn diff(room: &Room) -> Result<()> {
    let Some((profile, difference)) = difference(room)? else {
        println!("this room has no profile: room.toml has no [profile] name");
        return Ok(());
    };
    println!("{} ({})", difference.label(), profile.source);
    if difference.is_custom() {
        println!(
            "Differs from the profile (kept in {}):",
            room.path().join(custom::FILE).display()
        );
        for setting in &difference.custom {
            println!(
                "  {}: {} here, {} in the profile",
                setting.name(),
                shown(setting.room.as_ref()),
                shown(setting.profile.as_ref())
            );
        }
    }
    if !difference.leader.is_empty() {
        let history = leader::history(room.path())?;
        println!("Changed by the leader (the profile allows it; the room still follows it):");
        for setting in &difference.leader {
            let name = setting.name();
            let last = history
                .iter()
                .rev()
                .find(|change| change.setting == name)
                .map(|change| {
                    format!(
                        " ({} by {}: {})",
                        change.at.format("%Y-%m-%d %H:%M UTC"),
                        change.by,
                        change.reason
                    )
                })
                .unwrap_or_default();
            println!(
                "  {name}: {} here, {} in the profile{last}",
                shown(setting.room.as_ref()),
                shown(setting.profile.as_ref())
            );
        }
    }
    if difference.is_custom() || !difference.leader.is_empty() {
        println!("`roomia profile reset` puts the profile's values back.");
    } else {
        println!("The room matches its profile.");
    }
    Ok(())
}

/// `roomia profile reset`: the profile's values back in the room files.
pub fn reset(room: &Room) -> Result<()> {
    let untouched = "room.toml and routing.toml were not changed, and roomia did not fall back \
                     to another profile";
    let profile = leader::room_profile_of(room.path())
        .with_context(|| format!("the room's profile cannot be applied: {untouched}"))?
        .context("this room has no profile: room.toml has no [profile] name")?;
    let restored = custom::reset(room.path(), &profile, account_dir, "user")
        .with_context(|| format!("profile {} was not applied: {untouched}", profile.name))?;
    if restored.is_empty() {
        println!("the room already matches profile {}", profile.name);
    }
    for setting in &restored {
        println!(
            "{}: {} -> {}",
            setting.name(),
            shown(setting.room.as_ref()),
            shown(setting.profile.as_ref())
        );
    }
    if !restored.is_empty() {
        println!(
            "the room follows profile {} again; logged in {}",
            profile.name,
            room.path().join(leader::LOG).display()
        );
    }
    Ok(())
}

/// `roomia profile set`: a leader change to a setting the profile marks.
pub fn set(room: &Room, setting: &str, value: &str, reason: &str, by: &str) -> Result<()> {
    let change = leader::change(
        room.path(),
        setting,
        leader::value_from_text(value),
        reason,
        by,
    )?;
    let from = change
        .from
        .map_or_else(|| "(not set)".to_owned(), |value| value.to_string());
    let to = change
        .to
        .map_or_else(String::new, |value| value.to_string());
    println!(
        "{setting}: {from} -> {to} (profile {} lets the leader change it); logged in {}",
        change.profile,
        room.path().join(leader::LOG).display()
    );
    Ok(())
}

/// Options of `roomia setup`.
pub struct SetupOptions {
    pub name: Option<String>,
    /// Whether the new profile becomes the default; `None` asks (pre-selected yes).
    pub make_default: Option<bool>,
}

/// Reads answers from `input`; at its end every remaining question keeps its value.
struct Asker<'a, R, W> {
    input: &'a mut R,
    output: &'a mut W,
    /// False: accept every pre-selected answer without asking.
    interactive: bool,
    ended: bool,
}

impl<R: BufRead, W: Write> Asker<'_, R, W> {
    /// The answer to `prompt`, `None` to keep the pre-selected value.
    fn ask(&mut self, prompt: &str, default: &str) -> Result<Option<String>> {
        if !self.interactive || self.ended {
            return Ok(None);
        }
        write!(self.output, "{prompt} [{default}]: ")?;
        self.output.flush()?;
        let mut line = String::new();
        if self.input.read_line(&mut line)? == 0 {
            self.ended = true;
            writeln!(self.output)?;
            return Ok(None);
        }
        let line = line.trim();
        Ok((!line.is_empty()).then(|| line.to_owned()))
    }

    fn yes_no(&mut self, prompt: &str, default: bool) -> Result<bool> {
        loop {
            let shown = if default { "Y/n" } else { "y/N" };
            match self
                .ask(prompt, shown)?
                .map(|answer| answer.to_ascii_lowercase())
            {
                None => return Ok(default),
                Some(answer) if matches!(answer.as_str(), "y" | "yes") => return Ok(true),
                Some(answer) if matches!(answer.as_str(), "n" | "no") => return Ok(false),
                Some(_) => writeln!(self.output, "  answer y or n")?,
            }
        }
    }

    /// Asks until the answer passes `check`.
    fn until<T>(
        &mut self,
        prompt: &str,
        default: &str,
        check: impl Fn(Option<&str>) -> Result<T>,
    ) -> Result<T> {
        loop {
            let answer = self.ask(prompt, default)?;
            match check(answer.as_deref()) {
                Ok(value) => return Ok(value),
                Err(error) if self.interactive && !self.ended => {
                    writeln!(self.output, "  {error:#}")?;
                }
                Err(error) => return Err(error),
            }
        }
    }
}

/// The installed built-in agents, by name.
fn installed_agents(dir: &Path) -> Vec<String> {
    let settings = Settings::default();
    settings
        .agents()
        .filter(|agent| {
            Instance::resolve_at(dir, &settings, agent)
                .is_ok_and(|instance| instance.installed_in(dir))
        })
        .map(str::to_owned)
        .collect()
}

/// The install questionnaire: asks each profile setting with its value pre-selected and the
/// 'leader may change' checkbox off, writes `profiles/NAME.toml` and, when chosen, sets it as the
/// default profile. Not `interactive`, it accepts every pre-selected answer. Returns the name.
pub fn setup(
    options: &SetupOptions,
    input: &mut impl BufRead,
    output: &mut impl Write,
    interactive: bool,
    cwd: &Path,
) -> Result<String> {
    let mut asker = Asker {
        input,
        output,
        interactive,
        ended: false,
    };
    if interactive {
        writeln!(
            asker.output,
            "roomia setup: the settings your rooms start with. Enter keeps the value in brackets; \
             Ctrl-D keeps every remaining one.\nA setting marked 'leader may change' can be \
             changed by the room's leader, and each change is logged; the others are fixed.\n\
             Quota, folder trust, commit or push permission, [tests] and the workspace path are \
             not asked: they stay with you and the project."
        )?;
    }
    let name = match &options.name {
        Some(name) => {
            setup::check_new_name(name)?;
            name.clone()
        }
        None => asker.until("Profile name", setup::DEFAULT_NAME, |answer| {
            let name = answer.unwrap_or(setup::DEFAULT_NAME);
            setup::check_new_name(name)?;
            Ok(name.to_owned())
        })?,
    };
    let description = asker
        .ask("Description", setup::DEFAULT_DESCRIPTION)?
        .unwrap_or_else(|| setup::DEFAULT_DESCRIPTION.into());
    let installed = installed_agents(cwd);
    let agents_default = if installed.is_empty() {
        "all".to_owned()
    } else {
        installed.join(", ")
    };
    let agents = asker.until(
        "Agents in the room (names, or all)",
        &agents_default,
        |answer| setup::parse_agents(answer.unwrap_or(&agents_default)),
    )?;
    if let Some(agents) = &agents {
        let missing: Vec<&str> = agents
            .iter()
            .filter(|agent| !installed.contains(agent))
            .map(String::as_str)
            .collect();
        if !missing.is_empty() {
            writeln!(
                asker.output,
                "  note: {} not installed here (cursor, devin: or not logged in); a room refuses to \
                 start until it is",
                missing.join(", ")
            )?;
        }
    }
    let questions = setup::room_questions();
    let mut answers = Vec::new();
    for question in questions {
        let default = question.default_text();
        let value = asker.until(&question.prompt, &default, |answer| {
            let value = match answer {
                Some(text) => Some(leader::value_from_text(text)),
                None => question.default.clone(),
            };
            if let Some(value) = &value {
                setup::check_answer(&question.setting, value)?;
            }
            Ok(value)
        })?;
        let Some(value) = value else {
            continue;
        };
        let leader_may_change = question.offer
            && asker.yes_no(&format!("  leader may change {}?", question.setting), false)?;
        answers.push(Answer {
            setting: question.setting,
            value,
            leader_may_change,
        });
    }
    let text = Draft {
        description: Some(description),
        agents,
        answers,
    }
    .text()?;
    let make_default = match options.make_default {
        Some(choice) => choice,
        None => asker.yes_no(&format!("Make {name} your default profile?"), true)?,
    };
    let path = setup::save(&name, &text)?;
    writeln!(asker.output, "wrote profile {name} to {}", path.display())?;
    if make_default {
        let config = setup::set_default(&name)?;
        writeln!(
            asker.output,
            "{name} is your default profile ({}); `roomia init` makes a room with it",
            config.display()
        )?;
    } else {
        writeln!(asker.output, "`roomia init {name}` makes a room with it")?;
    }
    Ok(name)
}

/// The files of a new room at `room` from profile `name`, checked before anything is written.
pub fn render_for_init(name: &str, room: &Path, workspace: &Path) -> Result<Rendered> {
    let did = "no room was created, no file was written, and roomia did not fall back to \
               another profile";
    let nothing = || {
        format!(
            "profile {name} was not applied: {did}; `roomia profile check {name}` says what to fix"
        )
    };
    let profile = Profile::load(name).with_context(nothing)?;
    let rendered = profile.render(room, account_dir).with_context(nothing)?;
    let settings = Settings::parse_at(&rendered.routing, room).with_context(nothing)?;
    refuse(
        format!("profile {name} cannot make a room here ({did})"),
        &missing_agents(&profile, room, workspace, &settings, false),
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
    Profile::parse(name, source, &text).with_context(|| {
        format!(
            "profile {name} is invalid; the file is shown above as written, roomia did not \
             change it or fall back to another profile, and no room uses it until it is \
             fixed (`roomia profile check {name}`)"
        )
    })?;
    Ok(())
}

/// Indents every line of `text` by four spaces (a TOML error spans several lines).
fn indented(text: &str) -> String {
    text.lines()
        .map(|line| format!("    {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// `roomia profile check NAME`: two separate answers, read only. "File valid": the profile
/// parses and passes every schema check (a TOML error keeps its line and column). "Ready here":
/// the accounts it names exist and its agents are installed and logged in on this machine,
/// probed without writing the agent status cache or any file. Relative account folders and
/// commands are resolved from `base`. Fails unless both hold, after printing which one failed
/// and what to do.
pub fn check(name: &str, base: &Path) -> Result<()> {
    let default = profile::default_name().unwrap_or_default();
    let note = if name == default { ", the default" } else { "" };
    let loaded = Profile::load(name);
    match &loaded {
        Ok(profile) => println!("profile {name} ({}{note})", profile.source),
        Err(_) => println!("profile {name}{note}"),
    }
    let mut failed = Vec::new();
    match &loaded {
        Ok(_) => println!("file valid: yes"),
        Err(error) => {
            failed.push("file valid");
            println!("file valid: NO\n{}", indented(&format!("{error:#}")));
            let fix = match profile::dir() {
                Ok(dir) if profile::valid_name(name) => {
                    format!(
                        "create or edit {}",
                        dir.join(format!("{name}.toml")).display()
                    )
                }
                _ => "fix the profile name or its file".to_owned(),
            };
            println!("  what to do: {fix}, then run `roomia profile check {name}` again");
        }
    }
    match &loaded {
        Err(_) => println!("ready here: not checked, the file is not valid yet"),
        Ok(profile) => {
            let mut problems = Vec::new();
            match profile
                .render(base, account_dir)
                .and_then(|rendered| Settings::parse_at(&rendered.routing, base))
            {
                Ok(settings) => {
                    problems.extend(missing_agents(profile, base, base, &settings, true));
                }
                Err(error) => problems.push(format!("{error:#}")),
            }
            if problems.is_empty() {
                println!("ready here: yes (accounts exist, agents installed and logged in)");
            } else {
                failed.push("ready here");
                println!("ready here: NO");
                for problem in &problems {
                    println!("  - {}", problem.replace('\n', "\n    "));
                }
            }
        }
    }
    if failed.is_empty() {
        return Ok(());
    }
    bail!(
        "profile {name} is not usable: {} failed; nothing was written and roomia did not fall \
         back to another profile",
        failed.join(" and ")
    )
}
