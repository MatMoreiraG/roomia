use super::*;

#[test]
fn room_rows_follow_core_fields() {
    let chairs = find_row(Page::Room, "room.chairs").unwrap();
    assert_eq!(chairs.kind, RowKind::Whole);
    assert_eq!(chairs.label, "Chairs");
    assert!(find_row(Page::Room, "sandbox.home").unwrap().restart);
    assert!(!find_row(Page::Room, "calls.mode").unwrap().restart);
    assert!(find_row(Page::Room, SAVE_AS).is_none());
    let list = Value::parse(RowKind::List, "a, b").unwrap();
    assert_eq!(room_value(Some(&list.to_toml_value())), "a, b");
    assert_eq!(Value::Whole(3).to_toml_value(), toml::Value::Integer(3));
}

/// Runs `action` on the room as `page` read it.

#[test]
fn room_advanced_groups_into_sections_and_filters() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    standard_room(dir.path())?;
    let page = RoomPage::read(dir.path(), false).map_err(|error| anyhow!(error))?;
    let all_sections = group_room_advanced(&page, "");
    assert!(all_sections.len() >= 10, "sections: {}", all_sections.len());
    let grouped_count: usize = all_sections.iter().map(|s| s.rows.len()).sum();
    let expected_count = page
        .shown_rows()
        .filter(|(_, row)| fields::is_advanced(&row.key))
        .count();
    assert_eq!(grouped_count, expected_count);

    let filtered = group_room_advanced(&page, "sandbox");
    assert!(!filtered.is_empty());
    assert!(filtered.iter().all(|s| !s.rows.is_empty()));
    assert!(filtered.iter().any(|s| s.id == "sandbox"));
    assert!(group_room_advanced(&page, "zzz-no-such-setting-xyz").is_empty());
    Ok(())
}
