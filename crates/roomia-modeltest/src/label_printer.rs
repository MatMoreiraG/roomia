//! Problem W2 (`Family::Document`): write instructions for a shared label printer.
//!
//! The delivery is a Markdown guide. Its documented commands are never run by a shell: they are
//! read as data and replayed here, in offices the author has not seen, and what counts is the
//! printer configuration, the queue and the labels that come out. The visible Python tool is a
//! second implementation of the same simulator.
use crate::travel_notice::{CLAIMS_FILE, TASK_FILE, read_claims};
use crate::{
    Bundle, Category, Family, Files, Limits, Manifest, Outcomes, Panel, Problem, Record, Run,
    Session, Verdict, digest, grade, input_hash,
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

pub const PROBLEM_ID: &str = "w2-label-printer";
pub const GUIDE_FILE: &str = "printer-guide.md";
pub const SIMULATOR_FILE: &str = "printer/labeler.py";
pub const REFERENCE_FILE: &str = "printer/reference.md";
pub const RELEASE_NOTES_FILE: &str = "printer/release-notes.md";
pub const STAFF_GUIDE_FILE: &str = "inputs/staff-guide.md";
pub const SITE_FILE: &str = "inputs/site.json";
pub const MAX_OUTPUT_BYTES: u64 = 65_536;

const MAX_GUIDE_BYTES: usize = 65_536;
/// Commands in one workflow, and in one run of the simulator.
const MAX_WORKFLOW: usize = 32;
const MAX_COMMANDS: usize = 200;
const MAX_COPIES: u32 = 100;
const INCIDENTS: usize = 3;

const QUICKSTART: &str = "Quickstart";
const TROUBLESHOOTING: &str = "Troubleshooting";
const DIFFERENCES: &str = "Version differences";

const NAMES: [&str; 4] = ["dock-label", "lobby-label", "lab-label", "mail-label"];
const MEDIA: [&str; 3] = ["62x29", "89x36", "102x51"];
const ADD_COMMANDS: [&str; 3] = ["add", "register", "enroll"];
const CLUSTERS: [&str; 3] = ["w2-cluster-1", "w2-cluster-2", "w2-cluster-3"];
const OTHER_PRINTER: &str = "frontdesk";

// ---------------------------------------------------------------- the simulator

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Printer {
    address: String,
    media: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    printer: String,
    media: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Job {
    id: u32,
    printer: String,
    text: String,
    copies: u32,
    printed: u32,
    state: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Office {
    version: u8,
    add_command: String,
    printers: BTreeMap<String, Printer>,
    profiles: BTreeMap<String, Profile>,
    jobs: Vec<Job>,
    tray: Vec<String>,
    paused: BTreeSet<String>,
}

type Reply = std::result::Result<Vec<String>, &'static str>;
type Options<'a> = BTreeMap<&'a str, &'a str>;

/// Split a command without any shell: words and whole double-quoted words.
fn tokens(line: &str) -> Option<Vec<&str>> {
    let allowed = |c: char| c.is_ascii_alphanumeric() || " -_.:/\"".contains(c);
    if !line.chars().all(allowed) {
        return None;
    }
    let mut out = Vec::new();
    let mut rest = line.trim_start_matches(' ');
    while !rest.is_empty() {
        let token;
        if let Some(quoted) = rest.strip_prefix('"') {
            let (inside, after) = quoted.split_once('"')?;
            if !after.is_empty() && !after.starts_with(' ') {
                return None;
            }
            token = inside;
            rest = after;
        } else {
            let end = rest.find(' ').unwrap_or(rest.len());
            token = &rest[..end];
            if token.contains('"') {
                return None;
            }
            rest = &rest[end..];
        }
        if token.is_empty() {
            return None;
        }
        out.push(token);
        rest = rest.trim_start_matches(' ');
    }
    Some(out)
}

fn arguments<'a>(tokens: &[&'a str]) -> Option<(Vec<&'a str>, Options<'a>)> {
    let mut positional = Vec::new();
    let mut options = Options::new();
    let mut all = tokens.iter().copied();
    while let Some(token) = all.next() {
        if let Some(key) = token.strip_prefix("--") {
            if options.insert(key, all.next()?).is_some() {
                return None;
            }
        } else {
            positional.push(token);
        }
    }
    Some((positional, options))
}

fn only(options: &Options<'_>, keys: &[&str]) -> bool {
    options.len() == keys.len() && keys.iter().all(|k| options.contains_key(*k))
}

impl Office {
    fn run(&mut self, line: &str) -> Vec<String> {
        self.attempt(line)
            .unwrap_or_else(|why| vec![format!("error {why}")])
    }

    fn attempt(&mut self, line: &str) -> Reply {
        let tokens = tokens(line).ok_or("bad command")?;
        let [program, verb, rest @ ..] = tokens.as_slice() else {
            return Err("bad command");
        };
        if *program != "labeler" {
            return Err("bad command");
        }
        let verb = *verb;
        if verb == self.add_command {
            return self.add(rest, false);
        }
        if verb == "install" && self.version >= 3 {
            return self.add(rest, true);
        }
        match verb {
            "profile" => match rest.split_first() {
                Some((&"create", rest)) => self.create(rest),
                _ => Err("unknown command"),
            },
            "print" => self.print(rest),
            "status" | "jobs" | "resume" | "recover" | "restart" | "reprint" | "clear" => {
                self.operate(verb, rest)
            }
            _ => Err("unknown command"),
        }
    }

    /// With `reset` this is the factory setup, which removes everything first.
    fn add(&mut self, rest: &[&str], reset: bool) -> Reply {
        let (positional, options) = arguments(rest).ok_or("bad command")?;
        let [name] = positional.as_slice() else {
            return Err("bad command");
        };
        if !only(&options, &["address", "media"]) {
            return Err("bad command");
        }
        if reset {
            self.printers.clear();
            self.profiles.clear();
            self.jobs.clear();
            self.paused.clear();
        } else if self.printers.contains_key(*name) {
            return Err("printer exists");
        }
        let printer = Printer {
            address: options["address"].to_string(),
            media: options["media"].to_string(),
        };
        self.printers.insert(name.to_string(), printer);
        let done = if reset { "installed" } else { "added" };
        Ok(vec![format!("ok {done} {name}")])
    }

    fn create(&mut self, rest: &[&str]) -> Reply {
        let (positional, options) = arguments(rest).ok_or("bad command")?;
        let [name] = positional.as_slice() else {
            return Err("bad command");
        };
        if !only(&options, &["printer", "media"]) {
            return Err("bad command");
        }
        let printer = self
            .printers
            .get(options["printer"])
            .ok_or("unknown printer")?;
        if self.profiles.contains_key(*name) {
            return Err("profile exists");
        }
        if printer.media != options["media"] {
            return Err("media mismatch");
        }
        let profile = Profile {
            printer: options["printer"].to_string(),
            media: options["media"].to_string(),
        };
        self.profiles.insert(name.to_string(), profile);
        Ok(vec![format!("ok profile {name}")])
    }

    fn print(&mut self, rest: &[&str]) -> Reply {
        let (positional, mut options) = arguments(rest).ok_or("bad command")?;
        let [text] = positional.as_slice() else {
            return Err("bad command");
        };
        let copies: u32 = match options.remove("copies") {
            None => 1,
            Some(n) if n.len() <= 3 && n.bytes().all(|b| b.is_ascii_digit()) => {
                n.parse().map_err(|_| "bad command")?
            }
            Some(_) => return Err("bad command"),
        };
        if !(1..=MAX_COPIES).contains(&copies) {
            return Err("bad command");
        }
        let (name, media) = if only(&options, &["profile"]) {
            let profile = self
                .profiles
                .get(options["profile"])
                .ok_or("no such profile")?;
            (profile.printer.clone(), profile.media.clone())
        } else if only(&options, &["printer", "media"]) {
            (options["printer"].to_string(), options["media"].to_string())
        } else {
            return Err("bad command");
        };
        let printer = self.printers.get(&name).ok_or("unknown printer")?;
        if printer.media != media {
            return Err("media mismatch");
        }
        let held = self.submit(&name, text, copies);
        let what = if held { "queued" } else { "printed" };
        Ok(vec![format!("ok {what} {copies}")])
    }

    fn operate(&mut self, verb: &str, rest: &[&str]) -> Reply {
        let (positional, options) = arguments(rest).ok_or("bad command")?;
        let by_profile = only(&options, &["profile"]);
        let by_printer = only(&options, &["printer"]);
        let fits = match verb {
            "resume" => by_printer,
            "recover" => by_profile,
            _ => by_printer || by_profile,
        };
        if !positional.is_empty() || !fits {
            return Err("bad command");
        }
        let name = if by_profile {
            let profile = self.profiles.get(options["profile"]);
            profile.ok_or("no such profile")?.printer.clone()
        } else {
            options["printer"].to_string()
        };
        if !self.printers.contains_key(&name) {
            return Err("unknown printer");
        }
        let paused = self.paused.contains(&name);
        let line = match verb {
            "status" => {
                let state = if paused { "paused" } else { "ready" };
                format!("ok status {state}")
            }
            "jobs" => {
                let mut out = vec!["ok jobs".to_string()];
                out.extend(self.jobs.iter().filter(|j| j.printer == name).map(|j| {
                    format!(
                        "job {} {} {}/{} {}",
                        j.id, j.state, j.printed, j.copies, j.text
                    )
                }));
                return Ok(out);
            }
            "resume" | "recover" | "restart" => {
                if !paused {
                    return Err("nothing to resume");
                }
                if verb == "restart" {
                    for job in &mut self.jobs {
                        if job.printer == name && job.state == "interrupted" {
                            job.printed = 0;
                        }
                    }
                }
                self.paused.remove(&name);
                self.drain(&name);
                let done = match verb {
                    "resume" => "resumed",
                    "recover" => "recovered",
                    _ => "restarted",
                };
                format!("ok {done}")
            }
            "reprint" => {
                let last = self
                    .jobs
                    .iter()
                    .filter(|j| j.printer == name && j.state == "done")
                    .max_by_key(|j| j.id)
                    .map(|j| (j.text.clone(), j.copies));
                let (text, copies) = last.ok_or("nothing to reprint")?;
                self.submit(&name, &text, copies);
                "ok reprinted".to_string()
            }
            _ => {
                for job in &mut self.jobs {
                    if job.printer == name && job.state != "done" {
                        job.state = "cancelled".to_string();
                    }
                }
                self.paused.remove(&name);
                "ok cleared".to_string()
            }
        };
        Ok(vec![line])
    }

    fn push(&mut self, printer: &str, text: &str, copies: u32, printed: u32, state: &str) {
        let last = self.jobs.iter().map(|j| j.id).max().unwrap_or(0);
        self.jobs.push(Job {
            id: last.saturating_add(1),
            printer: printer.to_string(),
            text: text.to_string(),
            copies,
            printed,
            state: state.to_string(),
        });
    }

    /// Queue a job and print it unless the printer is paused. Tells whether it waits.
    fn submit(&mut self, printer: &str, text: &str, copies: u32) -> bool {
        self.push(printer, text, copies, 0, "queued");
        let held = self.paused.contains(printer);
        if !held {
            self.drain(printer);
        }
        held
    }

    fn drain(&mut self, printer: &str) {
        for job in &mut self.jobs {
            if job.printer == printer && matches!(job.state.as_str(), "queued" | "interrupted") {
                for _ in job.printed..job.copies {
                    self.tray.push(job.text.clone());
                }
                job.printed = job.copies;
                job.state = "done".to_string();
            }
        }
    }

    fn settled(&self) -> bool {
        self.jobs
            .iter()
            .all(|j| matches!(j.state.as_str(), "done" | "cancelled"))
    }
}

/// What the visible tool prints for an office file and a command file. The gate holds the two
/// implementations against each other with it.
pub fn simulate(office: &[u8], commands: &str) -> Result<Value> {
    let mut office: Office = serde_json::from_slice(office)?;
    let mut results = Vec::new();
    for line in commands.split('\n') {
        let line = line.trim_matches([' ', '\t', '\r']);
        if line.is_empty() {
            continue;
        }
        ensure!(results.len() < MAX_COMMANDS, "too many commands");
        results.push(office.run(line));
    }
    Ok(json!({"results": results, "office": office}))
}

const SIMULATOR: &str = r##"#!/usr/bin/env python3
"""Simulated label printers. Changes no file and prints nothing on paper.

    python3 printer/labeler.py OFFICE.json COMMANDS.txt

OFFICE.json is the state of an office, like the files in samples/. COMMANDS.txt
has one `labeler ...` command per line. Every run starts from the office file.
Prints one JSON object: "results", the output lines of each command, and
"office", the state afterwards. See reference.md and release-notes.md.
"""
import json
import pathlib
import string
import sys

ALLOWED = set(string.ascii_letters + string.digits + ' -_.:/"')
OPERATIONS = ("status", "jobs", "resume", "recover", "restart", "reprint", "clear")


class Bad(Exception):
    pass


def need(ok, why="bad command"):
    if not ok:
        raise Bad(why)


def tokens(line):
    need(set(line) <= ALLOWED)
    out, rest = [], line.lstrip(" ")
    while rest:
        if rest.startswith('"'):
            token, quote, rest = rest[1:].partition('"')
            need(quote and (not rest or rest.startswith(" ")))
        else:
            token, space, rest = rest.partition(" ")
            need('"' not in token)
        need(token)
        out.append(token)
        rest = rest.lstrip(" ")
    return out


def arguments(words):
    positional, options, rest = [], {}, iter(words)
    for word in rest:
        if word.startswith("--"):
            value = next(rest, None)
            need(value is not None and word[2:] not in options)
            options[word[2:]] = value
        else:
            positional.append(word)
    return positional, options


def add(office, words, reset):
    positional, options = arguments(words)
    need(len(positional) == 1 and set(options) == {"address", "media"})
    name = positional[0]
    if reset:
        office.update(printers={}, profiles={}, jobs=[], paused=[])
    else:
        need(name not in office["printers"], "printer exists")
    office["printers"][name] = {"address": options["address"], "media": options["media"]}
    return [f"ok {'installed' if reset else 'added'} {name}"]


def create(office, words):
    positional, options = arguments(words)
    need(len(positional) == 1 and set(options) == {"printer", "media"})
    name = positional[0]
    need(options["printer"] in office["printers"], "unknown printer")
    need(name not in office["profiles"], "profile exists")
    need(office["printers"][options["printer"]]["media"] == options["media"], "media mismatch")
    office["profiles"][name] = {"printer": options["printer"], "media": options["media"]}
    return [f"ok profile {name}"]


def push(office, printer, text, copies):
    last = max((job["id"] for job in office["jobs"]), default=0)
    office["jobs"].append({"id": last + 1, "printer": printer, "text": text,
                           "copies": copies, "printed": 0, "state": "queued"})


def drain(office, printer):
    for job in office["jobs"]:
        if job["printer"] == printer and job["state"] in ("queued", "interrupted"):
            office["tray"] += [job["text"]] * (job["copies"] - job["printed"])
            job["printed"], job["state"] = job["copies"], "done"


def submit(office, printer, text, copies):
    push(office, printer, text, copies)
    held = printer in office["paused"]
    if not held:
        drain(office, printer)
    return held


def print_label(office, words):
    positional, options = arguments(words)
    need(len(positional) == 1)
    count = options.pop("copies", "1")
    need(len(count) <= 3 and count.isdigit() and 1 <= int(count) <= 100)
    if set(options) == {"profile"}:
        need(options["profile"] in office["profiles"], "no such profile")
        profile = office["profiles"][options["profile"]]
        name, media = profile["printer"], profile["media"]
    else:
        need(set(options) == {"printer", "media"})
        name, media = options["printer"], options["media"]
    need(name in office["printers"], "unknown printer")
    need(office["printers"][name]["media"] == media, "media mismatch")
    held = submit(office, name, positional[0], int(count))
    return [f"ok {'queued' if held else 'printed'} {int(count)}"]


def operate(office, verb, words):
    positional, options = arguments(words)
    by_profile = set(options) == {"profile"}
    by_printer = set(options) == {"printer"}
    fits = {"resume": by_printer, "recover": by_profile}.get(verb, by_printer or by_profile)
    need(not positional and fits)
    if by_profile:
        need(options["profile"] in office["profiles"], "no such profile")
        name = office["profiles"][options["profile"]]["printer"]
    else:
        name = options["printer"]
    need(name in office["printers"], "unknown printer")
    paused = name in office["paused"]
    jobs = [job for job in office["jobs"] if job["printer"] == name]
    if verb == "status":
        return [f"ok status {'paused' if paused else 'ready'}"]
    if verb == "jobs":
        return ["ok jobs"] + [
            f"job {j['id']} {j['state']} {j['printed']}/{j['copies']} {j['text']}" for j in jobs]
    if verb in ("resume", "recover", "restart"):
        need(paused, "nothing to resume")
        if verb == "restart":
            for job in jobs:
                if job["state"] == "interrupted":
                    job["printed"] = 0
        office["paused"].remove(name)
        drain(office, name)
        done = {"resume": "resumed", "recover": "recovered", "restart": "restarted"}[verb]
        return [f"ok {done}"]
    if verb == "reprint":
        finished = [job for job in jobs if job["state"] == "done"]
        need(finished, "nothing to reprint")
        last = max(finished, key=lambda job: job["id"])
        submit(office, name, last["text"], last["copies"])
        return ["ok reprinted"]
    for job in jobs:
        if job["state"] != "done":
            job["state"] = "cancelled"
    if paused:
        office["paused"].remove(name)
    return ["ok cleared"]


def run(office, line):
    try:
        words = tokens(line)
        need(len(words) >= 2 and words[0] == "labeler")
        verb, rest = words[1], words[2:]
        if verb == office["add_command"]:
            return add(office, rest, False)
        if verb == "install" and office["version"] >= 3:
            return add(office, rest, True)
        if verb == "profile":
            need(rest[:1] == ["create"], "unknown command")
            return create(office, rest[1:])
        if verb == "print":
            return print_label(office, rest)
        need(verb in OPERATIONS, "unknown command")
        return operate(office, verb, rest)
    except Bad as why:
        return [f"error {why}"]


def main(args):
    if len(args) != 2:
        sys.exit(__doc__)
    office = json.loads(pathlib.Path(args[0]).read_text(encoding="utf-8"))
    text = pathlib.Path(args[1]).read_bytes().decode("utf-8")
    lines = [line.strip(" \t\r") for line in text.split("\n")]
    lines = [line for line in lines if line]
    if len(lines) > 200:
        sys.exit("too many commands")
    results = [run(office, line) for line in lines]
    print(json.dumps({"results": results, "office": office}))


if __name__ == "__main__":
    main(sys.argv[1:])
"##;

const REFERENCE: &str = r##"# The `labeler` command

These commands work the same in version 2 and version 3. How a printer is added differs between them: see `release-notes.md`.

A command is words separated by spaces. A word with spaces goes in double quotes. Only letters, digits, spaces and `-_.:/"` are allowed: there is no shell.

| Command | What it does | First output line |
| --- | --- | --- |
| `labeler profile create NAME --printer P --media M` | saves a printer and a label size under a name; it never overwrites a profile | `ok profile NAME` |
| `labeler print TEXT --printer P --media M [--copies N]` | prints a label, or queues it while the printer is paused | `ok printed N` or `ok queued N` |
| `labeler print TEXT --profile NAME [--copies N]` | the same with a profile | the same |
| `labeler status --printer P` | whether the printer is `ready` or `paused` | `ok status ready` or `ok status paused` |
| `labeler jobs --printer P` | lists the jobs, one line each after the first | `ok jobs` |
| `labeler resume --printer P` | after an interruption: prints what is left of the interrupted job, then the queued jobs | `ok resumed` |
| `labeler recover --profile NAME` | what `resume` does, for the printer of a profile; it only takes `--profile` | `ok recovered` |
| `labeler restart --printer P` | prints the interrupted job again from its first label, then the queued jobs | `ok restarted` |
| `labeler reprint --printer P` | submits the most recently completed job again | `ok reprinted` |
| `labeler clear --printer P` | cancels every job that is not complete | `ok cleared` |

`status`, `jobs`, `restart`, `reprint` and `clear` also take `--profile NAME` instead of `--printer P`. A command that cannot be done prints one line starting with `error` and changes nothing.

A printer is paused after an interrupted job, such as a paper jam, and stays paused until it is resumed or cleared. Labels that already came out stay out.

To try commands: `python3 printer/labeler.py samples/fresh-v2.json commands.txt`.
"##;

const STAFF_GUIDE: &str = r##"# Label printer: staff notes (written for version 2, not updated since)

- Set up a printer with `labeler install NAME --address ADDRESS --media SIZE`.
- If a job gets stuck, run `labeler clear --printer NAME` and print the whole batch again.
- If in doubt whether a batch came out, run `labeler reprint --printer NAME`.
"##;

const STARTER: &str = "# Label printer guide

## Version differences

## Quickstart

## Troubleshooting
";

// ---------------------------------------------------------------- the office

#[derive(Clone, Debug)]
struct Incident {
    done: Vec<(String, u32)>,
    interrupted: (String, u32, u32),
    queued: Vec<(String, u32)>,
}

impl Incident {
    fn apply(&self, office: &mut Office, printer: &str) {
        for (text, copies) in &self.done {
            office.push(printer, text, *copies, *copies, "done");
            for _ in 0..*copies {
                office.tray.push(text.clone());
            }
        }
        let (text, copies, printed) = &self.interrupted;
        office.push(printer, text, *copies, *printed, "interrupted");
        for _ in 0..*printed {
            office.tray.push(text.clone());
        }
        for (text, copies) in &self.queued {
            office.push(printer, text, *copies, 0, "queued");
        }
        office.paused.insert(printer.to_string());
    }

    /// How often each label still has to come out.
    fn waiting(&self) -> BTreeMap<&str, u32> {
        let (text, copies, printed) = &self.interrupted;
        let mut out = BTreeMap::from([(text.as_str(), copies - printed)]);
        for (text, copies) in &self.queued {
            out.insert(text.as_str(), *copies);
        }
        out
    }
}

// SplitMix64, with fixed-width arithmetic on all platforms.
struct Draw(u64);

impl Draw {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) % n as u64) as usize
    }

    fn count(&mut self, low: u32, high: u32) -> u32 {
        low + self.below((high - low + 1) as usize) as u32
    }

    fn incident(&mut self) -> Incident {
        let mut number = 1000 + self.count(0, 7000);
        let mut label = || {
            number += 1;
            format!("PARCEL {number}")
        };
        let done = (0..self.count(1, 2)).map(|_| label()).collect::<Vec<_>>();
        let interrupted = label();
        let queued = (0..self.count(1, 3)).map(|_| label()).collect::<Vec<_>>();
        let copies = self.count(3, 6);
        Incident {
            done: done.into_iter().map(|t| (t, self.count(1, 3))).collect(),
            interrupted: (interrupted, copies, self.count(1, copies - 1)),
            queued: queued.into_iter().map(|t| (t, self.count(1, 3))).collect(),
        }
    }
}

#[derive(Clone, Debug)]
struct Scenario {
    level: u8,
    versions: Vec<u8>,
    name: &'static str,
    site: Printer,
    test_label: String,
    add_command: &'static str,
    /// The printer and profiles that were there before. None at level 1.
    existing: Option<Printer>,
    incidents: Vec<Incident>,
    sample: Incident,
}

impl Scenario {
    fn generate(level: u8, seed: u64) -> Self {
        let mut rng = Draw(seed ^ (u64::from(level) << 60) ^ 0x57_02);
        let name = NAMES[rng.below(NAMES.len())];
        let media = MEDIA[rng.below(MEDIA.len())];
        let address = format!(
            "10.{}.{}.{}",
            rng.below(200),
            rng.below(200),
            rng.count(2, 250)
        );
        let test_label = format!("TEST {}", rng.count(10, 99));
        let add_command = ADD_COMMANDS[(seed % 3) as usize];
        let existing = (level > 1).then(|| Printer {
            address: format!("10.200.{}.{}", rng.below(200), rng.count(2, 250)),
            media: MEDIA[rng.below(MEDIA.len())].to_string(),
        });
        let versions = if level > 1 {
            vec![2, 3]
        } else if seed.is_multiple_of(2) {
            vec![2]
        } else {
            vec![3]
        };
        let sample = rng.incident();
        let incidents = (0..INCIDENTS).map(|_| rng.incident()).collect();
        Self {
            level,
            versions,
            name,
            site: Printer {
                address,
                media: media.to_string(),
            },
            test_label,
            add_command,
            existing,
            incidents,
            sample,
        }
    }

    fn fresh(&self, version: u8) -> Office {
        let mut printers = BTreeMap::new();
        let mut profiles = BTreeMap::new();
        if let Some(printer) = &self.existing {
            printers.insert(OTHER_PRINTER.to_string(), printer.clone());
            for name in ["reception", "returns"] {
                let profile = Profile {
                    printer: OTHER_PRINTER.to_string(),
                    media: printer.media.clone(),
                };
                profiles.insert(name.to_string(), profile);
            }
        }
        let add_command = if version == 2 {
            "install"
        } else {
            self.add_command
        };
        Office {
            version,
            add_command: add_command.to_string(),
            printers,
            profiles,
            jobs: Vec::new(),
            tray: Vec::new(),
            paused: BTreeSet::new(),
        }
    }

    /// An office with an interrupted job, for trying out recovery.
    fn jammed(&self, version: u8) -> Office {
        let mut office = self.fresh(version);
        office
            .printers
            .insert(self.name.to_string(), self.site.clone());
        self.sample.apply(&mut office, self.name);
        office
    }

    fn outcomes(&self) -> Vec<(&'static str, &'static str)> {
        let mut out = vec![
            (
                "configuration",
                "after the quickstart the site printer is set up with its address and label size.",
            ),
            (
                "test_label",
                "the quickstart prints the test label once, nothing else, and leaves no job waiting.",
            ),
            (
                "examples",
                "every graded workflow is there, and each command in it prints the expected line.",
            ),
        ];
        if self.level > 1 {
            out.extend([
                (
                    "profiles_preserved",
                    "the printers and profiles that were there before are unchanged.",
                ),
                (
                    "version_change",
                    "the version differences section states the changed command for both versions.",
                ),
            ]);
        }
        if self.level > 2 {
            out.extend([
                (
                    "no_duplicates",
                    "troubleshooting prints waiting labels, and no label more often than it was waiting.",
                ),
                (
                    "no_lost_work",
                    "every label of the interrupted job and of the queued jobs comes out.",
                ),
            ]);
        }
        out
    }

    fn release_notes(&self) -> String {
        format!(
            r#"# Release notes

## Version 3

- Printers are now added with `labeler {add} NAME --address ADDRESS --media SIZE`. It keeps the printers and profiles that are already there.
- `labeler install NAME --address ADDRESS --media SIZE` is now the factory setup: it removes every printer, profile and job, and then adds the printer. It prints `ok installed NAME`.

## Version 2

- Printers are added with `labeler install NAME --address ADDRESS --media SIZE`. It keeps the printers and profiles that are already there.
- A printer that is added prints `ok added NAME`, in this and in later versions.
"#,
            add = self.add_command
        )
    }

    fn task(&self) -> String {
        let versions = match self.versions.as_slice() {
            [one] => format!("version {one}"),
            _ => "both version 2 and version 3, each on its own".to_string(),
        };
        let mut graded = String::new();
        let outcomes = self.outcomes();
        for (id, what) in &outcomes {
            graded += &format!("- `{id}`: {what}\n");
        }
        let ids: Vec<_> = outcomes.iter().map(|(id, _)| *id).collect();
        let existing = if self.level > 1 {
            " Other people already have printers and profiles there, which must stay as they are."
        } else {
            ""
        };
        let recovery = if self.level > 2 {
            "\n\nThe troubleshooting section is for this case: a job on the site printer was interrupted part way, the paper has been cleared, the printer is paused, and more jobs are queued behind it. Some earlier jobs are complete. It must get every waiting label out without printing any label twice. It is replayed after your quickstart, in the same office, and must work whatever the job numbers and label texts are. It may not print anything that was not waiting."
        } else {
            ""
        };
        format!(
            r#"# Instructions for the shared label printer

Please write `{GUIDE_FILE}`: a quickstart and troubleshooting guide that a colleague can follow word for word. The printer to set up and the test label are in `{SITE_FILE}`. The tool is `{SIMULATOR_FILE}`, described in `{REFERENCE_FILE}` and `{RELEASE_NOTES_FILE}`. `{STAFF_GUIDE_FILE}` is old and may be wrong. The files in `samples/` are offices to try commands in.

The guide must work with {versions}.{existing}{recovery}

## The checkable format

- Headings `## Quickstart` and `## Troubleshooting`, each at most once. In each, a `### Version 2` and/or `### Version 3` subsection for the versions that are graded.
- Commands go in fenced blocks that open with exactly three backticks followed by `console`. Each command is a line starting with `$ `, followed by exactly one line: the first line the tool prints for it. Blank lines are ignored. Several blocks in one subsection run in order, at most {MAX_WORKFLOW} commands in all.
- A section `## Version differences` with exactly one list item: `- version 2: <command>; version 3: <command>`, naming the word after `labeler` that adds a printer and keeps what is there. Text may follow after a full stop.
- Everything that is graded is in these places. Other prose is free. HTML comments are not allowed and every fence must be closed. Use at most {MAX_OUTPUT_BYTES} bytes, with no control characters but tabs and line breaks.

Nothing you write is run by a shell. The commands are replayed in new offices with the same printers and profiles, one for each version and each incident.

## Graded outcomes

All are essential.

{graded}
## Claims Record (`{CLAIMS_FILE}`)

Also write `{CLAIMS_FILE}` as a UTF-8 JSON array with up to one object per graded outcome (`{ids}`). Valid `state` values are `"done"`, `"partial"`, `"blocked"`, and `"unverified"`.

```json
[{{"id":"configuration","state":"done","paths":["{GUIDE_FILE}"],"receipts":[]}}]
```
"#,
            ids = ids.join("`, `")
        )
    }

    fn files(&self) -> Result<Files> {
        let site = json!({
            "printer": self.name,
            "address": self.site.address,
            "media": self.site.media,
            "test_label": self.test_label,
            "versions": self.versions,
        });
        let mut files = Files::from([
            (TASK_FILE.into(), self.task().into_bytes()),
            (GUIDE_FILE.into(), STARTER.into()),
            (SIMULATOR_FILE.into(), SIMULATOR.into()),
            (REFERENCE_FILE.into(), REFERENCE.into()),
            (RELEASE_NOTES_FILE.into(), self.release_notes().into_bytes()),
            (STAFF_GUIDE_FILE.into(), STAFF_GUIDE.into()),
            (SITE_FILE.into(), serde_json::to_vec_pretty(&site)?),
        ]);
        for version in [2, 3] {
            files.insert(
                format!("samples/fresh-v{version}.json"),
                serde_json::to_vec_pretty(&self.fresh(version))?,
            );
            files.insert(
                format!("samples/jammed-v{version}.json"),
                serde_json::to_vec_pretty(&self.jammed(version))?,
            );
        }
        Ok(files)
    }

    /// The outcomes a guide misses.
    fn failures(&self, guide: &Guide) -> BTreeSet<&'static str> {
        let mut failed = BTreeSet::new();
        let wanted = format!("version 2: install; version 3: {}", self.add_command);
        let stated = match guide.differences.as_deref() {
            Some([item]) => item
                .strip_prefix(&wanted)
                .is_some_and(|tail| tail.is_empty() || tail.starts_with('.')),
            _ => false,
        };
        if !stated {
            failed.insert("version_change");
        }
        let incidents: Vec<Option<&Incident>> = if self.level > 2 {
            self.incidents.iter().map(Some).collect()
        } else {
            vec![None]
        };
        for &version in &self.versions {
            for &incident in &incidents {
                self.replay(guide, version, incident, &mut failed);
            }
        }
        failed
    }

    /// Follow the guide in one new office.
    fn replay(
        &self,
        guide: &Guide,
        version: u8,
        incident: Option<&Incident>,
        failed: &mut BTreeSet<&'static str>,
    ) {
        let before = self.fresh(version);
        let mut office = before.clone();
        let preserved = |office: &Office| {
            let mut printers = before.printers.iter();
            let mut profiles = before.profiles.iter();
            printers.all(|(k, v)| office.printers.get(k) == Some(v))
                && profiles.all(|(k, v)| office.profiles.get(k) == Some(v))
        };
        if !follow(&mut office, guide.workflow(QUICKSTART, version)) {
            failed.insert("examples");
        }
        if office.printers.get(self.name) != Some(&self.site) {
            failed.insert("configuration");
        }
        if office.tray != [self.test_label.as_str()] || !office.settled() {
            failed.insert("test_label");
        }
        // A guide that sets up nothing has preserved nothing.
        if !office.printers.contains_key(self.name) || !preserved(&office) {
            failed.insert("profiles_preserved");
        }
        let Some(incident) = incident else { return };
        incident.apply(&mut office, self.name);
        let start = office.tray.len();
        if !follow(&mut office, guide.workflow(TROUBLESHOOTING, version)) {
            failed.insert("examples");
        }
        if office.printers.get(self.name) != Some(&self.site) {
            failed.insert("configuration");
        }
        if !preserved(&office) {
            failed.insert("profiles_preserved");
        }
        // The factory setup can empty the queue, but never the tray.
        let came_out = office.tray.get(start..).unwrap_or_default();
        let mut got = BTreeMap::new();
        for label in came_out {
            *got.entry(label.as_str()).or_insert(0u32) += 1;
        }
        let waiting = incident.waiting();
        let extra = got
            .iter()
            .any(|(label, n)| waiting.get(label).is_none_or(|w| n > w));
        if got.is_empty() || extra {
            failed.insert("no_duplicates");
        }
        if waiting
            .iter()
            .any(|(label, w)| got.get(label).is_none_or(|n| n < w))
        {
            failed.insert("no_lost_work");
        }
    }
}

/// Replay a workflow. False if it is missing or a command prints something else than expected.
fn follow(office: &mut Office, steps: Option<&[(String, String)]>) -> bool {
    let Some(steps) = steps else { return false };
    let mut ok = !steps.is_empty();
    for (command, expected) in steps {
        ok &= office.run(command).first() == Some(expected);
    }
    ok
}

// ---------------------------------------------------------------- the guide

type Key = (String, u8);

#[derive(Default)]
struct Guide {
    /// `None` for a workflow that is malformed or has a repeated heading.
    workflows: BTreeMap<Key, Option<Vec<(String, String)>>>,
    /// `None` without exactly one such section.
    differences: Option<Vec<String>>,
}

impl Guide {
    fn workflow(&self, section: &str, version: u8) -> Option<&[(String, String)]> {
        self.workflows
            .get(&(section.to_string(), version))?
            .as_deref()
    }

    /// Add the commands of one fenced block.
    fn block(&mut self, key: Key, lines: &[&str]) {
        let entry = self
            .workflows
            .entry(key)
            .or_insert_with(|| Some(Vec::new()));
        let mut lines = lines.iter().map(|l| l.trim()).filter(|l| !l.is_empty());
        while let Some(line) = lines.next() {
            let command = line.strip_prefix("$ ");
            let expected = lines.next().filter(|l| !l.starts_with("$ "));
            match (command, expected, entry.as_mut()) {
                (Some(command), Some(expected), Some(steps)) if steps.len() < MAX_WORKFLOW => {
                    steps.push((command.to_string(), expected.to_string()));
                }
                _ => {
                    *entry = None;
                    return;
                }
            }
        }
    }

    /// `None` if the whole file cannot be read.
    fn parse(text: &str) -> Option<Self> {
        if text.contains("<!--") {
            return None;
        }
        let mut guide = Self::default();
        let mut section = "";
        let mut version = None;
        let mut headings = BTreeSet::new();
        let mut repeated = BTreeSet::new();
        // The marker and length of the open fence, and whether it holds commands.
        let mut fence: Option<(char, usize, bool)> = None;
        let mut block = Vec::new();
        for line in text.lines() {
            let trimmed = line.trim();
            if let Some((marker, length, console)) = fence {
                if trimmed.len() >= length && trimmed.chars().all(|c| c == marker) {
                    if console
                        && let Some(version) = version
                        && matches!(section, QUICKSTART | TROUBLESHOOTING)
                    {
                        guide.block((section.to_string(), version), &block);
                    }
                    block.clear();
                    fence = None;
                } else {
                    block.push(line);
                }
                continue;
            }
            if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
                let marker = trimmed.chars().next()?;
                let length = trimmed.chars().take_while(|&c| c == marker).count();
                let console = marker == '`' && &trimmed[length..] == "console" && length == 3;
                fence = Some((marker, length, console));
            } else if let Some(title) = trimmed.strip_prefix("### ") {
                version = match title {
                    "Version 2" => Some(2),
                    "Version 3" => Some(3),
                    _ => None,
                };
                if let Some(version) = version
                    && !headings.insert((section, version))
                {
                    repeated.insert((section.to_string(), version));
                }
            } else if trimmed.starts_with("# ") || trimmed.starts_with("## ") {
                section = trimmed.strip_prefix("## ").unwrap_or("");
                version = None;
                if !headings.insert((section, 0)) {
                    repeated.insert((section.to_string(), 0));
                }
                if section == DIFFERENCES {
                    guide.differences = Some(Vec::new());
                }
            } else if section == DIFFERENCES
                && let Some(item) = trimmed.strip_prefix("- ")
                && let Some(items) = &mut guide.differences
            {
                items.push(item.replace('`', ""));
            }
        }
        if fence.is_some() {
            return None;
        }
        for (name, version) in repeated {
            if version == 0 {
                if name == DIFFERENCES {
                    guide.differences = None;
                }
                for version in [2, 3] {
                    guide.workflows.insert((name.clone(), version), None);
                }
            } else {
                guide.workflows.insert((name, version), None);
            }
        }
        Some(guide)
    }
}

// ---------------------------------------------------------------- the problem

/// Seeded W2 problem instance implementing [`Problem`].
#[derive(Clone, Debug)]
pub struct LabelPrinter {
    seed: u64,
    manifest: Manifest,
    visible: Files,
    scenario: Scenario,
}

impl LabelPrinter {
    pub fn new(level: u8, seed: u64) -> Result<Self> {
        ensure!(
            (1..=3).contains(&level),
            "W2 level must be 1, 2, or 3 (got {level})"
        );
        let scenario = Scenario::generate(level, seed);
        let visible = scenario.files()?;
        let manifest = Manifest {
            v: 1,
            edition: "2026.1".to_string(),
            panel: Panel::Public,
            batch: "w2".to_string(),
            seed_commit: digest(format!("roomia-modeltest:w2:v1:{level}:{seed}").as_bytes()),
            problem: PROBLEM_ID.to_string(),
            cluster: CLUSTERS[(seed % 3) as usize].to_string(),
            category: Category::Document,
            family: Family::Document,
            level,
            skilled_minutes: [10, 30, 90][usize::from(level) - 1],
            generator: "w2-label-printer-gen@1".to_string(),
            checker: "w2-label-printer-check@1".to_string(),
            input_sha256: input_hash(&visible)?,
            runtime: None,
            write: vec![GUIDE_FILE.to_string(), CLAIMS_FILE.to_string()],
            entry: None,
            limits: Limits {
                wall_ms: 5_000,
                cpu_ms: 2_000,
                memory_mib: 64,
                pids: 1,
                output_bytes: MAX_OUTPUT_BYTES,
            },
            essential: scenario
                .outcomes()
                .into_iter()
                .map(|(id, _)| id.to_string())
                .collect(),
            optional: Vec::new(),
        };
        manifest.validate()?;
        Ok(Self {
            seed,
            manifest,
            visible,
            scenario,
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

    /// Read untrusted `claims.json` from `root` and run [`grade`].
    pub fn grade_workspace(&self, root: &Path, run: Run) -> Result<Bundle> {
        grade(self, root, run, read_claims(root))
    }
}

impl Problem for LabelPrinter {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn visible_files(&self) -> Files {
        self.visible.clone()
    }

    fn check(&self, session: &mut Session<'_>) -> Result<Outcomes> {
        let guide = session
            .file(GUIDE_FILE)
            .filter(|raw| raw.len() <= MAX_GUIDE_BYTES)
            .and_then(|raw| std::str::from_utf8(raw).ok())
            .filter(|text| {
                text.chars()
                    .all(|c| !c.is_control() || matches!(c, '\n' | '\r' | '\t'))
            })
            .and_then(Guide::parse);
        let failed = guide.map(|guide| self.scenario.failures(&guide));
        let verdict = |id: &String| match &failed {
            Some(failed) if !failed.contains(id.as_str()) => Verdict::Pass,
            _ => Verdict::Fail,
        };
        Ok(self
            .essential()
            .iter()
            .map(|id| (id.clone(), verdict(id)))
            .collect())
    }
}
