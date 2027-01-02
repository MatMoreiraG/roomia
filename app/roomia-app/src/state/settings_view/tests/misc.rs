use super::*;

#[test]
fn display_name_rows_show_the_name_each_id_resolves_to() {
    let ids = vec!["claude".to_owned(), "claude2".to_owned()];
    let names = Names::from_pairs([("claude2", "work")]);
    let rows = name_rows(&ids, &names);
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row.editable));
    assert_eq!(rows[0].key, "claude");
    assert_eq!(rows[0].value, "claude");
    assert_eq!(rows[1].key, "claude2");
    assert_eq!(rows[1].value, "work");
    // An empty field clears the name: the action saves no value.
    let action = MiscAction::from_text(MiscTab::Names, "claude2", name_row(), "").unwrap();
    assert_eq!(action.key, "claude2");
    assert_eq!(action.value, None);
    let action = MiscAction::from_text(MiscTab::Names, "claude2", name_row(), "dayjob").unwrap();
    assert_eq!(action.value, Some(toml::Value::String("dayjob".into())));
}

#[test]
fn misc_field_lists_cover_budget_windows_and_applicable_routing_options() {
    assert_eq!(
        BUDGET_FIELDS.iter().map(|row| row.key).collect::<Vec<_>>(),
        ["five_hour_ask", "five_hour_cap", "weekly_ask", "weekly_cap"]
    );
    assert_eq!(
        budget_field("five_hour_ask"),
        Some((Period::FiveHour, true))
    );
    assert_eq!(budget_field("weekly_cap"), Some((Period::Weekly, false)));
    assert_eq!(budget_field("weekly_other"), None);

    let keys = |adapter| {
        routing_fields(adapter)
            .map(|row| row.key)
            .collect::<BTreeSet<_>>()
    };
    let codex = keys("codex");
    assert_eq!(codex.len(), routing_fields("codex").count());
    assert!(codex.contains("limits.five_hour") && codex.contains("sandbox"));
    assert!(!codex.contains("model"));
    assert!(!codex.contains("plan"));
    assert!(keys("copilot").contains("plan"));
    assert!(keys("local").contains("backend"));
    assert!(keys("local").contains("url") && keys("local").contains("power"));
    assert!(!keys("codex").contains("url") && !keys("codex").contains("power"));
    assert!(!keys("agy").contains("limits.five_hour"));
}

#[test]
fn misc_row_input_preserves_signed_weights_and_literal_arguments() -> anyhow::Result<()> {
    let field = |key| {
        ROUTING_FIELDS
            .iter()
            .find(|row| row.key == key)
            .copied()
            .unwrap()
    };
    let routing = |key, text| MiscAction::from_text(MiscTab::Routing, key, field(key), text);
    assert_eq!(
        routing("weight", "-3")?.value,
        Some(toml::Value::Integer(-3))
    );
    assert!(routing("weight", "9223372036854775808").is_err());
    assert!(routing("args", "[1]").is_err());
    let args = routing("args", r#"["a,b", "two words"]"#)?.value.unwrap();
    assert_eq!(
        args.as_array()
            .unwrap()
            .iter()
            .filter_map(toml::Value::as_str)
            .collect::<Vec<_>>(),
        ["a,b", "two words"]
    );
    assert_eq!(routing("effort", "")?.value, None);
    assert!(budget_percent("weekly_cap", Some(-1)).is_err());
    assert!(budget_percent("weekly_cap", Some(256)).is_err());
    Ok(())
}

#[test]
fn budget_edits_validate_against_the_other_value_in_the_window() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("budgets.toml");
    let mut file = BudgetsFile::load(&path)?;
    let cap = |value| MiscAction {
        key: "codex.weekly_cap".into(),
        value: Some(toml::Value::Integer(value)),
    };
    let ask = |value| MiscAction {
        key: "codex.weekly_ask".into(),
        value: Some(toml::Value::Integer(value)),
    };
    assert!(
        ask(1)
            .save_budget(&mut file)
            .unwrap_err()
            .to_string()
            .contains("requires")
    );
    cap(70).save_budget(&mut file)?;
    let error = ask(70).save_budget(&mut file).unwrap_err();
    assert!(format!("{error:#}").contains("must be less than"));
    ask(69).save_budget(&mut file)?;
    assert!(cap(101).save_budget(&mut file).is_err());
    assert_eq!(file.budgets().ask("codex", Period::Weekly), Some(69));
    assert_eq!(file.budgets().cap("codex", Period::Weekly), Some(70));
    Ok(())
}

#[test]
fn a_budget_pair_action_writes_both_keys_or_none() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("budgets.toml");
    let mut file = BudgetsFile::load(&path)?;
    MiscAction::budget_pair("codex", Period::Weekly, Some(80), Some(60)).save_budget(&mut file)?;
    let saved = fs::read_to_string(&path)?;
    assert!(saved.contains("weekly_cap = 80") && saved.contains("weekly_ask = 60"));
    let refused =
        MiscAction::budget_pair("codex", Period::Weekly, Some(50), Some(60)).save_budget(&mut file);
    assert!(format!("{:#}", refused.unwrap_err()).contains("must be less than"));
    assert_eq!(fs::read_to_string(&path)?, saved);
    Ok(())
}

#[test]
fn routing_marks_profile_differences_and_refuses_a_stale_edit() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let profile = Profile::load(profile::STANDARD)?;
    let rendered = profile.render(dir.path(), |_| Ok(None))?;
    std::fs::write(dir.path().join("room.toml"), rendered.room)?;
    std::fs::write(dir.path().join("routing.toml"), rendered.routing)?;
    let action = MiscAction {
        key: "routing.codex.weight".into(),
        value: Some(toml::Value::Integer(13)),
    };
    let page = read_routing_with(Some(dir.path()), None, &[])?;
    action.run(&page, false)?;
    let error = action.run(&page, false).unwrap_err();
    assert!(custom::changed_on_disk(&error), "{error:#}");
    let fresh = read_routing_with(Some(dir.path()), None, &[])?;
    let row = fresh
        .groups
        .iter()
        .flat_map(|group| &group.rows)
        .find(|row| row.key == action.key)
        .unwrap();
    assert_eq!(row.marker, Some("(custom)"));
    assert_eq!(row.value, "13");
    Ok(())
}

#[test]
fn routing_editor_shows_one_chip_per_account_and_saves_the_mode_above_a_limit() -> anyhow::Result<()>
{
    let dir = tempfile::tempdir()?;
    let settings_path = dir.path().join("settings.json");
    let registered = vec!["claude2".to_owned(), "claude3".to_owned()];
    let page = read_routing_with(None, Some(&settings_path), &registered)?;
    let chips: Vec<&str> = page
        .groups
        .iter()
        .map(|group| group.name.as_str())
        .collect();
    for account in ["claude", "claude2", "claude3", "codex", "agy"] {
        assert!(
            chips.contains(&account),
            "missing chip for {account}: {chips:?}"
        );
    }

    // The mode above a limit shows `ask` until the file says otherwise, and saves.
    let mode = routing_row(&page, "above_default.claude2.role").unwrap();
    assert_eq!(mode.value, "ask");
    let deny = MiscAction::from_text(MiscTab::Routing, &mode.key, mode.field, "deny")?;
    deny.run(&page, false)?;
    // A second save against the same snapshot sees the disk change.
    let stale = deny.run(&page, false).unwrap_err();
    assert!(custom::changed_on_disk(&stale), "{stale:#}");
    let saved = settings::SettingsFile::load(&settings_path)?;
    assert_eq!(
        saved.settings().above_modes("claude2", "claude2").role,
        settings::AboveDefault::Deny
    );
    Ok(())
}

#[test]
fn the_debug_switch_round_trips_through_the_theme_file_and_a_bad_value_reads_off() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("theme.toml");
    let source = MiscSource {
        tab: MiscTab::Debug,
        room: None,
        theme: Some(path.clone()),
    };
    let value = |source: &MiscSource| {
        let read = source.read();
        let Ok(MiscData::Editable(page)) = read.data else {
            panic!("the debug tab did not read");
        };
        assert_eq!(page.groups[0].name, "Debug options");
        (page.groups[0].rows[0].value.clone(), page)
    };
    // No file: the switch is listed, off.
    assert_eq!(value(&source).0, "false");
    std::fs::write(&path, "[debug]\nfps_overlay = false\n").unwrap();
    let (off, page) = value(&source);
    assert_eq!(off, "false");
    let on = MiscAction {
        key: "debug.fps_overlay".into(),
        value: Some(toml::Value::Boolean(true)),
    };
    on.run(&page, false).unwrap();
    assert!(
        crate::theme::Theme::parse(&std::fs::read_to_string(&path).unwrap())
            .unwrap()
            .debug
            .fps_overlay
    );
    let (now, page) = value(&source);
    assert_eq!(now, "true");
    let off_again = MiscAction {
        key: "debug.fps_overlay".into(),
        value: Some(toml::Value::Boolean(false)),
    };
    off_again.run(&page, false).unwrap();
    assert_eq!(value(&source).0, "false");
    // A bad value reads as off, in the row and in the theme.
    std::fs::write(&path, "[debug]\nfps_overlay = \"yes\"\n").unwrap();
    assert_eq!(value(&source).0, "false");
    assert!(
        !crate::theme::Theme::parse("[debug]\nfps_overlay = 3\n")
            .unwrap()
            .debug
            .fps_overlay
    );
    assert!(!crate::theme::Theme::default().debug.fps_overlay);
}

#[test]
fn routing_role_dropdown_options_and_saved_key() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    standard_room(dir.path())?;
    let page = read_routing_with(Some(dir.path()), None, &[])?;

    let codex = routing_row(&page, "routing.codex.role").expect("codex role row");
    assert_eq!(codex.field.label, "Highest role without approval");
    let codex_menu = codex.role.as_ref().expect("codex role dropdown");
    assert_eq!(
        codex_menu.choices().collect::<Vec<_>>(),
        [
            ("Intern", "intern"),
            ("Junior (default)", "junior"),
            ("Senior", "senior"),
        ]
    );
    assert_eq!(codex_menu.current_value(), "junior");

    let agy = routing_row(&page, "routing.agy.role").expect("agy role row");
    let agy_menu = agy.role.as_ref().expect("agy role dropdown");
    assert_eq!(
        agy_menu.choices().collect::<Vec<_>>(),
        [("Intern (default)", "intern"), ("Senior", "senior")]
    );
    assert!(
        agy_menu
            .row
            .restrictions
            .iter()
            .any(|line| line.starts_with("Cannot run as junior"))
    );

    // An older file's `roles` would outrank the picked role, so the save drops the old keys.
    let routing = dir.path().join("routing.toml");
    let mut old: toml::Table = toml::from_str(&fs::read_to_string(&routing)?)?;
    let table = old
        .entry("codex")
        .or_insert_with(|| toml::Value::Table(Default::default()))
        .as_table_mut()
        .unwrap();
    table.insert("roles".into(), toml::Value::Array(vec!["senior".into()]));
    table.insert("lock_role".into(), true.into());
    fs::write(&routing, toml::to_string(&old)?)?;
    let page = read_routing_with(Some(dir.path()), None, &[])?;
    let codex = routing_row(&page, "routing.codex.role").expect("codex role row");

    // Picking a role writes the existing `routing.<agent>.role` key in routing.toml.
    let save_intern = MiscAction {
        key: codex.key.clone(),
        value: Some("intern".into()),
    };
    save_intern.run(&page, false)?;
    let saved: toml::Table = toml::from_str(&fs::read_to_string(dir.path().join("routing.toml"))?)?;
    assert_eq!(saved["codex"]["role"].as_str(), Some("intern"));
    assert!(saved["codex"].get("roles").is_none());
    assert!(saved["codex"].get("lock_role").is_none());

    let reread = read_routing_with(Some(dir.path()), None, &[])?;
    let codex_after = routing_row(&reread, "routing.codex.role").unwrap();
    let after_menu = codex_after.role.as_ref().unwrap();
    assert_eq!(after_menu.current_value(), "intern");
    assert_eq!(after_menu.shown_label(), "Intern");

    // Picking senior still enters the senior-without-sandbox gate for that agent.
    let pick_senior = PendingEdit::Routing(MiscAction {
        key: codex.key.clone(),
        value: Some("senior".into()),
    });
    assert_eq!(
        pick_senior.senior_scope(),
        Some(SeniorScope::Agent("codex".into()))
    );
    Ok(())
}

#[test]
fn routing_summary_reads_common_and_advanced_fields() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    standard_room(dir.path())?;
    let page = read_routing_with(Some(dir.path()), None, &[])?;
    let codex = page
        .groups
        .iter()
        .find(|group| group.name == "codex")
        .unwrap();
    let common = RoutingSummary::from_group(codex, false);
    assert_eq!(common.enabled, Some(true));
    assert_eq!(common.role.as_deref(), Some("Junior (default)"));
    assert_eq!(common.sandbox.as_deref(), Some("inherited"));
    assert_eq!(common.custom_count, 0);

    let advanced = RoutingSummary::from_group(codex, true);
    assert!(advanced.enabled.is_none());
    assert!(
        advanced
            .details
            .iter()
            .any(|item| item.starts_with("weight:"))
    );
    Ok(())
}

#[test]
fn a_long_allowed_model_list_is_summarized() {
    assert_eq!(model_list_summary("any"), "any");
    assert_eq!(model_list_summary(r#"["a","b","c"]"#), r#"["a","b","c"]"#);
    let many: Vec<String> = (0..300).map(|index| format!("m{index}")).collect();
    let value = serde_json::to_string(&many).unwrap();
    assert_eq!(model_list_summary(&value), "m0, m1, m2, 297 more");
}

#[test]
fn an_account_without_a_routing_table_can_set_role_and_sandbox() -> anyhow::Result<()> {
    if isolated_profile_test(
        "state::settings_view::tests::misc::an_account_without_a_routing_table_can_set_role_and_sandbox",
    ) {
        return Ok(());
    }
    let account = tempfile::tempdir()?;
    let account_dir = account.path().to_str().unwrap();
    let store = accounts::store()?;
    std::fs::create_dir_all(store.parent().unwrap())?;
    std::fs::write(
        &store,
        serde_json::json!({
            "claude2": {"service": "claude", "dir": account_dir},
            "claude3": {"service": "claude", "dir": "/claude3", "scoped": true},
        })
        .to_string(),
    )?;
    let dir = tempfile::tempdir()?;
    standard_room(dir.path())?;
    // The senior check below opens the room.
    fs::write(dir.path().join("sessions.json"), "{}")?;
    let registered = ["claude2".to_owned(), "claude3".to_owned()];
    let read = || read_routing_with(Some(dir.path()), None, &registered);
    let page = read()?;
    for (key, value) in [("adapter", "claude"), ("weight", "1")] {
        let row = routing_row(&page, &format!("routing.claude2.{key}")).unwrap();
        assert_eq!(row.value, value);
    }
    let role = routing_row(&page, "routing.claude2.role").expect("claude2 role row");
    assert!(role.editable && role.role.is_some());
    let sandbox = routing_row(&page, "routing.claude2.sandbox").expect("claude2 sandbox row");
    assert!(sandbox.editable);
    // A room-scoped account stays read-only until it is linked.
    let scoped = page.groups.iter().find(|group| group.name == "claude3");
    assert!(
        scoped
            .unwrap()
            .rows
            .iter()
            .filter(|row| row.key.starts_with("routing."))
            .all(|row| !row.editable && !row.resettable)
    );

    // Picking senior is checked against the table the save would write.
    let senior = MiscAction {
        key: role.key.clone(),
        value: Some("senior".into()),
    };
    senior.senior_gate(&page, false)?;

    MiscAction {
        key: role.key.clone(),
        value: Some("intern".into()),
    }
    .run(&page, false)?;
    let page = read()?;
    MiscAction {
        key: "routing.claude2.sandbox".into(),
        value: Some("required".into()),
    }
    .run(&page, false)?;

    let saved: toml::Table = toml::from_str(&fs::read_to_string(dir.path().join("routing.toml"))?)?;
    assert_eq!(saved["claude2"]["adapter"].as_str(), Some("claude"));
    assert_eq!(saved["claude2"]["config_dir"].as_str(), Some(account_dir));
    assert_eq!(saved["claude2"]["role"].as_str(), Some("intern"));
    assert_eq!(saved["claude2"]["sandbox"].as_str(), Some("required"));
    let page = read()?;
    let role = routing_row(&page, "routing.claude2.role").unwrap();
    assert_eq!(role.value, "intern");
    Ok(())
}
