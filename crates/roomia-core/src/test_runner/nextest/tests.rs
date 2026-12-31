use super::super::test_support::*;
use super::*;

/// Printed by cargo-nextest 0.9.155 for a workspace with one test of every outcome, with the
/// options of [`Steps::nextest_script`].
const EVERY_OUTCOME: &str = "   Compiling alpha v0.1.0 (/work/alpha)
    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.17s
\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}
 Nextest run ID 61052194-28b0-4c9d-b30c-30b0abc53651 with nextest profile: roomia-gate
    Starting 7 tests across 3 binaries (1 test skipped)
     SIGABRT [   0.043s] alpha tests::aborts
        FAIL [   0.003s] alpha tests::exits
        FAIL [   0.003s] alpha tests::fails
        SLOW [>  1.000s] alpha tests::hangs
 TERMINATING [>  2.000s] alpha tests::hangs
     TIMEOUT [   2.003s] alpha tests::hangs
     SIGKILL [   0.004s] alpha tests::killed
\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}
     Summary [   2.072s] 7 tests run: 2 passed (1 leaky), 4 failed, 1 timed out, 1 skipped
error: test run failed
";

/// The report of the same run.
const EVERY_OUTCOME_REPORT: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites name="nextest-run" tests="8" skipped="0" failures="5" errors="0" uuid="61052194-28b0-4c9d-b30c-30b0abc53651" timestamp="2026-12-30T14:14:39.328-03:00" time="2.072">
    <testsuite name="@setup-script:db" tests="1" skipped="0" errors="0" failures="0">
        <properties>
            <property name="command" value="true"/>
            <property name="args" value=""/>
        </properties>
        <testcase name="db" classname="@setup-script:db" timestamp="2026-12-30T14:14:39.328-03:00" time="0.003">
            <system-out>(stdout not captured)</system-out>
            <system-err>(stderr not captured)</system-err>
        </testcase>
    </testsuite>
    <testsuite name="beta::bin/beta" tests="1" skipped="0" errors="0" failures="0">
        <testcase name="bin_ok" classname="beta::bin/beta" timestamp="2026-12-30T14:14:39.331-03:00" time="0.003"/>
    </testsuite>
    <testsuite name="alpha::it" tests="1" skipped="0" errors="0" failures="0">
        <testcase name="ok" classname="alpha::it" timestamp="2026-12-30T14:14:39.331-03:00" time="0.003"/>
    </testsuite>
    <testsuite name="alpha" tests="5" skipped="0" errors="0" failures="5">
        <testcase name="tests::aborts" classname="alpha" timestamp="2026-12-30T14:14:39.331-03:00" time="0.043">
            <failure message="process aborted with signal 6 (SIGABRT) (leaked handles)" type="test abort (leaked handles)">process aborted with signal 6 (SIGABRT) (leaked handles)</failure>
            <system-out>
running 1 test
</system-out>
            <system-err>aborting
</system-err>
        </testcase>
        <testcase name="tests::exits" classname="alpha" timestamp="2026-12-30T14:14:39.331-03:00" time="0.003">
            <failure type="test failure with exit code 3"/>
            <system-out>
running 1 test
</system-out>
            <system-err></system-err>
        </testcase>
        <testcase name="tests::fails" classname="alpha" timestamp="2026-12-30T14:14:39.331-03:00" time="0.003">
            <failure message="thread &apos;tests::fails&apos; (717) panicked at alpha/src/lib.rs:12:93" type="test failure with exit code 101">thread &apos;tests::fails&apos; (717) panicked at alpha/src/lib.rs:12:93:
assertion `left == right` failed: a &amp; b</failure>
            <system-out>
running 1 test
out &lt;&amp;&gt; ]]&gt; &#233;
test tests::fails ... FAILED

failures:

failures:
    tests::fails

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 7 filtered out; finished in 0.00s

</system-out>
            <system-err>
thread &apos;tests::fails&apos; (717) panicked at alpha/src/lib.rs:12:93:
assertion `left == right` failed: a &amp; b
  left: 1
 right: 2
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace
</system-err>
        </testcase>
        <testcase name="tests::hangs" classname="alpha" timestamp="2026-12-30T14:14:39.331-03:00" time="2.003">
            <failure type="test timeout"/>
            <system-out>
running 1 test
</system-out>
            <system-err></system-err>
        </testcase>
        <testcase name="tests::killed" classname="alpha" timestamp="2026-12-30T14:14:39.331-03:00" time="0.004">
            <failure message="process aborted with signal 9 (SIGKILL)" type="test abort">process aborted with signal 9 (SIGKILL)</failure>
            <system-out>
running 1 test
</system-out>
            <system-err></system-err>
        </testcase>
    </testsuite>
</testsuites>"#;

const EVERY_SUMMARY: &str =
    "Summary [   2.072s] 7 tests run: 2 passed (1 leaky), 4 failed, 1 timed out, 1 skipped";

fn words(text: &str) -> Vec<String> {
    text.split_whitespace().map(str::to_owned).collect()
}

#[test]
fn plain_cargo_commands_are_translated() {
    for (command, nextest, doctest) in [
        ("cargo test", "", ""),
        ("cargo test --workspace", "--workspace", "--workspace"),
        ("cargo test --all", "--all", "--all"),
        (
            "cargo test --manifest-path Cargo.toml --workspace",
            "--manifest-path Cargo.toml --workspace",
            "--manifest-path Cargo.toml --workspace",
        ),
        (
            " cargo test -p a --package=b --no-fail-fast --locked ",
            "-p a --package b --locked",
            "-p a --package b --locked",
        ),
        // The names that mean something else to nextest.
        (
            "cargo test -q -j 4 --profile ci --release",
            "--cargo-quiet --build-jobs 4 --cargo-profile ci --release",
            "-q -j 4 --profile ci --release",
        ),
        (
            "cargo test --no-default-features -F x,y --target t",
            "--no-default-features -F x,y --target t",
            "--no-default-features -F x,y --target t",
        ),
    ] {
        let steps = translate(command).unwrap_or_else(|| panic!("{command} is not translated"));
        assert_eq!(steps.nextest, words(nextest), "{command}");
        assert_eq!(steps.doctest, words(doctest), "{command}");
    }
}

#[test]
fn other_commands_are_not_translated() {
    for command in [
        "make test",
        "cargo build",
        "cargo +nightly test",
        "cargo test some_filter",
        "cargo test --lib",
        "cargo test --doc",
        "cargo test -- --ignored",
        "cargo test --manifest-path app/Cargo.toml",
        "cargo test --manifest-path",
        "cargo test -p",
        "cargo clippy && cargo test --workspace",
        "cargo test\nmake docs",
        "cargo test --workspace | tee log",
        "RUSTFLAGS=-g cargo test",
    ] {
        assert_eq!(translate(command), None, "{command}");
    }
}

#[test]
fn both_steps_keep_the_selection_and_run_everything() {
    let steps = translate("cargo test --workspace --release").unwrap();
    let script = steps.nextest_script(6, "MARK", None);
    let run = script
        .lines()
        .find(|line| line.starts_with("cargo nextest"));
    let run = run.unwrap();
    for part in [
        "cargo nextest run --workspace --release --no-fail-fast --retries 0 ",
        " --ignore-default-filter ",
        " --test-threads 6 ",
        " --profile roomia-gate ",
    ] {
        assert!(run.contains(part), "{run}");
    }
    assert!(!run.contains(" -E "), "{run}");
    assert_eq!(
        steps.doctest_script(None),
        "cargo test --workspace --release --doc --no-fail-fast"
    );
}

#[test]
fn a_retry_selects_the_exact_tests() {
    let steps = translate("cargo test --workspace").unwrap();
    let only = Selection {
        cases: [("alpha", "tests::fails"), ("alpha::it", "fails")]
            .map(|(binary, name)| (binary.to_owned(), name.to_owned()))
            .into(),
        doctests: vec!["alpha/src/lib.rs - three (line 5)".into()],
    };
    assert!(steps.nextest_script(6, "MARK", Some(&only)).contains(
        "--workspace -E '(binary_id(=alpha) & test(=tests::fails)) + \
         (binary_id(=alpha::it) & test(=fails))' --no-fail-fast"
    ));
    assert_eq!(
        steps.doctest_script(Some(&only)),
        "cargo test --workspace --doc --no-fail-fast -- --exact 'alpha/src/lib.rs - three (line 5)'"
    );
}

#[test]
fn the_version_is_read_from_its_line() {
    assert_eq!(
        version("info: x\ncargo-nextest 0.9.155 (2c82cc5b3 2026-12-29)\nrelease: 0.9.155\n"),
        Some([0, 9, 155])
    );
    assert_eq!(version("cargo-nextest 1.0.0-rc.1\n"), Some([1, 0, 0]));
    assert_eq!(version("cargo-nextest\n"), None);
    assert_eq!(version("error: no such command: `nextest`\n"), None);
}

#[test]
fn threads_leave_two_cores_and_three_gib() {
    const GIB: u64 = 1 << 30;
    assert_eq!(free_threads(16, None), 14);
    assert_eq!(free_threads(16, Some(12 * GIB)), 14);
    assert_eq!(free_threads(16, Some(5 * GIB)), 8);
    assert_eq!(free_threads(16, Some(4 * GIB)), 4);
    assert_eq!(free_threads(16, Some(3 * GIB)), 1);
    assert_eq!(free_threads(16, Some(GIB)), 1);
    assert_eq!(free_threads(2, None), 1);
    assert_eq!(free_threads(1, None), 1);

    let mut options = opts(Duration::from_secs(5), false, 40);
    options.gate_test_threads = Some(3);
    options.env.insert("RUST_TEST_THREADS".into(), "".into());
    assert_eq!(test_threads(&options, Some(1)), 3);
    options.env.insert("RUST_TEST_THREADS".into(), "7".into());
    assert_eq!(test_threads(&options, None), 7);
}

#[test]
fn a_harness_of_its_own_is_found_in_any_tested_target() -> std::io::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let write = |folder: &str, text: &str| {
        fs::create_dir_all(root.join(folder))?;
        fs::write(root.join(folder).join("Cargo.toml"), text)
    };
    write("", "[workspace]\nmembers = [\"a\"]\n")?;
    // Cargo does not run a bench as a test, and the other workspace is not part of this one.
    write(
        "a",
        "[package]\nname = \"a\"\n[[bench]]\nname = \"b\"\nharness = false\n",
    )?;
    write(
        "other",
        "[workspace]\n[[test]]\nname = \"t\"\nharness = false\n",
    )?;
    assert_eq!(own_harness(root), None);
    let nested = "[package]\nname = \"b\"\n[[test]]\nname = \"ui\"\nharness = false\n";
    write("deep/er/b", nested)?;
    assert_eq!(own_harness(root), Some(root.join("deep/er/b/Cargo.toml")));
    Ok(())
}

#[test]
fn every_outcome_is_read() {
    let (cases, totals) = read_run(Some(100), EVERY_OUTCOME_REPORT, Some(EVERY_SUMMARY)).unwrap();
    assert_eq!(
        totals,
        Totals {
            run: 7,
            passed: 2,
            failed: 5,
            skipped: 1,
        }
    );
    let ends: Vec<_> = cases
        .iter()
        .map(|case| (case.binary.as_str(), case.name.as_str(), case.end.clone()))
        .collect();
    let abort = End::Signal("signal 6 (SIGABRT)".into());
    let kill = End::Signal("signal 9 (SIGKILL)".into());
    assert_eq!(
        ends,
        [
            ("beta::bin/beta", "bin_ok", End::Passed),
            ("alpha::it", "ok", End::Passed),
            ("alpha", "tests::aborts", abort),
            ("alpha", "tests::exits", End::Failed(Some(3))),
            ("alpha", "tests::fails", End::Failed(Some(101))),
            ("alpha", "tests::hangs", End::TimedOut),
            ("alpha", "tests::killed", kill),
        ]
    );
    let killed: Vec<_> = cases.iter().filter(|case| case.killed()).collect();
    assert_eq!(killed.len(), 1);
    assert_eq!(
        cases[4].output(),
        "thread 'tests::fails' (717) panicked at alpha/src/lib.rs:12:93:\n\
         assertion `left == right` failed: a & b\n  left: 1\n right: 2\n\
         note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n\n\
         out <&> ]]> \u{e9}"
    );

    let block = failures_block(&cases);
    for part in [
        "---- alpha tests::aborts stdout ----\nprocess didn't exit successfully: the test program \
         was stopped by signal 6 (SIGABRT)\naborting\n",
        "---- alpha tests::exits stdout ----\nthe test program ended with exit code 3\n",
        "---- alpha tests::hangs stdout ----\ntimed out: nextest stopped",
        "\nfailures:\n    alpha tests::aborts\n    alpha tests::exits\n    alpha tests::fails\n",
    ] {
        assert!(block.contains(part), "{part:?} is not in\n{block}");
    }
    assert!(!block.contains("bin_ok"), "{block}");
}

#[test]
fn a_report_that_is_not_understood_is_an_error() {
    let refused = |status, report: &str, summary: Option<&str>, part: &str| {
        let why = read_run(status, report, summary).unwrap_err();
        assert!(why.contains(part), "{why}");
    };
    let report = EVERY_OUTCOME_REPORT;
    let summary = Some(EVERY_SUMMARY);
    refused(Some(100), "", summary, "no report");
    refused(Some(100), report, None, "no summary");
    refused(Some(0), report, summary, "exit code 0");
    refused(None, report, summary, "no exit code");
    // Nextest stopped before every test ran, or counted something not known here.
    for other in [
        "Summary [   1.0s] 5/7 tests run: 1 passed, 4 failed, 1 skipped",
        "Summary [   1.0s] 7 tests run: 2 passed, 5 melted, 1 skipped",
        "Summary [   1.0s] 7 tests run: 2 passed, 4 failed, 1 skipped",
    ] {
        refused(Some(100), report, Some(other), "is not known");
    }
    let fewer = "Summary [   1.0s] 6 tests run: 1 passed, 5 failed, 1 skipped";
    refused(Some(100), report, Some(fewer), "7 tests with 5 failing");
    let kind = report.replace("test timeout", "test vanished");
    refused(Some(100), &kind, summary, "unknown failure: test vanished");
    let element = report.replace("system-err", "flakyFailure");
    refused(
        Some(100),
        &element,
        summary,
        "unknown element: flakyFailure",
    );
    let cut_short = &report[..report.len() / 2];
    assert!(read_report(cut_short).is_err());
    let dropped = report.replace(r#"<testcase name="ok""#, r#"<property name="ok""#);
    assert!(read_report(&dropped).is_err());
    let fewer = report.replace(r#"tests="8""#, r#"tests="9""#);
    refused(Some(100), &fewer, summary, "not complete");
}

#[test]
fn long_output_keeps_its_ends_and_other_runs_do_not_end_the_block() {
    let text = format!("start\u{e9}{}\u{e9}end", "x".repeat(5000));
    let short = cut(&text, 1000);
    assert!(short.len() < 1100);
    assert!(short.starts_with("start") && short.ends_with("end"));
    assert!(short.lines().any(|line| line == CUT_OUTPUT));
    assert_eq!(cut("short", 1000), "short");

    let case = Case {
        binary: "a".into(),
        name: "t".into(),
        end: End::Failed(Some(101)),
        message: String::new(),
        stdout: "\nrunning 1 test\nfailures:\ntest result: FAILED. 9 passed; 9 failed\n\
                 no break test t ... FAILED\n\nfailures:\n\n---- t stdout ----\n\
                 note: test did not panic as expected\n\nfailures:\n    t\n\n\
                 test result: FAILED. 0 passed; 1 failed\n"
            .into(),
        stderr: String::new(),
    };
    assert_eq!(
        failures_block(&[case]),
        "failures:\n\n---- a t stdout ----\n  failures:\n  test result: FAILED. 9 passed; 9 failed\n\
         no break \nnote: test did not panic as expected\n\nfailures:\n    a t\n"
    );
}

#[test]
fn the_report_is_taken_out_of_the_output() {
    let mut capture = Capture::marked("MARK".into());
    let text = format!("MARK /tmp/x y\n{EVERY_OUTCOME}\nMARK\n<a>\n</a>\nMARK\nlast\n");
    let kept: String = text
        .split_inclusive('\n')
        .filter(|line| !capture.take(line))
        .collect();
    assert_eq!(kept, format!("{EVERY_OUTCOME}\nlast\n"));
    assert_eq!(capture.report, "<a>\n</a>\n");
    assert_eq!(capture.summary.as_deref(), Some(EVERY_SUMMARY));
    assert_eq!(capture.folder.as_deref(), Some(Path::new("/tmp/x y")));
    assert_eq!(
        capture.run_id.as_deref(),
        Some("61052194-28b0-4c9d-b30c-30b0abc53651")
    );
    assert_eq!(
        without_status(EVERY_OUTCOME),
        "   Compiling alpha v0.1.0 (/work/alpha)\n    \
         Finished `test` profile [unoptimized + debuginfo] target(s) in 0.17s\n"
    );
}

/// A `cargo` that logs its arguments and answers each step from files, so no test here needs
/// cargo-nextest.
#[cfg(unix)]
mod with_a_fake_cargo {
    use super::*;
    use crate::culprit::{Culprit, Member, find_culprit};

    const FAKE: &str = r#"#!/bin/sh
echo "$*" >> "$FAKE/args"
case "$*" in
"nextest --version") cat "$FAKE/version" && exit 0; exit 101 ;;
"nextest run "*) step=nextest ;;
*" --doc "*) step=doctest ;;
*) step=cargo ;;
esac
n=$(($(cat "$FAKE/$step.count" 2>/dev/null || echo 0) + 1))
echo $n > "$FAKE/$step.count"
if [ -f "$FAKE/$step.$n.xml" ]; then
  for arg; do case $arg in roomia:*) config=${arg#roomia:} ;; esac; done
  cp "$FAKE/$step.$n.xml" "$(sed -n "s/^path = '\(.*\)'$/\1/p" "$config")"
fi
. "$FAKE/$step.$n.sh"
"#;

    struct Fake {
        dir: tempfile::TempDir,
        options: RunOpts,
    }

    impl Fake {
        fn new() -> std::io::Result<Self> {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir()?;
            let bin = dir.path().join("bin");
            fs::create_dir(&bin)?;
            fs::create_dir(dir.path().join("work"))?;
            fs::write(bin.join("cargo"), FAKE)?;
            fs::set_permissions(bin.join("cargo"), fs::Permissions::from_mode(0o755))?;
            fs::write(
                dir.path().join("version"),
                "cargo-nextest 0.9.155 (2c82cc5b3 2026-12-29)\n",
            )?;
            let mut options = opts(Duration::from_secs(20), true, 400);
            options.gate_test_threads = Some(5);
            let path = std::env::var("PATH").unwrap_or_default();
            let env = [
                ("PATH", format!("{}:{path}", bin.display())),
                ("FAKE", dir.path().display().to_string()),
                ("RUST_TEST_THREADS", String::new()),
            ];
            options
                .env
                .extend(env.map(|(name, value)| (name.to_owned(), value)));
            Ok(Self { dir, options })
        }

        /// What call `n` of `step` prints and its exit code.
        fn answer(&self, step: &str, n: u32, output: &str, status: i32) -> std::io::Result<()> {
            fs::write(
                self.dir.path().join(format!("{step}.{n}.sh")),
                format!("cat <<'END'\n{output}\nEND\nexit {status}\n"),
            )
        }

        /// Call `n` of nextest: the tests as binary, name and the kind of failure, if any.
        fn nextest(
            &self,
            n: u32,
            tests: &[(&str, &str, Option<&str>)],
            ignored: u32,
        ) -> std::io::Result<()> {
            let failed = tests.iter().filter(|test| test.2.is_some()).count();
            let mut report = format!(
                "<testsuites name=\"nextest-run\" tests=\"{}\">",
                tests.len()
            );
            for (binary, name, failure) in tests {
                report += &format!("<testsuite name=\"{binary}\"><testcase name=\"{name}\">");
                if let Some(kind) = failure {
                    report += &format!(
                        "<failure type=\"{kind}\" message=\"process aborted with signal 9 (SIGKILL)\"/>\
                         <system-err>thread '{name}' panicked at crates/calc/src/add.rs:7:5:\n\
                         output of {name}\n</system-err>"
                    );
                }
                report += "</testcase></testsuite>";
            }
            report += "</testsuites>";
            fs::write(self.dir.path().join(format!("nextest.{n}.xml")), report)?;
            let summary = format!(
                "   Compiling calc v0.1.0 (/work/calc)\n     Summary [   0.1s] {} tests run: \
                 {} passed, {failed} failed, {ignored} skipped",
                tests.len(),
                tests.len() - failed
            );
            self.answer("nextest", n, &summary, if failed > 0 { 100 } else { 0 })
        }

        fn run(&self, command: &str) -> std::io::Result<(TestOutcome, Vec<String>)> {
            let work = self.dir.path().join("work");
            let outcome = run(&work, &[cmd("", command)], &self.options);
            let args = fs::read_to_string(self.dir.path().join("args"))?;
            Ok((outcome, args.lines().map(str::to_owned).collect()))
        }
    }

    const DOCTESTS_PASS: &str = "   Doc-tests calc\n\nrunning 2 tests\n\
        test src/lib.rs - add (line 3) ... ok\ntest src/lib.rs - sub (line 9) ... ignored\n\n\
        test result: ok. 1 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out";

    const DOCTEST_FAILS: &str = "failures:\n\n---- src/lib.rs - add (line 3) stdout ----\n\
        Test executable failed (exit status: 101).\n\nfailures:\n    src/lib.rs - add (line 3)\n\n\
        test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n\n\
        error: doctest failed, to rerun pass `-p calc --doc`\nerror: 1 target failed:\n    \
        `-p calc --doc`";

    const NO_LIBRARY: &str = "error: no library targets found in package `calc`";

    const PANIC: Option<&str> = Some("test failure with exit code 101");

    fn counts(passed: u64, failed: u64, ignored: u64) -> Option<TestCounts> {
        Some(TestCounts {
            passed,
            failed,
            ignored,
        })
    }

    #[test]
    fn the_hint_question_does_not_get_the_room_env() -> anyhow::Result<()> {
        let fake = Fake::new()?;
        let room = Room::init(fake.dir.path().join("room"))?;
        let mut config = String::from("[tests]\ncommand = \"cargo test\"\n[tests.env]\n");
        for (name, value) in &fake.options.env {
            config += &format!("{name} = {value:?}\n");
        }
        fs::write(room.path().join("room.toml"), config)?;
        let policy = crate::call_policy::RoomPolicy::load(room.path())?;
        assert_eq!(policy.tests.env, fake.options.env);

        nextest_hint_wanted(&room);
        // The room's `PATH` leads to the fake cargo, which logs every call.
        assert!(!fake.dir.path().join("args").exists());
        Ok(())
    }

    #[test]
    fn totals_cover_nextest_and_the_doctests() -> std::io::Result<()> {
        let fake = Fake::new()?;
        fake.nextest(1, &[("calc", "a", None), ("calc::it", "b", None)], 3)?;
        fake.answer("doctest", 1, DOCTESTS_PASS, 0)?;
        let (outcome, args) = fake.run("cargo test --workspace")?;
        assert_eq!(outcome.state, TestState::Passed, "{outcome:?}");
        assert_eq!(outcome.counts, counts(3, 0, 4));
        // Everything that reads the outcome sees the configured command.
        assert_eq!(outcome.commands[0].command, "cargo test --workspace");
        assert_eq!(args.len(), 3, "{args:?}");
        assert_eq!(args[0], "nextest --version");
        assert!(args[1].starts_with("nextest run --workspace --no-fail-fast"));
        assert!(args[1].contains(" --test-threads 5 "), "{args:?}");
        assert_eq!(args[2], "test --workspace --doc --no-fail-fast");
        // The skip note of the check looks for this word.
        assert!(!outcome.excerpt.contains("skipped"), "{}", outcome.excerpt);
        assert!(outcome.excerpt.contains("2 passed; 0 failed; 3 ignored"));
        Ok(())
    }

    #[test]
    fn only_the_failing_cases_are_retried() -> std::io::Result<()> {
        let fake = Fake::new()?;
        let tests = [
            ("calc", "a::ok", None),
            ("calc", "a::breaks", PANIC),
            ("calc::it", "breaks", PANIC),
        ];
        fake.nextest(1, &tests, 0)?;
        fake.answer("doctest", 1, DOCTEST_FAILS, 101)?;
        fake.nextest(
            2,
            &[("calc", "a::breaks", None), ("calc::it", "breaks", None)],
            1,
        )?;
        let passed = "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out";
        fake.answer("doctest", 2, passed, 0)?;
        let (outcome, args) = fake.run("cargo test --workspace")?;
        assert_eq!(outcome.state, TestState::PassedOnRetry, "{outcome:?}");
        assert_eq!(args.len(), 5, "{args:?}");
        assert!(
            args[3].contains(
                "-E (binary_id(=calc) & test(=a::breaks)) + (binary_id(=calc::it) & test(=breaks)) "
            ),
            "{args:?}"
        );
        assert_eq!(
            args[4],
            "test --workspace --doc --no-fail-fast -- --exact src/lib.rs - add (line 3)"
        );
        // The totals of the whole run, with the recovered tests moved over.
        assert_eq!(outcome.counts, counts(5, 0, 0));
        let first = outcome.commands[0].first_failure.as_deref().unwrap();
        for part in [
            "---- calc a::breaks stdout ----\nthread 'a::breaks' panicked at",
            "output of breaks",
            "Test executable failed",
            "retried only the failed tests: calc a::breaks, calc::it breaks, \
             src/lib.rs - add (line 3)",
        ] {
            assert!(first.contains(part), "{part:?} is not in\n{first}");
        }
        Ok(())
    }

    #[test]
    fn a_case_that_fails_twice_points_to_its_job() -> std::io::Result<()> {
        let fake = Fake::new()?;
        let tests = [("calc", "add::adds", PANIC), ("calc", "ok", None)];
        fake.nextest(1, &tests, 0)?;
        fake.answer("doctest", 1, NO_LIBRARY, 101)?;
        fake.nextest(2, &tests[..1], 1)?;
        let (outcome, args) = fake.run("cargo test")?;
        assert_eq!(outcome.state, TestState::Failed);
        assert_eq!(outcome.commands[0].status, Some(100));
        assert_eq!(outcome.counts, counts(1, 1, 0));
        assert_eq!(args.len(), 4, "{args:?}");
        let member = |file: &str| Member {
            files: vec![file.into()],
            tests: Vec::new(),
        };
        let members = [
            member("crates/calc/src/mul.rs"),
            member("crates/calc/src/add.rs"),
        ];
        match find_culprit(&outcome.commands, fake.dir.path(), Path::to_owned, &members) {
            Culprit::Member { index: 1, why } => {
                assert!(why.contains("test calc add::adds failing at"), "{why}");
            }
            other => panic!("{other:?}"),
        }
        Ok(())
    }

    /// A retry that did not run exactly the failing tests says nothing about them.
    #[test]
    fn a_retry_that_ran_other_tests_repeats_the_whole_command() -> std::io::Result<()> {
        let fake = Fake::new()?;
        let failing = [("calc", "breaks", PANIC)];
        fake.nextest(1, &failing, 0)?;
        fake.nextest(2, &[], 1)?;
        fake.nextest(3, &failing, 0)?;
        for n in [1, 2] {
            fake.answer("doctest", n, NO_LIBRARY, 101)?;
        }
        let (outcome, args) = fake.run("cargo test")?;
        assert_eq!(outcome.state, TestState::Failed);
        assert_eq!(args.iter().filter(|line| line.contains(" -E ")).count(), 1);
        assert_eq!(args.len(), 6, "{args:?}");
        Ok(())
    }

    fn probed(fake: &Fake) -> std::io::Result<(TestOutcome, Vec<String>)> {
        let cmds = [cmd("", "cargo test")];
        let probe = Probe {
            folder: cmds[0].folder.clone(),
            command: cmds[0].command.clone(),
            cases: BTreeSet::from([("calc".to_owned(), "breaks".to_owned())]),
            doctests: Vec::new(),
        };
        let plan = CommandPlan {
            normal: &cmds,
            probe: Some(&probe),
            ..CommandPlan::default()
        };
        let work = fake.dir.path().join("work");
        let outcome = run_plan(
            &work,
            plan,
            &fake.options,
            None,
            || false,
            |_| {},
            |_| {},
            |_| {},
        );
        let args = fs::read_to_string(fake.dir.path().join("args"))?;
        Ok((outcome, args.lines().map(str::to_owned).collect()))
    }

    #[test]
    fn a_probe_that_fails_twice_runs_nothing_else() -> std::io::Result<()> {
        let fake = Fake::new()?;
        let failing = [("calc", "breaks", PANIC)];
        fake.nextest(1, &failing, 4)?;
        fake.nextest(2, &failing, 4)?;
        let (outcome, args) = probed(&fake)?;
        assert_eq!(outcome.state, TestState::Failed, "{outcome:?}");
        assert!(outcome.commands[0].retried);
        assert_eq!(args.len(), 3, "{args:?}");
        assert!(args[1].contains(" -E ") && args[2].contains(" -E "));
        Ok(())
    }

    #[test]
    fn a_probe_that_matched_nothing_runs_the_whole_command() -> std::io::Result<()> {
        let fake = Fake::new()?;
        fake.nextest(1, &[], 5)?;
        fake.nextest(2, &[("calc", "a", None)], 0)?;
        fake.answer("doctest", 1, NO_LIBRARY, 101)?;
        let (outcome, args) = probed(&fake)?;
        assert_eq!(outcome.state, TestState::Passed, "{outcome:?}");
        assert_eq!(outcome.counts, counts(1, 0, 0));
        let filtered = args.iter().filter(|line| line.contains(" -E ")).count();
        assert_eq!(filtered, 1, "{args:?}");
        Ok(())
    }

    #[test]
    fn a_selection_without_a_library_passes() -> std::io::Result<()> {
        let fake = Fake::new()?;
        fake.nextest(1, &[("calc::bin/calc", "a", None)], 0)?;
        fake.answer("doctest", 1, NO_LIBRARY, 101)?;
        let (outcome, _) = fake.run("cargo test -p calc")?;
        assert_eq!(outcome.state, TestState::Passed, "{outcome:?}");
        assert_eq!(outcome.counts, counts(1, 0, 0));
        Ok(())
    }

    #[test]
    fn a_compile_error_is_shown_without_nextests_own_error() -> std::io::Result<()> {
        let fake = Fake::new()?;
        let error = "error[E0308]: mismatched types\n --> crates/calc/src/add.rs:2:21\n\n\
            error: could not compile `calc` (lib test) due to 1 previous error\n\
            error: command `/bin/cargo test --no-run` exited with code 101";
        for n in [1, 2] {
            fake.answer("nextest", n, error, 101)?;
        }
        let (outcome, args) = fake.run("cargo test")?;
        assert_eq!(outcome.state, TestState::Failed);
        assert!(!outcome.commands[0].killed);
        assert_eq!(outcome.counts, None);
        // No doctest step: it would only fail on the same error.
        assert_eq!(args.len(), 3, "{args:?}");
        assert!(outcome.excerpt.contains("error[E0308]"));
        assert!(!outcome.excerpt.contains("error: command"));
        Ok(())
    }

    #[test]
    fn a_sigkilled_case_is_not_a_failing_test() -> std::io::Result<()> {
        let fake = Fake::new()?;
        for n in [1, 2] {
            fake.nextest(n, &[("calc", "big", Some("test abort"))], 0)?;
        }
        let (outcome, args) = fake.run("cargo test")?;
        assert!(outcome.killed(), "{outcome:?}");
        assert!(!outcome.commands[0].retried);
        assert!(outcome.excerpt.contains("ran out of memory"));
        assert_eq!(args.len(), 3, "{args:?}");
        Ok(())
    }

    #[test]
    fn a_result_that_cannot_be_read_fails_even_with_exit_code_0() -> std::io::Result<()> {
        let fake = Fake::new()?;
        for n in [1, 2] {
            fake.answer("nextest", n, "all fine", 0)?;
        }
        let (outcome, _) = fake.run("cargo test")?;
        assert_eq!(outcome.state, TestState::Failed);
        assert!(
            outcome
                .excerpt
                .contains("could not read the result of cargo-nextest: it wrote no report"),
            "{}",
            outcome.excerpt
        );
        Ok(())
    }

    #[test]
    fn a_run_without_tests_is_checked_against_the_command_as_written() -> std::io::Result<()> {
        for (ran, state) in [(0, TestState::Passed), (4, TestState::Failed)] {
            let mut fake = Fake::new()?;
            fake.options.retry_failed = false;
            fake.nextest(1, &[], 0)?;
            fake.answer("doctest", 1, NO_LIBRARY, 101)?;
            let result = format!("test result: ok. {ran} passed; 0 failed; 0 ignored");
            fake.answer("cargo", 1, &result, 0)?;
            let (outcome, args) = fake.run("cargo test")?;
            assert_eq!(outcome.state, state, "{outcome:?}");
            assert_eq!(args.last().map(String::as_str), Some("test"));
            assert_eq!(
                outcome.excerpt.contains("cargo-nextest ran no test"),
                state == TestState::Failed
            );
        }
        Ok(())
    }

    #[test]
    fn without_a_usable_nextest_the_command_runs_as_written() -> std::io::Result<()> {
        let passed = "test result: ok. 1 passed; 0 failed; 0 ignored";
        for (version, command, why) in [
            (None, "cargo test", "it is not installed"),
            (
                Some("cargo-nextest 0.9.99\n"),
                "cargo test",
                "version 0.9.99 is older than 0.9.155",
            ),
            (
                Some("cargo-nextest 0.9.155\n"),
                "cargo test --lib",
                "steps or flags roomia does not translate",
            ),
        ] {
            let mut fake = Fake::new()?;
            fake.options.retry_failed = false;
            let file = fake.dir.path().join("version");
            match version {
                Some(version) => fs::write(file, version)?,
                None => fs::remove_file(file)?,
            }
            fake.answer("cargo", 1, passed, 0)?;
            let (outcome, args) = fake.run(command)?;
            assert_eq!(outcome.state, TestState::Passed);
            assert_eq!(outcome.counts, counts(1, 0, 0));
            assert_eq!(
                args.last().map(String::as_str),
                command.strip_prefix("cargo ")
            );
            let notes: Vec<_> = outcome
                .excerpt
                .lines()
                .filter(|line| line.starts_with("roomia: ran this command as written"))
                .collect();
            assert_eq!(notes.len(), 1, "{}", outcome.excerpt);
            assert!(notes[0].contains(why), "{}", notes[0]);
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cleanup_stops_the_marked_member_and_spares_its_group_leader() -> std::io::Result<()> {
        use roomia_platform::process;
        use std::io::{BufRead, BufReader};
        let mut capture = Capture::new();
        let id = format!("fake-{}", capture.marker);
        capture.take(&format!("Nextest run ID {id}"));
        // Only the inner shell has both markers. It blocks on our open pipe.
        // The outer shell should survive to return success.
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            "ROOMIA_NEXTEST_MARKER=$1 sh -c 'echo ready; read line'; exit 0",
            "sh",
            &capture.marker,
        ])
        .env("NEXTEST_RUN_ID", id)
        .env_remove("ROOMIA_NEXTEST_MARKER")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped());
        let mut other = process::spawn_group(&mut cmd)?;
        let mut ready = String::new();
        BufReader::new(other.child().stdout.take().unwrap()).read_line(&mut ready)?;
        assert_eq!(ready.trim(), "ready");
        capture.stop_leftovers();
        let until = Instant::now() + Duration::from_secs(5);
        while process::pid_is_running(other.child().id()) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        let status = other.child().try_wait()?;
        other.child().wait()?;
        assert!(
            status.is_some_and(|status| status.success()),
            "the group leader was killed or its child survived"
        );
        Ok(())
    }

    /// Nextest gives each test a process group of its own, which the end of the command's group
    /// does not reach.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_time_limit_also_stops_the_tests_nextest_started() -> std::io::Result<()> {
        let mut fake = Fake::new()?;
        fake.options.timeout = Duration::from_secs(3);
        let id = format!("fake-{}", std::process::id());
        fs::write(
            fake.dir.path().join("nextest.1.sh"),
            format!(
                "echo ' Nextest run ID {id} with nextest profile: roomia-gate'\n\
                 NEXTEST_RUN_ID={id} setsid sh -c 'echo $$ > \"$FAKE/test.pid\"; exec sleep 60' &\n\
                 sleep 60\n"
            ),
        )?;
        let (outcome, _) = fake.run("cargo test")?;
        assert_eq!(outcome.state, TestState::TimedOut);
        let pid = fs::read_to_string(fake.dir.path().join("test.pid"))?;
        let pid: u32 = pid.trim().parse().unwrap();
        let gone = Instant::now() + Duration::from_secs(5);
        let running = || {
            roomia_platform::process::list()
                .iter()
                .any(|process| process.pid == pid && !process.exited)
        };
        while running() && Instant::now() < gone {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!running(), "the test still runs as {pid}");
        Ok(())
    }
}
