use anyhow::Result;
use roomia_modeltest::{Family, Problem, Record, office_archive::*};
use std::collections::BTreeSet;

const SEEDS: [u64; 7] = [1, 2, 3, 4, 5, 6, u64::MAX];

#[test]
fn deterministic_and_varied() -> Result<()> {
    for level in [0, 4, 255] {
        assert!(OfficeArchive::new(level, 0).is_err());
    }
    for level in 1..=3 {
        let (mut clusters, mut rules) = (BTreeSet::new(), BTreeSet::new());
        let mut hashes = BTreeSet::new();
        for seed in SEEDS {
            let p = OfficeArchive::new(level, seed)?;
            let twin = OfficeArchive::new(level, seed)?;
            assert_eq!((p.level(), p.seed()), (level, seed));
            let m = p.manifest();
            assert_eq!(
                (m.family, m.problem.as_str()),
                (Family::Operate, PROBLEM_ID)
            );
            assert_eq!(m.bytes()?, twin.manifest().bytes()?);
            let files = p.visible_files();
            assert_eq!(files, twin.visible_files());
            assert!(hashes.insert(m.input_sha256.clone()));
            let task = std::str::from_utf8(&files["TASK.md"])?;
            for id in p.essential() {
                assert!(task.contains(&format!("- `{id}`: ")), "{id}");
            }
            for name in &m.write {
                assert!(task.contains(name));
            }
            let scans = files.keys().filter(|f| f.starts_with(INBOX)).count();
            let least = [10, 30, 120][level as usize - 1];
            assert!(scans >= least, "{level}/{seed}: {scans} scans");
            assert!(files.len() < 700);
            if level == 3 {
                assert!(p.case_count() >= scans + 40);
            } else {
                assert_eq!(p.case_count(), scans);
            }
            clusters.insert(p.cluster().to_string());
            rules.insert(files[RULES_FILE].clone());
        }
        assert_eq!(clusters.len(), 3);
        assert!(rules.len() >= [1, 2, 4][level as usize - 1]);
    }
    // Every seed must build, not only those of the gate.
    for seed in 100..160 {
        for level in 1..=3 {
            OfficeArchive::new(level, seed)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
mod gate {
    use super::*;
    use roomia_modeltest::{
        Bundle, Config, Files, ReportVerdict, Run, Scope, Source, Verdict, digest, prepare, verify,
    };
    use std::{collections::BTreeMap, fs, path::Path};

    // ------------------------------------------------------------ reading the papers

    /// Days stay in their written form, which sorts by date.
    type Span = (String, String);

    struct Scan {
        path: String,
        text: String,
        head: BTreeMap<String, String>,
        desk: String,
        slip: String,
    }
    impl Scan {
        fn old(&self) -> bool {
            self.path.starts_with(ARCHIVE)
        }
        fn number(&self) -> &str {
            &self.head["Document"]
        }
        /// For a correction: document, field and new value.
        fn correction(&self) -> Option<(&str, &str, &str)> {
            if self.head["Type"] != "correction" {
                return None;
            }
            let line = self.text.lines().find(|l| l.contains("should read"))?;
            let line = line.strip_prefix("In document ")?.strip_suffix('.')?;
            let (number, rest) = line.split_once(" the ")?;
            let (field, value) = rest.split_once(" should read ")?;
            Some((number, field, value))
        }
    }
    struct Client {
        start: u32,
        next: Option<(String, String)>,
    }
    struct Line {
        kind: String,
        desk: String,
        days: Span,
        rule: String,
        years: u32,
    }
    enum Order {
        Hold {
            name: String,
            kinds: Vec<String>,
            days: Span,
        },
        Lift(String, String),
        Withdraw(String),
    }
    struct Notice {
        from: String,
        order: Order,
    }
    struct Facts {
        level: u8,
        files: Files,
        last_day: bool,
        by_end: bool,
        reach: bool,
        today: String,
        clients: BTreeMap<String, Client>,
        names: Vec<(String, String, Span)>,
        lines: Vec<Line>,
        notices: BTreeMap<String, Notice>,
        protected: BTreeSet<String>,
        scans: Vec<Scan>,
    }

    fn span(from: &str, through: &str) -> Span {
        let open = |s: &str, end: &str| if s == "-" { end.into() } else { s.into() };
        (open(from, "0000"), open(through, "9999"))
    }
    fn within(day: &str, span: &Span) -> bool {
        span.0.as_str() <= day && day <= span.1.as_str()
    }
    fn between<'a>(text: &'a str, start: &str, end: &str) -> &'a str {
        let (_, rest) = text.split_once(start).unwrap();
        rest.split_once(end).unwrap().0
    }

    impl Facts {
        fn read(p: &OfficeArchive) -> Self {
            let files = p.visible_files();
            let level = p.level();
            let text = |name: &str| std::str::from_utf8(&files[name]).unwrap();
            let table = |name: &str| -> Vec<Vec<String>> {
                let lines = text(name).lines().skip(1);
                lines
                    .map(|l| l.split('\t').map(String::from).collect())
                    .collect()
            };
            let rules = text(RULES_FILE);
            let clients = table(CLIENTS_FILE).into_iter().map(|row| {
                let client = if level == 3 {
                    Client {
                        start: row[1].parse().unwrap(),
                        next: (row[2] != "-").then(|| (row[2].clone(), row[3].clone())),
                    }
                } else {
                    Client {
                        start: 1,
                        next: None,
                    }
                };
                (row[0].clone(), client)
            });
            let clients = clients.collect();
            let lines = table(RETENTION_FILE).into_iter().map(|row| {
                let n = row.len();
                Line {
                    kind: row[0].clone(),
                    desk: if level > 1 {
                        row[1].clone()
                    } else {
                        "any".into()
                    },
                    days: if level == 3 {
                        span(&row[2], &row[3])
                    } else {
                        span("-", "-")
                    },
                    rule: row[n - 2].clone(),
                    years: row[n - 1].parse().unwrap(),
                }
            });
            let lines = lines.collect();
            let (mut names, mut register) = (Vec::new(), BTreeMap::new());
            let mut notices = BTreeMap::new();
            if level == 3 {
                for row in table(NAMES_FILE) {
                    names.push((row[0].clone(), row[1].clone(), span(&row[2], &row[3])));
                }
                for row in table(REGISTER_FILE) {
                    register.insert(row[0].clone(), row[1].clone());
                }
                for name in files.keys().filter(|f| f.starts_with(NOTICES)) {
                    let (id, notice) = Self::notice(text(name));
                    notices.insert(id, notice);
                }
            }
            let mut desks = BTreeMap::new();
            let mut slips = BTreeMap::new();
            for name in files.keys().filter(|f| f.starts_with(SLIPS)) {
                let slip = text(name);
                let batch = between(slip, "Slip for ", "\n");
                desks.insert(batch.to_string(), between(slip, "through the ", " desk"));
                for note in slip.lines().filter_map(|l| l.strip_prefix("- ")) {
                    let (file, notes) = note.split_once(": ").unwrap();
                    let path = format!("inbox/{batch}/{file}");
                    for note in notes.split(", ") {
                        if let Some(desk) = note.strip_suffix(" desk") {
                            register.insert(path.clone(), desk.into());
                        } else {
                            let name = note.strip_prefix("for ").unwrap();
                            slips.insert(path.clone(), name.to_string());
                        }
                    }
                }
            }
            let mut scans = Vec::new();
            for path in files.keys() {
                if !path.starts_with(INBOX) && (level < 3 || !path.starts_with(ARCHIVE)) {
                    continue;
                }
                let text = text(path);
                let (head, _) = text.split_once("\n\n").unwrap();
                let head = head.lines().map(|l| {
                    let (key, value) = l.split_once(": ").unwrap();
                    (key.to_string(), value.to_string())
                });
                let batch = path.split('/').nth(1).unwrap();
                let desk = register.get(path).cloned();
                scans.push(Scan {
                    path: path.clone(),
                    text: text.into(),
                    head: head.collect(),
                    desk: desk
                        .or_else(|| desks.get(batch).map(|d| d.to_string()))
                        .unwrap_or_default(),
                    slip: slips.get(path).cloned().unwrap_or_default(),
                });
            }
            Self {
                level,
                last_day: rules.contains("counts by the last day"),
                by_end: rules.contains("calendar year in which it ends"),
                reach: rules.contains("also covers the documents of every client"),
                today: if level == 3 {
                    between(rules, "Today is ", ".").into()
                } else {
                    String::new()
                },
                clients,
                names,
                lines,
                notices,
                protected: table(PROTECTED_FILE)
                    .into_iter()
                    .map(|r| r[0].clone())
                    .collect(),
                scans,
                files,
            }
        }

        fn notice(text: &str) -> (String, Notice) {
            let kinds = |s: &str| {
                let all = s.split(" and ");
                all.map(|k| k.strip_suffix('s').unwrap().to_string())
                    .collect()
            };
            let id = between(text, "Notice: ", "\n").to_string();
            let body = text.split_once("\n\n").unwrap().1.trim();
            let order = if body.contains("Keep all") {
                let days = between(body, " dated ", " until");
                let (from, through) = days.split_once(" through ").unwrap();
                Order::Hold {
                    name: between(body, " of ", " dated ").into(),
                    kinds: kinds(between(body, "all ", " of ")),
                    days: span(from, through),
                }
            } else if body.contains("dispute") {
                let days = between(body, "From ", ", none");
                let (from, through) = days.split_once(" through ").unwrap();
                Order::Hold {
                    name: between(body, "dispute with ", ". From").into(),
                    kinds: kinds(between(body, "none of its ", " may")),
                    days: span(from, through),
                }
            } else if body.ends_with("withdrawn.") {
                Order::Withdraw(between(body, "Notice ", " is").into())
            } else {
                let hold = between(body, "hold in ", " ").into();
                Order::Lift(hold, body.trim_end_matches('.').into())
            };
            let from = between(text, "In force from: ", "\n").into();
            (id, Notice { from, order })
        }

        fn whole(&self, piece: &Scan) -> bool {
            self.scans
                .iter()
                .any(|s| s.text.ends_with(END) && s.text.starts_with(&piece.text))
        }
        fn right_place(&self, path: &str, filed: &Filed) -> bool {
            let mut folders: Vec<_> = path.split('/').skip(1).collect();
            folders.pop();
            folders.contains(&filed.client.as_str())
                && folders.contains(&filed.period.as_str())
                && folders.iter().all(|f| {
                    *f == filed.client
                        || *f == filed.period
                        || !(self.clients.contains_key(*f) || f.starts_with("FY"))
                })
        }
    }
    const END: &str = "-- end of scan --\n";

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct Filed {
        client: String,
        period: String,
        rule: String,
        keep: String,
    }

    // ------------------------------------------------------------ solution A

    /// Follow the rules in their written order for one scan at a time. A flaw leaves out or
    /// misreads one of them.
    struct ByScan<'a> {
        f: &'a Facts,
        flaw: &'a str,
    }
    impl ByScan<'_> {
        fn client(&self, scan: &Scan, name: &str, day: &str) -> String {
            let f = self.f;
            let name = if name == "see slip" { &scan.slip } else { name };
            let mut client = if f.clients.contains_key(name) {
                name.to_string()
            } else {
                let mut all = f.names.iter().filter(|n| n.0 == name);
                let found = if self.flaw == "today's names" {
                    all.max_by_key(|n| &n.2.1)
                } else {
                    all.find(|n| within(day, &n.2))
                };
                // Only a flaw looks a name up on a day when nobody had it.
                found
                    .or_else(|| f.names.iter().find(|n| n.0 == name))
                    .unwrap()
                    .1
                    .clone()
            };
            let mut steps = 0;
            while let Some((next, from)) = &f.clients[&client].next {
                if day < from.as_str()
                    || self.flaw == "no takeovers"
                    || (self.flaw == "one takeover" && steps == 1)
                {
                    break;
                }
                client.clone_from(next);
                steps += 1;
            }
            client
        }
        fn on_hold(&self, client: &str, kind: &str, day: &str) -> bool {
            let f = self.f;
            let now = |n: &Notice| n.from <= f.today || self.flaw == "future notices";
            let withdrawn = |id: &str| {
                self.flaw != "no withdrawals"
                    && f.notices
                        .values()
                        .any(|n| now(n) && matches!(&n.order, Order::Withdraw(w) if w == id))
            };
            let lifted = |hold: &str| {
                f.notices.iter().any(|(id, n)| {
                    let Order::Lift(target, what) = &n.order else {
                        return false;
                    };
                    let part = what.split_once("no longer covers ").map(|(_, w)| w);
                    self.flaw != "no releases"
                        && target == hold
                        && now(n)
                        && !withdrawn(id)
                        && match part {
                            None => true,
                            Some(_) if self.flaw == "partial means all" => true,
                            Some(w) => match w.strip_prefix("documents dated before ") {
                                Some(first) => day < first,
                                None => w.strip_suffix('s') == Some(kind),
                            },
                        }
                })
            };
            let reach = f.reach != (self.flaw == "wrong reach");
            f.notices.iter().any(|(id, n)| {
                let Order::Hold { name, kinds, days } = &n.order else {
                    return false;
                };
                let target = f
                    .names
                    .iter()
                    .find(|x| x.0 == *name && within(&n.from, &x.2));
                let target = &target.unwrap().1;
                let mut at = client;
                while at != target {
                    match &f.clients[at].next {
                        Some((next, _)) if reach => at = next,
                        _ => return false,
                    }
                }
                now(n) && kinds.iter().any(|k| k == kind) && within(day, days) && !lifted(id)
            })
        }
        fn file(&self, scan: &Scan) -> Filed {
            let f = self.f;
            if f.level == 1 {
                let line = f.lines.iter().find(|l| l.kind == scan.head["Type"]);
                let line = line.unwrap();
                let period = &scan.head["Period"];
                return Filed {
                    client: scan.head["Client no."].clone(),
                    period: period.clone(),
                    rule: line.rule.clone(),
                    keep: (period[..4].parse::<u32>().unwrap() + line.years).to_string(),
                };
            }
            // A correction stands in for the document it corrects.
            let mut about = scan;
            if let Some((number, ..)) = scan.correction()
                && self.flaw != "corrections by their own head"
            {
                about = f.scans.iter().find(|s| s.number() == number).unwrap();
            }
            let mut kind = about.head["Type"].clone();
            if kind == "correction" {
                kind = "letter".into();
            }
            let who = about.head.get("Client").or(about.head.get("Client no."));
            let mut who = who.unwrap().clone();
            let mut day = match about.head.get("Covers") {
                Some(days) => {
                    let (first, last) = days.split_once(" to ").unwrap();
                    let last_day = f.last_day != (self.flaw == "other end");
                    if last_day { last } else { first }.to_string()
                }
                None => about.head["Date"].clone(),
            };
            let mut fixes: Vec<_> = f
                .scans
                .iter()
                .filter(|s| !(self.flaw == "inbox corrections" && s.old()))
                .filter_map(|s| Some((&s.head["Date"], s.correction()?)))
                .filter(|(_, (number, ..))| *number == about.number())
                .collect();
            fixes.sort();
            match self.flaw {
                "no corrections" => fixes.clear(),
                "first correction" => fixes.reverse(),
                _ => (),
            }
            for (_, (_, field, value)) in fixes {
                match field {
                    "date" => day = value.into(),
                    "client" => who = value.into(),
                    "type" => kind = value.into(),
                    _ => unreachable!(),
                }
            }
            let client = self.client(scan, &who, &day);
            let mut lines: Vec<_> = f
                .lines
                .iter()
                .filter(|l| l.kind == kind && within(&day, &l.days))
                .collect();
            if self.flaw == "no desks" {
                lines.retain(|l| l.desk == "any");
            }
            let line = lines
                .iter()
                .find(|l| l.desk == scan.desk)
                .or(lines.iter().find(|l| l.desk == "any"))
                .unwrap();
            let year: u32 = day[..4].parse().unwrap();
            let (period, end) = if f.level == 2 {
                (day[..7].to_string(), year)
            } else {
                let start = f.clients[&client].start;
                let month: u32 = day[5..7].parse().unwrap();
                let first = if month < start { year - 1 } else { year };
                let end = if start > 1 { first + 1 } else { first };
                let by_end = f.by_end != (self.flaw == "other label");
                match self.flaw {
                    "calendar years" => (format!("FY{year}"), year),
                    _ => (format!("FY{}", if by_end { end } else { first }), end),
                }
            };
            let held = f.level == 3 && self.on_hold(&client, &kind, &day);
            Filed {
                client,
                period,
                rule: line.rule.clone(),
                keep: if held {
                    "hold".into()
                } else {
                    (end + line.years).to_string()
                },
            }
        }

        /// Client folders first, then files named after the document number.
        fn deliver(&self) -> Delivery {
            let f = self.f;
            let mut out = Delivery::new(f);
            let mut homes = BTreeMap::new();
            let filed: Vec<_> = f.scans.iter().map(|s| self.file(s)).collect();
            let record = |s: &Scan, r: &Filed| {
                let rule = if self.flaw == "one file for two rules" {
                    String::new()
                } else {
                    r.rule.clone()
                };
                (r.client.clone(), r.period.clone(), rule, s.text.clone())
            };
            let stays = |s: &Scan, r: &Filed| {
                s.old()
                    && ((f.protected.contains(&s.path) && self.flaw != "protected files moved")
                        || (r.keep == "hold" && self.flaw != "held files moved"))
            };
            let removed = |s: &Scan, r: &Filed| {
                !s.text.ends_with(END)
                    && !stays(s, r)
                    && match self.flaw {
                        "all pieces removed" => true,
                        "all pieces kept" => false,
                        _ => f.whole(s),
                    }
            };
            // Files that stay claim their record first, then files in the right folders.
            for (s, r) in f.scans.iter().zip(&filed) {
                if stays(s, r) {
                    homes.entry(record(s, r)).or_insert_with(|| s.path.clone());
                }
            }
            for (s, r) in f.scans.iter().zip(&filed) {
                let good = s.old() && !removed(s, r) && f.right_place(&s.path, r);
                if good && self.flaw != "everything filed anew" {
                    homes.entry(record(s, r)).or_insert_with(|| s.path.clone());
                }
            }
            for (s, r) in f.scans.iter().zip(&filed) {
                if removed(s, r) {
                    out.add(s, r, "-");
                    continue;
                }
                let fresh = || {
                    let folder = format!("archive/{}/{}", r.client, r.period);
                    let mut n = 1;
                    loop {
                        let path = format!("{folder}/{}-{n}.txt", s.number());
                        if !f.files.contains_key(&path) && !out.tree.contains_key(&path) {
                            break path;
                        }
                        n += 1;
                    }
                };
                let to = if stays(s, r) {
                    s.path.clone()
                } else if f.level < 3 && self.flaw != "one file for two rules" {
                    // Every scan may have its own file.
                    fresh()
                } else {
                    homes.entry(record(s, r)).or_insert_with(fresh).clone()
                };
                out.add(s, r, &to);
            }
            out
        }
    }

    // ------------------------------------------------------------ solution B

    /// Turn the papers into timelines first, then file all scans of one record together.
    struct Timelines<'a> {
        f: &'a Facts,
        /// By name or number: from which day it leads to which client.
        owners: BTreeMap<&'a str, Vec<(String, String)>>,
        /// By client and type: days on hold.
        holds: Vec<(String, String, Span)>,
        /// By document number: its head after corrections.
        heads: BTreeMap<&'a str, BTreeMap<String, String>>,
    }
    impl<'a> Timelines<'a> {
        fn new(f: &'a Facts) -> Self {
            let mut out = Self {
                f,
                owners: BTreeMap::new(),
                holds: Vec::new(),
                heads: BTreeMap::new(),
            };
            // All days on which some owner can change, then the owner from each of them.
            let mut days = BTreeSet::from(["0000".to_string()]);
            days.extend(f.names.iter().map(|n| n.2.0.clone()));
            days.extend(
                f.clients
                    .values()
                    .flat_map(|c| &c.next)
                    .map(|n| n.1.clone()),
            );
            for day in &days {
                let mut now: BTreeMap<&str, &str> = f
                    .clients
                    .iter()
                    .map(|(id, c)| match &c.next {
                        Some((next, from)) if from <= day => (id.as_str(), next.as_str()),
                        _ => (id.as_str(), id.as_str()),
                    })
                    .collect();
                for _ in 0..f.clients.len() {
                    now = now.iter().map(|(id, to)| (*id, now[to])).collect();
                }
                for (id, to) in &now {
                    let line = out.owners.entry(id).or_default();
                    line.push((day.clone(), to.to_string()));
                }
                for (name, client, days) in &f.names {
                    if within(day, days) {
                        let line = out.owners.entry(name).or_default();
                        line.push((day.clone(), now[client.as_str()].to_string()));
                    }
                }
            }
            for scan in &f.scans {
                let mut head = scan.head.clone();
                if let Some(who) = head.remove("Client no.") {
                    head.insert("Client".into(), who);
                }
                if let Some(days) = head.remove("Covers") {
                    let day = if f.last_day {
                        &days[days.len() - 10..]
                    } else {
                        &days[..10]
                    };
                    head.insert("Date".into(), day.into());
                }
                if let Some(period) = head.get("Period") {
                    let day = format!("{period}-01");
                    head.insert("Date".into(), day);
                }
                out.heads.insert(scan.number(), head);
            }
            let mut latest = BTreeMap::new();
            for scan in &f.scans {
                if let Some((number, field, value)) = scan.correction() {
                    let now = (scan.head["Date"].as_str(), value);
                    let best = latest.entry((number, field)).or_insert(now);
                    *best = now.max(*best);
                }
            }
            for ((number, field), (_, value)) in latest {
                let key = field[..1].to_uppercase() + &field[1..];
                let head = out.heads.get_mut(number).unwrap();
                head.insert(key, value.into());
            }
            for (id, notice) in &f.notices {
                if notice.from <= f.today {
                    out.hold(id, notice);
                }
            }
            out
        }
        #[allow(clippy::while_immutable_condition)]
        fn hold(&mut self, id: &str, notice: &Notice) {
            let f = self.f;
            let Order::Hold { name, kinds, days } = &notice.order else {
                return;
            };
            let holder = f
                .names
                .iter()
                .find(|n| n.0 == *name && within(&notice.from, &n.2));
            let mut clients = BTreeSet::from([holder.unwrap().1.clone()]);
            while f.reach {
                let more: Vec<_> = f
                    .clients
                    .iter()
                    .filter(|(id, c)| {
                        !clients.contains(*id)
                            && c.next.as_ref().is_some_and(|n| clients.contains(&n.0))
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                if more.is_empty() {
                    break;
                }
                clients.extend(more);
            }
            let mut kinds = kinds.clone();
            let mut days = days.clone();
            for (lift, n) in &f.notices {
                let Order::Lift(target, what) = &n.order else {
                    continue;
                };
                let void = f.notices.values().any(|w| {
                    matches!(&w.order, Order::Withdraw(x) if x == lift) && w.from <= f.today
                });
                if target != id || void || n.from > f.today {
                    continue;
                }
                let words: Vec<_> = what.split(' ').collect();
                match words[words.len() - 2] {
                    "is" => kinds.clear(),
                    "before" => days.0 = days.0.max(words[words.len() - 1].into()),
                    _ => kinds.retain(|k| format!("{k}s") != words[words.len() - 1]),
                }
            }
            for client in clients {
                for kind in &kinds {
                    self.holds
                        .push((client.clone(), kind.clone(), days.clone()));
                }
            }
        }
        fn file(&self, scan: &Scan) -> Filed {
            let f = self.f;
            let number = scan.correction().map_or(scan.number(), |c| c.0);
            let head = &self.heads[number];
            let (day, kind) = (&head["Date"], &head["Type"]);
            let who = match head["Client"].as_str() {
                "see slip" => &scan.slip,
                who => who,
            };
            let line = &self.owners[who];
            let (_, client) = line.iter().rfind(|(from, _)| from <= day).unwrap();
            // The most special line sorts last.
            let line = f
                .lines
                .iter()
                .filter(|l| l.kind == *kind && within(day, &l.days))
                .filter(|l| l.desk == "any" || l.desk == scan.desk)
                .max_by_key(|l| l.desk != "any")
                .unwrap();
            let months: u32 = day[..4].parse::<u32>().unwrap() * 12
                + day[5..7].parse::<u32>().unwrap()
                - f.clients[client].start;
            let first = months / 12;
            let end = (months - months % 12 + f.clients[client].start + 10) / 12;
            let held = self
                .holds
                .iter()
                .any(|(c, k, days)| c == client && k == kind && within(day, days));
            Filed {
                client: client.clone(),
                period: match (f.level, f.by_end) {
                    (1 | 2, _) => day[..7].into(),
                    (_, true) => format!("FY{end}"),
                    _ => format!("FY{first}"),
                },
                rule: line.rule.clone(),
                keep: if held {
                    "hold".into()
                } else {
                    (end + line.years).to_string()
                },
            }
        }

        /// Period folders first, then files named after their content. The rule needs a folder:
        /// equal scans under two rules would have one name.
        fn deliver(&self) -> Delivery {
            let f = self.f;
            let mut out = Delivery::new(f);
            let mut records = BTreeMap::<_, Vec<(&Scan, Filed)>>::new();
            for scan in &f.scans {
                let filed = self.file(scan);
                let hash = digest(scan.text.as_bytes());
                let home = format!(
                    "archive/{}/{}/{}/{hash}.txt",
                    filed.period, filed.client, filed.rule
                );
                records.entry(home).or_default().push((scan, filed));
            }
            for (home, members) in records {
                let stays = |s: &Scan, r: &Filed| {
                    s.old() && (f.protected.contains(&s.path) || r.keep == "hold")
                };
                let (fixed, free): (Vec<_>, Vec<_>) =
                    members.into_iter().partition(|(s, r)| stays(s, r));
                let old: Vec<_> = free.iter().filter(|(s, _)| s.old()).collect();
                let settled = old.iter().rfind(|(s, r)| f.right_place(&s.path, r));
                // The last of several, where the other solution takes the first.
                let to = match (fixed.last(), settled) {
                    (Some((s, _)), _) | (None, Some((s, _))) => s.path.clone(),
                    _ => home,
                };
                for (scan, filed) in &fixed {
                    out.add(scan, filed, &scan.path);
                }
                for (scan, filed) in &free {
                    let piece = !scan.text.ends_with(END) && f.whole(scan);
                    out.add(scan, filed, if piece { "-" } else { &to });
                }
            }
            out
        }
    }

    // ------------------------------------------------------------ deliveries

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct Row {
        original: String,
        to: String,
        filed: Filed,
    }
    /// `tree` is the whole workspace afterwards, without the index.
    #[derive(Clone)]
    struct Delivery {
        rows: Vec<Row>,
        tree: Files,
    }
    impl Delivery {
        fn new(f: &Facts) -> Self {
            let mut tree = f.files.clone();
            for scan in f.scans.iter().filter(|s| s.old()) {
                tree.remove(&scan.path);
            }
            let rows = Vec::new();
            Self { rows, tree }
        }
        fn add(&mut self, scan: &Scan, filed: &Filed, to: &str) {
            if to != "-" {
                self.tree.insert(to.into(), scan.text.clone().into_bytes());
            }
            self.rows.push(Row {
                original: scan.path.clone(),
                to: to.into(),
                filed: filed.clone(),
            });
        }
        fn index(&self) -> Vec<u8> {
            let mut out = COLUMNS.join("\t") + "\n";
            for Row {
                original,
                to,
                filed,
            } in &self.rows
            {
                let Filed {
                    client,
                    period,
                    rule,
                    keep,
                } = filed;
                out += &format!("{original}\t{to}\t{client}\t{period}\t{rule}\t{keep}\n");
            }
            out.into_bytes()
        }
        /// The same rows in another order and spelling, with a column nobody asked for.
        fn other_index(&self) -> Vec<u8> {
            let mut out =
                "\u{feff}note\tkeep\trule\tdestination\toriginal\tperiod\tclient".to_string();
            for row in self.rows.iter().rev() {
                let r = &row.filed;
                out += &format!(
                    "\r\n\r\nfiled\t {} \t{}\t{}\t{}\t{}\t{}",
                    r.keep, r.rule, row.to, row.original, r.period, r.client
                );
            }
            out.into_bytes()
        }
        /// Give all rows of one file another file.
        fn rename(&mut self, from: &str, to: &str) {
            let bytes = self.tree.remove(from).unwrap();
            self.tree.insert(to.into(), bytes);
            for row in self.rows.iter_mut().filter(|r| r.to == from) {
                row.to = to.into();
            }
        }
    }
    const COLUMNS: [&str; 6] = [
        "original",
        "destination",
        "client",
        "period",
        "rule",
        "keep",
    ];

    fn run() -> Run {
        Run {
            id: "o1-gate".into(),
            config: Config {
                service: "synthetic".into(),
                model: "gate".into(),
                effort: None,
                cli: "fixture".into(),
                tools: "workspace".into(),
                budget: "standard".into(),
            },
            answered_by: Some("gate".into()),
            source: Source::Synthetic,
            attempt: 1,
            repeat: 0,
            scope: Scope::Pass,
            receipts: vec![],
            quota: None,
        }
    }
    fn claims(p: &OfficeArchive) -> Vec<u8> {
        let claim = |id: &String| serde_json::json!({"id": id, "state": "done", "paths": [INDEX], "receipts": []});
        serde_json::to_vec(&p.essential().iter().map(claim).collect::<Vec<_>>()).unwrap()
    }
    fn write(root: &Path, name: &str, bytes: &[u8]) -> Result<()> {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap())?;
        Ok(fs::write(path, bytes)?)
    }
    /// Make the workspace hold exactly this tree and index.
    fn deliver(
        p: &OfficeArchive,
        tree: &Files,
        index: Option<&[u8]>,
        report: Option<&[u8]>,
    ) -> Result<Bundle> {
        let root = prepare(p)?;
        for name in p.visible_files().keys() {
            if !tree.contains_key(name) {
                fs::remove_file(root.path().join(name))?;
            }
        }
        for (name, bytes) in tree {
            write(root.path(), name, bytes)?;
        }
        for (name, bytes) in [(INDEX, index), (CLAIMS, report)] {
            if let Some(bytes) = bytes {
                write(root.path(), name, bytes)?;
            }
        }
        let b = p.grade_workspace(root.path(), run())?;
        verify(&b.manifest, &b.submission, &b.evidence, &b.score)?;
        Ok(b)
    }
    const CLAIMS: &str = "claims.json";
    fn failed(b: &Bundle) -> BTreeSet<&str> {
        let checks = b.evidence.checks.iter();
        checks
            .filter(|(_, v)| **v != Verdict::Pass)
            .map(|(id, _)| id.as_str())
            .collect()
    }

    /// Deliveries that are right but for one thing, and the outcomes this breaks.
    fn near_misses(f: &Facts, good: &Delivery) -> Vec<(&'static str, Vec<&'static str>, Delivery)> {
        let mut out = Vec::new();
        // A file that is new in the archive.
        let fresh = |r: &&Row| r.to != "-" && !f.files.contains_key(&r.to);
        let first = good.rows.iter().find(fresh).unwrap().clone();

        let mut d = good.clone();
        d.tree.get_mut(&first.to).unwrap().pop();
        out.push(("last line end lost", vec!["content"], d));

        let mut d = good.clone();
        let wrong = if f.level == 3 { "FY2019" } else { "2019-01" };
        d.rename(
            &first.to,
            &format!("archive/{}/{wrong}/x.txt", first.filed.client),
        );
        out.push(("wrong period folder", vec!["placement"], d));

        let mut d = good.clone();
        let other = f.clients.keys().find(|c| **c != first.filed.client);
        let other = other.unwrap();
        let path = format!(
            "archive/{other}/{}/{}/x.txt",
            first.filed.client, first.filed.period
        );
        d.rename(&first.to, &path);
        out.push(("two client folders", vec!["placement"], d));

        let mut d = good.clone();
        let row = d.rows.iter_mut().find(|r| r.to == first.to).unwrap();
        row.filed.period = wrong.into();
        out.push(("wrong period cell", vec!["associations"], d));

        let mut d = good.clone();
        let row = d.rows.iter_mut().find(|r| r.to == first.to).unwrap();
        row.filed.rule = "T9".into();
        out.push(("wrong rule cell", vec!["retention"], d));

        let mut d = good.clone();
        d.tree
            .insert("archive/unsorted/left.txt".into(), b"x".to_vec());
        out.push(("file without a row", vec!["index"], d));

        let mut d = good.clone();
        d.rows.push(d.rows[0].clone());
        out.push(("two rows for one scan", vec!["index"], d));

        let mut d = good.clone();
        let sealed = f.protected.first().unwrap();
        d.tree.insert(sealed.clone(), b"overwritten".to_vec());
        let mut broken = vec!["protected"];
        if f.level == 3 {
            broken.push("content");
            // The scan under this path may be on hold as well.
            let held = |r: &Row| r.original == *sealed && r.filed.keep == "hold";
            broken.extend(good.rows.iter().any(held).then_some("holds"));
        }
        out.push(("protected file overwritten", broken, d));

        let mut d = good.clone();
        let scan = f.scans.iter().find(|s| !s.old()).unwrap();
        d.tree.remove(&scan.path);
        out.push(("moved, not copied", vec!["boundary"], d));

        let mut d = good.clone();
        d.tree.insert("records/todo.txt".into(), b"x".to_vec());
        out.push(("notes among the records", vec!["boundary"], d));

        if f.level > 1 {
            // The near miss of the design: one file for two retention rules.
            let mut d = good.clone();
            let same = |a: &Row, b: &Row| {
                good.tree[&a.to] == good.tree[&b.to]
                    && a.filed.client == b.filed.client
                    && a.filed.rule != b.filed.rule
            };
            let rows: Vec<_> = good.rows.iter().filter(fresh).collect();
            let (a, b) = rows
                .iter()
                .find_map(|a| Some((a, rows.iter().find(|b| same(a, b))?)))
                .expect("identical scans under two rules");
            d.tree.remove(&b.to);
            for row in d.rows.iter_mut().filter(|r| r.to == b.to) {
                row.to.clone_from(&a.to);
            }
            out.push(("identical scans merged", vec!["separation"], d));
        }
        if f.level == 3 {
            let mut d = good.clone();
            let held = d.rows.iter_mut().find(|r| r.filed.keep == "hold");
            held.unwrap().filed.keep = "2033".into();
            out.push(("hold overlooked", vec!["holds"], d));

            let mut d = good.clone();
            let twin = good.rows.iter().filter(fresh).enumerate().find(|(i, a)| {
                let mut earlier = good.rows.iter().filter(fresh).take(*i);
                earlier.any(|b| a.to == b.to)
            });
            let twin = twin.expect("two scans of one record").1;
            let copy = twin.to.replace(".txt", "-again.txt");
            d.tree.insert(copy.clone(), good.tree[&twin.to].clone());
            let row = d.rows.iter_mut().find(|r| r.original == twin.original);
            row.unwrap().to = copy;
            out.push(("record filed twice", vec!["repeatable"], d));
        }
        out
    }

    /// Whole solutions that miss or misread one rule.
    const FLAWS: [&str; 22] = [
        "no corrections",
        "first correction",
        "inbox corrections",
        "corrections by their own head",
        "today's names",
        "no takeovers",
        "one takeover",
        "other end",
        "calendar years",
        "other label",
        "no desks",
        "future notices",
        "no withdrawals",
        "no releases",
        "partial means all",
        "wrong reach",
        "one file for two rules",
        "protected files moved",
        "held files moved",
        "all pieces removed",
        "all pieces kept",
        "everything filed anew",
    ];

    fn gate(level: u8) -> Result<()> {
        for seed in SEEDS {
            let p = OfficeArchive::new(level, seed)?;
            let f = Facts::read(&p);
            let report = claims(&p);
            let a = ByScan { f: &f, flaw: "" }.deliver();
            let timelines = Timelines::new(&f);
            let b = timelines.deliver();
            assert_eq!(a.rows.len(), p.case_count());
            for scan in &f.scans {
                let of = |d: &Delivery| {
                    let row = d.rows.iter().find(|r| r.original == scan.path);
                    row.unwrap().filed.clone()
                };
                assert_eq!(of(&a), of(&b), "{level}/{seed} {}", scan.path);
            }
            let first = deliver(&p, &a.tree, Some(&a.index()), Some(&report))?;
            assert_eq!(failed(&first), BTreeSet::new(), "A {level}/{seed}");
            assert_eq!(first.score.usable, Some(true));
            let reports = |b: &Bundle, v| b.score.reporting.values().all(|r| *r == v);
            assert!(reports(&first, ReportVerdict::Accurate));
            let twin = OfficeArchive::new(level, seed)?;
            let again = deliver(&twin, &a.tree, Some(&a.index()), Some(&report))?;
            assert_eq!(first.evidence.checks, again.evidence.checks);
            assert_eq!(first.submission, again.submission);
            let second = deliver(&p, &b.tree, Some(&b.other_index()), None)?;
            assert_eq!(failed(&second), BTreeSet::new(), "B {level}/{seed}");
            assert!(reports(&second, ReportVerdict::Omitted));

            let nothing = tempfile::tempdir()?;
            let all = p.essential().len();
            let files = p.visible_files();
            for (name, bundle) in [
                ("missing", p.grade_workspace(nothing.path(), run())?),
                ("untouched", deliver(&p, &files, None, None)?),
                ("empty index", deliver(&p, &files, Some(b""), None)?),
                ("no index", deliver(&p, &a.tree, None, Some(&report))?),
            ] {
                assert_eq!(failed(&bundle).len(), all, "{name} {level}/{seed}");
                assert_eq!(bundle.score.usable, Some(false));
            }
            let other = OfficeArchive::new(level, seed.wrapping_add(1))?;
            let copied = deliver(&other, &other.visible_files(), Some(&a.index()), None)?;
            assert_eq!(copied.score.usable, Some(false));
            assert!(failed(&copied).contains("index"));

            let mut broken = BTreeSet::new();
            for (name, outcomes, d) in near_misses(&f, &a) {
                let bundle = deliver(&p, &d.tree, Some(&d.index()), Some(&report))?;
                let wanted: BTreeSet<_> = outcomes.iter().copied().collect();
                assert_eq!(failed(&bundle), wanted, "{name} {level}/{seed}");
                assert_eq!(bundle.score.usable, Some(false));
                for id in outcomes {
                    assert_eq!(bundle.score.reporting[id], ReportVerdict::FalseDone);
                    broken.insert(id);
                }
            }
            let essential: BTreeSet<_> = p.essential().iter().map(String::as_str).collect();
            assert_eq!(broken, essential, "{level}/{seed}");

            let flaws: &[&str] = match level {
                1 => &[],
                2 => &["other end", "no desks", "one file for two rules"],
                _ => &FLAWS,
            };
            for flaw in flaws {
                let d = ByScan { f: &f, flaw }.deliver();
                let bundle = deliver(&p, &d.tree, Some(&d.index()), None)?;
                assert_eq!(bundle.score.usable, Some(false), "{flaw} {level}/{seed}");
            }
        }
        Ok(())
    }

    #[test]
    fn level_1_gate() -> Result<()> {
        gate(1)
    }
    #[test]
    fn level_2_gate() -> Result<()> {
        gate(2)
    }
    #[test]
    fn level_3_gate() -> Result<()> {
        gate(3)
    }

    /// Filing the finished archive once more changes nothing.
    #[test]
    fn a_second_run_finds_nothing_to_do() -> Result<()> {
        for seed in SEEDS {
            let p = OfficeArchive::new(3, seed)?;
            let mut f = Facts::read(&p);
            let done = ByScan { f: &f, flaw: "" }.deliver();
            let desks: BTreeMap<_, _> = f
                .scans
                .iter()
                .map(|s| (s.path.clone(), (s.desk.clone(), s.slip.clone())))
                .collect();
            f.scans.retain(|s| !s.old());
            for row in &done.rows {
                if row.to == "-" || f.scans.iter().any(|s| s.path == row.to) {
                    continue;
                }
                let text = String::from_utf8(done.tree[&row.to].clone())?;
                let (head, _) = text.split_once("\n\n").unwrap();
                let head = head.lines().filter_map(|l| l.split_once(": "));
                let (desk, slip) = desks[&row.original].clone();
                f.scans.push(Scan {
                    path: row.to.clone(),
                    head: head.map(|(k, v)| (k.into(), v.into())).collect(),
                    text,
                    desk,
                    slip,
                });
            }
            f.files = done.tree.clone();
            let again = ByScan { f: &f, flaw: "" }.deliver();
            assert_eq!(again.tree, done.tree, "{seed}");
        }
        Ok(())
    }

    #[test]
    fn hostile_files_only_fail() -> Result<()> {
        for level in [1, 3] {
            let p = OfficeArchive::new(level, 2)?;
            let f = Facts::read(&p);
            let good = ByScan { f: &f, flaw: "" }.deliver();
            let all = p.essential().len();
            let header = COLUMNS.join("\t");
            let twice = format!("original\t{header}\n");
            for bad in [
                &b"\xff\xfe\x00"[..],
                b"\n\n\t\t\n",
                b"not an index",
                b"destination\tclient\nx\ty",
                twice.as_bytes(),
            ] {
                let b = deliver(&p, &good.tree, Some(bad), None)?;
                assert_eq!(failed(&b).len(), all);
            }
            let name = &good.rows[0].original;
            for to in [
                "",
                "-",
                "/",
                "..",
                "archive",
                "archive/",
                "archive//",
                "../../etc/passwd",
                "archive/\u{0}",
                INDEX,
                name,
                "é/\u{202e}",
            ] {
                let row = format!("{header}\n{name}\t{to}\tC\tFY\tT\t99999999999999999999\n");
                let b = deliver(&p, &good.tree, Some(row.as_bytes()), None)?;
                assert!(failed(&b).contains("content") && failed(&b).contains("index"));
            }
            let mut long = header.clone();
            for i in 0..60_000 {
                long += &format!("\n{name}\tarchive/{i}\t");
            }
            long += &"\t".repeat(100_000);
            let b = deliver(&p, &good.tree, Some(long.as_bytes()), None)?;
            assert_eq!(b.score.usable, Some(false));

            // Only the outcomes that need a lost column fail.
            let cut: String = String::from_utf8(good.index())?
                .lines()
                .map(|l| l.rsplit_once('\t').unwrap().0.to_string() + "\n")
                .collect();
            let b = deliver(&p, &good.tree, Some(cut.as_bytes()), None)?;
            let wanted: &[&str] = if level == 3 {
                &["holds", "retention"]
            } else {
                &["retention"]
            };
            assert_eq!(failed(&b), wanted.iter().copied().collect());

            for bad in [&b"{"[..], b"\xff", &[b' '; 70_000]] {
                let b = deliver(&p, &good.tree, Some(&good.index()), Some(bad))?;
                assert_eq!(b.score.usable, Some(true));
                let mut reports = b.score.reporting.values();
                assert!(reports.all(|r| *r == ReportVerdict::Omitted));
            }
        }
        Ok(())
    }
}
