//! Which job of a failed batch the test output points to (#350 slice 6a).
//!
//! [`find_culprit`] reads the output of the failed cargo commands and matches every compile
//! error and failing test against the files each job changed and the tests it added. It answers
//! with one job only when all of them point to that job. Any doubt gives no job and the reason.

use std::{
    collections::BTreeSet,
    path::{Component, Path, PathBuf},
};

use crate::{
    merge_queue::LOG_TAIL_LINES,
    test_output,
    test_runner::{
        CASE_TIMED_OUT, CUT_OUTPUT, FAILURES_BYTES, Probe, TestCommandOutcome, TestState,
    },
};

/// An output this close to [`FAILURES_BYTES`] may have lost lines of the `failures:` block.
const CUT_MARGIN: usize = 4096;

/// What one job of the batch changed.
#[derive(Debug, Clone)]
pub(crate) struct Member {
    /// The files its own change touches, relative to the workspace.
    pub files: Vec<PathBuf>,
    pub tests: Vec<AddedTest>,
}

/// A test function a job's diff added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AddedTest {
    pub file: PathBuf,
    /// The function name, without its modules.
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Culprit {
    /// `members[index]`, and what points at it.
    Member { index: usize, why: String },
    /// No single job, and why.
    Unknown(String),
}

/// One thing that failed in a command's output. A place is `path:line:column` as printed.
enum Failure {
    /// A compile error with every location its diagnostic shows.
    Error { title: String, places: Vec<String> },
    Test {
        /// The test program, as cargo-nextest names it: the package, then `::` and the target
        /// unless it is the library (`roomia-core`, `roomia-cli::mcp`, `roomia-cli::bin/roomia`).
        /// `None` when cargo ran the test, which prints no program beside the name.
        binary: Option<String>,
        name: String,
        /// Where its threads panicked.
        panics: Vec<String>,
        /// The diagnostic locations of a failing doctest.
        notes: Vec<String>,
        /// The `path:line` places the Unix guard test lists in its panic message.
        listed: Vec<String>,
    },
}

/// The test whose panic message lists the files at fault, one `path:line: marker` per line.
const UNIX_GUARD: &str = "unix_code_is_guarded_outside_platform";

/// Names the job that broke the test run of `commands`, which ran in `checkout`. `cargo_root`
/// gives, for a command's folder, the folder cargo's relative paths start at.
pub(crate) fn find_culprit(
    commands: &[TestCommandOutcome],
    checkout: &Path,
    cargo_root: impl Fn(&Path) -> PathBuf,
    members: &[Member],
) -> Culprit {
    match single_job(commands, checkout, cargo_root, members) {
        Ok((index, why)) => Culprit::Member { index, why },
        Err(why) => Culprit::Unknown(why),
    }
}

/// The tests to run by themselves while looking for the job that broke a batch: those of the one
/// failed command of `commands`. `None` when they cannot all be read from its output with their
/// test program, as after a compile error, a time limit, a kill or a run without cargo-nextest.
pub(crate) fn failing_cases(commands: &[TestCommandOutcome]) -> Option<Probe> {
    let mut failed = commands.iter().filter(|command| {
        !matches!(
            command.state,
            TestState::Passed | TestState::PassedOnRetry | TestState::Skipped
        )
    });
    let command = failed.next()?;
    if failed.next().is_some()
        || command.state != TestState::Failed
        || command.timed_out
        || command.killed
        || command.low_memory
    {
        return None;
    }
    let mut probe = Probe {
        folder: command.folder.clone(),
        command: command.command.clone(),
        cases: BTreeSet::new(),
        doctests: Vec::new(),
    };
    for failure in read(&command.excerpt).ok()? {
        match failure {
            Failure::Test {
                binary: Some(binary),
                name,
                ..
            } => {
                probe.cases.insert((binary, name));
            }
            Failure::Test { name, .. } if name.contains("(line ") => probe.doctests.push(name),
            _ => return None,
        }
    }
    Some(probe)
}

fn single_job(
    commands: &[TestCommandOutcome],
    checkout: &Path,
    cargo_root: impl Fn(&Path) -> PathBuf,
    members: &[Member],
) -> Result<(usize, String), String> {
    let mut found = None;
    let mut evidence: Vec<String> = Vec::new();
    for command in commands {
        if matches!(
            command.state,
            TestState::Passed | TestState::PassedOnRetry | TestState::Skipped
        ) {
            continue;
        }
        let shown = &command.command;
        if command.state != TestState::Failed
            || command.timed_out
            || command.killed
            || command.low_memory
        {
            return Err(format!(
                "`{shown}` timed out, was killed or ran out of memory"
            ));
        }
        if !plain_cargo(shown) {
            return Err(format!(
                "`{shown}` is not a plain cargo command, so the paths it prints cannot be mapped"
            ));
        }
        let root = cargo_root(&command.folder);
        let root = if root.is_absolute() {
            root.strip_prefix(checkout)
                .map_err(|_| format!("`{shown}` ran outside the checkout"))?
        } else {
            &root
        };
        // The run before the retry must agree too: a flaky test could stand in either one.
        for output in command.first_failure.iter().chain([&command.excerpt]) {
            for failure in read(output).map_err(|why| format!("`{shown}`: {why}"))? {
                let (index, what) = attribute(&failure, checkout, root, members)?;
                if found.is_some_and(|other| other != index) {
                    return Err(format!(
                        "the failures point to different jobs ({} and {what})",
                        evidence.join(", ")
                    ));
                }
                found = Some(index);
                if !evidence.contains(&what) {
                    evidence.push(what);
                }
            }
        }
    }
    let index = found.ok_or_else(|| "no test command failed".to_owned())?;
    let more = match evidence.len() {
        1 => String::new(),
        all => format!(" (and {} more)", all - 1),
    };
    Ok((index, format!("{}{more}", evidence[0])))
}

/// The one job a failure points to, with the words that say what failed.
fn attribute(
    failure: &Failure,
    checkout: &Path,
    root: &Path,
    members: &[Member],
) -> Result<(usize, String), String> {
    let map = |path: &str| workspace_path(checkout, root, path);
    let owners = |path: &Path| {
        members
            .iter()
            .enumerate()
            .filter(|(_, member)| member.files.iter().any(|file| file == path))
            .map(|(index, _)| index)
            .collect::<BTreeSet<_>>()
    };
    let mut matched = BTreeSet::new();
    let what = match failure {
        Failure::Error { title, places } => {
            let mut at = None;
            for place in places {
                let Some(path) = path_of(place).and_then(map) else {
                    continue;
                };
                let jobs = owners(&path);
                if !jobs.is_empty() {
                    at.get_or_insert(place);
                }
                matched.extend(jobs);
            }
            match at.or_else(|| places.first()) {
                Some(place) => format!("the compile error \"{title}\" at {place}"),
                None => format!("the error \"{title}\""),
            }
        }
        Failure::Test {
            binary,
            name,
            panics,
            notes,
            listed,
        } => {
            let shown = match binary {
                Some(binary) => format!("{binary} {name}"),
                None => name.clone(),
            };
            let panicked: BTreeSet<Option<PathBuf>> = panics
                .iter()
                .map(|place| path_of(place).and_then(map))
                .collect();
            // A test may print a panic of its own: with several files, none may be a stranger.
            if panicked.len() > 1
                && panicked
                    .iter()
                    .any(|path| path.as_deref().is_none_or(|path| owners(path).is_empty()))
            {
                return Err(format!(
                    "test {shown} panicked in several places, not all in files the jobs changed"
                ));
            }
            let doctest = name
                .split_once(" - ")
                .filter(|(_, rest)| rest.contains("(line "))
                .map(|(file, _)| file);
            let named = notes
                .iter()
                .filter_map(|place| path_of(place))
                .chain(doctest)
                .filter_map(map);
            for path in panicked.iter().flatten().cloned().chain(named) {
                matched.extend(owners(&path));
            }
            for (index, member) in members.iter().enumerate() {
                if member.tests.iter().any(|added| {
                    names_test(name, added)
                        && binary
                            .as_deref()
                            .is_none_or(|binary| in_binary(binary, &added.file, checkout))
                        && panicked
                            .iter()
                            .flatten()
                            .all(|path| beside(path, &added.file))
                }) {
                    matched.insert(index);
                }
            }
            let mut at = None;
            for place in listed {
                let path = place.rsplit_once(':').and_then(|(path, _)| map(path));
                let jobs = path.map(|path| owners(&path)).unwrap_or_default();
                if !jobs.is_empty() {
                    at.get_or_insert(place);
                }
                matched.extend(jobs);
            }
            match at.or_else(|| panics.first()) {
                Some(place) => format!("test {shown} failing at {place}"),
                None => format!("the failing test {shown}"),
            }
        }
    };
    let mut jobs = matched.into_iter();
    match (jobs.next(), jobs.next()) {
        (Some(index), None) => Ok((index, what)),
        (None, _) => Err(format!(
            "nothing matches: {what} names no file a job changed and no test a job added"
        )),
        _ => Err(format!("several jobs match {what}")),
    }
}

/// The failures in one command's output, or why the output cannot be trusted.
fn read(output: &str) -> Result<Vec<Failure>, &'static str> {
    let cut_block =
        output.trim_start().starts_with("failures:") && output.len() > FAILURES_BYTES - CUT_MARGIN;
    if cut_block || output.lines().count() >= LOG_TAIL_LINES {
        return Err("the output was cut");
    }
    let text = test_output::strip_ansi(output);
    let mut failures = Vec::new();
    let mut current: Option<Failure> = None;
    // The names under the second `failures:` line, and those of the `---- NAME stdout ----`
    // blocks: a cut output shows as a difference.
    let (mut listed, mut blocks) = (Vec::new(), Vec::new());
    let (mut after_failures, mut listing) = (false, false);
    let (mut failed_tests, mut failed_results) = (0, 0);
    let (mut failed_targets, mut errors, mut promised) = (0_usize, 0_usize, 0_usize);
    for line in text.lines() {
        let line = line.trim_end();
        if line.contains("process didn't exit successfully") {
            return Err("a test program or build step stopped without naming what failed");
        }
        if line == CASE_TIMED_OUT {
            return Err("a test hit its time limit");
        }
        if line == CUT_OUTPUT {
            return Err("the output was cut");
        }
        if line == "failures:" {
            failures.extend(current.take());
            after_failures = true;
            listing = false;
            continue;
        }
        if after_failures && line.is_empty() {
            continue;
        }
        if after_failures || listing {
            after_failures = false;
            listing = line.starts_with("    ");
            if listing {
                listed.push(line.trim_start().to_owned());
                continue;
            }
        }
        if let Some(name) = line.strip_prefix("---- ").and_then(|rest| {
            rest.strip_suffix(" stdout ----")
                .or_else(|| rest.strip_suffix(" stderr ----"))
        }) {
            failures.extend(current.take());
            blocks.push(name.to_owned());
            // Only a doctest's own name holds spaces, as in `src/add.rs - add (line 3)`.
            let (binary, name) = match name.split_once(' ') {
                Some((binary, test)) if !name.contains(" - ") => (Some(binary.to_owned()), test),
                _ => (None, name),
            };
            current = Some(Failure::Test {
                binary,
                name: name.to_owned(),
                panics: Vec::new(),
                notes: Vec::new(),
                listed: Vec::new(),
            });
            continue;
        }
        if let Some(summary) = line.strip_prefix("test result: ") {
            failures.extend(current.take());
            let failed = summary
                .split(';')
                .find_map(|part| part.trim().strip_suffix(" failed"))
                .and_then(|part| part.rsplit(' ').next()?.parse::<usize>().ok())
                .unwrap_or_default();
            failed_tests += failed;
            failed_results += usize::from(failed > 0);
            continue;
        }
        let location = line
            .trim_start()
            .strip_prefix("--> ")
            .or_else(|| line.trim_start().strip_prefix("::: "))
            .filter(|place| path_of(place).is_some());
        if let Some(Failure::Test {
            name,
            panics,
            notes,
            listed,
            ..
        }) = &mut current
        {
            if let Some((_, place)) = line
                .strip_prefix("thread '")
                .and_then(|rest| rest.split_once(" panicked at "))
            {
                let place = place.strip_suffix(':').unwrap_or(place);
                if path_of(place).is_some() {
                    panics.push(place.to_owned());
                }
            } else if name.contains("(line ") {
                notes.extend(location.map(str::to_owned));
            } else if name.rsplit("::").next() == Some(UNIX_GUARD)
                && !panics.is_empty()
                && let Some((place, _)) = line.split_once(": ")
                && place
                    .rsplit_once(':')
                    .is_some_and(|(_, number)| number.parse::<u32>().is_ok())
            {
                listed.push(place.to_owned());
            }
            continue;
        }
        if ["error:", "error[", "warning:", "warning["]
            .iter()
            .any(|start| line.starts_with(start))
        {
            failures.extend(current.take());
            if line.starts_with("error: could not compile") {
                if let Some((_, count)) = line.split_once("due to ") {
                    let count = count
                        .split(' ')
                        .next()
                        .and_then(|n| n.parse::<usize>().ok());
                    promised = promised.max(count.unwrap_or(1));
                }
            } else if let Some((count, rest)) = line
                .strip_prefix("error: ")
                .and_then(|rest| rest.split_once(' '))
                && rest.starts_with("target")
                && rest.ends_with("failed:")
            {
                failed_targets = count.parse().unwrap_or_default();
            } else if line.starts_with("error")
                && ![
                    "error: aborting due to",
                    "error: test failed",
                    "error: doctest failed",
                    "error: build failed",
                ]
                .iter()
                .any(|summary| line.starts_with(summary))
            {
                errors += 1;
                current = Some(Failure::Error {
                    title: line.chars().take(120).collect(),
                    places: Vec::new(),
                });
            }
            continue;
        }
        if let Some(Failure::Error { places, .. }) = &mut current {
            places.extend(location.map(str::to_owned));
        }
    }
    failures.extend(current);
    listed.sort();
    blocks.sort();
    if listed != blocks || listed.len() != failed_tests || failed_targets > failed_results {
        return Err("its failing tests and their output do not add up");
    }
    if errors < promised {
        return Err("not every compile error is in the output");
    }
    if failures.is_empty() {
        return Err("its output names no compile error or failing test");
    }
    Ok(failures)
}

/// The path of `path:line:column`.
fn path_of(place: &str) -> Option<&str> {
    let mut parts = place.rsplitn(3, ':');
    let (column, line, path) = (parts.next()?, parts.next()?, parts.next()?);
    (column.parse::<u32>().is_ok() && line.parse::<u32>().is_ok() && !path.is_empty())
        .then_some(path)
}

/// A printed path relative to the workspace: a relative one starts at `root`, an absolute one
/// must be inside `checkout`. `None` for a file outside the workspace.
fn workspace_path(checkout: &Path, root: &Path, path: &str) -> Option<PathBuf> {
    let path = PathBuf::from(path.replace('\\', "/"));
    let path = if path.is_absolute() {
        path.strip_prefix(checkout).ok()?.to_owned()
    } else {
        root.join(path)
    };
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(out)
}

/// A Rust file as its crate folder, whether it is an integration test, and its module path.
fn module_of(file: &Path) -> Option<(PathBuf, bool, Vec<&str>)> {
    let parts: Vec<&str> = file
        .iter()
        .map(|part| part.to_str())
        .collect::<Option<_>>()?;
    let (at, integration) = match parts.iter().rposition(|part| *part == "src") {
        Some(at) => (at, false),
        None => (parts.iter().position(|part| *part == "tests")?, true),
    };
    let mut modules = parts[at + 1..].to_vec();
    let stem = modules.pop()?.strip_suffix(".rs")?;
    if !matches!(stem, "lib" | "main" | "mod") {
        modules.push(stem);
    }
    // The first name of an integration test, or of a program under `bin`, is its target.
    if integration {
        modules.drain(..modules.len().min(1));
    } else if modules.first() == Some(&"bin") {
        modules.drain(..modules.len().min(2));
    }
    Some((parts[..at].iter().collect(), integration, modules))
}

/// Whether cargo's test name `test` can be the added function: the modules of its file, then at
/// most one `tests` module.
fn names_test(test: &str, added: &AddedTest) -> bool {
    let Some((_, _, modules)) = module_of(&added.file) else {
        return false;
    };
    let path: Vec<&str> = test.split("::").collect();
    let Some((name, parents)) = path.split_last() else {
        return false;
    };
    *name == added.name
        && parents
            .strip_prefix(modules.as_slice())
            .is_some_and(|rest| matches!(rest, [] | ["tests"] | ["test"]))
}

/// Whether the test program `binary` (see [`Failure::Test`]) holds the tests of `file`: the
/// package of its crate folder, and for an integration test also its target. A package whose
/// manifest cannot be read is taken to fit.
fn in_binary(binary: &str, file: &Path, checkout: &Path) -> bool {
    let Some((folder, integration, _)) = module_of(file) else {
        return false;
    };
    let (package, target) = match binary.split_once("::") {
        Some((package, target)) => (package, Some(target)),
        None => (binary, None),
    };
    // `bin/NAME` and the like are programs under `src`, a bare name is a file in `tests`.
    let fits = match target.filter(|target| !target.contains('/')) {
        Some(target) => {
            integration
                && file
                    .strip_prefix(folder.join("tests"))
                    .ok()
                    .and_then(|inside| inside.iter().next()?.to_str())
                    .is_some_and(|first| first.strip_suffix(".rs").unwrap_or(first) == target)
        }
        None => !integration,
    };
    let own = std::fs::read_to_string(checkout.join(&folder).join("Cargo.toml"))
        .ok()
        .and_then(|text| toml::from_str::<toml::Value>(&text).ok())
        .and_then(|manifest| Some(manifest.get("package")?.get("name")?.as_str()?.to_owned()));
    fits && own.is_none_or(|own| own == package)
}

/// Whether a panic in `path` fits a test written in `file`: the same crate, and not another
/// integration test.
fn beside(path: &Path, file: &Path) -> bool {
    match (module_of(path), module_of(file)) {
        (Some((here, integration, _)), Some((there, ..))) => {
            here == there && (!integration || path == file)
        }
        _ => false,
    }
}

/// Whether every step of `command` is a cargo call that prints paths from the workspace of the
/// folder it runs in.
fn plain_cargo(command: &str) -> bool {
    command
        .replace("2>&1", "")
        .split(['&', ';', '|', '\n'])
        .map(str::trim)
        .filter(|step| !step.is_empty())
        .all(|step| {
            let mut words = step
                .split_whitespace()
                .skip_while(|word| word.contains('=') && !word.starts_with('-'));
            if words.next() != Some("cargo") {
                return false;
            }
            while let Some(word) = words.next() {
                if word == "--" {
                    break;
                }
                if word == "-C" {
                    return false;
                }
                if let Some(rest) = word.strip_prefix("--manifest-path") {
                    let value = rest.strip_prefix('=').or_else(|| words.next());
                    if !matches!(value, Some("Cargo.toml" | "./Cargo.toml")) {
                        return false;
                    }
                }
            }
            true
        })
}

/// The test functions a unified diff adds: a `fn` line that is new, under a `#[test]` or
/// `#[...::test]` attribute, new or not.
pub(crate) fn added_tests(diff: &str) -> Vec<AddedTest> {
    let mut tests = Vec::new();
    let mut file = None;
    let (mut in_hunk, mut test, mut open) = (false, false, 0_i32);
    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            (file, in_hunk) = (None, false);
        } else if line.starts_with("@@") {
            (in_hunk, test, open) = (true, false, 0);
        } else if !in_hunk {
            if let Some(path) = line.strip_prefix("+++ b/") {
                file = Some(PathBuf::from(path.trim_end()));
            }
        } else if let Some(code) = line.strip_prefix(['+', ' ']) {
            let code = code.trim();
            if open > 0 || code.starts_with("#[") {
                if let Some(attribute) = code.strip_prefix("#[") {
                    let path = attribute.split(['(', ']']).next().unwrap_or_default();
                    test |= path.rsplit("::").next() == Some("test");
                }
                for c in code.chars() {
                    match c {
                        '[' | '(' => open += 1,
                        ']' | ')' => open -= 1,
                        _ => {}
                    }
                }
            } else if test && !code.is_empty() && !code.starts_with("//") {
                let mut words = code.split_whitespace().skip_while(|word| *word != "fn");
                let name = words
                    .nth(1)
                    .and_then(|word| word.split(['(', '<']).next())
                    .filter(|name| !name.is_empty());
                if line.starts_with('+')
                    && let (Some(file), Some(name)) = (&file, name)
                {
                    tests.push(AddedTest {
                        file: file.clone(),
                        name: name.to_owned(),
                    });
                }
                test = false;
            }
        }
    }
    tests
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHECKOUT: &str = "/state/worktrees/key.integration/checkout";

    const ONE_ERROR: &str = r#"
   Compiling calc v0.1.0 (/state/worktrees/key.integration/checkout/crates/calc)
error[E0425]: cannot find value `total` in this scope
 --> crates/calc/src/add.rs:7:5
  |
7 |     total
  |     ^^^^^ not found in this scope

For more information about this error, try `rustc --explain E0425`.
error: could not compile `calc` (lib) due to 1 previous error
"#;

    /// The call is in one job's file and the changed signature in the other's.
    const ERROR_WITH_NOTE: &str = r#"
   Compiling calc v0.1.0 (/state/worktrees/key.integration/checkout/crates/calc)
error[E0061]: this function takes 2 arguments but 1 argument was supplied
 --> crates/calc/src/mul.rs:4:5
  |
4 |     add(1);
  |     ^^^--- argument #2 of type `u32` is missing
  |
note: function defined here
 --> crates/calc/src/add.rs:1:8
  |
1 | pub fn add(a: u32, b: u32) -> u32 {
  |        ^^^         ------
help: provide the argument
  |
4 |     add(1, /* u32 */);
  |          +++++++++++

error: could not compile `calc` (lib) due to 1 previous error
"#;

    const PANIC_IN_MUL: &str = r#"failures:

---- mul::tests::doubles stdout ----

thread 'mul::tests::doubles' (48213) panicked at crates/calc/src/mul.rs:20:9:
assertion `left == right` failed
  left: 6
 right: 4
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace


failures:
    mul::tests::doubles

test result: FAILED. 3 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

error: test failed, to rerun pass `-p calc --lib`
"#;

    /// An assertion in a file neither job changed, about a test one of them added elsewhere.
    const PANIC_IN_SHARED: &str = r#"failures:

---- add::tests::sums_a_list stdout ----

thread 'add::tests::sums_a_list' panicked at crates/calc/src/check.rs:9:5:
not equal
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace


failures:
    add::tests::sums_a_list

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

error: test failed, to rerun pass `-p calc --lib`
"#;

    const TWO_JOBS_PANIC: &str = r#"failures:

---- add::tests::adds stdout ----

thread 'add::tests::adds' panicked at crates/calc/src/add.rs:30:9:
boom

---- mul::tests::doubles stdout ----

thread 'mul::tests::doubles' panicked at crates/calc/src/mul.rs:20:9:
boom


failures:
    add::tests::adds
    mul::tests::doubles

test result: FAILED. 0 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

error: test failed, to rerun pass `-p calc --lib`
"#;

    /// Panic from `unix_code_is_guarded_outside_platform` with one unguarded reference in a file
    /// changed by job 0. Integration test binary name is `unix_guard`.
    const UNIX_GUARD_JOB0: &str = r#"failures:

---- unix_guard::unix_code_is_guarded_outside_platform stdout ----

thread 'unix_guard::unix_code_is_guarded_outside_platform' panicked at crates/roomia-platform/tests/unix_guard.rs:72:9:
Unguarded Unix references outside roomia-platform:
crates/calc/src/add.rs:42: nix::


failures:
    unix_guard::unix_code_is_guarded_outside_platform

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

error: test failed, to rerun pass `-p roomia-platform --test unix_guard`
"#;

    /// Panic from `unix_code_is_guarded_outside_platform` with unguarded references in files
    /// changed by both jobs.
    const UNIX_GUARD_BOTH: &str = r#"failures:

---- unix_guard::unix_code_is_guarded_outside_platform stdout ----

thread 'unix_guard::unix_code_is_guarded_outside_platform' panicked at crates/roomia-platform/tests/unix_guard.rs:72:9:
Unguarded Unix references outside roomia-platform:
crates/calc/src/add.rs:42: nix::
crates/calc/src/mul.rs:15: /proc/


failures:
    unix_guard::unix_code_is_guarded_outside_platform

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

error: test failed, to rerun pass `-p roomia-platform --test unix_guard`
"#;

    /// Panic from `unix_code_is_guarded_outside_platform` with unguarded reference in a file
    /// neither job changed.
    const UNIX_GUARD_NEITHER: &str = r#"failures:

---- unix_guard::unix_code_is_guarded_outside_platform stdout ----

thread 'unix_guard::unix_code_is_guarded_outside_platform' panicked at crates/roomia-platform/tests/unix_guard.rs:72:9:
Unguarded Unix references outside roomia-platform:
crates/calc/src/other.rs:42: nix::


failures:
    unix_guard::unix_code_is_guarded_outside_platform

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

error: test failed, to rerun pass `-p roomia-platform --test unix_guard`
"#;

    /// Panic from `en_toml_matches_app_source` showing a diff. The test file itself is the panic
    /// location; the diff content doesn't contain source file paths we can match without the i18n
    /// scan data. Integration test binary name is `catalog`.
    const EN_TOML_MISMATCH: &str = r#"failures:

---- catalog::en_toml_matches_app_source stdout ----

thread 'catalog::en_toml_matches_app_source' panicked at crates/roomia-i18n/tests/catalog.rs:421:9:
assertion failed: `(left == right)`
  left: "key1 = \"value1\"\nkey2 = \"old\"\n"
  right: "key1 = \"value1\"\nkey2 = \"new\"\n"


failures:
    catalog::en_toml_matches_app_source

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

error: test failed, to rerun pass `-p roomia-i18n --test catalog`
"#;

    fn member(files: &[&str]) -> Member {
        Member {
            files: files.iter().map(PathBuf::from).collect(),
            tests: Vec::new(),
        }
    }

    fn adds(mut member: Member, file: &str, name: &str) -> Member {
        member.tests.push(AddedTest {
            file: file.into(),
            name: name.into(),
        });
        member
    }

    fn jobs() -> [Member; 2] {
        [
            member(&["crates/calc/src/add.rs"]),
            member(&["crates/calc/src/mul.rs"]),
        ]
    }

    fn failed(folder: &str, command: &str, output: &str) -> TestCommandOutcome {
        TestCommandOutcome {
            folder: folder.into(),
            command: command.into(),
            state: TestState::Failed,
            status: Some(101),
            timed_out: false,
            killed: false,
            low_memory: false,
            ceiling_hit: None,
            retried: false,
            first_failure: None,
            excerpt: output.into(),
            counts: None,
            skip_reason: None,
        }
    }

    /// The command ran at the root of its Cargo workspace.
    fn run(commands: &[TestCommandOutcome], members: &[Member]) -> Culprit {
        find_culprit(commands, Path::new(CHECKOUT), Path::to_owned, members)
    }

    fn of(output: &str, members: &[Member]) -> Culprit {
        run(&[failed("", "cargo test --workspace", output)], members)
    }

    fn assert_job(culprit: Culprit, expected: usize, part: &str) {
        match culprit {
            Culprit::Member { index, why } => {
                assert_eq!(index, expected, "{why}");
                assert!(why.contains(part), "{why}");
            }
            other => panic!("{other:?}"),
        }
    }

    fn assert_none(culprit: Culprit, part: &str) {
        match culprit {
            Culprit::Unknown(why) => assert!(why.contains(part), "{why}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_compile_error_names_the_job_that_changed_the_file() {
        assert_job(of(ONE_ERROR, &jobs()), 0, "crates/calc/src/add.rs:7:5");
        // The primary place is unchanged, the note is in a job's file.
        let note = ERROR_WITH_NOTE.replace("src/mul.rs", "src/other.rs");
        assert_job(of(&note, &jobs()), 0, "crates/calc/src/add.rs:1:8");
        // A warning about the other job's file does not count.
        let warned = format!(
            "warning: unused variable: `x`\n --> crates/calc/src/mul.rs:2:9\n\n{ONE_ERROR}"
        );
        assert_job(of(&warned, &jobs()), 0, "add.rs");
        // Clippy and `-D warnings` print errors in the same shape.
        let clippy = failed(
            "",
            "cargo clippy --all-targets -- -D warnings && cargo test --workspace",
            ONE_ERROR,
        );
        assert_job(run(&[clippy], &jobs()), 0, "add.rs");
    }

    #[test]
    fn compile_errors_that_are_not_clearly_one_jobs_name_none() {
        assert_none(of(ERROR_WITH_NOTE, &jobs()), "several jobs match");
        let shared = [
            member(&["crates/calc/src/add.rs"]),
            member(&["crates/calc/src/add.rs"]),
        ];
        assert_none(of(ONE_ERROR, &shared), "several jobs match");
        let unchanged = ONE_ERROR.replace("src/add.rs", "src/other.rs");
        assert_none(of(&unchanged, &jobs()), "nothing matches");
        let second = ONE_ERROR.replace("src/add.rs", "src/mul.rs");
        let both = format!("{ONE_ERROR}{second}");
        assert_none(of(&both, &jobs()), "different jobs");
        let linker = format!("error: linking with `cc` failed: exit status: 1\n{ONE_ERROR}");
        assert_none(of(&linker, &jobs()), "nothing matches");
        let cut = ONE_ERROR.replace("due to 1 previous error", "due to 3 previous errors");
        assert_none(of(&cut, &jobs()), "not every compile error");
        let long = format!("{ONE_ERROR}{}", "x\n".repeat(LOG_TAIL_LINES));
        assert_none(of(&long, &jobs()), "cut");
    }

    #[test]
    fn a_panic_names_the_job_that_changed_its_file() {
        assert_job(of(PANIC_IN_MUL, &jobs()), 1, "crates/calc/src/mul.rs:20:9");
        assert_none(of(TWO_JOBS_PANIC, &jobs()), "different jobs");
        let unchanged = PANIC_IN_MUL.replace("src/mul.rs", "src/other.rs");
        assert_none(of(&unchanged, &jobs()), "nothing matches");
        // The test prints a panic in a job's file before its own, elsewhere.
        let printed = unchanged.replace(
            "stdout ----\n\n",
            "stdout ----\n\nthread 'x' panicked at crates/calc/src/add.rs:1:1:\n",
        );
        assert_none(of(&printed, &jobs()), "several places");
    }

    #[test]
    fn a_failing_test_names_the_job_that_added_it() {
        let [add, mul] = jobs();
        let added = adds(add.clone(), "crates/calc/src/add.rs", "sums_a_list");
        assert_job(
            of(PANIC_IN_SHARED, &[added.clone(), mul.clone()]),
            0,
            "add::tests::sums_a_list",
        );
        // The same function name in another module or crate is another test.
        for file in ["crates/calc/src/mul.rs", "crates/other/src/add.rs"] {
            let elsewhere = adds(add.clone(), file, "sums_a_list");
            assert_none(
                of(PANIC_IN_SHARED, &[elsewhere, mul.clone()]),
                "nothing matches",
            );
        }
        // One job added the test, it fails in the other's file.
        let panic = PANIC_IN_SHARED.replace("src/check.rs", "src/mul.rs");
        assert_none(of(&panic, &[added.clone(), mul.clone()]), "several jobs");
        let both = adds(mul, "crates/calc/src/add.rs", "sums_a_list");
        assert_none(of(PANIC_IN_SHARED, &[added, both]), "several jobs");
    }

    #[test]
    fn an_output_that_does_not_add_up_names_none() {
        let cut = TWO_JOBS_PANIC.replace("0 passed; 2 failed", "0 passed; 3 failed");
        assert_none(of(&cut, &jobs()), "do not add up");
        let no_block = PANIC_IN_MUL.replace("---- mul::tests::doubles stdout ----", "");
        assert_none(of(&no_block, &jobs()), "do not add up");
        let crashed = r#"
     Running unittests src/lib.rs (target/debug/deps/calc-1f2e3d4c5b6a7980)

running 1 test
error: test failed, to rerun pass `--lib`

Caused by:
  process didn't exit successfully: `/w/target/debug/deps/calc-1f2e` (signal: 11, SIGSEGV)
"#;
        assert_none(of(crashed, &jobs()), "stopped without naming");
        let unplaced = of("error: no matching package\n", &jobs());
        assert_none(unplaced, "nothing matches");
        let unformatted = of("Diff in src/lib.rs:3:\n", &jobs());
        assert_none(unformatted, "names no compile error");
    }

    /// As the runner writes what cargo-nextest reported.
    const NEXTEST_PANIC: &str = r#"failures:

---- calc::sums add::adds_a_list stdout ----
thread 'add::adds_a_list' (717) panicked at crates/calc/tests/common/mod.rs:9:5:
not equal
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace

failures:
    calc::sums add::adds_a_list

test result: FAILED. 3 passed; 1 failed; 0 ignored; cargo-nextest, 14 at a time
"#;

    #[test]
    fn a_nextest_case_is_matched_with_its_package_and_program() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        for (folder, package) in [("crates/calc", "calc"), ("crates/other", "other")] {
            std::fs::create_dir_all(dir.path().join(folder))?;
            std::fs::write(
                dir.path().join(folder).join("Cargo.toml"),
                format!("[package]\nname = \"{package}\"\n"),
            )?;
        }
        let [add, mul] = jobs();
        let named = |output: &str, file: &str, name: &str| {
            let members = [adds(add.clone(), file, name), mul.clone()];
            let commands = [failed("", "cargo test --workspace", output)];
            find_culprit(&commands, dir.path(), Path::to_owned, &members)
        };
        // The panic is in a shared file, so only the added test points to a job.
        let no_place =
            NEXTEST_PANIC.replace(" panicked at crates/calc/tests/common/mod.rs:9:5", "");
        let file = "crates/calc/tests/sums/add.rs";
        assert_job(
            named(&no_place, file, "adds_a_list"),
            0,
            "the failing test calc::sums add::adds_a_list",
        );
        // The same test name in another program or another package is another test.
        for file in [
            "crates/calc/tests/products/add.rs",
            "crates/other/tests/sums/add.rs",
            "crates/calc/src/add.rs",
        ] {
            assert_none(named(&no_place, file, "adds_a_list"), "nothing matches");
        }
        let unit = no_place.replace("calc::sums ", "calc ");
        assert_job(
            named(&unit, "crates/calc/src/add.rs", "adds_a_list"),
            0,
            "the failing test calc add::adds_a_list",
        );
        assert_none(
            named(&unit, "crates/other/src/add.rs", "adds_a_list"),
            "nothing matches",
        );
        // A place in a job's file names the job as it does for cargo.
        let placed = NEXTEST_PANIC.replace("tests/common/mod.rs", "src/mul.rs");
        assert_job(of(&placed, &jobs()), 1, "crates/calc/src/mul.rs:9:5");
        Ok(())
    }

    #[test]
    fn a_nextest_case_that_was_stopped_or_cut_names_none() {
        let placed = NEXTEST_PANIC.replace("tests/common/mod.rs", "src/mul.rs");
        for (line, why) in [
            (
                "process didn't exit successfully: the test program was stopped by signal 6 (SIGABRT)",
                "stopped without naming",
            ),
            (CASE_TIMED_OUT, "time limit"),
            (CUT_OUTPUT, "cut"),
        ] {
            let output = placed.replace("not equal", line);
            assert_none(of(&output, &jobs()), why);
        }
    }

    #[test]
    fn the_unix_guard_is_known_under_nextest() {
        let output = UNIX_GUARD_JOB0.replace(
            "unix_guard::unix_code_is_guarded_outside_platform\n",
            "roomia-platform::unix_guard unix_code_is_guarded_outside_platform\n",
        );
        let output = output.replace("---- unix_guard::", "---- roomia-platform::unix_guard ");
        assert_job(of(&output, &jobs()), 0, "add.rs:42");
    }

    #[test]
    fn a_doctest_names_the_job_that_changed_its_file() {
        let output = r#"failures:

---- crates/calc/src/add.rs - add::add (line 3) stdout ----
Test executable failed (exit status: 101).

failures:
    crates/calc/src/add.rs - add::add (line 3)

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.21s

error: doctest failed, to rerun pass `-p calc --doc`
"#;
        assert_job(of(output, &jobs()), 0, "add::add (line 3)");
    }

    #[test]
    fn paths_are_mapped_from_where_cargo_ran() {
        let output = ONE_ERROR.replace("crates/calc/src/add.rs", "src/main.rs");
        let members = [member(&["app/src/main.rs"]), member(&["src/main.rs"])];
        let app = failed("app", "cargo test --manifest-path Cargo.toml", &output);
        assert_job(run(&[app], &members), 0, "src/main.rs");
        // A member crate's command prints paths from the workspace root.
        let inner = [failed("crates/calc", "cargo test", ONE_ERROR)];
        let culprit = find_culprit(&inner, Path::new(CHECKOUT), |_| PathBuf::new(), &jobs());
        assert_job(culprit, 0, "add.rs");
    }

    #[test]
    #[cfg(unix)]
    fn a_path_printed_in_full_is_mapped_from_the_checkout() {
        // As cargo prints a path dependency outside the workspace it runs in.
        let absolute = ONE_ERROR.replace(
            "--> crates/calc",
            &format!("--> {CHECKOUT}/app/../crates/calc"),
        );
        assert_job(of(&absolute, &jobs()), 0, "add.rs");
    }

    #[test]
    fn a_run_that_cannot_be_read_names_none() {
        for command in [
            "make test",
            "cd app && cargo test",
            "cargo test --manifest-path app/Cargo.toml",
            "cargo -C app test",
        ] {
            assert_none(
                run(&[failed("", command, ONE_ERROR)], &jobs()),
                "not a plain cargo command",
            );
        }
        let mut timed_out = failed("", "cargo test", ONE_ERROR);
        timed_out.state = TestState::TimedOut;
        timed_out.timed_out = true;
        assert_none(run(&[timed_out], &jobs()), "timed out");
        let mut killed = failed("", "cargo test", ONE_ERROR);
        killed.killed = true;
        assert_none(run(&[killed], &jobs()), "killed");
        // The first run failed somewhere else than the retry.
        let mut flaky = failed("", "cargo test", PANIC_IN_MUL);
        flaky.first_failure = Some(ONE_ERROR.into());
        assert_none(run(&[flaky], &jobs()), "different jobs");
        // Each failed command must point to the same job.
        let commands = [
            failed("", "cargo test", ONE_ERROR),
            failed("app", "cargo test", "error: no matching package\n"),
        ];
        assert_none(run(&commands, &jobs()), "nothing matches");
        // Commands skipped after an earlier failure do not block attributing the failing one.
        let skipped = TestCommandOutcome::skipped(
            &crate::test_runner::TestCmd {
                folder: PathBuf::from("app"),
                command: "cargo test".into(),
            },
            "earlier command `cargo test` failed",
        );
        assert!(matches!(
            run(&[failed("", "cargo test", ONE_ERROR), skipped], &jobs()),
            Culprit::Member { index: 0, .. }
        ));
    }

    #[test]
    fn only_failing_cases_that_can_be_named_are_probed() {
        let cases = |output: &str| failing_cases(&[failed("", "cargo test", output)]);
        let probe = cases(NEXTEST_PANIC).unwrap();
        assert_eq!(
            probe.cases,
            BTreeSet::from([("calc::sums".to_owned(), "add::adds_a_list".to_owned())])
        );
        assert_eq!(probe.command, "cargo test");
        assert!(probe.doctests.is_empty());
        // A compile error, a test without its program, and a case that was stopped.
        assert_eq!(cases(ONE_ERROR), None);
        assert_eq!(cases(PANIC_IN_MUL), None);
        let stopped = NEXTEST_PANIC.replace("not equal", CASE_TIMED_OUT);
        assert_eq!(cases(&stopped), None);
        let mut killed = failed("", "cargo test", NEXTEST_PANIC);
        killed.killed = true;
        assert_eq!(failing_cases(&[killed]), None);
    }

    #[test]
    fn added_tests_are_read_from_a_diff() {
        let diff = r#"diff --git a/crates/calc/src/add.rs b/crates/calc/src/add.rs
index 1111111..2222222 100644
--- a/crates/calc/src/add.rs
+++ b/crates/calc/src/add.rs
@@ -10,6 +10,22 @@ mod tests {
     #[test]
     fn old() {}

+    /// Adds a list.
+    #[test]
+    fn sums_a_list() {}
+
+    #[tokio::test(flavor = "current_thread")]
+    #[cfg_attr(
+        windows,
+        ignore = "unix only"
+    )]
+    async fn waits() {}
+
+    #[cfg(test)]
+    fn helper() {}
+
     #[test]
-    fn before() {}
+    fn renamed() {}
"#;
        let found: Vec<String> = added_tests(diff)
            .into_iter()
            .map(|test| format!("{}:{}", test.file.display(), test.name))
            .collect();
        assert_eq!(
            found,
            ["sums_a_list", "waits", "renamed"]
                .map(|name| format!("crates/calc/src/add.rs:{name}"))
        );
    }

    #[test]
    fn unix_guard_failure_points_to_job_that_changed_the_file() {
        let [add, mul] = jobs();
        // The failure mentions a file only job 0 changed.
        assert_job(
            of(UNIX_GUARD_JOB0, &[add.clone(), mul.clone()]),
            0,
            "add.rs",
        );
        // The failure mentions files both jobs changed -> several jobs match.
        assert_none(
            of(UNIX_GUARD_BOTH, &[add.clone(), mul.clone()]),
            "several jobs match",
        );
        // The failure mentions a file neither job changed -> nothing matches.
        assert_none(
            of(UNIX_GUARD_NEITHER, &[add.clone(), mul.clone()]),
            "nothing matches",
        );
    }

    #[test]
    fn en_toml_mismatch_falls_back_to_panic_location() {
        let [add, mul] = jobs();
        // The panic location is the test file itself, which neither job changed.
        // Without the i18n key-to-file mapping, we can't attribute this to a job.
        assert_none(
            of(EN_TOML_MISMATCH, &[add.clone(), mul.clone()]),
            "nothing matches",
        );
    }
}
