use super::*;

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
    pub(super) package: Package,
    pub(super) info: AdoptionInfo,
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

    pub(super) fn adopt_with_permissions_inner(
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

        // 3. Write the adoption marker before anything moves. A crash from here on is finished
        // by the next command, so no stage is left without an owner.
        let Some(staged_name) = stage.path().file_name().and_then(OsStr::to_str) else {
            let _ = make_removable(&payload);
            bail!("invalid adoption staging directory name");
        };
        let marker = AdoptMarker {
            old_key: current.old_key,
            new_key: current.new_key,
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
        // From the marker on the adoption is finished, by this call or the next command.
        self.package.remember(paths);

        #[cfg(test)]
        if stop_after == Some(StopAfter::Marker) {
            return Ok(stage_path);
        }

        // 4. Rename, re-key grants, install the payload and remove the marker.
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
