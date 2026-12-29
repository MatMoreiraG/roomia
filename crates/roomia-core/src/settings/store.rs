use super::*;

/// Why a save wrote nothing.
#[derive(Debug, PartialEq, Eq)]
pub enum SaveError {
    /// The file changed on disk since it was read: reload first.
    ChangedOnDisk,
    /// The new value, or the file with it, would not read back.
    Invalid(String),
    Io(String),
}

impl fmt::Display for SaveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ChangedOnDisk => f.write_str("the file changed on disk since it was read"),
            Self::Invalid(reason) | Self::Io(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for SaveError {}

/// `settings.json` as read from disk, ready to change one key at a time.
#[derive(Clone, Debug)]
pub struct SettingsFile {
    path: PathBuf,
    root: Map<String, Value>,
    settings: Settings,
    unknown: Vec<String>,
    /// The bytes read, `None` when there was no file. A save compares them with the disk.
    read: Option<Vec<u8>>,
}

impl SettingsFile {
    /// Reads the file at `path`. A missing file gives the defaults; a file that is not a JSON
    /// object, or a known key with a bad value, is an error naming the line or the key.
    pub fn load(path: &Path) -> Result<Self> {
        if let Some(legacy) = legacy_path(path) {
            match fs::symlink_metadata(&legacy) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                found => {
                    let migration = found
                        .context("checking for the legacy file")
                        .and_then(|_| Self::migrate(path, &legacy));
                    match migration {
                        Ok(file) => return Ok(file),
                        Err(error) => report_migration_error(&legacy, &error),
                    }
                }
            }
        }
        Self::load_json(path)
    }

    fn load_json(path: &Path) -> Result<Self> {
        let read = match fs::read(path) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).with_context(|| format!("reading {}", path.display()));
            }
        };
        let mut root = match &read {
            None => Map::new(),
            Some(bytes) => parse_text(bytes).with_context(|| path.display().to_string())?,
        };
        convert_old_defaults(&mut root);
        let (settings, unknown) =
            check(&root).map_err(|reason| anyhow::anyhow!("{}: {reason}", path.display()))?;
        Ok(Self {
            path: path.to_owned(),
            root,
            settings,
            unknown,
            read,
        })
    }

    fn migrate(path: &Path, legacy: &Path) -> Result<Self> {
        let _lock = lock_parent(path)?;
        let mut file = Self::load_json(path)?;
        match fs::symlink_metadata(legacy) {
            Ok(_) => {}
            // Another reader completed migration before we acquired the lock.
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(file),
            Err(error) => return Err(error).context("checking the legacy file"),
        }
        let text = fs::read_to_string(legacy).context("reading the legacy file")?;
        let archive = legacy.with_file_name(MIGRATED_FILE);
        match fs::symlink_metadata(&archive) {
            Ok(_) => anyhow::bail!("{} already exists", archive.display()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("checking the archive path"),
        }
        let mut old: toml::Table = toml::from_str(&text).context("parsing the legacy file")?;
        let mut root = file.root.clone();

        // The old status line also accepted flat keys, overridden by its table.
        if !root.contains_key("statusline") {
            let mut fields: toml::Table = old
                .iter()
                .filter(|(key, _)| is_known_key(&format!("statusline.{key}")))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            if !fields.is_empty() {
                let table = old
                    .entry("statusline".to_owned())
                    .or_insert_with(|| toml::Value::Table(toml::Table::new()));
                let table = table.as_table_mut().context("statusline must be a table")?;
                if let Some(toml::Value::Table(flat)) = fields.get_mut("default_models")
                    && let Some(toml::Value::Table(models)) = table.get_mut("default_models")
                {
                    flat.extend(std::mem::take(models));
                    *models = std::mem::take(flat);
                }
                fields.extend(std::mem::take(table));
                *table = fields;
            }
        }

        for name in ["profile", "posture", "chairs", "statusline", "on_finish"] {
            if !root.contains_key(name)
                && let Some(section) = old.remove(name)
            {
                anyhow::ensure!(section.is_table(), "{name} must be a table");
                root.insert(
                    name.to_owned(),
                    from_toml(section).with_context(|| format!("converting {name} to JSON"))?,
                );
            }
        }
        if root != file.root {
            file.save_locked(root)
                .context("copying tables to settings.json")?;
        }
        fs::rename(legacy, &archive)
            .with_context(|| format!("archiving the legacy file at {}", archive.display()))?;
        Ok(file)
    }

    /// Reads `settings.json` in the roomia config folder.
    pub fn load_default() -> Result<Self> {
        let path = path().context("HOME or XDG_CONFIG_HOME is required to find settings.json")?;
        Self::load(&path)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// Whether the file existed when it was read.
    pub fn exists(&self) -> bool {
        self.read.is_some()
    }

    /// Dotted keys the file has that this version does not read. They are kept on save.
    pub fn unknown(&self) -> &[String] {
        &self.unknown
    }

    /// The value the file itself gives a key, `None` when the default applies.
    pub fn explicit(&self, key: &str) -> Option<&Value> {
        get(&self.root, key)
    }

    /// Whether the file on disk differs from what was read.
    pub fn changed_on_disk(&self) -> Result<bool> {
        Ok(self.disk()? != self.read)
    }

    /// Save a single standing decision, keeping account ids with dots intact.
    pub fn set_approval_policy(
        &mut self,
        account: &str,
        kind: crate::call_approval::Kind,
        decision: Option<ApprovalTimeout>,
    ) -> Result<(), SaveError> {
        if account.trim().is_empty() || kind == crate::call_approval::Kind::Other {
            return Err(SaveError::Invalid(
                "expected an account and approval kind".into(),
            ));
        }
        let mut accounts = self.settings.approvals.accounts.clone();
        if let Some(decision) = decision {
            accounts
                .entry(account.to_owned())
                .or_default()
                .insert(kind.name().to_owned(), decision);
        } else if let Some(entries) = accounts.get_mut(account) {
            entries.remove(kind.name());
            if entries.is_empty() {
                accounts.remove(account);
            }
        }
        let mut root = self.root.clone();
        insert(&mut root, "approvals.accounts", serde_json::json!(accounts))
            .map_err(SaveError::Invalid)?;
        self.save(root)
    }

    /// Sets one known key and saves the file, leaving every other key as it was.
    pub fn set(&mut self, key: &str, value: Value) -> Result<(), SaveError> {
        if let Some(field) = field(key) {
            check_value(field, &value).map_err(SaveError::Invalid)?;
        } else if let Some(field) = float_field(key) {
            check_float_value(field, &value).map_err(SaveError::Invalid)?;
        } else if parse_above_key(key).is_some() {
            check_above_value(key, &value).map_err(SaveError::Invalid)?;
        } else if key == HIDDEN_ROOMS_KEY {
            check_hidden_rooms(&value).map_err(SaveError::Invalid)?;
        } else if agent_key_kind(key).is_none() {
            // A per-agent value is checked with the whole file on save.
            return Err(SaveError::Invalid(format!("no setting {key}")));
        }
        let mut root = self.root.clone();
        insert(&mut root, key, value).map_err(SaveError::Invalid)?;
        self.save(root)
    }

    /// Removes one key from the file so its default applies again, and saves.
    pub fn unset(&mut self, key: &str) -> Result<(), SaveError> {
        if field(key).is_none()
            && float_field(key).is_none()
            && parse_above_key(key).is_none()
            && agent_key_kind(key).is_none()
            && key != HIDDEN_ROOMS_KEY
        {
            return Err(SaveError::Invalid(format!("no setting {key}")));
        }
        if get(&self.root, key).is_none() {
            return Ok(());
        }
        let mut root = self.root.clone();
        remove(&mut root, key);
        self.save(root)
    }

    /// Sets or removes `model_permissions.accounts.<account>.models.<model>` and saves.
    /// Inserts directly by object key so model ids containing `.` stay intact.
    pub fn set_model_permission(
        &mut self,
        account: &str,
        model: &str,
        permission: Option<ModelPermission>,
    ) -> Result<(), SaveError> {
        self.set_permission(account, "models", model, permission)
    }

    /// Sets or removes `model_permissions.accounts.<account>.efforts.<effort>` and saves.
    pub fn set_effort_permission(
        &mut self,
        account: &str,
        effort: &str,
        permission: Option<ModelPermission>,
    ) -> Result<(), SaveError> {
        self.set_permission(account, "efforts", effort, permission)
    }

    fn set_permission(
        &mut self,
        account: &str,
        kind: &str,
        id: &str,
        permission: Option<ModelPermission>,
    ) -> Result<(), SaveError> {
        if account.trim().is_empty() || id.trim().is_empty() {
            return Err(SaveError::Invalid(format!(
                "model_permissions.accounts.{account}.{kind}.{id} must not be empty"
            )));
        }
        let mut root = self.root.clone();
        match permission {
            Some(mark) => {
                fn object_mut<'a>(
                    map: &'a mut Map<String, Value>,
                    key: &str,
                    path: &str,
                ) -> Result<&'a mut Map<String, Value>, SaveError> {
                    map.entry(key.to_owned())
                        .or_insert_with(|| Value::Object(Map::new()))
                        .as_object_mut()
                        .ok_or_else(|| {
                            SaveError::Invalid(format!("{path} must be an object ({{ ... }})"))
                        })
                }
                let perms = object_mut(&mut root, "model_permissions", "model_permissions")?;
                let accounts = object_mut(perms, "accounts", "model_permissions.accounts")?;
                let entry = object_mut(
                    accounts,
                    account,
                    &format!("model_permissions.accounts.{account}"),
                )?;
                let table = object_mut(
                    entry,
                    kind,
                    &format!("model_permissions.accounts.{account}.{kind}"),
                )?;
                table.insert(id.to_owned(), Value::String(mark.as_str().to_owned()));
                self.save(root)
            }
            None => {
                let removed = remove_permission(&mut root, account, kind, id);
                if !removed {
                    return Ok(());
                }
                self.save(root)
            }
        }
    }

    /// One of the file's sections as a TOML table, when the file has it. JSON `null` has no TOML
    /// form and is left out.
    pub fn section_toml(&self, name: &str) -> Option<toml::Table> {
        match to_toml(self.root.get(name)?)? {
            toml::Value::Table(table) => Some(table),
            _ => None,
        }
    }

    fn disk(&self) -> Result<Option<Vec<u8>>> {
        match fs::read(&self.path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).with_context(|| format!("reading {}", self.path.display())),
        }
    }

    fn save(&mut self, root: Map<String, Value>) -> Result<(), SaveError> {
        // Held from the check to the rename, so another writer cannot slip in between.
        let _lock = lock_parent(&self.path)?;
        if let Some(legacy) = legacy_path(&self.path) {
            match fs::symlink_metadata(&legacy) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Ok(_) => {
                    return Err(SaveError::Io(format!(
                        "resolve the pending migration of {} before saving settings",
                        legacy.display()
                    )));
                }
                Err(error) => {
                    return Err(SaveError::Io(format!(
                        "checking {}: {error}",
                        legacy.display()
                    )));
                }
            }
        }
        self.save_locked(root)
    }

    fn save_locked(&mut self, root: Map<String, Value>) -> Result<(), SaveError> {
        let (settings, unknown) = check(&root).map_err(SaveError::Invalid)?;
        let disk = self
            .disk()
            .map_err(|error| SaveError::Io(format!("{error:#}")))?;
        if disk != self.read {
            return Err(SaveError::ChangedOnDisk);
        }
        let mut text = serde_json::to_string_pretty(&Value::Object(root.clone()))
            .map_err(|error| SaveError::Invalid(error.to_string()))?;
        text.push('\n');
        // The written text must read back to the same settings.
        let back =
            parse_text(text.as_bytes()).map_err(|error| SaveError::Invalid(error.to_string()))?;
        if check(&back).map(|(read, _)| read).as_ref() != Ok(&settings) {
            return Err(SaveError::Invalid(
                "the saved file would not read back to the same settings".into(),
            ));
        }
        let io = |error: anyhow::Error| {
            SaveError::Io(format!("writing {}: {error:#}", self.path.display()))
        };
        atomic_write(&self.path, text.as_bytes()).map_err(io)?;
        self.root = root;
        self.settings = settings;
        self.unknown = unknown;
        self.read = Some(text.into_bytes());
        Ok(())
    }
}

/// Why a typed text is not a value of its row's kind. Each front end words it itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextError {
    Whole,
    Decimal,
    Toggle,
}

/// The value typed for a row of `kind`, as the file holds it. A list is split at commas.
pub fn parse_row_text(kind: RowKind, text: &str) -> Result<Value, TextError> {
    let text = text.trim();
    match kind {
        RowKind::Whole => text
            .parse::<u64>()
            .map(Value::from)
            .map_err(|_| TextError::Whole),
        RowKind::Decimal => text
            .parse::<f64>()
            .ok()
            .filter(|number| number.is_finite())
            .map(Value::from)
            .ok_or(TextError::Decimal),
        RowKind::List => Ok(Value::from(
            text.split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .collect::<Vec<_>>(),
        )),
        RowKind::Toggle => match text {
            "true" => Ok(Value::Bool(true)),
            "false" => Ok(Value::Bool(false)),
            _ => Err(TextError::Toggle),
        },
        RowKind::Choice(_) | RowKind::ThemeFile | RowKind::Text => Ok(Value::from(text)),
    }
}

/// The kind of a key [`SettingsFile::set`] takes.
fn key_kind(key: &str) -> Option<RowKind> {
    if let Some(field) = field(key) {
        Some(match field.kind {
            Kind::Bool => RowKind::Toggle,
            Kind::Number { .. } => RowKind::Whole,
            Kind::Choice(words) => RowKind::Choice(words),
            Kind::Text => RowKind::Text,
        })
    } else if float_field(key).is_some() {
        Some(RowKind::Decimal)
    } else if parse_above_key(key).is_some() {
        Some(RowKind::Choice(ABOVE_WORDS))
    } else if key == HIDDEN_ROOMS_KEY {
        Some(RowKind::List)
    } else {
        agent_key_kind(key)
    }
}

/// The kind of a per-agent key, `chairs.AGENT` or `statusline.default_models.AGENT`.
fn agent_key_kind(key: &str) -> Option<RowKind> {
    let (agent, kind) = if let Some(agent) = key.strip_prefix("chairs.") {
        (agent, RowKind::Whole)
    } else {
        let agent = key.strip_prefix("statusline.default_models.")?;
        (agent, RowKind::Text)
    };
    (!agent.is_empty() && !agent.contains('.')).then_some(kind)
}

/// `model_permissions.accounts.ACCOUNT.models.ID` (or `.efforts.ID`) as account, table and id.
/// The id is the rest of the key, so model ids containing `.` stay intact.
fn parse_permission_key(key: &str) -> Option<(&str, &str, &str)> {
    let rest = key.strip_prefix("model_permissions.accounts.")?;
    let (at, table) = ["models", "efforts"]
        .into_iter()
        .filter_map(|table| Some((rest.find(&format!(".{table}."))?, table)))
        .min()?;
    let account = &rest[..at];
    let id = &rest[at + table.len() + 2..];
    (!account.trim().is_empty() && !id.trim().is_empty()).then_some((account, table, id))
}

fn no_setting(key: &str) -> SaveError {
    SaveError::Invalid(format!("no setting {key}"))
}

impl SettingsFile {
    /// Marks `model` for `account` and saves. The built-in mark is stored as no key. Returns
    /// whether the file was written.
    pub fn choose_model_permission(
        &mut self,
        account: &str,
        model: &str,
        mark: ModelPermission,
    ) -> Result<bool, SaveError> {
        let builtin = builtin_model_mark(account, model).unwrap_or_default();
        let current = self
            .settings
            .model_permissions
            .get(account)
            .and_then(|entry| entry.models.get(model).copied());
        let target = (mark != builtin).then_some(mark);
        if current == target {
            return Ok(false);
        }
        self.set_model_permission(account, model, target)?;
        Ok(true)
    }

    /// The same for an effort, whose built-in mark is always `Ask`.
    pub fn choose_effort_permission(
        &mut self,
        account: &str,
        effort: &str,
        mark: ModelPermission,
    ) -> Result<bool, SaveError> {
        let current = self
            .settings
            .model_permissions
            .get(account)
            .and_then(|entry| entry.efforts.get(effort).copied());
        let target = (mark != ModelPermission::Ask).then_some(mark);
        if current == target {
            return Ok(false);
        }
        self.set_effort_permission(account, effort, target)?;
        Ok(true)
    }

    /// The value in use for `key`, as text [`SettingsFile::set_text`] reads back.
    pub fn get_text(&self, key: &str) -> Result<String, SaveError> {
        if let Some((account, table, id)) = parse_permission_key(key) {
            let mark = if table == "models" {
                self.settings.model_mark(account, id)
            } else {
                self.settings.effort_mark(account, id)
            };
            return Ok(mark.as_str().to_owned());
        }
        key_kind(key).ok_or_else(|| no_setting(key))?;
        Ok(match self.settings.value(key) {
            // An agent without its own `above_default` entry asks.
            None if parse_above_key(key).is_some() => "ask".to_owned(),
            None | Some(Value::Null) => String::new(),
            Some(Value::String(text)) => text,
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", "),
            Some(other) => other.to_string(),
        })
    }

    /// Sets `key` from typed text and saves, with the checks of the Settings window.
    pub fn set_text(&mut self, key: &str, text: &str) -> Result<(), SaveError> {
        if let Some((account, table, id)) = parse_permission_key(key) {
            let mark = ModelPermission::ALL
                .into_iter()
                .find(|mark| mark.as_str() == text.trim())
                .ok_or_else(|| {
                    SaveError::Invalid(format!("{key} must be one of blocked, ask, direct"))
                })?;
            if table == "models" {
                self.choose_model_permission(account, id, mark)?;
            } else {
                self.choose_effort_permission(account, id, mark)?;
            }
            return Ok(());
        }
        let kind = key_kind(key).ok_or_else(|| no_setting(key))?;
        let value = parse_row_text(kind, text).map_err(|error| {
            let wanted = match error {
                TextError::Whole => "a whole number",
                TextError::Decimal => "a number",
                TextError::Toggle => "true or false",
            };
            SaveError::Invalid(format!("{key} must be {wanted}"))
        })?;
        self.set(key, value)
    }

    /// Removes `key`, a mark included, so its default applies again, and saves.
    pub fn unset_key(&mut self, key: &str) -> Result<(), SaveError> {
        match parse_permission_key(key) {
            Some((account, "models", id)) => self.set_model_permission(account, id, None),
            Some((account, _, id)) => self.set_effort_permission(account, id, None),
            None => self.unset(key),
        }
    }
}

fn legacy_path(path: &Path) -> Option<PathBuf> {
    (path.file_name()? == FILE_NAME).then(|| path.with_file_name(LEGACY_FILE))
}

fn report_migration_error(legacy: &Path, error: &anyhow::Error) {
    static REPORTED: LazyLock<Mutex<HashSet<PathBuf>>> =
        LazyLock::new(|| Mutex::new(HashSet::new()));
    if REPORTED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(legacy.to_owned())
    {
        eprintln!("roomia: could not migrate {}: {error:#}", legacy.display());
    }
}

/// Creates the folder holding `path` and locks it, so the changed-on-disk check and the write
/// of a settings file happen as one step for every roomia writer. Released when dropped.
pub(crate) fn lock_parent(path: &Path) -> Result<fs::File, SaveError> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let io = |error: io::Error| SaveError::Io(format!("locking {}: {error}", parent.display()));
    fs::create_dir_all(parent).map_err(io)?;
    let lock = roomia_platform::fs::open_dir_lock(parent).map_err(io)?;
    lock.lock_file().map_err(io)?;
    Ok(lock)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::test_support::*;
    use super::*;

    #[test]
    fn a_missing_file_gives_the_defaults_and_a_save_creates_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("roomia").join(FILE_NAME);
        let mut file = SettingsFile::load(&path).unwrap();
        assert!(!file.exists());
        assert_eq!(file.settings(), &Settings::default());
        assert!(file.unknown().is_empty());
        file.set("poll.room_ms", json!(500)).unwrap();
        assert_eq!(file.settings().poll.room_ms, 500);
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text, "{\n  \"poll\": {\n    \"room_ms\": 500\n  }\n}\n");
        assert_eq!(
            SettingsFile::load(&path).unwrap().settings(),
            file.settings()
        );
    }

    #[test]
    fn migrates_all_legacy_tables_once_and_preserves_unknown_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let legacy = dir.path().join(LEGACY_FILE);
        let archive = dir.path().join(MIGRATED_FILE);
        let original = r#"
keep_minutes = 8.5
keep_prompts = 9
default_models = { codex = "gpt", claude = "haiku" }

[profile]
default = "mine"
future = { nested = ["kept", "also kept"] }
[posture]
tight_used = 70.5
[chairs]
codex = 2
[statusline]
keep_prompts = 3
[statusline.default_models]
claude = "sonnet"
[on_finish]
report = false
"#;
        fs::write(&legacy, original).unwrap();

        let mut file = SettingsFile::load(&path).unwrap();
        let settings = file.settings();
        assert_eq!(settings.profile.default, "mine");
        assert_eq!(settings.posture.tight_used, 70.5);
        assert_eq!(settings.chairs["codex"], 2);
        assert_eq!(settings.statusline.keep_prompts, 3);
        assert_eq!(settings.statusline.keep_minutes, 8.5);
        assert_eq!(settings.statusline.default_models["claude"], "sonnet");
        assert_eq!(settings.statusline.default_models["codex"], "gpt");
        assert!(!settings.on_finish.report);
        assert_eq!(file.unknown(), ["profile.future"]);
        assert_eq!(fs::read_to_string(&archive).unwrap(), original);
        assert!(!legacy.exists());

        file.unset("profile.default").unwrap();
        let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            saved["profile"]["future"],
            json!({"nested": ["kept", "also kept"]})
        );
        assert!(
            SettingsFile::load(&path)
                .unwrap()
                .explicit("profile.default")
                .is_none()
        );
        assert_eq!(fs::read_to_string(archive).unwrap(), original);
    }

    #[test]
    fn migration_keeps_an_existing_json_table_in_full() {
        let (dir, path) = file(r#"{"chairs":{"codex":4},"profile":{},"future":{"keep":true}}"#);
        let legacy = dir.path().join(LEGACY_FILE);
        fs::write(
            &legacy,
            "[chairs]\ncodex = 2\nclaude = 3\n[profile]\ndefault = 'legacy'\n[on_finish]\nreport = false\n",
        )
        .unwrap();

        let settings = SettingsFile::load(&path).unwrap();
        assert_eq!(
            settings.settings().chairs,
            BTreeMap::from([("codex".to_owned(), 4)])
        );
        assert!(settings.explicit("profile.default").is_none());
        assert!(!settings.settings().on_finish.report);
        assert_eq!(settings.explicit("future.keep"), Some(&json!(true)));
        assert!(!legacy.exists());
        assert!(dir.path().join(MIGRATED_FILE).is_file());
    }

    #[test]
    fn failed_migration_leaves_both_files_untouched() {
        for original in ["[profile\n", "[profile]\ndefault = '../invalid'\n"] {
            let json = r#"{"future":{"keep":true}}"#;
            let (dir, path) = file(json);
            let legacy = dir.path().join(LEGACY_FILE);
            fs::write(&legacy, original).unwrap();

            let mut settings = SettingsFile::load(&path).unwrap();
            assert!(settings.explicit("profile.default").is_none());
            assert!(settings.set("profile.default", json!("mine")).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), json);
            assert_eq!(fs::read_to_string(&legacy).unwrap(), original);
            assert!(!dir.path().join(MIGRATED_FILE).exists());
        }
    }

    #[test]
    fn migration_preserves_an_existing_archive() {
        let json = r#"{"future":true}"#;
        let (dir, path) = file(json);
        let legacy = dir.path().join(LEGACY_FILE);
        let archive = dir.path().join(MIGRATED_FILE);
        fs::write(&legacy, "[chairs]\ncodex = 2\n").unwrap();
        fs::write(&archive, "# earlier archive\n").unwrap();

        assert!(
            SettingsFile::load(&path)
                .unwrap()
                .settings()
                .chairs
                .is_empty()
        );
        assert_eq!(fs::read_to_string(path).unwrap(), json);
        assert_eq!(fs::read_to_string(legacy).unwrap(), "[chairs]\ncodex = 2\n");
        assert_eq!(fs::read_to_string(archive).unwrap(), "# earlier archive\n");
    }

    #[test]
    fn unknown_keys_are_listed_and_kept_on_save() {
        let (_dir, path) = file(
            r#"{"future": {"a": 1}, "poll": {"room_ms": 1500, "later_ms": 4},
                "posture": {"mode": "auto"}, "close": {"confirm_running": false}}"#,
        );
        let mut file = SettingsFile::load(&path).unwrap();
        assert_eq!(file.unknown(), ["future", "poll.later_ms"]);
        assert_eq!(file.settings().poll.room_ms, 1500);
        assert!(!file.settings().close.confirm_running);
        assert_eq!(file.settings().poll.jobs_ms, Poll::default().jobs_ms);
        file.set("quota.error_visible_s", json!(10)).unwrap();
        let back: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(back["future"], json!({"a": 1}));
        assert_eq!(back["poll"], json!({"room_ms": 1500, "later_ms": 4}));
        assert_eq!(back["posture"], json!({"mode": "auto"}));
        assert_eq!(back["quota"], json!({"error_visible_s": 10}));
        assert_eq!(back["close"], json!({"confirm_running": false}));
    }

    #[test]
    fn an_edit_made_on_disk_after_the_read_is_not_overwritten() {
        let (_dir, path) = file("{\"poll\": {\"room_ms\": 1500}}\n");
        let mut file = SettingsFile::load(&path).unwrap();
        assert!(!file.changed_on_disk().unwrap());
        fs::write(&path, "{\"poll\": {\"room_ms\": 2500}}\n").unwrap();
        assert!(file.changed_on_disk().unwrap());
        assert_eq!(
            file.set("poll.jobs_ms", json!(3000)),
            Err(SaveError::ChangedOnDisk)
        );
        assert_eq!(file.unset("poll.room_ms"), Err(SaveError::ChangedOnDisk));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "{\"poll\": {\"room_ms\": 2500}}\n"
        );
        // Keep mine: read again, then set the key on top of the other edit.
        let mut file = SettingsFile::load(&path).unwrap();
        file.set("poll.jobs_ms", json!(3000)).unwrap();
        let settings = SettingsFile::load(&path).unwrap().settings().clone();
        assert_eq!((settings.poll.room_ms, settings.poll.jobs_ms), (2500, 3000));
        // A file created after a read of no file counts as a change too.
        let dir = tempfile::tempdir().unwrap();
        let fresh = dir.path().join(FILE_NAME);
        let mut empty = SettingsFile::load(&fresh).unwrap();
        fs::write(&fresh, "{}").unwrap();
        assert_eq!(
            empty.set("poll.room_ms", json!(500)),
            Err(SaveError::ChangedOnDisk)
        );
    }

    #[test]
    fn unset_drops_the_key_and_empty_tables() {
        let (_dir, path) = file("{\"poll\": {\"room_ms\": 1500}, \"roomia_binary\": \"/x\"}");
        let mut file = SettingsFile::load(&path).unwrap();
        assert_eq!(file.explicit("roomia_binary"), Some(&json!("/x")));
        file.unset("poll.room_ms").unwrap();
        assert_eq!(file.explicit("poll.room_ms"), None);
        assert_eq!(file.settings().poll.room_ms, 1000);
        let back: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(back, json!({"roomia_binary": "/x"}));
    }

    #[test]
    fn typed_text_sets_reads_and_unsets_keys_and_marks() {
        let (_dir, path) = file("{}");
        let mut settings = SettingsFile::load(&path).unwrap();
        let mark = "model_permissions.accounts.codex.models.gpt-6.3-astra";
        for (key, text) in [("poll.room_ms", "2000"), (mark, "blocked")] {
            settings.set_text(key, text).unwrap();
            assert_eq!(settings.get_text(key).unwrap(), text, "{key}");
        }
        assert!(settings.set_text("poll.room_ms", "soon").is_err());
        assert!(settings.set_text("startup.tab", "nowhere").is_err());
        assert!(settings.set_text(mark, "always").is_err());
        assert!(settings.set_text("no.such", "1").is_err());
        settings.unset_key("poll.room_ms").unwrap();
        // The built-in mark is stored as no key.
        settings.set_text(mark, "direct").unwrap();
        assert!(settings.settings().model_permissions.is_empty());
        assert_eq!(settings.get_text("poll.room_ms").unwrap(), "1000");
        assert_eq!(fs::read_to_string(&path).unwrap().trim(), "{}");
    }

    #[test]
    fn hidden_rooms_are_a_list_of_ids_kept_beside_the_other_sidebar_keys() {
        let (_dir, path) = file(r#"{"sidebar": {"show_missing": true}}"#);
        let mut settings = SettingsFile::load(&path).unwrap();
        assert!(settings.settings().sidebar.hidden_rooms.is_empty());
        settings
            .set(HIDDEN_ROOMS_KEY, json!(["id-a", "/w/b/.roomia"]))
            .unwrap();
        let again = SettingsFile::load(&path).unwrap();
        assert_eq!(
            again.settings().sidebar.hidden_rooms,
            ["id-a", "/w/b/.roomia"]
        );
        assert!(again.settings().sidebar.show_missing);
        assert!(again.unknown().is_empty());
        assert!(settings.set(HIDDEN_ROOMS_KEY, json!("id-a")).is_err());
        assert!(settings.set(HIDDEN_ROOMS_KEY, json!([1])).is_err());
        settings.unset(HIDDEN_ROOMS_KEY).unwrap();
        assert!(settings.settings().sidebar.hidden_rooms.is_empty());
        let (_other, bad) = file(r#"{"sidebar": {"hidden_rooms": {"a": 1}}}"#);
        assert!(SettingsFile::load(&bad).is_err());
    }

    #[test]
    fn approval_policies_are_scoped_to_account_and_kind() {
        use crate::call_approval::Kind;
        let (_dir, path) = file(r#"{"approvals":{"role":"allow"}}"#);
        let mut file = SettingsFile::load(&path).unwrap();
        file.set_approval_policy("a.b", Kind::Caps, Some(ApprovalTimeout::Allow))
            .unwrap();
        file.set_approval_policy("a.b", Kind::Role, Some(ApprovalTimeout::Deny))
            .unwrap();
        let mut file = SettingsFile::load(&path).unwrap();
        let approvals = &file.settings().approvals;
        assert_eq!(
            approvals.policy("a.b", Kind::Caps),
            Some(ApprovalTimeout::Allow)
        );
        assert_eq!(
            approvals.policy("a.b", Kind::Role),
            Some(ApprovalTimeout::Deny)
        );
        assert_eq!(approvals.policy("a.b", Kind::QuotaAsk), None);
        assert_eq!(approvals.policy("a", Kind::Caps), None);
        assert_eq!(approvals.timeout(Kind::Role), ApprovalTimeout::Deny);
        file.set_approval_policy("a.b", Kind::Caps, None).unwrap();
        assert_eq!(file.settings().approvals.policy("a.b", Kind::Caps), None);
    }

    #[test]
    fn config_sections_parse_into_typed_settings_and_come_back_as_toml() {
        let (_dir, path) = file(
            r#"{"profile": {"default": "mine"},
                "posture": {"mode": "auto", "tight_used": 70.5, "leader": null},
                "chairs": {"claude": 2},
                "statusline": {"keep_prompts": 3, "keep_minutes": 8.5, "icons": "text",
                    "default_models": {"claude": "sonnet"}},
                "on_finish": {"report": false, "leave_after": 4.5, "verbosity": "short"}}"#,
        );
        let file = SettingsFile::load(&path).unwrap();
        assert!(file.unknown().is_empty());
        assert_eq!(file.settings().profile.default, "mine");
        assert_eq!(file.settings().posture.tight_used, 70.5);
        assert!(file.settings().posture.leader.is_empty());
        assert_eq!(file.settings().chairs.get("claude"), Some(&2));
        assert_eq!(file.settings().statusline.keep_prompts, 3);
        assert_eq!(file.settings().statusline.keep_minutes, 8.5);
        assert_eq!(file.settings().statusline.icons, "text");
        assert_eq!(file.settings().on_finish.verbosity, "short");
        assert_eq!(OnFinishSettings::default().verbosity, "normal");
        assert_eq!(
            file.settings()
                .statusline
                .default_models
                .get("claude")
                .map(String::as_str),
            Some("sonnet")
        );
        assert!(!file.settings().on_finish.report);
        assert_eq!(file.settings().on_finish.leave_after, 4.5);
        let posture = file.section_toml("posture").unwrap();
        assert_eq!(posture["mode"].as_str(), Some("auto"));
        assert_eq!(posture["tight_used"].as_float(), Some(70.5));
        assert!(!posture.contains_key("leader"));
        assert!(file.section_toml("statusline").is_some());
    }

    #[test]
    fn model_and_effort_permissions_save_preserve_dots_unknowns_and_refuse_stale() {
        let (_dir, path) = file(r#"{"future": {"keep": 1}}"#);
        let mut file = SettingsFile::load(&path).unwrap();
        file.set_model_permission("codex", "gpt-6.3-astra", Some(ModelPermission::Ask))
            .unwrap();
        file.set_model_permission(
            "opencode",
            "opencode/big-pickle",
            Some(ModelPermission::Direct),
        )
        .unwrap();
        file.set_effort_permission("codex", "max", Some(ModelPermission::Blocked))
            .unwrap();
        let reloaded = SettingsFile::load(&path).unwrap();
        assert_eq!(
            reloaded.settings().model_mark("codex", "gpt-6.3-astra"),
            ModelPermission::Ask
        );
        assert_eq!(
            reloaded
                .settings()
                .model_mark("opencode", "opencode/big-pickle"),
            ModelPermission::Direct
        );
        assert_eq!(
            reloaded.settings().effort_mark("codex", "max"),
            ModelPermission::Blocked
        );
        assert_eq!(reloaded.explicit("future.keep"), Some(&json!(1)));

        // Stale edit is refused.
        let mut stale = reloaded.clone();
        file.set_model_permission("codex", "gpt-6.3-astra", None)
            .unwrap();
        assert_eq!(
            stale.set_effort_permission("codex", "high", Some(ModelPermission::Direct)),
            Err(SaveError::ChangedOnDisk)
        );

        // Removing the remaining marks cleans up empty tables cleanly.
        file.set_model_permission("opencode", "opencode/big-pickle", None)
            .unwrap();
        file.set_effort_permission("codex", "max", None).unwrap();
        let back: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(back, json!({"future": {"keep": 1}}));
    }
}
