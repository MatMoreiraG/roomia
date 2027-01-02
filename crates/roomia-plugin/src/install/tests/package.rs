use super::*;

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
fn url_install_accepts_only_https_public_domains() {
    validate_url(&Url::parse("https://example.com/p.tar.gz").unwrap()).unwrap();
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
    let outcome = Package::open(source.path().as_os_str())?.install(&paths, By::Terminal, &[])?;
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

#[test]
fn a_commit_left_as_zeros_is_not_pinned() -> Result<()> {
    let source = folder_with("0.1.0", MODULE, &"0".repeat(40), None)?;
    let error = Package::open(source.path().as_os_str()).err().unwrap();
    assert!(
        error
            .to_string()
            .starts_with("build.rev is still all zeros")
    );
    Ok(())
}
