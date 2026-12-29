use super::*;

fn role_edit(key: &str, value: &str) -> PendingEdit {
    PendingEdit::Routing(MiscAction {
        key: key.into(),
        value: Some(value.into()),
    })
}

#[test]
fn only_role_rows_and_the_senior_switch_ask() {
    for field in ["role", "default_role", "max_role", "roles"] {
        let edit = role_edit(&format!("routing.codex.{field}"), "senior");
        assert_eq!(
            edit.senior_scope(),
            Some(SeniorScope::Agent("codex".into()))
        );
    }
    assert_eq!(role_edit("routing.codex.weight", "3").senior_scope(), None);
    assert_eq!(
        role_edit("routing.codex.sandbox", "off").senior_scope(),
        None
    );
    let switch = |on: bool| PendingEdit::Room(RoomAction::Set(roles::SENIOR_SWITCH, on.into()));
    assert_eq!(switch(true).senior_scope(), Some(SeniorScope::AllAgents));
    assert_eq!(switch(false).senior_scope(), None);
    let chairs = PendingEdit::Room(RoomAction::Set("room.chairs", 7.into()));
    assert_eq!(chairs.senior_scope(), None);
    assert_eq!(PendingEdit::Room(RoomAction::ResetAll).senior_scope(), None);
}

#[test]
fn the_proposed_routing_has_the_edit_and_leaves_the_file_alone() -> anyhow::Result<()> {
    let text = "[codex]\nweight = 2\n";
    let with = routing_with(text, "codex", "role", Some(&"senior".into()))?;
    let table: toml::Table = toml::from_str(&with)?;
    assert_eq!(table["codex"]["role"].as_str(), Some("senior"));
    assert_eq!(table["codex"]["weight"].as_integer(), Some(2));
    let without = routing_with(&with, "codex", "role", None)?;
    assert!(!without.contains("role"));
    Ok(())
}

fn senior_room() -> anyhow::Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let profile = Profile::load(profile::STANDARD)?;
    let rendered = profile.render(dir.path(), |_| Ok(None))?;
    fs::write(dir.path().join("room.toml"), rendered.room)?;
    fs::write(dir.path().join("routing.toml"), rendered.routing)?;
    Ok(dir)
}

#[test]
fn cancel_saves_nothing() -> anyhow::Result<()> {
    let dir = senior_room()?;
    let before = Seen::read(dir.path())?;
    let mut prompt = SeniorPrompt::new(
        role_edit("routing.codex.role", "senior"),
        vec!["codex".into()],
        Some(before.clone()),
    );
    prompt
        .dialog
        .choose(SeniorWithoutSandbox::ContinueWithoutSandbox);
    assert!(prompt.dialog.needs_second_confirmation());
    prompt.dialog.confirm_second(false);
    let Step::Done(outcome) = prompt.dialog.step else {
        panic!("the dialog decided");
    };
    assert_eq!(outcome, Outcome::Cancelled);
    run_senior(dir.path(), Some(before.clone()), &prompt, outcome)?;
    assert_eq!(Seen::read(dir.path())?, before);
    Ok(())
}

#[test]
fn turning_the_sandbox_on_saves_it_with_the_role() -> anyhow::Result<()> {
    let dir = senior_room()?;
    let seen = Seen::read(dir.path())?;
    let prompt = SeniorPrompt::new(
        role_edit("routing.codex.role", "senior"),
        vec!["codex".into()],
        Some(seen.clone()),
    );
    run_senior(dir.path(), Some(seen), &prompt, Outcome::SeniorWithSandbox)?;
    let saved: toml::Table = toml::from_str(Seen::read(dir.path())?.routing_text())?;
    assert_eq!(saved["codex"]["sandbox"].as_str(), Some("required"));
    assert_eq!(saved["codex"]["role"].as_str(), Some("senior"));
    Ok(())
}

#[test]
fn a_stale_edit_is_refused_before_anything_is_written() -> anyhow::Result<()> {
    let dir = senior_room()?;
    let seen = Seen::read(dir.path())?;
    let mut text = fs::read_to_string(dir.path().join("routing.toml"))?;
    text.push_str("\n# edited outside\n");
    fs::write(dir.path().join("routing.toml"), &text)?;
    let prompt = SeniorPrompt::new(
        role_edit("routing.codex.role", "senior"),
        vec!["codex".into()],
        Some(seen.clone()),
    );
    let error =
        run_senior(dir.path(), Some(seen), &prompt, Outcome::SeniorWithSandbox).unwrap_err();
    assert!(custom::changed_on_disk(&error), "{error:#}");
    assert_eq!(fs::read_to_string(dir.path().join("routing.toml"))?, text);
    Ok(())
}
