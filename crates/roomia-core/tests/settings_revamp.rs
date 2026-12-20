//! Regression tests for settings revamp features (#265):
//! unknown-key preservation with `model_permissions`, `call_defaults` strictness,
//! built-in model marks, `model_verdict` precedence, dotted model id round-trips,
//! and `sandbox_ack` confirmation fingerprinting.
//!
//! Each test works in its own temp dir, never the real config or home folder.

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Result, ensure};
use roomia_core::{
    call_policy::{
        CallVerdict, ReviewMode, RoomPolicy, auto_chairs, auto_min_free_mem, model_verdict,
    },
    roles::Policy,
    room::Room,
    route, sandbox_ack,
    settings::{self, ModelPermission, Settings, SettingsFile, builtin_model_mark},
    trust,
};
use serde_json::{Value, json};

fn write_settings(dir: &tempfile::TempDir, text: &str) -> Result<PathBuf> {
    let path = dir.path().join("settings.json");
    fs::write(&path, text)?;
    Ok(path)
}

fn disk_value(path: &Path) -> Result<Value> {
    Ok(serde_json::from_str(&fs::read_to_string(path)?)?)
}

#[test]
fn unknown_top_level_keys_survive_saving_a_model_mark() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = write_settings(
        &dir,
        r#"{
  "future_flag": true,
  "future_section": { "nested": [1, 2], "label": "keep" },
  "model_permissions": {
    "accounts": {
      "claude": {
        "models": { "claude-sonnet-5-5": "direct" }
      }
    }
  }
}"#,
    )?;

    let mut file = SettingsFile::load(&path)?;
    let mut unknown = file.unknown().to_vec();
    unknown.sort();
    assert_eq!(unknown, ["future_flag", "future_section"]);
    assert_eq!(
        file.settings().model_mark("claude", "claude-sonnet-5-5"),
        ModelPermission::Direct
    );

    file.set_model_permission("claude", "claude-opus-5-5", Some(ModelPermission::Blocked))?;

    let reloaded = SettingsFile::load(&path)?;
    assert_eq!(
        reloaded.settings().model_mark("claude", "claude-opus-5-5"),
        ModelPermission::Blocked
    );
    assert_eq!(
        reloaded
            .settings()
            .model_mark("claude", "claude-sonnet-5-5"),
        ModelPermission::Direct
    );

    let on_disk = disk_value(&path)?;
    assert_eq!(on_disk["future_flag"], json!(true));
    assert_eq!(
        on_disk["future_section"],
        json!({ "nested": [1, 2], "label": "keep" })
    );
    Ok(())
}

#[test]
fn unknown_key_in_call_defaults_agent_fails_while_unknown_top_level_loads() -> Result<()> {
    let dir = tempfile::tempdir()?;

    let top_level = write_settings(
        &dir,
        r#"{
  "future_top_level": { "v": 1 },
  "call_defaults": {
    "claude": { "model": "claude-sonnet-5-5" }
  }
}"#,
    )?;
    let loaded = SettingsFile::load(&top_level)?;
    assert_eq!(loaded.unknown(), ["future_top_level"]);
    assert_eq!(
        loaded.settings().call_defaults["claude"].model.as_deref(),
        Some("claude-sonnet-5-5")
    );

    let nested = write_settings(
        &dir,
        r#"{
  "call_defaults": {
    "claude": { "model": "claude-sonnet-5-5", "unknown_field": true }
  }
}"#,
    )?;
    let Err(error) = SettingsFile::load(&nested) else {
        panic!("unknown key inside call_defaults.claude should fail to load");
    };
    let text = format!("{error:#}");
    assert!(
        text.contains("call_defaults.claude.unknown_field") && text.contains("is not a setting"),
        "unexpected error: {text}"
    );
    Ok(())
}

#[test]
fn builtin_model_marks_and_file_overrides_work_in_both_directions() -> Result<()> {
    let defaults = Settings::default();

    for (account, model) in [
        ("codex", "gpt-6.3-astra"),
        ("claude", "claude-sonnet-5-5"),
        ("claude", "claude-haiku-5-5"),
        ("claude2", "claude-sonnet-5-5"),
        ("claude2", "claude-haiku-5-5"),
        ("claude3", "claude-sonnet-5-5"),
        ("claude3", "claude-haiku-5-5"),
        ("agy", "gemini-4-neon"),
        ("agy", "gemini-4-neon-high"),
        ("agy", "gemini-4-neon-low"),
    ] {
        assert_eq!(
            builtin_model_mark(account, model),
            Some(ModelPermission::Direct),
            "builtin_model_mark({account}, {model})"
        );
        assert_eq!(
            defaults.model_mark(account, model),
            ModelPermission::Direct,
            "model_mark({account}, {model})"
        );
    }

    for (account, model) in [
        ("codex", "gpt-6.3"),
        ("claude", "claude-opus-5-5"),
        ("claude2", "claude-opus-5-5"),
        ("agy", "gemini-4-carbon"),
        ("agy", "gemini-4-neonx"),
        ("cursor", "claude-sonnet-5-5"),
    ] {
        assert_eq!(
            builtin_model_mark(account, model),
            None,
            "builtin_model_mark({account}, {model})"
        );
        assert_eq!(
            defaults.model_mark(account, model),
            ModelPermission::Ask,
            "model_mark({account}, {model})"
        );
    }

    let dir = tempfile::tempdir()?;
    let path = write_settings(
        &dir,
        r#"{
  "model_permissions": {
    "accounts": {
      "codex": {
        "models": { "gpt-6.3-astra": "blocked" }
      },
      "claude": {
        "models": {
          "claude-sonnet-5-5": "ask",
          "claude-opus-5-5": "direct"
        }
      }
    }
  }
}"#,
    )?;
    let loaded = SettingsFile::load(&path)?;
    let settings = loaded.settings();

    // Built-in Direct overridden to Blocked or Ask.
    assert_eq!(
        settings.model_mark("codex", "gpt-6.3-astra"),
        ModelPermission::Blocked
    );
    assert_eq!(
        settings.model_mark("claude", "claude-sonnet-5-5"),
        ModelPermission::Ask
    );
    // Built-in Ask overridden to Direct.
    assert_eq!(
        settings.model_mark("claude", "claude-opus-5-5"),
        ModelPermission::Direct
    );
    // Sibling model on the same account keeps its built-in mark.
    assert_eq!(
        settings.model_mark("claude", "claude-haiku-5-5"),
        ModelPermission::Direct
    );
    Ok(())
}

#[test]
fn model_verdict_picks_the_stricter_of_model_and_effort_marks() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = write_settings(
        &dir,
        r#"{
  "model_permissions": {
    "accounts": {
      "claude": {
        "models": {
          "claude-opus-5-5": "blocked",
          "claude-ask": "ask"
        },
        "efforts": {
          "low": "direct",
          "medium": "ask",
          "max": "blocked"
        }
      }
    }
  },
  "call_defaults": {
    "claude": {
      "model": "claude-sonnet-5-5",
      "effort": "low"
    }
  }
}"#,
    )?;
    let loaded = SettingsFile::load(&path)?;
    let settings = loaded.settings();
    let default = settings.call_defaults.get("claude");

    // Direct + Direct (and Direct + omitted effort) -> Direct.
    assert_eq!(
        model_verdict(
            settings,
            "claude",
            None,
            Some("claude-sonnet-5-5"),
            Some("low")
        ),
        CallVerdict::Direct
    );
    assert_eq!(
        model_verdict(settings, "claude", None, Some("claude-sonnet-5-5"), None),
        CallVerdict::Direct
    );
    assert_eq!(
        model_verdict(settings, "claude", default, None, None),
        CallVerdict::Direct
    );

    // Direct + Ask or Ask + Direct -> Ask.
    assert!(matches!(
        model_verdict(
            settings,
            "claude",
            None,
            Some("claude-sonnet-5-5"),
            Some("medium")
        ),
        CallVerdict::Ask { .. }
    ));
    assert!(matches!(
        model_verdict(settings, "claude", None, Some("claude-ask"), Some("low")),
        CallVerdict::Ask { .. }
    ));

    // Blocked model refuses regardless of effort.
    assert!(matches!(
        model_verdict(
            settings,
            "claude",
            None,
            Some("claude-opus-5-5"),
            Some("low")
        ),
        CallVerdict::Refuse { .. }
    ));
    assert!(matches!(
        model_verdict(settings, "claude", None, Some("claude-opus-5-5"), None),
        CallVerdict::Refuse { .. }
    ));

    // Direct model with Blocked effort refuses.
    assert!(matches!(
        model_verdict(
            settings,
            "claude",
            None,
            Some("claude-sonnet-5-5"),
            Some("max")
        ),
        CallVerdict::Refuse { .. }
    ));
    // Ask model with Blocked effort also refuses.
    assert!(matches!(
        model_verdict(settings, "claude", None, Some("claude-ask"), Some("max")),
        CallVerdict::Refuse { .. }
    ));
    Ok(())
}

#[test]
fn set_model_permission_preserves_dots_cleans_on_remove_and_pairs_with_call_defaults() -> Result<()>
{
    let dir = tempfile::tempdir()?;
    let path = write_settings(
        &dir,
        r#"{
  "call_defaults": {
    "codex": { "model": "gpt-6.3-astra" }
  }
}"#,
    )?;
    let mut file = SettingsFile::load(&path)?;

    // Dotted model id round-trips as a single object key without splitting on `.`.
    file.set_model_permission("codex", "gpt-6.3-astra", Some(ModelPermission::Ask))?;
    let on_disk = disk_value(&path)?;
    let models = on_disk["model_permissions"]["accounts"]["codex"]["models"]
        .as_object()
        .expect("codex models object should exist");
    assert_eq!(models.get("gpt-6.3-astra"), Some(&json!("ask")));
    assert!(!models.contains_key("gpt-6"));

    let reloaded = SettingsFile::load(&path)?;
    assert_eq!(
        reloaded.settings().model_mark("codex", "gpt-6.3-astra"),
        ModelPermission::Ask
    );

    // Returning to the built-in value removes the key (passing None) and prunes empty tables.
    assert_eq!(
        builtin_model_mark("codex", "gpt-6.3-astra"),
        Some(ModelPermission::Direct)
    );
    file.set_model_permission("codex", "gpt-6.3-astra", None)?;
    let on_disk = disk_value(&path)?;
    assert!(on_disk.get("model_permissions").is_none());
    assert_eq!(
        SettingsFile::load(&path)?
            .settings()
            .model_mark("codex", "gpt-6.3-astra"),
        ModelPermission::Direct
    );

    // Blocking a model that is the account's call_defaults model refuses default calls;
    // unsetting call_defaults.codex.model clears that default cleanly.
    file.set_model_permission("codex", "gpt-6.3-astra", Some(ModelPermission::Blocked))?;
    let default = file.settings().call_defaults.get("codex");
    assert!(matches!(
        model_verdict(file.settings(), "codex", default, None, None),
        CallVerdict::Refuse { .. }
    ));
    file.unset("call_defaults.codex.model")?;
    let reloaded = SettingsFile::load(&path)?;
    assert!(reloaded.settings().call_defaults.is_empty());
    assert_eq!(
        reloaded.settings().model_mark("codex", "gpt-6.3-astra"),
        ModelPermission::Blocked
    );
    Ok(())
}

#[test]
fn sandbox_confirmation_tracks_confirm_and_invalidates_on_role_or_sandbox_change() -> Result<()> {
    const FIXTURE: &str = "ROOMIA_SANDBOX_ACK_REVAMP_FIXTURE";
    if let Some(root) = env::var_os(FIXTURE) {
        return check_sandbox_confirmation(Path::new(&root));
    }

    let root = tempfile::tempdir()?;
    let mut cmd = Command::new(env::current_exe()?);
    cmd.args([
        "--exact",
        "sandbox_confirmation_tracks_confirm_and_invalidates_on_role_or_sandbox_change",
    ])
    .env_clear()
    .env(FIXTURE, root.path())
    .env("HOME", root.path().join("home"))
    .env("XDG_STATE_HOME", root.path().join("state"))
    .env("XDG_CONFIG_HOME", root.path().join("config"))
    .env("XDG_CACHE_HOME", root.path().join("cache"))
    .env("TMPDIR", root.path());
    #[cfg(windows)]
    {
        cmd.env("USERPROFILE", root.path().join("home"))
            .env("LOCALAPPDATA", root.path().join("localappdata"))
            .env("APPDATA", root.path().join("appdata"))
            .env("TEMP", root.path())
            .env("TMP", root.path());
        if let Some(system_root) = env::var_os("SystemRoot") {
            cmd.env("SystemRoot", system_root);
        }
    }
    let output = cmd.output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    ensure!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn check_sandbox_confirmation(root: &Path) -> Result<()> {
    let room = Room::init(root.join("workspace"))?;
    trust::set(&room.workspace(), true)?;
    fs::write(room.path().join("room.toml"), "[roles]\nsenior = true\n")?;
    fs::write(
        room.path().join("routing.toml"),
        "[codex]\nrole = 'senior'\nsandbox = 'off'\n[claude]\nrole = 'senior'\nsandbox = 'required'\n",
    )?;

    let policy = Policy::load(&room)?;
    let routing = route::Settings::load(room.path())?;

    assert_eq!(
        sandbox_ack::senior_without_sandbox(&routing, &policy, policy.trusted),
        vec!["codex"]
    );
    assert!(sandbox_ack::needs_confirmation(
        "codex", &room, &routing, &policy
    )?);
    assert!(!sandbox_ack::needs_confirmation(
        "claude", &room, &routing, &policy
    )?);

    sandbox_ack::confirm("codex", &room, &routing, &policy)?;
    assert!(!sandbox_ack::needs_confirmation(
        "codex", &room, &routing, &policy
    )?);

    // Changing the sandbox setting changes the fingerprint -> confirmation needed again.
    let changed_sandbox = route::Settings::parse_at(
        "[codex]\nrole = 'senior'\nsandbox = 'best-effort'\n",
        room.path(),
    )?;
    assert!(sandbox_ack::needs_confirmation(
        "codex",
        &room,
        &changed_sandbox,
        &policy
    )?);

    // Changing the role setting changes the fingerprint -> confirmation needed again.
    let changed_role = route::Settings::parse_at(
        "[codex]\nroles = ['junior', 'senior']\nsandbox = 'off'\n",
        room.path(),
    )?;
    assert!(sandbox_ack::needs_confirmation(
        "codex",
        &room,
        &changed_role,
        &policy
    )?);

    Ok(())
}

#[test]
fn room_defaults_follow_the_machine_and_show_in_the_listing() {
    const GIB: u64 = 1 << 30;
    assert_eq!(auto_chairs(4 * GIB, 8), 1);
    assert_eq!(auto_chairs(16 * GIB, 2), 1);
    assert_eq!(auto_chairs(8 * GIB, 4), 2);
    assert_eq!(auto_chairs(64 * GIB, 32), 2);
    assert_eq!(auto_min_free_mem(16 * GIB), 4 * GIB);
    assert_eq!(RoomPolicy::default().merge.review, ReviewMode::Leader);

    let rows = settings::listing(true);
    let default = |key: &str| {
        rows.iter()
            .find(|row| row.file == "room.toml" && row.key == key)
            .unwrap_or_else(|| panic!("{key} is not listed"))
            .default
            .clone()
    };
    assert!(default("room.chairs").starts_with("auto:"));
    assert!(default("room.min_free_mem").starts_with("auto:"));
    assert_eq!(default("merge.review"), "\"leader\"");
    assert_eq!(default("vault.garden_daily_tokens"), "0");
}
