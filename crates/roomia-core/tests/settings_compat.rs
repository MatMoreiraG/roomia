//! Compatibility of `settings.json` with keys this version does not know yet.
//!
//! Each test works in its own temp dir, never the real config folder.

use roomia_core::settings::{ModelPermission, SettingsFile};
use serde_json::{Value, json};
use std::{fs, path::PathBuf};

const MODEL_PERMISSIONS: &str = r#"{
  "model_permissions": {
    "accounts": {
      "claude": {
        "models": { "claude-sonnet-5-5": "direct" },
        "efforts": { "high": "ask" }
      }
    }
  },
  "call_defaults": { "claude": { "model": "claude-sonnet-5-5" } }
}"#;

/// A known boolean key from `FIELDS`; its default is off.
const KNOWN_BOOL_KEY: &str = "sidebar.show_temporary";

fn write_settings(dir: &tempfile::TempDir, text: &str) -> anyhow::Result<PathBuf> {
    let path = dir.path().join("settings.json");
    fs::write(&path, text)?;
    Ok(path)
}

/// Reads the file from disk and returns the top-level object as a JSON value.
fn disk_value(path: &PathBuf) -> anyhow::Result<Value> {
    Ok(serde_json::from_str(&fs::read_to_string(path)?)?)
}

#[test]
fn model_permissions_is_known_and_read() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = write_settings(&dir, MODEL_PERMISSIONS)?;

    let file = SettingsFile::load(&path).expect("settings with model_permissions should load");

    assert!(
        !file.unknown().iter().any(|key| key == "model_permissions"),
        "unknown() should not list model_permissions, got {:?}",
        file.unknown()
    );
    let settings = file.settings();
    assert_eq!(
        settings.model_mark("claude", "claude-sonnet-5-5"),
        ModelPermission::Direct
    );
    assert_eq!(settings.effort_mark("claude", "high"), ModelPermission::Ask);
    assert_eq!(
        settings.model_mark("claude", "other-model"),
        ModelPermission::Ask
    );
    assert_eq!(
        settings.model_mark("claude", "Claude-Sonnet-5-5"),
        ModelPermission::Ask
    );
    Ok(())
}

#[test]
fn invalid_mark_fails_to_load() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = write_settings(
        &dir,
        r#"{"model_permissions": {"accounts": {"claude": {"models": {"m": "maybe"}}}}}"#,
    )?;

    let Err(error) = SettingsFile::load(&path) else {
        panic!("a mark of maybe should not load");
    };
    let text = format!("{error:#}");
    assert!(
        text.contains("model_permissions.accounts.claude.models.m"),
        "error should name the path, got: {text}"
    );
    Ok(())
}

#[test]
fn missing_account_is_ask_and_blocked_is_blocked() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = write_settings(
        &dir,
        r#"{"model_permissions": {"accounts": {"claude": {"models": {"m": "blocked"}}}}}"#,
    )?;

    let file = SettingsFile::load(&path).expect("settings should load");
    let settings = file.settings();
    assert_eq!(settings.model_mark("claude", "m"), ModelPermission::Blocked);
    assert_eq!(settings.model_mark("codex", "m"), ModelPermission::Ask);
    assert_eq!(settings.effort_mark("codex", "high"), ModelPermission::Ask);
    Ok(())
}

#[test]
fn unknown_key_survives_a_set_of_another_key() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = write_settings(&dir, MODEL_PERMISSIONS)?;
    let before = disk_value(&path)?;
    let original = before["model_permissions"].clone();

    let mut file = SettingsFile::load(&path).expect("settings should load");
    file.set(KNOWN_BOOL_KEY, json!(true))
        .expect("setting a known boolean key should save");

    let reloaded = SettingsFile::load(&path).expect("saved settings should reload");
    assert_eq!(reloaded.explicit(KNOWN_BOOL_KEY), Some(&json!(true)));

    let after = disk_value(&path)?;
    assert_eq!(after["model_permissions"], original);
    assert_eq!(reloaded.explicit("model_permissions"), Some(&original));
    Ok(())
}

#[test]
fn unknown_key_inside_call_defaults_fails_to_load() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = write_settings(
        &dir,
        r#"{ "call_defaults": { "claude": { "model_permissions": {} } } }"#,
    )?;

    let Err(error) = SettingsFile::load(&path) else {
        panic!("call_defaults.claude.model_permissions should not load");
    };
    let text = format!("{error:#}");
    assert!(
        text.contains("is not a setting"),
        "error should say the key is not a setting, got: {text}"
    );
    Ok(())
}
