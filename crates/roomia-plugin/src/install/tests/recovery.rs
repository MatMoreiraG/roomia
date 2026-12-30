use super::*;

#[test]
fn a_package_that_asks_for_secrets_is_refused_with_the_reason() -> Result<()> {
    let source = folder_with("0.1.0", MODULE, COMMIT, None)?;
    ask_for_secrets(source.path())?;
    let error = Package::open(source.path().as_os_str())
        .err()
        .expect("expected refusal")
        .to_string();
    assert!(
        error.contains("plugin secrets were removed from Roomia"),
        "{error}"
    );
    Ok(())
}

#[test]
fn an_installed_plugin_that_asks_for_secrets_is_reported_and_never_loaded() -> Result<()> {
    let (_temp, paths) = installed_with_secrets()?;
    let error = format!(
        "{:#}",
        broker::installed(&paths.plugins, "hello").unwrap_err()
    );
    assert!(
        error.contains("plugin secrets were removed from Roomia"),
        "{error}"
    );
    let listing = list(&paths)?;
    assert!(listing.plugins.is_empty());
    assert_eq!(listing.broken.len(), 1);
    assert!(
        listing.broken[0]
            .reason
            .contains("plugin secrets were removed from Roomia"),
        "{}",
        listing.broken[0].reason
    );
    Ok(())
}

#[test]
fn an_installed_plugin_that_asks_for_secrets_is_removed_with_all_its_state() -> Result<()> {
    let (_temp, paths) = installed_with_secrets()?;
    let plan = removal_plan(&paths, "hello")?;
    assert!(plan.unreadable.is_empty(), "{:?}", plan.unreadable);
    assert_eq!(plan.targets.len(), 1);
    assert_eq!(plan.targets[0].storage_records, 1);
    assert!(plan.targets[0].settings.is_some());
    let key = plan.targets[0].key.clone();

    remove_planned(&paths, "hello", &plan)?;
    assert!(!paths.plugins.join("hello").exists());
    assert!(!paths.storage.join(&key).exists());
    assert!(!paths.config.join(format!("{key}.toml")).exists());
    assert!(!Grants::read(&paths.grants())?.has_active_grants(&key));
    Ok(())
}

#[test]
fn a_version_without_secrets_replaces_one_that_asked_for_them() -> Result<()> {
    let (_temp, paths) = installed_with_secrets()?;
    let next = folder_with("0.2.0", MODULE, COMMIT, Some(&["Alice"]))?;
    let InstallOutcome::NeedsAdoption(adoption) =
        Package::open(next.path().as_os_str())?.install(&paths, By::Terminal, &[])?
    else {
        bail!("expected adoption request");
    };
    let new_key = adoption.info().new_key.clone();
    adoption.adopt(&paths, By::Terminal, &[])?;

    let (_, adopted) = broker::installed(&paths.plugins, "hello")?;
    assert_eq!(adopted.version, "0.2.0");
    assert!(paths.storage.join(&new_key).is_dir());
    let grants = fs::read_to_string(paths.grants())?;
    assert!(!grants.contains("secrets"), "{grants}");
    Ok(())
}

#[test]
fn a_marker_from_an_earlier_roomia_replays_without_the_keyring_or_secrets() -> Result<()> {
    let fixture = interrupted_adoption()?;
    let paths = &fixture.paths;
    let path = paths.plugins.join(ADOPT_MARKER);
    let text = fs::read_to_string(&path)?;
    let old = text.replace(
        "permissions = [\"settings\"]",
        "secrets = true\npermissions = [\"settings\", \"secrets\"]",
    );
    assert_ne!(old, text);
    fs::write(&path, old)?;
    assert_eq!(
        read_adopt_marker(&path)?
            .payload
            .context("payload")?
            .permissions,
        ["settings"]
    );
    assert_eq!(list(paths)?.plugins[0].version, "0.2.0");
    assert!(!path.exists());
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
fn a_crash_right_after_the_marker_was_written_finishes_and_leaves_no_stage() -> Result<()> {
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
    let stage = adoption.adopt_with_permissions_inner(
        &paths,
        By::Terminal,
        &["settings".into()],
        Some(StopAfter::Marker),
    )?;
    assert!(stage.is_dir());
    assert!(paths.plugins.join(ADOPT_MARKER).is_file());

    assert_eq!(list(&paths)?.plugins[0].version, "0.2.0");
    assert!(leftovers(&paths)?.is_empty());
    Ok(())
}

#[test]
fn stages_left_by_a_crash_are_deleted_by_the_next_install() -> Result<()> {
    let source = folder()?;
    let temp = tempfile::tempdir()?;
    let paths = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));
    for stage in [".install-tmp-AbC123", ".adopt-stage-AbC123"] {
        let assets = paths.plugins.join(stage).join("package/assets");
        fs::create_dir_all(&assets)?;
        fs::write(assets.join("greeting.txt"), "hello")?;
        // A stage is frozen before it is renamed into place.
        freeze_children(&paths.plugins.join(stage))?;
    }
    fs::write(paths.plugins.join(".install-tmp-DeF456"), "schema = 1\n")?;
    assert_eq!(leftovers(&paths)?.len(), 3);

    Package::open(source.path().as_os_str())?
        .install(&paths, By::Terminal, &[])?
        .installed_path()
        .unwrap();
    assert!(leftovers(&paths)?.is_empty());
    assert_eq!(list(&paths)?.plugins.len(), 1);
    Ok(())
}

/// On macOS and Windows grants, settings and quotas are written in the plugins folder.
#[test]
fn a_sweep_leaves_the_temporary_files_of_writers_without_the_install_lock() -> Result<()> {
    let source = folder()?;
    let temp = tempfile::tempdir()?;
    let paths = Paths::from_roots(temp.path(), temp.path());
    assert_eq!(paths.plugins, paths.config);
    fs::create_dir_all(&paths.config)?;
    let mut writing = NamedTempFile::new_in(&paths.config)?;
    writing.write_all(b"interval = 5\n")?;

    Package::open(source.path().as_os_str())?
        .install(&paths, By::Terminal, &[])?
        .installed_path()
        .unwrap();
    remove(&paths, "hello")?;

    let settings = paths.config.join("hello.toml");
    writing.persist(&settings)?;
    assert_eq!(fs::read_to_string(settings)?, "interval = 5\n");
    assert!(leftovers(&paths)?.is_empty());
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
fn an_adoption_waits_for_a_storage_write_and_moves_it() -> Result<()> {
    let fixture = installed_with_state()?;
    let paths = &fixture.paths;
    let (_, old) = broker::installed(&paths.plugins, "hello")?;
    let InstallOutcome::NeedsAdoption(adoption) =
        Package::open(fixture.second.path().as_os_str())?.install(paths, By::Terminal, &[])?
    else {
        bail!("expected adoption request");
    };
    let storage = crate::storage::Storage::new(&paths.storage, &old).unwrap();
    // The broker holds this from its grant check to the end of a storage call.
    let call = Grants::hold(&paths.grants())?.context("the install wrote no grants")?;
    std::thread::scope(|scope| {
        let adopting = scope.spawn(|| adoption.adopt(paths, By::Terminal, &[]));
        // Time for the adoption to reach the grants, or to get ahead of the call if it can.
        std::thread::sleep(std::time::Duration::from_millis(200));
        storage.set("late", b"v").unwrap();
        drop(call);
        adopting.join().unwrap()
    })?;
    assert!(!paths.storage.join(&fixture.old_key).exists());
    let (_, adopted) = broker::installed(&paths.plugins, "hello")?;
    let moved = crate::storage::Storage::new(&paths.storage, &adopted).unwrap();
    assert_eq!(moved.get("late").unwrap().as_deref(), Some(&b"v"[..]));
    Ok(())
}

#[test]
fn a_running_plugin_cannot_recreate_its_old_storage_after_an_adoption_moved_it() -> Result<()> {
    let fixture = interrupted_adoption()?;
    let paths = &fixture.paths;
    let (_, old) = broker::installed(&paths.plugins, "hello")?;
    let mut running = broker::CommonCapabilities::open(paths, old, None)?;
    let mut write = || running.import(broker::CommonCall::StorageSet("late".into(), b"v".to_vec()));
    assert!(matches!(write(), Err(broker::CommonError::Denied)));
    assert!(!paths.storage.join(&fixture.old_key).exists());

    // A command that read the old manifest before the adoption can grant it afterwards.
    let (_, stale) = broker::installed(&paths.plugins, "hello")?;
    assert_eq!(list(paths)?.plugins[0].version, "0.2.0");
    Grants::update(&paths.grants(), |grants| {
        grants.grant(&stale, "storage", By::Terminal, Utc::now())
    })?;
    assert!(matches!(write(), Err(broker::CommonError::Denied)));
    assert!(!paths.storage.join(&fixture.old_key).exists());
    Ok(())
}

#[test]
fn an_old_origin_granted_mid_adoption_is_refused_and_the_replay_finishes() -> Result<()> {
    for stop in [
        StopAfter::Marker,
        StopAfter::StorageRename,
        StopAfter::Grants,
    ] {
        let fixture = installed_with_state()?;
        let paths = &fixture.paths;
        let (_, old) = broker::installed(&paths.plugins, "hello")?;
        let (_, stale) = broker::installed(&paths.plugins, "hello")?;
        let mut running = broker::CommonCapabilities::open(paths, old, None)?;
        let InstallOutcome::NeedsAdoption(adoption) =
            Package::open(fixture.second.path().as_os_str())?.install(paths, By::Terminal, &[])?
        else {
            bail!("expected adoption request");
        };
        let new_key = adoption.info().new_key.clone();
        adoption.adopt_with_permissions_inner(
            paths,
            By::Terminal,
            &["storage".into()],
            Some(stop),
        )?;

        Grants::update(&paths.grants(), |grants| {
            grants.grant(&stale, "storage", By::Terminal, Utc::now())
        })?;
        assert!(matches!(
            running.import(broker::CommonCall::StorageSet("late".into(), b"v".to_vec())),
            Err(broker::CommonError::Denied)
        ));

        let listed = list(paths)?.plugins;
        assert_eq!(listed[0].version, "0.2.0");
        assert!(!paths.plugins.join(ADOPT_MARKER).exists());
        assert!(!paths.storage.join(&fixture.old_key).exists());
        assert!(paths.storage.join(&new_key).is_dir());
        let grants = Grants::read(&paths.grants())?;
        assert!(!grants.has_active_grants(&fixture.old_key));
        assert!(grants.is_granted(&listed[0], "storage", Utc::now()));
    }
    Ok(())
}

#[test]
fn an_adoption_marker_that_cannot_be_read_refuses_the_installed_plugin() -> Result<()> {
    let fixture = installed_with_state()?;
    let paths = &fixture.paths;
    let (_, old) = broker::installed(&paths.plugins, "hello")?;
    let mut running = broker::CommonCapabilities::open(paths, old, None)?;
    let mut read = || running.import(broker::CommonCall::StorageGet("k".into()));
    let marker = paths.plugins.join(ADOPT_MARKER);

    fs::write(&marker, "not an adoption marker")?;
    assert!(matches!(read(), Err(broker::CommonError::Denied)));
    fs::remove_file(&marker)?;
    fs::create_dir(&marker)?;
    assert!(matches!(read(), Err(broker::CommonError::Denied)));
    fs::remove_dir(&marker)?;
    assert!(read().is_ok());
    Ok(())
}

#[test]
fn a_name_that_is_refused_today_does_not_lock_an_installed_plugin_in() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let paths = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));
    let source = folder_with("0.1.0", MODULE, COMMIT, None)?;
    let installed = Package::open(source.path().as_os_str())?
        .install(&paths, By::Terminal, &[])?
        .installed_path()
        .unwrap();
    let path = installed.join(manifest::FILE_NAME);
    set_readonly(&path, false)?;
    let text = fs::read_to_string(&path)?;
    fs::write(
        &path,
        text.replace(
            "schema = 1",
            &format!("schema = 1\nauthors = [{:?}]", "a".repeat(65)),
        ),
    )?;
    assert_eq!(list(&paths)?.broken.len(), 1);
    let plan = removal_plan(&paths, "hello")?;
    assert!(plan.unreadable.is_empty(), "{:?}", plan.unreadable);
    remove_planned(&paths, "hello", &plan)?;
    assert!(!paths.plugins.join("hello").exists());
    Ok(())
}
