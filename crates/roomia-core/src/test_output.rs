//! Test totals from the output of the runners the gate knows: cargo, pytest, go test, jest,
//! vitest, maven surefire, gradle, ctest, dotnet test and mocha. The runner is picked from the
//! command that ran ([`runners`]); [`counts`] reads passed, failed and ignored from its output.
//! A command of no known runner gives no totals, so an `echo` of a summary line never counts.

use std::borrow::Cow;

use crate::test_runner::TestCounts;

/// A test runner whose output roomia reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Runner {
    Cargo,
    Pytest,
    Go,
    Jest,
    Vitest,
    Maven,
    Gradle,
    Ctest,
    Dotnet,
    Mocha,
}

impl Runner {
    pub const ALL: [Runner; 10] = [
        Runner::Cargo,
        Runner::Pytest,
        Runner::Go,
        Runner::Jest,
        Runner::Vitest,
        Runner::Maven,
        Runner::Gradle,
        Runner::Ctest,
        Runner::Dotnet,
        Runner::Mocha,
    ];

    /// This runner's totals in `text`, or `None` when the text has none of its summary lines.
    pub fn counts(self, text: &str) -> Option<TestCounts> {
        match self {
            Runner::Cargo => cargo(text),
            Runner::Pytest => pytest(text),
            Runner::Go => go(text),
            Runner::Jest => jest(text),
            Runner::Vitest => vitest(text),
            Runner::Maven => maven(text),
            Runner::Gradle => gradle(text),
            Runner::Ctest => ctest(text),
            Runner::Dotnet => dotnet(text),
            Runner::Mocha => mocha(text),
        }
    }
}

/// The runners `command` may run, in the order they appear. A package script (`npm test`,
/// `yarn test`, `pnpm test`, `bun test`) may run jest, vitest or mocha, so it gives those three
/// when the command names no runner itself. Empty for a command of no known runner (`make
/// test`, a shell script).
pub fn runners(command: &str) -> Vec<Runner> {
    let words: Vec<&str> = command
        .split(|c: char| c.is_whitespace() || matches!(c, ';' | '&' | '|' | '(' | ')' | '"' | '\''))
        .filter(|word| !word.is_empty())
        .collect();
    let mut found = Vec::new();
    let mut script = false;
    for (index, word) in words.iter().enumerate() {
        let name = word.rsplit('/').next().unwrap_or(word);
        // The subcommand: the next word that is not a flag or a cargo toolchain.
        let subcommand = || {
            words[index + 1..]
                .iter()
                .find(|word| !word.starts_with('-') && !word.starts_with('+'))
                .copied()
        };
        let runner = match name {
            "cargo" if subcommand() == Some("test") => Some(Runner::Cargo),
            "pytest" | "py.test" => Some(Runner::Pytest),
            "go" if subcommand() == Some("test") => Some(Runner::Go),
            "jest" => Some(Runner::Jest),
            "vitest" => Some(Runner::Vitest),
            "mocha" | "_mocha" => Some(Runner::Mocha),
            "mvn" | "mvnw" => Some(Runner::Maven),
            "gradle" | "gradlew" => Some(Runner::Gradle),
            "ctest" => Some(Runner::Ctest),
            "dotnet" if subcommand() == Some("test") => Some(Runner::Dotnet),
            "npm" | "yarn" | "pnpm" | "bun" => {
                script = true;
                None
            }
            _ => None,
        };
        if let Some(runner) = runner
            && !found.contains(&runner)
        {
            found.push(runner);
        }
    }
    if found.is_empty() && script {
        found = vec![Runner::Jest, Runner::Vitest, Runner::Mocha];
    }
    found
}

/// The totals in the output of `command`, read by the first of its [`runners`] that finds them.
pub fn counts(command: &str, output: &str) -> Option<TestCounts> {
    let text = strip_ansi(output);
    runners(command)
        .into_iter()
        .find_map(|runner| runner.counts(&text))
}

/// `text` without terminal colour codes (jest and pytest colour their summaries on a terminal).
pub fn strip_ansi(text: &str) -> Cow<'_, str> {
    if !text.contains('\u{1b}') {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        if chars.peek() == Some(&'[') {
            chars.next();
            // Parameters until the final byte, '@' to '~'.
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        }
    }
    Cow::Owned(out)
}

/// Running totals of one parser; `found` once a summary was read.
#[derive(Default)]
struct Tally {
    counts: TestCounts,
    found: bool,
}

impl Tally {
    fn add(&mut self, passed: u64, failed: u64, ignored: u64) {
        self.counts.passed += passed;
        self.counts.failed += failed;
        self.counts.ignored += ignored;
        self.found = true;
    }

    fn done(self) -> Option<TestCounts> {
        self.found.then_some(self.counts)
    }
}

/// `"12 passed"` as `(12, "passed")`.
fn number_and_label(part: &str) -> Option<(u64, &str)> {
    let mut words = part.split_whitespace();
    let number = words.next()?.parse().ok()?;
    Some((number, words.next()?))
}

/// `"Failures: 2"` as `("Failures", 2)`.
fn label_and_number(part: &str) -> Option<(&str, u64)> {
    let (label, number) = part.split_once(':')?;
    Some((label.trim(), number.trim().parse().ok()?))
}

/// cargo test: `test result: FAILED. 3 passed; 1 failed; 2 ignored; 0 measured; 0 filtered out`,
/// one line per test binary. Same reading as `jobs::test_counts` (private there, jobs.rs ~2266).
fn cargo(text: &str) -> Option<TestCounts> {
    let mut tally = Tally::default();
    for line in text.lines() {
        let Some((_, summary)) = line.split_once("test result: ") else {
            continue;
        };
        let (mut passed, mut failed, mut ignored) = (None, None, 0);
        for part in summary.split(';') {
            let mut words = part.split_whitespace().rev();
            if let (Some(label), Some(Ok(count))) = (words.next(), words.next().map(str::parse)) {
                match label {
                    "passed" => passed = Some(count),
                    "failed" => failed = Some(count),
                    "ignored" => ignored = count,
                    _ => {}
                }
            }
        }
        if let (Some(passed), Some(failed)) = (passed, failed) {
            tally.add(passed, failed, ignored);
        }
    }
    tally.done()
}

/// pytest: `==== 1 failed, 4 passed, 1 skipped, 1 xfailed, 1 error in 0.12s ====` (also without
/// the `=` rule under `-q`). Errors count as failed, skipped and xfailed as ignored, xpassed as
/// passed; deselected, warnings and reruns are left out.
fn pytest(text: &str) -> Option<TestCounts> {
    let mut tally = Tally::default();
    'lines: for line in text.lines() {
        let line = line.trim().trim_matches('=').trim();
        let Some((summary, time)) = line.rsplit_once(" in ") else {
            continue;
        };
        if !time.starts_with(|c: char| c.is_ascii_digit()) || !time.contains('s') {
            continue;
        }
        let (mut passed, mut failed, mut ignored, mut known) = (0, 0, 0, false);
        for part in summary.split(", ") {
            let Some((count, label)) = number_and_label(part) else {
                continue 'lines;
            };
            match label {
                "passed" | "xpassed" => passed += count,
                "failed" | "error" | "errors" => failed += count,
                "skipped" | "xfailed" => ignored += count,
                "deselected" | "warning" | "warnings" | "rerun" | "reruns" => continue,
                _ => continue 'lines,
            }
            known = true;
        }
        if known {
            tally.add(passed, failed, ignored);
        }
    }
    tally.done()
}

/// go test: only verbose output (`-v`) names every test, as `--- PASS: TestX (0.00s)`, `--- FAIL:`
/// and `--- SKIP:`; subtests count like tests. Without `-v` go prints only failing tests and one
/// line per package, so there is no honest total and this gives `None`.
fn go(text: &str) -> Option<TestCounts> {
    if !text.lines().any(|line| line.starts_with("=== RUN")) {
        return None;
    }
    let mut tally = Tally::default();
    for line in text.lines() {
        let line = line.trim_start();
        if line.starts_with("--- PASS: ") {
            tally.add(1, 0, 0);
        } else if line.starts_with("--- FAIL: ") {
            tally.add(0, 1, 0);
        } else if line.starts_with("--- SKIP: ") {
            tally.add(0, 0, 1);
        }
    }
    tally.done()
}

/// jest: `Tests:       1 failed, 1 skipped, 1 todo, 4 passed, 7 total`. Skipped and todo count
/// as ignored.
fn jest(text: &str) -> Option<TestCounts> {
    let mut tally = Tally::default();
    for line in text.lines() {
        let Some(summary) = line.trim().strip_prefix("Tests:") else {
            continue;
        };
        let (mut passed, mut failed, mut ignored) = (0, 0, 0);
        for part in summary.split(',') {
            match number_and_label(part) {
                Some((count, "passed")) => passed += count,
                Some((count, "failed")) => failed += count,
                Some((count, "skipped" | "todo")) => ignored += count,
                _ => {}
            }
        }
        tally.add(passed, failed, ignored);
    }
    tally.done()
}

/// vitest: `      Tests  1 failed | 10 passed | 2 skipped (13)`. Skipped and todo count as
/// ignored.
fn vitest(text: &str) -> Option<TestCounts> {
    let mut tally = Tally::default();
    for line in text.lines() {
        let Some(summary) = line
            .trim()
            .strip_prefix("Tests ")
            .map(|rest| rest.rsplit_once('(').map_or(rest, |(before, _)| before))
        else {
            continue;
        };
        let (mut passed, mut failed, mut ignored, mut known) = (0, 0, 0, false);
        for part in summary.split('|') {
            match number_and_label(part) {
                Some((count, "passed")) => passed += count,
                Some((count, "failed")) => failed += count,
                Some((count, "skipped" | "todo")) => ignored += count,
                _ => continue,
            }
            known = true;
        }
        if known {
            tally.add(passed, failed, ignored);
        }
    }
    tally.done()
}

/// mocha (spec reporter): `  3 passing (12ms)`, `  1 pending`, `  2 failing`. Pending counts
/// as ignored.
fn mocha(text: &str) -> Option<TestCounts> {
    let mut tally = Tally::default();
    for line in text.lines() {
        match number_and_label(line) {
            Some((count, "passing")) => tally.add(count, 0, 0),
            Some((count, "failing")) => tally.add(0, count, 0),
            Some((count, "pending")) => tally.add(0, 0, count),
            _ => {}
        }
    }
    tally.done()
}

/// The log level maven puts before each line (`[INFO]`, `[ERROR]`...), removed.
pub fn maven_line(line: &str) -> &str {
    ["[INFO]", "[ERROR]", "[WARNING]", "[WARN]", "[DEBUG]"]
        .iter()
        .find_map(|level| line.strip_prefix(level))
        .unwrap_or(line)
        .trim()
}

/// maven surefire: the `Results:` total `Tests run: 8, Failures: 1, Errors: 1, Skipped: 2`, one
/// per module. The per-class lines carry `Time elapsed` and are left out. Errors count as
/// failed; passed is what is left of the run.
fn maven(text: &str) -> Option<TestCounts> {
    let mut tally = Tally::default();
    for line in text.lines() {
        let line = maven_line(line.trim());
        if !line.starts_with("Tests run:") || line.contains("Time elapsed") {
            continue;
        }
        let (mut run, mut failures, mut errors, mut skipped) = (None, 0, 0, 0);
        for part in line.split(',') {
            match label_and_number(part) {
                Some(("Tests run", count)) => run = Some(count),
                Some(("Failures", count)) => failures = count,
                Some(("Errors", count)) => errors = count,
                Some(("Skipped", count)) => skipped = count,
                _ => {}
            }
        }
        if let Some(run) = run {
            let failed = failures + errors;
            tally.add(run.saturating_sub(failed + skipped), failed, skipped);
        }
    }
    tally.done()
}

/// gradle: `6 tests completed, 1 failed, 2 skipped`, printed per test task when something did
/// not pass. Without it, the per-test lines `CalculatorTest > testAdd() PASSED` that
/// `testLogging` prints. A passing build with neither gives `None`: gradle printed no tests.
fn gradle(text: &str) -> Option<TestCounts> {
    let mut summary = Tally::default();
    let mut lines = Tally::default();
    for line in text.lines() {
        let line = line.trim();
        let mut parts = line.split(", ");
        if let Some(first) = parts.next()
            && let Some((total, "test" | "tests")) = number_and_label(first)
            && first.ends_with(" completed")
        {
            let (mut failed, mut skipped) = (0, 0);
            for part in parts {
                match number_and_label(part) {
                    Some((count, "failed")) => failed = count,
                    Some((count, "skipped")) => skipped = count,
                    _ => {}
                }
            }
            summary.add(total.saturating_sub(failed + skipped), failed, skipped);
            continue;
        }
        if line.starts_with("> ") || !line.contains(" > ") {
            continue;
        }
        if line.ends_with(" PASSED") {
            lines.add(1, 0, 0);
        } else if line.ends_with(" FAILED") {
            lines.add(0, 1, 0);
        } else if line.ends_with(" SKIPPED") {
            lines.add(0, 0, 1);
        }
    }
    summary.done().or_else(|| lines.done())
}

/// One ctest result line, `2/4 Test #2: div ......***Failed    0.01 sec`, as the test name and
/// its status (`Passed`, `Failed`, `Not Run (Disabled)`, `Timeout`...).
pub fn ctest_line(line: &str) -> Option<(&str, &str)> {
    let (progress, rest) = line.trim().split_once(" Test #")?;
    let (done, total) = progress.split_once('/')?;
    if done.parse::<u64>().is_err() || total.parse::<u64>().is_err() {
        return None;
    }
    let (_, rest) = rest.split_once(": ")?;
    let (name, status) = rest.split_once(" .").unwrap_or((rest, ""));
    let status = status
        .trim_start_matches('.')
        .trim()
        .trim_start_matches('*');
    Some((name.trim(), status))
}

/// Whether a ctest status is a test that did not run rather than one that failed.
pub fn ctest_not_run(status: &str) -> bool {
    status.starts_with("Not Run") || status.starts_with("Skipped") || status.contains("Disabled")
}

/// ctest: one result line per test; skipped and disabled tests count as ignored. Without those
/// lines, the summary `67% tests passed, 1 tests failed out of 3`.
fn ctest(text: &str) -> Option<TestCounts> {
    let mut lines = Tally::default();
    let mut summary = Tally::default();
    for line in text.lines() {
        if let Some((_, status)) = ctest_line(line) {
            if status.starts_with("Passed") {
                lines.add(1, 0, 0);
            } else if ctest_not_run(status) {
                lines.add(0, 0, 1);
            } else {
                lines.add(0, 1, 0);
            }
            continue;
        }
        let Some((_, rest)) = line.trim().split_once("% tests passed, ") else {
            continue;
        };
        let Some((failed, total)) = rest.split_once(" tests failed out of ") else {
            continue;
        };
        if let (Ok(failed), Ok(total)) = (failed.trim().parse::<u64>(), total.trim().parse::<u64>())
        {
            summary.add(total.saturating_sub(failed), failed, 0);
        }
    }
    lines.done().or_else(|| summary.done())
}

/// dotnet test: one line per test assembly, `Failed!  - Failed:     1, Passed:    11, Skipped:
/// 1, Total:    13, Duration: 52 ms - Calc.Tests.dll (net8.0)`; or the Microsoft.Testing.Platform
/// block after `Test run summary:` with `failed: 1`, `succeeded: 11`, `skipped: 1`.
fn dotnet(text: &str) -> Option<TestCounts> {
    let mut tally = Tally::default();
    let mut platform: Option<(u64, u64, u64)> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with("Test run summary:") {
            platform = Some((0, 0, 0));
            continue;
        }
        if let Some((passed, failed, skipped)) = platform.as_mut() {
            match label_and_number(line) {
                Some(("succeeded", count)) => *passed += count,
                Some(("failed", count)) => *failed += count,
                Some(("skipped", count)) => *skipped += count,
                Some(("total", _)) => {}
                _ => {
                    tally.add(*passed, *failed, *skipped);
                    platform = None;
                }
            }
            continue;
        }
        let Some(rest) = ["Passed!", "Failed!", "Skipped!"]
            .iter()
            .find_map(|outcome| line.strip_prefix(outcome))
            .and_then(|rest| rest.trim_start().strip_prefix("- "))
        else {
            continue;
        };
        let (mut passed, mut failed, mut skipped, mut known) = (0, 0, 0, false);
        for part in rest.split(',') {
            match label_and_number(part) {
                Some(("Passed", count)) => passed = count,
                Some(("Failed", count)) => failed = count,
                Some(("Skipped", count)) => skipped = count,
                _ => continue,
            }
            known = true;
        }
        if known {
            tally.add(passed, failed, skipped);
        }
    }
    if let Some((passed, failed, skipped)) = platform {
        tally.add(passed, failed, skipped);
    }
    tally.done()
}

/// Output of each runner, for the parsers' and the failure digest's tests. Written from what
/// each tool prints (versions in the comments), not captured from a real run.
#[cfg(test)]
pub(crate) mod fixtures {
    pub const CARGO_PASSED: &str = "\
   Compiling calc v0.1.0 (/work/calc)
    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.61s
     Running unittests src/lib.rs (target/debug/deps/calc-1f2e3d4c5b6a7980)

running 3 tests
test tests::adds ... ok
test tests::subtracts ... ok
test tests::slow ... ignored

test result: ok. 2 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.00s

   Doc-tests calc

running 1 test
test src/lib.rs - add (line 3) ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.21s
";

    pub const CARGO_FAILED: &str = "\
running 1 test
test tests::divides ... FAILED

failures:

---- tests::divides stdout ----

thread 'tests::divides' panicked at src/lib.rs:20:9:
assertion `left == right` failed
  left: 3
 right: 2
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace


failures:
    tests::divides

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

error: test failed, to rerun pass `--lib`
";

    pub const CARGO_MIXED: &str = "\
running 4 tests
test tests::adds ... ok
test tests::divides ... FAILED
test tests::slow ... ignored
test tests::subtracts ... ok

test result: FAILED. 2 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.00s
";

    // pytest 8.2
    pub const PYTEST_PASSED: &str = "\
============================= test session starts ==============================
platform linux -- Python 3.12.3, pytest-8.2.1, pluggy-1.5.0
rootdir: /work/calc
configfile: pyproject.toml
collected 6 items

tests/test_calc.py ......                                                [100%]

============================== 6 passed in 0.03s ===============================
";

    pub const PYTEST_FAILED: &str = "\
============================= test session starts ==============================
platform linux -- Python 3.12.3, pytest-8.2.1, pluggy-1.5.0
rootdir: /work/calc
collected 2 items

tests/test_calc.py FF                                                    [100%]

=================================== FAILURES ===================================
___________________________________ test_div ___________________________________

    def test_div():
>       assert div(6, 2) == 2
E       assert 3.0 == 2
E        +  where 3.0 = div(6, 2)

tests/test_calc.py:8: AssertionError
______________________________ TestCalc.test_sub _______________________________

self = <tests.test_calc.TestCalc object at 0x7f3a2c1b2d50>

    def test_sub(self):
>       assert sub(3, 1) == 1
E       assert 2 == 1
E        +  where 2 = sub(3, 1)

tests/test_calc.py:13: AssertionError
=========================== short test summary info ============================
FAILED tests/test_calc.py::test_div - assert 3.0 == 2
FAILED tests/test_calc.py::TestCalc::test_sub - assert 2 == 1
============================== 2 failed in 0.05s ===============================
";

    pub const PYTEST_MIXED: &str = "\
============================= test session starts ==============================
collected 8 items

tests/test_calc.py .F.s.x                                                [ 75%]
tests/test_db.py .E                                                      [100%]

==================================== ERRORS ====================================
_________________________ ERROR at setup of test_query _________________________

    @pytest.fixture
    def db():
>       return connect(\"postgres://localhost/test\")
E       ConnectionRefusedError: [Errno 111] Connection refused

tests/conftest.py:6: ConnectionRefusedError
=================================== FAILURES ===================================
___________________________________ test_div ___________________________________

    def test_div():
>       assert div(6, 2) == 2
E       assert 3.0 == 2

tests/test_calc.py:8: AssertionError
=========================== short test summary info ============================
FAILED tests/test_calc.py::test_div - assert 3.0 == 2
ERROR tests/test_db.py::test_query - ConnectionRefusedError: [Errno 111] Connection refused
=========== 1 failed, 4 passed, 1 skipped, 1 xfailed, 1 error in 0.12s ===========
";

    // go 1.22, go test -v ./...
    pub const GO_PASSED: &str = "\
=== RUN   TestAdd
--- PASS: TestAdd (0.00s)
=== RUN   TestSub
=== RUN   TestSub/positive
=== RUN   TestSub/negative
--- PASS: TestSub (0.00s)
    --- PASS: TestSub/positive (0.00s)
    --- PASS: TestSub/negative (0.00s)
=== RUN   TestSlow
    calc_test.go:30: skipping in short mode
--- SKIP: TestSlow (0.00s)
PASS
ok  \texample.com/calc\t0.004s
";

    pub const GO_FAILED: &str = "\
=== RUN   TestDiv
    calc_test.go:14: Div(6, 2) = 3, want 2
--- FAIL: TestDiv (0.00s)
FAIL
FAIL\texample.com/calc\t0.003s
FAIL
";

    pub const GO_MIXED: &str = "\
=== RUN   TestAdd
--- PASS: TestAdd (0.00s)
=== RUN   TestDiv
=== RUN   TestDiv/by_two
    calc_test.go:21: Div(6, 2) = 3, want 2
=== RUN   TestDiv/by_one
--- FAIL: TestDiv (0.00s)
    --- FAIL: TestDiv/by_two (0.00s)
    --- PASS: TestDiv/by_one (0.00s)
=== RUN   TestSlow
    calc_test.go:40: skipping in short mode
--- SKIP: TestSlow (0.00s)
FAIL
FAIL\texample.com/calc\t0.005s
=== RUN   TestParse
--- PASS: TestParse (0.00s)
PASS
ok  \texample.com/calc/parse\t0.002s
FAIL
";

    /// go test ./... without -v: only failing tests are named.
    pub const GO_QUIET_FAILED: &str = "\
--- FAIL: TestDiv (0.00s)
    calc_test.go:14: Div(6, 2) = 3, want 2
FAIL
FAIL\texample.com/calc\t0.003s
ok  \texample.com/calc/parse\t0.002s
?   \texample.com/calc/cmd\t[no test files]
FAIL
";

    pub const GO_BUILD_FAILED: &str = "\
# example.com/calc [example.com/calc.test]
./calc_test.go:9:2: undefined: Mul
FAIL\texample.com/calc [build failed]
FAIL
";

    // jest 29
    pub const JEST_PASSED: &str = "\
 PASS  src/calc.test.js
  Calculator
    \u{2713} adds (2 ms)
    \u{2713} subtracts
    \u{25cb} skipped multiplies

Test Suites: 1 passed, 1 total
Tests:       1 skipped, 2 passed, 3 total
Snapshots:   0 total
Time:        0.412 s, estimated 1 s
Ran all test suites.
";

    pub const JEST_FAILED: &str = "\
 FAIL  src/calc.test.js
  Calculator
    \u{2715} divides (4 ms)

  \u{25cf} Calculator \u{203a} divides

    expect(received).toBe(expected) // Object.is equality

    Expected: 2
    Received: 3

      4 | describe('Calculator', () => {
      5 |   test('divides', () => {
    > 6 |     expect(div(6, 2)).toBe(2);
        |                       ^
      7 |   });
      8 | });

      at Object.toBe (src/calc.test.js:6:23)

Test Suites: 1 failed, 1 total
Tests:       1 failed, 1 total
Snapshots:   0 total
Time:        0.389 s
Ran all test suites.
";

    pub const JEST_MIXED: &str = "\
 PASS  src/parse.test.js
 FAIL  src/calc.test.js
  \u{25cf} Calculator \u{203a} divides

    expect(received).toBe(expected) // Object.is equality

    Expected: 2
    Received: 3

      at Object.toBe (src/calc.test.js:6:23)

Test Suites: 1 failed, 1 passed, 2 total
Tests:       1 failed, 1 skipped, 1 todo, 4 passed, 7 total
Snapshots:   0 total
Time:        0.733 s
Ran all test suites.
";

    // vitest 2
    pub const VITEST_PASSED: &str = "
 RUN  v2.1.8 /work/calc

 \u{2713} src/calc.test.ts (3 tests | 1 skipped) 3ms

 Test Files  1 passed (1)
      Tests  2 passed | 1 skipped (3)
   Start at  10:15:42
   Duration  312ms (transform 41ms, setup 0ms, collect 30ms, tests 3ms, environment 0ms, prepare 88ms)
";

    pub const VITEST_FAILED: &str = "
 RUN  v2.1.8 /work/calc

 \u{276f} src/calc.test.ts (1 test | 1 failed) 5ms
   \u{d7} Calculator > divides 3ms
     \u{2192} expected 3 to be 2 // Object.is equality

\u{23af}\u{23af}\u{23af}\u{23af}\u{23af}\u{23af}\u{23af} Failed Tests 1 \u{23af}\u{23af}\u{23af}\u{23af}\u{23af}\u{23af}\u{23af}

 FAIL  src/calc.test.ts > Calculator > divides
AssertionError: expected 3 to be 2 // Object.is equality

- Expected
+ Received

- 2
+ 3

 \u{276f} src/calc.test.ts:6:23
      4| describe('Calculator', () => {
      5|   it('divides', () => {
      6|     expect(div(6, 2)).toBe(2)
       |                       ^
      7|   })
      8| })

\u{23af}\u{23af}\u{23af}\u{23af}\u{23af}\u{23af}\u{23af}\u{23af}\u{23af}\u{23af}\u{23af}\u{23af}[1/1]\u{23af}

 Test Files  1 failed (1)
      Tests  1 failed (1)
   Start at  10:16:03
   Duration  298ms (transform 40ms, setup 0ms, collect 29ms, tests 5ms, environment 0ms, prepare 80ms)
";

    pub const VITEST_MIXED: &str = "
 \u{2713} src/parse.test.ts (4 tests) 2ms
 \u{276f} src/calc.test.ts (4 tests | 1 failed | 1 skipped) 6ms
   \u{d7} Calculator > divides 3ms
     \u{2192} expected 3 to be 2 // Object.is equality

 Test Files  1 failed | 1 passed (2)
      Tests  1 failed | 6 passed | 1 skipped (8)
   Start at  10:17:20
   Duration  402ms
";

    // mocha 10, spec reporter
    pub const MOCHA_PASSED: &str = "

  Calculator
    add
      \u{2714} adds two numbers
      \u{2714} adds negatives
    divide
      - divides by zero


  2 passing (6ms)
  1 pending

";

    pub const MOCHA_FAILED: &str = "

  Calculator
    divide
      1) returns the quotient


  0 passing (7ms)
  1 failing

  1) Calculator
       divide
         returns the quotient:

      AssertionError [ERR_ASSERTION]: Expected values to be strictly equal:

3 !== 2

      + expected - actual

      -3
      +2

      at Context.<anonymous> (test/calc.test.js:12:14)
      at process.processImmediate (node:internal/timers:478:21)

";

    pub const MOCHA_MIXED: &str = "

  Calculator
    \u{2714} adds
    \u{2714} subtracts
    1) divides
    - multiplies
  Parser
    \u{2714} parses numbers
    2) rejects letters


  3 passing (11ms)
  1 pending
  2 failing

  1) Calculator
       divides:

      AssertionError [ERR_ASSERTION]: Expected values to be strictly equal:

3 !== 2

      at Context.<anonymous> (test/calc.test.js:12:14)

  2) Parser
       rejects letters:
     Error: expected parse to throw
      at Context.<anonymous> (test/parse.test.js:20:11)

";

    // maven 3.9, surefire 3.2
    pub const MAVEN_PASSED: &str = "\
[INFO] -------------------------------------------------------
[INFO]  T E S T S
[INFO] -------------------------------------------------------
[INFO] Running com.example.CalculatorTest
[WARNING] Tests run: 4, Failures: 0, Errors: 0, Skipped: 1, Time elapsed: 0.041 s -- in com.example.CalculatorTest
[INFO] Running com.example.ParserTest
[INFO] Tests run: 2, Failures: 0, Errors: 0, Skipped: 0, Time elapsed: 0.007 s -- in com.example.ParserTest
[INFO]
[INFO] Results:
[INFO]
[WARNING] Tests run: 6, Failures: 0, Errors: 0, Skipped: 1
[INFO]
[INFO] ------------------------------------------------------------------------
[INFO] BUILD SUCCESS
[INFO] ------------------------------------------------------------------------
[INFO] Total time:  2.134 s
";

    pub const MAVEN_FAILED: &str = "\
[INFO] Running com.example.CalculatorTest
[ERROR] Tests run: 2, Failures: 2, Errors: 0, Skipped: 0, Time elapsed: 0.052 s <<< FAILURE! -- in com.example.CalculatorTest
[ERROR] com.example.CalculatorTest.testDivide -- Time elapsed: 0.011 s <<< FAILURE!
org.opentest4j.AssertionFailedError: expected: <2> but was: <3>
\tat org.junit.jupiter.api.AssertionFailureBuilder.build(AssertionFailureBuilder.java:151)
\tat com.example.CalculatorTest.testDivide(CalculatorTest.java:27)

[ERROR] com.example.CalculatorTest.testSubtract -- Time elapsed: 0.002 s <<< FAILURE!
org.opentest4j.AssertionFailedError: expected: <1> but was: <2>
\tat com.example.CalculatorTest.testSubtract(CalculatorTest.java:33)

[INFO]
[INFO] Results:
[INFO]
[ERROR] Failures:
[ERROR]   CalculatorTest.testDivide:27 expected: <2> but was: <3>
[ERROR]   CalculatorTest.testSubtract:33 expected: <1> but was: <2>
[INFO]
[ERROR] Tests run: 2, Failures: 2, Errors: 0, Skipped: 0
[INFO]
[INFO] ------------------------------------------------------------------------
[INFO] BUILD FAILURE
[INFO] ------------------------------------------------------------------------
[ERROR] Failed to execute goal org.apache.maven.plugins:maven-surefire-plugin:3.2.5:test (default-test) on project calc: There are test failures.
";

    // surefire 2.22: test names as method(class)
    pub const MAVEN_MIXED: &str = "\
[INFO] Running com.example.CalculatorTest
[ERROR] Tests run: 3, Failures: 1, Errors: 1, Skipped: 0, Time elapsed: 0.06 s <<< FAILURE! - in com.example.CalculatorTest
[ERROR] testDivide(com.example.CalculatorTest)  Time elapsed: 0.012 s  <<< FAILURE!
org.opentest4j.AssertionFailedError: expected: <2> but was: <3>
\tat com.example.CalculatorTest.testDivide(CalculatorTest.java:27)

[ERROR] testParse(com.example.CalculatorTest)  Time elapsed: 0.003 s  <<< ERROR!
java.lang.NumberFormatException: For input string: \"x\"
\tat java.base/java.lang.Integer.parseInt(Integer.java:661)
\tat com.example.CalculatorTest.testParse(CalculatorTest.java:40)

[INFO] Running com.example.ParserTest
[WARNING] Tests run: 5, Failures: 0, Errors: 0, Skipped: 2, Time elapsed: 0.01 s - in com.example.ParserTest
[INFO]
[INFO] Results:
[INFO]
[ERROR] Failures:
[ERROR]   CalculatorTest.testDivide:27 expected: <2> but was: <3>
[ERROR] Errors:
[ERROR]   CalculatorTest.testParse:40 \u{bb} NumberFormat For input string: \"x\"
[INFO]
[ERROR] Tests run: 8, Failures: 1, Errors: 1, Skipped: 2
[INFO]
[INFO] BUILD FAILURE
";

    pub const MAVEN_COMPILE_FAILED: &str = "\
[INFO] Compiling 3 source files with javac [debug target 17] to target/classes
[INFO] -------------------------------------------------------------
[ERROR] COMPILATION ERROR :
[INFO] -------------------------------------------------------------
[ERROR] /work/calc/src/main/java/com/example/Calculator.java:[12,16] cannot find symbol
  symbol:   variable y
  location: class com.example.Calculator
[INFO] 1 error
[INFO] -------------------------------------------------------------
[INFO] BUILD FAILURE
";

    // gradle 8.7 with testLogging { events \"passed\", \"skipped\", \"failed\" }
    pub const GRADLE_PASSED: &str = "\
> Task :compileJava
> Task :compileTestJava
> Task :test

CalculatorTest > testAdd() PASSED

CalculatorTest > testSubtract() PASSED

CalculatorTest > testMultiply() SKIPPED

BUILD SUCCESSFUL in 3s
4 actionable tasks: 4 executed
";

    pub const GRADLE_FAILED: &str = "\
> Task :test FAILED

CalculatorTest > testDivide() FAILED
    org.opentest4j.AssertionFailedError at CalculatorTest.java:27

CalculatorTest > testSubtract() FAILED
    org.opentest4j.AssertionFailedError at CalculatorTest.java:33

2 tests completed, 2 failed

FAILURE: Build failed with an exception.

* What went wrong:
Execution failed for task ':test'.
> There were failing tests. See the report at: file:///work/calc/build/reports/tests/test/index.html

* Try:
> Run with --scan to get full insights.

BUILD FAILED in 2s
3 actionable tasks: 1 executed, 2 up-to-date
";

    pub const GRADLE_MIXED: &str = "\
> Task :test

CalculatorTest > testAdd() PASSED

CalculatorTest > testDivide() FAILED
    org.opentest4j.AssertionFailedError: expected: <2> but was: <3>
        at app//org.junit.jupiter.api.AssertionFailureBuilder.build(AssertionFailureBuilder.java:151)
        at app//com.example.CalculatorTest.testDivide(CalculatorTest.java:27)

CalculatorTest > testMultiply() SKIPPED

6 tests completed, 1 failed, 2 skipped

> Task :test FAILED

FAILURE: Build failed with an exception.
";

    // ctest 3.28
    pub const CTEST_PASSED: &str = "\
Test project /work/calc/build
    Start 1: add
1/3 Test #1: add ..............................   Passed    0.01 sec
    Start 2: sub
2/3 Test #2: sub ..............................   Passed    0.01 sec
    Start 3: slow
3/3 Test #3: slow .............................***Skipped   0.00 sec

100% tests passed, 0 tests failed out of 3

Total Test time (real) =   0.03 sec

The following tests did not run:
\t  3 - slow (Skipped)
";

    /// With --output-on-failure.
    pub const CTEST_FAILED: &str = "\
Test project /work/calc/build
    Start 1: div
1/2 Test #1: div ..............................***Failed    0.01 sec
div(6, 2) = 3, want 2
/work/calc/tests/div.c:14: assertion failed

    Start 2: parse
2/2 Test #2: parse ............................***Exception: SegFault  0.12 sec

0% tests passed, 2 tests failed out of 2

Total Test time (real) =   0.14 sec

The following tests FAILED:
\t  1 - div (Failed)
\t  2 - parse (SEGFAULT)
Errors while running CTest
Output from these tests are in: /work/calc/build/Testing/Temporary/LastTest.log
Use \"--rerun-failed --output-on-failure\" to re-run the failed cases verbosely.
";

    pub const CTEST_MIXED: &str = "\
Test project /work/calc/build
    Start 1: add
1/4 Test #1: add ..............................   Passed    0.01 sec
    Start 2: div
2/4 Test #2: div ..............................***Failed    0.01 sec
    Start 3: slow
3/4 Test #3: slow .............................***Timeout  10.01 sec
    Start 4: gpu
4/4 Test #4: gpu ..............................***Not Run (Disabled)   0.00 sec

33% tests passed, 2 tests failed out of 3

Total Test time (real) =  10.04 sec

The following tests did not run:
\t  4 - gpu (Disabled)

The following tests FAILED:
\t  2 - div (Failed)
\t  3 - slow (Timeout)
Errors while running CTest
";

    // dotnet 8 SDK, vstest with xunit
    pub const DOTNET_PASSED: &str = "\
  Determining projects to restore...
  All projects are up-to-date for restore.
  Calc -> /work/calc/src/Calc/bin/Debug/net8.0/Calc.dll
  Calc.Tests -> /work/calc/tests/Calc.Tests/bin/Debug/net8.0/Calc.Tests.dll
Test run for /work/calc/tests/Calc.Tests/bin/Debug/net8.0/Calc.Tests.dll (.NETCoreApp,Version=v8.0)
Microsoft (R) Test Execution Command Line Tool Version 17.10.0 (x64)
Copyright (c) Microsoft Corporation.  All rights reserved.

Starting test execution, please wait...
A total of 1 test files matched the specified pattern.

Passed!  - Failed:     0, Passed:    12, Skipped:     1, Total:    13, Duration: 48 ms - Calc.Tests.dll (net8.0)
";

    pub const DOTNET_FAILED: &str = "\
Starting test execution, please wait...
A total of 1 test files matched the specified pattern.
  Failed Calc.Tests.CalculatorTests.Divide [4 ms]
  Error Message:
   Assert.Equal() Failure: Values differ
Expected: 2
Actual:   3
  Stack Trace:
     at Calc.Tests.CalculatorTests.Divide() in /work/calc/tests/Calc.Tests/CalculatorTests.cs:line 21
   at System.RuntimeMethodHandle.InvokeMethod(Object target, Void** arguments, Signature sig, Boolean isConstructor)

Failed!  - Failed:     1, Passed:     0, Skipped:     0, Total:     1, Duration: 4 ms - Calc.Tests.dll (net8.0)
";

    pub const DOTNET_MIXED: &str = "\
  Failed Calc.Tests.CalculatorTests.Divide [4 ms]
  Error Message:
   Assert.Equal() Failure: Values differ
Expected: 2
Actual:   3
  Stack Trace:
     at Calc.Tests.CalculatorTests.Divide() in /work/calc/tests/Calc.Tests/CalculatorTests.cs:line 21

Failed!  - Failed:     1, Passed:     9, Skipped:     2, Total:    12, Duration: 61 ms - Calc.Tests.dll (net8.0)
Passed!  - Failed:     0, Passed:     5, Skipped:     0, Total:     5, Duration: 12 ms - Parse.Tests.dll (net8.0)
";

    // dotnet 9 SDK with Microsoft.Testing.Platform
    pub const DOTNET_PLATFORM_MIXED: &str = "\
failed Divide (4ms)
  Assert.AreEqual failed. Expected:<2>. Actual:<3>.

Test run summary: Failed! - /work/calc/tests/Calc.Tests/bin/Debug/net9.0/Calc.Tests.dll (net9.0|x64)
  total: 13
  failed: 1
  succeeded: 11
  skipped: 1
  duration: 512ms
";

    pub const DOTNET_BUILD_FAILED: &str = "\
  Determining projects to restore...
  All projects are up-to-date for restore.
/work/calc/src/Calc/Calculator.cs(12,16): error CS0103: The name 'y' does not exist in the current context [/work/calc/src/Calc/Calc.csproj]

Build FAILED.

/work/calc/src/Calc/Calculator.cs(12,16): error CS0103: The name 'y' does not exist in the current context [/work/calc/src/Calc/Calc.csproj]
    0 Warning(s)
    1 Error(s)
";
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;

    fn totals(passed: u64, failed: u64, ignored: u64) -> Option<TestCounts> {
        Some(TestCounts {
            passed,
            failed,
            ignored,
        })
    }

    #[test]
    fn the_runner_is_picked_from_the_command() {
        let cases: &[(&str, &[Runner])] = &[
            ("cargo test --workspace", &[Runner::Cargo]),
            ("cargo +nightly test", &[Runner::Cargo]),
            ("cargo build", &[]),
            ("cargo nextest run", &[]),
            ("python -m pytest -q", &[Runner::Pytest]),
            ("uv run pytest tests/", &[Runner::Pytest]),
            ("go test -v ./...", &[Runner::Go]),
            ("go vet ./...", &[]),
            ("npx jest --ci", &[Runner::Jest]),
            ("npx vitest run", &[Runner::Vitest]),
            ("./node_modules/.bin/mocha", &[Runner::Mocha]),
            (
                "npm test",
                &[Runner::Jest, Runner::Vitest, Runner::Mocha][..],
            ),
            ("./mvnw -q test", &[Runner::Maven]),
            ("mvn -B verify", &[Runner::Maven]),
            ("./gradlew test", &[Runner::Gradle]),
            (
                "cmake --build build && ctest --test-dir build",
                &[Runner::Ctest],
            ),
            ("dotnet test --nologo", &[Runner::Dotnet]),
            ("dotnet build", &[]),
            ("make test", &[]),
            ("echo 'test result: ok. 1 passed; 0 failed'", &[]),
        ];
        for (command, expected) in cases {
            assert_eq!(runners(command), *expected, "{command}");
        }
    }

    #[test]
    fn cargo_totals() {
        assert_eq!(counts("cargo test", CARGO_PASSED), totals(3, 0, 1));
        assert_eq!(counts("cargo test", CARGO_FAILED), totals(0, 1, 0));
        assert_eq!(counts("cargo test", CARGO_MIXED), totals(2, 1, 1));
    }

    #[test]
    fn pytest_totals() {
        assert_eq!(counts("pytest", PYTEST_PASSED), totals(6, 0, 0));
        assert_eq!(counts("pytest", PYTEST_FAILED), totals(0, 2, 0));
        // The error counts as failed, skipped and xfailed as ignored.
        assert_eq!(counts("python -m pytest", PYTEST_MIXED), totals(4, 2, 2));
        assert_eq!(
            counts(
                "pytest -q",
                "..F\n1 failed, 2 passed, 3 warnings in 0.20s\n"
            ),
            totals(2, 1, 0)
        );
        assert_eq!(counts("pytest", "no tests ran in 0.01s\n"), None);
    }

    #[test]
    fn go_totals() {
        assert_eq!(counts("go test -v ./...", GO_PASSED), totals(4, 0, 1));
        assert_eq!(counts("go test -v ./...", GO_FAILED), totals(0, 1, 0));
        assert_eq!(counts("go test -v ./...", GO_MIXED), totals(3, 2, 1));
        // Without -v go names no passing test: no total rather than a wrong one.
        assert_eq!(counts("go test ./...", GO_QUIET_FAILED), None);
    }

    #[test]
    fn jest_totals() {
        assert_eq!(counts("npx jest", JEST_PASSED), totals(2, 0, 1));
        assert_eq!(counts("npx jest", JEST_FAILED), totals(0, 1, 0));
        assert_eq!(counts("npm test", JEST_MIXED), totals(4, 1, 2));
    }

    #[test]
    fn vitest_totals() {
        assert_eq!(counts("vitest run", VITEST_PASSED), totals(2, 0, 1));
        assert_eq!(counts("vitest run", VITEST_FAILED), totals(0, 1, 0));
        assert_eq!(counts("pnpm test", VITEST_MIXED), totals(6, 1, 1));
    }

    #[test]
    fn mocha_totals() {
        assert_eq!(counts("mocha", MOCHA_PASSED), totals(2, 0, 1));
        assert_eq!(counts("mocha", MOCHA_FAILED), totals(0, 1, 0));
        assert_eq!(counts("yarn test", MOCHA_MIXED), totals(3, 2, 1));
    }

    #[test]
    fn maven_totals() {
        assert_eq!(counts("mvn test", MAVEN_PASSED), totals(5, 0, 1));
        assert_eq!(counts("mvn test", MAVEN_FAILED), totals(0, 2, 0));
        // Errors count as failed; the per-class lines are not added again.
        assert_eq!(counts("./mvnw test", MAVEN_MIXED), totals(4, 2, 2));
        assert_eq!(counts("mvn test", MAVEN_COMPILE_FAILED), None);
    }

    #[test]
    fn gradle_totals() {
        assert_eq!(counts("gradle test", GRADLE_PASSED), totals(2, 0, 1));
        assert_eq!(counts("./gradlew test", GRADLE_FAILED), totals(0, 2, 0));
        // The summary wins over the per-test lines it covers.
        assert_eq!(counts("./gradlew test", GRADLE_MIXED), totals(3, 1, 2));
        assert_eq!(
            counts("./gradlew test", "BUILD SUCCESSFUL in 3s\n"),
            None,
            "gradle printed no tests"
        );
    }

    #[test]
    fn ctest_totals() {
        assert_eq!(counts("ctest", CTEST_PASSED), totals(2, 0, 1));
        assert_eq!(counts("ctest", CTEST_FAILED), totals(0, 2, 0));
        // A timeout fails; a disabled test is ignored.
        assert_eq!(counts("ctest", CTEST_MIXED), totals(1, 2, 1));
        assert_eq!(
            counts("ctest", "67% tests passed, 1 tests failed out of 3\n"),
            totals(2, 1, 0)
        );
    }

    #[test]
    fn dotnet_totals() {
        assert_eq!(counts("dotnet test", DOTNET_PASSED), totals(12, 0, 1));
        assert_eq!(counts("dotnet test", DOTNET_FAILED), totals(0, 1, 0));
        // One line per test assembly, summed.
        assert_eq!(counts("dotnet test", DOTNET_MIXED), totals(14, 1, 2));
        assert_eq!(
            counts("dotnet test", DOTNET_PLATFORM_MIXED),
            totals(11, 1, 1)
        );
        assert_eq!(counts("dotnet test", DOTNET_BUILD_FAILED), None);
    }

    #[test]
    fn colour_codes_and_unknown_commands() {
        let coloured = "\u{1b}[1mTests:\u{1b}[22m       \u{1b}[1m\u{1b}[31m1 failed\u{1b}[39m\u{1b}[22m, \u{1b}[1m\u{1b}[32m3 passed\u{1b}[39m\u{1b}[22m, 4 total\n";
        assert_eq!(counts("jest", coloured), totals(3, 1, 0));
        // An unknown command is not read, even when its output looks like a runner's.
        assert_eq!(counts("make test", CARGO_MIXED), None);
        assert_eq!(counts("sh run-tests.sh", PYTEST_PASSED), None);
    }
}
