use super::super::settings_roles::{SeniorWithoutSandbox, Step};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{env, fs, process::Command};

use super::*;
use roomia_core::{call_policy::RoomPolicy, settings::BUDGET_FIELDS};

mod choosers;
mod misc;
mod room_page;
mod rows;
mod senior;
mod tabs;

fn mapped_row(kind: RowKind) -> Row {
    Row {
        key: "test.key",
        label: "Test",
        kind,
        advanced: false,
        default: "",
        restart: false,
        help: "",
        unit: "",
    }
}

/// Runs `action` on the room as `page` read it.
fn run(action: RoomAction, page: &RoomPage) -> anyhow::Result<()> {
    let current = page.profile.as_deref();
    action.run(&page.room, Some(page.seen.clone()), current)
}

/// Reruns one test with a private home and PATH without changing other tests' environment.
fn isolated_profile_test(test: &str) -> bool {
    const CHILD: &str = "ROOMIA_SETTINGS_PROFILE_TEST";
    if env::var_os(CHILD).is_some() {
        return false;
    }
    let home = tempfile::tempdir().unwrap();
    let output = Command::new(env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env_clear()
        .env(CHILD, "1")
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join("config"))
        .env("XDG_CACHE_HOME", home.path().join("cache"))
        .env("XDG_STATE_HOME", home.path().join("state"))
        .env("XDG_DATA_HOME", home.path().join("data"))
        .env("PATH", home.path().join("bin"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    true
}

#[test]
fn the_room_picker_shows_invalid_profiles_and_reports_the_reason() -> anyhow::Result<()> {
    if isolated_profile_test(
        "state::settings_view::tests::the_room_picker_shows_invalid_profiles_and_reports_the_reason",
    ) {
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let profiles = profile::dir()?;
    fs::create_dir_all(&profiles)?;
    fs::write(profiles.join("broken.toml"), "[room\nchairs = 7\n")?;
    fs::write(profiles.join("ready.toml"), "[room]\nchairs = 7\n")?;

    let page = RoomPage::read(dir.path(), false).map_err(|error| anyhow!(error))?;
    let ready = page.profiles.iter().find(|p| p.name == "ready").unwrap();
    let broken = page.profiles.iter().find(|p| p.name == "broken").unwrap();
    assert!(ready.valid && ready.reason.is_none());
    assert!(!broken.valid);
    let reason = broken.reason.as_deref().unwrap();
    assert!(reason.contains("line 1, column"), "{reason}");

    let mut view = SettingsView::new();
    view.show(Page::Room);
    view.pick_profile(ready, false);
    assert_eq!(view.switch_to.as_deref(), Some("ready"));
    view.pick_profile(broken, false);
    assert_eq!(view.switch_to, None);
    assert_eq!(
        view.status,
        Some(Status::Problem(format!(
            "Profile broken is invalid: {reason}"
        )))
    );
    assert_eq!(fs::read_dir(dir.path())?.count(), 0);
    Ok(())
}

/// The fake agent CLIs are shell scripts.
#[cfg(unix)]
#[test]
fn applying_a_profile_checks_agents_without_writing_status_cache() -> anyhow::Result<()> {
    if isolated_profile_test(
        "state::settings_view::tests::applying_a_profile_checks_agents_without_writing_status_cache",
    ) {
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let room = dir.path();
    let standard = Profile::load(profile::STANDARD)?.render(room, |_| Ok(None))?;
    fs::write(room.join("room.toml"), standard.room)?;
    fs::write(room.join("routing.toml"), standard.routing)?;
    fs::write(room.join("sessions.json"), "{}")?;
    let page = RoomPage::read(room, false).map_err(|error| anyhow!(error))?;

    let profiles = profile::dir()?;
    fs::create_dir_all(&profiles)?;
    fs::write(
        profiles.join("next.toml"),
        "agents = [\"cursor\", \"codex\"]\n[room]\nchairs = 7\n",
    )?;
    let bin = PathBuf::from(env::var_os("PATH").unwrap());
    fs::create_dir(&bin)?;
    let cursor = bin.join(roomia_core::adapters::cursor::CLI);
    fs::write(&cursor, "#!/bin/sh\nexit 1\n")?;
    fs::set_permissions(&cursor, fs::Permissions::from_mode(0o755))?;
    let cache = PathBuf::from(env::var_os("XDG_CACHE_HOME").unwrap());

    let action = RoomAction::Apply("next".into());
    let error = run(action.clone(), &page).unwrap_err().to_string();
    assert!(
        error.contains("codex") && error.contains("not installed"),
        "{error}"
    );
    assert!(
        error.contains("cursor") && error.contains("not logged in"),
        "{error}"
    );
    assert_eq!(Seen::read(room)?, page.seen);
    assert_eq!(fs::read_dir(room)?.count(), 3);
    assert!(!cache.exists());

    let codex = bin.join("codex");
    fs::write(&codex, "#!/bin/sh\nexit 0\n")?;
    fs::set_permissions(codex, fs::Permissions::from_mode(0o755))?;
    fs::write(&cursor, "#!/bin/sh\n[ \"$1\" = status ]\n")?;
    run(action, &page)?;
    let applied = RoomPage::read(room, false).map_err(|error| anyhow!(error))?;
    assert_eq!(applied.profile.as_deref(), Some("next"));
    assert!(!applied.differs());
    assert!(!cache.exists());
    Ok(())
}

#[test]
fn the_room_page_marks_a_changed_setting_and_writes_through_core() {
    if isolated_profile_test(
        "state::settings_view::tests::the_room_page_marks_a_changed_setting_and_writes_through_core",
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let room = dir.path();
    let standard = Profile::load(profile::STANDARD).unwrap();
    let rendered = standard.render(room, |_| Ok(None)).unwrap();
    std::fs::write(room.join("room.toml"), &rendered.room).unwrap();
    std::fs::write(room.join("routing.toml"), &rendered.routing).unwrap();
    assert_eq!(room_folder(room), room);
    let page = RoomPage::read(room, false).unwrap();
    assert_eq!(page.profile.as_deref(), Some("standard"));
    assert_eq!(page.label, "profile standard");
    assert!(!page.differs());

    let chairs = RoomAction::Set("room.chairs", toml::Value::Integer(7));
    run(chairs, &page).unwrap();
    // A second change from the same read is refused: room.toml changed since.
    let mode = RoomAction::Set("calls.mode", "background".into());
    let error = run(mode, &page).unwrap_err();
    assert!(custom::changed_on_disk(&error), "{error:#}");

    let page = RoomPage::read(room, true).unwrap();
    assert_eq!(page.label, "profile standard (custom)");
    let row = page.rows.iter().find(|row| row.key == "room.chairs");
    let row = row.unwrap();
    assert_eq!(marker(row), Some("(custom)"));
    assert_eq!(row.value, Some(toml::Value::Integer(7)));
    assert_eq!(row.profile_default, None);
    assert!(room.join(custom::FILE).is_file());
    assert!(page.last_change["room.chairs"].contains("user (app)"));

    run(RoomAction::Reset("room.chairs".into()), &page).unwrap();
    let page = RoomPage::read(room, true).unwrap();
    assert!(!page.differs());
    assert!(!room.join(custom::FILE).exists());
}

/// A room with the standard profile's files, for the routing page.
fn standard_room(dir: &Path) -> anyhow::Result<()> {
    let profile = Profile::load(profile::STANDARD)?;
    let rendered = profile.render(dir, |_| Ok(None))?;
    std::fs::write(dir.join("room.toml"), rendered.room)?;
    std::fs::write(dir.join("routing.toml"), rendered.routing)?;
    Ok(())
}

fn routing_row<'a>(page: &'a MiscEditable, key: &str) -> Option<&'a MiscRow> {
    page.groups
        .iter()
        .flat_map(|group| &group.rows)
        .find(|row| row.key == key)
}
