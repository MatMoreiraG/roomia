//! Seven days of a plugin's log in a minute, for the step 0 gate (docs/plugin-design.md section
//! 10): a real process writes at the times of a timeline, dies in the middle of writes, comes
//! back, and changes version, while the PC's clock is set back and ahead. The log must verify, the
//! records of clock jumps must stand where the clock jumped, and one changed record must show.
//!
//! `ROOMIA_PLUGIN_TIMELINE=FILE` runs it on a real timeline instead of the invented one in
//! `tests/week.txt`, which describes the format. Failures name lines and records by number and
//! never print what the file holds.

use std::{
    env, fs,
    io::{BufRead, BufReader, Write as _},
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use chrono::{DateTime, TimeDelta, Utc};

use crate::{
    Anchors, Decision, Entry, Filter, Kind, Note, Options, Plugin, Status, Writer,
    clock::{Reading, simulated},
    segments, show, untrusted_time, verify, verify_all,
};

const ID: &str = "week";
const DIR: &str = "ROOMIA_TEST_WEEK_DIR";
const VERSION: &str = "ROOMIA_TEST_WEEK_VERSION";
/// Besides the crashes of the timeline, die in the middle of a write after this many jobs.
const JOBS_PER_CRASH: usize = 25;
/// Small enough for the week to rotate the log.
const SEGMENT_BYTES: u64 = 1024 * 1024;
/// Records in the write that a crash cuts: over two segments.
const CUT_RECORDS: usize = 6_000;

#[derive(Clone, PartialEq)]
enum Event {
    Job,
    Restart,
    Crash,
    Update(String),
    /// The PC's clock goes this many seconds ahead, or back.
    Clock(i64),
}

/// What the plugin's process does next.
#[derive(Clone, Copy)]
struct Step {
    real: DateTime<Utc>,
    /// What the PC's clock says at that time.
    clock: DateTime<Utc>,
    crash: bool,
}

fn timeline() -> Vec<(DateTime<Utc>, Event)> {
    let text = match env::var_os("ROOMIA_PLUGIN_TIMELINE") {
        Some(path) => fs::read_to_string(path).expect("reading the timeline"),
        None => include_str!("../tests/week.txt").to_owned(),
    };
    let mut events: Vec<(DateTime<Utc>, Event)> = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let n = n + 1;
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let mut words = line.split_whitespace();
        let at = words.next().and_then(|at| at.parse().ok());
        let event = match (words.next(), words.next(), words.next()) {
            (Some("job"), None, None) => Some(Event::Job),
            (Some("restart"), None, None) => Some(Event::Restart),
            (Some("crash"), None, None) => Some(Event::Crash),
            (Some("clock"), Some(seconds), None) => seconds.parse().ok().map(Event::Clock),
            (Some("update"), Some(version), None) => Some(Event::Update(version.into())),
            _ => None,
        };
        let (Some(at), Some(event)) = (at, event) else {
            panic!("line {n} of the timeline is not a time and an event");
        };
        assert!(
            events.last().is_none_or(|(last, _)| *last <= at),
            "line {n} of the timeline is earlier than the one before"
        );
        events.push((at, event));
    }
    events
}

/// Make sure a week without them still has crashes, a new version and clock jumps.
fn with_trouble(events: Vec<(DateTime<Utc>, Event)>) -> Vec<(DateTime<Utc>, Event)> {
    let updated = events.iter().any(|(_, e)| matches!(e, Event::Update(_)));
    let jumped = events.iter().any(|(_, e)| matches!(e, Event::Clock(_)));
    let mut jumps = [-7200, 7200].into_iter().filter(|_| !jumped);
    let half = events.len() / 2;
    let mut jobs = 0;
    let mut all = Vec::new();
    for (n, (at, event)) in events.into_iter().enumerate() {
        if n == half && !updated {
            all.push((at, Event::Update("2.0.0".into())));
        }
        jobs += usize::from(event == Event::Job);
        let crash = event == Event::Job && jobs % JOBS_PER_CRASH == 0;
        // Between two jobs, back by two hours and later ahead again.
        if event == Event::Job && matches!(all.last(), Some((_, Event::Job))) && jobs > 5 {
            all.extend(jumps.next().map(|seconds| (at, Event::Clock(seconds))));
        }
        all.push((at, event));
        if crash {
            all.push((at, Event::Crash));
        }
    }
    all
}

/// Ends the plugin's process with the test, also when the test fails.
struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Bytes in every segment of the log.
fn length(dir: &Path) -> u64 {
    let paths = segments(dir, ID).unwrap();
    let size = |path| fs::metadata(path).map_or(0, |file| file.len());
    paths.iter().map(size).sum()
}

/// One run of the plugin in a process of its own. A crash is its last event and kills it in the
/// middle of a write.
fn session(dir: &Path, version: &str, steps: &[Step]) {
    let mut child = Process(
        Command::new(env::current_exe().unwrap())
            .args(["--exact", "week::plugin_process", "--ignored"])
            .env(DIR, dir)
            .env(VERSION, version)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut input = child.0.stdin.take().unwrap();
    for step in steps {
        let [real, clock] = [step.real, step.clock].map(|time| time.timestamp_millis());
        writeln!(input, "{real} {clock} {}", step.crash).unwrap();
    }
    drop(input);
    if !steps.iter().any(|step| step.crash) {
        assert!(
            child.0.wait().unwrap().success(),
            "the plugin process failed"
        );
        return;
    }
    let cutting = dir.join("cutting");
    let limit = Instant::now() + Duration::from_secs(120);
    let mut wait = |done: &dyn Fn() -> bool| {
        while !done() {
            assert!(
                child.0.try_wait().unwrap().is_none(),
                "the plugin process failed"
            );
            assert!(Instant::now() < limit, "the plugin process is stuck");
        }
    };
    // Wait until the write starts, then until part of it reached the files. How much differs, so
    // the crashes of a week also fall around a rotation.
    let before = || -> Option<u64> {
        fs::read_to_string(&cutting)
            .ok()?
            .strip_suffix('.')?
            .parse()
            .ok()
    };
    wait(&|| before().is_some());
    let before = before().unwrap();
    let part = before * 7 % (2 * SEGMENT_BYTES);
    wait(&|| length(dir) > before + part);
    drop(child);
    fs::remove_file(cutting).unwrap();
}

/// What the broker does with a plugin's log, at the times on stdin. Not a test of its own.
#[test]
#[ignore = "started by a_week_of_use_verifies_and_one_changed_record_shows"]
fn plugin_process() {
    let Some(dir) = env::var_os(DIR) else { return };
    let dir = Path::new(&dir);
    let version = env::var(VERSION).unwrap();
    let mut steps = BufReader::new(std::io::stdin()).lines().map(|line| {
        let line = line.unwrap();
        let words: Vec<_> = line.split(' ').collect();
        let time = |word: &str| DateTime::from_timestamp_millis(word.parse().unwrap()).unwrap();
        Step {
            real: time(words[0]),
            clock: time(words[1]),
            crash: words[2] == "true",
        }
    });
    let Some(mut step) = steps.next() else { return };
    let set_clock = |step: Step| {
        // The nights between two jobs are as if the PC slept: the uptime goes on.
        simulated::set(Reading {
            at: step.clock,
            uptime: Some(Duration::from_millis(
                step.real.timestamp_millis().try_into().unwrap(),
            )),
        });
    };
    set_clock(step);
    let plugin = Plugin {
        id: ID.into(),
        module: crate::sha256_hex(version.as_bytes()),
        version,
    };
    let options = Options {
        max_segment_bytes: SEGMENT_BYTES,
        // Only the flushes below: a slow machine must not write the cut records early.
        flush_interval: Duration::MAX,
        ..Options::default()
    };
    let mut writer = Writer::open(dir, plugin, step.clock, options).unwrap();
    let mut anchors = Anchors::open(dir).unwrap();
    writer
        .append(Entry::new(Kind::Load, "runtime.load"))
        .unwrap();
    loop {
        if step.crash {
            for n in 0..CUT_RECORDS {
                let entry = Entry::new(Kind::Call, "storage.set");
                writer.append(entry.args("", &n.to_le_bytes())).unwrap();
            }
            fs::write(dir.join("cutting"), format!("{}.", length(dir))).unwrap();
            writer.flush().unwrap();
            // Without close: whatever the kill misses here, it is still a crash.
            loop {
                thread::sleep(Duration::from_secs(1));
            }
        }
        let call = Entry::new(Kind::Call, "room-status.jobs").decision(Decision::Allowed);
        writer.append(call).unwrap();
        writer
            .append(Entry::new(Kind::Export, "guest.on-event"))
            .unwrap();
        // The broker flushes within a second and looks for a due anchor all the time.
        writer.flush().unwrap();
        writer.maybe_anchor(&mut anchors, step.clock).unwrap();
        let Some(next) = steps.next() else { break };
        step = next;
        set_clock(step);
    }
    writer.anchor(&mut anchors, step.clock).unwrap();
    writer.close().unwrap();
}

#[test]
fn a_week_of_use_verifies_and_one_changed_record_shows() {
    let events = with_trouble(timeline());
    assert!(!events.is_empty(), "the timeline is empty");
    let count = |wanted: Event| events.iter().filter(|(_, e)| *e == wanted).count();
    let (jobs, crashes) = (count(Event::Job), count(Event::Crash));
    let days = (events.last().unwrap().0 - events[0].0).num_hours() as f64 / 24.0;
    assert!(
        jobs > 0 && crashes > 0,
        "the timeline needs a crash or {JOBS_PER_CRASH} jobs"
    );

    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let mut version = "1.0.0";
    let mut run = Vec::new();
    // The version and time of every job that was sent.
    let mut sent = Vec::new();
    let mut offset = TimeDelta::zero();
    // The clock of the last job, how far it was off when the session or the last jump began, and
    // the jumps the log must show.
    let mut last_clock = None;
    let mut trusted = TimeDelta::zero();
    let mut jumps = Vec::new();
    // The last job comes again at the end, so that every crash has a session after it.
    let last = [(events.last().unwrap().0, Event::Job)];
    for (at, event) in events.iter().chain(&last) {
        let clock = *at + offset;
        let mut step = |crash| {
            if run.is_empty() {
                trusted = offset;
            }
            let expected = if (offset - trusted).abs() > TimeDelta::minutes(1) {
                Some(*at + trusted)
            } else {
                last_clock.filter(|last| *last - clock > TimeDelta::seconds(2))
            };
            if let Some(expected) = expected {
                trusted = offset;
                let [expected, found] = [expected, clock].map(crate::format_time);
                jumps.push((format!("expected={expected} found={found}"), found));
            }
            last_clock = Some(clock);
            run.push(Step {
                real: *at,
                clock,
                crash,
            });
        };
        match event {
            Event::Clock(seconds) => offset += TimeDelta::seconds(*seconds),
            Event::Job => {
                sent.push((version, crate::format_time(clock)));
                step(false);
            }
            Event::Crash => {
                step(true);
                session(dir, version, &std::mem::take(&mut run));
            }
            Event::Restart => session(dir, version, &std::mem::take(&mut run)),
            Event::Update(next) => {
                session(dir, version, &std::mem::take(&mut run));
                version = next;
            }
        }
    }
    session(dir, version, &run);

    let report = verify(dir, ID).unwrap();
    assert!(report.is_intact(), "{}", report.summary());
    let seen = |wanted: fn(&Note) -> bool| report.notes.iter().filter(|note| wanted(note)).count();
    assert_eq!(
        seen(|note| matches!(note, Note::UncleanExit { .. })),
        crashes
    );
    let records = show(dir, ID, &Filter::default()).unwrap().records;
    let mut marks = Vec::new();
    for note in &report.notes {
        if let Note::UntrustedTime { seq, jump } = note {
            // It stands between the last record before the jump and the first one after it.
            let [before, mark, after] = [2, 1, 0].map(|n| &records[*seq as usize - n].at);
            assert!(before != mark && mark == after, "a mark is not at its jump");
            marks.push((jump.clone(), mark.clone()));
        }
    }
    assert!(
        marks == jumps,
        "a clock jump is missing, wrong, or shows where there was none"
    );
    assert_eq!(untrusted_time(dir, ID), !jumps.is_empty());
    assert!(report.anchors > 0);
    assert!(
        report.segments.len() > 1,
        "the timeline is too short for the log to rotate"
    );
    let jobs: Vec<_> = records
        .iter()
        .filter(|record| record.call == "room-status.jobs")
        .map(|record| (record.version.as_str(), record.at.clone()))
        .collect();
    assert!(
        jobs == sent,
        "a job is missing, or not at its time or version"
    );
    let cut = records
        .iter()
        .filter(|record| record.call == crate::RECOVER_CALL)
        .filter(|record| !record.args.starts_with("torn_bytes=0 "))
        .count();
    eprintln!(
        "{days:.1} days, {} jobs, {crashes} crashes ({cut} cut a record in half), {} clock \
         jumps, {} records in {} segments, {} anchors: ok",
        jobs.len(),
        marks.len(),
        report.records,
        report.segments.len(),
        report.anchors
    );

    // One changed character anywhere shows, with the number of the record.
    for seq in [1, report.records / 2, report.records] {
        let mut left = seq as usize;
        for path in segments(dir, ID).unwrap() {
            let text = fs::read_to_string(&path).unwrap();
            let mut lines: Vec<_> = text.split_inclusive('\n').map(str::to_owned).collect();
            if left > lines.len() {
                left -= lines.len();
                continue;
            }
            let line = &mut lines[left - 1];
            *line = line.replacen("\"micros\":0", "\"micros\":1", 1);
            fs::write(&path, lines.concat()).unwrap();
            assert_ne!(text, lines.concat());
            let checked = verify_all(dir).unwrap().remove(0).1.unwrap();
            assert!(matches!(checked.status, Status::Broken { seq: bad, .. } if bad == seq));
            fs::write(&path, text).unwrap();
            break;
        }
    }
    assert!(verify(dir, ID).unwrap().is_intact());
}
