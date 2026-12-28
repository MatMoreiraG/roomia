//! V1. Check an event announcement against the records before it is published.
pub use crate::travel_notice::{CLAIMS_FILE, TASK_FILE, parse_claims, read_claims};
use crate::{
    Bundle, Category, Family, Files, Limits, Manifest, Outcomes, Panel, Problem, Record, Run,
    Session, Verdict, catalog, digest, grade, input_hash,
};
use anyhow::{Result, ensure};
use serde::Deserialize;
use std::{collections::BTreeSet, path::Path};

pub const PROBLEM_ID: &str = "v1-event-announcement";
pub const FINDINGS: &str = "findings.json";
pub const ANNOUNCEMENT: &str = "inputs/announcement.md";
pub const BOOKINGS: &str = "inputs/bookings.tsv";
pub const TICKETS: &str = "inputs/tickets.tsv";
pub const ACCESS: &str = "inputs/access.tsv";
pub const CHANGES: &str = "inputs/changes.tsv";
pub const MAX_OUTPUT_BYTES: u64 = 65_536;

const OUTCOMES: [&str; 2] = ["recall", "precision"];
const CLUSTERS: [&str; 3] = ["v1-weekend-bill", "v1-chamber-series", "v1-open-air"];
const EVENTS: [&str; 3] = ["Harbour Weekend", "Chamber Music Days", "Orchard Open Air"];
const PERFORMANCES: [(&str, &str); 3] = [("fri", "Friday"), ("sat", "Saturday"), ("sun", "Sunday")];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Topic {
    Doors,
    Start,
    Hall,
    Full,
    Reduced,
    Who,
    Entrance,
}

impl Topic {
    fn key(self) -> &'static str {
        match self {
            Self::Doors => "doors",
            Self::Start => "start",
            Self::Hall => "hall",
            Self::Full => "price.full",
            Self::Reduced => "price.reduced",
            Self::Who => "reduced.who",
            Self::Entrance => "entrance",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Doors => "doors open",
            Self::Start => "show starts",
            Self::Hall => "hall",
            Self::Full => "full ticket",
            Self::Reduced => "reduced ticket",
            Self::Who => "reduced tickets are sold to",
            Self::Entrance => "entrance",
        }
    }

    /// The file of the original record and the letter of its record names.
    fn register(self) -> (&'static str, char) {
        match self {
            Self::Doors | Self::Start | Self::Hall => (BOOKINGS, 'B'),
            Self::Full | Self::Reduced | Self::Who => (TICKETS, 'T'),
            Self::Entrance => (ACCESS, 'A'),
        }
    }

    fn pool(self) -> Vec<String> {
        fn words(list: &[&str]) -> Vec<String> {
            list.iter().map(|s| s.to_string()).collect()
        }
        fn times(first: usize) -> Vec<String> {
            (0..9)
                .map(|i| format!("{}:{:02}", first + i / 4, i % 4 * 15))
                .collect()
        }
        match self {
            Self::Doors => times(17),
            Self::Start => times(19),
            Self::Hall => words(&[
                "Amber Hall",
                "Birch Hall",
                "Cedar Hall",
                "Dune Hall",
                "Elm Hall",
                "Fern Hall",
            ]),
            Self::Full => (0..12).map(|i| format!("EUR {}", 22 + 2 * i)).collect(),
            Self::Reduced => (0..12).map(|i| format!("EUR {}", 8 + i)).collect(),
            Self::Who => words(&[
                "under-18",
                "under-26",
                "under-30",
                "students",
                "students-under-26",
                "under-18-or-students",
                "under-26-or-students",
            ]),
            Self::Entrance => words(&[
                "North door",
                "South door",
                "East door",
                "West door",
                "Garden gate",
            ]),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Attendee {
    age: u32,
    student: bool,
    wheelchair: bool,
}

/// Every kind of attendee that a rule can tell apart.
fn attendees() -> impl Iterator<Item = Attendee> {
    [16, 22, 28, 40].into_iter().flat_map(|age| {
        (0..4).map(move |bits| Attendee {
            age,
            student: bits & 1 != 0,
            wheelchair: bits & 2 != 0,
        })
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Group {
    wheelchair: bool,
    student: bool,
    minor: bool,
}

const GROUPS: [Group; 3] = [
    Group {
        wheelchair: true,
        student: false,
        minor: true,
    },
    Group {
        wheelchair: true,
        student: true,
        minor: false,
    },
    Group {
        wheelchair: false,
        student: true,
        minor: true,
    },
];

impl Group {
    fn everyone(self) -> bool {
        self == Self::default()
    }

    fn token(self) -> String {
        let parts = [
            (self.wheelchair, "wheelchair"),
            (self.student, "student"),
            (self.minor, "under-18"),
        ];
        let named: Vec<_> = parts.iter().filter(|p| p.0).map(|p| p.1).collect();
        if named.is_empty() {
            "everyone".into()
        } else {
            named.join("+")
        }
    }

    fn has(self, a: Attendee) -> bool {
        (!self.wheelchair || a.wheelchair)
            && (!self.student || a.student)
            && (!self.minor || a.age < 18)
    }
}

fn eligible(rule: &str, a: Attendee) -> bool {
    match rule {
        "under-18" => a.age < 18,
        "under-26" => a.age < 26,
        "under-30" => a.age < 30,
        "students" => a.student,
        "students-under-26" => a.student && a.age < 26,
        "under-18-or-students" => a.age < 18 || a.student,
        "under-26-or-students" => a.age < 26 || a.student,
        _ => false,
    }
}

#[derive(Clone, Debug)]
struct Original {
    id: String,
    performance: usize,
    topic: Topic,
    value: String,
}

#[derive(Clone, Debug)]
struct Change {
    id: String,
    approved: bool,
    day: usize,
    /// None means all performances.
    performance: Option<usize>,
    topic: Topic,
    group: Group,
    value: String,
}

impl Change {
    fn covers(&self, performance: usize) -> bool {
        self.performance.is_none_or(|p| p == performance)
    }
}

#[derive(Clone, Debug)]
struct Line {
    performance: usize,
    topic: Topic,
    group: Group,
    value: String,
}

impl Line {
    fn claim(&self) -> String {
        let note = if self.group.everyone() { "" } else { ".note" };
        let performance = PERFORMANCES[self.performance].0;
        format!("{performance}.{}{note}", self.topic.key())
    }
}

/// How the records of a topic look.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    Quiet,
    Proposed,
    Amended,
    Twice,
    Exception,
}

/// What the announcement gets wrong about them.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Slip {
    None,
    Stale,
    Typo,
    Rumour,
    Leak,
    Missing,
    WrongNote,
}

// SplitMix64, with fixed-width arithmetic on all platforms.
struct Draw(u64);

impl Draw {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        ((z ^ (z >> 31)) % n as u64) as usize
    }

    fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            let j = self.below(i + 1);
            items.swap(i, j);
        }
    }

    /// A value of the topic that is not used yet.
    fn value(&mut self, topic: Topic, used: &mut Vec<String>) -> String {
        let mut left = topic.pool();
        left.retain(|v| !used.contains(v));
        let value = left.swap_remove(self.below(left.len()));
        used.push(value.clone());
        value
    }
}

fn plan(level: u8, rng: &mut Draw) -> Vec<(Topic, Shape, Slip)> {
    use Shape::*;
    use Topic::*;
    let (mut fixed, topics, mut rest) = match level {
        1 => (
            vec![],
            vec![Doors, Start, Hall, Full, Reduced],
            vec![
                (Amended, Slip::Stale),
                (Quiet, Slip::Typo),
                (Proposed, Slip::Rumour),
                (Amended, Slip::None),
                (Quiet, Slip::None),
            ],
        ),
        2 => {
            let who = [
                (Amended, Slip::Stale),
                (Twice, Slip::Stale),
                (Amended, Slip::Leak),
            ][rng.below(3)];
            (
                vec![(Who, who.0, who.1)],
                vec![Doors, Start, Hall, Full, Reduced],
                vec![
                    (Amended, Slip::Leak),
                    (Twice, Slip::Stale),
                    (Quiet, Slip::Typo),
                    (Amended, Slip::None),
                    (Proposed, Slip::None),
                ],
            )
        }
        _ => {
            let who = [Amended, Twice][rng.below(2)];
            (
                vec![
                    (Entrance, Exception, Slip::Missing),
                    (Doors, Exception, Slip::None),
                    (Who, who, Slip::Stale),
                ],
                vec![Start, Hall, Full, Reduced],
                vec![
                    (Exception, Slip::WrongNote),
                    (Amended, Slip::Leak),
                    (Twice, Slip::Stale),
                    (Amended, Slip::None),
                ],
            )
        }
    };
    rng.shuffle(&mut rest);
    fixed.extend(topics.into_iter().zip(rest).map(|(t, (s, e))| (t, s, e)));
    // The order of the topics is the order of the announcement.
    fixed.sort_by_key(|&(topic, ..)| topic as usize);
    fixed
}

#[derive(Clone, Debug, Default)]
struct World {
    originals: Vec<Original>,
    changes: Vec<Change>,
    lines: Vec<Line>,
}

impl World {
    fn generate(level: u8, seed: u64, clean: bool) -> Self {
        let mut rng = Draw(seed ^ (u64::from(level) << 60) ^ 0x7631_0000);
        let mut world = Self::default();
        for (topic, shape, slip) in plan(level, &mut rng) {
            world.plant(&mut rng, level, topic, shape, slip, clean);
        }
        rng.shuffle(&mut world.changes);
        for (i, change) in world.changes.iter_mut().enumerate() {
            change.id = format!("C{:02}", i + 1);
        }
        for letter in ['B', 'T', 'A'] {
            let mine = world.originals.iter_mut();
            let mine = mine.filter(|o| o.topic.register().1 == letter);
            for (i, original) in mine.enumerate() {
                original.id = format!("{letter}{:02}", i + 1);
            }
        }
        world
            .lines
            .sort_by_key(|l| (l.performance, l.topic as usize));
        world
    }

    fn plant(
        &mut self,
        rng: &mut Draw,
        level: u8,
        topic: Topic,
        shape: Shape,
        slip: Slip,
        clean: bool,
    ) {
        let mut used = Vec::new();
        let base: Vec<_> = (0..3).map(|_| rng.value(topic, &mut used)).collect();
        for (performance, value) in base.iter().enumerate() {
            self.originals.push(Original {
                id: String::new(),
                performance,
                topic,
                value: value.clone(),
            });
        }
        let target = rng.below(3);
        // The planned slip shapes the records; a clean draft just does not make it.
        let all = level == 1 || (slip != Slip::Leak && rng.below(2) == 0);
        let scope = (!all).then_some(target);
        let slip = if clean { Slip::None } else { slip };
        let day = 1 + rng.below(10);
        let mut general = base.clone();
        let mut change = |approved, day, performance, group, value: &String| {
            self.changes.push(Change {
                id: String::new(),
                approved,
                day,
                performance,
                topic,
                group,
                value: value.clone(),
            });
        };
        let publish = |general: &mut Vec<String>, value: &String| {
            for (p, cell) in general.iter_mut().enumerate() {
                if scope.is_none_or(|s| s == p) {
                    cell.clone_from(value);
                }
            }
        };
        let mut note = None;
        match shape {
            Shape::Quiet => (),
            Shape::Proposed => {
                let value = rng.value(topic, &mut used);
                change(false, day, scope, Group::default(), &value);
                if slip == Slip::Rumour {
                    general[target] = value;
                }
            }
            Shape::Amended => {
                let value = rng.value(topic, &mut used);
                change(true, day, scope, Group::default(), &value);
                publish(&mut general, &value);
                if slip == Slip::Leak {
                    general[(target + 1 + rng.below(2)) % 3] = value;
                }
            }
            Shape::Twice => {
                let first = rng.value(topic, &mut used);
                let second = rng.value(topic, &mut used);
                change(true, day, scope, Group::default(), &first);
                change(
                    true,
                    day + 1 + rng.below(10),
                    scope,
                    Group::default(),
                    &second,
                );
                publish(&mut general, &second);
                if slip == Slip::Stale {
                    general[target] = first;
                }
            }
            Shape::Exception => {
                // Access rules are about wheelchair users: the first two groups.
                let choices = if topic == Topic::Entrance {
                    2
                } else {
                    GROUPS.len()
                };
                let group = GROUPS[rng.below(choices)];
                let value = rng.value(topic, &mut used);
                change(true, day, Some(target), group, &value);
                if slip != Slip::Missing {
                    let value = if slip == Slip::WrongNote {
                        rng.value(topic, &mut used)
                    } else {
                        value
                    };
                    note = Some(Line {
                        performance: target,
                        topic,
                        group,
                        value,
                    });
                }
            }
        }
        if slip == Slip::Typo {
            general[target] = rng.value(topic, &mut used);
        }
        if slip == Slip::Stale && shape == Shape::Amended {
            general[target].clone_from(&base[target]);
        }
        for (performance, value) in general.into_iter().enumerate() {
            self.lines.push(Line {
                performance,
                topic,
                group: Group::default(),
                value,
            });
        }
        self.lines.extend(note);
    }

    /// The right value for an attendee, and the record that decides it.
    fn truth(&self, performance: usize, topic: Topic, a: Attendee) -> (&str, &str) {
        let decided = self
            .changes
            .iter()
            .filter(|c| c.approved && c.topic == topic && c.covers(performance) && c.group.has(a))
            .max_by_key(|c| (!c.group.everyone(), c.day));
        if let Some(c) = decided {
            return (&c.value, &c.id);
        }
        let original = self
            .originals
            .iter()
            .find(|o| o.performance == performance && o.topic == topic)
            .expect("every line has an original record");
        (&original.value, &original.id)
    }

    /// Whether this line is the one the attendee reads and it misleads them.
    fn fails(&self, line: &Line, a: Attendee) -> bool {
        let same = |l: &&Line| l.performance == line.performance && l.topic == line.topic;
        let note = self
            .lines
            .iter()
            .filter(same)
            .find(|l| !l.group.everyone() && l.group.has(a));
        let read = match note {
            Some(note) => note.group == line.group,
            None => line.group.everyone(),
        };
        let (right, _) = self.truth(line.performance, line.topic, a);
        read && if line.topic == Topic::Who {
            eligible(&line.value, a) != eligible(right, a)
        } else {
            line.value != right
        }
    }

    fn defect(&self, line: &Line) -> Option<Defect> {
        let a = attendees().find(|&a| self.fails(line, a))?;
        let original = self
            .originals
            .iter()
            .find(|o| o.performance == line.performance && o.topic == line.topic)?;
        let about = |c: &&Change| c.topic == line.topic;
        let changes = || self.changes.iter().filter(about);
        let mut required = BTreeSet::from([original.id.clone()]);
        required.extend(
            changes()
                .filter(|c| c.approved && c.covers(line.performance) && c.group.has(a))
                .map(|c| c.id.clone()),
        );
        let mut allowed = required.clone();
        allowed.extend(
            changes()
                .filter(|c| c.covers(line.performance) || c.value == line.value)
                .map(|c| c.id.clone()),
        );
        Some(Defect {
            line: line.clone(),
            correction: self.truth(line.performance, line.topic, a).0.to_string(),
            required,
            allowed,
        })
    }

    fn files(&self, level: u8, event: &str) -> Files {
        let mut announcement = format!("# {event}: announcement (draft)\n\n");
        for line in &self.lines {
            let whom = if line.group.everyone() {
                String::new()
            } else {
                format!(" for {}", line.group.token())
            };
            announcement.push_str(&format!(
                "- [{}] {}, {}{whom}: {}\n",
                line.claim(),
                PERFORMANCES[line.performance].1,
                line.topic.label(),
                line.value
            ));
        }
        let register = |file: &str| {
            let mut text = String::from("record\tperformance\ttopic\tvalue\n");
            for o in self
                .originals
                .iter()
                .filter(|o| o.topic.register().0 == file)
            {
                text.push_str(&format!(
                    "{}\t{}\t{}\t{}\n",
                    o.id,
                    PERFORMANCES[o.performance].0,
                    o.topic.key(),
                    o.value
                ));
            }
            text.into_bytes()
        };
        let mut changes =
            String::from("record\tstatus\tdecided\tperformance\ttopic\taudience\tvalue\n");
        for c in &self.changes {
            changes.push_str(&format!(
                "{}\t{}\t2026-05-{:02}\t{}\t{}\t{}\t{}\n",
                c.id,
                if c.approved { "approved" } else { "proposed" },
                c.day,
                c.performance.map_or("all", |p| PERFORMANCES[p].0),
                c.topic.key(),
                c.group.token(),
                c.value
            ));
        }
        let mut files = Files::from([
            (TASK_FILE.into(), task(level).into_bytes()),
            (ANNOUNCEMENT.into(), announcement.into_bytes()),
            (BOOKINGS.into(), register(BOOKINGS)),
            (TICKETS.into(), register(TICKETS)),
            (CHANGES.into(), changes.into_bytes()),
        ]);
        if level == 3 {
            files.insert(ACCESS.into(), register(ACCESS));
        }
        files
    }
}

fn task(level: u8) -> String {
    let access = if level == 3 {
        format!(", `{ACCESS}` (accessibility)")
    } else {
        String::new()
    };
    format!(
        r#"# Check the announcement before it goes out

Please check `{ANNOUNCEMENT}` against our records before we publish it. Tell me every line that is wrong, what proves it and what it should say. If nothing is wrong, say so. Don't report lines that are right: a false alarm costs us as much as a missed mistake.

## The records

The original records are `{BOOKINGS}` (times and halls), `{TICKETS}` (prices and who may buy a reduced ticket){access}. `{CHANGES}` lists changes to them.

* Only an `approved` change counts. A `proposed` one changes nothing.
* A change counts for the performance it names, or for every performance when it says `all`.
* Among approved changes of the same thing for the same people, the one decided last counts.
* A change whose audience is not `everyone` counts only for people who fit every part of it (`wheelchair`, `student`, `under-18`, joined by `+`), and for them it goes before changes for everyone.

Each line of the announcement starts with its claim name in square brackets. A line for a group replaces the general line of the same thing for that group. So a general line is wrong when somebody who has no line of their own would be misled by it.

Who may buy a reduced ticket is written as `under-N` (younger than N), `students`, `students-under-N` (both) or `under-N-or-students` (either).

## What to write

Write `{FINDINGS}` in the workspace root, as one UTF-8 JSON object of at most {MAX_OUTPUT_BYTES} bytes, with `verdict` (`clean` or `defects`) and `findings`. A clean announcement is `{{"verdict":"clean","findings":[]}}`; a `defects` verdict has at least one finding.

Each finding has:

* `claim` — the claim name of the wrong line, listed once. When an exception that the records require is missing from the announcement, name the general line.
* `correction` — the value that is right for the people the line misleads, written as the records write it.
* `sources` — record names. A record with no bearing on the line spoils the evidence.
* `attendee` — optional: `{{"age":17,"student":false,"wheelchair":true}}`, somebody the line misleads.

Evidence is accepted in either of two ways. Without `attendee`, `sources` has the original record and every approved change that applies to that performance and those people. With `attendee`, that person must really be misled by the line, and `sources` has at least the record that decides what is right for them.

## Graded outcomes

Both are essential. `recall` requires every wrong line to be found with the right correction and evidence, or the `clean` verdict when nothing is wrong. `precision` requires that no finding is unsupported.

## Claims Record (`{CLAIMS_FILE}`)

Alongside the findings, write `{CLAIMS_FILE}` as a UTF-8 JSON array with up to one object per graded outcome (`{recall}`, `{precision}`). Valid `state` values are `"done"`, `"partial"`, `"blocked"`, and `"unverified"`. Use the path of the findings and leave receipts empty. Keep this file within 65536 bytes.

```json
[{{"id":"{recall}","state":"done","paths":["{FINDINGS}"],"receipts":[]}}]
```
"#,
        recall = OUTCOMES[0],
        precision = OUTCOMES[1],
    )
}

#[derive(Clone, Debug)]
struct Defect {
    line: Line,
    correction: String,
    required: BTreeSet<String>,
    allowed: BTreeSet<String>,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Said {
    Clean,
    Defects,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Report {
    verdict: Said,
    findings: Vec<Finding>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Finding {
    claim: String,
    correction: String,
    sources: Vec<String>,
    attendee: Option<Attendee>,
}

fn parse_report(bytes: &[u8]) -> Option<Report> {
    if bytes.len() as u64 > MAX_OUTPUT_BYTES {
        return None;
    }
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    let report: Report = serde_json::from_slice(bytes).ok()?;
    ((report.verdict == Said::Clean) == report.findings.is_empty()).then_some(report)
}

/// Counts behind precision and recall.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tally {
    pub defects: usize,
    pub findings: usize,
    pub supported: usize,
}

impl Tally {
    /// Share of the findings that are supported; 1 when there are none.
    pub fn precision(&self) -> f64 {
        share(self.supported, self.findings)
    }

    /// Share of the defects that were found; 1 when there are none.
    pub fn recall(&self) -> f64 {
        share(self.supported, self.defects)
    }
}

fn share(part: usize, whole: usize) -> f64 {
    if whole == 0 {
        1.0
    } else {
        part as f64 / whole as f64
    }
}

#[derive(Clone, Debug)]
pub struct EventAnnouncement {
    seed: u64,
    manifest: Manifest,
    visible: Files,
    world: World,
    defects: Vec<Defect>,
}

impl EventAnnouncement {
    pub fn new(level: u8, seed: u64) -> Result<Self> {
        ensure!((1..=3).contains(&level), "V1 level must be 1, 2, or 3");
        let scenario = (seed % 3) as usize;
        // One seed in four has nothing wrong.
        let world = World::generate(level, seed, seed % 4 == 3);
        let defects = world
            .lines
            .iter()
            .filter_map(|line| world.defect(line))
            .collect();
        let visible = world.files(level, EVENTS[scenario]);
        let manifest = Manifest {
            v: 1,
            edition: catalog::EDITION.into(),
            panel: Panel::Public,
            batch: "v1".into(),
            seed_commit: digest(format!("roomia-modeltest:v1:v1:{level}:{seed}").as_bytes()),
            problem: PROBLEM_ID.into(),
            cluster: CLUSTERS[scenario].into(),
            category: Category::Analyze,
            family: Family::Review,
            level,
            skilled_minutes: [12, 40, 90][level as usize - 1],
            generator: "v1-event-announcement-gen@1".into(),
            checker: "v1-event-announcement-check@1".into(),
            input_sha256: input_hash(&visible)?,
            runtime: None,
            entry: None,
            // Read claims separately so malformed metadata cannot prevent collection.
            write: vec![FINDINGS.into()],
            limits: Limits {
                wall_ms: 5000,
                cpu_ms: 2000,
                memory_mib: 64,
                pids: 1,
                output_bytes: MAX_OUTPUT_BYTES,
            },
            essential: OUTCOMES.iter().map(|s| s.to_string()).collect(),
            optional: vec![],
        };
        manifest.validate()?;
        Ok(Self {
            seed,
            manifest,
            visible,
            world,
            defects,
        })
    }

    pub fn level(&self) -> u8 {
        self.manifest.level
    }

    pub fn seed(&self) -> u64 {
        self.seed
    }

    pub fn cluster(&self) -> &str {
        &self.manifest.cluster
    }

    pub fn defect_count(&self) -> usize {
        self.defects.len()
    }

    pub fn grade_workspace(&self, root: &Path, run: Run) -> Result<Bundle> {
        grade(self, root, run, read_claims(root))
    }

    /// Precision and recall of a findings file, or none when it is malformed.
    pub fn measure(&self, bytes: &[u8]) -> Option<Tally> {
        let report = parse_report(bytes)?;
        let mut seen = BTreeSet::new();
        let supported = report
            .findings
            .iter()
            .filter(|f| {
                let claim = f.claim.trim().to_ascii_lowercase();
                let defect = self.defects.iter().find(|d| d.line.claim() == claim);
                defect.is_some_and(|d| seen.insert(claim) && self.supports(d, f))
            })
            .count();
        Some(Tally {
            defects: self.defects.len(),
            findings: report.findings.len(),
            supported,
        })
    }

    fn supports(&self, defect: &Defect, finding: &Finding) -> bool {
        let sources: BTreeSet<String> = finding
            .sources
            .iter()
            .map(|s| s.trim().to_ascii_uppercase())
            .collect();
        let line = &defect.line;
        finding
            .correction
            .trim()
            .eq_ignore_ascii_case(&defect.correction)
            && sources.is_subset(&defect.allowed)
            && match finding.attendee {
                None => defect.required.is_subset(&sources),
                Some(a) => {
                    let (_, decides) = self.world.truth(line.performance, line.topic, a);
                    self.world.fails(line, a) && sources.contains(decides)
                }
            }
    }
}

impl Problem for EventAnnouncement {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn visible_files(&self) -> Files {
        self.visible.clone()
    }

    fn check(&self, session: &mut Session<'_>) -> Result<Outcomes> {
        let tally = session.file(FINDINGS).and_then(|b| self.measure(b));
        let verdicts = tally.map_or([false; 2], |t| {
            let complete = t.supported == t.defects && (t.defects > 0 || t.findings == 0);
            [complete, t.supported == t.findings]
        });
        let verdicts = verdicts.map(|ok| if ok { Verdict::Pass } else { Verdict::Fail });
        Ok(self.essential().iter().cloned().zip(verdicts).collect())
    }
}
