use super::*;

/// Plan both gates from the checkout being tested. A configured Cargo workspace run also
/// covers changed nested Cargo workspaces, with `[tests.folders]` overriding their defaults.
/// A change in a root workspace crate also selects any other Cargo workspace (for example the
/// app) whose members depend on a reached crate, with that workspace's configured folder command.
///
/// Returns the commands, a note naming the dependent crates it added (for the gate log) and the
/// folder commands left out because the root command runs them.
pub(crate) fn plan_with_closure(
    room: &Room,
    policy: &TestPolicy,
    checkout: &Path,
    changed: &[PathBuf],
) -> (Vec<TestCmd>, Option<String>, Vec<CoveredCmd>) {
    let steps = policy.command.split(['\n', ';', '&']);
    let root_workspace_test = steps.clone().any(|step| {
        let mut words = step.split_whitespace();
        words.next() == Some("cargo")
            && words.next() == Some("test")
            && words
                .take_while(|word| *word != "--")
                .any(|word| word == "--workspace")
    });
    if !root_workspace_test {
        let cmds = plan(
            &policy.command,
            &policy.always,
            &policy.folders,
            &[],
            changed,
        );
        return (cmds, None, Vec::new());
    }

    let workspace = room.workspace();
    let ancestors: BTreeSet<_> = changed
        .iter()
        .flat_map(|path| path.ancestors().skip(1))
        .filter(|folder| !folder.as_os_str().is_empty())
        .collect();
    let nested = ancestors.into_iter().filter(|folder| {
        let candidate = checkout.join(folder);
        // Check the room workspace too so a broken or deleted manifest is still tested.
        candidate.is_dir()
            && [candidate, workspace.join(folder)].into_iter().any(|dir| {
                fs::read_to_string(dir.join("Cargo.toml"))
                    .is_ok_and(|manifest| cargo_workspace(&manifest))
            })
    });
    let clippy = steps.into_iter().any(|step| {
        let mut words = step.split_whitespace();
        words.next() == Some("cargo") && words.next() == Some("clippy")
    });
    let command = if clippy {
        "cargo clippy --manifest-path Cargo.toml --workspace --all-targets -- -D warnings \
         && cargo test --manifest-path Cargo.toml --workspace"
    } else {
        "cargo test --manifest-path Cargo.toml --workspace"
    };
    let detected: Vec<_> = nested
        .map(|folder| (folder.to_owned(), command.to_owned()))
        .collect();
    let mut always = policy.always.clone();
    if !detected.is_empty() {
        always.push(PathBuf::new());
        always.extend(detected.iter().map(|(folder, _)| folder.clone()));
    }
    let closure = crate_closure(checkout, changed, &policy.folders);
    let mut changed = changed.to_vec();
    if let Some(closure) = &closure {
        changed = closure.apply(&mut always, &policy.folders, changed);
    }
    let mut cmds = plan(
        &policy.command,
        &always,
        &policy.folders,
        &detected,
        &changed,
    );
    let covered = drop_covered(&mut cmds, &policy.command, checkout);
    (cmds, closure.map(|closure| closure.note()), covered)
}

/// Choose the commands to run for the paths a job changed.
///
/// `folders` are explicit `[tests.folders]` entries and win over `detected` for the same folder.
/// Only folders that contain a changed path are selected; the longest matching prefix wins for
/// each changed path. `always` folders are added even when untouched. The root `command` is added
/// when any changed path matches no folder (or nothing was selected at all), so no change lands
/// untested. When no command exists anywhere, the result is empty.
pub fn plan(
    command: &str,
    always: &[PathBuf],
    folders: &BTreeMap<PathBuf, String>,
    detected: &[(PathBuf, String)],
    changed: &[PathBuf],
) -> Vec<TestCmd> {
    let mut candidates: BTreeMap<PathBuf, String> = BTreeMap::new();
    for (folder, command) in detected {
        if !command.trim().is_empty() {
            candidates.insert(normalize(folder), command.clone());
        }
    }
    for (folder, command) in folders {
        if !command.trim().is_empty() {
            candidates.insert(normalize(folder), command.clone());
        }
    }
    let root_command = if command.trim().is_empty() {
        candidates.get(Path::new("")).cloned()
    } else {
        Some(command.to_string())
    };

    let mut out: Vec<TestCmd> = Vec::new();
    // A changed path outside every folder is covered only by the root command.
    let mut uncovered = false;
    for changed in changed {
        let changed = normalize(changed);
        let mut best: Option<(&PathBuf, &String)> = None;
        for (folder, command) in &candidates {
            if folder.as_os_str().is_empty() || !changed.starts_with(folder) {
                continue;
            }
            let longer = best
                .is_none_or(|(best, _)| folder.components().count() > best.components().count());
            if longer {
                best = Some((folder, command));
            }
        }
        match best {
            Some((folder, command)) => push_unique(&mut out, folder.clone(), command.clone()),
            None => uncovered = true,
        }
    }

    for folder in always {
        let folder = normalize(folder);
        let command = if folder.as_os_str().is_empty() {
            root_command.clone()
        } else {
            candidates.get(&folder).cloned()
        };
        if let Some(command) = command.filter(|command| !command.trim().is_empty()) {
            push_unique(&mut out, folder, command);
        }
    }

    if (out.is_empty() || uncovered)
        && let Some(command) = root_command.filter(|command| !command.trim().is_empty())
    {
        push_unique(&mut out, PathBuf::new(), command);
    }
    out
}

fn push_unique(out: &mut Vec<TestCmd>, folder: PathBuf, command: String) {
    if !out.iter().any(|cmd| cmd.folder == folder) {
        out.push(TestCmd { folder, command });
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;

    #[test]
    fn plan_picks_touched_folders_with_the_longest_prefix() {
        let folders = folders(&[
            ("crates/a", "cargo test -p a"),
            ("crates/a/sub", "cargo test -p sub"),
            ("docs", "make docs"),
        ]);
        let changed = [
            PathBuf::from("crates/a/src/lib.rs"),
            PathBuf::from("crates/a/sub/x.rs"),
            PathBuf::from("docs/readme.md"),
            PathBuf::from("other/x.rs"),
        ];
        let planned = plan("cargo test --workspace", &[], &folders, &[], &changed);
        assert_eq!(
            planned,
            vec![
                cmd("crates/a", "cargo test -p a"),
                cmd("crates/a/sub", "cargo test -p sub"),
                cmd("docs", "make docs"),
                cmd("", "cargo test --workspace"),
            ]
        );
    }

    #[test]
    fn plan_adds_the_root_command_for_a_path_outside_every_folder() {
        let folders = folders(&[("crates/a", "cargo test -p a")]);
        let changed = [PathBuf::from("crates/a/x.rs"), PathBuf::from("other/y.rs")];
        let planned = plan("cargo test --workspace", &[], &folders, &[], &changed);
        assert_eq!(
            planned,
            vec![
                cmd("crates/a", "cargo test -p a"),
                cmd("", "cargo test --workspace"),
            ]
        );

        let covered = plan(
            "cargo test --workspace",
            &[],
            &folders,
            &[],
            &[PathBuf::from("crates/a/x.rs")],
        );
        assert_eq!(covered, vec![cmd("crates/a", "cargo test -p a")]);

        let root_always = plan(
            "cargo test --workspace",
            &[PathBuf::new()],
            &folders,
            &[],
            &changed,
        );
        assert_eq!(
            root_always,
            vec![
                cmd("crates/a", "cargo test -p a"),
                cmd("", "cargo test --workspace"),
            ]
        );
    }

    #[test]
    fn plan_uses_the_root_command_when_nothing_matches() {
        let folders = folders(&[("crates/a", "cargo test -p a")]);
        let planned = plan(
            "cargo test --workspace",
            &[],
            &folders,
            &[],
            &[PathBuf::from("README.md")],
        );
        assert_eq!(planned, vec![cmd("", "cargo test --workspace")]);
    }

    #[test]
    fn plan_adds_always_folders() {
        let folders = folders(&[("crates/a", "cargo test -p a"), ("docs", "make docs")]);
        let planned = plan(
            "root",
            &[PathBuf::from("crates/a")],
            &folders,
            &[],
            &[PathBuf::from("docs/readme.md")],
        );
        assert_eq!(
            planned,
            vec![cmd("docs", "make docs"), cmd("crates/a", "cargo test -p a"),]
        );
    }

    #[test]
    fn plan_is_empty_when_no_command_exists() {
        let planned = plan("", &[], &BTreeMap::new(), &[], &[PathBuf::from("x.rs")]);
        assert!(planned.is_empty());
    }

    #[test]
    fn plan_prefers_configured_folders_over_detected_ones() {
        let folders = folders(&[("crates/a", "cargo test -p a --lib")]);
        let detected = vec![(PathBuf::from("crates/a"), "cargo test".to_string())];
        let planned = plan(
            "",
            &[],
            &folders,
            &detected,
            &[PathBuf::from("crates/a/src/lib.rs")],
        );
        assert_eq!(planned, vec![cmd("crates/a", "cargo test -p a --lib")]);
    }
}
