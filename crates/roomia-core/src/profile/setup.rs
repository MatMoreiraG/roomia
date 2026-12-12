//! The install questionnaire's side that needs no terminal (#67, part 2): the questions with
//! their pre-selected answers, the profile text the answers make, and the two files it writes,
//! `profiles/NAME.toml` (never over an existing one) and `profile.default` in `settings.json`.
//! The CLI (`roomia setup`, and `roomia init` on first run) asks the questions.

use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};

use super::{
    LEADER_MAY_CHANGE, Profile, STANDARD, Source, configured_default, dir,
    leader::{self, RoomFile, never_offered, set_item, target},
    valid_name,
};
use crate::{
    route::valid_agent_name,
    settings::{self, SettingsFile},
};

/// The profile name `roomia setup` offers.
pub const DEFAULT_NAME: &str = "mine";
pub const DEFAULT_DESCRIPTION: &str = "my rooms, from roomia setup";

/// One question: a setting, its pre-selected value and whether it has the 'leader may change'
/// checkbox (pre-selected off: a setting is fixed unless the user ticks it).
#[derive(Clone, Debug)]
pub struct Question {
    pub setting: String,
    pub prompt: String,
    /// `None`: no value unless the user gives one (the provider's default model).
    pub default: Option<toml::Value>,
    /// Whether the checkbox is offered; quota, trust and permissions never are.
    pub offer: bool,
}

impl Question {
    /// The pre-selected value as the user would type it; empty without one.
    pub fn default_text(&self) -> String {
        match &self.default {
            None => String::new(),
            Some(toml::Value::String(text)) => text.clone(),
            Some(value) => value.to_string(),
        }
    }
}

fn question(setting: &str, prompt: &str, default: Option<toml::Value>) -> Question {
    Question {
        setting: setting.into(),
        prompt: prompt.into(),
        default,
        offer: never_offered(setting).is_none(),
    }
}

/// The room questions, with the values the standard profile gives a room.
pub fn room_questions() -> Vec<Question> {
    use toml::Value::{Boolean, Integer, String};
    vec![
        question(
            "room.chairs",
            "Chairs: jobs that run at once",
            Some(Integer(4)),
        ),
        question(
            "workspace.worktrees",
            "Give each writing job its own Git checkout",
            Some(Boolean(true)),
        ),
        question(
            "calls.mode",
            "Calls wait for the reply (sync) or run in the background (background)",
            Some(String("sync".into())),
        ),
        question(
            "calls.timeout",
            "Time a call may take before it is stopped",
            Some(String("10m".into())),
        ),
        question(
            "leader.max_unread",
            "Finished jobs the leader may leave unread before another call",
            Some(Integer(0)),
        ),
        question(
            "merge.sandbox_tests",
            "Run the project's tests in the sandbox",
            Some(Boolean(true)),
        ),
    ]
}

/// Reads the agents answer: names separated by commas or spaces, or `all` for every built-in.
pub fn parse_agents(text: &str) -> Result<Option<Vec<String>>> {
    let names: Vec<String> = text
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect();
    if names.is_empty() || names == ["all"] {
        return Ok(None);
    }
    for name in &names {
        ensure!(valid_agent_name(name), "invalid agent name {name:?}");
    }
    Ok(Some(names))
}

/// A setting the user answered.
#[derive(Clone, Debug)]
pub struct Answer {
    pub setting: String,
    pub value: toml::Value,
    pub leader_may_change: bool,
}

/// The answers of the questionnaire.
#[derive(Clone, Debug, Default)]
pub struct Draft {
    pub description: Option<String>,
    pub agents: Option<Vec<String>>,
    pub answers: Vec<Answer>,
}

impl Draft {
    /// The profile text, checked as a profile.
    pub fn text(&self) -> Result<String> {
        let mut document = toml_edit::DocumentMut::new();
        if let Some(description) = &self.description {
            document["description"] = toml_edit::value(description.as_str());
        }
        if let Some(agents) = &self.agents {
            document["agents"] = toml_edit::value(
                agents
                    .iter()
                    .map(String::as_str)
                    .collect::<toml_edit::Array>(),
            );
        }
        let marked: toml_edit::Array = self
            .answers
            .iter()
            .filter(|answer| answer.leader_may_change)
            .map(|answer| answer.setting.as_str())
            .collect();
        document[LEADER_MAY_CHANGE] = toml_edit::value(marked);
        for answer in &self.answers {
            let (file, mut keys) = target(&answer.setting)?;
            if file == RoomFile::Routing {
                keys.insert(0, "routing".into());
            }
            set_item(&mut document, &keys, super::edit_item(&answer.value)?)?;
        }
        let text = format!(
            "# Made by `roomia setup`. Every setting is fixed unless leader_may_change names it; \
             a leader\n# change is logged in the room's {}. `roomia profile show standard` \
             lists what a profile takes.\n{document}",
            leader::LOG
        );
        Profile::parse("setup", Source::Builtin, &text)?;
        Ok(text)
    }
}

/// Checks one answer alone, so a questionnaire can ask again.
pub fn check_answer(setting: &str, value: &toml::Value) -> Result<()> {
    Draft {
        answers: vec![Answer {
            setting: setting.into(),
            value: value.clone(),
            leader_may_change: false,
        }],
        ..Draft::default()
    }
    .text()
    .map(drop)
}

/// Why `name` cannot name a new profile, if it cannot.
pub fn check_new_name(name: &str) -> Result<PathBuf> {
    check_new_name_in(&dir()?, name)
}

fn check_new_name_in(profiles: &Path, name: &str) -> Result<PathBuf> {
    ensure!(
        valid_name(name),
        "invalid profile name {name:?}: use lowercase letters, digits, - and _"
    );
    ensure!(
        name != STANDARD,
        "standard is roomia's own profile; choose another name"
    );
    let path = profiles.join(format!("{name}.toml"));
    if path.try_exists()? {
        bail!(
            "profile {name} already exists at {}; roomia never rewrites a profile, so choose \
             another name",
            path.display()
        );
    }
    Ok(path)
}

/// Writes a new profile file; refuses to replace one.
pub fn save(name: &str, text: &str) -> Result<PathBuf> {
    save_in(&dir()?, name, text)
}

/// [`save`] into the folder `profiles`.
pub(crate) fn save_in(profiles: &Path, name: &str, text: &str) -> Result<PathBuf> {
    let path = check_new_name_in(profiles, name)?;
    Profile::parse(name, Source::File(path.clone()), text)?;
    fs::create_dir_all(path.parent().context("profile path has no folder")?)?;
    let mut file = match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            bail!("profile {name} already exists at {}", path.display())
        }
        Err(error) => return Err(error).with_context(|| format!("writing {}", path.display())),
    };
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    Ok(path)
}

/// Sets `profile.default` in `settings.json`, keeping the rest of the file and never touching
/// `config.toml`.
pub fn set_default(name: &str) -> Result<PathBuf> {
    Profile::load(name)?;
    let path =
        settings::path().context("HOME or XDG_CONFIG_HOME is required to find settings.json")?;
    set_default_at(&path, name)?;
    ensure!(
        configured_default()?.as_deref() == Some(name),
        "{} does not read back {name} as the default profile",
        path.display()
    );
    Ok(path)
}

fn set_default_at(path: &Path, name: &str) -> Result<()> {
    let mut file = SettingsFile::load(path)?;
    file.set(
        "profile.default",
        serde_json::Value::String(name.to_owned()),
    )
    .with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

/// The marker file that records the Sign in dialog was seen, in the roomia state folder.
const SIGN_IN_SEEN: &str = "first-run-seen";

fn sign_in_seen_path() -> Result<PathBuf> {
    Ok(crate::state::base()?.join(SIGN_IN_SEEN))
}

/// Remembers that the Sign in dialog was seen, creating the state folder if needed.
pub fn mark_sign_in_seen() -> Result<()> {
    let path = sign_in_seen_path()?;
    fs::write(&path, b"").with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

/// Whether the Sign in dialog was seen before.
pub fn sign_in_seen() -> bool {
    sign_in_seen_path().is_ok_and(|path| path.try_exists().unwrap_or(false))
}

/// Whether this is the first run: no default profile chosen, no profile of the user's, and the
/// Sign in dialog not seen yet.
pub fn first_run() -> Result<bool> {
    if sign_in_seen() || configured_default()?.is_some() {
        return Ok(false);
    }
    Ok(super::list()?
        .iter()
        .all(|entry| entry.source == Source::Builtin))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepting_every_default_gives_a_valid_profile_like_standard() -> Result<()> {
        let answers = room_questions()
            .into_iter()
            .filter_map(|question| {
                Some(Answer {
                    value: question.default?,
                    setting: question.setting,
                    leader_may_change: false,
                })
            })
            .collect();
        let text = Draft {
            description: Some(DEFAULT_DESCRIPTION.into()),
            agents: None,
            answers,
        }
        .text()?;
        let profile = Profile::parse("mine", Source::Builtin, &text)?;
        assert!(profile.leader_may_change.is_empty());
        assert!(text.contains("[room]\nchairs = 4\n"), "{text}");
        assert!(
            !text.contains("[routing.claude]"),
            "no routing overrides asked: {text}"
        );
        Ok(())
    }

    #[test]
    fn marks_and_bad_answers() -> Result<()> {
        let text = Draft {
            description: None,
            agents: Some(vec!["codex".into()]),
            answers: vec![
                Answer {
                    setting: "room.chairs".into(),
                    value: toml::Value::Integer(3),
                    leader_may_change: true,
                },
                Answer {
                    setting: "routing.codex.weight".into(),
                    value: toml::Value::Integer(4),
                    leader_may_change: true,
                },
            ],
        }
        .text()?;
        let profile = Profile::parse("mine", Source::Builtin, &text)?;
        assert_eq!(
            profile.leader_may_change,
            ["room.chairs", "routing.codex.weight"]
        );
        assert!(check_answer("room.chairs", &toml::Value::Integer(0)).is_err());
        assert!(check_answer("calls.timeout", &toml::Value::String("soon".into())).is_err());
        assert!(check_answer("calls.timeout", &toml::Value::String("5m".into())).is_ok());
        assert!(
            !room_questions()
                .iter()
                .find(|question| question.setting == "merge.sandbox_tests")
                .is_some_and(|question| question.offer)
        );
        Ok(())
    }

    #[test]
    fn agents_answer() -> Result<()> {
        assert_eq!(parse_agents("")?, None);
        assert_eq!(parse_agents("all")?, None);
        assert_eq!(
            parse_agents("codex, claude2 opencode")?,
            Some(vec!["codex".into(), "claude2".into(), "opencode".into()])
        );
        assert!(parse_agents("../x").is_err());
        Ok(())
    }

    #[test]
    fn sign_in_seen_marker_lives_in_the_state_folder() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let _state = crate::state::test_state::StateHome::set(dir.path().join("state"));
        assert!(!sign_in_seen());
        mark_sign_in_seen()?;
        assert!(sign_in_seen());
        let state = dir.path().join("state").canonicalize()?;
        assert!(state.join("roomia").join(SIGN_IN_SEEN).is_file());
        Ok(())
    }

    #[test]
    fn set_default_writes_settings_json_keeping_other_keys_and_leaving_config_toml_alone()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let toml_path = dir.path().join("config.toml");
        let json_path = dir.path().join("settings.json");
        fs::write(&toml_path, "# keep\n[profile]\ndefault = \"old\"\n")?;
        fs::write(
            &json_path,
            "{\"poll\": {\"room_ms\": 500}, \"future\": {\"a\": 1}}\n",
        )?;
        set_default_at(&json_path, "mine")?;
        assert_eq!(
            fs::read_to_string(&toml_path)?,
            "# keep\n[profile]\ndefault = \"old\"\n"
        );
        let saved: serde_json::Value = serde_json::from_str(&fs::read_to_string(&json_path)?)?;
        assert_eq!(saved["profile"]["default"], "mine");
        assert_eq!(saved["poll"]["room_ms"], 500);
        assert_eq!(saved["future"]["a"], 1);
        assert_eq!(
            super::super::configured_default_in(dir.path())?.as_deref(),
            Some("mine")
        );
        Ok(())
    }
}
