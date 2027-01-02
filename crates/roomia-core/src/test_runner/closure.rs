use super::*;

/// The arguments of one `cargo test` step that decide what it tests.
#[derive(Default)]
pub(super) struct CargoTest {
    /// Feature, profile and target flags, which change the code under test.
    mode: BTreeSet<(String, String)>,
    packages: Vec<String>,
    workspace: bool,
}

/// Shell operators and expansions that change what a step runs beyond a single plain command.
const SHELL_OPERATORS: &[char] = &['\n', '\r', ';', '|', '&', '<', '>', '(', ')', '`', '$'];

pub(super) fn has_shell_operator(step: &str) -> bool {
    step.contains(SHELL_OPERATORS) || step.split_whitespace().any(|word| word.starts_with('#'))
}

/// Parse a `cargo test` step. `None` for another subcommand or any argument not known here,
/// such as a test filter, `--lib` or anything after `--`.
pub(super) fn cargo_test_step(step: &str) -> Option<CargoTest> {
    if has_shell_operator(step) {
        return None;
    }
    let mut words = step.split_whitespace();
    if words.next() != Some("cargo") || words.next() != Some("test") {
        return None;
    }
    let mut out = CargoTest::default();
    while let Some(word) = words.next() {
        let (flag, inline) = match word.split_once('=') {
            Some((flag, value)) => (flag, Some(value)),
            None => (word, None),
        };
        let mut value = || {
            inline
                .or_else(|| words.next())
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
        };
        match flag {
            "--workspace" | "--all" if inline.is_none() => out.workspace = true,
            "-p" | "--package" => out.packages.push(value()?),
            "--locked" | "--offline" | "--frozen" | "--no-fail-fast" | "-q" | "--quiet"
                if inline.is_none() => {}
            "-j" | "--jobs" => {
                let jobs = value()?;
                if !jobs.bytes().all(|b| b.is_ascii_digit())
                    || jobs.parse::<usize>().ok().is_none_or(|n| n == 0)
                {
                    return None;
                }
            }
            "-r" | "--release" if inline.is_none() => {
                out.mode.insert(("--release".into(), String::new()));
            }
            "--all-features" | "--no-default-features" if inline.is_none() => {
                out.mode.insert((flag.into(), String::new()));
            }
            "-F" | "--features" => {
                out.mode.insert(("--features".into(), value()?));
            }
            "--profile" | "--target" => {
                out.mode.insert((flag.into(), value()?));
            }
            _ => return None,
        }
    }
    Some(out)
}

/// Drop each folder command that the planned root command already runs: the folder is a member of
/// the root Cargo workspace and its command is a `cargo test` with the same feature, profile and
/// target flags as the root `cargo test --workspace`. Anything not understood is kept.
/// Returns what it dropped, so the test result can say so.
pub(super) fn drop_covered(
    cmds: &mut Vec<TestCmd>,
    command: &str,
    checkout: &Path,
) -> Vec<CoveredCmd> {
    if !cmds.iter().any(|cmd| cmd.folder.as_os_str().is_empty()) {
        return Vec::new();
    }
    // Only `&&` keeps every step's failure, and only cargo steps leave the folder unchanged.
    let command = command.trim();
    let mut steps = command.split("&&").map(str::trim);
    if !steps
        .clone()
        .all(|step| step.starts_with("cargo ") && !has_shell_operator(step))
    {
        return Vec::new();
    }
    let Some(root) = steps.find_map(|step| {
        cargo_test_step(step).filter(|test| test.workspace && test.packages.is_empty())
    }) else {
        return Vec::new();
    };
    let Some(members) = workspace_edges(checkout, Path::new("")) else {
        return Vec::new();
    };
    let names: BTreeSet<String> = members
        .keys()
        .filter_map(|member| {
            let text = fs::read_to_string(checkout.join(member).join("Cargo.toml")).ok()?;
            let manifest: toml::Value = toml::from_str(&text).ok()?;
            Some(manifest.get("package")?.get("name")?.as_str()?.to_owned())
        })
        .collect();
    // Cargo and rustup settings below the root apply only to a command run from there.
    let own_settings = |folder: &Path| {
        folder
            .ancestors()
            .filter(|dir| !dir.as_os_str().is_empty())
            .any(|dir| {
                [".cargo", "rust-toolchain", "rust-toolchain.toml"]
                    .iter()
                    .any(|name| checkout.join(dir).join(name).exists())
            })
    };
    let mut dropped = Vec::new();
    cmds.retain(|cmd| {
        let covered = members.contains_key(&cmd.folder)
            && !own_settings(&cmd.folder)
            && cmd.command.trim().split("&&").all(|step| {
                cargo_test_step(step).is_some_and(|test| {
                    test.mode == root.mode && test.packages.iter().all(|name| names.contains(name))
                })
            });
        if covered {
            dropped.push(CoveredCmd {
                folder: cmd.folder.clone(),
                command: cmd.command.clone(),
                reason: format!(
                    "covered by the root command `{command}`: the folder is a member of the \
                     root Cargo workspace and the feature, profile and target flags match"
                ),
            });
        }
        !covered
    });
    dropped
}

/// The workspace crates a change reaches through path dependencies, and any other Cargo
/// workspace whose members depend on a reached crate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CrateClosure {
    /// Crates that contain a changed path.
    changed: BTreeSet<PathBuf>,
    /// Crates that depend on a changed crate, directly or through others, and are not changed.
    dependents: BTreeSet<PathBuf>,
    /// Roots of other Cargo workspaces with a reached member. The root workspace command cannot
    /// reach them, so each runs through the command the room configures for that folder.
    other_workspaces: BTreeSet<PathBuf>,
    /// More than half of the root workspace is reached, so its workspace-wide command covers it.
    workspace_wide: bool,
}

impl CrateClosure {
    /// Add the folders the gate must cover. Returns the changed paths left for [`plan`] to match.
    pub(super) fn apply(
        &self,
        always: &mut Vec<PathBuf>,
        folders: &BTreeMap<PathBuf, String>,
        changed: Vec<PathBuf>,
    ) -> Vec<PathBuf> {
        if self.workspace_wide {
            always.push(PathBuf::new());
            // Only the workspace-wide command runs for these crates.
            let reached = |path: &Path| {
                let path = normalize(path);
                self.changed
                    .iter()
                    .chain(&self.dependents)
                    .any(|folder| path.starts_with(folder))
            };
            always.extend(self.other_workspaces.iter().cloned());
            return changed.into_iter().filter(|path| !reached(path)).collect();
        }
        for folder in &self.dependents {
            if folders.keys().any(|key| normalize(key) == *folder) {
                always.push(folder.clone());
            } else {
                // No override for this crate, so only the root command can run it.
                always.push(PathBuf::new());
            }
        }
        always.extend(self.other_workspaces.iter().cloned());
        changed
    }

    pub(super) fn note(&self) -> String {
        let list = |folders: &BTreeSet<PathBuf>| {
            folders
                .iter()
                // Workspace-relative folders, with `/` on every platform.
                .map(|folder| folder.display().to_string().replace('\\', "/"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut scope = if self.workspace_wide {
            "workspace-wide command".to_owned()
        } else {
            list(&self.dependents)
        };
        if !self.other_workspaces.is_empty() {
            let others = list(&self.other_workspaces);
            scope = if scope.is_empty() {
                others
            } else {
                format!("{scope}, {others}")
            };
        }
        format!(
            "dependents of {} also covered: {scope}",
            list(&self.changed)
        )
    }
}

/// The changed crates of the root workspace at `checkout` and their dependents, read from path
/// dependencies in the member manifests, plus any other Cargo workspace with a reached member.
/// Other workspaces are the configured test folders that hold their own `[workspace]` manifest;
/// path dependencies are followed across the workspace boundary. `None` when no changed path is
/// in a root crate or nothing depends on the changed crates.
pub(super) fn crate_closure(
    checkout: &Path,
    changed: &[PathBuf],
    folders: &BTreeMap<PathBuf, String>,
) -> Option<CrateClosure> {
    let root = workspace_edges(checkout, Path::new(""))?;
    let root_members: BTreeSet<PathBuf> = root.keys().cloned().collect();

    // Other workspaces the room has a command for, so their members can be run.
    let mut edges = root.clone();
    let mut others: BTreeMap<PathBuf, BTreeSet<PathBuf>> = BTreeMap::new();
    for folder in folders.keys() {
        let folder = normalize(folder);
        if folder.as_os_str().is_empty() || root_members.contains(&folder) {
            continue;
        }
        let Some(other) = workspace_edges(checkout, &folder) else {
            continue;
        };
        others.insert(folder, other.keys().cloned().collect());
        edges.extend(other);
    }

    let changed_crates: BTreeSet<_> = root
        .keys()
        .filter(|krate| {
            changed
                .iter()
                .any(|path| normalize(path).starts_with(krate))
        })
        .cloned()
        .collect();
    let mut reached = changed_crates.clone();
    loop {
        let more: Vec<_> = edges
            .iter()
            .filter(|(krate, deps)| {
                !reached.contains(*krate) && deps.iter().any(|dep| reached.contains(dep))
            })
            .map(|(krate, _)| krate.clone())
            .collect();
        if more.is_empty() {
            break;
        }
        reached.extend(more);
    }

    let dependents: BTreeSet<_> = reached
        .iter()
        .filter(|krate| root_members.contains(*krate) && !changed_crates.contains(*krate))
        .cloned()
        .collect();
    let other_workspaces: BTreeSet<_> = others
        .iter()
        .filter(|(_, members)| members.iter().any(|member| reached.contains(member)))
        .map(|(root, _)| root.clone())
        .collect();
    if dependents.is_empty() && other_workspaces.is_empty() {
        return None;
    }
    let root_reached = reached
        .iter()
        .filter(|krate| root_members.contains(*krate))
        .count();
    Some(CrateClosure {
        workspace_wide: root_reached * 2 > root_members.len(),
        changed: changed_crates,
        dependents,
        other_workspaces,
    })
}

/// A crate folder with the crate folders it depends on by path.
type Edges = BTreeMap<PathBuf, BTreeSet<PathBuf>>;

/// Each member crate of the Cargo workspace rooted at `checkout.join(prefix)`, with the crates it
/// depends on by path, keyed by checkout-relative paths. Members are literal folders or
/// `folder/*`; `exclude` entries are dropped. A dependency may point outside the workspace, so
/// callers can follow it across workspaces. A dependency that inherits its path from
/// `[workspace.dependencies]` (`dep.workspace = true`) is resolved against the workspace root.
fn workspace_edges(checkout: &Path, prefix: &Path) -> Option<Edges> {
    let root = checkout.join(prefix);
    let manifest: toml::Value =
        toml::from_str(&fs::read_to_string(root.join("Cargo.toml")).ok()?).ok()?;
    let workspace = manifest.get("workspace")?;
    let strings = |key: &str| -> Vec<PathBuf> {
        workspace
            .get(key)
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.as_str().map(|entry| normalize(Path::new(entry))))
            .collect()
    };
    let exclude = strings("exclude");
    let mut members = BTreeSet::new();
    for member in strings("members") {
        if member.file_name().is_some_and(|name| name == "*") {
            let parent = member.parent().unwrap_or(Path::new(""));
            let Ok(entries) = fs::read_dir(root.join(parent)) else {
                continue;
            };
            members.extend(
                entries
                    .flatten()
                    .map(|entry| parent.join(entry.file_name())),
            );
        } else {
            members.insert(member);
        }
    }
    members.retain(|member| {
        !exclude.contains(member) && root.join(member).join("Cargo.toml").is_file()
    });

    let workspace_deps = workspace
        .get("dependencies")
        .and_then(toml::Value::as_table);
    let mut edges = BTreeMap::new();
    for member in &members {
        let member_path = prefix.join(member);
        let deps = fs::read_to_string(root.join(member).join("Cargo.toml"))
            .ok()
            .and_then(|text| toml::from_str::<toml::Value>(&text).ok())
            .map(|manifest| {
                let mut deps: BTreeSet<PathBuf> = path_dependencies(&manifest)
                    .into_iter()
                    .map(|dep| lexical_join(&member_path, &dep))
                    .collect();
                deps.extend(
                    inherited_path_dependencies(&manifest, workspace_deps)
                        .into_iter()
                        .map(|dep| lexical_join(prefix, &dep)),
                );
                deps
            })
            .unwrap_or_default();
        edges.insert(member_path, deps);
    }
    Some(edges)
}

/// The dependency name/spec pairs of every dependency table in a crate manifest, target tables
/// included.
fn dependency_specs(manifest: &toml::Value) -> Vec<(&str, &toml::Value)> {
    const TABLES: [&str; 3] = ["dependencies", "dev-dependencies", "build-dependencies"];
    let mut tables: Vec<&toml::Value> = TABLES.iter().filter_map(|key| manifest.get(key)).collect();
    if let Some(targets) = manifest.get("target").and_then(toml::Value::as_table) {
        for target in targets.values() {
            tables.extend(TABLES.iter().filter_map(|key| target.get(key)));
        }
    }
    tables
        .into_iter()
        .filter_map(toml::Value::as_table)
        .flat_map(|table| table.iter())
        .map(|(name, spec)| (name.as_str(), spec))
        .collect()
}

/// The `path` values of every dependency table in a crate manifest, target tables included.
fn path_dependencies(manifest: &toml::Value) -> Vec<PathBuf> {
    dependency_specs(manifest)
        .into_iter()
        .filter_map(|(_, dep)| dep.get("path")?.as_str())
        .map(PathBuf::from)
        .collect()
}

/// Paths of the manifest's dependencies that inherit from `[workspace.dependencies]` with
/// `workspace = true`. They are relative to the workspace root, not to the member.
fn inherited_path_dependencies(
    manifest: &toml::Value,
    workspace_deps: Option<&toml::Table>,
) -> Vec<PathBuf> {
    let Some(workspace_deps) = workspace_deps else {
        return Vec::new();
    };
    dependency_specs(manifest)
        .into_iter()
        .filter(|(_, dep)| dep.get("workspace").and_then(toml::Value::as_bool) == Some(true))
        .filter_map(|(name, _)| workspace_deps.get(name))
        .filter_map(|dep| dep.get("path").and_then(toml::Value::as_str))
        .map(PathBuf::from)
        .collect()
}

/// `base.join(relative)` with `.` and `..` resolved without touching the disk.
fn lexical_join(base: &Path, relative: &Path) -> PathBuf {
    let mut out = base.to_path_buf();
    for component in relative.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;

    fn closure_of(dir: &tempfile::TempDir, changed: &[&str]) -> Option<CrateClosure> {
        closure_with(dir, changed, &BTreeMap::new())
    }

    fn closure_with(
        dir: &tempfile::TempDir,
        changed: &[&str],
        folders: &BTreeMap<PathBuf, String>,
    ) -> Option<CrateClosure> {
        let changed: Vec<_> = changed.iter().map(PathBuf::from).collect();
        crate_closure(dir.path(), &changed, folders)
    }

    fn folder_set(folders: &[&str]) -> BTreeSet<PathBuf> {
        folders.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn a_change_in_a_leaf_crate_covers_only_that_crate() -> Result<()> {
        let dir = fake_workspace(&[
            ("base", &[]),
            ("mid", &["base"]),
            ("leaf", &["mid"]),
            ("solo", &[]),
        ])?;
        assert_eq!(closure_of(&dir, &["crates/leaf/src/lib.rs"]), None);
        assert_eq!(closure_of(&dir, &["crates/solo/src/lib.rs"]), None);
        Ok(())
    }

    #[test]
    fn a_change_in_a_base_crate_covers_its_dependents_through_others() -> Result<()> {
        let dir = fake_workspace(&[
            ("base", &[]),
            ("mid", &["dev:base"]),
            ("leaf", &["target:mid"]),
            ("solo", &[]),
            ("other", &[]),
            ("more", &[]),
        ])?;
        let closure = closure_of(&dir, &["crates/base/src/lib.rs", "README.md"]).unwrap();
        assert_eq!(closure.changed, folder_set(&["crates/base"]));
        assert_eq!(
            closure.dependents,
            folder_set(&["crates/leaf", "crates/mid"])
        );
        assert!(!closure.workspace_wide);

        let folders = folders(&[("crates/base", "cargo test"), ("crates/mid", "cargo test")]);
        let mut always = Vec::new();
        let changed = vec![PathBuf::from("crates/base/src/lib.rs")];
        let changed = closure.apply(&mut always, &folders, changed);
        // `leaf` has no override, so the root command is what runs it.
        let planned = plan("cargo test --workspace", &always, &folders, &[], &changed);
        assert_eq!(
            planned,
            vec![
                cmd("crates/base", "cargo test"),
                cmd("", "cargo test --workspace"),
                cmd("crates/mid", "cargo test"),
            ]
        );
        assert_eq!(
            closure.note(),
            "dependents of crates/base also covered: crates/leaf, crates/mid"
        );
        Ok(())
    }

    #[test]
    fn dependents_with_an_override_do_not_add_the_root_command() -> Result<()> {
        let dir = fake_workspace(&[
            ("base", &[]),
            ("mid", &["base"]),
            ("a", &[]),
            ("b", &[]),
            ("c", &[]),
        ])?;
        let closure = closure_of(&dir, &["crates/base/src/lib.rs"]).unwrap();
        let folders = folders(&[("crates/base", "cargo test"), ("crates/mid", "cargo test")]);
        let mut always = Vec::new();
        let changed = closure.apply(
            &mut always,
            &folders,
            vec![PathBuf::from("crates/base/src/lib.rs")],
        );
        let planned = plan("cargo test --workspace", &always, &folders, &[], &changed);
        assert_eq!(
            planned,
            vec![
                cmd("crates/base", "cargo test"),
                cmd("crates/mid", "cargo test"),
            ]
        );
        Ok(())
    }

    #[test]
    fn more_than_half_the_workspace_uses_the_workspace_wide_command() -> Result<()> {
        let dir = fake_workspace(&[
            ("base", &[]),
            ("mid", &["base"]),
            ("leaf", &["base"]),
            ("solo", &[]),
        ])?;
        let closure = closure_of(&dir, &["crates/base/src/lib.rs"]).unwrap();
        assert!(closure.workspace_wide);
        let folders = folders(&[("crates/base", "cargo test"), ("crates/mid", "cargo test")]);
        let mut always = Vec::new();
        let changed = closure.apply(
            &mut always,
            &folders,
            vec![PathBuf::from("crates/base/src/lib.rs")],
        );
        let planned = plan("cargo test --workspace", &always, &folders, &[], &changed);
        assert_eq!(planned, vec![cmd("", "cargo test --workspace")]);
        assert_eq!(
            closure.note(),
            "dependents of crates/base also covered: workspace-wide command"
        );
        Ok(())
    }

    #[test]
    fn a_change_outside_the_crates_adds_nothing() -> Result<()> {
        let dir = fake_workspace(&[("base", &[]), ("mid", &["base"]), ("solo", &[])])?;
        assert_eq!(closure_of(&dir, &["README.md", "docs/a.md"]), None);
        // The nested workspace is not a member.
        assert_eq!(closure_of(&dir, &["app/src/main.rs"]), None);
        Ok(())
    }

    #[test]
    fn a_library_change_selects_the_dependent_package_of_another_workspace() -> Result<()> {
        let dir = fake_workspace(&[("base", &[]), ("solo", &[])])?;
        fake_app_workspace(&dir, &[("gui", &[("base", "../crates/base")])])?;
        let folders = folders(&[("crates/base", "cargo test"), ("app", "cargo test --all")]);
        let closure = closure_with(&dir, &["crates/base/src/lib.rs"], &folders).unwrap();
        assert_eq!(closure.changed, folder_set(&["crates/base"]));
        assert!(closure.dependents.is_empty());
        assert_eq!(closure.other_workspaces, folder_set(&["app"]));
        assert_eq!(
            closure.note(),
            "dependents of crates/base also covered: app"
        );

        let mut always = Vec::new();
        let changed = vec![PathBuf::from("crates/base/src/lib.rs")];
        let changed = closure.apply(&mut always, &folders, changed);
        let planned = plan("cargo test --workspace", &always, &folders, &[], &changed);
        assert_eq!(
            planned,
            vec![
                cmd("crates/base", "cargo test"),
                cmd("app", "cargo test --all"),
            ]
        );
        Ok(())
    }

    #[test]
    fn an_unrelated_change_does_not_select_another_workspace() -> Result<()> {
        let dir = fake_workspace(&[("base", &[]), ("solo", &[])])?;
        fake_app_workspace(&dir, &[("gui", &[("base", "../crates/base")])])?;
        let folders = folders(&[("app", "cargo test --all")]);
        // `solo` is not a dependency of any app member, so the app is left out.
        assert_eq!(
            closure_with(&dir, &["crates/solo/src/lib.rs"], &folders),
            None
        );
        Ok(())
    }

    /// What is left of one folder command planned beside the root command.
    fn keeps(dir: &tempfile::TempDir, root: &str, folder: &str, command: &str) -> bool {
        let mut cmds = vec![cmd(folder, command), cmd("", root)];
        drop_covered(&mut cmds, root, dir.path());
        assert!(cmds.contains(&cmd("", root)));
        cmds.len() == 2
    }

    #[test]
    fn the_workspace_command_covers_member_folder_commands() -> Result<()> {
        let dir = fake_workspace(&[("base", &[]), ("solo", &[])])?;
        let root = "cargo test --workspace";
        for command in [
            "cargo test",
            "cargo test -p base",
            "cargo test --package=solo --locked -j 4",
            "cargo test -p base && cargo test -p solo",
        ] {
            assert!(!keeps(&dir, root, "crates/base", command), "{command}");
        }
        let checks = "cargo fmt --check && cargo test --workspace --all-features";
        assert!(!keeps(
            &dir,
            checks,
            "crates/base",
            "cargo test --all-features"
        ));
        Ok(())
    }

    #[test]
    fn a_dropped_folder_command_is_named_with_the_reason() -> Result<()> {
        let dir = fake_workspace(&[("base", &[]), ("solo", &[])])?;
        let root = "cargo test --workspace";
        let mut cmds = vec![
            cmd("crates/base", "cargo test -p base"),
            cmd("crates/solo", "cargo test --release"),
            cmd("", root),
        ];
        let dropped = drop_covered(&mut cmds, root, dir.path());
        assert_eq!(
            cmds,
            [cmd("crates/solo", "cargo test --release"), cmd("", root)]
        );
        assert_eq!(dropped.len(), 1, "{dropped:?}");
        assert_eq!(dropped[0].folder, PathBuf::from("crates/base"));
        assert_eq!(dropped[0].command, "cargo test -p base");
        let line = dropped[0].line();
        assert!(
            line.starts_with(
                "skipped `cargo test -p base` in crates/base: covered by the root command \
                 `cargo test --workspace`"
            ),
            "{line}"
        );
        Ok(())
    }

    #[test]
    fn a_folder_command_that_could_test_more_still_runs() -> Result<()> {
        let dir = fake_workspace(&[("base", &[]), ("solo", &[])])?;
        fake_app_workspace(&dir, &[("gui", &[])])?;
        let root = "cargo test --workspace";
        for command in [
            "cargo nextest run",
            "cargo clippy -p base",
            "cargo test --features extra",
            "cargo test --release",
            "cargo test -- --ignored",
            "cargo test -p outsider",
            "cargo test && ./extra.sh",
            "cargo test; true",
            "make test",
        ] {
            assert!(keeps(&dir, root, "crates/base", command), "{command}");
        }
        // Nested workspaces and folders outside the workspace.
        for folder in ["app", "app/gui", "spikes/term", "crates", "crates/base/sub"] {
            assert!(keeps(&dir, root, folder, "cargo test"), "{folder}");
        }
        // A root command that does not surely run the whole workspace.
        for root in [
            "cargo test --workspace --exclude base",
            "cargo test --workspace --lib",
            "cargo test --workspace --all-targets",
            "cargo test --workspace -- --skip slow",
            "cargo test --workspace || true",
            "cargo test --workspace; true",
            "cd app && cargo test --workspace",
        ] {
            assert!(keeps(&dir, root, "crates/base", "cargo test"), "{root}");
        }
        fs::create_dir(dir.path().join("crates/base/.cargo"))?;
        assert!(keeps(&dir, root, "crates/base", "cargo test"));

        // Without the root command in the plan, the folder command is all that runs.
        let mut cmds = vec![cmd("crates/solo", "cargo test")];
        drop_covered(&mut cmds, root, dir.path());
        assert_eq!(cmds.len(), 1);
        Ok(())
    }

    #[test]
    fn drop_covered_keeps_shell_operators_and_non_numeric_jobs() -> Result<()> {
        let dir = fake_workspace(&[("base", &[]), ("solo", &[])])?;
        let root = "cargo test --workspace";
        for command in [
            "cargo test -j 4;./extra.sh",
            "cargo test --jobs=4;./extra.sh",
            "cargo test -j 4|./check.sh",
            "cargo test --jobs=4|./check.sh",
            "cargo test -j 4&./bg.sh",
            "cargo test -j 4\n./extra.sh",
            "cargo test -j 4>out.log",
            "cargo test -j 4$(./extra.sh)",
            "cargo test -j two",
            "cargo test --jobs=two",
            "cargo test -j 0",
            "cargo test --jobs=",
            "cargo test -p base;./extra.sh",
            "cargo test --locked=;./extra.sh",
            "cargo test -p base &&& cargo test -p solo",
        ] {
            assert!(keeps(&dir, root, "crates/base", command), "{command}");
        }
        assert!(!keeps(&dir, root, "crates/base", "cargo test --jobs=4"));
        Ok(())
    }
}
