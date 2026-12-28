//! Test selection and execution for the merge queue.
//!
//! Selection and execution take paths and commands. [`detect_config`] turns detected commands
//! into room configuration.

use roomia_platform::fs::FileLock as _;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs, io,
    path::{Component, Path, PathBuf},
    process::Command,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use toml_edit::{DocumentMut, Item, Table, TableLike, value};

use crate::{
    adapter::{CallTimeout, spawn_checked_observed},
    admission, admission_costs,
    call_policy::TestPolicy,
    languages::{self, CommandTrust, LanguageSet},
    room::{Room, atomic_write},
};

/// One command to run in a folder relative to the checkout (or an absolute folder).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestCmd {
    pub folder: PathBuf,
    pub command: String,
}

/// How long a gate command killed by a signal waits before its one rerun, so the other gates
/// that were filling the memory can finish.
pub const KILL_PAUSE: Duration = Duration::from_secs(5);

/// Free memory (`MemAvailable`, bytes) under which a gate does not start beside another gate, and
/// under which a gate command killed by SIGKILL or timed out is reported as out of memory
/// (issue 245).
pub const GATE_MEM_FLOOR: u64 = 2 << 30;

/// Per-command execution settings.
#[derive(Debug, Clone, PartialEq)]
pub struct RunOpts {
    pub timeout: Duration,
    /// Retry a command once after a nonzero exit. Timeouts are never retried.
    pub retry_failed: bool,
    /// Pause before a command killed by a signal runs once more (see [`KILL_PAUSE`]).
    pub kill_pause: Duration,
    pub env: BTreeMap<String, String>,
    /// Keep at most this many trailing output lines.
    pub tail_lines: usize,
    /// Wait for memory and CPU before each command starts. `None` skips the check.
    pub admission: Option<admission::Gate>,
    /// Optional thread limit (`[merge] gate_test_threads`): adds `RUST_TEST_THREADS` and
    /// `CARGO_BUILD_JOBS` to each command unless already set. When `None` and other gates run
    /// under `admission`, the limit is this gate's share of the cores.
    pub gate_test_threads: Option<usize>,
}

impl Default for RunOpts {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(600),
            retry_failed: true,
            kill_pause: KILL_PAUSE,
            env: BTreeMap::new(),
            tail_lines: 40,
            admission: None,
            gate_test_threads: None,
        }
    }
}

/// The overall result of a test run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestState {
    Passed,
    PassedOnRetry,
    Failed,
    TimedOut,
    Unverified,
}

/// Test totals read from the output of a runner roomia knows (`test_output::counts`); a
/// command of no known runner leaves them out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TestCounts {
    pub passed: u64,
    pub failed: u64,
    pub ignored: u64,
}

impl std::fmt::Display for TestCounts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} passed, {} failed, {} ignored",
            self.passed, self.failed, self.ignored
        )
    }
}

/// One command's result, including a retry when one ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestCommandOutcome {
    pub folder: PathBuf,
    pub command: String,
    pub state: TestState,
    /// Exit code, or `None` on a timeout or a spawn failure.
    pub status: Option<i32>,
    pub timed_out: bool,
    /// The command was killed by SIGKILL (comms C12): on a busy machine that is almost always
    /// the kernel's out-of-memory killer, not a failing test.
    pub killed: bool,
    /// `MemAvailable` was under [`GATE_MEM_FLOOR`] when the command ended (issue 245); read
    /// only for a command that was killed or timed out.
    pub low_memory: bool,
    pub retried: bool,
    /// The first run's failure excerpt when the command was retried.
    pub first_failure: Option<String>,
    pub excerpt: String,
    pub counts: Option<TestCounts>,
}

/// The combined result for every command in a [`plan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestOutcome {
    pub state: TestState,
    pub counts: Option<TestCounts>,
    /// Failing tail, or cargo's `failures:` block for a failing cargo run.
    pub excerpt: String,
    /// Set only for [`TestState::Unverified`].
    pub reason: Option<String>,
    pub commands: Vec<TestCommandOutcome>,
    /// Configured commands the plan left out because the root command runs them.
    pub covered: Vec<CoveredCmd>,
}

/// A configured folder command left out of the plan, and why.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CoveredCmd {
    pub folder: PathBuf,
    pub command: String,
    pub reason: String,
}

impl CoveredCmd {
    /// One line for the merge log and `roomia check`.
    pub fn line(&self) -> String {
        format!(
            "skipped `{}` in {}: {}",
            self.command,
            // Workspace-relative, with `/` on every platform.
            self.folder.display().to_string().replace('\\', "/"),
            self.reason
        )
    }
}

impl TestOutcome {
    pub fn unverified(reason: impl Into<String>) -> Self {
        Self {
            state: TestState::Unverified,
            counts: None,
            excerpt: String::new(),
            reason: Some(reason.into()),
            commands: Vec::new(),
            covered: Vec::new(),
        }
    }

    pub fn is_passed(&self) -> bool {
        matches!(self.state, TestState::Passed | TestState::PassedOnRetry)
    }

    /// A failed run whose failing commands were all killed by SIGKILL: most likely out of
    /// memory, so the job's change is not to blame.
    pub fn killed(&self) -> bool {
        let failed = self
            .commands
            .iter()
            .filter(|command| command.state == TestState::Failed)
            .collect::<Vec<_>>();
        self.state == TestState::Failed
            && !failed.is_empty()
            && failed.iter().all(|command| command.killed)
    }

    /// A command was killed by SIGKILL or timed out while memory was under [`GATE_MEM_FLOOR`].
    pub fn out_of_memory(&self) -> bool {
        self.commands
            .iter()
            .any(|command| (command.killed || command.timed_out) && command.low_memory)
    }
}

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

/// The arguments of one `cargo test` step that decide what it tests.
#[derive(Default)]
struct CargoTest {
    /// Feature, profile and target flags, which change the code under test.
    mode: BTreeSet<(String, String)>,
    packages: Vec<String>,
    workspace: bool,
}

/// Shell operators and expansions that change what a step runs beyond a single plain command.
const SHELL_OPERATORS: &[char] = &['\n', '\r', ';', '|', '&', '<', '>', '(', ')', '`', '$'];

fn has_shell_operator(step: &str) -> bool {
    step.contains(SHELL_OPERATORS) || step.split_whitespace().any(|word| word.starts_with('#'))
}

/// Parse a `cargo test` step. `None` for another subcommand or any argument not known here,
/// such as a test filter, `--lib` or anything after `--`.
fn cargo_test_step(step: &str) -> Option<CargoTest> {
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
fn drop_covered(cmds: &mut Vec<TestCmd>, command: &str, checkout: &Path) -> Vec<CoveredCmd> {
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
struct CrateClosure {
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
    fn apply(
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

    fn note(&self) -> String {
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
fn crate_closure(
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

/// `cargo test` found through a `Cargo.toml` with a `[workspace]` table becomes
/// `cargo test --workspace`.
fn refine_command(dir: &Path, marker: &str, command: &str) -> String {
    if marker == "Cargo.toml"
        && command == "cargo test"
        && fs::read_to_string(dir.join(marker)).is_ok_and(|text| cargo_workspace(&text))
    {
        return "cargo test --workspace".to_owned();
    }
    command.to_owned()
}

fn cargo_workspace(text: &str) -> bool {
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

/// Run the planned commands in order and combine their results.
///
/// A failing command is retried once when [`RunOpts::retry_failed`] is set; a pass on the retry
/// gives [`TestState::PassedOnRetry`]. A timeout is never retried. No commands gives
/// [`TestState::Unverified`].
///
/// A plain `cargo test` command then runs with `--no-fail-fast`, so that every target runs, and
/// its retry runs only the failed tests when the output names each of them.
pub fn run(checkout: &Path, cmds: &[TestCmd], opts: &RunOpts) -> TestOutcome {
    run_cancellable(checkout, cmds, opts, None, || false)
}

pub(crate) fn run_cancellable(
    checkout: &Path,
    cmds: &[TestCmd],
    opts: &RunOpts,
    sandbox: Option<&dyn Fn(Command) -> Command>,
    cancelled: impl Fn() -> bool,
) -> TestOutcome {
    run_with_progress(
        checkout,
        cmds,
        opts,
        sandbox,
        cancelled,
        |_| {},
        |_| {},
        |_| {},
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_with_progress(
    checkout: &Path,
    cmds: &[TestCmd],
    opts: &RunOpts,
    sandbox: Option<&dyn Fn(Command) -> Command>,
    cancelled: impl Fn() -> bool,
    starting: impl Fn(&TestCmd),
    finished: impl Fn(&TestCmd),
    waiting: impl Fn(&str),
) -> TestOutcome {
    // Remove any waiting mark left before the run (e.g. by a slot or memory wait) even when
    // the run returns early because it was cancelled before `admission::acquire` ran.
    let _waiting = opts.admission.as_ref().and_then(admission::waiting_guard);
    let _queued = opts.admission.as_ref().and_then(admission::queued_guard);
    if cmds.is_empty() {
        return TestOutcome::unverified("no test command configured or detected");
    }

    // One place in the admission queue for the whole run, not one per command.
    let arrived = admission::arrival_now();
    // One slot for the whole run too: the parallel-gate cap counts gates, and taking it under
    // the ledger lock keeps two gates from passing the count before either registers (#268).
    let _slot = match &opts.admission {
        Some(gate) => match admission::acquire_slot(
            gate,
            arrived,
            &waiting,
            &cancelled,
            (admission::MIN_BACKOFF, admission::MAX_BACKOFF),
        ) {
            admission::Admission::Admitted(slot) => slot,
            admission::Admission::Cancelled => {
                return TestOutcome::unverified("cancelled before the gate took its slot");
            }
        },
        None => None,
    };
    let commands: Vec<TestCommandOutcome> = cmds
        .iter()
        .take_while(|_| !cancelled())
        .map_while(|cmd| {
            // Held until the command ends. A cancel while waiting skips the command.
            let _reservation = match &opts.admission {
                Some(gate) => match admission::acquire(
                    gate,
                    &command_cost(checkout, cmd, opts, gate),
                    arrived,
                    admission::Snapshot::read,
                    &waiting,
                    &cancelled,
                    (admission::MIN_BACKOFF, admission::MAX_BACKOFF),
                ) {
                    admission::Admission::Admitted(reservation) => reservation,
                    admission::Admission::Cancelled => return None,
                },
                None => None,
            };
            starting(cmd);
            // Counted as the command starts; a gate already running keeps what it started with.
            let share = opts.admission.as_ref().and_then(|gate| {
                let cores = std::thread::available_parallelism().ok()?;
                core_share(cores.get(), admission::held_gate_slots(gate))
            });
            let opts = RunOpts {
                gate_test_threads: opts.gate_test_threads.or(share),
                ..opts.clone()
            };
            let outcome = run_one(checkout, cmd, &opts, sandbox, &cancelled);
            finished(cmd);
            Some(outcome)
        })
        .collect();
    // A cancel that skipped commands must not read as a pass for the ones that never ran.
    let skipped = commands.len() < cmds.len();

    let state = if commands.iter().any(|cmd| cmd.state == TestState::TimedOut) {
        TestState::TimedOut
    } else if commands.iter().any(|cmd| cmd.state == TestState::Failed) {
        TestState::Failed
    } else if skipped {
        TestState::Unverified
    } else if commands
        .iter()
        .any(|cmd| cmd.state == TestState::PassedOnRetry)
    {
        TestState::PassedOnRetry
    } else {
        TestState::Passed
    };

    let mut counts: Option<TestCounts> = None;
    for command in &commands {
        if let Some(command_counts) = command.counts {
            let total = counts.get_or_insert_with(TestCounts::default);
            total.passed += command_counts.passed;
            total.failed += command_counts.failed;
            total.ignored += command_counts.ignored;
        }
    }

    let excerpt = commands
        .iter()
        .map(|command| command.excerpt.trim_end())
        .filter(|excerpt| !excerpt.is_empty())
        .collect::<Vec<_>>()
        .join("\n");

    let reason = (state == TestState::Unverified).then(|| {
        format!(
            "cancelled after {} of {} test commands",
            commands.len(),
            cmds.len()
        )
    });

    TestOutcome {
        state,
        counts,
        excerpt,
        reason,
        commands,
        covered: Vec::new(),
    }
}

fn command_folder(checkout: &Path, cmd: &TestCmd) -> PathBuf {
    if cmd.folder.is_absolute() {
        cmd.folder.clone()
    } else {
        checkout.join(&cmd.folder)
    }
}

/// What the gate reserves for `cmd`: what the room learned about it (cold or warm, by whether
/// its build folder exists now), else the language default.
fn command_cost(
    checkout: &Path,
    cmd: &TestCmd,
    opts: &RunOpts,
    gate: &admission::Gate,
) -> admission::Cost {
    match gate.room_state() {
        Some(room_state) => admission_costs::learned_cost(
            room_state,
            &cmd.folder,
            &command_folder(checkout, cmd),
            &cmd.command,
            &opts.env,
        ),
        None => admission::default_cost(admission::command_language(&cmd.command)),
    }
}

fn run_one(
    checkout: &Path,
    cmd: &TestCmd,
    opts: &RunOpts,
    sandbox: Option<&dyn Fn(Command) -> Command>,
    cancelled: &impl Fn() -> bool,
) -> TestCommandOutcome {
    let folder = command_folder(checkout, cmd);
    let cargo = is_cargo_test(&cmd.command);
    // Only a gate with a room state folder learns what its commands cost.
    let learn = opts
        .admission
        .as_ref()
        .and_then(admission::Gate::room_state)
        .map(|room_state| admission_costs::Learn {
            room_state,
            folder: &cmd.folder,
        });

    let learn = learn.map(|learn| (learn, cmd.command.as_str()));
    // A retry of only the failed tests needs a first run that ran every test target, so that
    // none goes untested: cargo stops at the first failing one without `--no-fail-fast`.
    let targeted = opts.retry_failed && cargo_test_step(&cmd.command).is_some();
    let script = if targeted && !cmd.command.split_whitespace().any(|w| w == NO_FAIL_FAST) {
        format!("{} {NO_FAIL_FAST}", cmd.command.trim_end())
    } else {
        cmd.command.clone()
    };

    let mut execution = execute(&folder, &script, opts, sandbox, cancelled, learn);
    // A command the kernel killed did not fail a test: run it once more after a pause, without
    // marking it as a retry. A second kill leaves `killed` set for the caller to block on.
    if execution.killed && !execution.timed_out && !cancelled() {
        std::thread::sleep(opts.kill_pause);
        execution = execute(&folder, &script, opts, sandbox, cancelled, learn);
    }
    let mut retried = false;
    let mut first_failure: Option<String> = None;
    let mut counts = None;
    if !execution.success
        && !execution.timed_out
        && !execution.killed
        && opts.retry_failed
        && !cancelled()
    {
        retried = true;
        let mut first = failure_excerpt(cargo, &execution);
        let mut rerun = None;
        if targeted && let Some(names) = execution.tests.retryable() {
            let only = format!("{script} -- --exact {}", names.join(" "));
            // Not learned from: a few tests need less than the whole command.
            let again = execute(&folder, &only, opts, sandbox, cancelled, None);
            // A pass counts only when at least as many tests passed as had failed. A failure
            // that names no test (a harness that rejects the filter) says nothing either.
            let usable = if again.success {
                again.tests.passed >= names.len() as u64
            } else {
                again.timed_out || again.killed || again.tests.retryable().is_some()
            };
            if usable {
                if !first.ends_with('\n') {
                    first.push('\n');
                }
                first.push_str(&format!(
                    "retried only the failed tests: {}\n",
                    names.join(", ")
                ));
                // The totals of the whole run, with the retried tests moved over.
                counts =
                    crate::test_output::counts(&cmd.command, &execution.tail).map(|mut all| {
                        let recovered = all.failed.min(again.tests.passed);
                        all.passed += recovered;
                        all.failed -= recovered;
                        all
                    });
                rerun = Some(again);
            }
        }
        first_failure = Some(first);
        execution = match rerun {
            Some(again) => again,
            None if !cancelled() => execute(&folder, &cmd.command, opts, sandbox, cancelled, learn),
            None => execution,
        };
    }

    let state = if execution.timed_out {
        TestState::TimedOut
    } else if execution.success {
        if retried {
            TestState::PassedOnRetry
        } else {
            TestState::Passed
        }
    } else {
        TestState::Failed
    };

    let counts = counts.or_else(|| crate::test_output::counts(&cmd.command, &execution.tail));
    let excerpt = failure_excerpt(cargo, &execution);

    TestCommandOutcome {
        folder: cmd.folder.clone(),
        command: cmd.command.clone(),
        state,
        status: execution.status,
        timed_out: execution.timed_out,
        killed: execution.killed,
        low_memory: execution.low_memory,
        retried,
        first_failure,
        excerpt,
        counts,
    }
}

/// The excerpt for a run: for a failing cargo test command the `failures` block when there is
/// one, otherwise the output tail.
fn failure_excerpt(cargo: bool, execution: &Execution) -> String {
    if cargo && !execution.success {
        execution
            .failures
            .clone()
            .unwrap_or_else(|| execution.tail.clone())
    } else {
        execution.tail.clone()
    }
}

/// The first line of every check command's shell (issue 245): on Linux it raises the shell's
/// `oom_score_adj` to 500, never lowering it, so cargo, rustc and the tests it starts inherit it and
/// the kernel's OOM killer takes them before the leader's session, its MCP server or the app.
/// Raising needs no privilege; the shell's own builtin writes it, inside a sandbox too. On other
/// Unix systems the file is missing and the line does nothing; Windows gets no line.
#[cfg(unix)]
const OOM_FIRST: &str = "{ read roomia_oom < /proc/self/oom_score_adj && [ \"$roomia_oom\" -lt 500 ] \
     && echo 500 > /proc/self/oom_score_adj; } 2>/dev/null; unset roomia_oom\n";
#[cfg(not(unix))]
const OOM_FIRST: &str = "";

struct Execution {
    success: bool,
    status: Option<i32>,
    timed_out: bool,
    killed: bool,
    low_memory: bool,
    tail: String,
    failures: Option<String>,
    tests: FailedTests,
}

const NO_FAIL_FAST: &str = "--no-fail-fast";

/// The most failed tests retried by name; more than this reruns the whole command.
const MAX_RETRIED_TESTS: usize = 50;

/// What `cargo test` said about its failed tests, read line by line from the whole output.
#[derive(Default)]
struct FailedTests {
    /// The names listed under `failures:`.
    names: Vec<String>,
    listing: bool,
    /// Passed and failed totals of the `test result:` lines.
    passed: u64,
    failed: u64,
    failed_results: usize,
    /// N of `error: N targets failed:`, which only a `--no-fail-fast` run prints.
    failed_targets: usize,
    /// A compile error or a test program that stopped: not every failure has a name.
    unnamed: bool,
    /// Cargo said that a test program was killed by SIGKILL.
    signalled: bool,
}

impl FailedTests {
    fn line(&mut self, line: &str) {
        let line = crate::test_output::strip_ansi(line);
        let line = line.trim_end();
        if line == "failures:" {
            self.listing = true;
            return;
        }
        if self.listing {
            if let Some(name) = line.strip_prefix("    ") {
                self.names.push(name.to_owned());
                return;
            }
            self.listing = false;
        }
        if let Some((_, summary)) = line.split_once("test result: ") {
            let total = |label: &str| {
                summary
                    .split(';')
                    .find_map(|part| part.trim().strip_suffix(label))
                    .and_then(|part| part.split_whitespace().last()?.parse::<u64>().ok())
                    .unwrap_or_default()
            };
            let failed = total(" failed");
            self.passed += total(" passed");
            self.failed += failed;
            self.failed_results += usize::from(failed > 0);
        } else if let Some((count, rest)) = line
            .strip_prefix("error: ")
            .and_then(|rest| rest.split_once(' '))
            && rest.starts_with("target")
            && rest.ends_with("failed:")
        {
            self.failed_targets = count.parse().unwrap_or_default();
        } else if line.starts_with("error: could not compile") {
            self.unnamed = true;
        } else if line.contains("process didn't exit successfully") {
            self.unnamed = true;
            self.signalled |= is_sigkill(line);
        }
    }

    /// The names to run again, only when they account for every failure of the run. Doctests
    /// (their names hold spaces) and anything else a shell could misread give `None`.
    fn retryable(&self) -> Option<Vec<String>> {
        let complete = !self.unnamed
            && self.failed_results > 0
            && self.failed_targets == self.failed_results
            && u64::try_from(self.names.len()) == Ok(self.failed)
            && self.names.len() <= MAX_RETRIED_TESTS
            && self.names.iter().all(|name| {
                !name.is_empty()
                    && name
                        .chars()
                        .all(|c| c.is_alphanumeric() || c == '_' || c == ':')
            });
        complete.then(|| {
            let mut names = self.names.clone();
            names.sort();
            names.dedup();
            names
        })
    }
}

/// How a gate command's output says a process ended by SIGKILL: cargo, Rust's `ExitStatus`
/// (`{}`, then `{:?}`), roomia's own git errors, git, Go and Python's `subprocess`.
const SIGKILL_FORMS: [&str; 7] = [
    "signal: 9, SIGKILL",
    "signal: 9 (SIGKILL)",
    "unix_wait_status(9)",
    "signal 9, SIGKILL",
    "died of signal 9",
    "signal: killed",
    "<Signals.SIGKILL: 9>",
];

fn is_sigkill(text: &str) -> bool {
    SIGKILL_FORMS.iter().any(|form| text.contains(form))
}

/// Keep from the caller's environment only the base allow list and the toolchain variables a
/// build needs, never its credentials. For commands from the room's own files (tests, checks).
pub(crate) fn restrict_build_env(command: &mut Command) {
    let names: Vec<&str> = [
        "RUSTUP_HOME",
        "RUSTUP_TOOLCHAIN",
        "RUSTUP_DIST_SERVER",
        "RUSTUP_UPDATE_ROOT",
        // Other toolchains' homes, so a room's Java, Go, Python or Node tests still build.
        "JAVA_HOME",
        "GOPATH",
        "GOROOT",
        "GOFLAGS",
        "GOMODCACHE",
        "VIRTUAL_ENV",
        "NVM_DIR",
        "PYENV_ROOT",
        // Compilers, linkers and the SDKs they look for.
        "CI",
        "CC",
        "CXX",
        "AR",
        "RUSTFLAGS",
        "RUSTC_WRAPPER",
        "PKG_CONFIG_PATH",
        "LD_LIBRARY_PATH",
        "SDKROOT",
        "DEVELOPER_DIR",
        "MACOSX_DEPLOYMENT_TARGET",
        "INCLUDE",
        "LIB",
        "LIBPATH",
        "CARGO_HOME",
        "CARGO_TARGET_DIR",
        "CARGO_BUILD_JOBS",
        "CARGO_INCREMENTAL",
        "RUST_TEST_THREADS",
    ]
    .to_vec();
    crate::adapter::restrict_env(command, &[], &names);
}

const THREAD_LIMIT_VARS: [&str; 2] = ["RUST_TEST_THREADS", "CARGO_BUILD_JOBS"];

/// The threads of one gate command when `gates` run at once, its own included: an equal share
/// of `cores`, at least 1. `None` for a gate that runs alone, which keeps every core.
fn core_share(cores: usize, gates: usize) -> Option<usize> {
    (gates > 1).then(|| (cores / gates).max(1))
}

/// Adds `RUST_TEST_THREADS` and `CARGO_BUILD_JOBS` to `command` when `threads` is set,
/// leaving any variable already set in `command`'s environment untouched (issue 268).
fn apply_thread_limit(command: &mut Command, threads: Option<usize>) {
    let Some(threads) = threads else {
        return;
    };
    let value = threads.to_string();
    for var in THREAD_LIMIT_VARS {
        set_env_default(command, var, &value);
    }
}

/// Sets `var` on `command` unless its environment already holds it.
fn set_env_default(command: &mut Command, var: &str, value: &str) {
    let windows = cfg!(windows);
    let already_set = command.get_envs().any(|(key, val)| {
        val.is_some()
            && if windows {
                key.eq_ignore_ascii_case(var)
            } else {
                key == var
            }
    });
    if !already_set {
        command.env(var, value);
    }
}

fn execute(
    dir: &Path,
    script: &str,
    opts: &RunOpts,
    sandbox: Option<&dyn Fn(Command) -> Command>,
    cancelled: &impl Fn() -> bool,
    // With the command to learn under, which may differ from `script` by an added flag.
    learn: Option<(admission_costs::Learn<'_>, &str)>,
) -> Execution {
    let mut command = roomia_platform::shell::posix();
    // Merge streams before executing so the output tail keeps its original order.
    command
        .arg("-c")
        .arg(format!("{OOM_FIRST}exec 2>&1\n{script}"))
        .current_dir(dir);
    // Merge tests must not see the caller's credentials: the room's own `opts.env`, then the
    // filter (base allow list and the toolchain variables a build needs), which also strips a
    // proxy login from the room's values.
    command.envs(&opts.env);
    restrict_build_env(&mut command);
    apply_thread_limit(&mut command, opts.gate_test_threads);
    // Incremental state slows a gate build and fills the target folder (#339).
    set_env_default(&mut command, "CARGO_INCREMENTAL", "0");
    if let Some(sandbox) = sandbox {
        command = sandbox(command);
    }

    // Cold or warm is decided as the command starts: a rerun finds the build folder the first
    // run made and is warm.
    let learn = learn.map(|(learn, name)| {
        (
            learn.room_state,
            admission_costs::key_for(learn.folder, dir, name, &opts.env),
        )
    });
    let mut tests = FailedTests::default();
    let mut sampler = None;
    let limit = opts.tail_lines;
    let mut lines: VecDeque<String> = VecDeque::new();
    let mut failures: Option<String> = None;
    let result = spawn_checked_observed(
        command,
        opts.timeout,
        |pid| {
            if learn.is_some() {
                sampler = Some(admission_costs::Sampler::start(pid));
            }
        },
        |line| {
            let text = String::from_utf8_lossy(line).into_owned();
            if limit > 0 {
                if lines.len() == limit {
                    lines.pop_front();
                }
                lines.push_back(text.clone());
            }
            collect_failures(&mut failures, &text);
            tests.line(&text);
            Ok(())
        },
        || {
            ensure!(!cancelled(), "merge cancelled");
            Ok(())
        },
    );
    let peak_mb = sampler.and_then(admission_costs::Sampler::finish);

    let mut killed = false;
    let (success, status, timed_out, mut tail) = match result {
        Ok(output) => {
            killed = !output.status.success()
                && (roomia_platform::process::exit_signal(&output.status).is_some()
                    || output.status.code() == Some(137));
            // The launcher can write to stderr before the shell merges the two streams.
            for line in String::from_utf8_lossy(&output.stderr).split_inclusive('\n') {
                if limit == 0 {
                    break;
                }
                if lines.len() == limit {
                    lines.pop_front();
                }
                lines.push_back(line.to_owned());
            }
            (
                output.status.success(),
                output.status.code(),
                false,
                lines.into_iter().collect(),
            )
        }
        Err(error) => {
            let timed_out = error.downcast_ref::<CallTimeout>().is_some();
            let mut tail: String = lines.into_iter().collect();
            if !timed_out {
                if !tail.is_empty() && !tail.ends_with('\n') {
                    tail.push('\n');
                }
                tail.push_str(&format!("{error:#}\n"));
            }
            (false, None, timed_out, tail)
        }
    };
    // A child killed under the shell (cargo's `signal: 9`, git's `died of signal 9`) leaves the
    // shell alive, so the kill shows only in the output. The targets `--no-fail-fast` runs after
    // a failure can push it out of the tail, so cargo's `failures:` block is read too.
    if !success
        && !timed_out
        && (is_sigkill(&tail) || failures.as_deref().is_some_and(is_sigkill) || tests.signalled)
    {
        killed = true;
    }
    // Read as the command ends, before the kill pause lets other gates finish.
    let low_memory = (killed || timed_out)
        && roomia_platform::memory::available().is_some_and(|free| free < GATE_MEM_FLOOR);
    if timed_out && tail.trim().is_empty() {
        tail = format!("timed out after {:.3} s\n", opts.timeout.as_secs_f64());
    }
    if killed {
        if !tail.is_empty() && !tail.ends_with('\n') {
            tail.push('\n');
        }
        tail.push_str(
            "killed by a signal (SIGKILL): most likely the machine ran out of memory, not a failing test\n",
        );
    }

    // A run that was cut short (out of memory, timeout, cancel) did not reach its real peak, so
    // it teaches nothing. Learning is best effort: a failed write does not fail the test run.
    if let (Some((room_state, key)), Some(peak_mb)) = (&learn, peak_mb)
        && !killed
        && !timed_out
        && !cancelled()
    {
        let _ = admission_costs::record(room_state, key, peak_mb);
    }

    Execution {
        success,
        status,
        timed_out,
        killed,
        low_memory,
        tail,
        failures,
        tests,
    }
}

/// Bytes of cargo's `failures:` block kept per execution. Callers cut the excerpt much shorter;
/// this only bounds memory when a suite prints a lot after a failure.
pub(crate) const FAILURES_BYTES: usize = 64 * 1024;

/// Appends `line` to the `failures:` block once it has started, up to [`FAILURES_BYTES`].
fn collect_failures(failures: &mut Option<String>, line: &str) {
    if failures.is_none() && !line.trim_start().starts_with("failures:") {
        return;
    }
    // The targets that ran after the failing one (`--no-fail-fast`) must not fill the block.
    let test = line.trim_end();
    if test.starts_with("test ") && (test.ends_with(" ... ok") || test.ends_with(" ... ignored")) {
        return;
    }
    let block = failures.get_or_insert_with(String::new);
    if block.len() + line.len() <= FAILURES_BYTES {
        block.push_str(line);
    }
}

fn is_cargo_test(command: &str) -> bool {
    let mut words = command.split_whitespace();
    matches!(words.next(), Some("cargo")) && words.any(|word| word == "test")
}

fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        if component != Component::CurDir {
            out.push(component.as_os_str());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn folders(entries: &[(&str, &str)]) -> BTreeMap<PathBuf, String> {
        entries
            .iter()
            .map(|(folder, command)| (PathBuf::from(folder), command.to_string()))
            .collect()
    }

    fn opts(timeout: Duration, retry_failed: bool, tail_lines: usize) -> RunOpts {
        RunOpts {
            timeout,
            retry_failed,
            kill_pause: Duration::ZERO,
            env: BTreeMap::new(),
            tail_lines,
            admission: None,
            gate_test_threads: None,
        }
    }

    fn cmd(folder: impl Into<PathBuf>, command: &str) -> TestCmd {
        TestCmd {
            folder: folder.into(),
            command: command.into(),
        }
    }

    fn detected<'a>(entries: &'a [(PathBuf, String)], folder: &str) -> Option<&'a str> {
        let folder = PathBuf::from(folder);
        entries
            .iter()
            .find(|(candidate, _)| *candidate == folder)
            .map(|(_, command)| command.as_str())
    }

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

    /// A workspace of `crates/*` plus an excluded `app`. Each crate is `(name, path dependencies)`;
    /// a dependency written as `dev:x` goes in `[dev-dependencies]`, `target:x` in a target table.
    fn fake_workspace(crates: &[(&str, &[&str])]) -> Result<tempfile::TempDir> {
        let dir = tempfile::tempdir()?;
        fs::write(
            dir.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/*\"]\nexclude = [\"app\"]\n",
        )?;
        fs::create_dir_all(dir.path().join("app"))?;
        fs::write(dir.path().join("app/Cargo.toml"), "[workspace]\n")?;
        for (name, deps) in crates {
            let mut manifest = format!("[package]\nname = \"{name}\"\n");
            for dep in *deps {
                let (table, dep) = match dep.split_once(':') {
                    Some(("dev", dep)) => ("dev-dependencies", dep),
                    Some(("target", dep)) => ("target.'cfg(unix)'.dependencies", dep),
                    _ => ("dependencies", *dep),
                };
                manifest += &format!("[{table}]\n{dep} = {{ path = \"../{dep}\" }}\n");
            }
            let folder = dir.path().join("crates").join(name);
            fs::create_dir_all(&folder)?;
            fs::write(folder.join("Cargo.toml"), manifest)?;
        }
        Ok(dir)
    }

    /// A second Cargo workspace at `app/`, excluded from the root one. Each member is
    /// `(name, path dependencies)`; a dependency is written the way this repository does, as
    /// `dep.workspace = true` with the path in `[workspace.dependencies]`, so the test covers
    /// resolving inherited paths across the workspace boundary.
    fn fake_app_workspace(
        dir: &tempfile::TempDir,
        members: &[(&str, &[(&str, &str)])],
    ) -> std::io::Result<()> {
        let mut manifest = String::from("[workspace]\nmembers = [");
        for (name, _) in members {
            manifest += &format!("\"{name}\", ");
        }
        manifest += "]\n\n[workspace.dependencies]\n";
        for (_, deps) in members {
            for (dep, path) in *deps {
                manifest += &format!("{dep} = {{ path = \"{path}\" }}\n");
            }
        }
        fs::write(dir.path().join("app/Cargo.toml"), manifest)?;
        for (name, deps) in members {
            let mut member = format!("[package]\nname = \"{name}\"\n[dependencies]\n");
            for (dep, _) in *deps {
                member += &format!("{dep}.workspace = true\n");
            }
            let folder = dir.path().join("app").join(name);
            fs::create_dir_all(&folder)?;
            fs::write(folder.join("Cargo.toml"), member)?;
        }
        Ok(())
    }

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
    fn a_cancel_before_every_command_ran_is_unverified() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let options = opts(Duration::from_secs(5), false, 40);

        let none_ran = run_cancellable(dir.path(), &[cmd("", "true")], &options, None, || true);
        assert_eq!(none_ran.state, TestState::Unverified);
        assert!(none_ran.commands.is_empty());
        assert!(!none_ran.is_passed());
        assert!(
            none_ran
                .reason
                .is_some_and(|reason| reason.contains("cancelled"))
        );

        let all_ran = run_cancellable(
            dir.path(),
            &[cmd("", "true"), cmd("", "true")],
            &options,
            None,
            || false,
        );
        assert_eq!(all_ran.state, TestState::Passed);
        assert_eq!(all_ran.reason, None);
        Ok(())
    }

    #[test]
    fn cancel_before_acquire_removes_waiting_mark() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let gate = admission::Gate {
            dir: dir.path().join("admission"),
            policy: admission::Policy::default(),
            max_parallel: 1,
            yields: false,
        };
        assert_eq!(admission::running_gates(&gate), 0);
        let mark = gate.dir.join(format!("{}.waiting", std::process::id()));
        assert!(mark.exists());

        let mut options = opts(Duration::from_secs(5), false, 40);
        options.admission = Some(gate);
        let outcome = run_cancellable(dir.path(), &[cmd("", "true")], &options, None, || true);
        assert_eq!(outcome.state, TestState::Unverified);
        assert!(outcome.commands.is_empty());
        assert!(!mark.exists());
        Ok(())
    }

    /// Another gate holds the only slot before each command, so both commands queue.
    #[cfg(unix)]
    #[test]
    fn a_run_keeps_its_admission_place_across_commands() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let gate = admission::Gate {
            dir: dir.path().join("admission"),
            policy: admission::Policy::default(),
            max_parallel: 1,
            yields: true,
        };
        fs::create_dir_all(&gate.dir)?;
        let mut holder = Command::new("sleep").arg("30").spawn()?;
        let entry = gate.dir.join(holder.id().to_string());
        let queued = gate.dir.join(format!("{}.queued", std::process::id()));
        let hold = || fs::write(&entry, "1 0\n").unwrap();
        let places = std::cell::RefCell::new(Vec::new());
        let ended = std::cell::Cell::new(0);
        let mut options = opts(Duration::from_secs(5), false, 40);
        options.admission = Some(gate);
        hold();

        let outcome = run_with_progress(
            dir.path(),
            &[cmd("", "true"), cmd("", "true")],
            &options,
            None,
            || false,
            |_| hold(),
            |_| ended.set(ended.get() + 1),
            |_| {
                let mark = fs::read_to_string(&queued).unwrap();
                let arrived = mark.split_whitespace().nth(3).map(str::to_owned);
                places.borrow_mut().push(arrived);
                fs::remove_file(&entry).unwrap();
            },
        );
        holder.kill()?;
        holder.wait()?;

        assert_eq!(outcome.state, TestState::Passed);
        let places = places.borrow();
        assert_eq!(places.len(), 2);
        assert!(places[0].is_some());
        assert_eq!(places[0], places[1]);
        assert_eq!(ended.get(), 2);
        Ok(())
    }

    /// The gate takes one slot for the whole run: it is held when every command starts and
    /// freed when the run ends, so several commands cannot deadlock on their own slot and the
    /// cap counts the gate once, not once per command (issue 268).
    #[test]
    fn a_gate_holds_one_slot_for_all_its_commands() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let room = tempfile::tempdir()?;
        let mut options = gate_in(room.path());
        options.admission.as_mut().unwrap().max_parallel = 1;
        let slot = options
            .admission
            .as_ref()
            .unwrap()
            .dir
            .join(format!("{}.slot", std::process::id()));
        let held_at_start = std::cell::Cell::new(0);
        let outcome = run_with_progress(
            dir.path(),
            &[cmd("", "true"), cmd("", "true")],
            &options,
            None,
            || false,
            |_| {
                if slot.exists() {
                    held_at_start.set(held_at_start.get() + 1);
                }
            },
            |_| {},
            |_| {},
        );
        assert_eq!(outcome.state, TestState::Passed);
        assert_eq!(held_at_start.get(), 2);
        assert!(!slot.exists());
        Ok(())
    }

    #[test]
    fn a_cancel_between_commands_is_unverified() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let stop = dir.path().join("stop");
        let outcome = run_cancellable(
            dir.path(),
            &[cmd("", "touch stop"), cmd("", "true")],
            &opts(Duration::from_secs(5), false, 40),
            None,
            || stop.exists(),
        );
        assert_eq!(outcome.commands.len(), 1);
        // The cancel can also land while `touch` is still running, which fails that command.
        assert!(
            matches!(outcome.state, TestState::Unverified | TestState::Failed),
            "state was {:?}",
            outcome.state
        );
        assert!(!outcome.is_passed());
        Ok(())
    }

    #[test]
    fn the_failures_block_is_capped() {
        let mut failures = None;
        collect_failures(&mut failures, "before\n");
        assert_eq!(failures, None);
        collect_failures(&mut failures, "failures:\n");
        let line = "x".repeat(1023) + "\n";
        for _ in 0..1000 {
            collect_failures(&mut failures, &line);
        }
        let block = failures.unwrap_or_default();
        assert!(block.starts_with("failures:\n"));
        assert!(block.len() <= FAILURES_BYTES, "kept {} bytes", block.len());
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
        assert_eq!(detected(&found, ""), Some("cargo test --workspace"));
        assert_eq!(detected(&found, "plain"), Some("cargo test"));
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
            Some("cargo test --workspace")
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

    #[test]
    fn run_passes() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let outcome = run(
            dir.path(),
            &[cmd("", "true")],
            &opts(Duration::from_secs(5), true, 40),
        );
        assert_eq!(outcome.state, TestState::Passed);
        assert_eq!(outcome.commands.len(), 1);
        assert_eq!(outcome.commands[0].status, Some(0));
        assert!(outcome.commands[0].first_failure.is_none());
        Ok(())
    }

    #[test]
    fn fail_then_pass_is_passed_on_retry() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let outcome = run(
            dir.path(),
            &[cmd(
                "",
                "if [ -f marker ]; then exit 0; else touch marker; echo first-broke; exit 1; fi",
            )],
            &opts(Duration::from_secs(5), true, 40),
        );
        assert_eq!(outcome.state, TestState::PassedOnRetry);
        assert!(outcome.commands[0].retried);
        assert_eq!(outcome.commands[0].status, Some(0));
        let first = outcome.commands[0]
            .first_failure
            .clone()
            .unwrap_or_default();
        assert!(first.contains("first-broke"), "{first:?}");
        assert!(!outcome.commands[0].excerpt.contains("first-broke"));
        Ok(())
    }

    /// Comms C12: a gate command the kernel kills (SIGKILL, as the OOM killer does) is told
    /// apart from a failing test.
    #[test]
    #[cfg_attr(not(unix), ignore = "POSIX signals; Windows has no kill -9")]
    fn a_sigkilled_command_reads_as_out_of_memory() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let outcome = run(
            dir.path(),
            &[cmd("", "echo building; kill -9 $$")],
            &opts(Duration::from_secs(5), false, 40),
        );
        assert_eq!(outcome.state, TestState::Failed);
        assert!(outcome.commands[0].killed);
        assert!(outcome.killed());
        assert!(
            outcome.excerpt.contains("ran out of memory"),
            "{}",
            outcome.excerpt
        );
        let failed = run(
            dir.path(),
            &[cmd("", "exit 1")],
            &opts(Duration::from_secs(5), false, 40),
        );
        assert!(!failed.commands[0].killed && !failed.killed());
        Ok(())
    }

    /// Issue 245: what a gate command starts is the OOM killer's first choice, never lowered.
    #[test]
    #[cfg_attr(not(target_os = "linux"), ignore = "oom_score_adj is Linux only")]
    fn gate_commands_raise_their_oom_score_adj() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let outcome = run(
            dir.path(),
            &[cmd(
                "",
                "cat /proc/self/oom_score_adj; echo \"left:${roomia_oom-unset}\"",
            )],
            &opts(Duration::from_secs(5), false, 40),
        );
        assert_eq!(outcome.state, TestState::Passed, "{}", outcome.excerpt);
        let excerpt = &outcome.commands[0].excerpt;
        let adj: i32 = excerpt.lines().next().unwrap_or("").trim().parse().unwrap();
        let before: i32 = std::fs::read_to_string("/proc/self/oom_score_adj")?
            .trim()
            .parse()
            .unwrap();
        assert_eq!(adj, before.max(500), "{excerpt}");
        assert!(excerpt.contains("left:unset"), "{excerpt}");
        Ok(())
    }

    /// A gate command killed once by a signal runs again without counting as a retry.
    #[test]
    #[cfg_attr(not(unix), ignore = "POSIX signals; Windows has no kill -9")]
    fn a_command_killed_once_passes_on_the_rerun_without_a_retry() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let script = "if [ -f marker ]; then echo ok; else touch marker; kill -9 $$; fi";
        let outcome = run(
            dir.path(),
            &[cmd("", script)],
            &opts(Duration::from_secs(5), true, 40),
        );
        assert_eq!(outcome.state, TestState::Passed);
        assert!(!outcome.commands[0].retried);
        assert!(!outcome.killed());
        Ok(())
    }

    /// A child killed under the shell shows only as `signal: 9` in the output.
    #[test]
    fn a_child_killed_by_signal_9_is_told_from_a_failing_test() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        for line in [
            "error: process exited unexpectedly (signal: 9, SIGKILL: kill)",
            "git -c failed (signal: 9 (SIGKILL))",
            "status: ExitStatus(unix_wait_status(9))",
            "git was killed by a signal (signal 9, SIGKILL).",
            "error: git-upload-pack died of signal 9",
            "go: signal: killed",
            "CalledProcessError: died with <Signals.SIGKILL: 9>.",
        ] {
            let script = format!("echo '{line}'; exit 101");
            let outcome = run(
                dir.path(),
                &[cmd("", &script)],
                &opts(Duration::from_secs(5), true, 40),
            );
            assert_eq!(outcome.state, TestState::Failed);
            assert!(outcome.commands[0].killed && !outcome.commands[0].retried);
            assert!(outcome.killed());
        }
        Ok(())
    }

    #[test]
    fn a_kill_pushed_out_of_the_tail_is_read_from_the_failures_block() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let script = "echo 'failures:'; echo 'git failed (signal: 9 (SIGKILL))'; \
                      echo one; echo two; echo three; exit 101";
        let outcome = run(
            dir.path(),
            &[cmd("", script)],
            &opts(Duration::from_secs(5), false, 2),
        );
        assert!(outcome.commands[0].killed, "{}", outcome.excerpt);
        Ok(())
    }

    #[test]
    fn gates_side_by_side_share_the_cores() {
        assert_eq!(core_share(16, 0), None);
        assert_eq!(core_share(16, 1), None);
        assert_eq!(core_share(16, 2), Some(8));
        assert_eq!(core_share(16, 3), Some(5));
        assert_eq!(core_share(1, 2), Some(1));
    }

    #[test]
    fn a_gate_beside_another_limits_its_commands() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let room = tempfile::tempdir()?;
        let mut options = gate_in(room.path());
        let gate = options.admission.as_mut().unwrap();
        gate.policy = admission::Policy {
            reserve_desktop_mb: 0,
            max_cpu_pressure: f64::INFINITY,
            max_mem_pressure: f64::INFINITY,
        };
        // The slot and ledger entry of another live gate.
        fs::create_dir_all(&gate.dir)?;
        let mut other = Command::new("sleep").arg("30").spawn()?;
        fs::write(gate.dir.join(format!("{}.slot", other.id())), "0 0\n")?;
        fs::write(gate.dir.join(other.id().to_string()), "1 0\n")?;

        let script =
            "printf 'T=%s J=%s\\n' \"${RUST_TEST_THREADS-unset}\" \"${CARGO_BUILD_JOBS-unset}\"";
        let outcome = run(dir.path(), &[cmd("", script)], &options);
        other.kill()?;
        other.wait()?;

        let share = core_share(std::thread::available_parallelism()?.get(), 2)
            .unwrap_or_default()
            .to_string();
        let expected = |name: &str| std::env::var(name).unwrap_or_else(|_| share.clone());
        assert_eq!(
            outcome.excerpt.trim(),
            format!(
                "T={} J={}",
                expected("RUST_TEST_THREADS"),
                expected("CARGO_BUILD_JOBS")
            )
        );
        Ok(())
    }

    /// Runs `cargo test` with a fake cargo that logs its arguments to `args`. It fails with
    /// `failure` unless the arguments filter by name, and then does `rerun`.
    #[cfg(unix)]
    fn retry_with_fake_cargo(
        failure: &str,
        rerun: &str,
    ) -> std::io::Result<(TestOutcome, Vec<String>)> {
        let dir = tempfile::tempdir()?;
        let bin = tempfile::tempdir()?;
        let cargo = bin.path().join("cargo");
        fs::write(
            &cargo,
            format!(
                "#!/bin/sh\necho \"$*\" >> args\ncase \"$*\" in\n*--exact*)\n{rerun}\n;;\n\
                 *)\ncat <<'END'\n{failure}\nEND\nexit 101\n;;\nesac\n"
            ),
        )?;
        fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755))?;
        let path = std::env::var("PATH").unwrap_or_default();
        let mut options = opts(Duration::from_secs(5), true, 40);
        options.env.insert(
            "PATH".to_string(),
            format!("{}:{path}", bin.path().display()),
        );
        let outcome = run(dir.path(), &[cmd("", "cargo test --workspace")], &options);
        let args = fs::read_to_string(dir.path().join("args"))?;
        Ok((outcome, args.lines().map(str::to_owned).collect()))
    }

    #[cfg(unix)]
    const ONE_FAILED: &str = "failures:

---- a::breaks stdout ----
boom

failures:
    a::breaks

test result: FAILED. 4 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out
error: 1 target failed:
    `--lib`";

    #[cfg(unix)]
    #[test]
    fn only_the_failed_tests_are_retried() -> std::io::Result<()> {
        let (outcome, args) = retry_with_fake_cargo(
            ONE_FAILED,
            "echo 'test result: ok. 1 passed; 0 failed; 0 ignored'",
        )?;
        assert_eq!(outcome.state, TestState::PassedOnRetry);
        assert_eq!(
            args,
            [
                "test --workspace --no-fail-fast",
                "test --workspace --no-fail-fast -- --exact a::breaks"
            ]
        );
        assert_eq!(
            outcome.counts,
            Some(TestCounts {
                passed: 5,
                failed: 0,
                ignored: 0,
            })
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_retry_that_fails_again_stays_failed() -> std::io::Result<()> {
        let (outcome, args) = retry_with_fake_cargo(
            ONE_FAILED,
            &format!("cat <<'END'\n{ONE_FAILED}\nEND\nexit 101"),
        )?;
        assert_eq!(outcome.state, TestState::Failed);
        assert_eq!(args.len(), 2);
        Ok(())
    }

    /// A retry that ran no test is no pass, and a failure without names cannot be filtered:
    /// both rerun the whole command.
    #[cfg(unix)]
    #[test]
    fn the_whole_command_is_retried_when_the_names_do_not_do() -> std::io::Result<()> {
        let (_, args) = retry_with_fake_cargo(
            ONE_FAILED,
            "echo 'test result: ok. 0 passed; 0 failed; 0 ignored'",
        )?;
        assert_eq!(args.last().map(String::as_str), Some("test --workspace"));
        assert_eq!(args.len(), 3);

        for failure in [
            "error: could not compile `a` due to 1 previous error".to_owned(),
            // A second target died without naming its tests.
            ONE_FAILED.replace("1 target failed", "2 targets failed"),
            ONE_FAILED.replace("a::breaks", "src/lib.rs - a (line 3)"),
        ] {
            let (_, args) = retry_with_fake_cargo(&failure, "exit 0")?;
            assert_eq!(
                args,
                ["test --workspace --no-fail-fast", "test --workspace"],
                "{failure}"
            );
        }
        Ok(())
    }

    #[test]
    #[cfg_attr(not(unix), ignore = "POSIX signals; Windows has no kill -9")]
    fn a_command_killed_every_time_stays_killed() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let outcome = run(
            dir.path(),
            &[cmd("", "echo run >> runs; kill -9 $$")],
            &opts(Duration::from_secs(5), true, 40),
        );
        assert!(outcome.killed());
        assert!(!outcome.commands[0].retried);
        assert_eq!(
            fs::read_to_string(dir.path().join("runs"))?.lines().count(),
            2
        );
        Ok(())
    }

    fn gate_in(room: &Path) -> RunOpts {
        RunOpts {
            admission: Some(admission::Gate {
                dir: room.join("admission"),
                policy: admission::Policy::default(),
                max_parallel: 0,
                yields: false,
            }),
            ..opts(Duration::from_secs(10), false, 40)
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_gate_command_records_its_peak_memory() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let room = tempfile::tempdir()?;
        let outcome = run(dir.path(), &[cmd(".", "sleep 1")], &gate_in(room.path()));
        assert_eq!(outcome.state, TestState::Passed);
        let costs = admission_costs::load(room.path());
        let entry = costs.get(".|sleep 1|warm").expect("a recorded peak");
        assert_eq!(entry.samples, 1);
        assert!(entry.peaks[0] > 0, "{entry:?}");
        Ok(())
    }

    #[test]
    #[cfg_attr(not(unix), ignore = "POSIX signals; Windows has no kill -9")]
    fn a_command_cut_short_by_a_signal_records_nothing() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let room = tempfile::tempdir()?;
        let outcome = run(
            dir.path(),
            &[cmd(".", "sleep 1; kill -9 $$")],
            &gate_in(room.path()),
        );
        assert!(outcome.killed());
        assert_eq!(admission_costs::load(room.path()), Default::default());
        Ok(())
    }

    #[test]
    fn the_gate_reserves_what_the_room_learned() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let room = tempfile::tempdir()?;
        let mut opts = gate_in(room.path());
        // An empty value ignores a CARGO_TARGET_DIR of the machine running the test.
        opts.env
            .insert("CARGO_TARGET_DIR".to_owned(), String::new());
        let gate = opts.admission.as_ref().unwrap();
        let command = cmd(".", "cargo test");
        assert_eq!(
            command_cost(dir.path(), &command, &opts, gate),
            admission::default_cost("rust")
        );
        // No target folder yet: cold.
        let key = admission_costs::key(Path::new("."), "cargo test", true);
        for _ in 0..3 {
            admission_costs::record(room.path(), &key, 2000).unwrap();
        }
        let cost = command_cost(dir.path(), &command, &opts, gate);
        assert_eq!((cost.peak_mb, cost.learned_runs), (2200, 3));
        // With a target folder the same command is warm, with no history of its own.
        fs::create_dir(dir.path().join("target"))?;
        assert_eq!(
            command_cost(dir.path(), &command, &opts, gate),
            admission::default_cost("rust")
        );
        Ok(())
    }

    #[test]
    fn a_normal_failure_is_retried_and_not_killed() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let outcome = run(
            dir.path(),
            &[cmd("", "echo run >> runs; exit 1")],
            &opts(Duration::from_secs(5), true, 40),
        );
        assert_eq!(outcome.state, TestState::Failed);
        assert!(outcome.commands[0].retried && !outcome.commands[0].killed);
        assert!(!outcome.killed());
        assert_eq!(
            fs::read_to_string(dir.path().join("runs"))?.lines().count(),
            2
        );
        Ok(())
    }

    #[test]
    fn fail_twice_is_failed() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let outcome = run(
            dir.path(),
            &[cmd("", "echo boom; exit 1")],
            &opts(Duration::from_secs(5), true, 40),
        );
        assert_eq!(outcome.state, TestState::Failed);
        assert!(outcome.commands[0].retried);
        assert!(outcome.excerpt.contains("boom"));
        assert_eq!(outcome.counts, None);
        Ok(())
    }

    #[test]
    fn timeout_is_not_retried() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let outcome = run(
            dir.path(),
            &[cmd("", "echo before; sleep 5")],
            &opts(Duration::from_millis(150), true, 40),
        );
        assert_eq!(outcome.state, TestState::TimedOut);
        assert!(outcome.commands[0].timed_out);
        assert!(!outcome.commands[0].retried);
        assert!(outcome.excerpt.contains("before"));
        Ok(())
    }

    #[test]
    fn tail_keeps_order_with_merged_streams() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let outcome = run(
            dir.path(),
            &[cmd("", "echo one; echo two >&2; echo three; exit 1")],
            &opts(Duration::from_secs(5), false, 10),
        );
        assert_eq!(outcome.state, TestState::Failed);
        let one = outcome.excerpt.find("one").unwrap();
        let two = outcome.excerpt.find("two").unwrap();
        let three = outcome.excerpt.find("three").unwrap();
        assert!(one < two && two < three, "tail was: {}", outcome.excerpt);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn cargo_counts_and_failures_excerpt() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let bin = tempfile::tempdir()?;
        let cargo = bin.path().join("cargo");
        fs::write(
            &cargo,
            "#!/bin/sh\n\
             echo 'running 1 test'\n\
             echo 'test result: ok. 1 passed; 1 failed; 2 ignored; 0 measured; 0 filtered out'\n\
             echo 'failures:'\n\
             echo ''\n\
             echo '---- my_test stdout ----'\n\
             echo 'boom'\n\
             exit 1\n",
        )?;
        let mut permissions = fs::metadata(&cargo)?.permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&cargo, permissions)?;

        let mut env = BTreeMap::new();
        let path = std::env::var("PATH").unwrap_or_default();
        env.insert(
            "PATH".to_string(),
            format!("{}:{path}", bin.path().display()),
        );
        let options = RunOpts {
            timeout: Duration::from_secs(5),
            retry_failed: false,
            kill_pause: Duration::ZERO,
            env,
            tail_lines: 40,
            admission: None,
            gate_test_threads: None,
        };
        let outcome = run(dir.path(), &[cmd("", "cargo test")], &options);
        assert_eq!(outcome.state, TestState::Failed);
        assert_eq!(
            outcome.counts,
            Some(TestCounts {
                passed: 1,
                failed: 1,
                ignored: 2,
            })
        );
        assert!(outcome.excerpt.contains("failures:"));
        assert!(outcome.excerpt.contains("my_test"));
        assert!(outcome.excerpt.contains("boom"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn other_runners_fill_in_counts() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let bin = tempfile::tempdir()?;
        let pytest = bin.path().join("pytest");
        fs::write(
            &pytest,
            "#!/bin/sh\n\
             echo 'tests/test_calc.py .F.s'\n\
             echo '==== 1 failed, 2 passed, 1 skipped in 0.04s ===='\n\
             exit 1\n",
        )?;
        fs::set_permissions(&pytest, fs::Permissions::from_mode(0o755))?;
        let mut env = BTreeMap::new();
        let path = std::env::var("PATH").unwrap_or_default();
        env.insert(
            "PATH".to_string(),
            format!("{}:{path}", bin.path().display()),
        );
        let options = RunOpts {
            timeout: Duration::from_secs(5),
            retry_failed: false,
            kill_pause: Duration::ZERO,
            env,
            tail_lines: 40,
            admission: None,
            gate_test_threads: None,
        };
        let outcome = run(dir.path(), &[cmd("", "pytest -q")], &options);
        assert_eq!(outcome.state, TestState::Failed);
        assert_eq!(
            outcome.counts,
            Some(TestCounts {
                passed: 2,
                failed: 1,
                ignored: 1,
            })
        );
        Ok(())
    }

    #[test]
    fn unknown_runner_output_has_no_counts() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let outcome = run(
            dir.path(),
            &[cmd(
                "",
                "echo 'test result: ok. 1 passed; 0 failed; 0 ignored'; true",
            )],
            &opts(Duration::from_secs(5), false, 40),
        );
        assert_eq!(outcome.state, TestState::Passed);
        assert_eq!(outcome.counts, None);
        Ok(())
    }

    #[test]
    fn no_commands_is_unverified() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let outcome = run(dir.path(), &[], &RunOpts::default());
        assert_eq!(outcome.state, TestState::Unverified);
        assert!(
            outcome
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("no test command"))
        );
        Ok(())
    }

    fn command_env(command: &Command, name: &str) -> Option<String> {
        command
            .get_envs()
            .find(|(key, _)| *key == name)
            .and_then(|(_, val)| val.map(|v| v.to_string_lossy().into_owned()))
    }

    #[test]
    fn apply_thread_limit_sets_missing_vars_and_keeps_existing_ones() {
        let mut unset = Command::new("sh");
        apply_thread_limit(&mut unset, None);
        assert_eq!(command_env(&unset, "RUST_TEST_THREADS"), None);
        assert_eq!(command_env(&unset, "CARGO_BUILD_JOBS"), None);

        let mut capped = Command::new("sh");
        apply_thread_limit(&mut capped, Some(3));
        assert_eq!(
            command_env(&capped, "RUST_TEST_THREADS").as_deref(),
            Some("3")
        );
        assert_eq!(
            command_env(&capped, "CARGO_BUILD_JOBS").as_deref(),
            Some("3")
        );

        let mut partial = Command::new("sh");
        partial.env("RUST_TEST_THREADS", "7");
        partial.env_remove("CARGO_BUILD_JOBS");
        apply_thread_limit(&mut partial, Some(3));
        assert_eq!(
            command_env(&partial, "RUST_TEST_THREADS").as_deref(),
            Some("7")
        );
        assert_eq!(
            command_env(&partial, "CARGO_BUILD_JOBS").as_deref(),
            Some("3")
        );

        let mut jobs_set = Command::new("sh");
        jobs_set.env("CARGO_BUILD_JOBS", "5");
        jobs_set.env_remove("RUST_TEST_THREADS");
        apply_thread_limit(&mut jobs_set, Some(3));
        assert_eq!(
            command_env(&jobs_set, "RUST_TEST_THREADS").as_deref(),
            Some("3")
        );
        assert_eq!(
            command_env(&jobs_set, "CARGO_BUILD_JOBS").as_deref(),
            Some("5")
        );
    }

    #[test]
    fn gate_commands_build_without_incremental_unless_it_is_set() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let script = "printf 'I=%s\\n' \"${CARGO_INCREMENTAL-unset}\"";

        // The user's own value wins; CI sets it to 0.
        let inherited = std::env::var("CARGO_INCREMENTAL").ok();
        let mut options = opts(Duration::from_secs(5), false, 40);
        let outcome = run(dir.path(), &[cmd("", script)], &options);
        assert_eq!(outcome.state, TestState::Passed);
        assert_eq!(
            outcome.excerpt.trim(),
            format!("I={}", inherited.as_deref().unwrap_or("0"))
        );

        // The room's value wins over both.
        options
            .env
            .insert("CARGO_INCREMENTAL".to_string(), "1".to_string());
        let outcome = run(dir.path(), &[cmd("", script)], &options);
        assert_eq!(outcome.state, TestState::Passed);
        assert_eq!(outcome.excerpt.trim(), "I=1");
        Ok(())
    }

    #[test]
    fn gate_test_threads_sets_child_env_unless_already_present() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let script =
            "printf 'T=%s J=%s\\n' \"${RUST_TEST_THREADS-unset}\" \"${CARGO_BUILD_JOBS-unset}\"";
        // Set when the user sets them, or when this test runs in a gate beside another.
        let inherited_threads = std::env::var("RUST_TEST_THREADS").ok();
        let inherited_jobs = std::env::var("CARGO_BUILD_JOBS").ok();

        let unset = opts(Duration::from_secs(5), false, 40);
        let outcome = run(dir.path(), &[cmd("", script)], &unset);
        assert_eq!(outcome.state, TestState::Passed);
        let expected_unset = format!(
            "T={} J={}",
            inherited_threads.as_deref().unwrap_or("unset"),
            inherited_jobs.as_deref().unwrap_or("unset")
        );
        assert_eq!(outcome.excerpt.trim(), expected_unset);

        let mut capped = opts(Duration::from_secs(5), false, 40);
        capped.gate_test_threads = Some(3);
        let outcome = run(dir.path(), &[cmd("", script)], &capped);
        assert_eq!(outcome.state, TestState::Passed);
        let expected_capped = format!(
            "T={} J={}",
            inherited_threads.as_deref().unwrap_or("3"),
            inherited_jobs.as_deref().unwrap_or("3")
        );
        assert_eq!(outcome.excerpt.trim(), expected_capped);

        let mut preset = opts(Duration::from_secs(5), false, 40);
        preset.gate_test_threads = Some(3);
        preset
            .env
            .insert("RUST_TEST_THREADS".to_owned(), "7".to_owned());
        preset
            .env
            .insert("CARGO_BUILD_JOBS".to_owned(), "5".to_owned());
        let outcome = run(dir.path(), &[cmd("", script)], &preset);
        assert_eq!(outcome.state, TestState::Passed);
        assert_eq!(outcome.excerpt.trim(), "T=7 J=5");
        Ok(())
    }
}
