//! Plugin import, installed rows and permission changes.

use std::{
    env,
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use roomia_core::room::Room;
use roomia_platform::fs as platform_fs;
use roomia_plugin::{
    broker,
    grants::{self, By, Grants},
    install::{self, Package, Paths},
    manifest::Manifest,
};

use super::plugin_approval::{AppApprover, ApprovalSender};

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

pub struct InstallReview {
    package: Package,
    pub permissions: Vec<PermissionRow>,
}

impl InstallReview {
    pub fn download(url: &str) -> Result<Self> {
        require_person()?;
        ensure!(
            url.split_once("://")
                .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("https")),
            "Enter an HTTPS plugin archive URL"
        );
        Ok(Self::new(Package::open(OsStr::new(url))?))
    }

    fn new(package: Package) -> Self {
        let permissions = permission_rows(package.manifest(), |_| false);
        Self {
            package,
            permissions,
        }
    }

    pub fn manifest(&self) -> &Manifest {
        self.package.manifest()
    }

    pub fn source_url(&self) -> Option<String> {
        let mut url = self.package.url()?.clone();
        url.set_query(None);
        url.set_fragment(None);
        Some(url.to_string())
    }

    pub fn commit(&self) -> &str {
        self.package.commit()
    }

    pub fn install(self, paths: &Paths) -> Result<()> {
        let _lock = install::install_lock(&paths.plugins)?;
        let manifest = self.package.manifest();
        let id_dir = paths.plugins.join(&manifest.id);
        match fs::create_dir(&id_dir) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                ensure!(
                    fs::symlink_metadata(&id_dir)?.is_dir(),
                    "Invalid installed plugin directory"
                );
            }
            Err(error) => return Err(error.into()),
        }
        if let Some(current) = install::installed_versions(&id_dir)?.into_iter().max() {
            let version = manifest.version.parse()?;
            ensure!(
                current.cmp(&version).is_lt(),
                "Installed version {current} is at least as new as {version}"
            );
        }
        let destination = id_dir.join(&manifest.version);
        // The shared installer grants common permissions. Keep its grants isolated
        // while it prepares and freezes the package on the destination filesystem.
        let stage = tempfile::tempdir_in(&paths.plugins)?;
        let staging = Paths::from_roots(stage.path(), stage.path());
        let id = manifest.id.clone();
        let package = self.package.install(&staging, By::App, &[])?;
        let mut published = false;
        let result = broker::installed(&staging.plugins, &id).and_then(|(_, manifest)| {
            Grants::update(&paths.grants(), |grants| {
                let now = Utc::now();
                grants.revoke(&id, None);
                grants.renew(&manifest, now)?;
                for permission in self.permissions.iter().filter(|row| row.granted) {
                    grants.grant(&manifest, &permission.name, By::App, now)?;
                }
                // Moving a directory to a different parent requires write access
                // to its root. Its contents stay read-only throughout the move.
                install::set_readonly(&package, false).context("Preparing plugin for publish")?;
                fs::rename(&package, &destination).context("Publishing plugin")?;
                published = true;
                install::set_readonly(&destination, true).context("Freezing installed plugin")?;
                Ok(())
            })
        });
        if result.is_err() {
            if published {
                install::set_readonly(&destination, false).context("Preparing plugin rollback")?;
                fs::rename(&destination, &package).context("Rolling back plugin install")?;
            }
            install::remove(&staging, &id).context("Cleaning up plugin install")?;
        }
        result
    }
}

pub fn require_person() -> Result<()> {
    ensure!(
        std::env::var_os("ROOMIA_ROLE").is_none(),
        "Changing plugin grants requires a person outside a Roomia call"
    );
    Ok(())
}

pub fn run_installed(
    id: &str,
    room: Option<&Path>,
    roomia: Option<&Path>,
    requests: ApprovalSender,
) -> Result<()> {
    require_person()?;
    let paths = Paths::user()?;
    let (dir, manifest) = broker::installed(&paths.plugins, id)?;
    let host = plugin_host(roomia)?;
    let log_dir = broker::default_log_dir().context("Could not locate the plugin activity log")?;
    let room = room
        .filter(|_| grants::declared(&manifest, "room-status"))
        .and_then(|path| Room::open(path).ok());
    let approver = AppApprover::new(requests, manifest.id.clone(), manifest.name.clone());
    broker::run_in_room_with_approver(
        &host,
        &dir,
        manifest,
        &paths,
        &log_dir,
        room,
        Some(Arc::new(approver)),
    )
}

fn plugin_host(roomia: Option<&Path>) -> Result<PathBuf> {
    let name = platform_fs::executable_name("roomia-plugin-host");
    let app = env::current_exe().ok();
    let path = env::var_os("PATH");
    app.as_deref()
        .into_iter()
        .chain(roomia)
        .map(|exe| exe.with_file_name(name.as_ref()))
        .chain(
            path.iter()
                .flat_map(env::split_paths)
                .map(|dir| dir.join(name.as_ref())),
        )
        .find(|file| {
            file.metadata()
                .is_ok_and(|meta| platform_fs::is_executable(file, &meta))
        })
        .context("Could not find roomia-plugin-host")?
        .canonicalize()
        .context("Resolving roomia-plugin-host")
}

pub fn read_rows(paths: &Paths, now: DateTime<Utc>) -> Result<Vec<PluginRow>> {
    let installed = install::list(paths).context("Reading installed plugins")?;
    let grants = Grants::read(&paths.grants()).context("Reading plugin grants")?;
    Ok(rows(installed, &grants, now))
}

fn rows(installed: Vec<Manifest>, grants: &Grants, now: DateTime<Utc>) -> Vec<PluginRow> {
    installed
        .into_iter()
        .map(|manifest| PluginRow {
            permissions: permission_rows(&manifest, |name| grants.is_granted(&manifest, name, now)),
            lease_expired: grants.lease_expired(&manifest, now),
            manifest: Arc::new(manifest),
        })
        .collect()
}

fn permission_rows(manifest: &Manifest, granted: impl Fn(&str) -> bool) -> Vec<PermissionRow> {
    // Keep rows for declared permissions that the broker does not support yet.
    manifest
        .permissions
        .dangerous
        .iter()
        .map(|name| (name, true))
        .chain(manifest.permissions.common.iter().map(|name| (name, false)))
        .map(|(name, dangerous)| PermissionRow {
            name: name.clone(),
            dangerous,
            granted: granted(name),
            unavailable: (!grants::declared(manifest, name)).then_some(match name.as_str() {
                "notes" | "jobs" | "files" => "Unavailable pending review",
                "data" => "Available from step 1",
                "surface" => "Available from step 2",
                "ui.tab" | "ui.command" | "ui.status" => "Available from step 3",
                _ => "Unavailable in this version",
            }),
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

    fn review_source() -> tempfile::TempDir {
        let source = tempfile::tempdir().unwrap();
        fs::write(source.path().join("manifest.toml"), MANIFEST).unwrap();
        fs::write(source.path().join("plugin.wasm"), b"").unwrap();
        fs::write(
            source.path().join(".roomia-pin.toml"),
            concat!(
                "commit = '1234567890123456789012345678901234567890'\n",
                "module_sha256 = 'e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855'\n",
            ),
        )
        .unwrap();
        source
    }

    #[test]
    fn review_rows_put_dangerous_permissions_first_with_switches_off() {
        let source = review_source();
        let review = InstallReview::new(Package::open(source.path().as_os_str()).unwrap());
        let switches = review
            .permissions
            .iter()
            .map(|row| (row.name.as_str(), row.dangerous, row.granted))
            .collect::<Vec<_>>();
        assert_eq!(
            switches,
            [
                ("net", true, false),
                ("notes", true, false),
                ("settings", false, false),
            ]
        );
    }

    #[test]
    fn review_install_writes_only_enabled_grants() {
        let source = review_source();
        for enabled in [None, Some("net"), Some("settings")] {
            let root = tempfile::tempdir().unwrap();
            let paths = Paths::from_roots(&root.path().join("data"), &root.path().join("config"));
            let mut review = InstallReview::new(Package::open(source.path().as_os_str()).unwrap());
            for row in &mut review.permissions {
                row.granted = enabled == Some(row.name.as_str());
            }
            review.install(&paths).unwrap();
            let installed = paths.plugins.join("test-plugin/1.0.0");
            for path in [installed.clone(), installed.join("plugin.wasm")] {
                assert!(fs::metadata(path).unwrap().permissions().readonly());
            }
            let rows = read_rows(&paths, Utc::now()).unwrap();
            assert_eq!(rows[0].manifest.id, "test-plugin");
            let granted = rows[0]
                .permissions
                .iter()
                .filter(|row| row.granted)
                .map(|row| row.name.as_str())
                .collect::<Vec<_>>();
            assert_eq!(granted.as_slice(), enabled.as_slice());
            let grants = fs::read_to_string(paths.grants()).unwrap();
            assert_eq!(
                grants.matches("by = \"app\"").count(),
                enabled.as_slice().len()
            );
            assert_eq!(grants.matches("by = ").count(), enabled.as_slice().len());
            install::remove(&paths, "test-plugin").unwrap();
        }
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
