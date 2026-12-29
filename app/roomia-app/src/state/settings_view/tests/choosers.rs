use super::*;

#[test]
fn a_toggle_row_gets_the_switch() {
    assert_eq!(row_control(&mapped_row(RowKind::Toggle)), Control::Switch);
}

#[test]
fn a_fixed_choice_row_gets_the_dropdown() {
    let row = mapped_row(RowKind::Choice(&["a", "b"]));
    assert_eq!(row_control(&row), Control::DropdownOther);
    let theme = mapped_row(RowKind::ThemeFile);
    assert_eq!(row_control(&theme), Control::DropdownOther);
}

#[test]
fn a_closed_list_gets_checkboxes() {
    let mut row = mapped_row(RowKind::List);
    row.key = "roles";
    assert_eq!(row_control(&row), Control::Checkboxes);
}

#[test]
fn a_free_list_gets_the_ordered_list() {
    let row = mapped_row(RowKind::List);
    assert_eq!(row_control(&row), Control::OrderedList);
}

#[test]
fn a_sized_whole_gets_the_number_field() {
    let mut row = mapped_row(RowKind::Whole);
    row.unit = "s";
    assert_eq!(
        row_control(&row),
        Control::Number {
            min: 0,
            max: u64::MAX,
            unit: Some(Unit::Seconds),
        }
    );
    row.key = "custom.build.scratch_ram_mb";
    assert_eq!(
        row_control(&row),
        Control::Number {
            min: 0,
            max: u64::MAX,
            unit: Some(Unit::Megabytes),
        }
    );
}

#[test]
fn kinds_without_a_typed_control_keep_the_text_field() {
    assert_eq!(row_control(&mapped_row(RowKind::Text)), Control::Text);
    assert_eq!(row_control(&mapped_row(RowKind::Decimal)), Control::Text);
    // A count has no unit, so no number field either.
    assert_eq!(row_control(&mapped_row(RowKind::Whole)), Control::Text);
    // A number the field cannot hold ("none") keeps the text field too.
    let mut row = mapped_row(RowKind::Whole);
    row.unit = "s";
    assert!(number_state(&row, "none").is_none());
    assert!(number_state(&row, "30").is_some());
}

#[test]
fn a_chooser_names_the_default_of_an_unset_value() {
    let known = Known {
        agents: vec![("codex".into(), "codex".into())],
        models: BTreeMap::from([("codex".into(), vec![("m".into(), "Model".into())])]),
        ..Known::default()
    };
    let values = |key: &str, agent: &str| -> Vec<String> {
        let choices = chooser(&known, key, agent, "").unwrap();
        choices.into_iter().map(|choice| choice.value).collect()
    };
    assert_eq!(values("startup.room", ""), ["none", "last"]);
    assert_eq!(values("vault.wiki_agent", ""), ["", "codex"]);
    assert_eq!(values("vault.wiki_model", "codex"), ["", "m"]);
    assert_eq!(values("vault.wiki_model", ""), [""]);
    assert!(!is_chooser("calls.notes_path"));
    let leader = chooser(&known, "posture.leader", "", "claude2").unwrap();
    assert_eq!(leader[0].label, "Default: claude2 (General)");
    // A fixed-words row that is unset gets an entry too, instead of an empty Other.
    let row = Row {
        default: "inherited",
        ..mapped_row(RowKind::Choice(&["off"]))
    };
    let choices = with_unset(&row, "", row_choices(&row));
    assert_eq!(choices[0].label, "Default: inherited");
    assert_eq!(with_unset(&row, "off", row_choices(&row)).len(), 1);
}

#[test]
fn the_default_entry_of_a_room_chooser_removes_the_key() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    standard_room(dir.path())?;
    let read = || RoomPage::read(dir.path(), false).map_err(|error| anyhow!(error));
    run(
        RoomAction::Set("vault.wiki_agent", "codex".into()),
        &read()?,
    )?;
    assert!(fs::read_to_string(dir.path().join("room.toml"))?.contains("wiki_agent = \"codex\""));
    run(RoomAction::Set("vault.wiki_agent", "".into()), &read()?)?;
    assert!(!fs::read_to_string(dir.path().join("room.toml"))?.contains("wiki_agent = "));
    Ok(())
}
