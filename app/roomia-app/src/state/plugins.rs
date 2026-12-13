//! Installed plugin rows and permission changes. The view runs disk operations in the background.

use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use roomia_plugin::{
    broker,
    grants::{self, By, Grants},
    install::{self, Paths},
    manifest::Manifest,
};

pub struct PluginRow {
    pub manifest: Arc<Manifest>,
    pub permissions: Vec<PermissionRow>,
    pub lease_expired: bool,
}

pub struct PermissionRow {
    pub name: String,
    pub dangerous: bool,
    pub granted: bool,
    pub unavailable: Option<&'static str>,
}

pub fn read_rows(paths: &Paths, now: DateTime<Utc>) -> Result<Vec<PluginRow>> {
    let installed = install::list(paths).context("Reading installed plugins")?;
    let grants = Grants::read(&paths.grants()).context("Reading plugin grants")?;
    Ok(rows(installed, &grants, now))
}

fn rows(installed: Vec<Manifest>, grants: &Grants, now: DateTime<Utc>) -> Vec<PluginRow> {
    installed
        .into_iter()
        .map(|manifest| {
            // `declared` only accepts available permissions. The manifest also lists the
            // declarations meant for a later step, which still need a row.
            let permissions = manifest
                .permissions
                .dangerous
                .iter()
                .map(|name| (name, true))
                .chain(manifest.permissions.common.iter().map(|name| (name, false)))
                .map(|(name, dangerous)| PermissionRow {
                    name: name.clone(),
                    dangerous,
                    granted: grants.is_granted(&manifest, name, now),
                    unavailable: (!grants::declared(&manifest, name)).then_some(
                        match name.as_str() {
                            "notes" | "jobs" | "files" => "Unavailable pending review",
                            "data" => "Available from step 1",
                            "surface" => "Available from step 2",
                            "ui.tab" | "ui.command" | "ui.status" => "Available from step 3",
                            _ => "Unavailable in this version",
                        },
                    ),
                })
                .collect();
            PluginRow {
                lease_expired: grants.lease_expired(&manifest, now),
                manifest: Arc::new(manifest),
                permissions,
            }
        })
        .collect()
}

pub fn set_permission(
    paths: &Paths,
    shown: &Manifest,
    permission: &str,
    enabled: bool,
    now: DateTime<Utc>,
) -> Result<()> {
    ensure!(
        grants::declared(shown, permission),
        "{} does not declare an available {permission} permission",
        shown.id
    );
    if enabled {
        let (dir, current) =
            broker::installed(&paths.plugins, &shown.id).context("Reading the installed plugin")?;
        ensure!(
            current.version == shown.version
                && current.module_sha256 == shown.module_sha256
                && grants::declared(&current, permission)
                && grants::requested_scope(&current, permission).to_string()
                    == grants::requested_scope(shown, permission).to_string(),
            "{} changed on disk. Review its permissions again.",
            shown.id
        );
        broker::verified_component(&dir, &current).context("Verifying the plugin module")?;
    }
    Grants::update(&paths.grants(), |grants| {
        change_permission(grants, shown, permission, enabled, now)
    })
    .context("Updating plugin grants")
}

fn change_permission(
    grants: &mut Grants,
    manifest: &Manifest,
    permission: &str,
    enabled: bool,
    now: DateTime<Utc>,
) -> Result<()> {
    if enabled {
        grants.grant(manifest, permission, By::App, now)?;
    } else {
        grants.revoke(&manifest.id, Some(permission));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    const MANIFEST: &str = r#"
schema = 1
id = "test-plugin"
name = "Test plugin"
version = "1.0.0"
kind = "plugin"
description = "Fixture for the Plugins window"
code_license = "MIT"
api = "0.1"
platforms = ["linux", "windows", "macos"]
module = "plugin.wasm"
module_sha256 = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"

[permissions]
common = ["settings"]
dangerous = ["net", "notes"]

[permissions.net]
hosts = ["example.com"]
requests_per_minute = 10
megabytes_per_day = 1

[permissions.notes]
folders = ["docs"]
"#;

    fn installed_plugin() -> (tempfile::TempDir, Paths) {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::from_roots(&root.path().join("data"), &root.path().join("config"));
        let folder = paths.plugins.join("test-plugin/1.0.0");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("manifest.toml"), MANIFEST).unwrap();
        fs::write(folder.join("plugin.wasm"), b"").unwrap();
        (root, paths)
    }

    #[test]
    fn reads_rows_from_an_installed_plugin_folder() {
        let (_root, paths) = installed_plugin();
        let rows = read_rows(&paths, Utc::now()).unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.manifest.name, "Test plugin");
        assert_eq!(row.manifest.version, "1.0.0");
        assert_eq!(row.manifest.id, "test-plugin");
        assert_eq!(row.permissions.len(), 3);
        assert!(row.permissions.iter().all(|permission| !permission.granted));
    }

    #[test]
    fn switch_grants_and_revokes_on_disk() {
        let (_root, paths) = installed_plugin();
        let now = Utc::now();
        let rows = read_rows(&paths, now).unwrap();
        let manifest = &rows[0].manifest;
        set_permission(&paths, manifest, "net", true, now).unwrap();
        assert!(read_rows(&paths, now).unwrap()[0].permissions[0].granted);
        assert!(
            Grants::read(&paths.grants())
                .unwrap()
                .is_granted(manifest, "net", now)
        );
        assert!(
            fs::read_to_string(paths.grants())
                .unwrap()
                .contains("by = \"app\"")
        );
        set_permission(&paths, manifest, "net", false, now).unwrap();
        assert!(!read_rows(&paths, now).unwrap()[0].permissions[0].granted);
        assert!(
            !Grants::read(&paths.grants())
                .unwrap()
                .is_granted(manifest, "net", now)
        );
    }

    #[test]
    fn dangerous_permissions_come_first() {
        let (_root, paths) = installed_plugin();
        let rows = read_rows(&paths, Utc::now()).unwrap();
        let permissions = rows[0]
            .permissions
            .iter()
            .map(|permission| (permission.name.as_str(), permission.dangerous))
            .collect::<Vec<_>>();
        assert_eq!(
            permissions,
            [("net", true), ("notes", true), ("settings", false)]
        );
    }

    #[test]
    fn unavailable_permissions_are_disabled_with_a_reason() {
        let (_root, paths) = installed_plugin();
        let now = Utc::now();
        let rows = read_rows(&paths, now).unwrap();
        let notes = &rows[0].permissions[1];
        assert_eq!(notes.name, "notes");
        assert!(!notes.granted);
        assert_eq!(notes.unavailable, Some("Unavailable pending review"));
        assert!(set_permission(&paths, &rows[0].manifest, "notes", true, now).is_err());
        assert!(!paths.grants().exists());
    }
}
