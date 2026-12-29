use super::*;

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

/// For a temporary entry of the plugins folder, made while holding the install lock. The next
/// holder deletes what a crash left (`sweep_leftovers`).
pub(super) fn locked_temp() -> tempfile::Builder<'static, 'static> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(LOCKED_TEMP_PREFIX);
    builder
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

/// The installed plugins, sorted by ID. One that cannot be read never hides the others.
#[derive(Debug, Default)]
pub struct Listing {
    pub plugins: Vec<Manifest>,
    /// Callers must show these: nothing else reports them.
    pub broken: Vec<BrokenPlugin>,
}

/// An installed plugin whose newest version cannot be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokenPlugin {
    pub id: String,
    pub reason: String,
}

pub fn list(paths: &Paths) -> Result<Listing> {
    recover_adoption(paths)?;
    let mut listing = Listing::default();
    let entries = match fs::read_dir(&paths.plugins) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(listing),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(id) = name.to_str().filter(|id| manifest::valid_id(id).is_ok()) else {
            continue;
        };
        match list_entry(paths, &entry, id) {
            Ok(Some(manifest)) => listing.plugins.push(manifest),
            Ok(None) => {}
            Err(error) => listing.broken.push(BrokenPlugin {
                id: id.to_owned(),
                reason: format!("{error:#}"),
            }),
        }
    }
    listing.plugins.sort_by(|a, b| a.id.cmp(&b.id));
    listing.broken.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(listing)
}

/// `None` when the entry holds no installed version.
fn list_entry(paths: &Paths, entry: &fs::DirEntry, id: &str) -> Result<Option<Manifest>> {
    if !entry.file_type()?.is_dir() || installed_versions(&entry.path())?.is_empty() {
        return Ok(None);
    }
    Ok(Some(broker::installed(&paths.plugins, id)?.1))
}

/// What `remove` deletes for one state key (`Manifest::state_key`) of the plugin.
#[derive(Debug, Clone)]
pub struct RemovalTarget {
    pub key: String,
    /// `plugin-data/<key>`, when it exists.
    pub storage: Option<PathBuf>,
    pub storage_records: usize,
    /// `plugins/<key>.toml` in the config folder, when it exists.
    pub settings: Option<PathBuf>,
}

/// Everything `remove` deletes, for the warning shown before it does.
#[derive(Debug, Clone)]
pub struct RemovalPlan {
    pub id: String,
    pub plugin_dir: PathBuf,
    pub versions: Vec<String>,
    /// Installed versions whose manifest cannot be read, with the reason. Their state key is
    /// unknown, so their state is not part of this plan and stays where it is.
    pub unreadable: Vec<String>,
    pub targets: Vec<RemovalTarget>,
    /// Grants in `grants.toml` under any key of the id.
    pub grant_count: usize,
}

impl RemovalPlan {
    fn same_scope(&self, other: &Self) -> bool {
        self.versions == other.versions
            && self.unreadable == other.unreadable
            && self
                .targets
                .iter()
                .map(|target| &target.key)
                .eq(other.targets.iter().map(|target| &target.key))
    }
}

/// Read what `remove` would delete. The state keys come from the manifests of the installed
/// versions (`state_key()`), matched exactly: `hello` never reaches `hello-world`.
pub fn removal_plan(paths: &Paths, id: &str) -> Result<RemovalPlan> {
    manifest::valid_id(id).map_err(anyhow::Error::msg)?;
    let _lock = install_lock(&paths.plugins)?;
    recover_adoption_locked(paths)?;
    plan_removal(paths, id)
}

fn plan_removal(paths: &Paths, id: &str) -> Result<RemovalPlan> {
    let plugin_dir = paths.plugins.join(id);
    ensure!(
        fs::symlink_metadata(&plugin_dir)?.is_dir(),
        "invalid installed plugin directory"
    );
    let mut versions = installed_versions(&plugin_dir)?;
    versions.sort();
    let mut keys = BTreeSet::new();
    let mut unreadable = Vec::new();
    for version in &versions {
        match read_previous(&plugin_dir.join(version.to_string()), id, version) {
            Ok(manifest) => {
                keys.insert(manifest.state_key().into_owned());
            }
            Err(error) => unreadable.push(format!("{version} ({error:#})")),
        }
    }

    let mut targets = Vec::new();
    for key in keys {
        let storage = paths.storage.join(&key);
        let storage = match fs::symlink_metadata(&storage) {
            Ok(metadata) => {
                ensure!(
                    metadata.is_dir(),
                    "invalid plugin storage directory {}",
                    storage.display()
                );
                Some(storage)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        let storage_records = match &storage {
            Some(dir) => count_storage_records(dir)?,
            None => 0,
        };
        let settings = paths.config.join(format!("{key}.toml"));
        let settings = match fs::symlink_metadata(&settings) {
            Ok(metadata) => {
                ensure!(
                    metadata.is_file(),
                    "invalid plugin settings file {}",
                    settings.display()
                );
                Some(settings)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        targets.push(RemovalTarget {
            key,
            storage,
            storage_records,
            settings,
        });
    }
    let grant_count = Grants::read(&paths.grants())?.id_grant_count(id);
    Ok(RemovalPlan {
        id: id.to_owned(),
        plugin_dir,
        versions: versions.iter().map(ToString::to_string).collect(),
        unreadable,
        targets,
        grant_count,
    })
}

/// Remove every installed version of the plugin together with everything it owns: its
/// `plugin-data`, its settings file and its grants.
pub fn remove(paths: &Paths, id: &str) -> Result<()> {
    remove_inner(paths, id, None)
}

/// `remove` after the caller showed `shown` to the user. Refuses, removing nothing, if the
/// installed versions or their state keys differ from what was shown.
pub fn remove_planned(paths: &Paths, id: &str, shown: &RemovalPlan) -> Result<()> {
    remove_inner(paths, id, Some(shown))
}

fn remove_inner(paths: &Paths, id: &str, shown: Option<&RemovalPlan>) -> Result<()> {
    manifest::valid_id(id).map_err(anyhow::Error::msg)?;
    let _lock = install_lock(&paths.plugins)?;
    recover_adoption_locked(paths)?;
    let plan = plan_removal(paths, id)?;
    if let Some(shown) = shown {
        ensure!(
            plan.same_scope(shown),
            "the installed state of {id} changed after the warning was shown; nothing was removed"
        );
    }

    // Grants before storage: the plugin may be running. Its broker holds the grants file for the
    // whole of a storage call, so after this no call can write to the folders deleted below.
    Grants::update(&paths.grants(), |grants| {
        grants.revoke_id(id, None);
        Ok(())
    })?;
    for target in &plan.targets {
        // Not `target.storage`: a running plugin may have made the folder after the plan.
        let dir = paths.storage.join(&target.key);
        match fs::remove_dir_all(&dir) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("removing plugin storage {}", dir.display()));
            }
        }
        if let Some(file) = &target.settings {
            fs::remove_file(file)
                .with_context(|| format!("removing plugin settings {}", file.display()))?;
        }
    }

    let trash = locked_temp().tempdir_in(&paths.plugins)?;
    let removed = trash.path().join("package");
    fs::rename(&plan.plugin_dir, &removed)?;
    make_removable(&removed)?;
    trash.close()?;
    list_file::update(paths, id, None);
    Ok(())
}

/// The newest installed version of `id`, for a command that then writes the plugin's settings,
/// grants or storage. An interrupted adoption is finished first: until then the old
/// version is still in place, and anything written under its key would make every later replay
/// refuse. A replay that fails is an error, so the caller stops before writing.
pub fn current(paths: &Paths, id: &str) -> Result<(PathBuf, Manifest)> {
    recover_adoption(paths).context("finishing an interrupted plugin adoption")?;
    broker::installed(&paths.plugins, id)
}
