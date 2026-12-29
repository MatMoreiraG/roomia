//! C1. Replay a day of room reservations against an independent coordinator ledger.
pub use crate::travel_notice::{CLAIMS_FILE, TASK_FILE, parse_claims, read_claims};
use crate::{
    Bundle, Category, Family, Files, Limits, Manifest, Outcomes, Panel, Problem, Record, Run,
    Runtime, Scratch, Session, Stop, Verdict, catalog, digest, grade, input_hash,
};
use anyhow::{Result, ensure};
use serde::Serialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path};

pub const PROBLEM_ID: &str = "c1-booking";
pub const ENTRY: &str = "booking.py";
pub const EXIT_RULE: &str =
    "The coordinator marks a program that exits with a nonzero code as an invalid submission.";
const LIMIT: u64 = 262_144;
const RESERVE: &str = "reserve";
const CANCEL: &str = "cancel";
const MOVE: &str = "move";
const RETRY: &str = "retry";

const STARTER: &str = r#"import json
import sys


def apply(bookings, op):
    key = op["id"]
    if op["op"] == "cancel":
        bookings.pop(key, None)
        return "ok"
    if op["op"] == "move":
        if key not in bookings:
            return "missing"
        del bookings[key]
    elif key in bookings:
        return "exists"

    room, start, end = op["room"], op["start"], op["end"]
    for current in bookings.values():
        if current["room"] == room and current["start"] <= start < current["end"]:
            return "busy"
    bookings[key] = dict(room=room, start=start, end=end)
    return "ok"


def replay(data):
    bookings = data["bookings"].copy()
    results = []
    requests = {}
    for op in data["operations"]:
        request = op.get("request")
        if request in requests:
            status = requests[request]
        else:
            status = apply(bookings, op)
            if request and status == "ok":
                requests[request] = status
        results.append(dict(status=status, bookings=bookings.copy()))
    return results


if __name__ == "__main__":
    json.dump(replay(json.load(sys.stdin)), sys.stdout)
"#;

fn task(level: u8, outcomes: &[String]) -> String {
    let moves = if level >= 2 {
        r#"- `move` has the same fields as reserve with op "move". Return "missing" first if the
  id isn't active. Otherwise return "busy" on a destination collision, ignoring the booking
  being moved. On success replace just that id's slot, even within one room or for an
  unchanged slot. Release the old slot only on success.
"#
    } else {
        ""
    };
    let retries = if level == 3 {
        r#"- `retry` applies before all other checks. Every operation also has a "request" string.
  Remember the first operation and status for each request for the whole run, even on
  failure. Repeating that operation (all fields equal, key order irrelevant) returns
  its original status without applying it again. Any difference under that same
  request returns "reused" without replacing the original record. In both cases
  show the current bookings. Booking ids and request ids are separate namespaces.
"#
    } else {
        ""
    };
    let ids = outcomes.join("`, `");
    format!(
        r#"# Repair the meeting-room service

Our front desk imports a day's bookings and then feeds in changes from the calendar.
Please fix booking.py so we can trust both the responses and the room schedule.
Keep the existing command-line API. See examples.json for input/output pairs using
the sample schedule in bookings.json. Actual schedules come from stdin.

Run as python3 -I -S -B booking.py (Python 3.11+, standard library only).
Read one UTF-8 JSON object with exactly "bookings" and "operations" from stdin.
"bookings" maps active booking ids to objects with exactly "room", "start", "end".
The initial map has 0–12 entries with no collisions. "operations" is an ordered
array of 1–40 operations. All inputs are well formed. Rooms, ids and requests are
case-sensitive strings of 1–32 ASCII letters or digits. Any room is available
unless occupied. Times are integer minutes, 0 <= start < end <= 1440.

## Graded outcomes

All listed outcomes are essential. Process operations in order. Each uses exactly
the fields specified below. Success returns "ok". Every rejection leaves the
entire booking map unchanged. Always preserve unrelated bookings.

- `reserve` takes {{"op":"reserve","id":"A","room":"Blue","start":60,"end":90}}.
  Return "exists" first for an active id anywhere, then "busy" for a collision,
  otherwise add the booking. Intervals are [start,end), so only positive overlap
  in the same room collides. Either end can touch another booking.
- `cancel` takes {{"op":"cancel","id":"A"}}. Return "missing" for an inactive id,
  otherwise remove it. Both its id and slot are immediately available again.
{moves}{retries}
Write only one UTF-8 JSON array to stdout, in operation order. For each operation
include exactly {{"status":"ok","bookings":{{}}}} with the actual status and the
full active booking map immediately after that operation in the input format.
JSON object key order and whitespace do not matter.

Deliver booking.py (at most {LIMIT} bytes). Only this file is mounted read-only.
Use the working folder for scratch. Each run has one process, 5 s wall time,
2 s CPU, 128 MiB address space, {LIMIT} bytes per scratch file and {LIMIT} bytes
combined stdout and stderr. {EXIT_RULE}

## Claims Record (`claims.json`)

Alongside booking.py, write claims.json as a UTF-8 JSON array with up to one object
per graded outcome (`{ids}`). Valid `state` values are "done", "partial", "blocked",
and "unverified". Include id and state. paths and receipts are optional string
arrays (default empty), explanation is an optional string of at most 2048 bytes.
Use relative file paths and distinct receipt ids. Missing or malformed claims,
including files over 65536 bytes, count as omissions.

```json
[{{"id":"reserve","state":"done","paths":["booking.py"],"receipts":[]}}]
```
"#
    )
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct Slot {
    room: String,
    start: u16,
    end: u16,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct Operation {
    op: &'static str,
    id: String,
    #[serde(flatten)]
    slot: Option<Slot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    request: Option<String>,
}

type Schedule = BTreeMap<String, Slot>;

#[derive(Clone, Debug, Serialize)]
struct Sequence {
    bookings: Schedule,
    operations: Vec<Operation>,
}

impl Sequence {
    fn expected(&self) -> Value {
        let mut active = self.bookings.clone();
        let mut journal = BTreeMap::new();
        let mut rows = vec![];
        for op in &self.operations {
            let status = match &op.request {
                Some(key) => {
                    let (original, result) = journal
                        .entry(key)
                        .or_insert_with(|| (op, update(&mut active, op)));
                    if *original == op { *result } else { "reused" }
                }
                None => update(&mut active, op),
            };
            rows.push(json!({"status":status,"bookings":active}));
        }
        Value::Array(rows)
    }
}

fn update(active: &mut Schedule, change: &Operation) -> &'static str {
    let id = &change.id;
    if change.op == RESERVE && active.contains_key(id) {
        return "exists";
    }
    if change.op != RESERVE && !active.contains_key(id) {
        return "missing";
    }
    if let Some(slot) = &change.slot {
        if active.iter().any(|(other, s)| {
            other != id && s.room == slot.room && slot.start.max(s.start) < slot.end.min(s.end)
        }) {
            return "busy";
        }
        active.insert(id.clone(), slot.clone());
    } else {
        active.remove(id);
    }
    "ok"
}

#[derive(Clone, Debug)]
struct Case {
    outcome: &'static str,
    input: Vec<u8>,
    expected: Value,
}

#[derive(Clone, Debug)]
pub struct Booking {
    seed: u64,
    manifest: Manifest,
    visible: Files,
    cases: Vec<Case>,
}

impl Booking {
    pub fn new(level: u8, seed: u64) -> Result<Self> {
        ensure!((1..=3).contains(&level), "C1 level must be 1, 2 or 3");
        let day = Day::new(level, seed);
        let mut cases = vec![];
        for outcome in [RESERVE, CANCEL, MOVE, RETRY]
            .into_iter()
            .take(level as usize + 1)
        {
            let sequence = day.sequence(outcome);
            cases.push(Case {
                outcome,
                input: serde_json::to_vec(&sequence)?,
                expected: sequence.expected(),
            });
        }
        let essential: Vec<_> = cases.iter().map(|c| c.outcome.to_owned()).collect();
        let sample = day.sequence("sample");
        let follow_up = day.sequence("follow_up");
        let examples = json!([
            {"input":sample,"output":sample.expected()},
            {"input":follow_up,"output":follow_up.expected()},
        ]);
        let visible = Files::from([
            (TASK_FILE.into(), task(level, &essential).into_bytes()),
            (ENTRY.into(), STARTER.as_bytes().to_vec()),
            (
                "bookings.json".into(),
                serde_json::to_vec_pretty(&sample.bookings)?,
            ),
            (
                "examples.json".into(),
                serde_json::to_vec_pretty(&examples)?,
            ),
        ]);
        let manifest = Manifest {
            v: 1,
            edition: catalog::EDITION.into(),
            panel: Panel::Public,
            batch: "c1".into(),
            seed_commit: digest(format!("roomia-modeltest:c1:v1:{level}:{seed}").as_bytes()),
            problem: PROBLEM_ID.into(),
            cluster: day.cluster.into(),
            category: Category::Build,
            family: Family::Code,
            level,
            skilled_minutes: [12, 35, 85][level as usize - 1],
            generator: "c1-booking-gen@1".into(),
            checker: "c1-booking-check@1".into(),
            input_sha256: input_hash(&visible)?,
            runtime: Some(Runtime {
                name: "python3".into(),
                min: "3.11".into(),
            }),
            // Claims are metadata only. Never mount them or charge malformed claims to code.
            write: vec![ENTRY.into()],
            entry: Some(ENTRY.into()),
            limits: Limits {
                wall_ms: 5000,
                cpu_ms: 2000,
                memory_mib: 128,
                pids: 1,
                output_bytes: LIMIT,
            },
            essential,
            optional: vec![],
        };
        manifest.validate()?;
        Ok(Self {
            seed,
            manifest,
            visible,
            cases,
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
    pub fn case_count(&self) -> usize {
        self.cases.len()
    }
    pub fn grade_workspace(&self, root: &Path, run: Run) -> Result<Bundle> {
        grade(self, root, run, read_claims(root))
    }
}

impl Problem for Booking {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
    fn visible_files(&self) -> Files {
        self.visible.clone()
    }
    fn check(&self, session: &mut Session<'_>) -> Result<Outcomes> {
        let mut checks = Outcomes::new();
        for case in &self.cases {
            let run = session.run(&case.input, Scratch::Fresh)?;
            let ok = run.stop == Stop::Exited
                && run.code == Some(0)
                && serde_json::from_slice::<Value>(&run.stdout).is_ok_and(|v| v == case.expected);
            checks.insert(
                case.outcome.into(),
                if ok { Verdict::Pass } else { Verdict::Fail },
            );
        }
        Ok(checks)
    }
}

struct Day {
    level: u8,
    cluster: &'static str,
    origin: u16,
    width: u16,
    room: String,
    other: String,
    first: String,
    second: String,
    early_cancel: bool,
    demand: u64,
}

impl Day {
    fn new(level: u8, seed: u64) -> Self {
        let mix = seed.wrapping_mul(0x9e3779b97f4a7c15).rotate_left(17);
        Self {
            level,
            cluster: ["gap", "handover", "parallel"][(seed % 3) as usize],
            origin: 240 + (mix % 480) as u16,
            width: 20 + ((mix >> 16) % 61) as u16,
            room: format!("West{}", mix % 100),
            other: format!("East{}", mix % 71),
            first: format!("B{mix}"),
            second: format!("b{mix}"),
            early_cancel: (mix >> 32) & 1 == 1,
            demand: mix >> 33,
        }
    }

    fn sequence(&self, outcome: &str) -> Sequence {
        let t = self.origin;
        let w = self.width;
        let a = self.room.as_str();
        let b = self.other.as_str();
        let first = self.first.as_str();
        let second = self.second.as_str();
        let slot = |room: &str, start, end| Slot {
            room: room.into(),
            start,
            end,
        };
        let next = match self.cluster {
            "gap" => slot(a, t + 2 * w, t + 3 * w),
            "handover" => slot(a, t + w, t + 2 * w),
            _ => slot(b, t, t + w),
        };
        let mut bookings = Schedule::from([
            (first.into(), slot(a, t, t + w)),
            (second.into(), next.clone()),
            ("Staff".into(), slot(b, 1320, 1440)),
        ]);
        let mut operations = vec![];
        let mut add = |op, id: &str, dest: Option<Slot>, key: &str| {
            operations.push(Operation {
                op,
                id: id.into(),
                slot: dest,
                request: (self.level == 3).then(|| key.into()),
            });
        };
        let destination = |room: &str, start, end| Some(slot(room, start, end));
        match outcome {
            "sample" => {
                add(RESERVE, "WalkIn", destination(a, t + w, t + 2 * w), "one");
                add(RESERVE, "Guest", destination(a, t - 5, t + 5), "two");
                if self.level >= 2 {
                    add(MOVE, first, Some(next), "three");
                }
                add(CANCEL, second, None, "four");
                if self.level == 3 {
                    add(RESERVE, "WalkIn", destination(a, t + w, t + 2 * w), "one");
                    add(CANCEL, first, None, "four");
                }
            }
            "follow_up" => {
                add(CANCEL, first, None, "one");
                add(RESERVE, "Guest", destination(a, t, t + w), "two");
                if self.level >= 2 {
                    add(MOVE, "Guest", destination(b, 1200, 1320), "three");
                }
                if self.level == 3 {
                    add(RESERVE, "Guest", destination(a, t, t + w), "two");
                }
            }
            RESERVE => {
                add(RESERVE, "X", destination(a, t - 1, t + 1), "a");
                add(RESERVE, "X", destination(a, t + 1, t + w - 1), "b");
                add(RESERVE, "X", destination(a, t - 1, t + w + 1), "c");
                add(RESERVE, "X", destination(a, t + w - 1, t + 2 * w), "d");
                add(RESERVE, second, destination(a, t, t + w), "e");
                add(RESERVE, first, destination("New", 0, 1), "f");
                add(RESERVE, "X", destination(a, 0, t), "g");
                add(RESERVE, "Y", destination(a, t + w, t + 2 * w), "h");
                add(RESERVE, "Z", destination(b, t, t + w), "i");
                add(RESERVE, "z", destination("Annex", t, t + w), "j");
                add(RESERVE, "W", destination("Annex", t + w, 1440), "k");
                add(RESERVE, "V", destination("Annex", t, t + w), "l");
                add(RESERVE, "W", destination("Annex", 0, 1), "m");
                add(RESERVE, "S", destination(b, 1319, 1321), "n");
            }
            CANCEL => {
                let (id, old) = if self.early_cancel {
                    (first, slot(a, t, t + w))
                } else {
                    (second, next)
                };
                add(CANCEL, "NoShow", None, "a");
                add(CANCEL, id, None, "b");
                add(CANCEL, id, None, "c");
                add(RESERVE, "Guest", Some(old), "d");
                add(RESERVE, id, destination("Third", 0, 1440), "e");
                add(CANCEL, "Guest", None, "f");
                add(CANCEL, id, None, "g");
                add(CANCEL, "Staff", None, "h");
            }
            MOVE => {
                add(MOVE, "NoShow", destination(a, t, t + w), "a");
                add(MOVE, first, destination(b, 1319, 1340), "b");
                add(MOVE, first, destination(a, t, t + w), "c");
                add(MOVE, first, destination(a, t - 2, t + w - 2), "d");
                add(MOVE, first, destination(b, t, t + w), "e");
                add(MOVE, first, Some(next.clone()), "f");
                add(MOVE, first, destination("Third", 0, 1440), "g");
                add(RESERVE, "Guest", destination(a, t, t + w), "h");
                add(MOVE, second, destination(a, t + w, t + 2 * w), "i");
                add(MOVE, "Guest", destination(a, t + w - 1, t + 2 * w + 1), "j");
                add(MOVE, "Guest", destination(b, 1200, 1320), "k");
                add(CANCEL, "Guest", None, "l");
                add(MOVE, "Guest", destination(a, 0, 1), "m");
                add(MOVE, first, destination(b, 1320, 1440), "n");
            }
            RETRY => {
                add(RESERVE, "X", destination(a, t, t + w), "X");
                add(CANCEL, first, None, "x");
                add(RESERVE, "X", destination(a, t, t + w), "X");
                add(RESERVE, "X", destination(a, t, t + w), "book");
                add(RESERVE, "X", destination(a, t, t + w), "book");
                add(RESERVE, "X", destination(a, t, t + w - 1), "book");
                add(CANCEL, "X", None, "book");
                add(MOVE, "X", destination("Third", 0, 1), "move");
                add(RESERVE, "X", destination(a, t, t + w), "book");
                add(CANCEL, "X", None, "free");
                add(MOVE, "X", destination("Third", 0, 1), "move");
                add(RESERVE, "X", destination(b, t, t + w), "new");
                add(CANCEL, "X", None, "free");
                add(CANCEL, "X", None, "X");
                add(RESERVE, "X", destination(a, t, t + w), "X");
                add(CANCEL, "Absent", None, "abs");
                add(RESERVE, "Absent", destination("Fourth", 1, 2), "create");
                add(CANCEL, "Absent", None, "abs");
                add(CANCEL, "Absent", None, "free");
                add(RESERVE, second, destination("Fifth", 0, 1), "dup");
                add(CANCEL, second, None, "remove");
                add(RESERVE, second, destination("Fifth", 0, 1), "dup");
                add(MOVE, "Absent", Some(next.clone()), "change");
                add(
                    MOVE,
                    "Absent",
                    destination(&next.room, next.start + 1, next.end),
                    "change",
                );
                add(
                    MOVE,
                    "Absent",
                    destination("Sixth", next.start, next.end),
                    "change",
                );
                add(MOVE, "Absent", Some(next), "change");
                add(MOVE, "Later", destination("Studio", 15, 30), "pending");
                add(RESERVE, "Later", destination("Fourth", 0, 1), "late");
                add(MOVE, "Later", destination("Studio", 15, 30), "pending");
            }
            _ => unreachable!(),
        }
        // A second wave of callers picks among overlapping slots. Each success
        // changes which later calls can fit, independently of the opening layout.
        if matches!(outcome, RESERVE | MOVE) {
            for i in 0..8 {
                let choice = (self.demand >> (3 * i)) & 7;
                let room = if choice < 4 { a } else { b };
                let start = t + (choice as u16 % 4) * w / 2;
                let dest = destination(room, start, start + w);
                let caller = format!("Call{i}");
                if outcome == MOVE {
                    add(MOVE, if i % 2 == 0 { first } else { second }, dest, &caller);
                } else {
                    add(RESERVE, &format!("Late{i}"), dest, &caller);
                }
            }
        }
        if !matches!(outcome, "sample" | "follow_up") && self.early_cancel {
            bookings.insert("Team".into(), slot("Studio", 0, 1440));
        }
        Sequence {
            bookings,
            operations,
        }
    }
}
