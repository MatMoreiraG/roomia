use super::*;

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
    pub(super) stage: TempDir,
    pub(super) manifest: Manifest,
    pub(super) commit: String,
    pub(super) url: Option<Url>,
    /// Where to install it from again: the URL or the full path. `None` for a path that is not
    /// UTF-8.
    pub(super) source: Option<String>,
}

impl Package {
    /// Note the installed plugin and its source in the user's plugin list.
    /// Without a source an older entry goes: it would name another one than is installed now.
    pub(super) fn remember(&self, paths: &Paths) {
        list_file::update(paths, &self.manifest.id, self.source.as_deref());
    }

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
        let listed = match &url {
            Some(url) => {
                let mut url = url.clone();
                url.set_fragment(None);
                Some(url.to_string())
            }
            None => roomia_core::platform::os::fs::canonicalize(path)
                .ok()
                .and_then(|path| path.to_str().map(str::to_owned)),
        };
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
        ensure!(
            revision.is_none_or(|rev| rev.bytes().any(|digit| digit != b'0')),
            "build.rev is still all zeros; set it to the commit the module was built from"
        );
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
            source: listed,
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

    pub(super) fn collect_permissions(&self, dangerous: &[String]) -> Result<Vec<String>> {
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

    pub(super) fn commit_fresh_or_upgrade(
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
        let stage = locked_temp().tempdir_in(&paths.plugins)?;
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
        // The new version is installed, so a failure here is only a warning.
        if let Err(error) = prune_versions(paths, &id_dir) {
            eprintln!(
                "could not delete old versions of {}: {error:#}",
                self.manifest.id
            );
        }
        self.remember(paths);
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
