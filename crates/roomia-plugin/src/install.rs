//! Stage, verify and install plugin packages.

use roomia_core::platform::os::fs::FileLock as _;
use std::{
    collections::BTreeSet,
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::{self, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::Stdio,
};

use anyhow::{Context, Result, bail, ensure};
use chrono::Utc;
use flate2::bufread::MultiGzDecoder;
use roomia_plugin_log::sha256_hex;
use tempfile::{NamedTempFile, TempDir};
use toml_edit::DocumentMut;
use url::{Host, Url};

use crate::{
    broker,
    grants::{self, By, Grants},
    manifest::{self, Manifest},
    secrets,
};

const PIN: &str = ".roomia-pin.toml";
const ADOPT_MARKER: &str = ".adopt-origin.toml";
const ADOPT_MARKER_MAX_BYTES: usize = 16 * 1024;
const ADOPT_STAGE_PREFIX: &str = ".adopt-stage-";
/// What `tempfile` puts before the names of the install stages, trash folders and new markers.
const TEMP_PREFIX: &str = ".tmp";
pub(crate) const BLOCK: usize = 512;
pub(crate) const MAX_BYTES: u64 = 64 * 1024 * 1024;
pub(crate) const MAX_FILES: usize = 1024;
// Allow for headers, per-file padding, and the final padded tar record.
const MAX_ARCHIVE: u64 = MAX_BYTES + (MAX_FILES as u64 + 32) * 2 * BLOCK as u64;

#[derive(Debug, Clone)]
pub struct Paths {
    pub plugins: PathBuf,
    pub config: PathBuf,
    pub storage: PathBuf,
}

impl Paths {
    pub fn from_roots(data: &Path, config: &Path) -> Self {
        Self {
            plugins: data.join("plugins"),
            config: config.join("plugins"),
            storage: data.join("plugin-data"),
        }
    }

    pub fn user() -> Result<Self> {
        let data = dirs::data_dir().context("could not locate the Roomia data directory")?;
        let config = dirs::config_dir().context("could not locate the Roomia config directory")?;
        Ok(Self::from_roots(
            &data.join("roomia"),
            &config.join("roomia"),
        ))
    }

    pub fn grants(&self) -> PathBuf {
        self.config.join(grants::FILE_NAME)
    }

    /// Marketplace rollback state and the last verified feeds, next to the grants.
    pub fn market(&self) -> PathBuf {
        self.config.join("market")
    }
}

/// Parsed display parts of a plugin origin (`kind` and optional SHA-256 `digest`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OriginDisplay {
    pub raw: String,
    pub kind: String,
    pub digest: Option<String>,
}

impl OriginDisplay {
    pub fn from_origin(origin: &str) -> Self {
        if let Some((kind, digest)) = manifest::origin_parts(origin) {
            Self {
                raw: origin.to_owned(),
                kind: kind.to_owned(),
                digest: digest.map(str::to_owned),
            }
        } else {
            Self {
                raw: origin.to_owned(),
                kind: origin.to_owned(),
                digest: None,
            }
        }
    }
}

/// Summary of the state that will move (or be kept in place) if the user confirms adoption.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptionMoves {
    pub has_storage: bool,
    pub storage_records: usize,
    pub has_settings: bool,
    pub has_grants: bool,
    pub grant_count: usize,
    pub in_place: bool,
    /// Keyring entries of `old_key` that will move to `new_key`, or that the plugin finds under
    /// its unchanged key when `in_place`. Only plugins that declare secrets are searched; `0`
    /// means none were found or none were looked for.
    pub secrets_count: usize,
}

/// Details presented to the user before confirming origin adoption.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptionInfo {
    pub id: String,
    pub old_origin: OriginDisplay,
    pub new_origin: OriginDisplay,
    pub old_key: String,
    pub new_key: String,
    pub old_version: Option<String>,
    pub new_version: String,
    pub old_commit: Option<String>,
    pub new_commit: String,
    pub old_module_sha256: Option<String>,
    pub new_module_sha256: Option<String>,
    pub old_adopted_from: Option<String>,
    pub is_legacy: bool,
    pub same_path_local: bool,
    pub moves: AdoptionMoves,
}

/// A staged package awaiting explicit user confirmation to adopt existing plugin state.
/// Dropping this value cancels the adoption without touching disk.
pub struct Adoption {
    package: Package,
    info: AdoptionInfo,
}

impl Adoption {
    pub fn info(&self) -> &AdoptionInfo {
        &self.info
    }

    pub fn package(&self) -> &Package {
        &self.package
    }

    pub fn manifest(&self) -> &Manifest {
        &self.package.manifest
    }

    /// Confirm adoption with the declared common permissions plus the explicitly re-confirmed
    /// dangerous permissions.
    pub fn adopt(self, paths: &Paths, by: By, dangerous: &[String]) -> Result<PathBuf> {
        let permissions = self.package.collect_permissions(dangerous)?;
        self.adopt_with_permissions(paths, by, &permissions)
    }

    /// Confirm adoption with the exact permissions selected by the caller.
    /// Every grant from the old origin is cleared first, so a permission left out stays off.
    pub fn adopt_with_permissions(
        self,
        paths: &Paths,
        by: By,
        permissions: &[String],
    ) -> Result<PathBuf> {
        self.adopt_with_permissions_inner(
            paths,
            by,
            permissions,
            #[cfg(test)]
            None,
        )
    }

    fn adopt_with_permissions_inner(
        self,
        paths: &Paths,
        by: By,
        permissions: &[String],
        #[cfg(test)] stop_after: Option<StopAfter>,
    ) -> Result<PathBuf> {
        let _lock = install_lock(&paths.plugins)?;
        recover_adoption_locked(paths)?;
        let current =
            match inspect_install_state(paths, &self.package.manifest, &self.package.commit)? {
                InstallPlan::Adopt(info) => *info,
                InstallPlan::Fresh | InstallPlan::Upgrade => {
                    bail!(
                        "plugin {} no longer needs origin adoption; retry the install",
                        self.package.manifest.id
                    );
                }
            };
        ensure!(
            current.old_key == self.info.old_key
                && current.new_key == self.info.new_key
                && current.old_version == self.info.old_version
                && current.old_commit == self.info.old_commit
                && current.old_module_sha256 == self.info.old_module_sha256
                && current.same_path_local == self.info.same_path_local,
            "installed state of {} changed before adoption was confirmed; retry the install",
            self.package.manifest.id
        );

        if current.same_path_local {
            return self
                .package
                .commit_fresh_or_upgrade(paths, by, permissions, true);
        }

        for permission in permissions {
            ensure!(
                grants::declared(&self.package.manifest, permission),
                "{} does not declare an available {permission} permission",
                self.package.manifest.id
            );
        }
        ensure!(
            self.package.manifest.module_sha256.is_some() || permissions.is_empty(),
            "plugin has no module SHA-256"
        );

        let version: semver::Version = self.package.manifest.version.parse()?;

        // 1. Stage the new payload without renaming it into place.
        let stage = tempfile::Builder::new()
            .prefix(ADOPT_STAGE_PREFIX)
            .tempdir_in(&paths.plugins)?;
        let payload = stage.path().join("package");
        fs::create_dir(&payload)?;
        copy_tree(
            self.package.stage.path(),
            &payload,
            Path::new(""),
            &mut Budget::default(),
        )?;
        write_pin(
            &payload,
            &self.package.manifest,
            &self.package.commit,
            Some(&current.old_origin.raw),
        )?;
        check_payload(&payload, &self.package.manifest)?;
        if let Err(error) = freeze_children(&payload) {
            let _ = make_removable(&payload);
            return Err(error);
        }

        // 2. Refuse if the new key already has state.
        if let Err(error) = ensure_no_state_at(paths, &current.new_key) {
            let _ = make_removable(&payload);
            return Err(error);
        }

        // 3. Write the adoption marker before the first secret is copied. A crash from here on
        // is finished by the next command, so no copy or stage is left without an owner.
        let Some(staged_name) = stage.path().file_name().and_then(OsStr::to_str) else {
            let _ = make_removable(&payload);
            bail!("invalid adoption staging directory name");
        };
        let marker = AdoptMarker {
            old_key: current.old_key,
            new_key: current.new_key,
            secrets: current.moves.secrets_count > 0 || secrets::declared(&self.package.manifest),
            payload: Some(AdoptPayload {
                id: self.package.manifest.id.clone(),
                version,
                staged: staged_name.to_owned(),
                by,
                permissions: permissions.to_vec(),
            }),
        };
        let stage_path = stage.keep();
        let cancel = |error: anyhow::Error| match cancel_adoption(paths, &stage_path) {
            Ok(()) => error,
            Err(cancel) => anyhow::anyhow!(
                "{error:#}; the adoption could not be cancelled, so the next plugin command retries it: {cancel:#}"
            ),
        };
        write_adopt_marker(paths, &marker).map_err(cancel)?;

        // 4. Keyring secrets: store a verified copy of every entry under the new key before
        // anything on disk moves. A secret that cannot be read or stored refuses the adoption
        // here, with the old entries untouched and the marker taken back. If removing the
        // copies already made also fails, keep the marker and stage so a later command
        // finishes the adoption instead of orphaning those copies.
        if marker.secrets
            && let Err(error) = secrets::copy_entries(
                &secrets::service(&marker.old_key),
                &secrets::service(&marker.new_key),
            )
        {
            if secrets::has_leftover_copies(&error) {
                return Err(error.context(format!(
                    "cannot copy all keyring secrets of {} to {}; the adoption marker was kept so the next plugin command retries and finishes it",
                    marker.old_key, marker.new_key
                )));
            }
            return Err(cancel(error.context(format!(
                "adoption refused: cannot copy the keyring secrets of {} to {}; nothing was changed",
                marker.old_key, marker.new_key
            ))));
        }
        #[cfg(test)]
        if stop_after == Some(StopAfter::SecretsCopy) {
            return Ok(stage_path);
        }

        // 5. Move the secrets, rename, re-key grants, install the payload and remove the marker.
        let destination = execute_adoption_steps(
            paths,
            &marker,
            #[cfg(test)]
            stop_after,
        )?;
        Ok(destination.unwrap_or_else(|| {
            paths
                .plugins
                .join(&self.package.manifest.id)
                .join(&self.package.manifest.version)
        }))
    }
}

/// Outcome of a package install attempt.
#[must_use]
pub enum InstallOutcome {
    Installed(PathBuf),
    NeedsAdoption(Box<Adoption>),
}

impl InstallOutcome {
    pub fn installed_path(self) -> Option<PathBuf> {
        match self {
            Self::Installed(path) => Some(path),
            Self::NeedsAdoption(_) => None,
        }
    }
}

pub struct Package {
    stage: TempDir,
    manifest: Manifest,
    commit: String,
    url: Option<Url>,
}

impl Package {
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    pub fn commit(&self) -> &str {
        &self.commit
    }

    pub fn url(&self) -> Option<&Url> {
        self.url.as_ref()
    }

    /// A directory, a plain or gzip-compressed tar, or an HTTPS URL to one of those archives.
    pub fn open(source: &OsStr) -> Result<Self> {
        Self::open_with(source, download)
    }

    pub(crate) fn open_with(
        source: &OsStr,
        fetch: impl FnOnce(&Url) -> Result<NamedTempFile>,
    ) -> Result<Self> {
        let stage = tempfile::tempdir()?;
        let path = Path::new(source);
        let url = source
            .to_str()
            .filter(|text| text.contains("://"))
            .map(Url::parse)
            .transpose()?;
        let (origin, local_commit) = if let Some(url) = &url {
            validate_url(url)?;
            copy_archive(fetch(url)?.reopen()?, stage.path())?;
            let mut url = url.clone();
            url.set_fragment(None);
            (format!("url-{}", sha256_hex(url.as_str().as_bytes())), None)
        } else if fs::symlink_metadata(path)?.is_dir() {
            (
                local_origin(path, "folder")?,
                copy_folder(path, stage.path())?,
            )
        } else {
            ensure!(
                fs::symlink_metadata(path)?.is_file(),
                "expected a plugin folder or archive"
            );
            copy_archive(File::open(path)?, stage.path())?;
            (local_origin(path, "archive")?, None)
        };

        let mut manifest = read_manifest(stage.path())?;
        check_payload(stage.path(), &manifest)?;
        let pin = read_pin_inner(stage.path(), &manifest, false)?;
        manifest.origin = origin;
        let revision = manifest.build.as_ref().map(|build| build.rev.as_str());
        let commit = revision
            .map(str::to_ascii_lowercase)
            .or_else(|| pin.map(|pin| pin.commit))
            .or(local_commit)
            .context("no commit to pin; declare build.rev or install from a Git working tree")?;
        write_pin(stage.path(), &manifest, &commit, None)?;
        Ok(Self {
            stage,
            manifest,
            commit,
            url,
        })
    }

    /// Inspect the install directory under lock (when present) to reject incompatible authors or
    /// state conflicts before prompting and to check whether origin adoption is required.
    pub fn check_adoption(&self, paths: &Paths) -> Result<Option<AdoptionInfo>> {
        let _lock = if paths.plugins.try_exists()? {
            let lock = install_lock(&paths.plugins)?;
            recover_adoption_locked(paths)?;
            Some(lock)
        } else {
            None
        };
        match inspect_install_state(paths, &self.manifest, &self.commit)? {
            InstallPlan::Adopt(info) => Ok(Some(*info)),
            InstallPlan::Fresh | InstallPlan::Upgrade => Ok(None),
        }
    }

    fn collect_permissions(&self, dangerous: &[String]) -> Result<Vec<String>> {
        let mut permissions: Vec<_> = self
            .manifest
            .permissions
            .common
            .iter()
            .filter(|permission| grants::declared(&self.manifest, permission))
            .cloned()
            .collect();
        for permission in dangerous {
            ensure!(
                self.manifest.permissions.dangerous.contains(permission),
                "permission {permission:?} was not requested"
            );
            permissions.push(permission.clone());
        }
        Ok(permissions)
    }

    /// Publish a checked package after the caller obtained consent. Dangerous grants are opt-in.
    pub fn install(self, paths: &Paths, by: By, dangerous: &[String]) -> Result<InstallOutcome> {
        let permissions = self.collect_permissions(dangerous)?;
        self.install_with_permissions(paths, by, &permissions)
    }

    /// Publish with the exact permissions selected in the app.
    pub fn install_with_permissions(
        self,
        paths: &Paths,
        by: By,
        permissions: &[String],
    ) -> Result<InstallOutcome> {
        let _lock = install_lock(&paths.plugins)?;
        recover_adoption_locked(paths)?;
        match inspect_install_state(paths, &self.manifest, &self.commit)? {
            InstallPlan::Adopt(info) => {
                return Ok(InstallOutcome::NeedsAdoption(Box::new(Adoption {
                    package: self,
                    info: *info,
                })));
            }
            InstallPlan::Fresh | InstallPlan::Upgrade => {}
        }
        let destination = self.commit_fresh_or_upgrade(paths, by, permissions, false)?;
        Ok(InstallOutcome::Installed(destination))
    }

    fn commit_fresh_or_upgrade(
        self,
        paths: &Paths,
        by: By,
        permissions: &[String],
        adopt_in_place: bool,
    ) -> Result<PathBuf> {
        let id_dir = paths.plugins.join(&self.manifest.id);
        match fs::create_dir(&id_dir) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                ensure!(
                    fs::symlink_metadata(&id_dir)?.is_dir(),
                    "invalid installed plugin directory"
                );
            }
            Err(error) => return Err(error.into()),
        }
        let destination = id_dir.join(&self.manifest.version);
        let stage = tempfile::tempdir_in(&paths.plugins)?;
        let payload = stage.path().join("package");
        fs::create_dir(&payload)?;
        copy_tree(
            self.stage.path(),
            &payload,
            Path::new(""),
            &mut Budget::default(),
        )?;
        check_payload(&payload, &self.manifest)?;
        if let Err(error) = freeze_children(&payload) {
            let _ = make_removable(&payload);
            return Err(error);
        }

        let commit_grants = Grants::update(&paths.grants(), |grants| {
            let now = Utc::now();
            // `permissions` is the whole confirmed list: anything left off it must not survive.
            grants.revoke(&self.manifest, None);
            if !adopt_in_place || grants.lease(&self.manifest).is_none() || !permissions.is_empty()
            {
                grants.renew(&self.manifest, now)?;
            }
            for permission in permissions {
                grants.grant(&self.manifest, permission, by, now)?;
            }
            fs::rename(&payload, &destination)
                .with_context(|| format!("installing {}", destination.display()))?;
            set_readonly(&destination, true)?;
            Ok(())
        });
        if let Err(error) = commit_grants {
            if payload.exists() {
                make_removable(&payload)?;
            } else {
                set_readonly(&destination, false)?;
                fs::rename(&destination, &payload)?;
                make_removable(&payload)?;
            }
            return Err(error);
        }
        Ok(destination)
    }
}

fn local_origin(path: &Path, kind: &str) -> Result<String> {
    let path = roomia_core::platform::os::fs::canonicalize(path)?;
    Ok(format!(
        "{kind}-{}",
        sha256_hex(path.as_os_str().as_encoded_bytes())
    ))
}

pub fn install_lock(plugins: &Path) -> Result<File> {
    fs::create_dir_all(plugins)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(plugins.join(".install.lock"))?;
    lock.lock_file()?;
    Ok(lock)
}

pub(crate) fn read_lock(plugins: &Path) -> Result<Option<File>> {
    match File::open(plugins.join(".install.lock")) {
        Ok(lock) => {
            lock.lock_file_shared()?;
            Ok(Some(lock))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub fn installed_versions(dir: &Path) -> Result<Vec<semver::Version>> {
    let mut versions = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir()
            && let Some(version) = entry.file_name().to_str().and_then(|s| s.parse().ok())
        {
            versions.push(version);
        }
    }
    Ok(versions)
}

/// The installed plugins, sorted by ID. One that cannot be read never hides the others.
#[derive(Debug, Default)]
pub struct Listing {
    pub plugins: Vec<Manifest>,
    /// Callers must show these: nothing else reports them.
    pub broken: Vec<BrokenPlugin>,
}

/// An installed plugin whose newest version cannot be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokenPlugin {
    pub id: String,
    pub reason: String,
}

pub fn list(paths: &Paths) -> Result<Listing> {
    recover_adoption(paths)?;
    let mut listing = Listing::default();
    let entries = match fs::read_dir(&paths.plugins) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(listing),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(id) = name.to_str().filter(|id| manifest::valid_id(id).is_ok()) else {
            continue;
        };
        match list_entry(paths, &entry, id) {
            Ok(Some(manifest)) => listing.plugins.push(manifest),
            Ok(None) => {}
            Err(error) => listing.broken.push(BrokenPlugin {
                id: id.to_owned(),
                reason: format!("{error:#}"),
            }),
        }
    }
    listing.plugins.sort_by(|a, b| a.id.cmp(&b.id));
    listing.broken.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(listing)
}

/// `None` when the entry holds no installed version.
fn list_entry(paths: &Paths, entry: &fs::DirEntry, id: &str) -> Result<Option<Manifest>> {
    if !entry.file_type()?.is_dir() || installed_versions(&entry.path())?.is_empty() {
        return Ok(None);
    }
    Ok(Some(broker::installed(&paths.plugins, id)?.1))
}

/// What `remove` deletes for one state key (`Manifest::state_key`) of the plugin.
#[derive(Debug, Clone)]
pub struct RemovalTarget {
    pub key: String,
    /// `plugin-data/<key>`, when it exists.
    pub storage: Option<PathBuf>,
    pub storage_records: usize,
    /// `plugins/<key>.toml` in the config folder, when it exists.
    pub settings: Option<PathBuf>,
    /// Keyring entries found for this key. `None` when none were looked for (the plugin
    /// declares no secrets) or the platform cannot list them (`RemovalPlan::secrets_unsupported`).
    pub secrets: Option<usize>,
}

/// Everything `remove` deletes, for the warning shown before it does.
#[derive(Debug, Clone)]
pub struct RemovalPlan {
    pub id: String,
    pub plugin_dir: PathBuf,
    pub versions: Vec<String>,
    /// Installed versions whose manifest cannot be read, with the reason. Their state key is
    /// unknown, so their state is not part of this plan and stays where it is.
    pub unreadable: Vec<String>,
    pub targets: Vec<RemovalTarget>,
    /// Grants in `grants.toml` under any key of the id.
    pub grant_count: usize,
    /// Some installed version declares secrets, so the keyring is searched and cleared.
    pub secrets_checked: bool,
    /// The platform keyring cannot list entries by name: its entries cannot be deleted.
    pub secrets_unsupported: bool,
}

impl RemovalPlan {
    fn same_scope(&self, other: &Self) -> bool {
        self.versions == other.versions
            && self.unreadable == other.unreadable
            && self
                .targets
                .iter()
                .map(|target| &target.key)
                .eq(other.targets.iter().map(|target| &target.key))
    }
}

/// Read what `remove` would delete. The state keys come from the manifests of the installed
/// versions (`state_key()`), matched exactly: `hello` never reaches `hello-world`.
pub fn removal_plan(paths: &Paths, id: &str) -> Result<RemovalPlan> {
    manifest::valid_id(id).map_err(anyhow::Error::msg)?;
    let _lock = install_lock(&paths.plugins)?;
    recover_adoption_locked(paths)?;
    plan_removal(paths, id)
}

fn plan_removal(paths: &Paths, id: &str) -> Result<RemovalPlan> {
    let plugin_dir = paths.plugins.join(id);
    ensure!(
        fs::symlink_metadata(&plugin_dir)?.is_dir(),
        "invalid installed plugin directory"
    );
    let mut versions = installed_versions(&plugin_dir)?;
    versions.sort();
    let mut keys = BTreeSet::new();
    let mut unreadable = Vec::new();
    let mut secrets_checked = false;
    for version in &versions {
        match read_installed(&plugin_dir.join(version.to_string()), id, version) {
            Ok(manifest) => {
                secrets_checked |= secrets::declared(&manifest);
                keys.insert(manifest.state_key().into_owned());
            }
            Err(error) => unreadable.push(format!("{version} ({error:#})")),
        }
    }

    let mut targets = Vec::new();
    let mut secrets_unsupported = false;
    for key in keys {
        let storage = paths.storage.join(&key);
        let storage = match fs::symlink_metadata(&storage) {
            Ok(metadata) => {
                ensure!(
                    metadata.is_dir(),
                    "invalid plugin storage directory {}",
                    storage.display()
                );
                Some(storage)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        let storage_records = match &storage {
            Some(dir) => count_storage_records(dir)?,
            None => 0,
        };
        let settings = paths.config.join(format!("{key}.toml"));
        let settings = match fs::symlink_metadata(&settings) {
            Ok(metadata) => {
                ensure!(
                    metadata.is_file(),
                    "invalid plugin settings file {}",
                    settings.display()
                );
                Some(settings)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        let found = if secrets_checked {
            match secrets::list_entries(&secrets::service(&key)) {
                Ok(names) => Some(names.len()),
                Err(error) if secrets::is_unsupported(&error) => {
                    secrets_unsupported = true;
                    None
                }
                Err(error) => {
                    return Err(error.context(format!(
                        "cannot list the keyring secrets of {key}; nothing was removed"
                    )));
                }
            }
        } else {
            None
        };
        targets.push(RemovalTarget {
            key,
            storage,
            storage_records,
            settings,
            secrets: found,
        });
    }
    let grant_count = Grants::read(&paths.grants())?.id_grant_count(id);
    Ok(RemovalPlan {
        id: id.to_owned(),
        plugin_dir,
        versions: versions.iter().map(ToString::to_string).collect(),
        unreadable,
        targets,
        grant_count,
        secrets_checked,
        secrets_unsupported,
    })
}

/// Remove every installed version of the plugin together with everything it owns: its
/// `plugin-data`, its settings file, its grants and its keyring secrets.
pub fn remove(paths: &Paths, id: &str) -> Result<()> {
    remove_inner(paths, id, None)
}

/// `remove` after the caller showed `shown` to the user. Refuses, removing nothing, if the
/// installed versions or their state keys differ from what was shown.
pub fn remove_planned(paths: &Paths, id: &str, shown: &RemovalPlan) -> Result<()> {
    remove_inner(paths, id, Some(shown))
}

fn remove_inner(paths: &Paths, id: &str, shown: Option<&RemovalPlan>) -> Result<()> {
    manifest::valid_id(id).map_err(anyhow::Error::msg)?;
    let _lock = install_lock(&paths.plugins)?;
    recover_adoption_locked(paths)?;
    let plan = plan_removal(paths, id)?;
    if let Some(shown) = shown {
        ensure!(
            plan.same_scope(shown),
            "the installed state of {id} changed after the warning was shown; nothing was removed"
        );
    }

    // Keyring first: a failure leaves the plugin installed, so the command can be repeated
    // once the keyring works. Only a platform that cannot list entries proceeds, and says so
    // at the end.
    let mut unsupported = Vec::new();
    if plan.secrets_checked {
        for target in &plan.targets {
            let service = secrets::service(&target.key);
            match secrets::clear_entries(&service) {
                Ok(_) => {}
                Err(error) if secrets::is_unsupported(&error) => unsupported.push(service),
                Err(error) => {
                    return Err(error.context(format!(
                        "cannot delete the keyring secrets of {}; nothing else was removed",
                        target.key
                    )));
                }
            }
        }
    }

    // Grants before storage: the plugin may be running. Its broker holds the grants file for the
    // whole of a storage call, so after this no call can write to the folders deleted below.
    Grants::update(&paths.grants(), |grants| {
        grants.revoke_id(id, None);
        Ok(())
    })?;
    for target in &plan.targets {
        // Not `target.storage`: a running plugin may have made the folder after the plan.
        let dir = paths.storage.join(&target.key);
        match fs::remove_dir_all(&dir) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("removing plugin storage {}", dir.display()));
            }
        }
        if let Some(file) = &target.settings {
            fs::remove_file(file)
                .with_context(|| format!("removing plugin settings {}", file.display()))?;
        }
    }

    let trash = tempfile::tempdir_in(&paths.plugins)?;
    let removed = trash.path().join("package");
    fs::rename(&plan.plugin_dir, &removed)?;
    make_removable(&removed)?;
    trash.close()?;
    ensure!(
        unsupported.is_empty(),
        "plugin {id} was removed, but its keyring secrets were not deleted: this platform's keyring \
         cannot list entries by name. Delete the entries of {} in the system keyring by hand",
        unsupported.join(", ")
    );
    Ok(())
}

pub(crate) fn read_installed(dir: &Path, id: &str, version: &semver::Version) -> Result<Manifest> {
    let mut manifest = read_manifest(dir)?;
    ensure!(
        manifest.id == id && manifest.version == version.to_string(),
        "manifest ID/version does not match {}",
        dir.display()
    );
    if let Some(pin) = read_pin(dir, &manifest)? {
        manifest.origin = pin.origin;
    }
    Ok(manifest)
}

pub(crate) fn read_manifest(dir: &Path) -> Result<Manifest> {
    Manifest::read(&dir.join(manifest::FILE_NAME)).map_err(|problems| {
        anyhow::anyhow!(
            problems
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        )
    })
}

fn check_payload(dir: &Path, manifest: &Manifest) -> Result<()> {
    if let Some(module) = &manifest.module {
        package_path(module)?;
        broker::verified_component(dir, manifest)?;
    }
    crate::settings::defaults(manifest)?;
    for asset in assets(manifest) {
        ensure!(
            dir.join(package_path(asset)?).exists(),
            "missing plugin asset {asset:?}"
        );
    }
    Ok(())
}

fn assets(manifest: &Manifest) -> impl Iterator<Item = &str> {
    manifest
        .data
        .iter()
        .flat_map(|data| data.files.iter().map(String::as_str))
        .chain(manifest.provides.iter().flat_map(|provides| {
            [
                &provides.theme,
                &provides.icons,
                &provides.planet,
                &provides.continents,
            ]
            .into_iter()
            .filter_map(|path| path.as_deref())
        }))
}

fn valid_commit(commit: &str) -> bool {
    matches!(commit.len(), 40 | 64) && commit.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(crate) struct Pin {
    pub(crate) commit: String,
    pub(crate) verified: bool,
    pub(crate) origin: String,
    pub(crate) adopted_from: Option<String>,
}

pub(crate) fn read_pin(dir: &Path, manifest: &Manifest) -> Result<Option<Pin>> {
    read_pin_inner(dir, manifest, true)
}

fn read_pin_inner(dir: &Path, manifest: &Manifest, installed: bool) -> Result<Option<Pin>> {
    let path = dir.join(PIN);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(metadata.is_file(), "invalid plugin pin file");
    let mut text = String::new();
    File::open(&path)?.take(1025).read_to_string(&mut text)?;
    ensure!(text.len() <= 1024, "plugin pin file exceeds 1 KiB");
    let pin = text
        .parse::<DocumentMut>()
        .context("invalid plugin pin file")?;
    let commit = pin
        .get("commit")
        .and_then(|item| item.as_str())
        .filter(|commit| valid_commit(commit))
        .context("plugin pin must contain a full Git commit")?;
    if let Some(build) = &manifest.build {
        ensure!(
            commit.eq_ignore_ascii_case(&build.rev),
            "plugin commit does not match its pin"
        );
    }
    let hash = pin.get("module_sha256").and_then(|item| item.as_str());
    ensure!(
        hash.map(str::to_ascii_lowercase)
            == manifest
                .module_sha256
                .as_deref()
                .map(str::to_ascii_lowercase),
        "module SHA-256 does not match its pin"
    );
    let origin = match pin.get("origin").filter(|_| installed) {
        Some(item) => item
            .as_str()
            .filter(|origin| manifest::valid_origin(origin))
            .context("invalid origin in installed plugin pin")?,
        None => manifest::LEGACY_ORIGIN,
    };
    let adopted_from = match pin.get("adopted_from").filter(|_| installed) {
        Some(item) => Some(
            item.as_str()
                .filter(|origin| manifest::valid_origin(origin))
                .context("invalid adopted_from origin in installed plugin pin")?
                .to_owned(),
        ),
        None => None,
    };
    Ok(Some(Pin {
        commit: commit.to_ascii_lowercase(),
        verified: pin.get("verified").and_then(|item| item.as_bool()) == Some(true),
        origin: origin.to_owned(),
        adopted_from,
    }))
}

fn write_pin(
    dir: &Path,
    manifest: &Manifest,
    commit: &str,
    adopted_from: Option<&str>,
) -> Result<()> {
    let mut pin = DocumentMut::new();
    pin["commit"] = toml_edit::value(commit);
    if let Some(hash) = &manifest.module_sha256 {
        pin["module_sha256"] = toml_edit::value(hash.to_ascii_lowercase());
    }
    // Every currently supported install source is unverified. Discard any package-supplied claim.
    pin["verified"] = toml_edit::value(false);
    pin["origin"] = toml_edit::value(manifest.origin());
    if let Some(from) = adopted_from {
        pin["adopted_from"] = toml_edit::value(from);
    }
    fs::write(dir.join(PIN), pin.to_string())?;
    Ok(())
}

enum InstallPlan {
    Fresh,
    Upgrade,
    Adopt(Box<AdoptionInfo>),
}

fn inspect_install_state(paths: &Paths, manifest: &Manifest, commit: &str) -> Result<InstallPlan> {
    let version: semver::Version = manifest.version.parse()?;
    let id_dir = paths.plugins.join(&manifest.id);
    let versions = if id_dir.try_exists()? {
        ensure!(
            fs::symlink_metadata(&id_dir)?.is_dir(),
            "invalid installed plugin directory"
        );
        installed_versions(&id_dir)?
    } else {
        Vec::new()
    };

    if !versions.is_empty() {
        let current_version = versions
            .iter()
            .max()
            .expect("versions is non-empty")
            .clone();
        let mut seen_origin: Option<String> = None;
        let mut current_installed: Option<(Manifest, Option<Pin>)> = None;
        for ver in &versions {
            let dir = id_dir.join(ver.to_string());
            let installed = read_installed(&dir, &manifest.id, ver)?;
            if let Some(prev) = &seen_origin {
                ensure!(
                    prev == &installed.origin,
                    "installed versions of {} have conflicting origins ({prev} and {})",
                    manifest.id,
                    installed.origin,
                );
            } else {
                seen_origin = Some(installed.origin.clone());
            }
            let pin = read_pin(&dir, &installed)?;
            if *ver == current_version {
                current_installed = Some((installed, pin));
            }
        }
        let (installed, pin) = current_installed.expect("newest installed version exists");
        ensure!(
            manifest::authors_compatible(&installed.authors, &manifest.authors),
            "refusing install of {}: authors {:?} are incompatible with installed authors {:?}",
            manifest.id,
            manifest.authors,
            installed.authors,
        );
        if installed.origin == manifest.origin {
            ensure!(
                version > current_version,
                "installed version {current_version} is at least as new as {version}"
            );
            return Ok(InstallPlan::Upgrade);
        }
        ensure!(
            manifest.origin != manifest::LEGACY_ORIGIN,
            "cannot adopt back into legacy origin"
        );
        let old_key = installed.state_key().into_owned();
        let new_key = manifest.state_key().into_owned();
        ensure_no_state_at(paths, &new_key)?;
        // A keyring that cannot be listed refuses the adoption here, before any prompt, rather
        // than leaving secrets behind under the old key.
        let secrets_count = if secrets::declared(&installed) || secrets::declared(manifest) {
            secrets::list_entries(&secrets::service(&old_key))
                .with_context(|| format!("cannot list the keyring secrets of {old_key}"))?
                .len()
        } else {
            0
        };
        let moves = inspect_moves(paths, &old_key, false, secrets_count)?;
        let (old_commit, old_adopted_from) = match pin {
            Some(pin) => (Some(pin.commit), pin.adopted_from),
            None => (None, None),
        };
        return Ok(InstallPlan::Adopt(Box::new(AdoptionInfo {
            id: manifest.id.clone(),
            old_origin: OriginDisplay::from_origin(&installed.origin),
            new_origin: OriginDisplay::from_origin(&manifest.origin),
            old_key,
            new_key,
            old_version: Some(installed.version),
            new_version: manifest.version.clone(),
            old_commit,
            new_commit: commit.to_owned(),
            old_module_sha256: installed.module_sha256,
            new_module_sha256: manifest.module_sha256.clone(),
            old_adopted_from,
            is_legacy: installed.origin == manifest::LEGACY_ORIGIN,
            same_path_local: false,
            moves,
        })));
    }

    if !manifest::is_local_origin(&manifest.origin) {
        return Ok(InstallPlan::Fresh);
    }
    let new_key = manifest.state_key().into_owned();
    // In place nothing changes key, so no secret moves or is lost. But another package at the
    // same path could read the ones already stored, so they need the same consent as the files.
    let secrets_count = if secrets::declared(manifest) {
        secrets::count_stored(&secrets::service(&new_key), manifest)
            .with_context(|| format!("cannot check the keyring secrets of {new_key}"))?
    } else {
        0
    };
    if secrets_count > 0 || has_local_state_at(paths, &new_key)? {
        let moves = inspect_moves(paths, &new_key, true, secrets_count)?;
        return Ok(InstallPlan::Adopt(Box::new(AdoptionInfo {
            id: manifest.id.clone(),
            old_origin: OriginDisplay::from_origin(&manifest.origin),
            new_origin: OriginDisplay::from_origin(&manifest.origin),
            old_key: new_key.clone(),
            new_key,
            old_version: None,
            new_version: manifest.version.clone(),
            old_commit: None,
            new_commit: commit.to_owned(),
            old_module_sha256: None,
            new_module_sha256: manifest.module_sha256.clone(),
            old_adopted_from: None,
            is_legacy: false,
            same_path_local: true,
            moves,
        })));
    }

    Ok(InstallPlan::Fresh)
}

fn has_local_state_at(paths: &Paths, key: &str) -> Result<bool> {
    Ok(paths.storage.join(key).try_exists()?
        || paths.config.join(format!("{key}.toml")).try_exists()?
        || Grants::read(&paths.grants())?.has_active_grants(key))
}

fn ensure_no_state_at(paths: &Paths, key: &str) -> Result<()> {
    ensure!(
        !paths.storage.join(key).try_exists()?,
        "refusing adoption: storage already exists for target key {key}"
    );
    ensure!(
        !paths.config.join(format!("{key}.toml")).try_exists()?,
        "refusing adoption: settings file already exists for target key {key}"
    );
    ensure!(
        !Grants::read(&paths.grants())?.has_active_grants(key),
        "refusing adoption: grants already exist for target key {key}"
    );
    Ok(())
}

fn inspect_moves(
    paths: &Paths,
    key: &str,
    in_place: bool,
    secrets_count: usize,
) -> Result<AdoptionMoves> {
    let storage_dir = paths.storage.join(key);
    let (has_storage, storage_records) = if storage_dir.try_exists()? {
        ensure!(
            fs::symlink_metadata(&storage_dir)?.is_dir(),
            "invalid plugin storage directory {}",
            storage_dir.display()
        );
        (true, count_storage_records(&storage_dir)?)
    } else {
        (false, 0)
    };
    let has_settings = paths.config.join(format!("{key}.toml")).try_exists()?;
    let grants = Grants::read(&paths.grants())?;
    let grant_count = grants.grant_count(key);
    let has_grants = grant_count > 0 || grants.has_entry(key);
    Ok(AdoptionMoves {
        has_storage,
        storage_records,
        has_settings,
        has_grants,
        grant_count,
        in_place,
        secrets_count,
    })
}

fn count_storage_records(dir: &Path) -> Result<usize> {
    let mut count = 0usize;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let is_record = name.to_str().is_some_and(|name| {
            name.len() == 64 && name.bytes().all(|byte| byte.is_ascii_hexdigit())
        });
        if is_record && entry.file_type()?.is_file() {
            count += 1;
        }
    }
    Ok(count)
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum StopAfter {
    SecretsCopy,
    SecretsMove,
    StorageRename,
}

struct AdoptPayload {
    id: String,
    version: semver::Version,
    staged: String,
    by: By,
    permissions: Vec<String>,
}

struct AdoptMarker {
    old_key: String,
    new_key: String,
    /// Keyring secrets move with the rest. Decided once, when the marker is written, so a
    /// replay does the same thing whatever the manifests on disk say by then.
    secrets: bool,
    payload: Option<AdoptPayload>,
}

fn write_adopt_marker(paths: &Paths, marker: &AdoptMarker) -> Result<()> {
    fs::create_dir_all(&paths.plugins)?;
    let mut doc = DocumentMut::new();
    doc["schema"] = toml_edit::value(1i64);
    doc["old_key"] = toml_edit::value(marker.old_key.as_str());
    doc["new_key"] = toml_edit::value(marker.new_key.as_str());
    doc["secrets"] = toml_edit::value(marker.secrets);
    if let Some(payload) = &marker.payload {
        doc["id"] = toml_edit::value(payload.id.as_str());
        doc["version"] = toml_edit::value(payload.version.to_string());
        doc["staged"] = toml_edit::value(payload.staged.as_str());
        doc["by"] = toml_edit::value(payload.by.as_str());
        doc["permissions"] = toml_edit::value(toml_edit::Value::Array(
            payload.permissions.iter().map(String::as_str).collect(),
        ));
    }
    let path = paths.plugins.join(ADOPT_MARKER);
    let mut temp = NamedTempFile::new_in(&paths.plugins)?;
    temp.write_all(doc.to_string().as_bytes())?;
    temp.as_file().sync_all()?;
    temp.persist(&path)
        .with_context(|| format!("writing {}", path.display()))?;
    roomia_core::platform::os::fs::sync_dir(&paths.plugins)?;
    Ok(())
}

fn read_adopt_marker(path: &Path) -> Result<AdoptMarker> {
    let metadata = fs::symlink_metadata(path)?;
    ensure!(metadata.is_file(), "invalid adoption marker file");
    let mut text = String::new();
    File::open(path)?
        .take((ADOPT_MARKER_MAX_BYTES + 1) as u64)
        .read_to_string(&mut text)?;
    ensure!(
        text.len() <= ADOPT_MARKER_MAX_BYTES,
        "adoption marker exceeds {ADOPT_MARKER_MAX_BYTES} bytes"
    );
    let doc = text
        .parse::<DocumentMut>()
        .context("invalid adoption marker TOML")?;
    ensure!(
        doc.get("schema").and_then(|item| item.as_integer()) == Some(1),
        "unsupported adoption marker schema"
    );
    let old_key = doc
        .get("old_key")
        .and_then(|item| item.as_str())
        .context("adoption marker missing old_key")?
        .to_owned();
    let new_key = doc
        .get("new_key")
        .and_then(|item| item.as_str())
        .context("adoption marker missing new_key")?
        .to_owned();
    let (old_id, _) = grants::parse_state_key(&old_key)?;
    let (new_id, new_origin) = grants::parse_state_key(&new_key)?;
    ensure!(
        old_id == new_id,
        "adoption marker keys belong to different plugin IDs ({old_id} vs {new_id})"
    );
    ensure!(
        new_origin.is_some(),
        "adoption marker new_key cannot be a legacy key"
    );
    ensure!(old_key != new_key, "adoption marker keys must differ");
    // Markers written before keyring secrets moved have no field: nothing to move.
    let secrets = match doc.get("secrets") {
        None => false,
        Some(item) => item
            .as_bool()
            .context("adoption marker secrets must be true or false")?,
    };

    let has_payload = ["id", "version", "staged", "by", "permissions"]
        .iter()
        .any(|key| doc.contains_key(key));
    let payload = if has_payload {
        let id = doc
            .get("id")
            .and_then(|item| item.as_str())
            .context("adoption marker missing id")?
            .to_owned();
        ensure!(
            id == old_id,
            "adoption marker id {id:?} does not match keys for {old_id:?}"
        );
        let version: semver::Version = doc
            .get("version")
            .and_then(|item| item.as_str())
            .context("adoption marker missing version")?
            .parse()
            .context("invalid version in adoption marker")?;
        let staged = doc
            .get("staged")
            .and_then(|item| item.as_str())
            .context("adoption marker missing staged path")?
            .to_owned();
        ensure!(
            staged.starts_with(ADOPT_STAGE_PREFIX)
                && !staged.contains(['/', '\\', '\0'])
                && staged != "."
                && staged != "..",
            "invalid staged path in adoption marker"
        );
        let by = doc
            .get("by")
            .and_then(|item| item.as_str())
            .and_then(By::parse)
            .context("invalid by value in adoption marker")?;
        let permissions = doc
            .get("permissions")
            .and_then(|item| item.as_array())
            .context("adoption marker missing permissions array")?
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_owned)
                    .context("adoption marker permissions must be strings")
            })
            .collect::<Result<Vec<_>>>()?;
        Some(AdoptPayload {
            id,
            version,
            staged,
            by,
            permissions,
        })
    } else {
        None
    };

    Ok(AdoptMarker {
        old_key,
        new_key,
        secrets,
        payload,
    })
}

/// The newest installed version of `id`, for a command that then writes the plugin's settings,
/// secrets, grants or storage. An interrupted adoption is finished first: until then the old
/// version is still in place, and anything written under its key would make every later replay
/// refuse. A replay that fails is an error, so the caller stops before writing.
pub fn current(paths: &Paths, id: &str) -> Result<(PathBuf, Manifest)> {
    recover_adoption(paths).context("finishing an interrupted plugin adoption")?;
    broker::installed(&paths.plugins, id)
}

fn recover_adoption(paths: &Paths) -> Result<bool> {
    let marker_path = paths.plugins.join(ADOPT_MARKER);
    if !marker_path.try_exists()? {
        return Ok(false);
    }
    let _lock = install_lock(&paths.plugins)?;
    recover_adoption_locked(paths)
}

fn recover_adoption_locked(paths: &Paths) -> Result<bool> {
    let marker_path = paths.plugins.join(ADOPT_MARKER);
    let interrupted = marker_path.try_exists()?;
    if interrupted {
        let marker = read_adopt_marker(&marker_path)?;
        execute_adoption_steps(
            paths,
            &marker,
            #[cfg(test)]
            None,
        )?;
    }
    // Only now: until its replay is done, an adoption still needs its stage.
    sweep_leftovers(&paths.plugins);
    Ok(interrupted)
}

/// Delete the stage and trash folders and the temporary files that a crash left in the plugins
/// folder. Whoever makes one holds the install lock, as the caller does, so none is in use.
/// Best effort: what cannot be deleted now is tried again by the next command.
fn sweep_leftovers(plugins: &Path) {
    let Ok(entries) = fs::read_dir(plugins) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let leftover = [TEMP_PREFIX, ADOPT_STAGE_PREFIX]
            .iter()
            .any(|prefix| name.as_encoded_bytes().starts_with(prefix.as_bytes()));
        if !leftover {
            continue;
        }
        let path = entry.path();
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            let _ = make_removable(&path);
            let _ = fs::remove_dir_all(&path);
        } else {
            let _ = fs::remove_file(&path);
        }
    }
}

/// Take back an adoption that has not moved anything yet. The stage goes last: if the marker
/// cannot be removed, its replay still needs the stage.
fn cancel_adoption(paths: &Paths, stage: &Path) -> Result<()> {
    remove_adopt_marker(paths)?;
    let _ = make_removable(stage);
    let _ = fs::remove_dir_all(stage);
    Ok(())
}

fn remove_adopt_marker(paths: &Paths) -> Result<()> {
    match fs::remove_file(paths.plugins.join(ADOPT_MARKER)) {
        Ok(()) => roomia_core::platform::os::fs::sync_dir(&paths.plugins)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn execute_adoption_steps(
    paths: &Paths,
    marker: &AdoptMarker,
    #[cfg(test)] stop_after: Option<StopAfter>,
) -> Result<Option<PathBuf>> {
    // Step 0: move the keyring secrets. Every old entry is deleted only after its copy under
    // the new key is stored and read back, a repeat after a crash accepts copies that are
    // already there, and any failure stops here with the marker kept for the next replay,
    // before anything else has moved.
    if marker.secrets {
        let old_service = secrets::service(&marker.old_key);
        let new_service = secrets::service(&marker.new_key);
        secrets::move_entries(&old_service, &new_service).with_context(|| {
            format!(
                "moving the keyring secrets of {} to {}; the old entries are kept until every copy is stored",
                marker.old_key, marker.new_key
            )
        })?;
    }
    #[cfg(test)]
    if stop_after == Some(StopAfter::SecretsMove) {
        return Ok(None);
    }

    // Step 1: rename plugin-data/<old_key> to <new_key>.
    let old_storage = paths.storage.join(&marker.old_key);
    let new_storage = paths.storage.join(&marker.new_key);
    if old_storage.try_exists()? {
        ensure!(
            !new_storage.try_exists()?,
            "refusing adoption replay: storage already exists at {}",
            new_storage.display()
        );
        fs::rename(&old_storage, &new_storage).with_context(|| {
            format!(
                "moving plugin storage {} to {}",
                old_storage.display(),
                new_storage.display()
            )
        })?;
        roomia_core::platform::os::fs::sync_dir(&paths.storage)?;
    }
    #[cfg(test)]
    if stop_after == Some(StopAfter::StorageRename) {
        return Ok(None);
    }

    // Step 2: rename plugins/<old_key>.toml to <new_key>.toml.
    let old_settings = paths.config.join(format!("{}.toml", marker.old_key));
    let new_settings = paths.config.join(format!("{}.toml", marker.new_key));
    if old_settings.try_exists()? {
        ensure!(
            !new_settings.try_exists()?,
            "refusing adoption replay: settings already exist at {}",
            new_settings.display()
        );
        fs::rename(&old_settings, &new_settings).with_context(|| {
            format!(
                "moving plugin settings {} to {}",
                old_settings.display(),
                new_settings.display()
            )
        })?;
        roomia_core::platform::os::fs::sync_dir(&paths.config)?;
    }

    // Step 3: re-key grants table entry inside Grants::update and write grants.toml atomically.
    let staged_payload = marker.payload.as_ref().map(|p| {
        (
            p,
            paths.plugins.join(&p.staged).join("package"),
            paths.plugins.join(&p.id).join(p.version.to_string()),
        )
    });
    let current_grants = Grants::read(&paths.grants())?;
    let needs_grants_write = current_grants.has_entry(&marker.old_key)
        || match &staged_payload {
            Some((_, payload, _)) => {
                payload.try_exists()? || !current_grants.has_entry(&marker.new_key)
            }
            None => false,
        };
    if needs_grants_write {
        let new_manifest = match &staged_payload {
            Some((p, payload, destination)) => {
                let dir = if payload.try_exists()? {
                    payload.as_path()
                } else {
                    destination.as_path()
                };
                let manifest = read_installed(dir, &p.id, &p.version)?;
                ensure!(
                    manifest.state_key() == marker.new_key,
                    "staged package key {} does not match adoption marker {}",
                    manifest.state_key(),
                    marker.new_key,
                );
                Some((p, manifest))
            }
            None => None,
        };
        Grants::update(&paths.grants(), |grants| {
            let now = Utc::now();
            if grants.has_entry(&marker.old_key) {
                grants.rekey(&marker.old_key, &marker.new_key)?;
            }
            if let Some((p, manifest)) = &new_manifest {
                // The marker holds the whole confirmed list, common permissions included.
                grants.revoke(manifest, None);
                if grants.lease(manifest).is_none() || !p.permissions.is_empty() {
                    grants.renew(manifest, now)?;
                }
                for permission in &p.permissions {
                    grants.grant(manifest, permission, p.by, now)?;
                }
            }
            Ok(())
        })?;
    }

    // Step 4: install the staged payload into place and clean up old-origin versions.
    let mut installed_destination = None;
    if let Some((p, payload, destination)) = &staged_payload {
        let id_dir = paths.plugins.join(&p.id);
        match fs::create_dir(&id_dir) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                ensure!(
                    fs::symlink_metadata(&id_dir)?.is_dir(),
                    "invalid installed plugin directory"
                );
            }
            Err(error) => return Err(error.into()),
        }
        let staged_dir = paths.plugins.join(&p.staged);
        if payload.try_exists()? {
            let existing_versions = installed_versions(&id_dir)?;
            let trash = tempfile::tempdir_in(&paths.plugins)?;
            let mut moved_old = Vec::new();
            for ver in existing_versions {
                let src = id_dir.join(ver.to_string());
                let dst = trash.path().join(ver.to_string());
                set_readonly(&src, false)?;
                fs::rename(&src, &dst)?;
                moved_old.push((src, dst));
            }
            let install_result = (|| -> Result<()> {
                fs::rename(payload, destination)
                    .with_context(|| format!("installing {}", destination.display()))?;
                set_readonly(destination, true)?;
                roomia_core::platform::os::fs::sync_dir(&id_dir)?;
                Ok(())
            })();
            if let Err(error) = install_result {
                if !destination.try_exists().unwrap_or(false) {
                    for (src, dst) in moved_old {
                        if fs::rename(&dst, &src).is_ok() {
                            let _ = set_readonly(&src, true);
                        }
                    }
                }
                return Err(error);
            }
            for (_, dst) in moved_old {
                make_removable(&dst)?;
            }
            trash.close()?;
        } else if destination.try_exists()? {
            set_readonly(destination, true)?;
        }
        if staged_dir.try_exists()? {
            make_removable(&staged_dir)?;
            fs::remove_dir_all(&staged_dir)?;
        }
        installed_destination = Some(destination.clone());
    }

    // Step 5: remove the marker file.
    remove_adopt_marker(paths)?;

    Ok(installed_destination)
}

/// Unpack an archive aside and stage what its manifest declares, as for a folder.
fn copy_archive(file: File, stage: &Path) -> Result<()> {
    let mut unpacked = tempfile::tempdir()?;
    extract_archive(file, &mut unpacked)?;
    copy_declared(unpacked.path(), stage)?;
    Ok(())
}

/// Copy the manifest, the files it declares and the pin. Returns whether they name a commit.
fn copy_declared(source: &Path, stage: &Path) -> Result<bool> {
    let mut budget = Budget::default();
    let mut files = BTreeSet::from([PathBuf::from(manifest::FILE_NAME)]);
    copy_tree(source, stage, Path::new(manifest::FILE_NAME), &mut budget)
        .with_context(|| format!("reading {}", manifest::FILE_NAME))?;
    let manifest = read_manifest(stage)?;
    for path in manifest
        .module
        .iter()
        .map(String::as_str)
        .chain(assets(&manifest))
    {
        let path = package_path(path)?;
        ensure!(path != Path::new(PIN), "reserved package path {PIN}");
        files.insert(path);
    }
    for path in files
        .into_iter()
        .filter(|path| path != Path::new(manifest::FILE_NAME))
    {
        // Check the ancestors before touching a declared file or directory.
        for parent in path
            .ancestors()
            .skip(1)
            .filter(|path| !path.as_os_str().is_empty())
        {
            ensure!(
                fs::symlink_metadata(source.join(parent))?.is_dir(),
                "package path {} traverses a non-directory or symlink",
                path.display()
            );
        }
        if !stage.join(&path).exists() {
            copy_tree(source, stage, &path, &mut budget)?;
        }
    }
    let has_pin = source.join(PIN).try_exists()?;
    if has_pin {
        copy_tree(source, stage, Path::new(PIN), &mut budget)?;
    }
    Ok(manifest.build.is_some() || has_pin)
}

fn copy_folder(source: &Path, stage: &Path) -> Result<Option<String>> {
    if copy_declared(source, stage)? {
        return Ok(None);
    }
    let output = roomia_core::platform::os::programs::git()
        .arg("-C")
        .arg(source)
        .args(["rev-parse", "--verify", "HEAD^{commit}"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success());
    Ok(output.and_then(|output| {
        let commit = String::from_utf8(output.stdout).ok()?;
        valid_commit(commit.trim()).then(|| commit.trim().to_ascii_lowercase())
    }))
}

fn copy_tree(from: &Path, to: &Path, path: &Path, budget: &mut Budget) -> Result<()> {
    let source = from.join(path);
    let metadata = fs::symlink_metadata(&source)?;
    if metadata.is_file() {
        budget.add(metadata.len())?;
        let mut file = File::open(&source)?.take(metadata.len() + 1);
        let mut target = create_file(&to.join(path))?;
        ensure!(
            io::copy(&mut file, &mut target)? == metadata.len(),
            "package changed while copying"
        );
        return Ok(());
    }
    ensure!(
        metadata.is_dir(),
        "package contains a symlink or special file at {}",
        path.display()
    );
    if !path.as_os_str().is_empty() {
        budget.add(0)?;
        fs::create_dir_all(to.join(path))?;
    }
    for entry in fs::read_dir(source)? {
        let child = path.join(entry?.file_name());
        let name = child
            .iter()
            .map(OsStr::to_str)
            .collect::<Option<Vec<_>>>()
            .context("package path is not UTF-8")?
            .join("/");
        let child = package_path(&name)?;
        copy_tree(from, to, &child, budget)?;
    }
    Ok(())
}

fn create_file(path: &Path) -> Result<File> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    Ok(OpenOptions::new().create_new(true).write(true).open(path)?)
}

fn validate_url(url: &Url) -> Result<()> {
    ensure!(
        url.scheme() == "https"
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none(),
        "plugin archive URLs must use HTTPS without credentials"
    );
    let local = match url.host() {
        Some(Host::Ipv4(_) | Host::Ipv6(_)) => true,
        Some(Host::Domain(domain)) => {
            domain == "localhost"
                || domain.ends_with(".localhost")
                || domain.ends_with(".local")
                || domain.ends_with(".internal")
        }
        None => false,
    };
    ensure!(
        !local,
        "plugin archive URLs must name a public domain, not an IP address or local host"
    );
    Ok(())
}

// Redirect targets are not re-checked here, so a redirect to an IP literal or local host stays a known gap.
fn download(url: &Url) -> Result<NamedTempFile> {
    let mut temp = NamedTempFile::new()?;
    let mut child = roomia_core::platform::os::programs::command("curl")
        .args([
            "--disable",
            "--fail",
            "--silent",
            "--location",
            "--max-redirs",
            "3",
            "--max-time",
            "60",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--max-filesize",
        ])
        .arg(MAX_ARCHIVE.to_string())
        .arg("--")
        .arg(url.as_str())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("starting curl to download the plugin archive")?;
    let mut output = child
        .stdout
        .take()
        .expect("curl stdout is piped")
        .take(MAX_ARCHIVE + 1);
    let copied = io::copy(&mut output, &mut temp);
    if copied.as_ref().is_err() || output.limit() == 0 {
        let _ = child.kill();
    }
    let status = child.wait()?;
    ensure!(
        copied? <= MAX_ARCHIVE,
        "plugin download exceeds the archive size limit"
    );
    ensure!(
        status.success(),
        "curl could not download the plugin archive ({status})"
    );
    Ok(temp)
}

#[derive(Default)]
pub(crate) struct Budget {
    files: usize,
    bytes: u64,
}

impl Budget {
    pub(crate) fn add(&mut self, bytes: u64) -> Result<()> {
        self.files += 1;
        ensure!(
            self.files <= MAX_FILES,
            "plugin package exceeds {MAX_FILES} entries"
        );
        ensure!(
            bytes <= MAX_BYTES - self.bytes,
            "plugin package exceeds 64 MiB"
        );
        self.bytes += bytes;
        Ok(())
    }
}

/// Extract a plain or gzip-compressed tar into an empty staging directory.
/// On error the caller can discard the staging directory and its partial contents.
pub fn extract_archive(file: File, stage: &mut TempDir) -> Result<()> {
    let stage = stage.path();
    ensure!(
        fs::read_dir(stage)?.next().is_none(),
        "plugin archive staging directory is not empty"
    );
    ensure!(
        file.metadata()?.len() <= MAX_ARCHIVE,
        "plugin archive exceeds the size limit"
    );
    let mut reader = BufReader::new(file);
    use io::BufRead;
    let gzip = reader.fill_buf()?.starts_with(&[0x1f, 0x8b]);
    let mut reader: Box<dyn Read> = if gzip {
        Box::new(MultiGzDecoder::new(reader).take(MAX_ARCHIVE + 1))
    } else {
        Box::new(reader)
    };
    let mut budget = Budget::default();
    let mut names = BTreeSet::new();
    loop {
        let mut header = [0; BLOCK];
        reader
            .read_exact(&mut header)
            .context("reading tar entry header")?;
        if header == [0; BLOCK] {
            reader
                .read_exact(&mut header)
                .context("reading tar end marker")?;
            ensure!(header == [0; BLOCK], "invalid tar end marker");
            let remaining = io::copy(&mut reader, &mut ZeroPadding)?;
            ensure!(
                remaining <= (32 * BLOCK) as u64,
                "tar end padding exceeds the size limit"
            );
            return Ok(());
        }
        ensure!(
            octal(&header[148..156])? == checksum(&header),
            "invalid tar header checksum"
        );
        let directory = match header[156] {
            0 | b'0' => false,
            b'5' => true,
            _ => bail!("tar entry is a link, extension or special file"),
        };
        let name = field(&header[..100])?;
        let prefix = if &header[257..263] == b"ustar\0" {
            field(&header[345..500])?
        } else {
            ""
        };
        let name = if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}/{name}")
        };
        let size = octal(&header[124..136])?;
        budget.add(size)?;
        let name = if directory {
            name.strip_suffix('/').unwrap_or(&name)
        } else {
            &name
        };
        if name == "." && directory {
            ensure!(
                size == 0 && names.insert(".".into()),
                "invalid tar root entry"
            );
            continue;
        }
        let name = name.strip_prefix("./").unwrap_or(name);
        let path = package_path(name)?;
        ensure!(
            names.insert(name.to_lowercase()),
            "duplicate tar entry {name:?}"
        );
        let mut parents: Vec<_> = path
            .ancestors()
            .skip(1)
            .filter(|path| !path.as_os_str().is_empty())
            .collect();
        while let Some(parent) = parents.pop() {
            let parent = stage.join(parent);
            if !parent.exists() {
                budget.add(0)?;
                fs::create_dir(parent)?;
            }
        }
        let destination = stage.join(&path);
        if directory {
            ensure!(size == 0, "tar directory contains data");
            fs::create_dir_all(destination)?;
        } else {
            let mut file = create_file(&destination)?;
            ensure!(
                io::copy(&mut reader.by_ref().take(size), &mut file)? == size,
                "truncated tar file"
            );
            reader.read_exact(&mut header[..padding(size)])?;
        }
    }
}

struct ZeroPadding;
impl Write for ZeroPadding {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.iter().any(|&byte| byte != 0) {
            return Err(io::Error::other("unexpected data after the tar end marker"));
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn field(bytes: &[u8]) -> Result<&str> {
    let end = bytes
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(bytes.len());
    ensure!(
        bytes[end..].iter().all(|&byte| byte == 0),
        "invalid tar path field"
    );
    Ok(std::str::from_utf8(&bytes[..end])?)
}

fn octal(bytes: &[u8]) -> Result<u64> {
    let text = std::str::from_utf8(bytes)?.trim_matches(['\0', ' ']);
    u64::from_str_radix(text, 8).context("invalid tar number")
}

pub(crate) fn checksum(header: &[u8; BLOCK]) -> u64 {
    header[..148]
        .iter()
        .chain(&header[156..])
        .map(|&byte| u64::from(byte))
        .sum::<u64>()
        + 8 * u64::from(b' ')
}

pub(crate) fn padding(size: u64) -> usize {
    (size.next_multiple_of(BLOCK as u64) - size) as usize
}

pub(crate) fn tar_parts(name: &str) -> Option<(&str, &str)> {
    if name.len() <= 100 {
        return Some(("", name));
    }
    name.rmatch_indices('/').find_map(|(offset, _)| {
        let (prefix, name) = (&name[..offset], &name[offset + 1..]);
        (prefix.len() <= 155 && name.len() <= 100).then_some((prefix, name))
    })
}

pub(crate) fn package_path(name: &str) -> Result<PathBuf> {
    ensure!(
        tar_parts(name).is_some()
            && name.split('/').count() <= 16
            && name.split('/').all(|part| {
                let stem = part
                    .split('.')
                    .next()
                    .unwrap_or_default()
                    .to_ascii_uppercase();
                !part.is_empty()
                    && !part.ends_with([' ', '.'])
                    && !part.contains(['\\', ':', '<', '>', '"', '|', '?', '*'])
                    && !part.chars().any(char::is_control)
                    && !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
                    && !["COM", "LPT"].iter().any(|prefix| {
                        stem.strip_prefix(prefix).is_some_and(|number| {
                            matches!(
                                number,
                                "0" | "1"
                                    | "2"
                                    | "3"
                                    | "4"
                                    | "5"
                                    | "6"
                                    | "7"
                                    | "8"
                                    | "9"
                                    | "¹"
                                    | "²"
                                    | "³"
                            )
                        })
                    })
            }),
        "invalid plugin package path {name:?}"
    );
    Ok(PathBuf::from(name))
}

fn freeze_children(dir: &Path) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            freeze_children(&entry.path())?;
        }
        set_readonly(&entry.path(), true)?;
    }
    Ok(())
}

fn make_removable(dir: &Path) -> Result<()> {
    set_readonly(dir, false)?;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            make_removable(&entry.path())?;
        } else if cfg!(windows) && entry.file_type()?.is_file() {
            set_readonly(&entry.path(), false)?;
        }
    }
    Ok(())
}

pub fn set_readonly(path: &Path, readonly: bool) -> io::Result<()> {
    let mut permissions = fs::symlink_metadata(path)?.permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = permissions.mode() & 0o777;
        permissions.set_mode(if readonly {
            mode & !0o222
        } else {
            mode | 0o200
        });
    }
    #[cfg(not(unix))]
    permissions.set_readonly(readonly);
    fs::set_permissions(path, permissions)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{export, grants::tests::MANIFEST};
    use roomia_plugin_log::sha256_hex;

    const MODULE: &[u8] = b"test component bytes";
    pub(crate) const COMMIT: &str = "1234567890123456789012345678901234567890";

    pub(crate) fn folder() -> Result<TempDir> {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join("plugin.wasm"), MODULE)?;
        fs::write(
            dir.path().join(manifest::FILE_NAME),
            format!(
                "{}\n[build]\nrev = \"{COMMIT}\"\ntoolchain = '1.93.0'\ntarget = 'wasm32-wasip2'\ncommand = 'cargo build'\noutput = 'plugin.wasm'\n[data]\nfiles = ['assets/greeting.txt']\n",
                MANIFEST.replace(&"a".repeat(64), &sha256_hex(MODULE)),
            ),
        )?;
        fs::create_dir(dir.path().join("assets"))?;
        fs::write(dir.path().join("assets/greeting.txt"), "hello")?;
        fs::write(dir.path().join("developer-notes.txt"), "not packaged")?;
        Ok(dir)
    }

    pub(crate) fn archive(source: &Path) -> Result<NamedTempFile> {
        let temp = tempfile::tempdir()?;
        let paths = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));
        Package::open(source.as_os_str())?
            .install(&paths, By::Terminal, &[])?
            .installed_path()
            .unwrap();
        let path = temp.path().join("hello.tar.gz");
        export::export(&paths, "hello", &path)?;
        let mut copy = NamedTempFile::new()?;
        io::copy(&mut File::open(path)?, &mut copy)?;
        remove(&paths, "hello")?;
        Ok(copy)
    }

    #[test]
    fn folder_install_pins_grants_and_removal_deletes_the_plugins_data() -> Result<()> {
        let source = folder()?;
        // Only Roomia's installed record can confer verification.
        fs::write(
            source.path().join(PIN),
            format!(
                "commit = \"{COMMIT}\"\nmodule_sha256 = \"{}\"\nverified = true\n",
                sha256_hex(MODULE)
            ),
        )?;
        let temp = tempfile::tempdir()?;
        let paths = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));
        let package = Package::open(source.path().as_os_str())?;
        assert_eq!(package.commit(), COMMIT);
        let destination = package
            .install(&paths, By::Terminal, &[])?
            .installed_path()
            .unwrap();
        assert_eq!(destination, paths.plugins.join("hello/0.1.0"));
        assert!(
            fs::metadata(destination.join("plugin.wasm"))?
                .permissions()
                .readonly()
        );
        assert!(!destination.join("developer-notes.txt").exists());
        let (_, manifest) = broker::installed(&paths.plugins, "hello")?;
        let pin = read_pin(&destination, &manifest)?.unwrap();
        assert_eq!(pin.commit, COMMIT);
        assert!(!pin.verified);
        let grants = Grants::read(&paths.grants())?;
        assert!(grants.is_granted(&manifest, "settings", Utc::now()));
        assert!(!grants.is_granted(&manifest, "net", Utc::now()));
        let settings = crate::settings::prepare(&paths.config, &manifest)?;
        assert_eq!(list(&paths)?.plugins.len(), 1);
        remove(&paths, "hello")?;
        assert!(list(&paths)?.plugins.is_empty());
        assert!(!settings.exists());
        assert!(!Grants::read(&paths.grants())?.is_granted(&manifest, "settings", Utc::now()));
        Ok(())
    }

    #[test]
    fn a_broken_plugin_is_listed_with_its_reason_beside_the_readable_ones() -> Result<()> {
        let source = folder()?;
        let temp = tempfile::tempdir()?;
        let paths = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));
        Package::open(source.path().as_os_str())?
            .install(&paths, By::Terminal, &[])?
            .installed_path()
            .unwrap();
        // One manifest that does not parse, one that is missing, and a folder with no version.
        let invalid = paths.plugins.join("invalid/1.0.0");
        fs::create_dir_all(&invalid)?;
        fs::write(invalid.join(manifest::FILE_NAME), "schema = 1\n")?;
        fs::create_dir_all(paths.plugins.join("gone/1.0.0"))?;
        fs::create_dir_all(paths.plugins.join("empty"))?;

        let listing = list(&paths)?;
        assert_eq!(listing.plugins.len(), 1);
        assert_eq!(listing.plugins[0].id, "hello");
        let [gone, invalid] = listing.broken.as_slice() else {
            bail!("expected two broken plugins, got {:?}", listing.broken);
        };
        assert_eq!(gone.id, "gone");
        assert!(
            gone.reason.contains("could not read the manifest"),
            "{}",
            gone.reason
        );
        assert_eq!(invalid.id, "invalid");
        assert!(
            invalid.reason.contains("id is required"),
            "{}",
            invalid.reason
        );
        Ok(())
    }

    #[test]
    fn only_an_explicit_verified_pin_is_trusted() -> Result<()> {
        let dir = folder()?;
        let manifest = read_manifest(dir.path())?;
        assert!(read_pin(dir.path(), &manifest)?.is_none());
        let pin = format!(
            "commit = \"{COMMIT}\"\nmodule_sha256 = \"{}\"\n",
            sha256_hex(MODULE)
        );
        for (status, verified) in [
            ("", false),
            ("verified = 'true'\n", false),
            ("verified = true\n", true),
        ] {
            fs::write(dir.path().join(PIN), format!("{pin}{status}"))?;
            assert_eq!(read_pin(dir.path(), &manifest)?.unwrap().verified, verified);
        }
        Ok(())
    }

    #[test]
    fn upgrades_keep_the_origin_and_other_sources_request_adoption() -> Result<()> {
        let original = folder()?;
        let other = folder()?;
        let temp = tempfile::tempdir()?;
        let paths = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));
        let first = Package::open(original.path().as_os_str())?;
        let first_origin = first.manifest().origin.clone();
        first
            .install(&paths, By::Terminal, &[])?
            .installed_path()
            .unwrap();
        let (_, installed) = broker::installed(&paths.plugins, "hello")?;
        assert_eq!(installed.origin(), first_origin);
        let newer = fs::read_to_string(original.path().join(manifest::FILE_NAME))?
            .replace("version = \"0.1.0\"", "version = \"0.2.0\"");
        fs::write(other.path().join(manifest::FILE_NAME), &newer)?;
        fs::write(
            other.path().join(PIN),
            format!(
                "commit = \"{COMMIT}\"\nmodule_sha256 = \"{}\"\norigin = \"{first_origin}\"\n",
                sha256_hex(MODULE)
            ),
        )?;
        let package = Package::open(other.path().as_os_str())?;
        let second_origin = package.manifest().origin.clone();
        assert_ne!(second_origin, first_origin);
        let outcome = package.install_with_permissions(&paths, By::App, &[])?;
        let InstallOutcome::NeedsAdoption(adoption) = outcome else {
            bail!("expected adoption request for another origin");
        };
        assert_eq!(adoption.info().old_origin.raw, first_origin);
        assert_eq!(adoption.info().new_origin.raw, second_origin);
        drop(adoption);
        assert!(!paths.plugins.join("hello/0.2.0").exists());
        assert!(Grants::read(&paths.grants())?.is_granted(&installed, "settings", Utc::now()));

        fs::write(original.path().join(manifest::FILE_NAME), newer)?;
        Package::open(original.path().as_os_str())?
            .install(&paths, By::Terminal, &[])?
            .installed_path()
            .unwrap();
        let (_, updated) = broker::installed(&paths.plugins, "hello")?;
        assert_eq!(updated.version, "0.2.0");
        assert_eq!(updated.origin(), first_origin);
        remove(&paths, "hello")?;
        Ok(())
    }

    #[test]
    fn url_install_refuses_non_https_ip_literals_and_local_hosts() {
        let error = validate_url(&Url::parse("http://example.com/p.tar.gz").unwrap()).unwrap_err();
        assert!(error.to_string().contains("HTTPS"), "{error}");
        for url in [
            "https://192.0.2.1/p.tar.gz",
            "https://[::1]/p.tar.gz",
            "https://localhost/p",
            "https://a.internal/p",
        ] {
            let error = validate_url(&Url::parse(url).unwrap()).unwrap_err();
            assert!(
                error.to_string().contains("public domain"),
                "{url}: {error}"
            );
        }
    }

    #[test]
    fn url_install_accepts_a_public_domain() {
        validate_url(&Url::parse("https://example.com/p.tar.gz").unwrap()).unwrap();
    }

    #[test]
    fn url_origins_use_the_requested_address_without_its_fragment() -> Result<()> {
        let source = folder()?;
        let archive = archive(source.path())?;
        let origin = |url: &str| -> Result<String> {
            let package = Package::open_with(OsStr::new(url), |_| {
                let mut copy = NamedTempFile::new()?;
                io::copy(&mut File::open(archive.path())?, &mut copy)?;
                Ok(copy)
            })?;
            Ok(package.manifest().origin.clone())
        };
        let first = origin("https://example.test/plugin.tar.gz")?;
        assert_eq!(
            first,
            origin("https://EXAMPLE.test:443/plugin.tar.gz#download")?
        );
        assert_ne!(first, origin("https://example.test/other.tar.gz")?);
        assert_ne!(first, origin("https://other.test/plugin.tar.gz")?);
        Ok(())
    }

    #[test]
    fn install_without_recorded_origin_keeps_legacy_grants_and_paths() -> Result<()> {
        let source = folder()?;
        let temp = tempfile::tempdir()?;
        let paths = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));
        let dir = paths.plugins.join("hello/0.1.0");
        fs::create_dir_all(&dir)?;
        let manifest = read_manifest(source.path())?;
        fs::copy(
            source.path().join(manifest::FILE_NAME),
            dir.join(manifest::FILE_NAME),
        )?;
        fs::write(
            dir.join(PIN),
            format!(
                "commit = \"{COMMIT}\"\nmodule_sha256 = \"{}\"\n",
                sha256_hex(MODULE)
            ),
        )?;
        let now = Utc::now();
        fs::create_dir_all(&paths.config)?;
        fs::write(
            paths.grants(),
            format!(
                "[hello.settings]\nmodule_sha256 = \"{}\"\nat = \"{}\"\nby = \"terminal\"\n",
                manifest.module_sha256.as_deref().unwrap(),
                (now - chrono::TimeDelta::seconds(1)).to_rfc3339()
            ),
        )?;
        let (_, installed) = broker::installed(&paths.plugins, "hello")?;
        assert_eq!(installed.origin(), manifest::LEGACY_ORIGIN);
        assert!(Grants::read(&paths.grants())?.is_granted(&installed, "settings", now));
        assert_eq!(
            crate::settings::prepare(&paths.config, &installed)?,
            paths.config.join("hello.toml")
        );
        let outcome =
            Package::open(source.path().as_os_str())?.install(&paths, By::Terminal, &[])?;
        let InstallOutcome::NeedsAdoption(adoption) = outcome else {
            bail!("expected legacy adoption request");
        };
        assert!(adoption.info().is_legacy);
        assert_eq!(adoption.info().old_origin.kind, manifest::LEGACY_ORIGIN);
        assert!(adoption.info().old_origin.digest.is_none());
        drop(adoption);
        remove(&paths, "hello")?;
        Ok(())
    }

    #[test]
    fn installer_rejects_a_component_over_eight_mib() -> Result<()> {
        let source = folder()?;
        fs::OpenOptions::new()
            .write(true)
            .open(source.path().join("plugin.wasm"))?
            .set_len(8 * 1024 * 1024 + 1)?;
        let error = Package::open(source.path().as_os_str()).err().unwrap();
        assert!(format!("{error:#}").contains("component exceeds 8 MiB"));
        Ok(())
    }

    #[test]
    fn exported_archive_reinstalls_and_tampered_module_is_refused() -> Result<()> {
        let source = folder()?;
        let original = archive(source.path())?;
        let compressed = fs::read(original.path())?;
        assert!(compressed.starts_with(&[0x1f, 0x8b]));
        let package = Package::open(original.path().as_os_str())?;
        assert_eq!(package.commit(), COMMIT);
        let temp = tempfile::tempdir()?;
        let paths = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));
        let package = package
            .install(&paths, By::Terminal, &[])?
            .installed_path()
            .unwrap();
        assert_eq!(fs::read(package.join("assets/greeting.txt"))?, b"hello");
        let mut bytes = Vec::new();
        MultiGzDecoder::new(compressed.as_slice()).read_to_end(&mut bytes)?;
        let offset = bytes
            .windows(MODULE.len())
            .position(|bytes| bytes == MODULE)
            .unwrap();
        bytes[offset] ^= 1;
        let mut tampered = NamedTempFile::new()?;
        tampered.write_all(&bytes)?;
        let error = Package::open(tampered.path().as_os_str()).err().unwrap();
        assert!(error.to_string().contains("SHA-256 mismatch"));
        remove(&paths, "hello")?;
        Ok(())
    }

    #[test]
    fn archive_refuses_traversal_symlinks_and_limits() -> Result<()> {
        for (name, kind, size, message) in [
            ("../outside", b'0', 0, "invalid plugin package path"),
            ("file", b'2', 0, "link, extension or special file"),
            ("file", b'1', 0, "link, extension or special file"),
            ("file", b'0', MAX_BYTES + 1, "exceeds 64 MiB"),
        ] {
            let mut file = NamedTempFile::new()?;
            file.write_all(&export::header(name, kind, size)?)?;
            let error = Package::open(file.path().as_os_str()).err().unwrap();
            assert!(error.to_string().contains(message), "{error}");
        }
        let mut file = NamedTempFile::new()?;
        for number in 0..=MAX_FILES {
            file.write_all(&export::header(&number.to_string(), b'0', 0)?)?;
        }
        let error = Package::open(file.path().as_os_str()).err().unwrap();
        assert!(
            error.to_string().contains("exceeds 1024 entries"),
            "{error}"
        );
        Ok(())
    }

    #[test]
    fn plain_tar_archives_are_installable() -> Result<()> {
        let source = folder()?;
        let archive = archive(source.path())?;
        let mut decoder = MultiGzDecoder::new(BufReader::new(File::open(archive.path())?));
        let mut tar = NamedTempFile::new()?;
        io::copy(&mut decoder, &mut tar)?;
        assert_eq!(Package::open(tar.path().as_os_str())?.commit(), COMMIT);
        Ok(())
    }

    pub(crate) fn folder_with(
        version: &str,
        module: &[u8],
        commit: &str,
        authors: Option<&[&str]>,
    ) -> Result<TempDir> {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join("plugin.wasm"), module)?;
        let mut text = MANIFEST
            .replace("version = \"0.1.0\"", &format!("version = \"{version}\""))
            .replace(
                "common = [\"settings\", \"timer\"]",
                "common = [\"settings\", \"storage\", \"timer\"]",
            )
            .replace(&"a".repeat(64), &sha256_hex(module));
        if let Some(authors) = authors {
            let list = authors
                .iter()
                .map(|author| format!("{author:?}"))
                .collect::<Vec<_>>()
                .join(", ");
            text = text.replace("schema = 1", &format!("schema = 1\nauthors = [{list}]"));
        }
        fs::write(
            dir.path().join(manifest::FILE_NAME),
            format!(
                "{text}\n[settings]\ninterval = 60\n[build]\nrev = \"{commit}\"\ntoolchain = '1.93.0'\ntarget = 'wasm32-wasip2'\ncommand = 'cargo build'\noutput = 'plugin.wasm'\n[data]\nfiles = ['assets/greeting.txt']\n"
            ),
        )?;
        fs::create_dir(dir.path().join("assets"))?;
        fs::write(dir.path().join("assets/greeting.txt"), "hello")?;
        Ok(dir)
    }

    fn snapshot_tree(root: &Path) -> Result<std::collections::BTreeMap<PathBuf, Option<Vec<u8>>>> {
        fn walk(
            base: &Path,
            dir: &Path,
            out: &mut std::collections::BTreeMap<PathBuf, Option<Vec<u8>>>,
        ) -> Result<()> {
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                let path = entry.path();
                let rel = path.strip_prefix(base)?.to_path_buf();
                if entry.file_type()?.is_dir() {
                    out.insert(rel, None);
                    walk(base, &path, out)?;
                } else {
                    out.insert(rel, Some(fs::read(&path)?));
                }
            }
            Ok(())
        }
        let mut out = std::collections::BTreeMap::new();
        walk(root, root, &mut out)?;
        Ok(out)
    }

    #[test]
    fn adopt_moves_storage_settings_and_grants_and_plugin_sees_old_data() -> Result<()> {
        let first_dir = folder_with("0.1.0", MODULE, COMMIT, Some(&["Alice"]))?;
        let second_dir = folder_with("0.2.0", MODULE, COMMIT, Some(&["Alice"]))?;
        let temp = tempfile::tempdir()?;
        let paths = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));

        Package::open(first_dir.path().as_os_str())?
            .install(&paths, By::Terminal, &["net".into()])?
            .installed_path()
            .unwrap();
        let (_, old_manifest) = broker::installed(&paths.plugins, "hello")?;
        let old_key = old_manifest.state_key().into_owned();

        let old_storage = crate::storage::Storage::new(&paths.storage, &old_manifest).unwrap();
        old_storage.set("greeting", b"saved-before-adopt").unwrap();
        let old_settings = crate::settings::prepare(&paths.config, &old_manifest)?;
        fs::write(&old_settings, "interval = 25\n")?;

        let outcome = Package::open(second_dir.path().as_os_str())?.install(
            &paths,
            By::Terminal,
            &["net".into()],
        )?;
        let InstallOutcome::NeedsAdoption(adoption) = outcome else {
            bail!("expected adoption request");
        };
        let info = adoption.info().clone();
        assert_eq!(info.old_key, old_key);
        assert_ne!(info.new_key, old_key);
        assert!(info.moves.has_storage);
        assert_eq!(info.moves.storage_records, 1);
        assert!(info.moves.has_settings);
        assert!(info.moves.has_grants);
        assert_eq!(info.moves.secrets_count, 0);

        // Adopt WITHOUT re-confirming `net`, even though module_sha256 is unchanged.
        let destination = adoption.adopt(&paths, By::Terminal, &[])?;
        assert_eq!(destination, paths.plugins.join("hello/0.2.0"));
        assert!(!paths.plugins.join("hello/0.1.0").exists());
        assert!(!paths.storage.join(&old_key).exists());
        assert!(!paths.config.join(format!("{old_key}.toml")).exists());
        assert!(!paths.plugins.join(ADOPT_MARKER).exists());

        let (_, new_manifest) = broker::installed(&paths.plugins, "hello")?;
        assert_eq!(new_manifest.state_key().as_ref(), info.new_key.as_str());
        let pin = read_pin(&destination, &new_manifest)?.unwrap();
        assert_eq!(pin.adopted_from.as_deref(), Some(old_manifest.origin()));

        let new_storage = crate::storage::Storage::new(&paths.storage, &new_manifest).unwrap();
        assert_eq!(
            new_storage.get("greeting").unwrap().as_deref(),
            Some(&b"saved-before-adopt"[..])
        );
        let settings_path = crate::settings::prepare(&paths.config, &new_manifest)?;
        let mut settings = crate::settings::Settings::new(
            settings_path,
            crate::settings::defaults(&new_manifest)?,
        );
        assert!(settings.refresh()?);
        assert_eq!(
            settings.values["interval"],
            crate::broker::frames::Value::Int(25)
        );

        let grants = Grants::read(&paths.grants())?;
        assert!(!grants.has_entry(&old_key));
        assert!(grants.has_entry(&info.new_key));
        let now = Utc::now();
        assert!(grants.is_granted(&new_manifest, "settings", now));
        assert!(grants.is_granted(&new_manifest, "storage", now));
        // Dangerous permission was not re-confirmed during adoption, even with unchanged hash.
        assert!(!grants.is_granted(&new_manifest, "net", now));
        Ok(())
    }

    #[test]
    fn cancel_adoption_leaves_everything_byte_identical() -> Result<()> {
        let first_dir = folder_with("0.1.0", MODULE, COMMIT, Some(&["Alice"]))?;
        let second_dir = folder_with("0.2.0", MODULE, COMMIT, Some(&["Alice"]))?;
        let temp = tempfile::tempdir()?;
        let paths = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));

        Package::open(first_dir.path().as_os_str())?
            .install(&paths, By::Terminal, &["net".into()])?
            .installed_path()
            .unwrap();
        let (_, old_manifest) = broker::installed(&paths.plugins, "hello")?;
        crate::storage::Storage::new(&paths.storage, &old_manifest)
            .unwrap()
            .set("k", b"v")
            .unwrap();
        let old_settings = crate::settings::prepare(&paths.config, &old_manifest)?;
        fs::write(&old_settings, "interval = 12\n")?;

        let before = snapshot_tree(temp.path())?;
        let outcome = Package::open(second_dir.path().as_os_str())?.install(
            &paths,
            By::Terminal,
            &["net".into()],
        )?;
        let InstallOutcome::NeedsAdoption(adoption) = outcome else {
            bail!("expected adoption request");
        };
        drop(adoption);
        let after = snapshot_tree(temp.path())?;
        assert_eq!(before, after);
        Ok(())
    }

    #[test]
    fn legacy_install_adopts_records_old_origin_and_is_one_way() -> Result<()> {
        let source = folder_with("0.1.0", MODULE, COMMIT, None)?;
        let temp = tempfile::tempdir()?;
        let paths = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));

        // Seed a legacy install (no `origin` field in .roomia-pin.toml).
        let legacy_dir = paths.plugins.join("hello/0.1.0");
        fs::create_dir_all(&legacy_dir)?;
        fs::copy(
            source.path().join(manifest::FILE_NAME),
            legacy_dir.join(manifest::FILE_NAME),
        )?;
        fs::copy(
            source.path().join("plugin.wasm"),
            legacy_dir.join("plugin.wasm"),
        )?;
        fs::write(
            legacy_dir.join(PIN),
            format!(
                "commit = \"{COMMIT}\"\nmodule_sha256 = \"{}\"\n",
                sha256_hex(MODULE)
            ),
        )?;
        freeze_children(&legacy_dir)?;
        set_readonly(&legacy_dir, true)?;
        let (_, legacy_manifest) = broker::installed(&paths.plugins, "hello")?;
        assert_eq!(legacy_manifest.origin(), manifest::LEGACY_ORIGIN);
        assert_eq!(legacy_manifest.state_key().as_ref(), "hello");

        crate::storage::Storage::new(&paths.storage, &legacy_manifest)
            .unwrap()
            .set("legacy-key", b"legacy-value")
            .unwrap();
        let legacy_settings = crate::settings::prepare(&paths.config, &legacy_manifest)?;
        assert_eq!(legacy_settings, paths.config.join("hello.toml"));
        fs::write(&legacy_settings, "interval = 42\n")?;
        Grants::update(&paths.grants(), |grants| {
            let now = Utc::now();
            grants.grant(&legacy_manifest, "settings", By::Terminal, now)?;
            grants.grant(&legacy_manifest, "storage", By::Terminal, now)?;
            grants.grant(&legacy_manifest, "net", By::Terminal, now)?;
            Ok(())
        })?;

        let outcome =
            Package::open(source.path().as_os_str())?.install(&paths, By::Terminal, &[])?;
        let InstallOutcome::NeedsAdoption(adoption) = outcome else {
            bail!("expected legacy adoption request");
        };
        assert!(adoption.info().is_legacy);
        assert_eq!(adoption.info().old_key, "hello");
        assert_eq!(adoption.info().old_origin.raw, manifest::LEGACY_ORIGIN);
        let destination = adoption.adopt(&paths, By::Terminal, &["net".into()])?;

        let (_, adopted) = broker::installed(&paths.plugins, "hello")?;
        assert_ne!(adopted.origin(), manifest::LEGACY_ORIGIN);
        let pin = read_pin(&destination, &adopted)?.unwrap();
        assert_eq!(pin.adopted_from.as_deref(), Some(manifest::LEGACY_ORIGIN));
        assert!(!paths.storage.join("hello").exists());
        assert!(!paths.config.join("hello.toml").exists());
        assert_eq!(
            crate::storage::Storage::new(&paths.storage, &adopted)
                .unwrap()
                .get("legacy-key")
                .unwrap()
                .as_deref(),
            Some(&b"legacy-value"[..])
        );
        assert_eq!(
            fs::read_to_string(crate::settings::file_path(&paths.config, &adopted))?,
            "interval = 42\n"
        );
        let mut grants = Grants::read(&paths.grants())?;
        assert!(!grants.has_entry("hello"));
        assert!(grants.is_granted(&adopted, "net", Utc::now()));
        // One-way: cannot re-key back to legacy.
        assert!(grants.rekey(adopted.state_key().as_ref(), "hello").is_err());
        Ok(())
    }

    #[test]
    fn two_different_local_packages_under_same_path_prompt_and_keep_path_origin() -> Result<()> {
        let local_dir = folder_with("0.1.0", MODULE, COMMIT, Some(&["Alice"]))?;
        let temp = tempfile::tempdir()?;
        let paths = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));

        let first = Package::open(local_dir.path().as_os_str())?;
        let path_origin = first.manifest().origin().to_owned();
        first
            .install(&paths, By::Terminal, &[])?
            .installed_path()
            .unwrap();
        let (_, installed) = broker::installed(&paths.plugins, "hello")?;
        crate::storage::Storage::new(&paths.storage, &installed)
            .unwrap()
            .set("local", b"from-first-package")
            .unwrap();
        let settings = crate::settings::prepare(&paths.config, &installed)?;
        fs::write(&settings, "interval = 15\n")?;
        // `remove` deletes the plugin's data, so leave state behind the way a crash or a
        // hand-deleted plugin folder would.
        let gone = paths.plugins.join("hello");
        make_removable(&gone)?;
        fs::remove_dir_all(&gone)?;

        // Replace the same folder with a different local package (different module & commit).
        let other_module = b"different local plugin bytes";
        let other_commit = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let replacement = folder_with("0.2.0", other_module, other_commit, Some(&["Bob"]))?;
        fs::copy(
            replacement.path().join("plugin.wasm"),
            local_dir.path().join("plugin.wasm"),
        )?;
        fs::copy(
            replacement.path().join(manifest::FILE_NAME),
            local_dir.path().join(manifest::FILE_NAME),
        )?;

        let second = Package::open(local_dir.path().as_os_str())?;
        // Same path keeps the same path-based origin (does not switch to content hash).
        assert_eq!(second.manifest().origin(), path_origin);

        let before = snapshot_tree(temp.path())?;
        let outcome = second.install(&paths, By::Terminal, &[])?;
        let InstallOutcome::NeedsAdoption(adoption) = outcome else {
            bail!("expected adoption prompt for same-path local reinstall with existing state");
        };
        assert!(adoption.info().same_path_local);
        assert!(adoption.info().moves.in_place);
        assert_eq!(adoption.info().old_key, adoption.info().new_key);
        assert_eq!(adoption.info().moves.storage_records, 1);
        assert!(adoption.info().moves.has_settings);
        // Cancel leaves disk byte-identical (no empty plugins/hello created).
        drop(adoption);
        assert_eq!(before, snapshot_tree(temp.path())?);

        // Confirming adopts the existing state in place.
        let outcome =
            Package::open(local_dir.path().as_os_str())?.install(&paths, By::Terminal, &[])?;
        let InstallOutcome::NeedsAdoption(adoption) = outcome else {
            bail!("expected adoption prompt");
        };
        adoption.adopt(&paths, By::Terminal, &[])?;
        let (_, adopted) = broker::installed(&paths.plugins, "hello")?;
        assert_eq!(adopted.origin(), path_origin);
        assert_eq!(
            crate::storage::Storage::new(&paths.storage, &adopted)
                .unwrap()
                .get("local")
                .unwrap()
                .as_deref(),
            Some(&b"from-first-package"[..])
        );
        Ok(())
    }

    #[test]
    fn crash_after_first_rename_replays_and_finishes_at_next_list() -> Result<()> {
        let first_dir = folder_with("0.1.0", MODULE, COMMIT, Some(&["Alice"]))?;
        let second_dir = folder_with("0.2.0", MODULE, COMMIT, Some(&["Alice"]))?;
        let temp = tempfile::tempdir()?;
        let paths = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));

        Package::open(first_dir.path().as_os_str())?
            .install(&paths, By::Terminal, &["net".into()])?
            .installed_path()
            .unwrap();
        let (_, old_manifest) = broker::installed(&paths.plugins, "hello")?;
        let old_key = old_manifest.state_key().into_owned();
        crate::storage::Storage::new(&paths.storage, &old_manifest)
            .unwrap()
            .set("crash-key", b"survived")
            .unwrap();
        let old_settings = crate::settings::prepare(&paths.config, &old_manifest)?;
        fs::write(&old_settings, "interval = 33\n")?;

        let outcome =
            Package::open(second_dir.path().as_os_str())?.install(&paths, By::Terminal, &[])?;
        let InstallOutcome::NeedsAdoption(adoption) = outcome else {
            bail!("expected adoption request");
        };
        let new_key = adoption.info().new_key.clone();
        let new_origin = adoption.info().new_origin.raw.clone();

        // Simulate a crash right after the first rename (plugin-data/<old_key> -> <new_key>).
        let perms = vec!["settings".into(), "storage".into()];
        let _ = adoption.adopt_with_permissions_inner(
            &paths,
            By::Terminal,
            &perms,
            Some(StopAfter::StorageRename),
        )?;

        assert!(paths.plugins.join(ADOPT_MARKER).is_file());
        assert!(!paths.storage.join(&old_key).exists());
        assert!(paths.storage.join(&new_key).is_dir());
        assert!(paths.config.join(format!("{old_key}.toml")).is_file());
        assert!(!paths.config.join(format!("{new_key}.toml")).exists());
        assert!(Grants::read(&paths.grants())?.has_entry(&old_key));
        assert!(!Grants::read(&paths.grants())?.has_entry(&new_key));

        // Next install::list finishes all remaining steps idempotently and removes the marker.
        let listed = list(&paths)?.plugins;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].version, "0.2.0");
        assert_eq!(listed[0].origin(), new_origin);
        assert!(!paths.plugins.join(ADOPT_MARKER).exists());
        assert!(!paths.config.join(format!("{old_key}.toml")).exists());
        assert_eq!(
            fs::read_to_string(paths.config.join(format!("{new_key}.toml")))?,
            "interval = 33\n"
        );
        assert_eq!(
            crate::storage::Storage::new(&paths.storage, &listed[0])
                .unwrap()
                .get("crash-key")
                .unwrap()
                .as_deref(),
            Some(&b"survived"[..])
        );
        let grants = Grants::read(&paths.grants())?;
        assert!(!grants.has_entry(&old_key));
        assert!(grants.is_granted(&listed[0], "settings", Utc::now()));
        assert!(grants.is_granted(&listed[0], "storage", Utc::now()));
        assert!(!grants.is_granted(&listed[0], "net", Utc::now()));
        Ok(())
    }

    #[test]
    fn a_permission_left_off_in_the_adoption_is_not_granted_afterwards() -> Result<()> {
        // The module is the same everywhere, so an old grant that survived would be valid.
        let first_dir = folder_with("0.1.0", MODULE, COMMIT, Some(&["Alice"]))?;
        let second_dir = folder_with("0.2.0", MODULE, COMMIT, Some(&["Alice"]))?;
        for other_origin in [true, false] {
            let temp = tempfile::tempdir()?;
            let paths = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));
            Package::open(first_dir.path().as_os_str())?
                .install(&paths, By::App, &["net".into()])?
                .installed_path()
                .unwrap();
            let (_, old) = broker::installed(&paths.plugins, "hello")?;
            let all = ["settings", "storage", "timer", "net"];
            let grants = Grants::read(&paths.grants())?;
            for permission in all {
                assert!(grants.is_granted(&old, permission, Utc::now()));
            }
            let source = if other_origin {
                second_dir.path()
            } else {
                // Same path, with the installed folder gone: adopted in place.
                let gone = paths.plugins.join("hello");
                make_removable(&gone)?;
                fs::remove_dir_all(&gone)?;
                first_dir.path()
            };
            let outcome = Package::open(source.as_os_str())?.install(&paths, By::App, &[])?;
            let InstallOutcome::NeedsAdoption(adoption) = outcome else {
                bail!("expected adoption request");
            };
            assert_eq!(adoption.info().same_path_local, !other_origin);
            adoption.adopt_with_permissions(&paths, By::App, &["settings".into()])?;

            let (_, adopted) = broker::installed(&paths.plugins, "hello")?;
            let grants = Grants::read(&paths.grants())?;
            for permission in all {
                assert_eq!(
                    grants.is_granted(&adopted, permission, Utc::now()),
                    permission == "settings",
                    "{permission}, other origin: {other_origin}"
                );
            }
        }
        Ok(())
    }

    /// `hello` with an adoption that stopped after its storage was renamed: the marker is on
    /// disk and the old version is still the installed one.
    pub(crate) struct Interrupted {
        pub(crate) paths: Paths,
        pub(crate) old_key: String,
        pub(crate) new_key: String,
        _dirs: [TempDir; 3],
    }

    pub(crate) fn interrupted_adoption() -> Result<Interrupted> {
        let first = folder_with("0.1.0", MODULE, COMMIT, Some(&["Alice"]))?;
        let second = folder_with("0.2.0", MODULE, COMMIT, Some(&["Alice"]))?;
        let temp = tempfile::tempdir()?;
        let paths = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));
        Package::open(first.path().as_os_str())?
            .install(&paths, By::Terminal, &[])?
            .installed_path()
            .unwrap();
        let (_, old) = broker::installed(&paths.plugins, "hello")?;
        crate::storage::Storage::new(&paths.storage, &old)
            .unwrap()
            .set("k", b"v")
            .unwrap();
        let outcome =
            Package::open(second.path().as_os_str())?.install(&paths, By::Terminal, &[])?;
        let InstallOutcome::NeedsAdoption(adoption) = outcome else {
            bail!("expected adoption request");
        };
        let new_key = adoption.info().new_key.clone();
        adoption.adopt_with_permissions_inner(
            &paths,
            By::Terminal,
            &["settings".into()],
            Some(StopAfter::StorageRename),
        )?;
        ensure!(
            paths.plugins.join(ADOPT_MARKER).is_file(),
            "the adoption left no marker"
        );
        Ok(Interrupted {
            paths,
            old_key: old.state_key().into_owned(),
            new_key,
            _dirs: [first, second, temp],
        })
    }

    #[test]
    fn current_finishes_an_interrupted_adoption_before_returning_the_plugin() -> Result<()> {
        let fixture = interrupted_adoption()?;
        let (_, stale) = broker::installed(&fixture.paths.plugins, "hello")?;
        assert_eq!(stale.state_key().as_ref(), fixture.old_key.as_str());
        let (dir, manifest) = current(&fixture.paths, "hello")?;
        assert_eq!(dir, fixture.paths.plugins.join("hello/0.2.0"));
        assert_eq!(manifest.state_key().as_ref(), fixture.new_key.as_str());
        assert!(!fixture.paths.plugins.join(ADOPT_MARKER).exists());
        assert_eq!(list(&fixture.paths)?.plugins.len(), 1);
        Ok(())
    }

    #[test]
    fn incompatible_authors_are_refused_before_adoption_prompt() -> Result<()> {
        for (installed_authors, incoming_authors, expected_ok) in [
            (Some(&["Alice"][..]), Some(&["Bob"][..]), false),
            (None, Some(&["Alice"][..]), false),
            (Some(&["Alice"][..]), None, false),
            (None, None, true),
            (
                Some(&["Alice", "Bob"][..]),
                Some(&["Bob", "Carol"][..]),
                true,
            ),
        ] {
            let first_dir = folder_with("0.1.0", MODULE, COMMIT, installed_authors)?;
            let second_dir = folder_with("0.2.0", MODULE, COMMIT, incoming_authors)?;
            let temp = tempfile::tempdir()?;
            let paths = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));
            Package::open(first_dir.path().as_os_str())?
                .install(&paths, By::Terminal, &[])?
                .installed_path()
                .unwrap();

            let package = Package::open(second_dir.path().as_os_str())?;
            if expected_ok {
                assert!(package.check_adoption(&paths)?.is_some());
                assert!(matches!(
                    package.install(&paths, By::Terminal, &[])?,
                    InstallOutcome::NeedsAdoption(_)
                ));
            } else {
                let err = package.check_adoption(&paths).unwrap_err();
                assert!(err.to_string().contains("authors"), "{err}");
                let err = package
                    .install(&paths, By::Terminal, &[])
                    .err()
                    .expect("expected refusal");
                assert!(err.to_string().contains("authors"), "{err}");
            }
        }
        Ok(())
    }

    #[test]
    fn adopting_nothing_leaves_no_grants_and_target_state_conflict_refuses() -> Result<()> {
        let first_dir = folder_with("0.1.0", MODULE, COMMIT, Some(&["Alice"]))?;
        let new_module = b"updated component bytes for hash check";
        let new_commit = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let second_dir = folder_with("0.2.0", new_module, new_commit, Some(&["Alice"]))?;
        let temp = tempfile::tempdir()?;
        let paths = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));

        Package::open(first_dir.path().as_os_str())?
            .install(&paths, By::Terminal, &["net".into()])?
            .installed_path()
            .unwrap();
        let (_, old_manifest) = broker::installed(&paths.plugins, "hello")?;
        let old_key = old_manifest.state_key().into_owned();

        // Pre-populate state at target key: adoption must refuse.
        let target_key = Package::open(second_dir.path().as_os_str())?
            .manifest()
            .state_key()
            .into_owned();
        fs::create_dir_all(paths.storage.join(&target_key))?;
        let err = Package::open(second_dir.path().as_os_str())?
            .install(&paths, By::Terminal, &[])
            .err()
            .expect("expected target state refusal");
        assert!(err.to_string().contains("already exists"), "{err}");
        fs::remove_dir_all(paths.storage.join(&target_key))?;

        // Adopt with nothing confirmed: the lease moves to the new key and no grant is left.
        let outcome =
            Package::open(second_dir.path().as_os_str())?.install(&paths, By::Terminal, &[])?;
        let InstallOutcome::NeedsAdoption(adoption) = outcome else {
            bail!("expected adoption request");
        };
        adoption.adopt_with_permissions(&paths, By::Terminal, &[])?;

        let (_, adopted) = broker::installed(&paths.plugins, "hello")?;
        let grants = Grants::read(&paths.grants())?;
        assert!(!grants.has_entry(&old_key));
        assert!(grants.has_entry(&target_key));
        assert!(!grants.has_active_grants(&target_key));
        let now = Utc::now();
        assert!(!grants.is_granted(&adopted, "settings", now));
        assert!(!grants.is_granted(&adopted, "storage", now));
        assert!(!grants.is_granted(&adopted, "net", now));
        Ok(())
    }

    /// `folder_with` plus two declared secret names, `api_key` and `token`.
    pub(crate) fn folder_with_secrets(version: &str) -> Result<TempDir> {
        let dir = folder_with(version, MODULE, COMMIT, Some(&["Alice"]))?;
        let path = dir.path().join(manifest::FILE_NAME);
        let text = fs::read_to_string(&path)?;
        let with = text.replace(
            "common = [\"settings\", \"storage\", \"timer\"]",
            "common = [\"settings\", \"storage\", \"timer\", \"secrets\"]",
        );
        ensure!(with != text, "test manifest has no common permission list");
        fs::write(
            &path,
            format!("{with}\n[secrets.names]\napi_key = 'API key'\ntoken = 'Token'\n"),
        )?;
        Ok(dir)
    }

    /// Two origins of `hello` that both declare secrets, the first installed, with two secrets
    /// stored for it and storage and settings to move. Returns the paths, the second package
    /// directory and the old key.
    struct SecretsFixture {
        temp: TempDir,
        paths: Paths,
        second: TempDir,
        old_key: String,
        _first: TempDir,
    }

    fn secrets_fixture() -> Result<SecretsFixture> {
        secrets::fake::current(|keyring| keyring.reset());
        let first = folder_with_secrets("0.1.0")?;
        let second = folder_with_secrets("0.2.0")?;
        let temp = tempfile::tempdir()?;
        let paths = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));
        Package::open(first.path().as_os_str())?
            .install(&paths, By::Terminal, &[])?
            .installed_path()
            .unwrap();
        let (_, old) = broker::installed(&paths.plugins, "hello")?;
        let old_key = old.state_key().into_owned();
        crate::storage::Storage::new(&paths.storage, &old)
            .unwrap()
            .set("k", b"v")
            .unwrap();
        fs::write(
            crate::settings::prepare(&paths.config, &old)?,
            "interval = 21\n",
        )?;
        let service = secrets::service(&old_key);
        secrets::fake::current(|keyring| {
            keyring.put(&service, "api_key", "value-one");
            keyring.put(&service, "token", "value-two");
            // Other plugins and other origins of this id are none of its business.
            keyring.put(&secrets::service("hello-world"), "api_key", "kept");
            keyring.put(&secrets::service("hello.url-bb"), "api_key", "kept");
        });
        Ok(SecretsFixture {
            temp,
            paths,
            second,
            old_key,
            _first: first,
        })
    }

    fn adoption_of(fixture: &SecretsFixture) -> Result<Box<Adoption>> {
        match Package::open(fixture.second.path().as_os_str())?.install(
            &fixture.paths,
            By::Terminal,
            &[],
        )? {
            InstallOutcome::NeedsAdoption(adoption) => Ok(adoption),
            InstallOutcome::Installed(_) => bail!("expected an adoption request"),
        }
    }

    fn keyring_names(service: &str) -> Vec<String> {
        secrets::fake::current(|keyring| keyring.names(service))
    }

    fn others_untouched() {
        for service in [
            secrets::service("hello-world"),
            secrets::service("hello.url-bb"),
        ] {
            assert_eq!(keyring_names(&service), ["api_key"], "{service}");
        }
    }

    #[test]
    fn adoption_moves_the_keyring_secrets_and_only_those_of_this_plugin() -> Result<()> {
        let fixture = secrets_fixture()?;
        let adoption = adoption_of(&fixture)?;
        assert_eq!(adoption.info().moves.secrets_count, 2);
        let new_key = adoption.info().new_key.clone();
        adoption.adopt(&fixture.paths, By::Terminal, &[])?;

        let old_service = secrets::service(&fixture.old_key);
        let new_service = secrets::service(&new_key);
        assert!(keyring_names(&old_service).is_empty());
        assert_eq!(keyring_names(&new_service), ["api_key", "token"]);
        secrets::fake::current(|keyring| {
            assert_eq!(
                keyring.value(&new_service, "api_key").as_deref(),
                Some("value-one")
            );
            assert_eq!(
                keyring.value(&new_service, "token").as_deref(),
                Some("value-two")
            );
        });
        others_untouched();
        assert!(!fixture.paths.plugins.join(ADOPT_MARKER).exists());
        Ok(())
    }

    #[test]
    fn a_secret_that_cannot_be_stored_refuses_the_adoption_and_changes_nothing() -> Result<()> {
        let fixture = secrets_fixture()?;
        let adoption = adoption_of(&fixture)?;
        let new_service = secrets::service(&adoption.info().new_key);
        secrets::fake::current(|keyring| keyring.fail_store(&new_service, "token"));
        let before = snapshot_tree(fixture.temp.path())?;

        let error = format!(
            "{:#}",
            adoption
                .adopt(&fixture.paths, By::Terminal, &[])
                .unwrap_err()
        );
        assert!(error.contains("token"), "{error}");
        assert!(!error.contains("value-"), "{error}");
        assert_eq!(before, snapshot_tree(fixture.temp.path())?);
        assert!(!fixture.paths.plugins.join(ADOPT_MARKER).exists());
        let old_service = secrets::service(&fixture.old_key);
        assert_eq!(keyring_names(&old_service), ["api_key", "token"]);
        assert!(
            keyring_names(&new_service).is_empty(),
            "copies made before the failure are removed"
        );
        others_untouched();

        // Once the keyring works the same adoption goes through.
        secrets::fake::current(|keyring| keyring.heal());
        adoption_of(&fixture)?.adopt(&fixture.paths, By::Terminal, &[])?;
        assert!(keyring_names(&old_service).is_empty());
        assert_eq!(keyring_names(&new_service), ["api_key", "token"]);
        Ok(())
    }

    #[test]
    fn a_failed_copy_whose_undo_also_fails_keeps_the_marker_and_finishes_later() -> Result<()> {
        let fixture = secrets_fixture()?;
        let adoption = adoption_of(&fixture)?;
        let new_key = adoption.info().new_key.clone();
        let old_service = secrets::service(&fixture.old_key);
        let new_service = secrets::service(&new_key);
        secrets::fake::current(|keyring| {
            keyring.fail_store(&new_service, "token");
            keyring.fail_delete(&new_service, "api_key");
        });

        let error = format!(
            "{:#}",
            adoption
                .adopt(&fixture.paths, By::Terminal, &[])
                .unwrap_err()
        );
        assert!(error.contains("token"), "{error}");
        assert!(error.contains("api_key"), "{error}");
        assert!(!error.contains("value-"), "{error}");
        assert!(!error.contains("nothing was changed"), "{error}");
        assert!(error.contains("marker"), "{error}");
        assert!(fixture.paths.plugins.join(ADOPT_MARKER).is_file());
        assert!(
            leftovers(&fixture.paths)?
                .iter()
                .any(|name| name.starts_with(ADOPT_STAGE_PREFIX))
        );
        assert!(fixture.paths.storage.join(&fixture.old_key).is_dir());
        assert!(!fixture.paths.storage.join(&new_key).exists());
        assert_eq!(keyring_names(&old_service), ["api_key", "token"]);
        assert_eq!(keyring_names(&new_service), ["api_key"]);
        assert!(list(&fixture.paths).is_err());
        assert!(fixture.paths.plugins.join(ADOPT_MARKER).is_file());

        secrets::fake::current(|keyring| keyring.heal());
        let listed = list(&fixture.paths)?.plugins;
        assert_eq!(listed[0].version, "0.2.0");
        assert!(!fixture.paths.plugins.join(ADOPT_MARKER).exists());
        assert!(leftovers(&fixture.paths)?.is_empty());
        assert!(keyring_names(&old_service).is_empty());
        assert_eq!(keyring_names(&new_service), ["api_key", "token"]);
        assert!(fixture.paths.storage.join(&new_key).is_dir());
        assert!(!fixture.paths.storage.join(&fixture.old_key).exists());
        others_untouched();
        Ok(())
    }

    #[test]
    fn a_secret_that_cannot_be_read_refuses_the_adoption_and_changes_nothing() -> Result<()> {
        let fixture = secrets_fixture()?;
        let adoption = adoption_of(&fixture)?;
        let old_service = secrets::service(&fixture.old_key);
        secrets::fake::current(|keyring| keyring.fail_read(&old_service, "token"));
        let before = snapshot_tree(fixture.temp.path())?;
        let error = format!(
            "{:#}",
            adoption
                .adopt(&fixture.paths, By::Terminal, &[])
                .unwrap_err()
        );
        assert!(error.contains("token"), "{error}");
        assert_eq!(before, snapshot_tree(fixture.temp.path())?);
        assert_eq!(keyring_names(&old_service), ["api_key", "token"]);
        Ok(())
    }

    #[test]
    fn a_different_secret_already_under_the_new_key_refuses_the_adoption() -> Result<()> {
        let fixture = secrets_fixture()?;
        let adoption = adoption_of(&fixture)?;
        let new_service = secrets::service(&adoption.info().new_key);
        secrets::fake::current(|keyring| keyring.put(&new_service, "token", "someone else's"));
        let before = snapshot_tree(fixture.temp.path())?;
        let error = format!(
            "{:#}",
            adoption
                .adopt(&fixture.paths, By::Terminal, &[])
                .unwrap_err()
        );
        assert!(error.contains("different value"), "{error}");
        assert_eq!(before, snapshot_tree(fixture.temp.path())?);
        assert_eq!(
            keyring_names(&secrets::service(&fixture.old_key)),
            ["api_key", "token"]
        );
        assert_eq!(keyring_names(&new_service), ["token"]);
        Ok(())
    }

    #[test]
    fn a_keyring_that_cannot_list_refuses_declaring_plugins_before_the_prompt() -> Result<()> {
        let fixture = secrets_fixture()?;
        secrets::fake::current(|keyring| keyring.without_listing());
        let before = snapshot_tree(fixture.temp.path())?;
        let package = Package::open(fixture.second.path().as_os_str())?;
        let error = package.check_adoption(&fixture.paths).unwrap_err();
        assert!(secrets::is_unsupported(&error), "{error:#}");
        let error = package
            .install(&fixture.paths, By::Terminal, &[])
            .err()
            .expect("expected refusal");
        assert!(secrets::is_unsupported(&error), "{error:#}");
        assert_eq!(before, snapshot_tree(fixture.temp.path())?);

        // A plugin that declares no secrets is never searched, so it still adopts.
        let first = folder_with("0.1.0", MODULE, COMMIT, Some(&["Alice"]))?;
        let second = folder_with("0.2.0", MODULE, COMMIT, Some(&["Alice"]))?;
        let temp = tempfile::tempdir()?;
        let paths = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));
        Package::open(first.path().as_os_str())?
            .install(&paths, By::Terminal, &[])?
            .installed_path()
            .unwrap();
        let InstallOutcome::NeedsAdoption(adoption) =
            Package::open(second.path().as_os_str())?.install(&paths, By::Terminal, &[])?
        else {
            bail!("expected adoption request");
        };
        assert_eq!(adoption.info().moves.secrets_count, 0);
        adoption.adopt(&paths, By::Terminal, &[])?;
        Ok(())
    }

    #[test]
    fn a_same_path_reinstall_asks_before_reusing_secrets_left_in_the_keyring() -> Result<()> {
        secrets::fake::current(|keyring| keyring.reset());
        let source = folder_with_secrets("0.1.0")?;
        let temp = tempfile::tempdir()?;
        let paths = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));
        let open = || Package::open(source.path().as_os_str());
        let service = secrets::service(&open()?.manifest().state_key());

        // Nothing is left on disk, only a keyring entry. A keyring that cannot list by name
        // is asked for each declared name instead.
        secrets::fake::current(|keyring| keyring.put(&service, "api_key", "value-one"));
        for can_list in [true, false] {
            if !can_list {
                secrets::fake::current(|keyring| keyring.without_listing());
            }
            let info = open()?
                .check_adoption(&paths)?
                .context("expected an adoption request")?;
            assert!(info.same_path_local && info.moves.in_place);
            assert_eq!(info.moves.secrets_count, 1, "can list: {can_list}");
        }
        secrets::fake::current(|keyring| keyring.heal());

        let outcome = open()?.install(&paths, By::Terminal, &[])?;
        let InstallOutcome::NeedsAdoption(adoption) = outcome else {
            bail!("expected adoption request");
        };
        adoption.adopt(&paths, By::Terminal, &[])?;
        assert_eq!(keyring_names(&service), ["api_key"]);

        // With the entry gone too, the same path installs without the question, also where the
        // keyring cannot list.
        remove(&paths, "hello")?;
        assert!(keyring_names(&service).is_empty());
        assert!(open()?.check_adoption(&paths)?.is_none());
        secrets::fake::current(|keyring| keyring.without_listing());
        assert!(open()?.check_adoption(&paths)?.is_none());
        Ok(())
    }

    #[test]
    fn a_same_path_reinstall_refuses_when_a_non_listing_keyring_cannot_read_secrets() -> Result<()>
    {
        secrets::fake::current(|keyring| keyring.reset());
        let source = folder_with_secrets("0.1.0")?;
        let temp = tempfile::tempdir()?;
        let paths = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));
        let open = || Package::open(source.path().as_os_str());
        let service = secrets::service(&open()?.manifest().state_key());

        // With a stored secret that cannot be read on a non-listing keyring, reinstall must refuse
        // rather than treating the error as "no secret" and planning a Fresh install.
        secrets::fake::current(|keyring| {
            keyring.put(&service, "api_key", "value-one");
            keyring.without_listing();
            keyring.fail_read(&service, "api_key");
        });
        let error = format!("{:#}", open()?.check_adoption(&paths).unwrap_err());
        assert!(error.contains("api_key"), "{error}");
        assert!(!error.contains("value-"), "{error}");
        let error = format!(
            "{:#}",
            open()?
                .install(&paths, By::Terminal, &[])
                .err()
                .expect("expected refusal")
        );
        assert!(error.contains("api_key"), "{error}");
        assert!(!paths.plugins.join("hello").exists());

        // Even when no secret is stored, a read error must still refuse.
        secrets::fake::current(|keyring| {
            keyring.reset();
            keyring.without_listing();
            keyring.fail_read(&service, "token");
        });
        let error = format!("{:#}", open()?.check_adoption(&paths).unwrap_err());
        assert!(error.contains("token"), "{error}");
        assert!(open()?.install(&paths, By::Terminal, &[]).is_err());
        assert!(!paths.plugins.join("hello").exists());
        Ok(())
    }

    #[test]
    fn a_crash_after_the_secrets_moved_replays_and_finishes_idempotently() -> Result<()> {
        let fixture = secrets_fixture()?;
        let adoption = adoption_of(&fixture)?;
        let new_key = adoption.info().new_key.clone();
        let perms = vec!["settings".into(), "storage".into()];
        adoption.adopt_with_permissions_inner(
            &fixture.paths,
            By::Terminal,
            &perms,
            Some(StopAfter::SecretsMove),
        )?;

        let old_service = secrets::service(&fixture.old_key);
        let new_service = secrets::service(&new_key);
        assert!(fixture.paths.plugins.join(ADOPT_MARKER).is_file());
        assert!(keyring_names(&old_service).is_empty());
        assert_eq!(keyring_names(&new_service), ["api_key", "token"]);
        assert!(fixture.paths.storage.join(&fixture.old_key).is_dir());

        let listed = list(&fixture.paths)?.plugins;
        assert_eq!(listed[0].version, "0.2.0");
        assert!(!fixture.paths.plugins.join(ADOPT_MARKER).exists());
        assert!(fixture.paths.storage.join(&new_key).is_dir());
        assert!(!fixture.paths.storage.join(&fixture.old_key).exists());
        assert_eq!(keyring_names(&new_service), ["api_key", "token"]);
        others_untouched();
        // Replaying with nothing left to do changes nothing.
        assert!(!recover_adoption(&fixture.paths)?);
        Ok(())
    }

    /// Dot entries of the plugins folder other than the install lock.
    fn leftovers(paths: &Paths) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in fs::read_dir(&paths.plugins)? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') && name != ".install.lock" {
                names.push(name);
            }
        }
        Ok(names)
    }

    #[test]
    fn a_crash_right_after_the_secrets_were_copied_leaves_no_copy_or_stage_behind() -> Result<()> {
        let fixture = secrets_fixture()?;
        let adoption = adoption_of(&fixture)?;
        let old_service = secrets::service(&fixture.old_key);
        let new_service = secrets::service(&adoption.info().new_key);
        let stage = adoption.adopt_with_permissions_inner(
            &fixture.paths,
            By::Terminal,
            &["settings".into()],
            Some(StopAfter::SecretsCopy),
        )?;
        // Both services hold the values, and the marker already says who owns the copies.
        assert_eq!(keyring_names(&old_service), ["api_key", "token"]);
        assert_eq!(keyring_names(&new_service), ["api_key", "token"]);
        assert!(stage.is_dir());
        assert!(fixture.paths.plugins.join(ADOPT_MARKER).is_file());

        assert_eq!(list(&fixture.paths)?.plugins[0].version, "0.2.0");
        assert!(keyring_names(&old_service).is_empty());
        assert_eq!(keyring_names(&new_service), ["api_key", "token"]);
        assert!(leftovers(&fixture.paths)?.is_empty());
        others_untouched();
        Ok(())
    }

    #[test]
    fn stages_left_by_a_crash_are_deleted_by_the_next_install() -> Result<()> {
        let source = folder()?;
        let temp = tempfile::tempdir()?;
        let paths = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));
        for stage in [".tmpAbC123", ".adopt-stage-AbC123"] {
            let assets = paths.plugins.join(stage).join("package/assets");
            fs::create_dir_all(&assets)?;
            fs::write(assets.join("greeting.txt"), "hello")?;
            // A stage is frozen before it is renamed into place.
            freeze_children(&paths.plugins.join(stage))?;
        }
        fs::write(paths.plugins.join(".tmpDeF456"), "schema = 1\n")?;
        assert_eq!(leftovers(&paths)?.len(), 3);

        Package::open(source.path().as_os_str())?
            .install(&paths, By::Terminal, &[])?
            .installed_path()
            .unwrap();
        assert!(leftovers(&paths)?.is_empty());
        assert_eq!(list(&paths)?.plugins.len(), 1);
        Ok(())
    }

    #[test]
    fn an_archive_installs_only_what_its_manifest_declares() -> Result<()> {
        let source = folder()?;
        fs::write(source.path().join("assets/extra.txt"), "not declared")?;
        let mut tar = NamedTempFile::new()?;
        for name in [
            manifest::FILE_NAME,
            "plugin.wasm",
            "assets/greeting.txt",
            "assets/extra.txt",
            "developer-notes.txt",
        ] {
            let bytes = fs::read(source.path().join(name))?;
            let size = bytes.len() as u64;
            tar.write_all(&export::header(name, b'0', size)?)?;
            tar.write_all(&bytes)?;
            tar.write_all(&[0; BLOCK][..padding(size)])?;
        }
        tar.write_all(&[0; 2 * BLOCK])?;

        let temp = tempfile::tempdir()?;
        let paths = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));
        let installed = Package::open(tar.path().as_os_str())?
            .install(&paths, By::Terminal, &[])?
            .installed_path()
            .unwrap();
        let expected = [
            PIN,
            "assets",
            "assets/greeting.txt",
            manifest::FILE_NAME,
            "plugin.wasm",
        ];
        assert_eq!(
            snapshot_tree(&installed)?.into_keys().collect::<Vec<_>>(),
            expected.map(PathBuf::from)
        );
        Ok(())
    }

    #[test]
    fn a_storage_write_of_a_running_plugin_does_not_survive_the_removal() -> Result<()> {
        let source = folder_with("0.1.0", MODULE, COMMIT, None)?;
        let temp = tempfile::tempdir()?;
        let paths = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));
        Package::open(source.path().as_os_str())?
            .install(&paths, By::Terminal, &[])?
            .installed_path()
            .unwrap();
        let (_, manifest) = broker::installed(&paths.plugins, "hello")?;
        let storage = crate::storage::Storage::new(&paths.storage, &manifest).unwrap();
        // The broker holds this from its grant check to the end of a storage call.
        let call = Grants::hold(&paths.grants())?.context("the install wrote no grants")?;
        std::thread::scope(|scope| {
            let removal = scope.spawn(|| remove(&paths, "hello"));
            // Time for the removal to reach the grants, or to get ahead of the call if it can.
            std::thread::sleep(std::time::Duration::from_millis(200));
            storage.set("late", b"v").unwrap();
            drop(call);
            removal.join().unwrap()
        })?;
        assert!(!paths.storage.join(manifest.state_key().as_ref()).exists());
        assert!(!paths.plugins.join("hello").exists());
        Ok(())
    }

    #[test]
    fn a_failed_secret_delete_keeps_the_marker_and_the_next_replay_finishes() -> Result<()> {
        let fixture = secrets_fixture()?;
        let adoption = adoption_of(&fixture)?;
        let new_key = adoption.info().new_key.clone();
        let old_service = secrets::service(&fixture.old_key);
        let new_service = secrets::service(&new_key);
        secrets::fake::current(|keyring| keyring.fail_delete(&old_service, "token"));

        let error = format!(
            "{:#}",
            adoption
                .adopt(&fixture.paths, By::Terminal, &[])
                .unwrap_err()
        );
        assert!(error.contains("token"), "{error}");
        assert!(!error.contains("value-"), "{error}");
        // Stopped at the first step: the marker stays and no file has moved yet.
        assert!(fixture.paths.plugins.join(ADOPT_MARKER).is_file());
        assert!(fixture.paths.storage.join(&fixture.old_key).is_dir());
        assert!(!fixture.paths.storage.join(&new_key).exists());
        assert_eq!(keyring_names(&old_service), ["token"]);
        assert_eq!(keyring_names(&new_service), ["api_key", "token"]);
        // Every command replays first, so it reports the same failure instead of going on.
        assert!(list(&fixture.paths).is_err());
        assert!(remove(&fixture.paths, "hello").is_err());
        assert!(fixture.paths.plugins.join("hello/0.1.0").is_dir());

        secrets::fake::current(|keyring| keyring.heal());
        let listed = list(&fixture.paths)?.plugins;
        assert_eq!(listed[0].version, "0.2.0");
        assert!(!fixture.paths.plugins.join(ADOPT_MARKER).exists());
        assert!(keyring_names(&old_service).is_empty());
        assert_eq!(keyring_names(&new_service), ["api_key", "token"]);
        assert!(fixture.paths.storage.join(&new_key).is_dir());
        Ok(())
    }

    #[test]
    fn a_marker_from_before_secrets_moved_has_none_to_move() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let paths = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));
        let old_key = "hello".to_owned();
        let new_key = format!("hello.folder-{}", "a".repeat(64));
        let marker = AdoptMarker {
            old_key: old_key.clone(),
            new_key: new_key.clone(),
            secrets: true,
            payload: None,
        };
        write_adopt_marker(&paths, &marker)?;
        let path = paths.plugins.join(ADOPT_MARKER);
        assert!(read_adopt_marker(&path)?.secrets);
        let text = fs::read_to_string(&path)?;
        fs::write(&path, text.replace("secrets = true\n", ""))?;
        assert!(!read_adopt_marker(&path)?.secrets);
        fs::write(&path, text.replace("secrets = true", "secrets = \"yes\""))?;
        assert!(read_adopt_marker(&path).is_err());
        Ok(())
    }

    #[test]
    fn remove_deletes_every_state_of_its_keys_and_nothing_of_other_ids_or_origins() -> Result<()> {
        let fixture = secrets_fixture()?;
        let paths = &fixture.paths;
        let (_, manifest) = broker::installed(&paths.plugins, "hello")?;
        let key = manifest.state_key().into_owned();
        assert_eq!(key, fixture.old_key);
        let decoy = paths.storage.join("hello-world");
        fs::create_dir_all(&decoy)?;
        fs::write(paths.config.join("hello-world.toml"), "kept\n")?;

        let plan = removal_plan(paths, "hello")?;
        assert_eq!(plan.versions, ["0.1.0"]);
        assert_eq!(plan.targets.len(), 1);
        assert_eq!(plan.targets[0].key, key);
        assert_eq!(plan.targets[0].storage_records, 1);
        assert_eq!(plan.targets[0].secrets, Some(2));
        assert!(plan.grant_count > 0);

        remove_planned(paths, "hello", &plan)?;
        assert!(!paths.plugins.join("hello").exists());
        assert!(!paths.storage.join(&key).exists());
        assert!(!paths.config.join(format!("{key}.toml")).exists());
        assert!(keyring_names(&secrets::service(&key)).is_empty());
        assert!(decoy.is_dir());
        assert!(paths.config.join("hello-world.toml").is_file());
        others_untouched();
        assert!(!Grants::read(&paths.grants())?.has_active_grants(&key));
        Ok(())
    }

    #[test]
    fn remove_refuses_when_the_installed_state_changed_after_the_warning() -> Result<()> {
        let fixture = secrets_fixture()?;
        let plan = removal_plan(&fixture.paths, "hello")?;
        let adoption = adoption_of(&fixture)?;
        adoption.adopt(&fixture.paths, By::Terminal, &[])?;
        let error = remove_planned(&fixture.paths, "hello", &plan)
            .unwrap_err()
            .to_string();
        assert!(error.contains("changed after the warning"), "{error}");
        assert!(fixture.paths.plugins.join("hello/0.2.0").is_dir());
        Ok(())
    }
}
