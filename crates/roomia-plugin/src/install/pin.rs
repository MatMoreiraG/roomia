use super::*;

pub(crate) fn read_installed(dir: &Path, id: &str, version: &semver::Version) -> Result<Manifest> {
    pinned(read_manifest(dir)?, dir, id, version)
}

/// `read_installed` for removing, replacing or finishing the adoption of a package that an
/// earlier Roomia accepted: see `Manifest::read_previous`.
pub(super) fn read_previous(dir: &Path, id: &str, version: &semver::Version) -> Result<Manifest> {
    pinned(read_previous_manifest(dir)?, dir, id, version)
}

/// Check that the manifest of `dir` is the expected one and take its origin from the pin.
fn pinned(
    mut manifest: Manifest,
    dir: &Path,
    id: &str,
    version: &semver::Version,
) -> Result<Manifest> {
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
    Manifest::read(&dir.join(manifest::FILE_NAME)).map_err(problems_error)
}

fn read_previous_manifest(dir: &Path) -> Result<Manifest> {
    Manifest::read_previous(&dir.join(manifest::FILE_NAME)).map_err(problems_error)
}

fn problems_error(problems: Vec<manifest::Problem>) -> anyhow::Error {
    anyhow::anyhow!(
        problems
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    )
}

pub(super) fn check_payload(dir: &Path, manifest: &Manifest) -> Result<()> {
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

pub(super) fn assets(manifest: &Manifest) -> impl Iterator<Item = &str> {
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

pub(super) fn valid_commit(commit: &str) -> bool {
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

pub(super) fn read_pin_inner(
    dir: &Path,
    manifest: &Manifest,
    installed: bool,
) -> Result<Option<Pin>> {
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

pub(super) fn write_pin(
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
