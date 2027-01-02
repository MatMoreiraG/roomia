//! Runs a plain `cargo test` command of the room through cargo-nextest, which runs the tests of
//! every program side by side, and then the doctests, which nextest does not run.
//!
//! [`steps`] translates the command; what it does not understand runs as written. Nextest's
//! results are read from its JUnit report: that format is stable in 0.9.155, where the
//! `libtest-json` output is still experimental. The `Summary` line of the normal output gives the
//! ignored tests, which the report leaves out, and has to agree with the report. Anything not
//! recognised is a failed command. [`Runner`] writes the results the way `cargo test` prints
//! them, so the digest and the culprit reading see one format. A test is then named with its
//! binary, as nextest does: `roomia-core module::test` or `roomia-cli::mcp module::test`.

use super::*;
use crate::test_output::strip_ansi;
use std::{sync::atomic::AtomicU64, sync::atomic::Ordering, time::Instant};

/// The nextest profile of the gate. A workspace can set it up in `.config/nextest.toml`.
const PROFILE: &str = "roomia-gate";

/// The oldest nextest whose report this module was checked against.
const OLDEST: [u64; 3] = [0, 9, 155];

/// How long `cargo nextest --version` may take.
const PROBE_TIMEOUT: Duration = Duration::from_secs(60);

/// How the temporary folder of a nextest step starts its name.
const FOLDER: &str = "roomia-nextest.";

/// Bytes of test output shown for all failing tests together, under what the culprit reading
/// takes for a cut `failures:` block.
const OUTPUT_BYTES: usize = 48 * 1024;

/// Stands where roomia left out the middle of a test's output.
pub(crate) const CUT_OUTPUT: &str = "[roomia left out part of this output]";

/// The line under a test that nextest stopped at the time limit of the workspace's own profile.
pub(crate) const CASE_TIMED_OUT: &str = "timed out: nextest stopped this test at its time limit";

/// Memory that stays free for the desktop.
const DESKTOP_MEM: u64 = 3 << 30;

/// Memory counted for each test that runs at a time.
const TEST_MEM: u64 = 256 << 20;

/// How many tests nextest runs at a time. A `RUST_TEST_THREADS` in the command's environment
/// wins, as it does for `cargo test`, then `[merge] gate_test_threads`. Otherwise [`free_threads`],
/// and no more than this gate's `share` of the cores beside other gates.
pub(super) fn test_threads(opts: &RunOpts, share: Option<usize>) -> usize {
    let set = opts
        .env
        .get("RUST_TEST_THREADS")
        .cloned()
        .or_else(|| std::env::var("RUST_TEST_THREADS").ok())
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|threads| *threads > 0);
    set.or(opts.gate_test_threads).unwrap_or_else(|| {
        let cores = std::thread::available_parallelism().map_or(1, |cores| cores.get());
        free_threads(cores, roomia_platform::memory::available()).min(share.unwrap_or(usize::MAX))
    })
}

/// The cores less two, which stay for the desktop and for nextest and roomia themselves. Free
/// memory lowers it: after [`DESKTOP_MEM`], one test per [`TEST_MEM`]. Nextest runs each test in
/// a process of its own, and a test here starts git, a shell or the roomia program beside it, so
/// a test counts for more than its own few dozen MiB. 256 MiB is an estimate on the safe side: 14
/// tests then need 6.5 GiB free, and at 4 GiB four still run. At least one always runs.
fn free_threads(cores: usize, free: Option<u64>) -> usize {
    let by_cores = cores.saturating_sub(2).max(1);
    let by_memory = free.map_or(usize::MAX, |free| {
        usize::try_from(free.saturating_sub(DESKTOP_MEM) / TEST_MEM).unwrap_or(usize::MAX)
    });
    by_cores.min(by_memory).max(1)
}

/// The arguments that make nextest and the doctest step test what one `cargo test` command does.
/// Both build with the same flags in the same target folder, so the second finds everything but
/// the doctests built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Steps {
    nextest: Vec<String>,
    doctest: Vec<String>,
}

/// How to run a command.
pub(super) enum Choice {
    Nextest(Steps),
    /// As written, with the reason when it is a `cargo test` command.
    AsWritten(Option<String>),
}

/// How `command` runs in `dir`, a folder of the Cargo workspace at `root`.
pub(super) fn steps(
    command: &str,
    dir: &Path,
    root: &Path,
    opts: &RunOpts,
    sandbox: Option<&dyn Fn(Command) -> Command>,
    cancelled: &impl Fn() -> bool,
) -> Choice {
    if !is_cargo_test(command) {
        return Choice::AsWritten(None);
    }
    let as_written = |why: String| Choice::AsWritten(Some(why));
    let Some(steps) = translate(command) else {
        return as_written("it has steps or flags roomia does not translate".into());
    };
    if cfg!(windows) {
        return as_written("roomia uses it only on Linux and macOS".into());
    }
    if let Some(manifest) = own_harness(root) {
        return as_written(format!(
            "{} has a test target with its own harness",
            manifest.strip_prefix(root).unwrap_or(&manifest).display()
        ));
    }
    match installed(dir, opts, sandbox, cancelled).1 {
        None => as_written("it is not installed".into()),
        Some(found) if found < OLDEST => as_written(format!(
            "version {} is older than {}",
            found.map(|part| part.to_string()).join("."),
            OLDEST.map(|part| part.to_string()).join(".")
        )),
        Some(_) => Choice::Nextest(steps),
    }
}

/// The exit status of `cargo nextest --version` in `dir`, and the version when it gave one.
fn installed(
    dir: &Path,
    opts: &RunOpts,
    sandbox: Option<&dyn Fn(Command) -> Command>,
    cancelled: &impl Fn() -> bool,
) -> (Option<i32>, Option<[u64; 3]>) {
    let probe = RunOpts {
        timeout: PROBE_TIMEOUT,
        ..opts.clone()
    };
    let asked = execute(
        dir,
        "cargo nextest --version",
        &probe,
        sandbox,
        cancelled,
        None,
    );
    let found = asked.success.then(|| version(&asked.tail)).flatten();
    (asked.status, found)
}

/// The command that installs cargo-nextest, for the hint that recommends it.
pub const NEXTEST_INSTALL: &str = "cargo install --locked cargo-nextest";

/// Whether to recommend installing cargo-nextest to the room: a gate command of it runs
/// `cargo test`, and nextest is missing or older than [`OLDEST`]. Never on Windows, where the
/// gate does not use it. It is optional, so this is a hint and not a failure. It runs a program,
/// so call it off the UI thread.
pub fn nextest_hint_wanted(room: &Room) -> bool {
    if cfg!(windows) {
        return false;
    }
    let Ok(policy) = crate::call_policy::RoomPolicy::load(room.path()) else {
        return false;
    };
    let tests = policy.tests;
    let cargo = std::iter::once(&tests.command)
        .chain(tests.folders.values())
        .chain(tests.quick.iter().map(|quick| &quick.command))
        .any(|command| command.split(['\n', ';', '&', '|']).any(is_cargo_test));
    if !cargo {
        return false;
    }
    // Asked in `/` and without `[tests] env`, so that neither a cargo configuration of the
    // project nor a `PATH` of the room takes part: opening a room must not run what it set up.
    let (status, found) = installed(Path::new("/"), &RunOpts::default(), None, &|| false);
    // No status: the question did not end. 127: there is no cargo to install it with.
    status.is_some_and(|status| status != 127) && found.is_none_or(|found| found < OLDEST)
}

/// `cargo-nextest 0.9.155 (2c82cc5b3 2026-12-29)`.
fn version(text: &str) -> Option<[u64; 3]> {
    let found = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("cargo-nextest "))?;
    let number = found.split([' ', '-', '+']).next()?;
    let mut parts = number.split('.').map(|part| part.parse().ok());
    Some([parts.next()??, parts.next()??, parts.next()??])
}

/// Translates one plain `cargo test` step: the flags [`cargo_test_step`] knows, and a
/// `--manifest-path` that names the folder's own manifest, as the planner writes it.
fn translate(command: &str) -> Option<Steps> {
    let command = command.trim();
    if has_shell_operator(command) {
        return None;
    }
    let mut manifest = Vec::new();
    let mut rest = Vec::new();
    let mut words = command.split_whitespace();
    while let Some(word) = words.next() {
        let value = if word == "--manifest-path" {
            words.next()?
        } else if let Some(value) = word.strip_prefix("--manifest-path=") {
            value
        } else {
            rest.push(word);
            continue;
        };
        if !matches!(value, "Cargo.toml" | "./Cargo.toml") {
            return None;
        }
        manifest = vec!["--manifest-path".to_owned(), value.to_owned()];
    }
    cargo_test_step(&rest.join(" "))?;

    let mut steps = Steps {
        nextest: manifest.clone(),
        doctest: manifest,
    };
    let mut flags = rest.into_iter().skip(2);
    while let Some(word) = flags.next() {
        let (flag, inline) = match word.split_once('=') {
            Some((flag, value)) => (flag, Some(value)),
            None => (word, None),
        };
        let value = match flag {
            "-p" | "--package" | "-j" | "--jobs" | "-F" | "--features" | "--profile"
            | "--target" => Some(inline.or_else(|| flags.next())?),
            _ => None,
        };
        let renamed = match flag {
            // Both steps always run with it.
            NO_FAIL_FAST => continue,
            // Nextest has its own `--profile` and `--jobs`.
            "--profile" => "--cargo-profile",
            "-j" | "--jobs" => "--build-jobs",
            "-q" | "--quiet" => "--cargo-quiet",
            same => same,
        };
        for (step, flag) in [(&mut steps.nextest, renamed), (&mut steps.doctest, flag)] {
            step.push(flag.to_owned());
            step.extend(value.map(str::to_owned));
        }
    }
    Some(steps)
}

/// The first manifest at or under `root` with a test target that has a harness of its own.
/// Nextest asks a test program for the list of its tests, and one that does not answer would
/// count as having none. Other Cargo workspaces, hidden folders and build folders are left out.
fn own_harness(root: &Path) -> Option<PathBuf> {
    let mut folders = vec![root.to_path_buf()];
    while let Some(folder) = folders.pop() {
        let path = folder.join("Cargo.toml");
        if let Some(manifest) = fs::read_to_string(&path)
            .ok()
            .and_then(|text| toml::from_str::<toml::Value>(&text).ok())
        {
            if folder != root && manifest.get("workspace").is_some() {
                continue;
            }
            let custom = |target: &toml::Value, tested: bool| {
                let flag = |name: &str| target.get(name).and_then(toml::Value::as_bool);
                flag("harness") == Some(false) && flag("test").unwrap_or(tested)
            };
            let targets = [
                ("test", true),
                ("bin", true),
                ("example", false),
                ("bench", false),
            ];
            if manifest.get("lib").is_some_and(|lib| custom(lib, true))
                || targets.iter().any(|(key, tested)| {
                    manifest
                        .get(key)
                        .and_then(toml::Value::as_array)
                        .is_some_and(|list| list.iter().any(|target| custom(target, *tested)))
                })
            {
                return Some(path);
            }
        }
        for entry in fs::read_dir(&folder).into_iter().flatten().flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if entry.file_type().is_ok_and(|kind| kind.is_dir())
                && !name.starts_with('.')
                && !matches!(name.as_ref(), "target" | "node_modules")
            {
                folders.push(entry.path());
            }
        }
    }
    None
}

/// Failing tests to run again and nothing else.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Selection {
    /// Binary and test name.
    cases: BTreeSet<(String, String)>,
    doctests: Vec<String>,
}

/// Whether a test program or test name can stand in a nextest filter as it is.
fn plain(text: &str) -> bool {
    text.chars()
        .all(|c| c.is_alphanumeric() || "_-:/.@".contains(c))
}

impl Selection {
    /// The tests of `probe`, or `None` when they cannot all be named to the two steps.
    fn of(probe: &Probe) -> Option<Self> {
        let count = probe.cases.len() + probe.doctests.len();
        let exact = (1..=MAX_RETRIED_TESTS).contains(&count)
            && probe
                .cases
                .iter()
                .all(|(binary, name)| plain(binary) && plain(name))
            && probe.doctests.iter().all(|name| !name.contains('\''));
        exact.then(|| Self {
            cases: probe.cases.clone(),
            doctests: probe.doctests.clone(),
        })
    }

    /// Whether `ran`, a run of only these tests, failed because some of them did. A run that
    /// passed, matched nothing, did not build or was cut short says nothing.
    fn failed_again(&self, ran: &Attempt) -> bool {
        !ran.success
            && !ran.timed_out
            && !ran.killed
            && ran.failing.as_ref().is_some_and(|failing| {
                !(failing.cases.is_empty() && failing.doctests.is_empty())
                    && failing.cases.is_subset(&self.cases)
                    && failing
                        .doctests
                        .iter()
                        .all(|name| self.doctests.contains(name))
            })
    }

    fn names(&self) -> String {
        let cases = self
            .cases
            .iter()
            .map(|(binary, name)| format!("{binary} {name}"));
        cases
            .chain(self.doctests.iter().cloned())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

impl Steps {
    /// The script of the nextest step. It writes nextest's report into a folder of its own and
    /// prints it between two `marker` lines: a sandbox shows neither side the other's temporary
    /// files. The options on the command line win over the workspace's own nextest settings:
    /// nothing is repeated, filtered out or left after a failure without roomia knowing.
    fn nextest_script(&self, threads: usize, marker: &str, only: Option<&Selection>) -> String {
        let mut args = self.nextest.join(" ");
        if let Some(only) = only {
            let filter = only
                .cases
                .iter()
                .map(|(binary, name)| format!("(binary_id(={binary}) & test(={name}))"))
                .collect::<Vec<_>>()
                .join(" + ");
            args.push_str(&format!(" -E '{filter}'"));
        }
        format!(
            "roomia_dir=$(mktemp -d \"${{TMPDIR:-/tmp}}/{FOLDER}XXXXXX\") || exit 1\n\
             trap 'rm -rf \"$roomia_dir\"' EXIT\n\
             printf '%s %s\\n' {marker} \"$roomia_dir\"\n\
             cat > \"$roomia_dir/nextest.toml\" <<END\n\
             [profile.{PROFILE}.junit]\n\
             path = '$roomia_dir/junit.xml'\n\
             store-success-output = false\n\
             store-failure-output = true\n\
             END\n\
             export ROOMIA_NEXTEST_MARKER={marker}\n\
             cargo nextest run {args} {NO_FAIL_FAST} --retries 0 --no-tests pass \
             --ignore-default-filter --run-ignored default --test-threads {threads} \
             --profile {PROFILE} --tool-config-file \"roomia:$roomia_dir/nextest.toml\" \
             --user-config-file none --color never --show-progress none --no-input-handler \
             --status-level slow --final-status-level none \
             --failure-output never --success-output never\n\
             roomia_status=$?\n\
             printf '\\n%s\\n' {marker}\n\
             cat \"$roomia_dir/junit.xml\" 2>/dev/null\n\
             printf '\\n%s\\n' {marker}\n\
             exit $roomia_status"
        )
    }

    fn doctest_script(&self, only: Option<&Selection>) -> String {
        let mut words = vec!["cargo", "test"];
        words.extend(self.doctest.iter().map(String::as_str));
        words.extend(["--doc", NO_FAIL_FAST]);
        let mut script = words.join(" ");
        if let Some(only) = only {
            script.push_str(" -- --exact");
            for name in &only.doctests {
                script.push_str(&format!(" '{name}'"));
            }
        }
        script
    }
}

/// Takes nextest's report out of the output of [`Steps::nextest_script`].
pub(super) struct Capture {
    marker: String,
    /// Marker lines seen: the report is between the first and the second.
    markers: usize,
    report: String,
    summary: Option<String>,
    run_id: Option<String>,
    /// The script's temporary folder, which it removes unless it is killed.
    folder: Option<PathBuf>,
}

impl Capture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |time| time.as_nanos());
        Self::marked(format!(
            "roomia-report-{}-{}-{nanos:x}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn marked(marker: String) -> Self {
        Self {
            marker,
            markers: 0,
            report: String::new(),
            summary: None,
            run_id: None,
            folder: None,
        }
    }

    /// Reads one output line; `true` when it belongs to the report and not to the output.
    pub(super) fn take(&mut self, line: &str) -> bool {
        if line.trim_end() == self.marker {
            self.markers += 1;
            return true;
        }
        if self.markers == 1 {
            self.report.push_str(line);
            return true;
        }
        if let Some(folder) = line
            .strip_prefix(&self.marker)
            .and_then(|rest| rest.strip_prefix(' '))
        {
            self.folder = Some(PathBuf::from(folder.trim_end()));
            return true;
        }
        let line = strip_ansi(line);
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("Nextest run ID ") {
            self.run_id = rest.split_whitespace().next().map(str::to_owned);
        } else if line.starts_with("Summary [") {
            self.summary = Some(line.to_owned());
        }
        false
    }

    /// After a run that was cut short, removes its temporary files and kills its tests. Nextest
    /// gives every test a process group of its own, so stopping the command's group leaves them
    /// running. Each has the run's id in its environment.
    pub(super) fn stop_leftovers(&self) {
        use roomia_platform::process;
        if self.markers >= 2 {
            return;
        }
        // Only the two files the step makes, and the folder once it is empty.
        if let Some(folder) = self.folder.as_ref().filter(|folder| {
            folder
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(FOLDER))
        }) {
            for file in ["nextest.toml", "junit.xml"] {
                let _ = fs::remove_file(folder.join(file));
            }
            let _ = fs::remove_dir(folder);
        }
        let Some(id) = &self.run_id else {
            return;
        };
        let me = std::process::id();
        let Ok(ours) = process::terminal(me) else {
            return;
        };
        // The run id comes from command output and may even name an enclosing
        // nextest run. Require our own marker too. A matching member says
        // nothing about who started its group, so never sweep the group.
        let run = std::ffi::OsString::from(format!("NEXTEST_RUN_ID={id}"));
        let marker = std::ffi::OsString::from(format!("ROOMIA_NEXTEST_MARKER={}", self.marker));
        // A test can start a process while the list is read, so look until none is left.
        for _ in 0..10 {
            let mut found = false;
            for info in process::list() {
                let pid = info.pid;
                if pid <= 1 || pid == me || info.exited || info.group == Some(ours.group as u32) {
                    continue;
                }
                let belongs = || {
                    process::environment(pid)
                        .is_ok_and(|env| env.contains(&run) && env.contains(&marker))
                        && process::terminal(pid).is_ok_and(|term| {
                            term.group > 1
                                && term.group != ours.group
                                && term.session > 0
                                && term.session != ours.session
                        })
                };
                if !belongs() {
                    continue;
                }
                #[cfg(target_os = "linux")]
                {
                    found |= process::signal_checked(
                        pid,
                        || {
                            if belongs() {
                                process::Check::Verified
                            } else {
                                process::Check::Gone
                            }
                        },
                        process::Stop::Kill,
                    )
                    .unwrap_or(false);
                }
                #[cfg(not(target_os = "linux"))]
                if let Some(start) = process::birth(pid)
                    && belongs()
                    && process::birth(pid) == Some(start)
                {
                    found |= process::stop_process(pid, process::Stop::Kill);
                }
            }
            if !found {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// How a test ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum End {
    Passed,
    /// With the exit code of the test program: 101 for a test that panicked.
    Failed(Option<i32>),
    /// The test program was killed, as in `signal 6 (SIGABRT)`.
    Signal(String),
    TimedOut,
}

/// One test that ran.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Case {
    binary: String,
    name: String,
    end: End,
    message: String,
    stdout: String,
    stderr: String,
}

impl Case {
    fn killed(&self) -> bool {
        matches!(&self.end, End::Signal(signal) if signal.starts_with("signal 9 ") || signal == "signal 9")
    }

    /// What the test printed, its panic first, without the lines libtest prints around one test.
    fn output(&self) -> String {
        let results = [
            format!("test {} ... FAILED", self.name),
            format!("test {} - should panic ... FAILED", self.name),
        ];
        let header = format!("---- {} stdout ----", self.name);
        let listed = format!("    {}", self.name);
        let (mut started, mut ended) = (false, false);
        let mut kept = Vec::new();
        for line in self.stdout.lines() {
            if !started && (line.is_empty() || line == "running 1 test") {
                started = !line.is_empty();
                continue;
            }
            started = true;
            if !ended && let Some(before) = results.iter().find_map(|end| line.strip_suffix(end)) {
                ended = true;
                // Printed without a line break at its end.
                kept.extend((!before.is_empty()).then_some(before));
                continue;
            }
            let frame = line.is_empty()
                || line == "failures:"
                || line == header
                || line == listed
                || line.starts_with("test result: ");
            if !(ended && frame) {
                kept.push(line);
            }
        }
        let stdout = kept.join("\n");
        let parts = [self.stderr.trim(), stdout.trim()];
        let output = parts
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        if output.is_empty() && matches!(self.end, End::Failed(_)) {
            self.message.trim().to_owned()
        } else {
            output
        }
    }
}

/// The totals of nextest's `Summary` line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Totals {
    run: u64,
    passed: u64,
    failed: u64,
    skipped: u64,
}

/// `Summary [   2.072s] 10 tests run: 3 passed (1 leaky), 6 failed, 1 timed out, 1 skipped`.
/// `None` for any other form, such as the `5/10 tests run` of a run that stopped early.
fn totals(line: &str) -> Option<Totals> {
    let (_, text) = line.strip_prefix("Summary [")?.split_once(']')?;
    let (run, parts) = text.trim().split_once(" run: ")?;
    let run = run
        .strip_suffix(" tests")
        .or_else(|| run.strip_suffix(" test"))?
        .parse()
        .ok()?;
    let mut out = Totals {
        run,
        passed: 0,
        failed: 0,
        skipped: 0,
    };
    // The remarks in parentheses count tests that are in a total already.
    let mut plain = String::new();
    let mut depth = 0_u32;
    for c in parts.chars() {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.checked_sub(1)?,
            _ if depth == 0 => plain.push(c),
            _ => {}
        }
    }
    for part in plain.split(',') {
        let (count, label) = part.trim().split_once(' ')?;
        let count: u64 = count.parse().ok()?;
        match label.trim() {
            "passed" => out.passed += count,
            "failed" | "timed out" | "exec failed" => out.failed += count,
            "skipped" => out.skipped += count,
            _ => return None,
        }
    }
    (out.passed + out.failed == out.run).then_some(out)
}

/// The tests in a JUnit report and the totals of the `Summary` line, when both agree with each
/// other and with nextest's exit code.
fn read_run(
    status: Option<i32>,
    report: &str,
    summary: Option<&str>,
) -> Result<(Vec<Case>, Totals), String> {
    if report.trim().is_empty() {
        return Err("it wrote no report".into());
    }
    let cases = read_report(report)?;
    let summary = summary.ok_or("it printed no summary")?;
    let totals = totals(summary).ok_or_else(|| format!("its summary is not known: {summary}"))?;
    let failed = cases.iter().filter(|case| case.end != End::Passed).count();
    if (cases.len() as u64, failed as u64) != (totals.run, totals.failed) {
        return Err(format!(
            "its report has {} tests with {failed} failing, but it says {summary}",
            cases.len()
        ));
    }
    // 100: at least one test failed.
    if status != Some(if failed == 0 { 0 } else { 100 }) {
        return Err(format!(
            "it ended with {}, but its report has {failed} failing tests",
            status.map_or("no exit code".into(), |code| format!("exit code {code}"))
        ));
    }
    Ok((cases, totals))
}

/// The tests in nextest's JUnit report. Refuses any element or kind of failure not known here.
fn read_report(xml: &str) -> Result<Vec<Case>, String> {
    let mut cases = Vec::new();
    let mut open: Vec<String> = Vec::new();
    let mut expected = None;
    let mut suite = String::new();
    let mut case: Option<Case> = None;
    let mut text = String::new();
    for token in tokens(xml)? {
        match token {
            Token::Text(part) => text.push_str(&part),
            Token::Open(name, attributes) => {
                let get = |key: &str| {
                    attributes
                        .iter()
                        .find(|(name, _)| name == key)
                        .map(|(_, value)| value.clone())
                };
                let parent = open.last().map_or("", String::as_str);
                match (parent, name.as_str()) {
                    ("", "testsuites") if expected.is_none() => {
                        expected = Some(get("tests").and_then(|n| n.parse::<usize>().ok()));
                    }
                    ("testsuites", "testsuite") => {
                        suite = get("name").ok_or("a test suite without a name")?;
                    }
                    ("testsuite", "testcase") => {
                        case = Some(Case {
                            binary: suite.clone(),
                            name: get("name").ok_or("a test without a name")?,
                            end: End::Passed,
                            message: String::new(),
                            stdout: String::new(),
                            stderr: String::new(),
                        });
                    }
                    ("testcase", "failure" | "error") => {
                        let kind = get("type").unwrap_or_default();
                        let message = get("message").unwrap_or_default();
                        let case = case.as_mut().ok_or("a failure outside a test")?;
                        case.end = end_of(&kind, &message)
                            .ok_or_else(|| format!("its report has an unknown failure: {kind}"))?;
                        case.message = message;
                    }
                    ("testcase", "system-out" | "system-err" | "properties")
                    | ("testsuite", "properties")
                    | ("properties", "property") => {}
                    _ => return Err(format!("its report has an unknown element: {name}")),
                }
                text.clear();
                open.push(name);
            }
            Token::Close(name) => {
                if open.pop().as_deref() != Some(name.as_str()) {
                    return Err("its report is not well formed".into());
                }
                match (name.as_str(), &mut case) {
                    ("system-out", Some(case)) => case.stdout = std::mem::take(&mut text),
                    ("system-err", Some(case)) => case.stderr = std::mem::take(&mut text),
                    ("testcase", _) => cases.extend(case.take()),
                    _ => {}
                }
            }
        }
    }
    if !open.is_empty() || expected.flatten() != Some(cases.len()) {
        return Err("its report is not complete".into());
    }
    // A setup script of the workspace is reported like a test and is not in the summary.
    let script = |case: &Case| case.binary.starts_with("@setup-script:");
    if let Some(case) = cases
        .iter()
        .find(|case| script(case) && case.end != End::Passed)
    {
        return Err(format!("its setup script {} failed", case.name));
    }
    cases.retain(|case| !script(case));
    Ok(cases)
}

/// How a test ended, from the `type` and `message` of its failure in the report.
fn end_of(kind: &str, message: &str) -> Option<End> {
    // A remark about a process the test left behind.
    let kind = kind.strip_suffix(" (leaked handles)").unwrap_or(kind);
    match kind {
        "test failure" => Some(End::Failed(None)),
        "test timeout" => Some(End::TimedOut),
        "test abort" => {
            let signal = message
                .strip_suffix(" (leaked handles)")
                .unwrap_or(message)
                .strip_prefix("process aborted with ")
                .unwrap_or("a signal");
            Some(End::Signal(signal.to_owned()))
        }
        _ => kind
            .strip_prefix("test failure with exit code ")?
            .parse()
            .ok()
            .map(|code| End::Failed(Some(code))),
    }
}

enum Token {
    /// An element with its attributes. One without content is followed by its `Close`.
    Open(String, Vec<(String, String)>),
    Close(String),
    Text(String),
}

/// The part of XML that nextest's report uses: elements, attributes, text and the entities for
/// reserved characters. Comments, CDATA and document types are refused.
fn tokens(xml: &str) -> Result<Vec<Token>, String> {
    let broken = || "its report is not well formed".to_owned();
    let mut out = Vec::new();
    let mut rest = xml.trim();
    if let Some(declared) = rest.strip_prefix("<?xml") {
        rest = declared.split_once("?>").ok_or_else(broken)?.1;
    }
    while !rest.is_empty() {
        let Some(tag) = rest.strip_prefix('<') else {
            let end = rest.find('<').unwrap_or(rest.len());
            out.push(Token::Text(unescape(&rest[..end]).ok_or_else(broken)?));
            rest = &rest[end..];
            continue;
        };
        if let Some(name) = tag.strip_prefix('/') {
            let (name, after) = name.split_once('>').ok_or_else(broken)?;
            out.push(Token::Close(name.trim_end().to_owned()));
            rest = after;
            continue;
        }
        let end = tag
            .find(|c: char| c.is_whitespace() || matches!(c, '/' | '>'))
            .ok_or_else(broken)?;
        let name = &tag[..end];
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return Err(broken());
        }
        let mut attributes = Vec::new();
        rest = tag[end..].trim_start();
        let empty = loop {
            if let Some(after) = rest.strip_prefix("/>") {
                rest = after;
                break true;
            }
            if let Some(after) = rest.strip_prefix('>') {
                rest = after;
                break false;
            }
            let (key, after) = rest.split_once("=\"").ok_or_else(broken)?;
            let (value, after) = after.split_once('"').ok_or_else(broken)?;
            attributes.push((key.to_owned(), unescape(value).ok_or_else(broken)?));
            rest = after.trim_start();
        };
        out.push(Token::Open(name.to_owned(), attributes));
        if empty {
            out.push(Token::Close(name.to_owned()));
        }
    }
    Ok(out)
}

fn unescape(text: &str) -> Option<String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((before, after)) = rest.split_once('&') {
        let (entity, after) = after.split_once(';')?;
        out.push_str(before);
        out.push(match entity {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            _ => {
                let number = entity.strip_prefix('#')?;
                let code = match number.strip_prefix('x') {
                    Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                    None => number.parse().ok()?,
                };
                char::from_u32(code)?
            }
        });
        rest = after;
    }
    out.push_str(rest);
    Some(out)
}

/// Adds `line` to `text` on a line of its own.
pub(super) fn push_line(text: &mut String, line: &str) {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(line);
    text.push('\n');
}

/// `text` without the lines nextest prints about its own run.
fn without_status(text: &str) -> String {
    text.lines()
        .filter(|line| {
            let line = line.trim();
            let status = line.split_once(" [").is_some_and(|(status, _)| {
                !status.is_empty()
                    && status
                        .chars()
                        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || " -".contains(c))
            });
            let rule = !line.is_empty() && line.chars().all(|c| c == '\u{2500}');
            !(status
                || rule
                || line.starts_with("Nextest run ID ")
                || line.starts_with("Summary [")
                || line.starts_with("Starting ")
                || line == "error: test run failed")
        })
        .map(|line| format!("{line}\n"))
        .collect()
}

/// `text` without the line in which nextest repeats that its call of cargo failed: rustc's
/// errors are above it, and it names no place.
fn without_cargo_error(text: &str) -> String {
    text.lines()
        .filter(|line| {
            !(line.starts_with("error: command `") && line.contains(" exited with code "))
        })
        .map(|line| format!("{line}\n"))
        .collect()
}

/// `text` cut to about `limit` bytes, keeping its start and its end.
fn cut(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let half = limit / 2;
    let head = (0..=half).rev().find(|at| text.is_char_boundary(*at));
    let tail = (text.len() - half..=text.len()).find(|at| text.is_char_boundary(*at));
    format!(
        "{}\n{CUT_OUTPUT}\n{}",
        &text[..head.unwrap_or_default()],
        &text[tail.unwrap_or(text.len())..]
    )
}

/// The failing tests as `cargo test` prints them, each with its output.
fn failures_block(cases: &[Case]) -> String {
    let failing: Vec<&Case> = cases
        .iter()
        .filter(|case| case.end != End::Passed)
        .collect();
    let limit = (OUTPUT_BYTES / failing.len().max(1)).max(1024);
    let mut out = String::from("failures:\n");
    for case in &failing {
        out.push_str(&format!(
            "\n---- {} {} stdout ----\n",
            case.binary, case.name
        ));
        match &case.end {
            // The culprit reading knows these words from cargo: no test failed here.
            End::Signal(signal) => out.push_str(&format!(
                "process didn't exit successfully: the test program was stopped by {signal}\n"
            )),
            End::TimedOut => push_line(&mut out, CASE_TIMED_OUT),
            End::Failed(Some(code)) if *code != 101 => {
                out.push_str(&format!("the test program ended with exit code {code}\n"));
            }
            End::Failed(_) | End::Passed => {}
        }
        for line in cut(&case.output(), limit).lines() {
            // A test can print the output of another test run: it must not end this block.
            if line.trim_end() == "failures:"
                || line.starts_with("---- ")
                || line.starts_with("test result: ")
            {
                out.push_str("  ");
            }
            out.push_str(line);
            out.push('\n');
        }
    }
    out.push_str("\nfailures:\n");
    for case in &failing {
        out.push_str(&format!("    {} {}\n", case.binary, case.name));
    }
    out
}

/// What one run of both steps gave.
#[derive(Default)]
struct Attempt {
    success: bool,
    status: Option<i32>,
    timed_out: bool,
    killed: bool,
    low_memory: bool,
    ceiling_hit: Option<String>,
    counts: Option<TestCounts>,
    excerpt: String,
    /// The tests nextest ran.
    ran: BTreeSet<(String, String)>,
    doctests_passed: u64,
    /// The failing tests, when they account for the whole failure.
    failing: Option<Selection>,
}

impl Attempt {
    fn count(&mut self, passed: u64, failed: u64, ignored: u64) {
        let counts = self.counts.get_or_insert_default();
        counts.passed += passed;
        counts.failed += failed;
        counts.ignored += ignored;
    }

    /// Ends the attempt with a step that failed for a reason other than its tests.
    fn stopped(mut self, ran: &Execution, excerpt: String) -> Self {
        self.success = false;
        self.status = ran.status;
        self.timed_out = ran.timed_out;
        self.killed = ran.killed;
        self.low_memory = ran.low_memory;
        self.ceiling_hit.clone_from(&ran.ceiling_hit);
        self.failing = None;
        push_line(&mut self.excerpt, excerpt.trim_end());
        self
    }
}

/// Runs one planned command through nextest and the doctest step.
pub(super) struct Runner<'a, C> {
    pub(super) cmd: &'a TestCmd,
    pub(super) dir: &'a Path,
    pub(super) steps: Steps,
    pub(super) opts: &'a RunOpts,
    pub(super) threads: usize,
    pub(super) sandbox: Option<&'a dyn Fn(Command) -> Command>,
    pub(super) cancelled: &'a C,
    pub(super) learn: Option<(admission_costs::Learn<'a>, &'a str)>,
}

impl<C: Fn() -> bool> Runner<'_, C> {
    /// The command's outcome, under the rules `cargo test` commands have: one more run after a
    /// SIGKILL, and one retry of the failing tests, or of everything when a failure names none.
    pub(super) fn run(&self) -> TestCommandOutcome {
        let mut last = self.attempt(None);
        if last.killed && last.ceiling_hit.is_none() && !last.timed_out && !(self.cancelled)() {
            std::thread::sleep(self.opts.kill_pause);
            last = self.attempt(None);
        }
        let mut retried = false;
        let mut first_failure = None;
        let mut counts = last.counts;
        if !last.success
            && !last.timed_out
            && !last.killed
            && self.opts.retry_failed
            && !(self.cancelled)()
        {
            retried = true;
            let mut first = last.excerpt.clone();
            let again = last.failing.as_ref().and_then(|failing| {
                let again = self.attempt(Some(failing));
                // A pass counts only when exactly the failing tests ran, and a failure only when
                // it names its tests.
                let usable = if again.success {
                    again.ran == failing.cases
                        && again.doctests_passed == failing.doctests.len() as u64
                } else {
                    again.timed_out || again.killed || again.failing.is_some()
                };
                usable.then(|| (again, failing.names()))
            });
            if let Some((again, names)) = again {
                push_line(
                    &mut first,
                    &format!("retried only the failed tests: {names}"),
                );
                // The totals of the whole run, with the recovered tests moved over.
                if let (Some(all), Some(again)) = (&mut counts, again.counts) {
                    let recovered = all.failed.min(again.passed);
                    all.passed += recovered;
                    all.failed -= recovered;
                }
                last = again;
            } else if !(self.cancelled)() {
                last = self.attempt(None);
                counts = last.counts;
            }
            first_failure = Some(first);
        }

        let state = if last.timed_out {
            TestState::TimedOut
        } else if !last.success {
            TestState::Failed
        } else if retried {
            TestState::PassedOnRetry
        } else {
            TestState::Passed
        };
        TestCommandOutcome {
            folder: self.cmd.folder.clone(),
            command: self.cmd.command.clone(),
            state,
            status: last.status,
            timed_out: last.timed_out,
            killed: last.killed,
            low_memory: last.low_memory,
            ceiling_hit: last.ceiling_hit,
            retried,
            first_failure,
            excerpt: last.excerpt,
            counts,
            skip_reason: None,
        }
    }

    /// Runs only the tests of `probe`. An outcome means they failed again, twice when failures
    /// are retried. `None` says nothing about the command, which then has to run in full.
    pub(super) fn probe(&self, probe: &Probe) -> Option<TestCommandOutcome> {
        let only = Selection::of(probe)?;
        let run = || {
            let ran = self.attempt(Some(&only));
            (only.failed_again(&ran) && !(self.cancelled)()).then_some(ran)
        };
        let mut last = run()?;
        let mut first_failure = None;
        if self.opts.retry_failed {
            first_failure = Some(last.excerpt);
            last = run()?;
        }
        let mut excerpt = last.excerpt;
        push_line(
            &mut excerpt,
            &format!(
                "roomia: ran only the tests that failed before: {}",
                only.names()
            ),
        );
        Some(TestCommandOutcome {
            folder: self.cmd.folder.clone(),
            command: self.cmd.command.clone(),
            state: TestState::Failed,
            status: last.status,
            timed_out: false,
            killed: false,
            low_memory: false,
            ceiling_hit: None,
            retried: first_failure.is_some(),
            first_failure,
            excerpt,
            counts: last.counts,
            skip_reason: None,
        })
    }

    /// The options of a step that has to end by `deadline`.
    fn until(&self, deadline: Instant) -> RunOpts {
        RunOpts {
            timeout: deadline.saturating_duration_since(Instant::now()),
            gate_test_threads: Some(self.threads),
            ..self.opts.clone()
        }
    }

    /// Runs everything, or `only` some failing tests, within one time limit for all steps.
    fn attempt(&self, only: Option<&Selection>) -> Attempt {
        let deadline = Instant::now() + self.opts.timeout;
        let mut out = Attempt {
            success: true,
            status: Some(0),
            failing: Some(Selection::default()),
            ..Attempt::default()
        };
        if only.is_none_or(|only| !only.cases.is_empty()) {
            let mut capture = Capture::new();
            let ran = execute_capturing(
                self.dir,
                &self
                    .steps
                    .nextest_script(self.threads, &capture.marker, only),
                self.opts,
                self.sandbox,
                self.cancelled,
                // A few tests need less than the whole command, so they teach nothing.
                self.learn.filter(|_| only.is_none()),
                Some(&mut capture),
            );
            if ran.timed_out || ran.killed {
                let tail = ran.tail.clone();
                return out.stopped(&ran, tail);
            }
            // Cargo could not build the tests: 101 without a report.
            if ran.status == Some(101) && capture.report.trim().is_empty() {
                let errors = without_cargo_error(&ran.tail);
                return out.stopped(&ran, errors);
            }
            match read_run(ran.status, &capture.report, capture.summary.as_deref()) {
                Ok((cases, mut totals)) => {
                    if only.is_some() {
                        // These were left out by the selection, not ignored.
                        totals.skipped = 0;
                    }
                    self.add_cases(&mut out, &cases, totals, &ran.tail);
                }
                Err(why) => {
                    let mut tail = ran.tail.clone();
                    push_line(
                        &mut tail,
                        &format!("roomia: could not read the result of cargo-nextest: {why}"),
                    );
                    return out.stopped(&ran, tail);
                }
            }
            if out.killed {
                return out;
            }
        }
        if only.is_none_or(|only| !only.doctests.is_empty()) {
            let ran = execute(
                self.dir,
                &self.steps.doctest_script(only),
                &self.until(deadline),
                self.sandbox,
                self.cancelled,
                None,
            );
            out = add_doctests(out, &ran);
        }
        // Nothing ran: the command as written says whether there was something to run.
        if only.is_none()
            && out.success
            && out.counts.unwrap_or_default().passed == 0
            && !(self.cancelled)()
        {
            let ran = execute(
                self.dir,
                &self.cmd.command,
                &self.until(deadline),
                self.sandbox,
                self.cancelled,
                None,
            );
            return check_nothing_ran(out, &ran);
        }
        out
    }

    /// Adds the tests nextest ran. `tail` is the output around them.
    fn add_cases(&self, out: &mut Attempt, cases: &[Case], totals: Totals, tail: &str) {
        out.count(totals.passed, totals.failed, totals.skipped);
        out.ran = cases
            .iter()
            .map(|case| (case.binary.clone(), case.name.clone()))
            .collect();
        let failing: BTreeSet<_> = cases
            .iter()
            .filter(|case| case.end != End::Passed)
            .map(|case| (case.binary.clone(), case.name.clone()))
            .collect();
        let result = |word: &str| {
            format!(
                "test result: {word}. {} passed; {} failed; {} ignored; cargo-nextest, {} at a time",
                totals.passed, totals.failed, totals.skipped, self.threads
            )
        };
        if failing.is_empty() {
            out.excerpt = without_status(tail);
            push_line(&mut out.excerpt, &result("ok"));
            return;
        }
        out.success = false;
        out.status = Some(100);
        out.excerpt = failures_block(cases);
        out.excerpt.push('\n');
        push_line(&mut out.excerpt, &result("FAILED"));
        // As for `cargo test`: a test program, or a program a test started, was killed.
        if cases.iter().any(Case::killed) || is_sigkill(&out.excerpt) {
            out.killed = true;
            out.low_memory = low_memory();
            out.failing = None;
            out.excerpt.push_str(KILLED_NOTE);
            return;
        }
        let exact = failing.len() <= MAX_RETRIED_TESTS
            && failing
                .iter()
                .all(|(binary, name)| plain(binary) && plain(name));
        out.failing = exact.then_some(Selection {
            cases: failing,
            doctests: Vec::new(),
        });
    }
}

/// Adds the result of the doctest step to that of nextest.
fn add_doctests(mut out: Attempt, ran: &Execution) -> Attempt {
    // Cargo refuses `--doc` for packages that have no library, before it builds anything.
    let no_library = ran.status == Some(101)
        && ran.tests.passed + ran.tests.failed == 0
        && ran
            .tail
            .lines()
            .any(|line| strip_ansi(line).starts_with("error: no library targets found in package"));
    if no_library {
        return out;
    }
    out.count(ran.tests.passed, ran.tests.failed, ran.tests.ignored);
    out.doctests_passed = ran.tests.passed;
    if ran.success {
        if out.success {
            push_line(&mut out.excerpt, ran.tail.trim_end());
        }
        return out;
    }
    // The failures that count are what the excerpt shows.
    if out.success {
        out.excerpt.clear();
    }
    let text = ran.failures.clone().unwrap_or_else(|| ran.tail.clone());
    if ran.timed_out || ran.killed {
        return out.stopped(ran, text);
    }
    if out.success {
        out.status = ran.status;
    }
    out.success = false;
    push_line(&mut out.excerpt, text.trim_end());
    out.failing = out
        .failing
        .zip(ran.tests.retryable_doctests())
        .map(|(failing, doctests)| Selection {
            doctests,
            ..failing
        });
    out
}

/// The result of a run in which nextest and the doctest step found no test, after the command
/// ran as written: that has to find none either.
fn check_nothing_ran(mut out: Attempt, ran: &Execution) -> Attempt {
    let text = ran.failures.clone().unwrap_or_else(|| ran.tail.clone());
    if !ran.success {
        out.excerpt.clear();
        return out.stopped(ran, text);
    }
    let found = ran.tests.passed + ran.tests.failed;
    if found > 0 {
        out.excerpt.clear();
        let mut out = out.stopped(ran, text);
        push_line(
            &mut out.excerpt,
            &format!("roomia: cargo-nextest ran no test, but the command as written ran {found}"),
        );
        return out;
    }
    out
}

#[cfg(test)]
mod tests;
