use super::*;

pub(super) enum InstallPlan {
    Fresh,
    Upgrade,
    Adopt(Box<AdoptionInfo>),
}

pub(super) fn inspect_install_state(
    paths: &Paths,
    manifest: &Manifest,
    commit: &str,
) -> Result<InstallPlan> {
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
            let installed = read_previous(&dir, &manifest.id, ver)?;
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
        let moves = inspect_moves(paths, &old_key, false)?;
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
    if has_local_state_at(paths, &new_key)? {
        let moves = inspect_moves(paths, &new_key, true)?;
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

pub(super) fn ensure_no_state_at(paths: &Paths, key: &str) -> Result<()> {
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

fn inspect_moves(paths: &Paths, key: &str, in_place: bool) -> Result<AdoptionMoves> {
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
    })
}

pub(super) fn count_storage_records(dir: &Path) -> Result<usize> {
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
