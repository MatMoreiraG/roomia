use super::*;

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum StopAfter {
    Marker,
    StorageRename,
    Grants,
}

pub(super) struct AdoptPayload {
    pub(super) id: String,
    pub(super) version: semver::Version,
    pub(super) staged: String,
    pub(super) by: By,
    pub(super) permissions: Vec<String>,
}

pub(super) struct AdoptMarker {
    pub(super) old_key: String,
    pub(super) new_key: String,
    pub(super) payload: Option<AdoptPayload>,
}

pub(super) fn write_adopt_marker(paths: &Paths, marker: &AdoptMarker) -> Result<()> {
    fs::create_dir_all(&paths.plugins)?;
    let mut doc = DocumentMut::new();
    doc["schema"] = toml_edit::value(1i64);
    doc["old_key"] = toml_edit::value(marker.old_key.as_str());
    doc["new_key"] = toml_edit::value(marker.new_key.as_str());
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
    let mut temp = locked_temp().tempfile_in(&paths.plugins)?;
    temp.write_all(doc.to_string().as_bytes())?;
    temp.as_file().sync_all()?;
    temp.persist(&path)
        .with_context(|| format!("writing {}", path.display()))?;
    roomia_core::platform::os::fs::sync_dir(&paths.plugins)?;
    Ok(())
}

pub(super) fn read_adopt_marker(path: &Path) -> Result<AdoptMarker> {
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
            // An earlier Roomia could confirm plugin secrets; the replay must not grant them.
            .filter(|item| {
                !item
                    .as_ref()
                    .is_ok_and(|permission| permission == manifest::REMOVED_SECRETS)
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
        payload,
    })
}

/// The newest installed version of `id`, for a command that then writes the plugin's settings,
/// grants or storage. An interrupted adoption is finished first: until then the old

pub(super) fn recover_adoption(paths: &Paths) -> Result<bool> {
    let marker_path = paths.plugins.join(ADOPT_MARKER);
    if !marker_path.try_exists()? {
        return Ok(false);
    }
    let _lock = install_lock(&paths.plugins)?;
    recover_adoption_locked(paths)
}

pub(super) fn recover_adoption_locked(paths: &Paths) -> Result<bool> {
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
/// Other temporary files there may be in use (`LOCKED_TEMP_PREFIX`) and stay.
/// Best effort: what cannot be deleted now is tried again by the next command.
fn sweep_leftovers(plugins: &Path) {
    let Ok(entries) = fs::read_dir(plugins) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let leftover = [LOCKED_TEMP_PREFIX, ADOPT_STAGE_PREFIX]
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
pub(super) fn cancel_adoption(paths: &Paths, stage: &Path) -> Result<()> {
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

pub(super) fn execute_adoption_steps(
    paths: &Paths,
    marker: &AdoptMarker,
    #[cfg(test)] stop_after: Option<StopAfter>,
) -> Result<Option<PathBuf>> {
    // Before anything moves, take the old key's grants away. A running broker holds the grants
    // file for the whole of a storage call, so after this no call can recreate the old folder,
    // also after a crash. The payload lists what the new key gets, so a replay loses no grant.
    if marker.payload.is_some() {
        Grants::update(&paths.grants(), |grants| {
            grants.revoke_key(&marker.old_key);
            Ok(())
        })?;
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
                let manifest = read_previous(dir, &p.id, &p.version)?;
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
            if grants.has_active_grants(&marker.new_key) {
                // The entry moved before a crash: what is under the old key was granted since.
                grants.revoke_key(&marker.old_key);
            } else if grants.has_entry(&marker.old_key) {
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
    #[cfg(test)]
    if stop_after == Some(StopAfter::Grants) {
        return Ok(None);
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
            let trash = locked_temp().tempdir_in(&paths.plugins)?;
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
