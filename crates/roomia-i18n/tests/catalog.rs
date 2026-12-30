use std::collections::BTreeMap;

use roomia_i18n::catalog::{self, check_table, scan_calls};

#[test]
fn no_key_has_conflicting_english_texts() {
    let scan = catalog::scan_workspace().unwrap_or_else(|error| panic!("{error}"));
    assert!(
        scan.conflicts.is_empty(),
        "keys used with different English texts:\n{}",
        scan.conflicts.join("\n")
    );
}

#[test]
fn language_files_match_source_catalog() {
    let scan = catalog::scan_workspace().unwrap_or_else(|error| panic!("{error}"));
    let checks = catalog::check_languages(&scan.entries).unwrap_or_else(|error| panic!("{error}"));

    for check in checks {
        eprintln!(
            "{}.toml: {} of {} keys missing",
            check.code, check.missing, check.total
        );
        if !check.stale.is_empty() {
            eprintln!(
                "warning: {}.toml has {} stale key(s) not found in source:\n  {}",
                check.code,
                check.stale.len(),
                check.stale.join("\n  ")
            );
        }
        assert!(
            check.problems.is_empty(),
            "{}.toml has {} problem(s):\n{}",
            check.code,
            check.problems.len(),
            check.problems.join("\n")
        );
    }
}

#[test]
fn check_table_separates_stale_keys_from_fatal_problems() {
    let entries = BTreeMap::from([
        ("a.ok".to_owned(), "Hello {name}".to_owned()),
        ("a.bad_ph".to_owned(), "Count {n}".to_owned()),
        ("a.empty".to_owned(), "Non-empty".to_owned()),
        ("a.non_str".to_owned(), "Text".to_owned()),
        ("a.missing".to_owned(), "Not translated".to_owned()),
    ]);
    let table: toml::Table = toml::from_str(
        r#"
        "a.ok" = "Ola {name}"
        "a.bad_ph" = "Contagem {wrong}"
        "a.empty" = "   "
        "a.non_str" = 42
        "a.removed" = "Old translation"
        "#,
    )
    .expect("valid test TOML");

    let check = check_table("xx", &table, &entries);
    assert_eq!(check.stale, vec!["a.removed"]);
    assert_eq!(check.missing, 1);
    assert_eq!(check.total, 5);
    assert_eq!(check.problems.len(), 3, "problems: {:?}", check.problems);
}

#[test]
fn scanner_ignores_longer_names_and_methods() {
    let source = r#"
        format("a", "b");
        text("c", "d");
        obj.t("e", "f");
        t("real.key", "Real text");
        roomia_i18n::t("qualified.key", "Qualified");
    "#;
    assert_eq!(
        scan_calls(source),
        vec![
            ("real.key".into(), "Real text".into()),
            ("qualified.key".into(), "Qualified".into()),
        ]
    );
}

#[test]
fn scanner_handles_multiline_and_escapes() {
    let source = "
        t(
            \"a.key\",
            \"line 1\\n\\t\\\"quoted\\\" \\\\ \\u{2026} \\
            continued\",
        );
    ";
    assert_eq!(
        scan_calls(source),
        vec![(
            "a.key".into(),
            "line 1\n\t\"quoted\" \\ \u{2026} continued".into(),
        )]
    );
}

#[test]
fn scanner_skips_comments_and_non_literal_args() {
    let source = r#"
        // t("in.comment", "Ignored")
        /* t("in.block", "Ignored") */
        let quote = '"';
        t("dynamic.key", label_fn());
        t("kept.key", "Kept");
    "#;
    assert_eq!(scan_calls(source), vec![("kept.key".into(), "Kept".into())]);
}
