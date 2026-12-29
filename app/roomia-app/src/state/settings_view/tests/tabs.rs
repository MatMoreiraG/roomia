use super::*;

#[test]
fn every_sub_tab_belongs_to_one_tab_and_maps_to_one_page() {
    let listed: Vec<SubTab> = Tab::ALL
        .iter()
        .flat_map(|tab| tab.subs().to_vec())
        .collect();
    assert_eq!(listed.len(), SubTab::ALL.len());
    for sub in SubTab::ALL {
        assert_eq!(listed.iter().filter(|s| **s == sub).count(), 1, "{sub:?}");
        assert!(sub.tab().subs().contains(&sub), "{sub:?}");
        assert!(!sub.label().is_empty());
        // A Misc-page sub-tab names its file; no other sub-tab does.
        assert_eq!(
            sub.misc_tab().is_some(),
            sub.page() == Page::Misc,
            "{sub:?}"
        );
    }
}

#[test]
fn no_old_page_or_misc_file_is_lost() {
    for page in Page::ALL {
        assert!(
            SubTab::ALL.iter().any(|sub| sub.page() == page),
            "{page:?} has no sub-tab"
        );
    }
    for tab in MiscTab::ALL {
        assert!(
            SubTab::ALL.iter().any(|sub| sub.misc_tab() == Some(tab)),
            "{tab:?} has no sub-tab"
        );
    }
}

#[test]
fn default_sub_tab_is_the_first_and_strips_show_for_several() {
    assert_eq!(Tab::General.default_sub(), SubTab::AppAndRooms);
    assert_eq!(Tab::Room.default_sub(), SubTab::ThisRoom);
    assert_eq!(Tab::Agents.default_sub(), SubTab::Models);
    assert_eq!(Tab::Appearance.default_sub(), SubTab::Theme);
    assert_eq!(Tab::Performance.default_sub(), SubTab::Hardware);
    assert_eq!(Tab::Misc.default_sub(), SubTab::Budgets);
    assert_eq!(Tab::Misc.default_sub().misc_tab(), Some(MiscTab::default()));
    assert_eq!(Tab::About.default_sub(), SubTab::About);
    // Every tab has an Advanced sub-tab, last, so every tab shows its strip.
    for tab in Tab::ALL {
        assert!(tab.has_strip(), "{tab:?}");
        assert!(tab.subs().last().unwrap().is_advanced(), "{tab:?}");
        assert!(!tab.default_sub().is_advanced(), "{tab:?}");
    }
    assert_eq!(SettingsView::new().sub, Tab::General.default_sub());
}

#[test]
fn the_settings_json_rows_split_by_key_into_their_sub_tabs() {
    // The split is by key prefix (`settings_key_sub_tab`), never row position.
    assert_eq!(
        settings_key_sub_tab("on_finish.report"),
        SubTab::NotificationsAndTerminal
    );
    assert_eq!(
        settings_key_sub_tab("statusline.icons"),
        SubTab::NotificationsAndTerminal
    );
    assert_eq!(settings_key_sub_tab("startup.room"), SubTab::AppAndRooms);
    assert_eq!(
        settings_key_sub_tab("close.confirm_running"),
        SubTab::AppAndRooms
    );
    assert_eq!(settings_key_sub_tab("posture.mode"), SubTab::AppAndRooms);
    assert_eq!(settings_key_sub_tab(THEME_FILE_KEY), SubTab::Theme);
    assert_eq!(settings_key_sub_tab(GPU_KEY), SubTab::Hardware);
    assert_eq!(settings_key_sub_tab("roomia_binary"), SubTab::AboutAdvanced);
    for key in [
        "poll.room_ms",
        "close.cancel_wait_s",
        "posture.tight_used",
        "quota.refresh_timeout_s",
        "terminal.quit_grace_ms",
        "garden.max_parallel",
        "statusline.keep_prompts",
        "on_finish.leave_after",
    ] {
        assert_eq!(settings_key_sub_tab(key), SubTab::GeneralAdvanced, "{key}");
    }
}

/// Whether `sub` lists a settings.json key, mirroring the row filters of the file pages.
fn sub_tab_shows_key(sub: SubTab, key: &str) -> bool {
    match sub {
        SubTab::Theme => key == THEME_FILE_KEY,
        SubTab::Hardware => key == GPU_KEY,
        SubTab::AppAndRooms
        | SubTab::NotificationsAndTerminal
        | SubTab::GeneralAdvanced
        | SubTab::AboutAdvanced => {
            key != THEME_FILE_KEY && key != GPU_KEY && settings_key_sub_tab(key) == sub
        }
        _ => false,
    }
}

#[test]
fn every_settings_field_is_claimed_by_exactly_one_sub_tab() {
    for field in settings::FIELDS {
        let subs: Vec<SubTab> = SubTab::ALL
            .into_iter()
            .filter(|sub| sub_tab_shows_key(*sub, field.key))
            .collect();
        assert_eq!(subs, [settings_key_sub_tab(field.key)], "{}", field.key);
    }
}

#[test]
fn about_version_and_stage_labels_match_core_stage() {
    assert_eq!(text::about_version("0.13.0"), "Roomia 0.13.0");
    assert_eq!(
        text::stage_label(roomia_core::stage::Stage::Prototype),
        "Prototype"
    );
    assert_eq!(text::stage_label(roomia_core::stage::Stage::Alpha), "Alpha");
    assert_eq!(text::stage_label(roomia_core::stage::Stage::Beta), "Beta");
    assert_eq!(text::stage_label(roomia_core::stage::Stage::Full), "Full");
    assert_eq!(
        text::stage_label(roomia_core::stage::CURRENT),
        roomia_core::stage::CURRENT.label()
    );
}

#[test]
fn each_tab_remembers_its_sub_tab() {
    let mut view = SettingsView::new();
    view.show_sub(SubTab::ProfileFile);
    assert_eq!((view.tab, view.page), (Tab::Room, Page::Room));
    view.show_tab(Tab::Agents);
    assert_eq!(view.sub, SubTab::Models);
    view.show_sub(SubTab::DisplayNames);
    view.show_tab(Tab::Room);
    assert_eq!(view.sub, SubTab::ProfileFile);
    view.show_tab(Tab::Agents);
    assert_eq!(view.sub, SubTab::DisplayNames);
    assert_eq!(view.page, Page::Misc);
}

#[test]
fn changing_page_drops_the_edit_and_the_status() {
    let mut view = SettingsView::new();
    view.editing = Some(("poll.room_ms".into(), LineInput::new("1")));
    view.status = Some(Status::Saved("x"));
    view.switch_to = Some("mine".into());
    view.show(Page::General);
    assert!(view.editing.is_some());
    view.show(Page::Appearance);
    assert!(view.editing.is_none() && view.status.is_none());
    assert!(view.switch_to.is_none());
}

#[test]
fn enter_while_a_save_runs_keeps_the_edit() {
    let mut view = SettingsView::new();
    view.editing = Some(("max_chairs".into(), LineInput::new("7")));
    view.busy = true;
    assert_eq!(view.submit(), None);
    assert_eq!(
        view.editing,
        Some(("max_chairs".into(), LineInput::new("7")))
    );
    view.busy = false;
    assert_eq!(view.submit().as_deref(), Some("7"));
    assert_eq!(view.editing, None);
}
