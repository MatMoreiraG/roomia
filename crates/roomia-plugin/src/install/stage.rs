use super::*;

/// Unpack an archive aside and stage what its manifest declares, as for a folder.
pub(super) fn copy_archive(file: File, stage: &Path) -> Result<()> {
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

pub(super) fn copy_folder(source: &Path, stage: &Path) -> Result<Option<String>> {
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

pub(super) fn copy_tree(from: &Path, to: &Path, path: &Path, budget: &mut Budget) -> Result<()> {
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

pub(super) fn create_file(path: &Path) -> Result<File> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    Ok(OpenOptions::new().create_new(true).write(true).open(path)?)
}

pub(super) fn validate_url(url: &Url) -> Result<()> {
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
pub(super) fn download(url: &Url) -> Result<NamedTempFile> {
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

pub(super) fn freeze_children(dir: &Path) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            freeze_children(&entry.path())?;
        }
        set_readonly(&entry.path(), true)?;
    }
    Ok(())
}

pub(super) fn make_removable(dir: &Path) -> Result<()> {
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
