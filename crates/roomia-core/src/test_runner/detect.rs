use super::*;

/// A `test_command` from a user or room language file that the room has not approved. It is
/// shown and stored under `[languages.proposed]`, never run.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Proposal {
    pub folder: PathBuf,
    pub language: String,
    pub command: String,
}

/// What [`detect_with`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Detection {
    /// One command per folder, usable as `[tests]` entries.
    pub commands: Vec<(PathBuf, String)>,
    pub proposals: Vec<Proposal>,
}

/// Markers checked after every language spec, for build tools that have no spec yet.
const OTHER_MARKERS: &[(&str, &str)] = &[
    ("pyproject.toml", "python -m pytest"),
    ("go.mod", "go test ./..."),
    ("Makefile", "make test"),
];

/// Detect test commands from marker files at the workspace root and up to two levels below it,
/// with the built-in language specs only.
pub fn detect(workspace: &Path) -> Vec<(PathBuf, String)> {
    detect_with(workspace, &LanguageSet::built_in(), &BTreeMap::new()).commands
}

/// Detect test commands with `langs`. Each folder gets at most one command: the specs' markers
/// are tried in [`LanguageSet::specs`] order (built-in `rust` then `typescript`, then other ids
/// alphabetically), then [`OTHER_MARKERS`]. A spec's command is used when it is trusted or
/// `approved` holds that exact command for its language; otherwise it becomes a [`Proposal`]
/// and the search goes on. Hidden folders, `target`, `node_modules` and every spec's
/// `ignore_dirs` are skipped.
pub fn detect_with(
    workspace: &Path,
    langs: &LanguageSet,
    approved: &BTreeMap<String, String>,
) -> Detection {
    let mut out = Detection::default();
    walk(workspace, workspace, 0, langs, approved, &mut out);
    out.commands.sort();
    out.proposals.sort();
    out.proposals.dedup();
    out
}

/// Renders the detected commands and optionally adds them to `room.toml`. Unapproved commands
/// from language files are listed as comments and, with `write`, stored as proposals.
pub fn detect_config(room: &Room, write: bool) -> Result<String> {
    let langs = LanguageSet::load(Some(room.path()));
    let approved = languages::approved(room.path())?;
    let Detection {
        commands: detected,
        proposals,
    } = detect_with(&room.workspace(), &langs, &approved);
    let mut proposal = DocumentMut::new();
    proposal["tests"] = Item::Table(Table::new());
    add_detected(&mut proposal, &detected)?;
    let mut text = proposal.to_string();
    for item in &proposals {
        let folder = if item.folder.as_os_str().is_empty() {
            "the workspace root".to_owned()
        } else {
            item.folder.display().to_string()
        };
        text.push_str(&format!(
            "# Not approved: the {} language file proposes `{}` for {folder}. Approve it once \
             with `roomia languages approve {}`.\n",
            item.language, item.command, item.language
        ));
    }
    if write && !proposals.is_empty() {
        let stored: BTreeMap<String, String> = proposals
            .iter()
            .map(|item| (item.language.clone(), item.command.clone()))
            .collect();
        languages::propose(room.path(), &stored)?;
    }
    if write && !detected.is_empty() {
        let lock = roomia_platform::fs::open_dir_lock(room.path())?;
        lock.lock_file()?;
        let path = room.path().join("room.toml");
        let original = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(error.into()),
        };
        let mut config = original
            .parse::<DocumentMut>()
            .context("invalid room.toml")?;
        add_detected(&mut config, &detected)?;
        let updated = config.to_string();
        if updated != original {
            atomic_write(&path, updated.as_bytes())?;
        }
    }
    Ok(text)
}

fn add_detected(config: &mut DocumentMut, detected: &[(PathBuf, String)]) -> Result<()> {
    let tests = config
        .entry("tests")
        .or_insert(Item::Table(Table::new()))
        .as_table_like_mut()
        .context("tests must be a table")?;
    for (folder, command) in detected {
        if folder.as_os_str().is_empty() {
            add_suggestion(tests, "command", command);
        } else {
            let key = folder.to_str().context("test folder must be UTF-8")?;
            let folders = tests
                .entry("folders")
                .or_insert(Item::Table(Table::new()))
                .as_table_like_mut()
                .context("tests.folders must be a table")?;
            add_suggestion(folders, key, command);
        }
    }
    Ok(())
}

fn add_suggestion(table: &mut dyn TableLike, key: &str, command: &str) {
    let entry = table.entry(key).or_insert_with(|| value(command));
    if entry.as_str().is_some_and(|cmd| cmd.trim().is_empty()) {
        *entry = value(command);
    }
}

fn walk(
    workspace: &Path,
    dir: &Path,
    depth: usize,
    langs: &LanguageSet,
    approved: &BTreeMap<String, String>,
    out: &mut Detection,
) {
    let folder = dir.strip_prefix(workspace).unwrap_or(dir).to_path_buf();
    if let Some(command) = marker_command(dir, &folder, langs, approved, &mut out.proposals) {
        out.commands.push((folder, command));
    }
    if depth >= 2 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<PathBuf> = entries
        .flatten()
        .filter_map(|entry| {
            let file_type = entry.file_type().ok()?;
            if !file_type.is_dir() {
                return None;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.')
                || matches!(name.as_ref(), "target" | "node_modules")
                || langs.ignores_dir(&name)
            {
                return None;
            }
            Some(entry.path())
        })
        .collect();
    children.sort();
    for child in children {
        walk(workspace, &child, depth + 1, langs, approved, out);
    }
}

/// The command for `dir`: the first spec (in gate order) with a `test_command` and a marker
/// present here whose command may run, else the first of [`OTHER_MARKERS`]. Unapproved spec
/// commands are pushed to `proposals`.
fn marker_command(
    dir: &Path,
    folder: &Path,
    langs: &LanguageSet,
    approved: &BTreeMap<String, String>,
    proposals: &mut Vec<Proposal>,
) -> Option<String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return None;
    };
    let mut names: Vec<String> = entries
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let present = |marker: &str| -> Option<String> {
        names
            .iter()
            .find(|name| marker_matches(marker, name) && marker_counts(dir, name))
            .cloned()
    };

    for spec in langs.specs() {
        let Some(command) = spec.test_command.as_deref() else {
            continue;
        };
        let Some(found) = spec.test_markers.iter().find_map(|marker| present(marker)) else {
            continue;
        };
        match langs.command_trust(spec, approved) {
            Some(CommandTrust::Trusted | CommandTrust::Approved) => {
                return Some(refine_command(dir, &found, command));
            }
            Some(CommandTrust::Proposed) => proposals.push(Proposal {
                folder: folder.to_owned(),
                language: spec.id.clone(),
                command: command.to_owned(),
            }),
            None => {}
        }
    }
    OTHER_MARKERS
        .iter()
        .find(|(marker, _)| present(marker).is_some())
        .map(|(_, command)| (*command).to_owned())
}

/// A marker is a file or folder name, or a glob such as `jest.config.*`.
fn marker_matches(marker: &str, name: &str) -> bool {
    if marker.contains(['*', '?', '[']) {
        gix_glob::Pattern::from_bytes(marker.as_bytes()).is_some_and(|glob| {
            glob.matches(
                bstr::BStr::new(name.as_bytes()),
                gix_glob::wildmatch::Mode::NO_MATCH_SLASH_LITERAL,
            )
        })
    } else {
        marker == name
    }
}

/// Two marker names are read, not just found: a `package.json` counts only with a `test`
/// script and a `Makefile` only with a `test` target.
fn marker_counts(dir: &Path, name: &str) -> bool {
    match name {
        "package.json" => {
            fs::read_to_string(dir.join(name)).is_ok_and(|text| package_has_test(&text))
        }
        "Makefile" => fs::read_to_string(dir.join(name)).is_ok_and(|text| makefile_has_test(&text)),
        _ => true,
    }
}

/// `cargo check && cargo test` found through a `Cargo.toml` with a `[workspace]` table becomes
/// `cargo check --workspace && cargo test --workspace`.
fn refine_command(dir: &Path, marker: &str, command: &str) -> String {
    if marker == "Cargo.toml"
        && command == "cargo check && cargo test"
        && fs::read_to_string(dir.join(marker)).is_ok_and(|text| cargo_workspace(&text))
    {
        return "cargo check --workspace && cargo test --workspace".to_owned();
    }
    // Backward compatibility: refine the old `cargo test` command if it appears.
    if marker == "Cargo.toml"
        && command == "cargo test"
        && fs::read_to_string(dir.join(marker)).is_ok_and(|text| cargo_workspace(&text))
    {
        return "cargo test --workspace".to_owned();
    }
    command.to_owned()
}

pub(super) fn cargo_workspace(text: &str) -> bool {
    toml::from_str::<toml::Value>(text)
        .ok()
        .and_then(|value| value.get("workspace").cloned())
        .is_some()
}

/// The folder cargo's relative paths start at for a command run in `folder`: the root of the
/// Cargo workspace around it, relative to `checkout`. `folder` itself when no workspace holds it,
/// or the one above excludes it.
pub(crate) fn cargo_root(checkout: &Path, folder: &Path) -> PathBuf {
    let folder = normalize(folder);
    let holds = |dir: &&Path| {
        let Ok(text) = fs::read_to_string(checkout.join(dir).join("Cargo.toml")) else {
            return false;
        };
        let excluded = toml::from_str::<toml::Value>(&text)
            .ok()
            .and_then(|value| value.get("workspace")?.get("exclude")?.as_array().cloned())
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.as_str().map(|entry| normalize(Path::new(entry))))
            .any(|entry| {
                folder
                    .strip_prefix(dir)
                    .is_ok_and(|inside| inside.starts_with(entry))
            });
        cargo_workspace(&text) && !excluded
    };
    folder
        .ancestors()
        .find(holds)
        .unwrap_or(&folder)
        .to_path_buf()
}

fn package_has_test(text: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|value| {
            value
                .get("scripts")?
                .get("test")?
                .as_str()
                .map(str::to_owned)
        })
        .is_some_and(|script| !script.trim().is_empty())
}

fn makefile_has_test(text: &str) -> bool {
    text.lines().any(|line| {
        if line.starts_with('\t') {
            return false;
        }
        let line = line.trim_start_matches(' ');
        let Some(rest) = line.strip_prefix("test") else {
            return false;
        };
        rest.trim_start().starts_with(':')
    })
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;

    #[test]
    fn cargo_paths_start_at_the_workspace_around_the_folder() -> Result<()> {
        let dir = fake_workspace(&[("base", &[])])?;
        fs::create_dir_all(dir.path().join("app/gui"))?;
        let root = |folder: &str| cargo_root(dir.path(), Path::new(folder));
        assert_eq!(root(""), PathBuf::new());
        assert_eq!(root("crates/base"), PathBuf::new());
        // `app` is excluded from the root workspace and holds its own.
        assert_eq!(root("app"), PathBuf::from("app"));
        assert_eq!(root("app/gui"), PathBuf::from("app"));
        // Excluded and without a workspace of its own.
        fs::write(dir.path().join("app/Cargo.toml"), "[package]\n")?;
        assert_eq!(root("app"), PathBuf::from("app"));
        Ok(())
    }

    #[test]
    fn detect_finds_all_markers_up_to_two_levels() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();

        fs::write(root.join("Cargo.toml"), "[workspace]\nmembers = []\n")?;
        fs::create_dir_all(root.join("plain"))?;
        fs::write(
            root.join("plain/Cargo.toml"),
            "[package]\nname = \"plain\"\n",
        )?;
        fs::create_dir_all(root.join("node"))?;
        fs::write(
            root.join("node/package.json"),
            r#"{"scripts": {"test": "vitest"}}"#,
        )?;
        fs::create_dir_all(root.join("node/no-test"))?;
        fs::write(
            root.join("node/no-test/package.json"),
            r#"{"scripts": {"build": "tsc"}}"#,
        )?;
        fs::create_dir_all(root.join("python"))?;
        fs::write(root.join("python/pyproject.toml"), "[project]\n")?;
        fs::create_dir_all(root.join("golang"))?;
        fs::write(root.join("golang/go.mod"), "module example.com/x\n")?;
        fs::create_dir_all(root.join("make"))?;
        fs::write(root.join("make/Makefile"), "test:\n\techo test\n")?;
        fs::create_dir_all(root.join("make/no-test"))?;
        fs::write(root.join("make/no-test/Makefile"), "build:\n\techo build\n")?;
        fs::create_dir_all(root.join("deep/nested"))?;
        fs::write(root.join("deep/nested/pyproject.toml"), "[project]\n")?;
        fs::create_dir_all(root.join("too/deep/nested"))?;
        fs::write(
            root.join("too/deep/nested/go.mod"),
            "module example.com/y\n",
        )?;

        let found = detect(root);
        assert_eq!(
            detected(&found, ""),
            Some("cargo check --workspace && cargo test --workspace")
        );
        assert_eq!(detected(&found, "plain"), Some("cargo check && cargo test"));
        assert_eq!(detected(&found, "node"), Some("npm test"));
        assert_eq!(detected(&found, "node/no-test"), None);
        assert_eq!(detected(&found, "python"), Some("python -m pytest"));
        assert_eq!(detected(&found, "golang"), Some("go test ./..."));
        assert_eq!(detected(&found, "make"), Some("make test"));
        assert_eq!(detected(&found, "make/no-test"), None);
        assert_eq!(detected(&found, "deep/nested"), Some("python -m pytest"));
        assert_eq!(detected(&found, "too/deep/nested"), None);
        Ok(())
    }

    #[test]
    fn language_file_commands_wait_for_one_approval_per_room() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let workspace = dir.path().join("project");
        let room = dir.path().join("room");
        fs::create_dir_all(room.join("languages"))?;
        fs::write(workspace_file(&workspace, "Cargo.toml")?, "[workspace]\n")?;
        fs::write(
            workspace_file(&workspace, "web/package.json")?,
            r#"{"scripts":{"test":"vitest"}}"#,
        )?;
        fs::write(
            workspace_file(&workspace, "py/pyproject.toml")?,
            "[project]\n",
        )?;
        fs::write(workspace_file(&workspace, "cs/App.csproj")?, "<Project/>\n")?;
        // Skipped through the python spec's ignore_dirs.
        fs::write(workspace_file(&workspace, "venv/pyproject.toml")?, "")?;
        fs::write(
            room.join("languages/python.toml"),
            "name = \"Python\"\nextensions = [\"py\"]\nignore_dirs = [\"venv\"]\n\
             test_markers = [\"pyproject.toml\"]\ntest_command = \"uv run pytest\"\n",
        )?;
        fs::write(
            room.join("languages/csharp.toml"),
            "name = \"C#\"\nextensions = [\"cs\"]\ntest_markers = [\"*.csproj\"]\n\
             test_command = \"dotnet test --nologo\"\n",
        )?;
        let langs = LanguageSet::from_dirs(None, Some(&room));
        assert_eq!(langs.invalid(), &[]);

        // Not approved: python falls back to the old pyproject command, C# has none.
        let found = detect_with(&workspace, &langs, &BTreeMap::new());
        assert_eq!(
            detected(&found.commands, ""),
            Some("cargo check --workspace && cargo test --workspace")
        );
        assert_eq!(detected(&found.commands, "web"), Some("npm test"));
        assert_eq!(detected(&found.commands, "py"), Some("python -m pytest"));
        assert_eq!(detected(&found.commands, "cs"), None);
        assert_eq!(detected(&found.commands, "venv"), None);
        assert_eq!(
            found.proposals,
            vec![
                Proposal {
                    folder: "cs".into(),
                    language: "csharp".into(),
                    command: "dotnet test --nologo".into()
                },
                Proposal {
                    folder: "py".into(),
                    language: "python".into(),
                    command: "uv run pytest".into()
                },
            ]
        );

        // Approved once in room.toml: each folder gets its language's command.
        languages::approve(&room, "python", "uv run pytest")?;
        languages::approve(&room, "csharp", "dotnet test --nologo")?;
        let found = detect_with(&workspace, &langs, &languages::approved(&room)?);
        assert_eq!(detected(&found.commands, "py"), Some("uv run pytest"));
        assert_eq!(
            detected(&found.commands, "cs"),
            Some("dotnet test --nologo")
        );
        assert_eq!(detected(&found.commands, "web"), Some("npm test"));
        assert!(found.proposals.is_empty());

        // A room override of a built-in with a new command is a proposal too.
        fs::write(
            room.join("languages/typescript.toml"),
            "name = \"TypeScript\"\nextensions = [\"ts\"]\ntest_markers = [\"package.json\"]\n\
             test_command = \"pnpm test\"\n",
        )?;
        let langs = LanguageSet::from_dirs(None, Some(&room));
        let found = detect_with(&workspace, &langs, &languages::approved(&room)?);
        // The proposal waits for approval; meanwhile the built-in javascript spec shares the
        // `package.json` marker and keeps the folder on its trusted `npm test`.
        assert_eq!(detected(&found.commands, "web"), Some("npm test"));
        assert!(found.proposals.iter().any(|p| p.language == "typescript"
            && p.command == "pnpm test"
            && p.folder == Path::new("web")));
        Ok(())
    }

    fn workspace_file(root: &Path, rel: &str) -> std::io::Result<PathBuf> {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap_or(root))?;
        Ok(path)
    }
}
