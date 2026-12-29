use super::*;

/// Far enough from every change for a scan to be kept.
fn settled() -> i64 {
    Utc::now().timestamp() + 60
}

#[cfg(unix)]
#[test]
fn an_unchanged_plugin_is_scanned_once_and_a_replaced_origin_is_seen_at_once() -> Result<()> {
    let fixture = installed_with_state()?;
    let paths = &fixture.paths;
    let (_, old) = broker::installed(&paths.plugins, "hello")?;
    let watch = OriginWatch::default();
    for _ in 0..5 {
        assert!(!watch.replaced_at(&paths.plugins, &old, settled()));
    }
    assert_eq!(watch.scans.get(), 1);

    let InstallOutcome::NeedsAdoption(adoption) =
        Package::open(fixture.second.path().as_os_str())?.install(paths, By::Terminal, &[])?
    else {
        bail!("expected adoption request");
    };
    // The marker counts although the version folders are still the ones scanned.
    adoption.adopt_with_permissions_inner(paths, By::Terminal, &[], Some(StopAfter::Marker))?;
    assert!(watch.replaced_at(&paths.plugins, &old, settled()));
    assert_eq!(watch.scans.get(), 1);
    // The adoption is finished and its marker gone: the new version counts.
    list(paths)?;
    assert!(!paths.plugins.join(ADOPT_MARKER).exists());
    assert!(watch.replaced_at(&paths.plugins, &old, settled()));
    assert_eq!(watch.scans.get(), 2);
    Ok(())
}

#[test]
fn a_pin_changed_in_place_is_seen() -> Result<()> {
    let fixture = installed_with_state()?;
    let paths = &fixture.paths;
    let (dir, old) = broker::installed(&paths.plugins, "hello")?;
    let watch = OriginWatch::default();
    assert!(!watch.replaced_at(&paths.plugins, &old, settled()));
    let pin = dir.join(PIN);
    let other = fs::read_to_string(&pin)?.replace(&old.origin, manifest::LEGACY_ORIGIN);
    set_readonly(&pin, false)?;
    fs::write(&pin, other)?;
    assert!(watch.replaced_at(&paths.plugins, &old, settled()));
    Ok(())
}

#[test]
fn a_scan_right_after_a_change_or_with_an_unreadable_version_is_not_kept() -> Result<()> {
    let fixture = installed_with_state()?;
    let paths = &fixture.paths;
    let (dir, old) = broker::installed(&paths.plugins, "hello")?;
    let fresh = OriginWatch::default();
    for _ in 0..2 {
        assert!(!fresh.replaced(&paths.plugins, &old));
    }
    assert_eq!(fresh.scans.get(), 2);

    let broken = dir.with_file_name("0.0.1");
    fs::create_dir(&broken)?;
    let watch = OriginWatch::default();
    for _ in 0..2 {
        assert!(!watch.replaced_at(&paths.plugins, &old, settled()));
    }
    assert_eq!(watch.scans.get(), 2);
    Ok(())
}

#[test]
fn remove_deletes_every_state_of_its_keys_and_nothing_of_other_ids_or_origins() -> Result<()> {
    let fixture = installed_with_state()?;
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
    assert!(plan.grant_count > 0);

    remove_planned(paths, "hello", &plan)?;
    assert!(!paths.plugins.join("hello").exists());
    assert!(!paths.storage.join(&key).exists());
    assert!(!paths.config.join(format!("{key}.toml")).exists());
    assert!(decoy.is_dir());
    assert!(paths.config.join("hello-world.toml").is_file());
    assert!(!Grants::read(&paths.grants())?.has_active_grants(&key));
    Ok(())
}

#[test]
fn remove_refuses_when_the_installed_state_changed_after_the_warning() -> Result<()> {
    let fixture = installed_with_state()?;
    let plan = removal_plan(&fixture.paths, "hello")?;
    let InstallOutcome::NeedsAdoption(adoption) = Package::open(fixture.second.path().as_os_str())?
        .install(&fixture.paths, By::Terminal, &[])?
    else {
        bail!("expected adoption request");
    };
    adoption.adopt(&fixture.paths, By::Terminal, &[])?;
    let error = remove_planned(&fixture.paths, "hello", &plan)
        .unwrap_err()
        .to_string();
    assert!(error.contains("changed after the warning"), "{error}");
    assert!(fixture.paths.plugins.join("hello/0.2.0").is_dir());
    Ok(())
}
