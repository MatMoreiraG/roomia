use std::{
    env, fs,
    io::{self, IsTerminal},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use roomia_core::{room::Room, settings::SettingsFile, trust};

#[cfg(test)]
use super::args::{Action, Cli, TestsAction};
#[cfg(test)]
use super::test_support::temp_state;
use super::{
    args::{
        HardwareAction, LanguagesAction, LessonAction, ProfileAction, RoomSettingAction,
        SettingsAction, ThemeAction,
    },
    common::{human_command, user_command},
};
use crate::{app_parity, languages, lesson_log, profiles, providers, statusline};
#[cfg(test)]
use clap::Parser;
#[cfg(test)]
use roomia_core::call_policy::RoomPolicy;

fn trust_path(path: Option<PathBuf>, room_path: Option<&Path>) -> Result<PathBuf> {
    match (path, room_path) {
        (Some(path), _) => Ok(path),
        (None, Some(room)) => Ok(Room::open(room)?.workspace()),
        (None, None) => Ok(env::current_dir()?),
    }
}

/// `roomia settings list [--all]`: one line per setting, grouped by file, an advanced one marked.
fn print_settings(out: &mut impl io::Write, all: bool) -> Result<()> {
    let mut file = "";
    for row in roomia_core::settings::listing(all) {
        if row.file != file {
            if !file.is_empty() {
                writeln!(out)?;
            }
            file = row.file;
            writeln!(out, "{file}")?;
        }
        let mark = if row.advanced { "  [advanced]" } else { "" };
        writeln!(
            out,
            "  {}{mark}  default: {}  {}",
            row.key, row.default, row.help
        )?;
    }
    if !all {
        writeln!(
            out,
            "\nRun `roomia settings list --all` to include advanced settings."
        )?;
    }
    Ok(())
}

pub(crate) fn statusline_command(
    standalone: bool,
    no_color: bool,
    room_path: &Path,
    explicit_room: Option<&Path>,
) -> Result<()> {
    if standalone {
        statusline::standalone(Room::open(room_path)?.path(), no_color)?;
    } else {
        providers::claude_code::statusline::run(explicit_room, no_color);
    }
    Ok(())
}

pub(crate) fn setup_command(
    name: Option<String>,
    yes: bool,
    ask: bool,
    no_default: bool,
    cwd: &Path,
) -> Result<()> {
    human_command()?;
    let interactive = ask || (!yes && io::stdin().is_terminal());
    let options = profiles::SetupOptions {
        name,
        make_default: if no_default {
            Some(false)
        } else if interactive {
            None
        } else {
            Some(true)
        },
    };
    profiles::setup(
        &options,
        &mut io::stdin().lock(),
        &mut io::stdout(),
        interactive,
        cwd,
    )?;
    Ok(())
}

pub(crate) fn lessons_command(action: LessonAction, room_path: &Path) -> Result<()> {
    let room = Room::open(room_path)?;
    match action {
        LessonAction::Add { agent, text, job } => {
            let result = lesson_log::add(&room, &agent, &text, job.as_deref())?;
            println!("{}", serde_json::to_string_pretty(&result)?);
        }
        LessonAction::Review { agent } => {
            print!("{}", lesson_log::review(&room, &agent)?.display());
        }
        LessonAction::Promote { agent, text, user } => {
            let result = lesson_log::promote(&room, &agent, &text, user)?;
            println!("{}", serde_json::to_string_pretty(&result)?);
        }
    }
    Ok(())
}

pub(crate) fn lesson_command(agent: String, lesson: String, room_path: &Path) -> Result<()> {
    let result = lesson_log::add(&Room::open(room_path)?, &agent, &lesson, None)?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

pub(crate) fn trust_command(path: Option<PathBuf>, explicit_room: Option<&Path>) -> Result<()> {
    // Trust lets a folder's settings widen what agents may do, so it is the user's to give.
    user_command()?;
    println!(
        "trusted {}",
        trust::set(&trust_path(path, explicit_room)?, true)?.display()
    );
    Ok(())
}

pub(crate) fn trust_list() -> Result<()> {
    for path in trust::entries()? {
        println!("{}", path.display());
    }
    Ok(())
}

pub(crate) fn untrust_command(path: Option<PathBuf>, explicit_room: Option<&Path>) -> Result<()> {
    human_command()?;
    println!(
        "untrusted {}",
        trust::set(&trust_path(path, explicit_room)?, false)?.display()
    );
    Ok(())
}

pub(crate) fn languages_command(action: Option<LanguagesAction>, room_path: &Path) -> Result<()> {
    // Listing and scanning read `<room>/languages` from any existing folder.
    let room_dir = room_path.is_dir().then_some(room_path);
    let text = match action.unwrap_or(LanguagesAction::List) {
        LanguagesAction::List => languages::list(room_dir)?,
        LanguagesAction::Approve { id } => languages::approve(&Room::open(room_path)?, &id)?,
        LanguagesAction::Scan { files } => languages::scan(room_dir, &files)?,
    };
    print!("{text}");
    Ok(())
}

pub(crate) fn profile_command(action: ProfileAction, cwd: &Path, room_path: &Path) -> Result<()> {
    match action {
        ProfileAction::List => profiles::list()?,
        ProfileAction::Show { name } => profiles::show(name.as_deref())?,
        ProfileAction::Check { name } => profiles::check(&name, cwd)?,
        ProfileAction::Diff => profiles::diff(&Room::open(room_path)?)?,
        ProfileAction::Reset => {
            human_command()?;
            profiles::reset(&Room::open(room_path)?)?;
        }
        ProfileAction::Keep { name } => {
            user_command()?;
            profiles::keep(&Room::open(room_path)?, &name)?;
        }
        ProfileAction::Apply { name } => {
            user_command()?;
            profiles::apply(&Room::open(room_path)?, &name)?;
        }
        ProfileAction::SaveAs { name } => {
            user_command()?;
            profiles::save_as(&Room::open(room_path)?, &name)?;
        }
        ProfileAction::Set {
            setting,
            value,
            reason,
            by,
        } => {
            anyhow::ensure!(
                env::var_os("ROOMIA_ROLE").is_none(),
                "only the room's leader may change a room setting"
            );
            profiles::set(&Room::open(room_path)?, &setting, &value, &reason, &by)?;
        }
    }
    Ok(())
}

pub(crate) fn room_setting_command(action: RoomSettingAction, room_path: &Path) -> Result<()> {
    anyhow::ensure!(
        room_path.join("room.toml").is_file(),
        "there is no room here: run `roomia init` to create one"
    );
    match action {
        RoomSettingAction::Get { key } => {
            profiles::room_get(&Room::open(room_path)?, key.as_deref())
        }
        RoomSettingAction::Set { key, value } => {
            user_command()?;
            profiles::room_set(&Room::open(room_path)?, &key, &value)
        }
        RoomSettingAction::Unset { key } => {
            user_command()?;
            app_parity::room_unset(&Room::open(room_path)?, &key)
        }
    }
}

pub(crate) fn settings_command(action: SettingsAction) -> Result<()> {
    match action {
        SettingsAction::List { all } => {
            print_settings(&mut io::stdout().lock(), all)?;
        }
        SettingsAction::Get { key } => {
            println!("{}", SettingsFile::load_default()?.get_text(&key)?);
        }
        SettingsAction::Set { key, value } => {
            user_command()?;
            SettingsFile::load_default()?.set_text(&key, &value)?;
        }
        SettingsAction::Unset { key } => {
            user_command()?;
            SettingsFile::load_default()?.unset_key(&key)?;
        }
    }
    Ok(())
}

/// `theme.toml` in the roomia config folder, the default theme; other themes are in `themes/`
/// beside it.
fn default_theme_path() -> Result<PathBuf> {
    Ok(roomia_core::settings::path()
        .context("no config folder: HOME is not set")?
        .with_file_name(roomia_core::settings::THEME_FILE))
}

pub(crate) fn theme_command(action: ThemeAction) -> Result<()> {
    use roomia_core::settings::{THEME_FILE_KEY, file_label, theme_files};

    let default = default_theme_path()?;
    let files = theme_files(&default);
    match action {
        ThemeAction::List => {
            let chosen = SettingsFile::load_default()?.get_text(THEME_FILE_KEY)?;
            let mark = |selected: bool| if selected { "*" } else { " " };
            println!("{} default", mark(chosen.is_empty()));
            for name in &files {
                println!("{} {}", mark(*name == chosen), file_label(name));
            }
        }
        ThemeAction::Show => {
            let chosen = SettingsFile::load_default()?.get_text(THEME_FILE_KEY)?;
            let (label, path) = if chosen.is_empty() {
                ("default", default)
            } else {
                (
                    file_label(&chosen),
                    default.with_file_name("themes").join(&chosen),
                )
            };
            println!("theme: {label}");
            println!("file: {}", path.display());
            match fs::read_to_string(&path) {
                Ok(text) => print!("\n{text}"),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    println!("The file does not exist.");
                }
                Err(error) => {
                    return Err(error).with_context(|| format!("reading {}", path.display()));
                }
            }
        }
        ThemeAction::Set { name } => {
            user_command()?;
            let mut settings = SettingsFile::load_default()?;
            if name == "default" {
                settings.unset_key(THEME_FILE_KEY)?;
            } else {
                let file = files
                    .iter()
                    .find(|file| **file == name || file_label(file) == name)
                    .with_context(|| format!("no theme {name}; `roomia theme list` shows them"))?;
                settings.set_text(THEME_FILE_KEY, file)?;
            }
        }
    }
    Ok(())
}

pub(crate) fn hardware_command(action: HardwareAction) -> Result<()> {
    use roomia_core::settings::{
        HARDWARE_FILE, PERFORMANCE, TomlFile, check_hardware_text, hardware_value,
    };

    let path = roomia_core::settings::path()
        .context("no config folder: HOME is not set")?
        .with_file_name(HARDWARE_FILE);
    match action {
        HardwareAction::Show => {
            let file = TomlFile::load(&path)?;
            println!("file: {}", path.display());
            for row in PERFORMANCE {
                match file.get(row.key).and_then(|item| item.as_value()) {
                    Some(value) => {
                        let value = value
                            .as_str()
                            .map_or_else(|| value.to_string().trim().to_owned(), str::to_owned);
                        println!("{} = {value}", row.key);
                    }
                    None => println!("{} (not set; default: {})", row.key, row.default),
                }
            }
        }
        HardwareAction::Set { key, value } => {
            user_command()?;
            let value = hardware_value(&key, &value).map_err(anyhow::Error::msg)?;
            TomlFile::load(&path)?.set(&key, value, check_hardware_text)?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn tests_detect_previews_then_writes_without_replacing_existing_settings() -> Result<()> {
    use roomia_core::test_runner::detect_config;

    let dir = tempfile::tempdir()?;
    let project = dir.path().join("project");
    let sub = project.join("web.app");
    fs::create_dir_all(&sub)?;
    fs::write(project.join("Cargo.toml"), "[workspace]\nmembers = []\n")?;
    fs::write(
        sub.join("package.json"),
        r#"{"scripts":{"test":"echo ok"}}"#,
    )?;
    let _state = temp_state();
    let room = Room::init_with_workspace(dir.path().join("room"), Some(&project))?;
    let path = room.path().join("room.toml");
    let original = fs::read_to_string(&path)?
        + "\n# Test settings\n[tests]\ncommand = ''\nenv = { CI = '1' }\n";
    fs::write(&path, &original)?;

    for args in [
        &["roomia", "tests", "detect"][..],
        &["roomia", "tests", "detect", "--write"],
    ] {
        let Action::Tests {
            action: TestsAction::Detect { write },
        } = Cli::try_parse_from(args)?.command
        else {
            unreachable!()
        };
        assert_eq!(write, args.contains(&"--write"));
        let proposal = detect_config(&room, write)?;
        assert!(proposal.starts_with("[tests]\n"));
        let proposal_file = dir.path().join("room.toml");
        fs::write(proposal_file, &proposal)?;
        let tests = RoomPolicy::load(dir.path())?.tests;
        assert_eq!(
            tests.command,
            "cargo check --workspace && cargo test --workspace"
        );
        assert_eq!(tests.folders[Path::new("web.app")], "npm test");
        if !write {
            assert_eq!(fs::read_to_string(&path)?, original);
        }
    }
    let written = fs::read_to_string(&path)?;
    assert!(written.contains("# Test settings"));
    let tests = RoomPolicy::load(room.path())?.tests;
    assert_eq!(
        tests.command,
        "cargo check --workspace && cargo test --workspace"
    );
    assert_eq!(tests.folders[Path::new("web.app")], "npm test");
    assert_eq!(tests.env["CI"], "1");

    let custom = written.replace(
        "cargo check --workspace && cargo test --workspace",
        "cargo test --locked",
    );
    fs::write(&path, &custom)?;
    detect_config(&room, true)?;
    assert_eq!(fs::read_to_string(path)?, custom);
    Ok(())
}
