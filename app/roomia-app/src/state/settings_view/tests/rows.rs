use super::*;

#[test]
fn general_rows_follow_core_fields() {
    let rows = general_rows();
    assert_eq!(rows.len(), settings::FIELDS.len() - 2 + DECIMAL_ROWS.len());
    assert!(find_row(Page::General, THEME_FILE_KEY).is_none());
    // The graphics card is a Performance row, not a General one.
    assert!(find_row(Page::General, GPU_KEY).is_none());
    let tab = find_row(Page::General, "startup.tab").unwrap();
    assert_eq!(tab.kind, RowKind::Choice(&["leader", "jobs", "memory"]));
    assert!(find_row(Page::General, "startup.room").unwrap().restart);
    assert_eq!(find_row(Page::General, "poll.room_ms").unwrap().unit, "ms");
    assert_eq!(general_value(&Settings::default(), "poll.room_ms"), "1000");
    assert_eq!(general_value(&Settings::default(), "startup.tab"), "leader");
    assert_eq!(
        general_value(&Settings::default(), "close.confirm_running"),
        "true"
    );
}

#[test]
fn appearance_rows_name_real_theme_keys_and_values_survive_a_write() {
    let theme = Theme::default();
    // Icon styles have no value until the theme sets one; the icon job's default applies.
    assert_eq!(appearance_value(&theme, ICONS_KEY), "");
    let mut theme = theme;
    assert_eq!(APPEARANCE[0].key, THEME_FILE_KEY);
    for agent in ICON_AGENTS {
        theme
            .icons
            .insert(agent.to_owned(), crate::theme::IconStyle::Ai);
    }
    assert_eq!(appearance_value(&theme, ICONS_KEY), "ai");
    for row in APPEARANCE[1..].iter().filter(|row| row.key != ICONS_KEY) {
        assert!(
            !appearance_value(&theme, row.key).is_empty(),
            "{} has no value",
            row.key
        );
        // Writing the shown value back gives a theme that parses to the same value.
        let value = Value::parse(row.kind, &appearance_value(&theme, row.key)).unwrap();
        let mut document = toml_edit::DocumentMut::new();
        let (table, key) = row.key.split_once('.').unwrap_or(("", row.key));
        if table.is_empty() {
            document[key] = toml_edit::value(value.to_toml());
        } else {
            document[table][key] = toml_edit::value(value.to_toml());
        }
        let back = Theme::parse(&document.to_string())
            .unwrap_or_else(|error| panic!("{}: {error}", row.key));
        assert_eq!(
            appearance_value(&back, row.key),
            appearance_value(&theme, row.key),
            "{}",
            row.key
        );
    }
    assert_eq!(appearance_value(&theme, "transparency.opacity"), "0.88");
    assert_eq!(
        appearance_value(&theme, "layout.tabs"),
        "leader, jobs, memory, project"
    );
}

fn theme_check(text: &str) -> Result<(), String> {
    crate::theme::Theme::parse(text).map(drop)
}

fn keys(rows: &[Row]) -> Vec<&'static str> {
    rows.iter().map(|row| row.key).collect()
}

/// The rows the page's own sub-tab lists, without the advanced ones.
fn common(rows: &[Row]) -> Vec<Row> {
    rows.iter().copied().filter(|row| !row.advanced).collect()
}

#[test]
fn advanced_rows_are_listed_apart_whether_or_not_their_key_is_set() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    for (rows, key) in [
        (general_rows(), "poll.room_ms"),
        (general_rows(), "posture.tight_used"),
        (appearance_rows(), "graph.lens"),
        (performance_rows(), "auto.floor"),
    ] {
        assert!(keys(&rows).contains(&key), "{key}");
        assert!(!keys(&common(&rows)).contains(&key), "{key}");
    }
    assert_eq!(
        keys(&common(&performance_rows())),
        [
            "level",
            GPU_KEY,
            "custom.motion.animations",
            "custom.effects.shadows",
            "custom.terminal.scrollback",
            "custom.build.scratch"
        ]
    );

    // Routing: every row is there, each marked common or advanced.
    standard_room(dir.path())?;
    let page = read_routing_with(Some(dir.path()), None, &[])?;
    for key in ["weight", "limits.five_hour", "args", "conversation"] {
        let row = routing_row(&page, &format!("routing.codex.{key}")).unwrap();
        assert!(row.field.advanced && !row.resettable, "{key}");
    }
    assert!(
        !routing_row(&page, "routing.codex.enabled")
            .unwrap()
            .field
            .advanced
    );
    // The debug switch is listed without a theme file.
    let source = MiscSource {
        tab: MiscTab::Debug,
        room: None,
        theme: Some(dir.path().join("theme.toml")),
    };
    let Ok(MiscData::Editable(debug)) = source.read().data else {
        panic!("the debug tab did not read");
    };
    assert_eq!(debug.groups[0].rows.len(), 1);
    assert!(debug.groups[0].rows[0].field.advanced);

    // A value set in the file is the row's value.
    MiscAction {
        key: "routing.codex.weight".into(),
        value: Some(toml::Value::Integer(13)),
    }
    .run(&page, false)?;
    let page = read_routing_with(Some(dir.path()), None, &[])?;
    MiscAction {
        key: "routing.codex.routes".into(),
        value: Some(vec!["review".to_owned()].into()),
    }
    .run(&page, false)?;
    let page = read_routing_with(Some(dir.path()), None, &[])?;
    let row = routing_row(&page, "routing.codex.weight").unwrap();
    assert!(row.field.advanced && row.editable && row.resettable);
    assert_eq!(row.value, "13");
    let routes = routing_row(&page, "routing.codex.routes").unwrap();
    assert!(!routes.field.advanced && routes.editable);
    assert_eq!(routes.value, "review");
    assert_eq!(routes.marker, Some("(custom)"));
    Ok(())
}

#[test]
fn switching_a_boolean_off_keeps_its_key_as_false_and_the_row() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    // General: the toggle sets false; the key is there and the row is listed.
    let path = dir.path().join("settings.json");
    let mut file = SettingsFile::load(&path)?;
    file.set("close.confirm_running", false.into())?;
    let file = SettingsFile::load(&path)?;
    assert_eq!(
        file.explicit("close.confirm_running"),
        Some(&serde_json::Value::Bool(false))
    );
    assert!(keys(&general_rows()).contains(&"close.confirm_running"));
    // Debug (advanced): on, then off through the same action the toggle runs.
    let theme = dir.path().join("theme.toml");
    std::fs::write(&theme, "[debug]\nfps_overlay = true\n")?;
    let source = MiscSource {
        tab: MiscTab::Debug,
        room: None,
        theme: Some(theme.clone()),
    };
    let Ok(MiscData::Editable(page)) = source.read().data else {
        panic!("the debug tab did not read");
    };
    MiscAction::from_text(
        MiscTab::Debug,
        "debug.fps_overlay",
        DEBUG_FIELDS[0],
        "false",
    )?
    .run(&page, false)?;
    let text = std::fs::read_to_string(&theme)?;
    assert!(text.contains("fps_overlay = false"), "{text}");
    let Ok(MiscData::Editable(page)) = source.read().data else {
        panic!("the debug tab did not read");
    };
    assert_eq!(page.groups[0].rows.len(), 1);
    assert_eq!(page.groups[0].rows[0].value, "false");
    // Reset removes the key; the row stays.
    MiscAction::from_text(MiscTab::Debug, "debug.fps_overlay", DEBUG_FIELDS[0], "")?
        .run(&page, false)?;
    assert!(!std::fs::read_to_string(&theme)?.contains("fps_overlay"));
    let Ok(MiscData::Editable(page)) = source.read().data else {
        panic!("the debug tab did not read");
    };
    assert_eq!(page.groups[0].rows.len(), 1);
    Ok(())
}

#[test]
fn resetting_an_advanced_row_removes_its_key_and_keeps_the_row() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    // Routing: clearing removes the key.
    standard_room(dir.path())?;
    let set = |key: &str, value: toml::Value| -> anyhow::Result<()> {
        let page = read_routing_with(Some(dir.path()), None, &[])?;
        MiscAction {
            key: key.into(),
            value: Some(value),
        }
        .run(&page, false)
    };
    set("routing.codex.weight", toml::Value::Integer(13))?;
    set("routing.codex.args", vec!["--search".to_owned()].into())?;
    set("routing.codex.limits.weekly", toml::Value::Integer(40))?;
    set("routing.codex.models", vec!["gpt".to_owned()].into())?;
    set("routing.codex.session", "fresh".into())?;
    for key in ["weight", "args", "limits.weekly", "models", "session"] {
        let page = read_routing_with(Some(dir.path()), None, &[])?;
        let key = format!("routing.codex.{key}");
        let row = routing_row(&page, &key).unwrap();
        assert!(row.resettable, "{key}");
        let clear = MiscAction::from_text(MiscTab::Routing, &key, row.field, "")?;
        assert_eq!(clear.value, None);
        clear.run(&page, false)?;
        let page = read_routing_with(Some(dir.path()), None, &[])?;
        let row = routing_row(&page, &key).expect("the row stays");
        assert!(!row.resettable, "{key}");
        let table: toml::Table =
            toml::from_str(&std::fs::read_to_string(dir.path().join("routing.toml"))?)?;
        let value = key
            .strip_prefix("routing.codex.")
            .unwrap()
            .split('.')
            .try_fold(table.get("codex").unwrap(), |value, part| value.get(part));
        assert_eq!(value, None, "{key}");
    }
    let routing = route::Settings::load(dir.path())?;
    assert!(routing.models("codex").is_none());
    let policy = RoomPolicy::load(dir.path())?;
    assert_eq!(
        routing.call_sessions("codex", &policy).continuation,
        policy.sessions.continuation
    );
    Ok(())
}

#[test]
fn the_advanced_agent_rows_write_settings_json() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("settings.json");
    let save = |key: &str, text: &str| -> anyhow::Result<()> {
        let page = read_routing_with(None, Some(&path), &[])?;
        let row = routing_row(&page, key).expect("the row");
        assert!(row.field.advanced && row.editable, "{key}");
        MiscAction::from_text(MiscTab::Routing, key, row.field, text)?.run(&page, false)
    };
    save("chairs.codex", "3")?;
    save("statusline.default_models.codex", "gpt")?;
    save("approvals.accounts.codex.quota-ask", "deny")?;
    let file = SettingsFile::load(&path)?;
    assert_eq!(file.settings().chairs.get("codex"), Some(&3));
    assert_eq!(
        file.explicit("statusline.default_models.codex"),
        Some(&serde_json::json!("gpt"))
    );
    assert_eq!(
        file.explicit("approvals.accounts.codex.quota-ask"),
        Some(&serde_json::json!("deny"))
    );
    // Ask, and an empty text, remove the key.
    save("approvals.accounts.codex.quota-ask", "ask")?;
    save("chairs.codex", "")?;
    let file = SettingsFile::load(&path)?;
    assert!(file.explicit("approvals.accounts.codex").is_none());
    assert!(file.explicit("chairs.codex").is_none());
    Ok(())
}

#[test]
fn the_agent_icons_row_sets_every_agent_and_per_agent_styles_stay_possible() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let theme = dir.path().join("theme.toml");
    std::fs::write(&theme, "# mine\n[icons]\nkimi = \"cli\"\n")?;
    let mut file = TomlFile::load(&theme)?;
    assert!(!icons_explicit(&file));
    write_icons(&mut file, Some("ai"), theme_check)?;
    let parsed = Theme::parse(file.text()).unwrap();
    for agent in ICON_AGENTS {
        assert_eq!(
            parsed.icons.get(agent).map(|style| style.key()),
            Some("ai"),
            "{agent}"
        );
    }
    assert_eq!(appearance_value(&parsed, ICONS_KEY), "ai");
    // Theme files keep their shape: the per-agent keys, the other keys and the comment stay.
    assert!(file.text().contains("# mine") && file.text().contains("kimi"));
    assert!(file.get("icons.claude2").is_some());
    assert!(icons_explicit(&file));
    // One agent can still differ in the file; the row then reads mixed.
    file.set("icons.claude2", "cli".into(), theme_check)?;
    let parsed = Theme::parse(file.text()).unwrap();
    assert_eq!(appearance_value(&parsed, ICONS_KEY), MIXED_ICONS);
    write_icons(&mut file, Some("cli"), theme_check)?;
    assert_eq!(
        appearance_value(&Theme::parse(file.text()).unwrap(), ICONS_KEY),
        "cli"
    );
    // Reset removes the agents' keys and leaves the rest.
    write_icons(&mut file, None, theme_check)?;
    assert!(!icons_explicit(&file));
    assert!(file.get("icons.kimi").is_some());
    assert!(write_icons(&mut file, Some("png"), theme_check).is_err());
    // Ten rows became one.
    assert!(APPEARANCE.iter().all(|row| !row.key.starts_with("icons.")));
    assert_eq!(
        APPEARANCE.iter().filter(|row| row.key == ICONS_KEY).count(),
        1
    );
    Ok(())
}

#[test]
fn an_old_hardware_file_with_removed_or_advanced_keys_still_loads() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("hardware.toml");
    std::fs::write(
        &path,
        "level = \"medium\"\n[custom]\ngraph.label_limit = 42\ngraph.shadow_limit = 10\n\
             live.poll_scale = 1.25\nmemory.body_cache = 50\ngraph.curved_edge_limit = 7\n",
    )?;
    let config = hardware::load(&path);
    assert_eq!(config.level, hardware::HardwareLevel::Medium);
    assert_eq!(config.knobs.graph_label_limit, 42);
    assert_eq!(config.knobs.memory_body_cache, 50);
    assert_eq!(config.knobs.graph_curved_edge_limit, 7);
    assert!(config.warnings.is_empty(), "{:?}", config.warnings);
    Ok(())
}

#[test]
fn the_default_row_counts_per_page() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    // General: 58 rows, 35 of them advanced (8 of those decimal); `render.gpu` lives on
    // Performance.
    assert_eq!(general_rows().len(), 58);
    assert_eq!(common(&general_rows()).len(), 23);
    // Appearance: the icons are one row; 3 rows are advanced.
    assert_eq!(APPEARANCE.len(), 19);
    assert_eq!(common(&appearance_rows()).len(), 16);
    // Performance: 12 hardware.toml rows, plus the Graphics card row (settings.json).
    assert_eq!(PERFORMANCE.len(), 12);
    assert_eq!(common(&performance_rows()).len(), 6);
    standard_room(dir.path())?;
    let room = RoomPage::read(dir.path(), false).map_err(|error| anyhow!(error))?;
    let page = read_routing_with(Some(dir.path()), None, &[])?;
    let before: usize = page
        .groups
        .iter()
        .map(|group| ABOVE_DEFAULT_FIELDS.len() + routing_fields(&group.name).count())
        .sum();
    let after: usize = page.groups.iter().map(|group| group.rows.len()).sum();
    // 63 with `merge.unanswered_review`, `merge.unanswered_after` and the three
    // `merge.auto_review` rows (#226), then 65 with the two wiki rows, 66 with
    // `merge.format` (#377), 69 with the wiki model and the note agent and model rows, 80
    // with the keys that had no row (#388), 81 with `merge.keep_awake` (#339), 82 with
    // `tests.quick_timeout` (#339), then 81 after removing `leader.require_model_reason` (#373).
    assert_eq!(room.rows.len(), 81);
    assert!(
        !room
            .rows
            .iter()
            .any(|row| row.key == "leader.require_model_reason")
    );
    for key in ["merge.gate_test_threads", "tests.quick_timeout"] {
        assert!(room.shown_rows().any(|(_, row)| row.key == key), "{key}");
    }
    // Status line and finish notice settings that General shows are left out: seven of them.
    assert_eq!(room.shown_rows().count(), 74);
    let common_room = room
        .shown_rows()
        .filter(|(_, row)| !fields::is_advanced(&row.key))
        .count();
    assert_eq!(common_room, 16);
    // 228 = 8 accounts * (2 above_default rows + routing rows); each also has 6 rows of
    // settings.json.
    assert_eq!((before, after), (228, 276));
    for name in ["claude", "codex"] {
        let group = page.groups.iter().find(|group| group.name == name).unwrap();
        assert_eq!(routing_fields(name).count(), 27);
        assert_eq!(group.rows.len(), 35, "{name}");
        let common = group.rows.iter().filter(|row| !row.field.advanced).count();
        assert_eq!(common, 14, "{name}");
    }
    Ok(())
}

#[test]
fn typed_values_parse_by_kind() {
    assert_eq!(
        Value::parse(RowKind::Whole, " 1500 "),
        Ok(Value::Whole(1500))
    );
    assert!(Value::parse(RowKind::Whole, "-1").is_err());
    assert!(Value::parse(RowKind::Decimal, "nan").is_err());
    assert_eq!(
        Value::parse(RowKind::List, "jobs, , leader"),
        Ok(Value::List(vec!["jobs".into(), "leader".into()]))
    );
    assert_eq!(
        Value::List(vec!["a".into()]).to_json(),
        serde_json::json!(["a"])
    );
    assert_eq!(Value::Whole(3).to_toml().as_integer(), Some(3));
}

#[test]
fn the_performance_page_lists_level_and_the_custom_knobs() {
    let level = find_row(Page::Performance, "level").unwrap();
    assert_eq!(level.kind, RowKind::Choice(settings::LEVELS));
    let listed: Vec<&str> = PERFORMANCE.iter().map(|row| row.key).collect();
    for key in [
        "custom.graph.label_limit",
        "custom.graph.shadow_limit",
        "custom.motion.animations",
        "custom.effects.shadows",
        "custom.live.poll_scale",
        "custom.terminal.scrollback",
        "custom.memory.body_cache",
    ] {
        assert!(listed.contains(&key), "{key} missing from {listed:?}");
    }
    assert_eq!(
        find_row(Page::Performance, "custom.live.poll_scale")
            .unwrap()
            .kind,
        RowKind::Decimal
    );
    assert_eq!(
        find_row(Page::Performance, "custom.effects.shadows")
            .unwrap()
            .kind,
        RowKind::Choice(&["flat", "soft", "full"])
    );
    // The Graphics card row.
    let rows = performance_rows();
    let gpu = rows
        .iter()
        .copied()
        .find(|row| row.key == GPU_KEY)
        .expect("the Graphics card row");
    assert_eq!(gpu.label, "Graphics card");
    assert_eq!(
        gpu.kind,
        RowKind::Choice(&["auto", "integrated", "discrete"])
    );
    // The help says it applies after restart.
    assert!(gpu.restart);
    // It sits right after the hardware level, before the `[custom]` knobs.
    assert_eq!(
        keys(&common(&rows)),
        [
            "level",
            GPU_KEY,
            "custom.motion.animations",
            "custom.effects.shadows",
            "custom.terminal.scrollback",
            "custom.build.scratch"
        ]
    );
    // The General page does not list it: the Performance page owns it.
    assert!(general_rows().iter().all(|row| row.key != GPU_KEY));
    assert!(find_row(Page::Performance, GPU_KEY).is_some());
}

#[test]
fn the_graphics_card_row_writes_a_choice_and_rejects_an_unknown_one() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("settings.json");
    let file = SettingsFile::load(&path)?;
    // The default applies until the file names the key.
    assert_eq!(gpu_value(file.settings()), "auto");
    assert!(file.explicit(GPU_KEY).is_none());

    // The dropdown writes one of the row's words through the settings file.
    let gpu = performance_rows()
        .into_iter()
        .find(|row| row.key == GPU_KEY)
        .unwrap();
    let value = Value::parse(gpu.kind, "discrete").unwrap();
    let mut file = SettingsFile::load(&path)?;
    file.set(GPU_KEY, value.to_json())?;
    let file = SettingsFile::load(&path)?;
    assert_eq!(gpu_value(file.settings()), "discrete");
    assert_eq!(file.explicit(GPU_KEY), Some(&serde_json::json!("discrete")));

    // An unknown word is refused by the write path, and nothing changes.
    let unknown = Value::parse(gpu.kind, "fastest").unwrap();
    let mut file = SettingsFile::load(&path)?;
    assert!(file.set(GPU_KEY, unknown.to_json()).is_err());
    let file = SettingsFile::load(&path)?;
    assert_eq!(gpu_value(file.settings()), "discrete");

    // Reset removes the key, so the default applies again.
    let mut file = SettingsFile::load(&path)?;
    file.unset(GPU_KEY)?;
    assert_eq!(gpu_value(SettingsFile::load(&path)?.settings()), "auto");
    Ok(())
}

#[test]
fn the_graphics_card_row_offers_three_choices_and_keeps_an_unknown_value() -> anyhow::Result<()> {
    // The Graphics card sub-tab of the Performance tab owns the row.
    assert_eq!(SubTab::Hardware.tab(), Tab::Performance);
    assert_eq!(SubTab::Hardware.page(), Page::Performance);
    let gpu = gpu_row();
    assert_eq!(gpu.key, GPU_KEY);
    let choices = row_choices(&gpu);
    assert_eq!(
        choices
            .iter()
            .map(|choice| choice.value.as_str())
            .collect::<Vec<_>>(),
        ["auto", "integrated", "discrete"]
    );
    assert_eq!(row_control(&gpu), Control::DropdownOther);

    // A stored word the list does not know still loads, and the dropdown shows it as Other
    // with its text kept, not dropped.
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("settings.json");
    std::fs::write(&path, r#"{"render": {"gpu": "fastest"}}"#)?;
    let file = SettingsFile::load(&path)?;
    let value = gpu_value(file.settings());
    assert_eq!(value, "fastest");
    let state = crate::state::settings_controls::DropdownOtherState::new(&value, &choices);
    assert!(state.is_other());
    assert_eq!(state.value(), "fastest");
    Ok(())
}

#[test]
fn performance_values_come_from_the_config_in_use() {
    let config = hardware::parse("level = \"light\"\n[custom]\ngraph.label_limit = 42\n");
    assert_eq!(performance_value(&config, "level"), "light");
    assert_eq!(performance_value(&config, "custom.graph.label_limit"), "42");
    assert_eq!(performance_value(&config, "custom.graph.shadow_limit"), "0");
    assert_eq!(
        performance_value(&config, "custom.motion.animations"),
        "false"
    );
    assert_eq!(performance_value(&config, "custom.effects.shadows"), "flat");
    assert_eq!(performance_value(&config, "custom.live.poll_scale"), "2");
    assert_eq!(
        performance_value(&config, "custom.terminal.scrollback"),
        "2000"
    );
    assert_eq!(
        performance_value(&config, "custom.memory.body_cache"),
        "100"
    );
    assert_eq!(
        performance_value(&hardware::HardwareConfig::default(), "level"),
        "auto"
    );
}

/// The same TomlFile edits the view's save makes: `level` top-level, the rest under
/// `[custom]`.
#[test]
fn a_performance_edit_saves_into_hardware_toml_and_reset_removes_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hardware.toml");
    let check = |text: &str| {
        toml::from_str::<toml::Table>(text)
            .map(|_| ())
            .map_err(|error| error.to_string())
    };
    let mut file = settings::TomlFile::load(&path).unwrap();
    file.set("custom.graph.label_limit", 42i64.into(), check)
        .unwrap();
    file.set("level", "medium".into(), check).unwrap();
    let config = hardware::load(&path);
    assert_eq!(config.level, hardware::HardwareLevel::Medium);
    assert_eq!(config.knobs.graph_label_limit, 42);
    assert!(config.pinned.contains("graph.label_limit"));
    assert!(config.warnings.is_empty(), "{:?}", config.warnings);
    assert!(file.get("custom.graph.label_limit").is_some());

    file.unset("custom.graph.label_limit", check).unwrap();
    let config = hardware::load(&path);
    assert_eq!(config.knobs.graph_label_limit, 150);
    assert!(!config.pinned.contains("graph.label_limit"));
    assert!(file.get("custom.graph.label_limit").is_none());
}

#[test]
fn a_bad_hardware_file_warns_and_the_page_still_reads() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hardware.toml");
    std::fs::write(&path, "level = \"high\"\nlevel = \"max\"\n").unwrap();
    let config = hardware::load(&path);
    assert!(!config.warnings.is_empty(), "{:?}", config.warnings);
    // A syntax error falls back to the defaults; nothing fails.
    let expected = hardware::HardwareConfig {
        warnings: config.warnings.clone(),
        ..hardware::HardwareConfig::default()
    };
    assert_eq!(config, expected);
    assert_eq!(performance_value(&config, "level"), "auto");
    // A bad value warns on its key and keeps the default.
    std::fs::write(&path, "[custom]\ngraph.label_limit = \"many\"\n").unwrap();
    let config = hardware::load(&path);
    assert!(
        config
            .warnings
            .iter()
            .any(|w| w.contains("graph.label_limit")),
        "{:?}",
        config.warnings
    );
    assert_eq!(
        performance_value(&config, "custom.graph.label_limit"),
        "300"
    );
}
