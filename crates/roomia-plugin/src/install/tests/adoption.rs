use super::*;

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
    let mut settings =
        crate::settings::Settings::new(settings_path, crate::settings::defaults(&new_manifest)?);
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

    let outcome = Package::open(source.path().as_os_str())?.install(&paths, By::Terminal, &[])?;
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
