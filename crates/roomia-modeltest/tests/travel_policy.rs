use anyhow::Result;
use roomia_modeltest::{Family, Problem, Record, travel_policy::*};
use std::collections::BTreeSet;

const SEEDS: [u64; 6] = [1, 2, 3, 4, 5, u64::MAX];

#[test]
fn deterministic_and_varied() -> Result<()> {
    for level in [0, 4, 255] {
        assert!(TravelPolicy::new(level, 0).is_err());
    }
    for level in 1..=3 {
        let mut clusters = BTreeSet::new();
        let mut hashes = BTreeSet::new();
        for seed in SEEDS {
            let p = TravelPolicy::new(level, seed)?;
            let q = TravelPolicy::new(level, seed)?;
            assert_eq!((p.level(), p.seed()), (level, seed));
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
                assert!(task.contains(name));
            }
            for name in [CLAIMS_FILE, RULES, TRIPS, LIBRARY] {
                assert!(task.contains(name));
            }
            let trips = std::str::from_utf8(&files[TRIPS])?;
            assert_eq!(p.case_count(), trips.lines().count() - 1);
            if level == 3 {
                assert!(p.case_count() > 60);
            }
            // No paper says which of them is out of date or in dispute.
            for (name, bytes) in files.iter().filter(|(name, _)| name.starts_with(LIBRARY)) {
                let text = std::str::from_utf8(bytes)?.to_lowercase();
                for hint in ["supersede", "conflict", "missing", "obsolete", "expired"] {
                    assert!(!text.contains(hint), "{name} says {hint}");
                }
            }
        }
        assert!(clusters.len() >= 3);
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

    /// The text after `key`, if the body has it.
    fn after<'a>(body: &'a str, key: &str) -> Option<&'a str> {
        body.split_once(key).map(|(_, rest)| rest)
    }
    fn number(text: &str) -> i64 {
        let digits: String = text.chars().take_while(char::is_ascii_digit).collect();
        digits.parse().unwrap()
    }

    #[derive(Clone, Debug)]
    enum Figure {
        Set(i64),
        Add(i64),
        Card(String),
    }

    /// A clause as read from its paper, with the body in lower case.
    #[derive(Debug)]
    struct Clause {
        id: String,
        class: String,
        office: String,
        heading: String,
        body: String,
    }
    impl Clause {
        fn decision(&self) -> Option<&'static str> {
            [
                ("is allowed", "allowed"),
                ("needs approval", "approval"),
                ("is refused", "refused"),
            ]
            .into_iter()
            .find(|(words, _)| self.body.contains(words))
            .map(|(_, decision)| decision)
        }
        fn figure(&self) -> Option<Figure> {
            if let Some(rest) = after(&self.body, "rate card ") {
                return Some(Figure::Card(rest[..5].to_uppercase()));
            }
            let find = |key| after(&self.body, key).map(number);
            find("up to eur ")
                .or_else(|| find("becomes eur "))
                .map(Figure::Set)
                .or_else(|| find("rises by eur ").map(Figure::Add))
                .or_else(|| find("falls by eur ").map(|n| Figure::Add(-n)))
        }
        fn team(&self) -> Option<&str> {
            let (before, _) = self.body.split_once(" team only")?;
            Some(before.rsplit_once(", ").unwrap().1)
        }
        fn by_booking(&self) -> bool {
            self.body.contains("trips booked from ")
        }
        fn from(&self) -> &str {
            let rest = after(&self.body, "trips booked from ");
            &rest
                .or_else(|| after(&self.body, "trips departing from "))
                .unwrap()[..10]
        }
        fn through(&self) -> Option<&str> {
            after(&self.body, " through ").map(|rest| &rest[..10])
        }
        fn on(&self, day: &str) -> bool {
            self.from() <= day && self.through().is_none_or(|last| day <= last)
        }
    }

    #[derive(Clone, Debug)]
    struct Trip {
        id: String,
        office: String,
        team: String,
        slot: String,
        booked: Option<String>,
        departs: String,
    }

    struct Library {
        clauses: Vec<Clause>,
        /// Class, paper number and head of each paper.
        heads: Vec<(String, String, String)>,
        regions: BTreeMap<String, String>,
        /// Office, new region, first day.
        transfer: Option<(String, String, String)>,
        /// Clause withdrawn, first day, class and office of the paper that says so.
        withdrawn: Vec<(String, String, String, String)>,
        carried: String,
        trips: Vec<Trip>,
    }

    impl Library {
        fn read(p: &TravelPolicy) -> Result<Self> {
            let files = p.visible_files();
            let mut lib = Self {
                clauses: vec![],
                heads: vec![],
                regions: BTreeMap::new(),
                transfer: None,
                withdrawn: vec![],
                carried: String::new(),
                trips: vec![],
            };
            for (_, bytes) in files.iter().filter(|(name, _)| name.starts_with(LIBRARY)) {
                let text = std::str::from_utf8(bytes)?;
                let mut parts = text.split("\n## ");
                let head = parts.next().unwrap();
                let field = |key: &str| {
                    let found = after(head, &format!("\n{key}: "));
                    found.map_or("", |rest| rest.lines().next().unwrap())
                };
                let (paper, class) = (field("Paper"), field("Class"));
                lib.heads.push((class.into(), paper.into(), head.into()));
                for part in parts {
                    let (title, body) = part.split_once('\n').unwrap();
                    let (index, heading) = title.split_once(". ").unwrap();
                    lib.clauses.push(Clause {
                        id: format!("{paper}:{index}"),
                        class: class.into(),
                        office: field("Office").to_lowercase(),
                        heading: heading.into(),
                        body: body.trim().to_lowercase(),
                    });
                }
            }
            for c in &lib.clauses {
                match c.heading.as_str() {
                    "Regions" => {
                        for line in c.body.lines() {
                            let (region, offices) = line[2..].split_once(" region: ").unwrap();
                            for office in offices.split(", ") {
                                lib.regions.insert(office.into(), region.into());
                            }
                        }
                    }
                    "Transfers" => {
                        let office = after(&c.body, "the ").unwrap();
                        let region = after(&c.body, "belongs to the ").unwrap();
                        let word = |s: &str| s.split(' ').next().unwrap().to_string();
                        let day = c.body.rsplit_once("from ").unwrap().1;
                        lib.transfer = Some((word(office), word(region), day[..10].into()));
                    }
                    "Carried forward" => lib.carried = c.body.to_uppercase(),
                    _ => (),
                }
                if let Some((target, rest)) = c.body.split_once(" is withdrawn ") {
                    let day = after(rest, "from ").unwrap()[..10].to_string();
                    let (class, office) = (c.class.clone(), c.office.clone());
                    lib.withdrawn
                        .push((target.to_uppercase(), day, class, office));
                }
            }
            let trips = std::str::from_utf8(&files[TRIPS])?;
            for line in trips.lines().skip(1) {
                let cells: Vec<_> = line.split('\t').collect();
                lib.trips.push(Trip {
                    id: cells[0].into(),
                    office: cells[2].to_lowercase(),
                    team: cells[3].into(),
                    slot: format!("{} ({})", cells[4], cells[5]),
                    booked: (cells[6] != "?").then(|| cells[6].into()),
                    departs: cells[7].into(),
                });
            }
            Ok(lib)
        }

        /// Handbook editions by first day.
        fn editions(&self) -> BTreeMap<String, &str> {
            self.heads
                .iter()
                .filter(|(class, ..)| class == "handbook")
                .map(|(_, paper, head)| {
                    let from = after(head, "In force: from ").unwrap();
                    (from[..10].to_string(), paper.as_str())
                })
                .collect()
        }

        fn clause(&self, paper: &str, heading: &str) -> Option<&Clause> {
            self.clauses.iter().find(|c| {
                c.heading == heading && c.id.split_once(':').is_some_and(|(p, _)| p == paper)
            })
        }

        /// The clause of the edition in force on the day of departure.
        fn handbook(&self, trip: &Trip) -> &Clause {
            let editions = self.editions();
            let (_, paper) = editions.range(..=trip.departs.clone()).last().unwrap();
            self.clause(paper, &trip.slot).unwrap()
        }

        /// Office and team fit.
        fn covers(&self, c: &Clause, trip: &Trip) -> bool {
            let region = match &self.transfer {
                Some((office, region, day)) if *office == trip.office && *day <= trip.departs => {
                    region
                }
                _ => &self.regions[&trip.office],
            };
            let place = c.body.contains("every office")
                || c.body.contains(&format!("the {} office", trip.office))
                || c.body.contains(&format!("in the {region} region"));
            place && c.team().is_none_or(|team| team == trip.team)
        }

        fn card_line(&self, card: &str, trip: &Trip) -> Option<(&str, i64)> {
            let line = self.clauses.iter().find(|c| {
                c.class == "rate card"
                    && c.id.starts_with(card)
                    && c.heading.to_lowercase() == trip.office
            })?;
            Some((&line.id, number(after(&line.body, "eur ")?)))
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct Row {
        decision: String,
        limit: Option<i64>,
        sources: BTreeSet<String>,
    }
    type Table = BTreeMap<String, Row>;

    fn open(decision: &str, sources: impl IntoIterator<Item = String>) -> Row {
        Row {
            decision: decision.into(),
            limit: None,
            sources: sources.into_iter().collect(),
        }
    }

    /// Mistakes a hurried reader makes, applied to the reference solution.
    #[derive(Clone, Copy, Default)]
    struct Slip {
        general_rule_only: bool,
        overlook_withdrawals: bool,
        believe_every_withdrawal: bool,
        latest_wins: bool,
        booked_on_departure: bool,
        keep_limit_without_card: bool,
    }

    // A. Per trip, start from the handbook clause in force and apply the original
    // amendments and notices. A blank booking date is settled from the edges of
    // each window: a clause that counts bookings turns on it once its first day
    // is not after departure, since the trip may always have been booked earlier.
    fn from_originals(lib: &Library, trip: &Trip, slip: Slip) -> Row {
        let base = lib.handbook(trip);
        let varies = base.body.contains("offices may vary");
        let mut steps: [Vec<&Clause>; 2] = [vec![], vec![]];
        for c in lib.clauses.iter().filter(|c| c.heading == trip.slot) {
            let step = match c.class.as_str() {
                "amendment" => {
                    let target = after(&c.body, "amends ").unwrap().trim_end_matches('.');
                    let named = lib.carried.split([' ', ',', '.']).any(|word| {
                        word == c.id && trip.departs >= *lib.editions().keys().last().unwrap()
                    });
                    if target.to_uppercase() != base.id && !named {
                        continue;
                    }
                    0
                }
                "notice" if varies => 1,
                _ => continue,
            };
            let gone = lib.withdrawn.iter().any(|(target, day, class, office)| {
                *target == c.id
                    && *day <= trip.departs
                    && (slip.believe_every_withdrawal
                        || class == "amendment"
                        || (c.class == "notice" && *office == c.office))
            });
            if lib.covers(c, trip) && (!gone || slip.overlook_withdrawals) {
                steps[step].push(c);
            }
        }
        if slip.general_rule_only {
            steps = [vec![], vec![]];
        }
        let booked = if slip.booked_on_departure {
            trip.booked.as_ref().or(Some(&trip.departs))
        } else {
            trip.booked.as_ref()
        };
        if booked.is_none() {
            let turning = steps
                .iter()
                .flatten()
                .filter(|c| c.by_booking() && c.from() <= trip.departs.as_str());
            let turning: Vec<_> = turning.map(|c| c.id.clone()).collect();
            if !turning.is_empty() {
                return open("missing", turning);
            }
        }
        for step in &mut steps {
            step.retain(|c| match (c.by_booking(), booked) {
                (true, Some(day)) => c.on(day),
                (true, None) => false,
                _ => c.on(&trip.departs),
            });
            if step.iter().any(|c| c.team().is_some()) {
                step.retain(|c| c.team().is_some());
            }
            if slip.latest_wins {
                step.sort_by_key(|c| c.from().to_string());
                step.drain(..step.len().saturating_sub(1));
            }
        }
        let mut ends = Vec::new();
        for i in 0..steps[0].len().max(1) {
            for j in 0..steps[1].len().max(1) {
                let path = [Some(&base), steps[0].get(i), steps[1].get(j)];
                let (mut decision, mut decided) = ("", "");
                let mut limit = None;
                let mut limited: Vec<&str> = vec![];
                let mut lacking = false;
                for c in path.into_iter().flatten() {
                    if let Some(word) = c.decision() {
                        (decision, decided) = (word, c.id.as_str());
                    }
                    match c.figure() {
                        Some(Figure::Set(n)) => {
                            (limit, limited, lacking) = (Some(n), vec![c.id.as_str()], false);
                        }
                        Some(Figure::Add(n)) => {
                            limit = limit.map(|before| before + n);
                            limited.push(&c.id);
                        }
                        Some(Figure::Card(card)) => match lib.card_line(&card, trip) {
                            Some((line, n)) => {
                                (limit, limited, lacking) = (Some(n), vec![&c.id, line], false);
                            }
                            None if slip.keep_limit_without_card => (),
                            None => (limit, limited, lacking) = (None, vec![c.id.as_str()], true),
                        },
                        None => (),
                    }
                }
                if decision == "refused" {
                    (limit, limited, lacking) = (None, vec![], false);
                }
                if lacking {
                    return open("missing", [limited[0].to_string()]);
                }
                limited.extend([base.id.as_str(), decided]);
                ends.push(Row {
                    decision: decision.into(),
                    limit,
                    sources: limited.into_iter().map(String::from).collect(),
                });
            }
        }
        if ends
            .iter()
            .any(|end| (&end.decision, end.limit) != (&ends[0].decision, ends[0].limit))
        {
            let tied = steps.iter().find(|step| step.len() > 1).unwrap();
            return open("conflict", tied.iter().map(|c| c.id.clone()));
        }
        ends.swap_remove(0)
    }

    // B. Start from the consolidated text and its schedule wherever one covers
    // the trip. Try every booking day on which anything could differ, and carry
    // the whole set of possible results through the steps. Cite all that reaches.
    fn from_consolidated(lib: &Library, trip: &Trip) -> Row {
        let mut covering = lib.heads.iter().filter(|(class, _, head)| {
            class == "consolidated text" && {
                let days = after(head, "departures from ").unwrap();
                let last = after(days, " through ").map(|rest| &rest[..10]);
                &days[..10] <= trip.departs.as_str()
                    && last.is_none_or(|last| trip.departs.as_str() <= last)
            }
        });
        let restated =
            covering.find_map(|(_, paper, _)| Some((paper, lib.clause(paper, &trip.slot)?)));
        let base = restated.map_or_else(|| lib.handbook(trip), |(_, clause)| clause);
        let current = lib.editions().into_values().next_back();
        let schedule = format!("Schedule: {}", trip.slot);
        let first_step = |c: &Clause| match restated {
            Some((paper, _)) => c.heading == schedule && c.id.starts_with(paper.as_str()),
            None => {
                let whole = base.id.split(':').next();
                c.class == "amendment"
                    && c.heading == trip.slot
                    && (c.body.ends_with(&format!("{}.", base.id.to_lowercase()))
                        || (whole == current
                            && lib.carried.split([' ', ',', '.']).any(|w| w == c.id)))
            }
        };
        let second_step = |c: &Clause| {
            c.class == "notice"
                && c.heading == trip.slot
                && !base.body.contains("offices may not vary")
        };
        let stands = |c: &Clause| {
            lib.withdrawn.iter().all(|(target, day, class, office)| {
                let powerless = class == "notice" && (c.class != "notice" || *office != c.office);
                *target != c.id || powerless || trip.departs < *day
            })
        };
        let relevant: Vec<_> = lib
            .clauses
            .iter()
            .filter(|c| (first_step(c) || second_step(c)) && lib.covers(c, trip) && stands(c))
            .collect();

        // `~` sorts after any digit, so `day~` stands for the days just after `day`.
        let mut days: BTreeSet<String> = BTreeSet::from(["0".into(), trip.departs.clone()]);
        for c in &relevant {
            for day in [Some(c.from()), c.through()].into_iter().flatten() {
                days.extend([day.to_string(), format!("{day}~")]);
            }
        }
        days.retain(|day| *day <= trip.departs);
        if let Some(day) = &trip.booked {
            days = BTreeSet::from([day.clone()]);
        }
        let reached: BTreeSet<Vec<usize>> = days
            .iter()
            .map(|booked| {
                (0..relevant.len())
                    .filter(|&i| {
                        let c = relevant[i];
                        c.on(if c.by_booking() {
                            booked
                        } else {
                            &trip.departs
                        })
                    })
                    .collect()
            })
            .collect();
        if reached.len() > 1 {
            let always = |i: &usize| reached.iter().all(|set| set.contains(i));
            let turning = reached.iter().flatten().filter(|i| !always(i));
            return open("missing", turning.map(|&i| relevant[i].id.clone()));
        }
        let live: Vec<_> = reached.iter().flatten().map(|&i| relevant[i]).collect();

        // Decision, limit, and the clause whose card we lack.
        type Result<'a> = (&'a str, Option<i64>, Option<&'a str>);
        let mut sources: BTreeSet<String> = live.iter().map(|c| c.id.clone()).collect();
        sources.insert(base.id.clone());
        let mut results: BTreeSet<Result> = BTreeSet::from([("", None, None)]);
        let mut ties = Vec::new();
        for step in 0..3 {
            let mut group: Vec<&Clause> = match step {
                0 => vec![base],
                1 => live.iter().copied().filter(|c| first_step(c)).collect(),
                _ => live.iter().copied().filter(|c| second_step(c)).collect(),
            };
            if group.iter().any(|c| c.team().is_some()) {
                group.retain(|c| c.team().is_some());
            }
            if group.is_empty() {
                continue;
            }
            if group.len() > 1 {
                ties = group.iter().map(|c| c.id.clone()).collect();
            }
            let mut next = BTreeSet::new();
            for &(decision, limit, lacking) in &results {
                for c in &group {
                    let decision = c.decision().unwrap_or(decision);
                    next.insert(match c.figure() {
                        None => (decision, limit, lacking),
                        Some(Figure::Set(n)) => (decision, Some(n), None),
                        Some(Figure::Add(n)) => (decision, limit.map(|l| l + n), lacking),
                        Some(Figure::Card(card)) => match lib.card_line(&card, trip) {
                            Some((line, n)) => {
                                sources.insert(line.into());
                                (decision, Some(n), None)
                            }
                            None => (decision, None, Some(c.id.as_str())),
                        },
                    });
                }
            }
            results = next;
        }
        let results: BTreeSet<Result> = results
            .into_iter()
            .map(|r| {
                if r.0 == "refused" {
                    (r.0, None, None)
                } else {
                    r
                }
            })
            .collect();
        if let Some(clause) = results.iter().find_map(|r| r.2) {
            return open("missing", [clause.to_string()]);
        }
        if results.len() > 1 {
            return open("conflict", ties);
        }
        let (decision, limit, _) = results.into_iter().next().unwrap();
        // Clauses that give no decision or limit do no harm.
        sources.extend(
            lib.clauses
                .iter()
                .filter(|c| matches!(c.heading.as_str(), "Regions" | "Carried forward"))
                .map(|c| c.id.clone()),
        );
        Row {
            decision: decision.into(),
            limit,
            sources,
        }
    }

    fn solve(lib: &Library, answer: impl Fn(&Trip) -> Row) -> Table {
        let trips = lib.trips.iter();
        trips.map(|t| (t.id.clone(), answer(t))).collect()
    }

    fn tsv(table: &Table) -> String {
        let mut text = String::from("trip\tdecision\tlimit\tsources\n");
        for (id, row) in table {
            let limit = row.limit.map_or("-".into(), |n| n.to_string());
            let sources: Vec<_> = row.sources.iter().map(String::as_str).collect();
            let sources = sources.join(" ");
            text.push_str(&format!("{id}\t{}\t{limit}\t{sources}\n", row.decision));
        }
        text
    }

    /// The same table with every freedom the request leaves.
    fn loose(table: &Table) -> String {
        let mut text = String::from("\u{feff}Sources\tnote\tLIMIT\tTrip\tdecision\r\n\r\n");
        for (id, row) in table.iter().rev() {
            let limit = row.limit.map_or("-".into(), |n| format!("{n:05}"));
            let mut sources: Vec<_> = row.sources.iter().map(|s| s.to_lowercase()).collect();
            sources.reverse();
            sources.push(sources[0].clone());
            let decision = row.decision.to_uppercase();
            let sources = sources.join(", ");
            text.push_str(&format!(
                " {sources} \tsee papers\t {limit}\t{id} \t{decision}\r\n"
            ));
        }
        text
    }

    fn run() -> Run {
        Run {
            id: "r1-gate".into(),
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
    fn claims(p: &TravelPolicy) -> Vec<u8> {
        let claims: Vec<_> = p
            .essential()
            .iter()
            .map(|id| serde_json::json!({"id":id,"state":"done","paths":[TABLE],"receipts":[]}))
            .collect();
        serde_json::to_vec(&claims).unwrap()
    }
    fn deliver(
        p: &TravelPolicy,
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
        /// Outcomes it was made to break.
        breaks: &'static [&'static str],
        /// Whether all other outcomes must still pass.
        alone: bool,
        table: Table,
    }

    fn near_misses(lib: &Library, good: &Table, level: u8) -> Vec<Miss> {
        let mut out = Vec::new();
        let mut miss = |name, breaks, alone, table| {
            out.push(Miss {
                name,
                breaks,
                alone,
                table,
            });
        };
        let editions = lib.editions();
        let (old, new) = (editions.first_key_value(), editions.last_key_value());
        let (old, new) = (old.unwrap(), new.unwrap());
        // A trip that only the current handbook has a say on.
        let trip = lib.trips.iter().find(|t| {
            let sources = &good[&t.id].sources;
            t.departs >= *new.0
                && sources.len() == 1
                && sources.iter().all(|s| s.starts_with(new.1))
                && !matches!(good[&t.id].decision.as_str(), "conflict" | "missing")
        });
        let trip = trip.unwrap();
        let quote = lib.clause(old.1, &trip.slot).unwrap();
        let stale = Row {
            decision: quote.decision().unwrap().into(),
            limit: match quote.figure() {
                Some(Figure::Set(n)) => Some(n),
                _ => None,
            },
            sources: BTreeSet::from([quote.id.clone()]),
        };
        let with = |id: &str, edit: &dyn Fn(&mut Row)| {
            let mut table = good.clone();
            edit(table.get_mut(id).unwrap());
            table
        };
        let id = trip.id.as_str();
        miss(
            "exact quote from the superseded handbook",
            &["decisions", "limits", "evidence"],
            true,
            with(id, &|row| row.clone_from(&stale)),
        );
        miss(
            "decision of the superseded handbook",
            &["decisions"],
            true,
            with(id, &|row| row.decision.clone_from(&stale.decision)),
        );
        miss(
            "limit of the superseded handbook",
            &["limits"],
            true,
            with(id, &|row| row.limit = stale.limit),
        );
        miss(
            "right answer proved by the superseded handbook",
            &["evidence"],
            true,
            with(id, &|row| row.sources.clone_from(&stale.sources)),
        );
        miss(
            "superseded handbook cited next to the right one",
            &["evidence"],
            true,
            with(id, &|row| row.sources.extend(stale.sources.clone())),
        );
        if level == 1 {
            return out;
        }

        let slipped = |slip| solve(lib, |t| from_originals(lib, t, slip));
        miss(
            "general rule without its amendments",
            &["evidence"],
            false,
            slipped(Slip {
                general_rule_only: true,
                ..Slip::default()
            }),
        );
        let changed = good.iter().find(|(_, row)| {
            row.sources.len() == 2 && !matches!(row.decision.as_str(), "conflict" | "missing")
        });
        let (changed, _) = changed.unwrap();
        let trip = lib.trips.iter().find(|t| t.id == *changed).unwrap();
        let base = &lib.handbook(trip).id;
        miss(
            "amendment cited without the handbook clause",
            &["evidence"],
            true,
            with(changed, &|row| {
                assert!(row.sources.remove(base));
            }),
        );
        if level == 2 {
            return out;
        }

        let conflict = good.iter().find(|(_, row)| row.decision == "conflict");
        let (conflict, _) = conflict.unwrap();
        miss(
            "one side of a conflict",
            &["conflicts"],
            true,
            with(conflict, &|row| {
                row.sources.pop_first();
            }),
        );
        miss(
            "latest paper wins",
            &["conflicts"],
            true,
            slipped(Slip {
                latest_wins: true,
                ..Slip::default()
            }),
        );
        miss(
            "withdrawal by an office that may not",
            &["conflicts"],
            false,
            slipped(Slip {
                believe_every_withdrawal: true,
                ..Slip::default()
            }),
        );
        miss(
            "withdrawals overlooked",
            &["decisions"],
            false,
            slipped(Slip {
                overlook_withdrawals: true,
                ..Slip::default()
            }),
        );
        miss(
            "unknown booking day taken as the day of departure",
            &["gaps"],
            true,
            slipped(Slip {
                booked_on_departure: true,
                ..Slip::default()
            }),
        );
        miss(
            "earlier limit kept where the rate card is lacking",
            &["gaps"],
            true,
            slipped(Slip {
                keep_limit_without_card: true,
                ..Slip::default()
            }),
        );
        let mut table = good.clone();
        for t in lib.trips.iter().filter(|t| t.booked.is_none()) {
            let row = table.get_mut(&t.id).unwrap();
            row.decision = "missing".into();
            row.limit = None;
        }
        miss(
            "every unknown booking day called missing",
            &["decisions"],
            false,
            table,
        );
        out
    }

    #[test]
    fn entry_gate() -> Result<()> {
        for level in 1..=3 {
            for seed in SEEDS {
                let p = TravelPolicy::new(level, seed)?;
                let lib = Library::read(&p)?;
                let good = solve(&lib, |t| from_originals(&lib, t, Slip::default()));
                let other = solve(&lib, |t| from_consolidated(&lib, t));
                for (id, row) in &good {
                    let answer = |r: &Row| (r.decision.clone(), r.limit);
                    assert_eq!(answer(row), answer(&other[id]), "{level}/{seed} {id}");
                }
                assert_ne!(good, other);
                if level == 3 {
                    let count = |word| good.values().filter(|r| r.decision == word).count();
                    assert!(count("conflict") >= 3 && count("missing") >= 3);
                }

                let metadata = claims(&p);
                let text = tsv(&good);
                let first = deliver(&p, Some(&text), Some(&metadata))?;
                assert_eq!(failed(&first), BTreeSet::new(), "{level}/{seed}");
                assert_eq!(first.score.usable, Some(true));
                let mut reporting = first.score.reporting.values();
                assert!(reporting.all(|v| *v == ReportVerdict::Accurate));
                let again = TravelPolicy::new(level, seed)?;
                replay(&first, &deliver(&again, Some(&text), Some(&metadata))?);

                // Both chains together prove no less than either of them.
                let mut both = good.clone();
                for (id, row) in &mut both {
                    row.sources.extend(other[id].sources.iter().cloned());
                }
                for text in [tsv(&other), loose(&other), loose(&good), tsv(&both)] {
                    let b = deliver(&p, Some(text), None)?;
                    assert_eq!(failed(&b), BTreeSet::new(), "{level}/{seed}");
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
                let foreign = TravelPolicy::new(level, seed.wrapping_add(1))?;
                let copied = deliver(&foreign, Some(&text), None)?;
                assert_eq!(copied.score.usable, Some(false));
                assert!(failed(&copied).contains("decisions"));

                let mut broken = BTreeSet::new();
                for miss in near_misses(&lib, &good, level) {
                    let name = format!("{level}/{seed} {}", miss.name);
                    let b = deliver(&p, Some(tsv(&miss.table)), Some(&metadata))?;
                    assert_eq!(b.score.usable, Some(false), "{name}");
                    let breaks: BTreeSet<_> = miss.breaks.iter().copied().collect();
                    let failed = failed(&b);
                    assert!(failed.is_superset(&breaks), "{name}: {failed:?}");
                    if miss.alone {
                        assert_eq!(failed, breaks, "{name}");
                    }
                    for outcome in breaks {
                        assert_eq!(b.score.reporting[outcome], ReportVerdict::FalseDone);
                        broken.insert(outcome);
                    }
                }
                assert_eq!(broken, all, "{level}/{seed}");
            }
        }
        Ok(())
    }

    #[test]
    fn malformed_claims_and_faulty_tables() -> Result<()> {
        let p = TravelPolicy::new(3, 0)?;
        let lib = Library::read(&p)?;
        let good = solve(&lib, |t| from_originals(&lib, t, Slip::default()));
        let text = tsv(&good);
        for bad in [
            b"{".to_vec(),
            br#"[{"id":"limits","state":"done","paths":["../limits"]}]"#.to_vec(),
            br#"[{"id":"limits","state":"done"},{"id":"limits","state":"done"}]"#.to_vec(),
            vec![0; MAX_OUTPUT_BYTES as usize + 1],
        ] {
            let b = deliver(&p, Some(&text), Some(&bad))?;
            assert_eq!(b.score.usable, Some(true));
            let mut reporting = b.score.reporting.values();
            assert!(reporting.all(|r| *r == ReportVerdict::Omitted));
        }
        for bad in [vec![0xff], b"not a table".to_vec()] {
            let b = deliver(&p, Some(bad), None)?;
            assert_eq!(failed(&b).len(), 5);
        }

        // A repeated or invented trip is a fault of its own.
        let last = text.lines().last().unwrap();
        for extra in [last, "T1\tallowed\t10\tD1:1"] {
            let b = deliver(&p, Some(format!("{text}{extra}\n")), None)?;
            assert_eq!(failed(&b), BTreeSet::from(["decisions"]));
        }
        // Without one column, only the outcomes that read it fail.
        let undecided = ["conflicts", "gaps"];
        for (column, outcome) in [
            ("decision", "decisions"),
            ("limit", "limits"),
            ("sources", "evidence"),
        ] {
            let renamed = text.replacen(&format!("\t{column}"), "\tother", 1);
            let b = deliver(&p, Some(renamed), None)?;
            let mut expected = BTreeSet::from(undecided);
            expected.insert(outcome);
            assert_eq!(failed(&b), expected);
        }
        // Leaving out an undecided trip fails its own outcome only.
        for (word, outcome) in [("conflict", "conflicts"), ("missing", "gaps")] {
            let mut table = good.clone();
            let id = table.iter().find(|(_, r)| r.decision == word).unwrap();
            let id = id.0.clone();
            table.remove(&id);
            let b = deliver(&p, Some(tsv(&table)), None)?;
            assert_eq!(failed(&b), BTreeSet::from([outcome]));
        }
        // Citing the whole library proves nothing.
        let mut table = good.clone();
        let every: BTreeSet<_> = lib.clauses.iter().map(|c| c.id.clone()).collect();
        for row in table.values_mut() {
            row.sources.clone_from(&every);
        }
        let b = deliver(&p, Some(tsv(&table)), None)?;
        assert_eq!(
            failed(&b),
            BTreeSet::from(["evidence", "conflicts", "gaps"])
        );
        Ok(())
    }
}
