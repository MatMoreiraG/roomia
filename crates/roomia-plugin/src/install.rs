//! Stage, verify and install plugin packages.

use roomia_core::platform::os::fs::FileLock as _;
use std::{
    collections::BTreeSet,
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::{self, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::Stdio,
};

use anyhow::{Context, Result, bail, ensure};
use chrono::Utc;
use flate2::bufread::MultiGzDecoder;
use roomia_plugin_log::sha256_hex;
use tempfile::{NamedTempFile, TempDir};
use toml_edit::DocumentMut;
use url::Url;

use crate::{
    broker,
    grants::{self, By, Grants},
    manifest::{self, Manifest},
};

const PIN: &str = ".roomia-pin.toml";
pub(crate) const BLOCK: usize = 512;
pub(crate) const MAX_BYTES: u64 = 64 * 1024 * 1024;
pub(crate) const MAX_FILES: usize = 1024;
// Allow for headers, per-file padding, and the final padded tar record.
const MAX_ARCHIVE: u64 = MAX_BYTES + (MAX_FILES as u64 + 32) * 2 * BLOCK as u64;

#[derive(Debug, Clone)]
pub struct Paths {
    pub plugins: PathBuf,
    pub config: PathBuf,
    pub storage: PathBuf,
}

impl Paths {
    pub fn from_roots(data: &Path, config: &Path) -> Self {
        Self {
            plugins: data.join("plugins"),
            config: config.join("plugins"),
            storage: data.join("plugin-data"),
        }
    }

    pub fn user() -> Result<Self> {
        let data = dirs::data_dir().context("could not locate the Roomia data directory")?;
        let config = dirs::config_dir().context("could not locate the Roomia config directory")?;
        Ok(Self::from_roots(
            &data.join("roomia"),
            &config.join("roomia"),
        ))
    }

    pub fn grants(&self) -> PathBuf {
        self.config.join(grants::FILE_NAME)
    }

    /// Marketplace rollback state and the last verified feeds, next to the grants.
    pub fn market(&self) -> PathBuf {
        self.config.join("market")
    }
}

pub struct Package {
    stage: TempDir,
    manifest: Manifest,
    commit: String,
    url: Option<Url>,
}

impl Package {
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
        let mut stage = tempfile::tempdir()?;
        let path = Path::new(source);
        let url = source
            .to_str()
            .filter(|text| text.contains("://"))
            .map(Url::parse)
            .transpose()?;
        let (origin, local_commit) = if let Some(url) = &url {
            validate_url(url)?;
            extract_archive(fetch(url)?.reopen()?, &mut stage)?;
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
            extract_archive(File::open(path)?, &mut stage)?;
            (local_origin(path, "archive")?, None)
        };

        let mut manifest = read_manifest(stage.path())?;
        check_payload(stage.path(), &manifest)?;
        let pin = read_pin_inner(stage.path(), &manifest, false)?;
        manifest.origin = origin;
        let revision = manifest.build.as_ref().map(|build| build.rev.as_str());
        let commit = revision
            .map(str::to_ascii_lowercase)
            .or_else(|| pin.map(|pin| pin.commit))
            .or(local_commit)
            .context("no commit to pin; declare build.rev or install from a Git working tree")?;
        write_pin(stage.path(), &manifest, &commit)?;
        Ok(Self {
            stage,
            manifest,
            commit,
            url,
        })
    }

    /// Publish a checked package after the caller obtained consent. Dangerous grants are opt-in.
    pub fn install(self, paths: &Paths, by: By, dangerous: &[String]) -> Result<PathBuf> {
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
        self.install_with_permissions(paths, by, &permissions)
    }

    /// Publish with the exact permissions selected in the app.
    pub fn install_with_permissions(
        self,
        paths: &Paths,
        by: By,
        permissions: &[String],
    ) -> Result<PathBuf> {
        let _lock = install_lock(&paths.plugins)?;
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
        let version: semver::Version = self.manifest.version.parse()?;
        let versions = installed_versions(&id_dir)?;
        for current in &versions {
            let installed = read_installed(
                &id_dir.join(current.to_string()),
                &self.manifest.id,
                current,
            )?;
            ensure!(
                installed.origin == self.manifest.origin,
                "plugin {} is already installed from a different origin ({}); this package is from {}. Remove the installed plugin before installing from another origin",
                installed.id,
                installed.origin,
                self.manifest.origin,
            );
        }
        if let Some(current) = versions.into_iter().max() {
            ensure!(
                version > current,
                "installed version {current} is at least as new as {version}"
            );
        }
        let destination = id_dir.join(&self.manifest.version);
        let stage = tempfile::tempdir_in(&paths.plugins)?;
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
            grants.revoke(&self.manifest, None);
            grants.renew(&self.manifest, now)?;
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

pub fn install_lock(plugins: &Path) -> Result<File> {
    fs::create_dir_all(plugins)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(plugins.join(".install.lock"))?;
    lock.lock_file()?;
    Ok(lock)
}

pub(crate) fn read_lock(plugins: &Path) -> Result<Option<File>> {
    match File::open(plugins.join(".install.lock")) {
        Ok(lock) => {
            lock.lock_file_shared()?;
            Ok(Some(lock))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub fn installed_versions(dir: &Path) -> Result<Vec<semver::Version>> {
    let mut versions = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir()
            && let Some(version) = entry.file_name().to_str().and_then(|s| s.parse().ok())
        {
            versions.push(version);
        }
    }
    Ok(versions)
}

pub fn list(paths: &Paths) -> Result<Vec<Manifest>> {
    let entries = match fs::read_dir(&paths.plugins) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut plugins = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir()
            && let Some(id) = entry.file_name().to_str()
            && manifest::valid_id(id).is_ok()
            && !installed_versions(&entry.path())?.is_empty()
        {
            plugins.push(broker::installed(&paths.plugins, id)?.1);
        }
    }
    plugins.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(plugins)
}

pub fn remove(paths: &Paths, id: &str) -> Result<()> {
    manifest::valid_id(id).map_err(anyhow::Error::msg)?;
    let _lock = install_lock(&paths.plugins)?;
    let dir = paths.plugins.join(id);
    ensure!(
        fs::symlink_metadata(&dir)?.is_dir(),
        "invalid installed plugin directory"
    );
    let trash = tempfile::tempdir_in(&paths.plugins)?;
    let removed = trash.path().join("package");
    Grants::update(&paths.grants(), |grants| {
        grants.revoke_id(id, None);
        Ok(())
    })?;
    fs::rename(dir, &removed)?;
    make_removable(&removed)?;
    trash.close()?;
    Ok(())
}

pub(crate) fn read_installed(dir: &Path, id: &str, version: &semver::Version) -> Result<Manifest> {
    let mut manifest = match read_manifest(dir) {
        Ok(manifest) => manifest,
        // Installed before plugin secrets were removed: it runs without them, so one such plugin
        // doesn't stop the others from being listed, renewed or quarantined. A new install is
        // still refused.
        Err(error) => without_secrets(dir).ok_or(error)?,
    };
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

/// The installed manifest with its `secrets` permission and `[secrets]` table dropped, when that
/// is what makes it parse. roomia keeps no plugin secrets; the plugin's own module, if it still
/// imports them, is refused when it loads.
fn without_secrets(dir: &Path) -> Option<Manifest> {
    let path = dir.join(manifest::FILE_NAME);
    let mut document = fs::read_to_string(&path)
        .ok()?
        .parse::<DocumentMut>()
        .ok()?;
    let common = document
        .get_mut("permissions")?
        .get_mut("common")?
        .as_array_mut()?;
    let before = common.len();
    common.retain(|value| value.as_str() != Some("secrets"));
    if common.len() == before {
        return None;
    }
    document.remove("secrets");
    let manifest = Manifest::parse(&path, &document.to_string()).ok()?;
    eprintln!(
        "roomia: plugin {} asks for secrets, which roomia no longer keeps; it runs without them",
        manifest.id
    );
    Some(manifest)
}

pub(crate) fn read_manifest(dir: &Path) -> Result<Manifest> {
    Manifest::read(&dir.join(manifest::FILE_NAME)).map_err(|problems| {
        anyhow::anyhow!(
            problems
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        )
    })
}

fn check_payload(dir: &Path, manifest: &Manifest) -> Result<()> {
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

fn assets(manifest: &Manifest) -> impl Iterator<Item = &str> {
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

fn valid_commit(commit: &str) -> bool {
    matches!(commit.len(), 40 | 64) && commit.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(crate) struct Pin {
    commit: String,
    pub(crate) verified: bool,
    pub(crate) origin: String,
}

pub(crate) fn read_pin(dir: &Path, manifest: &Manifest) -> Result<Option<Pin>> {
    read_pin_inner(dir, manifest, true)
}

fn read_pin_inner(dir: &Path, manifest: &Manifest, installed: bool) -> Result<Option<Pin>> {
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
    Ok(Some(Pin {
        commit: commit.to_ascii_lowercase(),
        verified: pin.get("verified").and_then(|item| item.as_bool()) == Some(true),
        origin: origin.to_owned(),
    }))
}

fn write_pin(dir: &Path, manifest: &Manifest, commit: &str) -> Result<()> {
    let mut pin = DocumentMut::new();
    pin["commit"] = toml_edit::value(commit);
    if let Some(hash) = &manifest.module_sha256 {
        pin["module_sha256"] = toml_edit::value(hash.to_ascii_lowercase());
    }
    // Every currently supported install source is unverified. Discard any package-supplied claim.
    pin["verified"] = toml_edit::value(false);
    pin["origin"] = toml_edit::value(manifest.origin());
    fs::write(dir.join(PIN), pin.to_string())?;
    Ok(())
}

fn copy_folder(source: &Path, stage: &Path) -> Result<Option<String>> {
    let mut budget = Budget::default();
    let mut files = BTreeSet::from([PathBuf::from(manifest::FILE_NAME)]);
    copy_tree(source, stage, Path::new(manifest::FILE_NAME), &mut budget)?;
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
    if manifest.build.is_some() || has_pin {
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

fn copy_tree(from: &Path, to: &Path, path: &Path, budget: &mut Budget) -> Result<()> {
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

fn create_file(path: &Path) -> Result<File> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    Ok(OpenOptions::new().create_new(true).write(true).open(path)?)
}

fn validate_url(url: &Url) -> Result<()> {
    ensure!(
        url.scheme() == "https"
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none(),
        "plugin archive URLs must use HTTPS without credentials"
    );
    Ok(())
}

fn download(url: &Url) -> Result<NamedTempFile> {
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

#[derive(Default)]
pub(crate) struct Budget {
    files: usize,
    bytes: u64,
}

impl Budget {
    pub(crate) fn add(&mut self, bytes: u64) -> Result<()> {
        self.files += 1;
        ensure!(
            self.files <= MAX_FILES,
            "plugin package exceeds {MAX_FILES} entries"
        );
        ensure!(
            bytes <= MAX_BYTES - self.bytes,
            "plugin package exceeds 64 MiB"
        );
        self.bytes += bytes;
        Ok(())
    }
}

/// Extract a plain or gzip-compressed tar into an empty staging directory.
/// On error the caller can discard the staging directory and its partial contents.
pub fn extract_archive(file: File, stage: &mut TempDir) -> Result<()> {
    let stage = stage.path();
    ensure!(
        fs::read_dir(stage)?.next().is_none(),
        "plugin archive staging directory is not empty"
    );
    ensure!(
        file.metadata()?.len() <= MAX_ARCHIVE,
        "plugin archive exceeds the size limit"
    );
    let mut reader = BufReader::new(file);
    use io::BufRead;
    let gzip = reader.fill_buf()?.starts_with(&[0x1f, 0x8b]);
    let mut reader: Box<dyn Read> = if gzip {
        Box::new(MultiGzDecoder::new(reader).take(MAX_ARCHIVE + 1))
    } else {
        Box::new(reader)
    };
    let mut budget = Budget::default();
    let mut names = BTreeSet::new();
    loop {
        let mut header = [0; BLOCK];
        reader
            .read_exact(&mut header)
            .context("reading tar entry header")?;
        if header == [0; BLOCK] {
            reader
                .read_exact(&mut header)
                .context("reading tar end marker")?;
            ensure!(header == [0; BLOCK], "invalid tar end marker");
            let remaining = io::copy(&mut reader, &mut ZeroPadding)?;
            ensure!(
                remaining <= (32 * BLOCK) as u64,
                "tar end padding exceeds the size limit"
            );
            return Ok(());
        }
        ensure!(
            octal(&header[148..156])? == checksum(&header),
            "invalid tar header checksum"
        );
        let directory = match header[156] {
            0 | b'0' => false,
            b'5' => true,
            _ => bail!("tar entry is a link, extension or special file"),
        };
        let name = field(&header[..100])?;
        let prefix = if &header[257..263] == b"ustar\0" {
            field(&header[345..500])?
        } else {
            ""
        };
        let name = if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}/{name}")
        };
        let size = octal(&header[124..136])?;
        budget.add(size)?;
        let name = if directory {
            name.strip_suffix('/').unwrap_or(&name)
        } else {
            &name
        };
        if name == "." && directory {
            ensure!(
                size == 0 && names.insert(".".into()),
                "invalid tar root entry"
            );
            continue;
        }
        let name = name.strip_prefix("./").unwrap_or(name);
        let path = package_path(name)?;
        ensure!(
            names.insert(name.to_lowercase()),
            "duplicate tar entry {name:?}"
        );
        let mut parents: Vec<_> = path
            .ancestors()
            .skip(1)
            .filter(|path| !path.as_os_str().is_empty())
            .collect();
        while let Some(parent) = parents.pop() {
            let parent = stage.join(parent);
            if !parent.exists() {
                budget.add(0)?;
                fs::create_dir(parent)?;
            }
        }
        let destination = stage.join(&path);
        if directory {
            ensure!(size == 0, "tar directory contains data");
            fs::create_dir_all(destination)?;
        } else {
            let mut file = create_file(&destination)?;
            ensure!(
                io::copy(&mut reader.by_ref().take(size), &mut file)? == size,
                "truncated tar file"
            );
            reader.read_exact(&mut header[..padding(size)])?;
        }
    }
}

struct ZeroPadding;
impl Write for ZeroPadding {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.iter().any(|&byte| byte != 0) {
            return Err(io::Error::other("unexpected data after the tar end marker"));
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn field(bytes: &[u8]) -> Result<&str> {
    let end = bytes
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(bytes.len());
    ensure!(
        bytes[end..].iter().all(|&byte| byte == 0),
        "invalid tar path field"
    );
    Ok(std::str::from_utf8(&bytes[..end])?)
}

fn octal(bytes: &[u8]) -> Result<u64> {
    let text = std::str::from_utf8(bytes)?.trim_matches(['\0', ' ']);
    u64::from_str_radix(text, 8).context("invalid tar number")
}

pub(crate) fn checksum(header: &[u8; BLOCK]) -> u64 {
    header[..148]
        .iter()
        .chain(&header[156..])
        .map(|&byte| u64::from(byte))
        .sum::<u64>()
        + 8 * u64::from(b' ')
}

pub(crate) fn padding(size: u64) -> usize {
    (size.next_multiple_of(BLOCK as u64) - size) as usize
}

pub(crate) fn tar_parts(name: &str) -> Option<(&str, &str)> {
    if name.len() <= 100 {
        return Some(("", name));
    }
    name.rmatch_indices('/').find_map(|(offset, _)| {
        let (prefix, name) = (&name[..offset], &name[offset + 1..]);
        (prefix.len() <= 155 && name.len() <= 100).then_some((prefix, name))
    })
}

pub(crate) fn package_path(name: &str) -> Result<PathBuf> {
    ensure!(
        tar_parts(name).is_some()
            && name.split('/').count() <= 16
            && name.split('/').all(|part| {
                let stem = part
                    .split('.')
                    .next()
                    .unwrap_or_default()
                    .to_ascii_uppercase();
                !part.is_empty()
                    && !part.ends_with([' ', '.'])
                    && !part.contains(['\\', ':', '<', '>', '"', '|', '?', '*'])
                    && !part.chars().any(char::is_control)
                    && !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
                    && !["COM", "LPT"].iter().any(|prefix| {
                        stem.strip_prefix(prefix).is_some_and(|number| {
                            matches!(
                                number,
                                "0" | "1"
                                    | "2"
                                    | "3"
                                    | "4"
                                    | "5"
                                    | "6"
                                    | "7"
                                    | "8"
                                    | "9"
                                    | "¹"
                                    | "²"
                                    | "³"
                            )
                        })
                    })
            }),
        "invalid plugin package path {name:?}"
    );
    Ok(PathBuf::from(name))
}

fn freeze_children(dir: &Path) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            freeze_children(&entry.path())?;
        }
        set_readonly(&entry.path(), true)?;
    }
    Ok(())
}

fn make_removable(dir: &Path) -> Result<()> {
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

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{export, grants::tests::MANIFEST};
    use roomia_plugin_log::sha256_hex;

    const MODULE: &[u8] = b"test component bytes";
    pub(crate) const COMMIT: &str = "1234567890123456789012345678901234567890";

    pub(crate) fn folder() -> Result<TempDir> {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join("plugin.wasm"), MODULE)?;
        fs::write(
            dir.path().join(manifest::FILE_NAME),
            format!(
                "{}\n[build]\nrev = \"{COMMIT}\"\ntoolchain = '1.93.0'\ntarget = 'wasm32-wasip2'\ncommand = 'cargo build'\noutput = 'plugin.wasm'\n[data]\nfiles = ['assets/greeting.txt']\n",
                MANIFEST.replace(&"a".repeat(64), &sha256_hex(MODULE)),
            ),
        )?;
        fs::create_dir(dir.path().join("assets"))?;
        fs::write(dir.path().join("assets/greeting.txt"), "hello")?;
        fs::write(dir.path().join("developer-notes.txt"), "not packaged")?;
        Ok(dir)
    }

    pub(crate) fn archive(source: &Path) -> Result<NamedTempFile> {
        let temp = tempfile::tempdir()?;
        let paths = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));
        Package::open(source.as_os_str())?.install(&paths, By::Terminal, &[])?;
        let path = temp.path().join("hello.tar.gz");
        export::export(&paths, "hello", &path)?;
        let mut copy = NamedTempFile::new()?;
        io::copy(&mut File::open(path)?, &mut copy)?;
        remove(&paths, "hello")?;
        Ok(copy)
    }

    #[test]
    fn folder_install_pins_grants_and_removal_keeps_user_data() -> Result<()> {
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
        let destination = package.install(&paths, By::Terminal, &[])?;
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
        assert_eq!(list(&paths)?.len(), 1);
        // A plugin installed while it could ask for secrets still lists, without them.
        let installed = destination.join(manifest::FILE_NAME);
        let mut writable = fs::metadata(&installed)?.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        writable.set_readonly(false);
        fs::set_permissions(&installed, writable)?;
        let text = fs::read_to_string(&installed)?;
        let common = text
            .lines()
            .find(|line| line.starts_with("common = ["))
            .unwrap()
            .to_owned();
        let old = text.replace(&common, &common.replace("[", "[\"secrets\", "))
            + "\n[secrets.names]\ntoken = \"Token\"\n";
        fs::write(&installed, old)?;
        let listed = list(&paths)?;
        assert_eq!(listed.len(), 1);
        assert!(!listed[0].permissions.common.iter().any(|p| p == "secrets"));
        remove(&paths, "hello")?;
        assert!(list(&paths)?.is_empty());
        assert!(settings.is_file());
        assert!(!Grants::read(&paths.grants())?.is_granted(&manifest, "settings", Utc::now()));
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
    fn upgrades_keep_the_origin_and_other_sources_are_refused() -> Result<()> {
        let original = folder()?;
        let other = folder()?;
        let temp = tempfile::tempdir()?;
        let paths = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));
        let first = Package::open(original.path().as_os_str())?;
        let first_origin = first.manifest().origin.clone();
        first.install(&paths, By::Terminal, &[])?;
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
        let error = package
            .install_with_permissions(&paths, By::App, &[])
            .unwrap_err()
            .to_string();
        assert!(error.contains("already installed from a different origin"));
        assert!(error.contains(&first_origin) && error.contains(&second_origin));
        assert!(!paths.plugins.join("hello/0.2.0").exists());
        assert!(Grants::read(&paths.grants())?.is_granted(&installed, "settings", Utc::now()));

        fs::write(original.path().join(manifest::FILE_NAME), newer)?;
        Package::open(original.path().as_os_str())?.install(&paths, By::Terminal, &[])?;
        let (_, updated) = broker::installed(&paths.plugins, "hello")?;
        assert_eq!(updated.version, "0.2.0");
        assert_eq!(updated.origin(), first_origin);
        remove(&paths, "hello")?;
        Ok(())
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
        let error = Package::open(source.path().as_os_str())?
            .install(&paths, By::Terminal, &[])
            .unwrap_err();
        assert!(error.to_string().contains("different origin (legacy)"));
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
        let package = package.install(&paths, By::Terminal, &[])?;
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
}
