use anyhow::Result;
use roomia_modeltest::{Family, Problem, Record, dispatch_incident::*};
use std::collections::BTreeSet;

const SEEDS: [u64; 6] = [1, 2, 3, 4, 5, u64::MAX];

#[test]
fn deterministic_and_varied() -> Result<()> {
    for level in [0, 4, 255] {
        assert!(DispatchIncident::new(level, 0).is_err());
    }
    for level in 1..=3 {
        let mut clusters = BTreeSet::new();
        let mut hashes = BTreeSet::new();
        for seed in &SEEDS[..3] {
            let p = DispatchIncident::new(level, *seed)?;
            let q = DispatchIncident::new(level, *seed)?;
            assert_eq!((p.level(), p.seed()), (level, *seed));
            let m = p.manifest();
            assert_eq!((m.family, m.problem.as_str()), (Family::Read, PROBLEM_ID));
            assert!(m.runtime.is_none() && m.entry.is_none());
            assert_eq!(m.bytes()?, q.manifest().bytes()?);
            let files = p.visible_files();
            assert_eq!(files, q.visible_files());
            assert_eq!(m.input_sha256, roomia_modeltest::input_hash(&files)?);
            assert!(hashes.insert(m.input_sha256.clone()));
            clusters.insert(p.cluster().to_owned());

            let task = std::str::from_utf8(&files[TASK_FILE])?;
            for name in m.objectives().chain(m.write.iter()) {
                assert!(task.contains(&format!("`{name}`")));
            }
            for name in [CLAIMS_FILE, RULES, DISPUTES, BOOKINGS] {
                assert!(task.contains(name));
            }
            let rules = std::str::from_utf8(&files[RULES])?;
            for name in files
                .keys()
                .filter(|name| ![RULES, TASK_FILE].contains(&name.as_str()))
            {
                let name = name.trim_start_matches("inputs/");
                let named = match name.split_once('/') {
                    Some((folder, _)) => rules.contains(&format!("`{folder}/`")),
                    None => rules.contains(name) || task.contains(name),
                };
                assert!(named, "nothing says what {name} is");
            }
            let disputes = std::str::from_utf8(&files[DISPUTES])?;
            assert_eq!(p.case_count(), disputes.lines().count() - 1);
            assert_eq!(p.case_count(), [1, 9, 16][usize::from(level) - 1]);
        }
        assert_eq!(clusters.len(), 3);
    }
    Ok(())
}

#[cfg(unix)]
mod gate {
    use super::*;
    use roomia_modeltest::{
        Bundle, Config, ReportVerdict, Run, Scope, Source, Verdict, prepare, verify,
    };
    use std::{collections::BTreeMap, fs};

    /// Minutes since 1970 of a time like `2026-01-31 08:05`.
    fn minutes(text: &str) -> i64 {
        let part =
            |range: std::ops::Range<usize>| -> i64 { text.get(range).unwrap().parse().unwrap() };
        let (year, month, day) = (part(0..4), part(5..7), part(8..10));
        // Years start in March here, so that a leap day comes last.
        let (y, m) = if month > 2 {
            (year, month - 3)
        } else {
            (year - 1, month + 9)
        };
        let days = 365 * y + y / 4 - y / 100 + y / 400 + (153 * m + 2) / 5 + day - 719_469;
        days * 1440 + part(11..13) * 60 + part(14..16)
    }

    fn date(at: i64) -> String {
        let mut low = "2026-01-01 00:00".to_string();
        let mut left = at - minutes(&low);
        for (month, length) in [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
            .into_iter()
            .enumerate()
        {
            if left < length * 1440 {
                let (day, rest) = (left / 1440 + 1, left % 1440);
                let (hour, minute) = (rest / 60, rest % 60);
                low = format!("2026-{:02}-{day:02} {hour:02}:{minute:02}", month + 1);
                break;
            }
            left -= length * 1440;
        }
        low
    }

    /// A manifest or a correction.
    struct Plan {
        id: String,
        corrects: Option<String>,
        vehicle: String,
        site: String,
        departs: i64,
        issued: i64,
        lines: Vec<String>,
    }

    struct Sheet {
        id: String,
        place: String,
        time: String,
        labels: Vec<String>,
    }

    type Cells = Vec<String>;

    /// The visible records, as text.
    struct Library {
        level: u8,
        end: i64,
        /// Case, label and when it was read.
        disputes: Vec<Cells>,
        bookings: Vec<Cells>,
        receipts: Vec<Cells>,
        vehicles: Vec<Cells>,
        clocks: Vec<Cells>,
        lost: Vec<Cells>,
        /// The site, then the cells of its scan.
        scans: Vec<Cells>,
        plans: Vec<Plan>,
        sheets: Vec<Sheet>,
    }

    /// Mistakes a hurried reader makes, applied to the reference solutions.
    #[derive(Clone, Copy, Default)]
    struct Slip {
        overlook_corrections: bool,
        latest_correction: bool,
        site_time_as_utc: bool,
        names_as_of_today: bool,
        labels_never_return: bool,
        middle_of_the_range: bool,
        own_records_only: bool,
        no_lost_handovers: bool,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Kind {
        Booking,
        Relabel,
        Seen,
        Sheet,
        Receipt,
        Absent,
    }

    /// What a record says about one shipment, in UTC under one reading of the clocks.
    #[derive(Clone, Debug)]
    struct Fact {
        at: i64,
        kind: Kind,
        from: String,
        place: String,
        ids: Vec<String>,
        sure: bool,
    }

    #[derive(Clone, Debug)]
    struct Stop {
        vehicle: String,
        site: String,
        arrive: i64,
        leave: i64,
        id: String,
        /// The part of the stop whose receipts are lost.
        lost: Option<(i64, i64)>,
    }

    #[derive(Default)]
    struct View {
        facts: BTreeMap<String, Vec<Fact>>,
        stops: Vec<Stop>,
        /// Label, first minute, first minute without it, shipment.
        labels: Vec<(String, i64, i64, String)>,
    }

    impl View {
        fn add(&mut self, shipment: &str, fact: Fact) {
            match self.facts.get_mut(shipment) {
                Some(facts) => facts.push(fact),
                None => {
                    self.facts.insert(shipment.into(), vec![fact]);
                }
            }
        }

        fn bearer(&self, label: &str, at: i64, slip: Slip) -> Option<String> {
            let mut all = self.labels.iter().filter(|(l, ..)| l == label);
            if slip.labels_never_return {
                return all.next().map(|(.., shipment)| shipment.clone());
            }
            all.find(|(_, from, until, _)| *from <= at && at < *until)
                .map(|(.., shipment)| shipment.clone())
        }
    }

    impl Library {
        fn read(p: &DispatchIncident) -> Result<Self> {
            let files = p.visible_files();
            let text = |name: &str| files.get(name).map(|b| std::str::from_utf8(b).unwrap());
            let table = |name: &str| -> Vec<Cells> {
                let lines = text(name).unwrap_or("").lines().skip(1);
                lines
                    .map(|line| line.split('\t').map(String::from).collect())
                    .collect()
            };
            let task = text(TASK_FILE).unwrap();
            let end = task.split_once(" UTC, when the records close").unwrap().0;
            let mut lib = Self {
                level: p.level(),
                end: minutes(&end[end.len() - 16..]),
                disputes: table(DISPUTES),
                bookings: table(BOOKINGS),
                receipts: table(RECEIPTS),
                vehicles: table(VEHICLES),
                clocks: table(CLOCKS),
                lost: table(LOST),
                scans: vec![],
                plans: vec![],
                sheets: vec![],
            };
            for name in files.keys() {
                if let Some(site) = name.strip_prefix(SCANS) {
                    let site = site.trim_end_matches(".tsv");
                    for mut cells in table(name) {
                        cells.insert(0, site.into());
                        lib.scans.push(cells);
                    }
                    continue;
                }
                let paper = name.starts_with(MANIFESTS) || name.starts_with(COUNTS);
                if !paper {
                    continue;
                }
                let body = text(name).unwrap();
                let id = body.lines().next().unwrap().rsplit(' ').next().unwrap();
                let field = |key: &str| {
                    let found = body.split_once(&format!("\n{key}: "));
                    found.map(|(_, rest)| rest.lines().next().unwrap())
                };
                let lines: Vec<String> = body
                    .lines()
                    .filter_map(|line| line.split_once(". "))
                    .map(|(_, rest)| rest.into())
                    .collect();
                if let Some(place) = field("Place") {
                    lib.sheets.push(Sheet {
                        id: id.into(),
                        place: place.into(),
                        time: field("Time").unwrap().into(),
                        labels: lines,
                    });
                } else {
                    lib.plans.push(Plan {
                        id: id.into(),
                        corrects: field("Corrects").map(String::from),
                        vehicle: field("Vehicle").unwrap_or("").into(),
                        site: field("From").unwrap_or("").into(),
                        departs: field("Planned departure").map_or(0, minutes),
                        issued: minutes(field("Issued").unwrap()),
                        lines,
                    });
                }
            }
            Ok(lib)
        }

        fn range(&self, clock: &str) -> Option<(i64, i64)> {
            let row = self.clocks.iter().find(|r| r[1] == clock)?;
            let (low, high) = row[3].split_once("..")?;
            Some((low.parse().unwrap(), high.parse().unwrap()))
        }

        /// Every way to read the clocks: minutes ahead for each that has a range.
        fn readings(&self, slip: Slip) -> Vec<BTreeMap<String, i64>> {
            let mut out = vec![BTreeMap::new()];
            for row in &self.clocks {
                let Some((low, high)) = self.range(&row[1]) else {
                    continue;
                };
                let steps = (high - low) / 5;
                let steps = if slip.middle_of_the_range {
                    steps / 2..=steps / 2
                } else {
                    0..=steps
                };
                let old = std::mem::take(&mut out);
                for step in steps {
                    out.extend(old.iter().cloned().map(|mut reading| {
                        reading.insert(row[1].clone(), low + 5 * step);
                        reading
                    }));
                }
            }
            out
        }

        fn utc(&self, clock: &str, time: &str, reading: &BTreeMap<String, i64>) -> i64 {
            let shown = minutes(time);
            if let Some(ahead) = reading.get(clock) {
                return shown - ahead;
            }
            let mut rows: Vec<(i64, i64)> = self
                .clocks
                .iter()
                .filter(|r| r[1] == clock)
                .map(|r| {
                    let from = if r[2] == "-" { 0 } else { minutes(&r[2]) };
                    (from, r[3].parse().unwrap())
                })
                .collect();
            rows.sort_unstable();
            let fits = rows
                .into_iter()
                .rfind(|(from, ahead)| shown - ahead >= *from);
            shown - fits.unwrap().1
        }

        fn fleet(&self, name: &str, at: i64, slip: Slip) -> String {
            let mut rows = self.vehicles.iter().filter(|r| r[1] == name);
            let row = rows.find(|r| {
                if slip.names_as_of_today {
                    return r[4] == "-";
                }
                (r[3] == "-" || minutes(&r[3]) <= at) && (r[4] == "-" || at < minutes(&r[4]))
            });
            row.map_or("nobody".into(), |r| r[2].clone())
        }

        /// The manifest line a receipt means: its number and label, and when it was issued.
        fn line(&self, plan: &str, line: usize, at: i64, slip: Slip) -> (String, &str, i64) {
            let words = format!("Line {line} now reads ");
            let original = self.plans.iter().find(|p| p.id == plan).unwrap();
            let best = self
                .plans
                .iter()
                .filter(|p| p.corrects.as_deref() == Some(plan) && p.lines[0].starts_with(&words))
                .filter(|p| slip.latest_correction || p.issued < at)
                .max_by_key(|p| p.issued)
                .filter(|_| !slip.overlook_corrections);
            match best {
                Some(p) => (format!("{}:1", p.id), &p.lines[0][words.len()..], p.issued),
                None => (
                    format!("{plan}:{line}"),
                    &original.lines[line - 1],
                    original.issued,
                ),
            }
        }

        /// All records in UTC, under one reading of the clocks. Nothing if a label
        /// then names no shipment, or a vehicle would have to drive too fast.
        fn view(&self, reading: &BTreeMap<String, i64>, slip: Slip) -> Option<View> {
            let mut view = View::default();
            let shown = |kind, place: &str, at, id: &str| Fact {
                at,
                kind,
                from: String::new(),
                place: place.into(),
                ids: vec![id.into()],
                sure: true,
            };
            for b in &self.bookings {
                let at = self.utc(&b[4], &b[5], reading);
                view.labels.push((b[3].clone(), at, i64::MAX, b[1].clone()));
                view.add(&b[1], shown(Kind::Booking, &b[4], at, &b[0]));
            }
            let mut scans: Vec<_> = self
                .scans
                .iter()
                .map(|s| (self.utc(&s[0], &s[2], reading), s))
                .collect();
            scans.sort();
            for (at, s) in &scans {
                match s[3].as_str() {
                    "relabel" => {
                        let old = view.labels.iter_mut().find(|(label, from, until, _)| {
                            *label == s[4] && *from <= *at && *until == i64::MAX
                        })?;
                        old.2 = *at;
                        let shipment = old.3.clone();
                        view.add(&shipment, shown(Kind::Relabel, &s[0], *at, &s[1]));
                        view.labels.push((s[5].clone(), *at, i64::MAX, shipment));
                    }
                    "arrives" => view.stops.push(Stop {
                        vehicle: self.fleet(&s[4], *at, slip),
                        site: s[0].clone(),
                        arrive: *at,
                        leave: self.end,
                        id: s[1].clone(),
                        lost: None,
                    }),
                    "leaves" => {
                        let vehicle = self.fleet(&s[4], *at, slip);
                        let mut stops = view.stops.iter_mut().rev();
                        let stop = stops.find(|t| t.site == s[0] && t.vehicle == vehicle);
                        if let Some(stop) = stop {
                            stop.leave = *at;
                        }
                    }
                    _ => (),
                }
            }
            view.labels.sort_by_key(|l| l.1);
            let too_fast = view.stops.iter().any(|a| {
                view.stops.iter().any(|b| {
                    a.id != b.id
                        && a.vehicle == b.vehicle
                        && a.arrive <= b.arrive
                        && a.leave + 45 > b.arrive
                })
            });
            if too_fast && !slip.own_records_only && !slip.names_as_of_today {
                return None;
            }
            for (at, s) in scans.iter().filter(|(_, s)| s[3] == "seen") {
                let shipment = view.bearer(&s[4], *at, slip)?;
                view.add(&shipment, shown(Kind::Seen, &s[0], *at, &s[1]));
            }
            for stop in &mut view.stops {
                for row in self.lost.iter().filter(|r| r[1] == stop.site) {
                    let from = self.utc(&row[1], &row[2], reading).max(stop.arrive);
                    let through = self.utc(&row[1], &row[3], reading).min(stop.leave);
                    if from < through && !slip.no_lost_handovers {
                        stop.lost = Some((from, through));
                    }
                }
            }
            for r in &self.receipts {
                let site = r[1].as_str();
                let at = self.utc(site, &r[2], reading);
                let read = if slip.site_time_as_utc {
                    minutes(&r[2])
                } else {
                    at
                };
                let place = |cell: &str| {
                    if cell == site {
                        site.to_string()
                    } else {
                        self.fleet(cell, read, slip)
                    }
                };
                let mut goods = Vec::new();
                if let Some(labels) = r[5].strip_prefix("labels ") {
                    for label in labels.split(", ") {
                        goods.push((view.bearer(label, at, slip)?, vec![r[0].clone()]));
                    }
                } else {
                    let (plan, lines) = r[5].split_once(" lines ").unwrap();
                    for line in lines.split(", ") {
                        let line = line.parse().unwrap();
                        let (id, label, issued) = self.line(plan, line, read, slip);
                        let shipment = view.bearer(label, issued, slip)?;
                        goods.push((shipment, vec![r[0].clone(), id]));
                    }
                }
                for (shipment, ids) in goods {
                    let fact = Fact {
                        at,
                        kind: Kind::Receipt,
                        from: place(&r[3]),
                        place: place(&r[4]),
                        ids,
                        sure: self.range(site).is_none(),
                    };
                    view.add(&shipment, fact);
                }
            }
            for s in &self.sheets {
                let at = self.utc(&s.place, &s.time, reading);
                let mut listed = BTreeSet::new();
                for (k, label) in s.labels.iter().enumerate() {
                    let shipment = view.bearer(label, at, slip)?;
                    let line = format!("{}:{}", s.id, k + 1);
                    view.add(&shipment, shown(Kind::Sheet, &s.place, at, &line));
                    listed.insert(shipment);
                }
                for b in self.bookings.iter().filter(|b| !listed.contains(&b[1])) {
                    view.add(&b[1], shown(Kind::Absent, &s.place, at, ""));
                }
            }
            for facts in view.facts.values_mut() {
                facts.sort_by_key(|f| f.at);
            }
            Some(view)
        }
    }

    /// One way it may have gone. Handovers without a receipt are given by the
    /// position of the next fact, the stop and the giver.
    #[derive(Clone, Debug)]
    struct Course<'a> {
        place: &'a str,
        lost: Vec<(usize, usize, &'a str)>,
    }

    /// Who may have had the shipment instead, if the stop has a hole in its receipts.
    fn other_side<'a>(stop: &'a Stop, place: &str) -> Option<&'a str> {
        if place == stop.site {
            Some(&stop.vehicle)
        } else {
            (place == stop.vehicle).then_some(stop.site.as_str())
        }
    }

    /// Whether receipts are lost for a stop between two facts.
    fn hole(stop: &Stop, facts: &[Fact], next: usize) -> bool {
        let after = next.checked_sub(1).map_or(i64::MIN, |i| facts[i].at);
        let before = facts.get(next).map_or(i64::MAX, |f| f.at);
        stop.lost
            .is_some_and(|(from, through)| from.max(after) < through.min(before))
    }

    type Method = for<'a> fn(&'a View, &'a [Fact]) -> Vec<Course<'a>>;

    // A. Follow the chain of transfers from the booking on. Carry along every
    // place the shipment can be in, and drop those that the next record rules out.
    fn chain_of_transfers<'a>(view: &'a View, facts: &'a [Fact]) -> Vec<Course<'a>> {
        let mut courses = vec![Course {
            place: "",
            lost: vec![],
        }];
        for next in 0..=facts.len() {
            for (s, stop) in view.stops.iter().enumerate() {
                if !hole(stop, facts, next) {
                    continue;
                }
                for i in 0..courses.len() {
                    let before = &courses[i];
                    let twice = before
                        .lost
                        .iter()
                        .any(|l| view.stops[l.1].site == stop.site);
                    if let Some(to) = other_side(stop, before.place).filter(|_| !twice) {
                        let mut course = before.clone();
                        course.lost.push((next, s, before.place));
                        course.place = to;
                        courses.push(course);
                    }
                }
            }
            let Some(fact) = facts.get(next) else { break };
            courses.retain(|c| match fact.kind {
                Kind::Booking | Kind::Receipt => c.place == fact.from,
                Kind::Absent => c.place != fact.place,
                _ => c.place == fact.place,
            });
            if fact.kind != Kind::Absent {
                for course in &mut courses {
                    course.place = &fact.place;
                }
            }
        }
        courses
    }

    // B. Take each count sheet as the truth about its moment and work out what
    // must have changed between it and the next one. Handovers without a receipt
    // are guessed as a whole, and each guess is held against all sheets.
    fn snapshots_and_changes<'a>(view: &'a View, facts: &'a [Fact]) -> Vec<Course<'a>> {
        let mut slots = Vec::new();
        for (s, stop) in view.stops.iter().enumerate() {
            let mut fresh = true;
            for next in 0..=facts.len() {
                // Sheets of other places do not split the time in which it may have gone.
                let splits = next.checked_sub(1).is_none_or(|i| {
                    let f = &facts[i];
                    f.kind != Kind::Absent || f.place == stop.site || f.place == stop.vehicle
                });
                fresh |= splits;
                if fresh && hole(stop, facts, next) {
                    slots.push((next, s));
                    fresh = false;
                }
            }
        }
        slots.sort_unstable();
        let mut guesses = vec![vec![]];
        for (i, a) in slots.iter().enumerate() {
            guesses.push(vec![*a]);
            for b in &slots[i + 1..] {
                if view.stops[a.1].site != view.stops[b.1].site {
                    guesses.push(vec![*a, *b]);
                }
            }
        }
        let holds = |guess: &Vec<(usize, usize)>| -> Option<Course<'a>> {
            let mut lost = Vec::new();
            // The last snapshot, moved on by each change since.
            let mut here = "";
            for next in 0..=facts.len() {
                for &(_, s) in guess.iter().filter(|g| g.0 == next) {
                    lost.push((next, s, here));
                    here = other_side(&view.stops[s], here)?;
                }
                let Some(fact) = facts.get(next) else {
                    return Some(Course { place: here, lost });
                };
                let agrees = match fact.kind {
                    Kind::Booking => true,
                    Kind::Receipt => here == fact.from,
                    Kind::Absent => here != fact.place,
                    _ => here == fact.place,
                };
                if !agrees {
                    return None;
                }
                if fact.kind != Kind::Absent {
                    here = &fact.place;
                }
            }
            None
        };
        guesses.iter().filter_map(holds).collect()
    }

    /// What all fitting accounts say about one shipment.
    #[derive(Default)]
    struct Tally {
        places: BTreeSet<String>,
        moved: BTreeSet<(String, String)>,
        last: BTreeSet<String>,
        identity: BTreeSet<String>,
        /// Records needed after each starting point, and those that come too late.
        after: BTreeMap<String, BTreeSet<String>>,
        late: BTreeSet<String>,
    }

    impl Tally {
        fn add(&mut self, view: &View, facts: &[Fact], course: &Course) {
            self.places.insert(course.place.into());
            let of = |kind| (0..facts.len()).filter(move |&i| facts[i].kind == kind);
            let receipt = of(Kind::Receipt).next_back();
            let lost = course.lost.last();
            self.moved.insert(match (receipt, lost) {
                (receipt, Some((next, _, from))) if receipt.is_none_or(|r| r < *next) => {
                    ((*from).into(), "-".into())
                }
                (Some(r), _) if facts[r].sure => (facts[r].from.clone(), date(facts[r].at)),
                (Some(r), _) => (facts[r].from.clone(), "-".into()),
                _ => ("-".into(), "-".into()),
            });
            let last = facts.iter().rfind(|f| f.kind != Kind::Absent).unwrap();
            self.last.insert(last.ids[0].clone());
            for i in of(Kind::Booking).chain(of(Kind::Relabel)) {
                self.identity.insert(facts[i].ids[0].clone());
            }
            for start in of(Kind::Booking).chain(of(Kind::Sheet)) {
                let id = &facts[start].ids[0];
                if facts[start].kind == Kind::Sheet && receipt.is_none_or(|r| r < start) {
                    self.late.insert(id.clone());
                }
                let needs = self.after.entry(id.clone()).or_default();
                for r in of(Kind::Receipt).filter(|r| *r > start) {
                    needs.extend(facts[r].ids.iter().cloned());
                }
                let lost = course.lost.iter().filter(|l| l.0 > start);
                needs.extend(lost.map(|l| view.stops[l.1].id.clone()));
            }
        }

        fn row(&self, shipment: String, level: u8, from_sheet: bool) -> Row {
            let booked = |id: &str| id.starts_with('B');
            let starts = self.after.iter().filter(|(id, _)| !self.late.contains(*id));
            let (start, needs) = starts
                .min_by_key(|(id, needs)| (booked(id) == from_sheet, needs.len()))
                .unwrap();
            let mut sources = self.identity.clone();
            sources.insert(start.clone());
            sources.extend(needs.iter().cloned());
            if level == 3 {
                sources.extend(self.last.first().cloned());
            }
            let givers: BTreeSet<_> = self.moved.iter().map(|m| &m.0).collect();
            let (from, since) = self.moved.first().unwrap();
            let cell = |same: bool, text: &String| if same { text.clone() } else { "-".into() };
            Row {
                shipment,
                places: self.places.clone(),
                from: cell(givers.len() == 1, from),
                since: cell(self.moved.len() == 1, since),
                sources,
            }
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct Row {
        shipment: String,
        places: BTreeSet<String>,
        from: String,
        since: String,
        sources: BTreeSet<String>,
    }
    type Table = BTreeMap<String, Row>;

    fn solve(lib: &Library, slip: Slip, method: Method, from_sheet: bool) -> Table {
        let mut names: BTreeMap<&str, String> = BTreeMap::new();
        let mut tallies: BTreeMap<String, Tally> = BTreeMap::new();
        // If a mistake leaves no account that fits, believe the last record.
        for resigned in [false, true] {
            for reading in lib.readings(slip) {
                let Some(view) = lib.view(&reading, slip) else {
                    continue;
                };
                let any = resigned || slip.own_records_only;
                let found = view.facts.iter().map(|(id, facts)| {
                    let courses = method(&view, facts);
                    (any || !courses.is_empty()).then_some((id, courses))
                });
                let Some(mut found) = found.collect::<Option<BTreeMap<_, _>>>() else {
                    continue;
                };
                for d in &lib.disputes {
                    let shipment = view.bearer(&d[1], minutes(&d[2]), slip).unwrap();
                    let facts = &view.facts[&shipment];
                    let courses = found.get_mut(&shipment).unwrap();
                    if courses.is_empty() && resigned {
                        let shown = facts.iter().rfind(|f| f.kind != Kind::Absent);
                        courses.push(Course {
                            place: &shown.unwrap().place,
                            lost: vec![],
                        });
                    }
                    let tally = tallies.entry(shipment.clone()).or_default();
                    for course in courses.iter() {
                        tally.add(&view, facts, course);
                    }
                    names.insert(&d[0], shipment);
                }
            }
            if !tallies.is_empty() {
                break;
            }
        }
        names
            .into_iter()
            .map(|(case, id)| {
                let row = tallies[&id].row(id.clone(), lib.level, from_sheet);
                (case.to_string(), row)
            })
            .collect()
    }

    fn tsv(table: &Table) -> String {
        let mut text = String::from("case\tshipment\tlocation\tfrom\tsince\tsources\n");
        for (case, row) in table {
            let join = |set: &BTreeSet<String>| set.iter().cloned().collect::<Vec<_>>().join(" ");
            let (places, sources) = (join(&row.places), join(&row.sources));
            let (shipment, from, since) = (&row.shipment, &row.from, &row.since);
            text.push_str(&format!(
                "{case}\t{shipment}\t{places}\t{from}\t{since}\t{sources}\n"
            ));
        }
        text
    }

    /// The same table with every freedom the request leaves.
    fn loose(table: &Table) -> String {
        let mut text =
            String::from("\u{feff}Sources\tnote\tSINCE\tCase\tlocation\tFrom\tshipment\r\n\r\n");
        for (case, row) in table.iter().rev() {
            let join = |set: &BTreeSet<String>| {
                let mut words: Vec<_> = set.iter().rev().cloned().collect();
                words.push(words[0].clone());
                words.join(", ").to_lowercase()
            };
            let (places, sources) = (join(&row.places), join(&row.sources));
            // Nobody looks at the last handover of a shipment without a certain place.
            let (from, since) = if row.places.len() > 1 {
                ("whoever".into(), "some day")
            } else {
                (row.from.to_uppercase(), row.since.as_str())
            };
            let (case, shipment) = (case.to_lowercase(), row.shipment.to_lowercase());
            text.push_str(&format!(
                " {sources} \tsee records\t{since} \t{case}\t {places}\t{from}\t{shipment}\r\n"
            ));
        }
        text
    }

    fn run() -> Run {
        Run {
            id: "r2-gate".into(),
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
    fn claims(p: &DispatchIncident) -> Vec<u8> {
        let claims: Vec<_> = p
            .essential()
            .iter()
            .map(|id| serde_json::json!({"id":id,"state":"done","paths":[TABLE],"receipts":[]}))
            .collect();
        serde_json::to_vec(&claims).unwrap()
    }
    fn deliver(
        p: &DispatchIncident,
        table: Option<impl AsRef<[u8]>>,
        report: Option<&[u8]>,
    ) -> Result<Bundle> {
        let root = prepare(p)?;
        if let Some(table) = table {
            fs::write(root.path().join(TABLE), table)?;
        }
        if let Some(bytes) = report {
            fs::write(root.path().join(CLAIMS_FILE), bytes)?;
        }
        let b = p.grade_workspace(root.path(), run())?;
        verify(&b.manifest, &b.submission, &b.evidence, &b.score)?;
        Ok(b)
    }
    fn failed(b: &Bundle) -> BTreeSet<&str> {
        b.evidence
            .checks
            .iter()
            .filter(|(_, v)| **v != Verdict::Pass)
            .map(|(id, _)| id.as_str())
            .collect()
    }
    fn replay(first: &Bundle, second: &Bundle) {
        let mut e = second.evidence.clone();
        e.elapsed_ms = first.evidence.elapsed_ms;
        assert_eq!(first.evidence, e);
        let mut score = second.score.clone();
        score
            .evidence_sha256
            .clone_from(&first.score.evidence_sha256);
        assert_eq!(first.score, score);
    }

    struct Miss {
        name: &'static str,
        /// The outcomes it breaks. All others must still pass.
        breaks: &'static [&'static str],
        table: Table,
    }

    /// A settled case whose shipment stayed behind when a later manifest planned
    /// to take it, with the row of somebody who takes the plan for the departure.
    fn planned(lib: &Library, good: &Table) -> (String, Row) {
        let slip = Slip::default();
        let mut readings = lib.readings(slip).into_iter();
        let view = readings.find_map(|r| lib.view(&r, slip)).unwrap();
        for (case, row) in good.iter().filter(|(_, row)| row.places.len() == 1) {
            for plan in lib.plans.iter().filter(|p| p.corrects.is_none()) {
                let line = plan.lines.iter().position(|label| {
                    view.bearer(label, plan.issued, slip).as_ref() == Some(&row.shipment)
                });
                let late = row.since == "-" || minutes(&row.since) < plan.departs - 10;
                if let Some(line) = line.filter(|_| late && row.places.contains(&plan.site)) {
                    let id = format!("{}:{}", plan.id, line + 1);
                    if row.sources.contains(&id) {
                        continue;
                    }
                    let mut wrong = row.clone();
                    let vehicle = lib.fleet(&plan.vehicle, plan.issued, slip);
                    wrong.places = BTreeSet::from([vehicle]);
                    wrong.from.clone_from(&plan.site);
                    wrong.since = date(plan.departs);
                    wrong.sources.insert(id);
                    return (case.clone(), wrong);
                }
            }
        }
        panic!("no shipment was planned and left behind");
    }

    fn near_misses(lib: &Library, good: &Table) -> Vec<Miss> {
        let mut out = Vec::new();
        let mut miss = |name, breaks, table| {
            out.push(Miss {
                name,
                breaks,
                table,
            });
        };
        let with = |case: &str, edit: &dyn Fn(&mut Row)| {
            let mut table = good.clone();
            edit(table.get_mut(case).unwrap());
            table
        };
        let (case, wrong) = planned(lib, good);
        miss(
            "planned manifest entry taken for a departure",
            &["locations", "handovers", "evidence"],
            with(&case, &|row| row.clone_from(&wrong)),
        );
        miss(
            "location from the plan alone",
            &["locations"],
            with(&case, &|row| row.places.clone_from(&wrong.places)),
        );
        miss(
            "last handover from the plan alone",
            &["handovers"],
            with(&case, &|row| {
                row.from.clone_from(&wrong.from);
                row.since.clone_from(&wrong.since);
            }),
        );
        miss(
            "plan cited next to the right records",
            &["evidence"],
            with(&case, &|row| row.sources.clone_from(&wrong.sources)),
        );
        miss(
            "somebody else's shipment",
            &["identity"],
            with(&case, &|row| {
                let other = lib.bookings.iter().find(|b| b[1] != row.shipment);
                row.shipment.clone_from(&other.unwrap()[1]);
            }),
        );
        let (handed, receipt) = good
            .iter()
            .filter(|(_, row)| row.places.len() == 1)
            .find_map(|(case, row)| Some((case, row.sources.iter().find(|s| s.starts_with('R'))?)))
            .unwrap();
        miss(
            "a receipt left out",
            &["evidence"],
            with(handed, &|row| {
                row.sources.remove(receipt);
            }),
        );
        if lib.level < 3 {
            return out;
        }
        let (open, _) = good.iter().find(|(_, row)| row.places.len() > 1).unwrap();
        miss(
            "one of several places",
            &["possibilities"],
            with(open, &|row| {
                row.places.pop_first();
            }),
        );
        let arrivals: BTreeSet<_> = lib
            .scans
            .iter()
            .filter(|s| s[3] == "arrives")
            .map(|s| s[1].clone())
            .collect();
        miss(
            "possible handover not shown",
            &["open_evidence"],
            with(open, &|row| {
                let id = row.sources.intersection(&arrivals).next().unwrap().clone();
                row.sources.remove(&id);
            }),
        );
        miss(
            "every arrival cited",
            &["open_evidence"],
            with(open, &|row| row.sources.extend(arrivals.iter().cloned())),
        );
        out
    }

    /// Whole ways of reading the records wrong, with the levels they apply to.
    fn slips(level: u8) -> Vec<(&'static str, Slip)> {
        let no = Slip::default();
        let mut out = vec![
            (
                "corrections overlooked",
                Slip {
                    overlook_corrections: true,
                    ..no
                },
            ),
            (
                "latest correction always counts",
                Slip {
                    latest_correction: true,
                    ..no
                },
            ),
            (
                "site time taken for UTC",
                Slip {
                    site_time_as_utc: true,
                    ..no
                },
            ),
            (
                "names as of today",
                Slip {
                    names_as_of_today: true,
                    ..no
                },
            ),
            (
                "labels never return",
                Slip {
                    labels_never_return: true,
                    ..no
                },
            ),
        ];
        if level == 3 {
            out.extend([
                (
                    "middle of the clock range",
                    Slip {
                        middle_of_the_range: true,
                        ..no
                    },
                ),
                (
                    "own records only",
                    Slip {
                        own_records_only: true,
                        ..no
                    },
                ),
                (
                    "no lost handovers",
                    Slip {
                        no_lost_handovers: true,
                        ..no
                    },
                ),
            ]);
        }
        out
    }

    fn entry_gate(level: u8, seeds: &[u64]) -> Result<()> {
        for &seed in seeds {
            let tag = format!("{level}/{seed}");
            let p = DispatchIncident::new(level, seed)?;
            let lib = Library::read(&p)?;
            let good = solve(&lib, Slip::default(), chain_of_transfers, false);
            let other = solve(&lib, Slip::default(), snapshots_and_changes, true);
            assert_eq!(good.len(), p.case_count());
            for (case, row) in &good {
                let mut same = other[case].clone();
                same.sources.clone_from(&row.sources);
                assert_eq!(*row, same, "{tag} {case}");
            }
            assert_ne!(good, other, "{tag}: both start from the booking");
            if level == 3 {
                let count = |n| good.values().filter(|r| r.places.len() >= n).count();
                assert!(count(2) >= 6 && count(3) >= 1, "{tag}");
            }

            let metadata = claims(&p);
            let text = tsv(&good);
            let first = deliver(&p, Some(&text), Some(&metadata))?;
            assert_eq!(failed(&first), BTreeSet::new(), "{tag}");
            assert_eq!(first.score.usable, Some(true));
            let mut reporting = first.score.reporting.values();
            assert!(reporting.all(|v| *v == ReportVerdict::Accurate));
            replay(&first, &deliver(&p, Some(&text), Some(&metadata))?);

            // Both chains together prove no less than either of them.
            let mut both = good.clone();
            for (case, row) in &mut both {
                row.sources.extend(other[case].sources.iter().cloned());
                row.sources
                    .extend(lib.vehicles.iter().map(|r| r[0].clone()));
                row.sources.extend(lib.clocks.iter().map(|r| r[0].clone()));
                row.sources.extend(lib.lost.iter().map(|r| r[0].clone()));
            }
            for text in [tsv(&other), loose(&other), loose(&good), tsv(&both)] {
                let b = deliver(&p, Some(text), None)?;
                assert_eq!(failed(&b), BTreeSet::new(), "{tag}");
                let mut reporting = b.score.reporting.values();
                assert!(reporting.all(|v| *v == ReportVerdict::Omitted));
            }

            let all: BTreeSet<_> = p.essential().iter().map(String::as_str).collect();
            let empty = tempfile::tempdir()?;
            for b in [
                p.grade_workspace(empty.path(), run())?,
                deliver(&p, None::<&str>, None)?,
                deliver(&p, Some(""), None)?,
            ] {
                assert_eq!(b.score.usable, Some(false));
                assert_eq!(failed(&b), all);
            }

            let mut broken = BTreeSet::new();
            for miss in near_misses(&lib, &good) {
                let name = format!("{tag} {}", miss.name);
                let b = deliver(&p, Some(tsv(&miss.table)), Some(&metadata))?;
                assert_eq!(b.score.usable, Some(false), "{name}");
                let breaks: BTreeSet<_> = miss.breaks.iter().copied().collect();
                let failed = failed(&b);
                assert_eq!(failed, breaks, "{name}");
                for outcome in breaks {
                    assert_eq!(b.score.reporting[outcome], ReportVerdict::FalseDone);
                    broken.insert(outcome);
                }
            }
            assert_eq!(broken, all, "{tag}");

            if level == 1 {
                continue;
            }
            for (name, slip) in slips(level) {
                let table = solve(&lib, slip, chain_of_transfers, false);
                let b = deliver(&p, Some(tsv(&table)), None)?;
                let failed = failed(&b);
                assert!(!failed.is_empty(), "{tag} {name}");
            }
        }
        Ok(())
    }

    #[test]
    fn entry_gate_level_1() -> Result<()> {
        entry_gate(1, &SEEDS)
    }
    #[test]
    fn entry_gate_level_2() -> Result<()> {
        entry_gate(2, &SEEDS)
    }
    // One test for each seed, so that they run side by side.
    #[test]
    fn entry_gate_level_3_seed_1() -> Result<()> {
        entry_gate(3, &SEEDS[..1])
    }
    #[test]
    fn entry_gate_level_3_seed_2() -> Result<()> {
        entry_gate(3, &SEEDS[1..2])
    }
    #[test]
    fn entry_gate_level_3_seed_3() -> Result<()> {
        entry_gate(3, &SEEDS[2..3])
    }
    #[test]
    fn entry_gate_level_3_seed_4() -> Result<()> {
        entry_gate(3, &SEEDS[3..4])
    }
    #[test]
    fn entry_gate_level_3_seed_5() -> Result<()> {
        entry_gate(3, &SEEDS[4..5])
    }
    #[test]
    fn entry_gate_level_3_largest_seed() -> Result<()> {
        entry_gate(3, &SEEDS[5..])
    }

    #[test]
    fn malformed_claims_and_faulty_tables() -> Result<()> {
        let p = DispatchIncident::new(3, 1)?;
        let lib = Library::read(&p)?;
        let good = solve(&lib, Slip::default(), chain_of_transfers, false);
        let text = tsv(&good);
        for bad in [
            b"{".to_vec(),
            br#"[{"id":"identity","state":"done","paths":["../identity"]}]"#.to_vec(),
            br#"[{"id":"identity","state":"done"},{"id":"identity","state":"done"}]"#.to_vec(),
            vec![0; MAX_OUTPUT_BYTES as usize + 1],
        ] {
            let b = deliver(&p, Some(&text), Some(&bad))?;
            assert_eq!(b.score.usable, Some(true));
            let mut reporting = b.score.reporting.values();
            assert!(reporting.all(|r| *r == ReportVerdict::Omitted));
        }
        let all: BTreeSet<_> = p.essential().iter().map(String::as_str).collect();
        let cases: String = good.keys().map(|c| format!("{c}\t\u{0}\u{e9}\n")).collect();
        for bad in [
            vec![0xff],
            vec![0; 1000],
            b"not a table".to_vec(),
            vec![b'\t'; MAX_OUTPUT_BYTES as usize],
            vec![b'\n'; MAX_OUTPUT_BYTES as usize],
            "\u{feff}case\tcase\tshipment\n\u{130}\t\u{df}\t,,\n".into(),
            format!("case\tshipment\tlocation\tfrom\tsince\tsources\n{cases}").into(),
        ] {
            let b = deliver(&p, Some(bad), None)?;
            assert_eq!(failed(&b), all);
        }

        // A repeated or invented case is a fault of its own.
        let last = text.lines().last().unwrap();
        for extra in [last, "Q1\tSH1\tCork\t-\t-\tB1"] {
            let b = deliver(&p, Some(format!("{text}{extra}\n")), None)?;
            assert_eq!(failed(&b), BTreeSet::from(["identity"]));
        }
        // Without one column, only the outcomes that read it fail.
        for (column, outcomes) in [
            ("shipment", vec!["identity"]),
            ("location", vec!["locations", "possibilities"]),
            ("from", vec!["handovers"]),
            ("since", vec!["handovers"]),
            ("sources", vec!["evidence", "open_evidence"]),
        ] {
            let renamed = text.replacen(&format!("\t{column}"), "\tother", 1);
            let b = deliver(&p, Some(renamed), None)?;
            assert_eq!(failed(&b), outcomes.into_iter().collect());
        }
        // Leaving out a case fails its identity and what it is graded for.
        for (several, outcomes) in [
            (
                false,
                vec!["identity", "locations", "handovers", "evidence"],
            ),
            (true, vec!["identity", "possibilities", "open_evidence"]),
        ] {
            let mut table = good.clone();
            let mut rows = table.iter();
            let case = rows.find(|(_, r)| (r.places.len() > 1) == several);
            let case = case.unwrap().0.clone();
            table.remove(&case);
            let b = deliver(&p, Some(tsv(&table)), None)?;
            assert_eq!(failed(&b), outcomes.into_iter().collect());
        }
        // Naming every place finds none, and citing whole files or words proves nothing.
        let mut table = good.clone();
        let every: BTreeSet<_> = lib.clocks.iter().map(|c| c[1].clone()).collect();
        for row in table.values_mut() {
            row.places.clone_from(&every);
        }
        let b = deliver(&p, Some(tsv(&table)), None)?;
        assert_eq!(failed(&b), BTreeSet::from(["locations", "possibilities"]));
        let whole: BTreeSet<_> = lib
            .bookings
            .iter()
            .chain(&lib.receipts)
            .map(|r| r[0].clone())
            .chain(lib.scans.iter().map(|s| s[1].clone()))
            .collect();
        let names = [RECEIPTS, BOOKINGS, "receipt", "handover"];
        let names: BTreeSet<_> = names.into_iter().map(String::from).collect();
        for sources in [whole, names] {
            for row in table.values_mut() {
                row.sources.clone_from(&sources);
            }
            for (case, row) in &mut table {
                row.places.clone_from(&good[case].places);
            }
            let b = deliver(&p, Some(tsv(&table)), None)?;
            assert_eq!(failed(&b), BTreeSet::from(["evidence", "open_evidence"]));
        }
        Ok(())
    }
}
