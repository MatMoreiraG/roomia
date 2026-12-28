//! `roomia profile list/show/set/diff/reset/keep/apply/save-as`, `roomia room get/set`,
//! `roomia setup`, `roomia init [NAME]` and the check that runs before a room comes up. The profile format, configuration readers and agent
//! checks live in `roomia_core::profile`.

use std::{
    io::{BufRead, Write},
    path::Path,
};

use anyhow::{Context, Result, bail, ensure};
use roomia_core::{
    accounts::account_dir,
    instances::Instance,
    profile::{
        self, Check, Profile, ROOM_TABLES, Rendered,
        custom::{self, Seen, shown},
        fields::{self, FieldKind},
        leader,
        setup::{self, Answer, Draft},
    },
    roles,
    room::Room,
    route::Settings,
    sandbox_ack,
    vault::Vault,
};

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
        problems.extend(profile.missing_agents(room.path(), &room.workspace(), settings, false));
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

/// Who `roomia room set` and `roomia profile keep/apply/save-as` are logged as.
const BY_CLI: &str = "user (cli)";

/// `roomia room get KEY`: the room's value of one setting. A room.toml setting shows the value in
/// effect; a routing setting shows what routing.toml holds. Without KEY, every setting.
pub fn room_get(room: &Room, key: Option<&str>) -> Result<()> {
    match key {
        Some(key) => println!("{}", room_value(room, key)?),
        None => {
            for (key, value) in room_values(room)? {
                println!("{key} = {value}");
            }
        }
    }
    Ok(())
}

/// Every room.toml setting, then every key routing.toml holds, as [`room_value`] shows them.
fn room_values(room: &Room) -> Result<Vec<(String, String)>> {
    let profile = leader::room_profile_of(room.path()).ok().flatten();
    let mut values: Vec<(String, String)> =
        fields::for_room(room.path(), profile.as_ref(), account_dir)?
            .into_iter()
            .map(|row| {
                let value = shown_value(room, &row.key, row.value);
                (row.key, value)
            })
            .collect();
    if !values.iter().any(|(key, _)| key == "vault.wiki") {
        values.push((
            "vault.wiki".to_owned(),
            shown_value(room, "vault.wiki", None),
        ));
    }
    let mut tables = vec![("routing".to_owned(), routing_table(room)?)];
    while let Some((prefix, table)) = tables.pop() {
        for (name, value) in table {
            let key = format!("{prefix}.{name}");
            match value {
                toml::Value::Table(table) => tables.push((key, table)),
                value => {
                    let value = shown_value(room, &key, Some(value));
                    values.push((key, value));
                }
            }
        }
    }
    Ok(values)
}

fn routing_table(room: &Room) -> Result<toml::Table> {
    let text = Seen::read(room.path())?.routing_text().to_owned();
    let mut document: toml_edit::DocumentMut = text.parse().context("reading routing.toml")?;
    roles::canonicalize_routing(document.as_table_mut());
    toml::from_str(&document.to_string()).context("reading routing.toml")
}

fn shown_value(room: &Room, key: &str, value: Option<toml::Value>) -> String {
    match value {
        Some(toml::Value::String(text)) => text,
        Some(value) => value.to_string(),
        // The one wiki switch outside the field list; unset means on.
        None if key == "vault.wiki" => Vault::at(room.path(), &room.workspace()).wiki().to_string(),
        None => match fields::room_field(key) {
            Some(field) => format!("(not set; default: {})", field.default.listing_text()),
            None => "(not set)".to_owned(),
        },
    }
}

fn room_value(room: &Room, key: &str) -> Result<String> {
    let key = roles::current_setting(key);
    let parts: Vec<&str> = key.split('.').collect();
    let routing = parts[0] == "routing";
    ensure!(
        parts.len() >= if routing { 3 } else { 2 }
            && parts.iter().all(|part| !part.is_empty())
            && (routing || ROOM_TABLES.contains(&parts[0])),
        "{key:?} is not a setting: name one such as room.chairs, vault.wiki or routing.claude.weight"
    );
    let value = if routing {
        let table = routing_table(room)?;
        let mut value = table.get(parts[1]);
        for part in &parts[2..] {
            value = value.and_then(|value| value.get(part));
        }
        value.cloned()
    } else {
        let profile = leader::room_profile_of(room.path()).ok().flatten();
        fields::for_room(room.path(), profile.as_ref(), account_dir)?
            .into_iter()
            .find(|row| row.key == key.as_ref())
            .and_then(|row| row.value)
    };
    Ok(shown_value(room, &key, value))
}

/// `text` as the value of `key`: TOML, a bare word being a string. A setting that holds text
/// keeps a number or `true` as written.
fn setting_value(key: &str, text: &str) -> toml::Value {
    let value = leader::value_from_text(text);
    let takes_text = fields::room_field(key)
        .is_some_and(|field| matches!(field.kind, FieldKind::Text | FieldKind::Choice(_)));
    if takes_text && !value.is_str() {
        toml::Value::String(text.to_owned())
    } else {
        value
    }
}

/// After a write of the user's: brings the difference file up to date and names the agents whose
/// senior role now needs the user's confirmation. The write is done, so a failure here is quiet.
pub(crate) fn after_write(room: &Room) {
    let _ = difference(room);
    let unconfirmed = || -> Result<Vec<String>> {
        let routing = Settings::load(room.path())?;
        let policy = roles::Policy::load(room)?;
        let mut agents = Vec::new();
        for agent in sandbox_ack::senior_without_sandbox(&routing, &policy, policy.trusted) {
            if sandbox_ack::needs_confirmation(&agent, room, &routing, &policy)? {
                agents.push(agent);
            }
        }
        Ok(agents)
    };
    for agent in unconfirmed().unwrap_or_default() {
        eprintln!(
            "{agent} can run senior without a sandbox and is not confirmed: run `roomia sandbox \
             confirm {agent}`"
        );
    }
}

/// `roomia room set KEY VALUE`, as the app's Room and Settings pages write it.
pub fn room_set(room: &Room, key: &str, value: &str) -> Result<()> {
    let seen = Seen::read(room.path())?;
    let change = custom::set_one(room.path(), key, setting_value(key, value), &seen, BY_CLI)?;
    let shown = |value: Option<serde_json::Value>| {
        value.map_or_else(|| "(not set)".to_owned(), |value| value.to_string())
    };
    println!(
        "{}: {} -> {}",
        change.setting,
        shown(change.from),
        shown(change.to)
    );
    after_write(room);
    Ok(())
}

/// `roomia profile keep NAME`: the room on another profile, keeping its values.
pub fn keep(room: &Room, name: &str) -> Result<()> {
    let seen = Seen::read(room.path())?;
    custom::link(room.path(), &Profile::load(name)?, &seen, BY_CLI)?;
    println!("the room is on profile {name} and keeps its values");
    after_write(room);
    Ok(())
}

/// `roomia profile apply NAME`: the room on another profile, taking every one of its values.
/// Refused when an agent of the profile is not ready here.
pub fn apply(room: &Room, name: &str) -> Result<()> {
    let seen = Seen::read(room.path())?;
    let profile = Profile::load(name)?;
    let rendered = profile.render(room.path(), account_dir)?;
    let settings = Settings::parse_at(&rendered.routing, room.path())?;
    refuse(
        format!("profile {name} was not applied and nothing was changed"),
        &profile.missing_agents(room.path(), &room.workspace(), &settings, true),
    )?;
    let restored = custom::apply(room.path(), &profile, account_dir, &seen, BY_CLI)?;
    for setting in &restored {
        println!(
            "{}: {} -> {}",
            setting.name(),
            shown(setting.room.as_ref()),
            shown(setting.profile.as_ref())
        );
    }
    println!("the room follows profile {name}");
    after_write(room);
    Ok(())
}

/// `roomia profile save-as NAME`: the room's settings as a new profile, which the room then
/// follows.
pub fn save_as(room: &Room, name: &str) -> Result<()> {
    let seen = Seen::read(room.path())?;
    let base = match leader::room_profile_of(room.path()) {
        Ok(Some(profile)) => profile,
        _ => Profile::load(profile::STANDARD)?,
    };
    let path = profile::save_as(room.path(), &base, account_dir, name, None)?;
    custom::link(room.path(), &Profile::load(name)?, &seen, BY_CLI)?;
    println!(
        "saved profile {name} to {}; the room is on it",
        path.display()
    );
    after_write(room);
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
/// 'leader may change' checkbox off, writes `profiles/NAME.toml` and, when chosen, sets
/// `profile.default` in `settings.json`. In noninteractive mode it accepts every pre-selected
/// answer. Returns the profile name.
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
        &profile.missing_agents(room, workspace, &settings, false),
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
                    problems.extend(profile.missing_agents(base, base, &settings, true));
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

// The CLI runs writes only from the user's own terminal, which a test process lacks, so the
// writes are tested here and the refusal in `tests/profiles.rs`.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_set_writes_what_room_get_reads_and_refuses_what_the_readers_refuse() -> Result<()> {
        let (_state_dir, _state) = crate::temp_state();
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path().join("room"))?;
        for (key, value) in [
            ("room.chairs", "7"),
            ("vault.wiki", "false"),
            ("vault.wiki_agent", "codex"),
            ("routing.codex.weight", "9"),
        ] {
            room_set(&room, key, value)?;
            assert_eq!(room_value(&room, key)?, value, "{key}");
        }
        let before = Seen::read(room.path())?;
        for (key, value) in [("room.chairs", "0"), ("room.chair", "2"), ("chairs", "2")] {
            assert!(room_set(&room, key, value).is_err(), "{key} = {value}");
        }
        assert!(room_value(&room, "chairs").is_err());
        assert_eq!(Seen::read(room.path())?, before);
        Ok(())
    }

    #[test]
    fn keep_holds_the_rooms_values_and_apply_takes_the_profiles() -> Result<()> {
        let (_state_dir, _state) = crate::temp_state();
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path().join("room"))?;
        room_set(&room, "room.chairs", "7")?;
        keep(&room, profile::STANDARD)?;
        assert_eq!(room_value(&room, "room.chairs")?, "7");
        let followed = leader::room_profile_of(room.path())?.context("no profile")?;
        assert_eq!(followed.name, profile::STANDARD);
        apply(&room, profile::STANDARD)?;
        assert_ne!(room_value(&room, "room.chairs")?, "7");
        Ok(())
    }
}
