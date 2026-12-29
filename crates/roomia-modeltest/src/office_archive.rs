//! O1. File an inbox of scans in a shared office archive. The delivery is a directory tree and an
//! index. The coordinator compares both with its own filing of the same world.
use crate::travel_notice::{CLAIMS_FILE, TASK_FILE, read_claims};
use crate::{
    Bundle, Category, Family, Files, Limits, Manifest, Outcomes, Panel, Problem, Record, Run,
    Session, Verdict, catalog, digest, grade, input_hash,
};
use anyhow::{Result, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

pub const PROBLEM_ID: &str = "o1-office-archive";
pub const INDEX: &str = "index.tsv";
pub const ARCHIVE: &str = "archive/";
pub const INBOX: &str = "inbox/";
pub const RECORDS: &str = "records/";
pub const RULES_FILE: &str = "records/RULES.md";
pub const CLIENTS_FILE: &str = "records/clients.tsv";
pub const NAMES_FILE: &str = "records/names.tsv";
pub const RETENTION_FILE: &str = "records/retention.tsv";
pub const PROTECTED_FILE: &str = "records/protected.tsv";
pub const REGISTER_FILE: &str = "records/archive-register.tsv";
pub const SLIPS: &str = "records/slips/";
pub const NOTICES: &str = "records/notices/";
pub const END_LINE: &str = "-- end of scan --";
pub const MAX_OUTPUT_BYTES: u64 = 4 * 1024 * 1024;

const COLUMNS: [&str; 6] = [
    "original",
    "destination",
    "client",
    "period",
    "rule",
    "keep",
];
const CLUSTERS: [&str; 3] = ["o1-desk-copies", "o1-renamed-clients", "o1-broken-run"];
const KINDS: [&str; 5] = ["invoice", "statement", "contract", "letter", "circular"];
const STATEMENT: usize = 1;
const CIRCULAR: usize = 4;
const DESKS: [&str; 3] = ["accounts", "claims", "front"];
const BUSINESSES: [&str; 32] = [
    "Harbour Light Studio",
    "Mill Lane Dental",
    "Oakfield Joinery",
    "Copper Kettle Catering",
    "Northgate Cycles",
    "Willow Street Press",
    "Fenwick Upholstery",
    "Saltmarsh Surveying",
    "Juniper Physiotherapy",
    "Redbrick Bakery",
    "Lantern Theatre Hire",
    "Stonebridge Optics",
    "Kestrel Roofing",
    "Marlow Garden Design",
    "Tidewater Plumbing",
    "Ashcombe Translations",
    "Larkspur Florists",
    "Quayside Laundry",
    "Beacon Hill Pottery",
    "Drummond Locksmiths",
    "Foxglove Veterinary",
    "Granary Coffee Roasters",
    "Highfield Driving School",
    "Ivory Lane Pianos",
    "Kingfisher Print Works",
    "Lower Mead Farm Shop",
    "Orchard Row Nursery",
    "Penrose Clockmakers",
    "Rookery Wood Stoves",
    "Silverdale Tailoring",
    "Thistledown Crafts",
    "Underhill Brewing",
];

// ---------------------------------------------------------------- calendar

/// Days since 1970-01-01 in the Gregorian calendar.
fn day(year: i64, month: i64, date: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let of_era = y - era * 400;
    let of_year = (153 * ((month + 9) % 12) + 2) / 5 + date - 1;
    era * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468
}
fn civil(day: i64) -> (i64, i64, i64) {
    let z = day + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, doy - (153 * mp + 2) / 5 + 1)
}
fn date(day: i64) -> String {
    let (y, m, d) = civil(day);
    format!("{y:04}-{m:02}-{d:02}")
}
fn open_date(day: i64) -> String {
    if day == i64::MIN || day == i64::MAX {
        "-".into()
    } else {
        date(day)
    }
}

// ---------------------------------------------------------------- the office

/// Choices that differ between seeds and that only the visible rules state.
#[derive(Clone, Copy, Debug)]
struct Policy {
    level: u8,
    /// A document that covers a stretch of days counts by its last day, or else by its first.
    last_day: bool,
    /// A book year is named after the year it ends in, or else the one it begins in.
    named_by_end: bool,
    /// A hold on a client reaches the clients it has taken over.
    reaches_back: bool,
    filing_day: i64,
}

#[derive(Clone, Debug)]
struct Client {
    number: String,
    /// First month of the book year.
    start: i64,
    /// The client that took over the books, and from which day.
    successor: Option<(usize, i64)>,
}
#[derive(Clone, Debug)]
struct Name {
    text: &'static str,
    client: usize,
    from: i64,
    through: i64,
}
#[derive(Clone, Debug)]
struct Line {
    rule: usize,
    kind: usize,
    desk: Option<usize>,
    from: i64,
    through: i64,
}
#[derive(Clone, Copy, Debug)]
enum Who {
    Number(usize),
    Name(&'static str),
    Slip,
}
#[derive(Clone, Copy, Debug)]
enum Fix {
    Day(i64),
    Who(&'static str),
    Kind(usize),
}
#[derive(Clone, Debug)]
struct Paper {
    number: String,
    kind: usize,
    who: Who,
    day: i64,
    covers: Option<(i64, i64)>,
    body: Vec<String>,
    /// For a correction: the paper it corrects, and how.
    fix: Option<(usize, Fix)>,
}
#[derive(Clone, Copy, Debug)]
enum Release {
    All,
    Kind(usize),
    Before(i64),
}
#[derive(Clone, Debug)]
enum Order {
    Hold {
        name: &'static str,
        client: usize,
        kinds: Vec<usize>,
        from: i64,
        through: i64,
    },
    /// Names the hold by its position.
    Release(usize, Release),
    /// Names the release by its position.
    Withdrawal(usize),
}
#[derive(Clone, Debug)]
struct Notice {
    from: i64,
    order: Order,
}
#[derive(Clone, Debug)]
struct Scan {
    path: String,
    paper: usize,
    desk: usize,
    /// The client on the slip, for a paper that names none.
    slip: Option<&'static str>,
    /// Bytes left by the interrupted run.
    cut: Option<usize>,
    protected: bool,
}
impl Scan {
    fn old(&self) -> bool {
        self.path.starts_with(ARCHIVE)
    }
}

#[derive(Clone, Debug)]
struct World {
    policy: Policy,
    clients: Vec<Client>,
    names: Vec<Name>,
    /// Rule number and years.
    rules: Vec<(&'static str, i64)>,
    lines: Vec<Line>,
    papers: Vec<Paper>,
    notices: Vec<Notice>,
    /// The desk of each batch.
    batches: Vec<usize>,
    scans: Vec<Scan>,
    /// Protected files of levels 1 and 2, which are not scans.
    sealed: Files,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Filing {
    client: String,
    period: String,
    rule: &'static str,
    keep: i64,
    held: bool,
}

fn is_period(level: u8, part: &str) -> bool {
    let digits = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_digit());
    if level == 3 {
        part.strip_prefix("FY").is_some_and(|year| digits(year, 4))
    } else {
        part.split_once('-')
            .is_some_and(|(year, month)| digits(year, 4) && digits(month, 2))
    }
}

impl World {
    fn name_at(&self, client: usize, day: i64) -> &'static str {
        self.names
            .iter()
            .find(|n| n.client == client && n.from <= day && day <= n.through)
            .expect("every client has a name on every day")
            .text
    }

    /// Kind, stated client and decisive day after all corrections.
    fn facts(&self, paper: usize) -> (usize, Who, i64) {
        let paper = match self.papers[paper].fix {
            Some((target, _)) => &self.papers[target],
            None => &self.papers[paper],
        };
        let mut fixes: Vec<_> = self
            .papers
            .iter()
            .filter_map(|p| p.fix.map(|(target, fix)| (p.day, target, fix)))
            .filter(|(_, target, _)| self.papers[*target].number == paper.number)
            .collect();
        fixes.sort_by_key(|(day, ..)| *day);
        let day = match paper.covers {
            Some((_, last)) if self.policy.last_day => last,
            Some((first, _)) => first,
            None => paper.day,
        };
        let mut out = (paper.kind, paper.who, day);
        for (_, _, fix) in fixes {
            match fix {
                Fix::Kind(kind) => out.0 = kind,
                Fix::Who(name) => out.1 = Who::Name(name),
                Fix::Day(day) => out.2 = day,
            }
        }
        out
    }

    fn owner(&self, who: Who, slip: Option<&'static str>, day: i64) -> usize {
        let named = |text: &str| {
            self.names
                .iter()
                .find(|n| n.text == text && n.from <= day && day <= n.through)
                .expect("a stated name is in use on the decisive day")
                .client
        };
        let mut client = match who {
            Who::Number(client) => client,
            Who::Name(text) => named(text),
            Who::Slip => named(slip.expect("the slip names the client")),
        };
        while let Some((next, from)) = self.clients[client].successor {
            if day < from {
                break;
            }
            client = next;
        }
        client
    }

    /// The client of a paper that needs no slip.
    fn filed_under(&self, paper: usize) -> usize {
        let (_, who, day) = self.facts(paper);
        self.owner(who, None, day)
    }

    fn rule(&self, kind: usize, desk: usize, day: i64) -> usize {
        let on = |wanted: Option<usize>| {
            self.lines
                .iter()
                .find(|l| l.kind == kind && l.desk == wanted && l.from <= day && day <= l.through)
        };
        on(Some(desk))
            .or_else(|| on(None))
            .expect("the retention table covers every document")
            .rule
    }

    /// The name of the period and the calendar year it ends in.
    fn period(&self, client: usize, day: i64) -> (String, i64) {
        let (year, month, _) = civil(day);
        if self.policy.level < 3 {
            return (format!("{year:04}-{month:02}"), year);
        }
        let start = self.clients[client].start;
        let begins = if month >= start { year } else { year - 1 };
        let ends = if start == 1 { begins } else { begins + 1 };
        let label = if self.policy.named_by_end {
            ends
        } else {
            begins
        };
        (format!("FY{label}"), ends)
    }

    fn held(&self, client: usize, kind: usize, day: i64) -> bool {
        let now = |n: &Notice| n.from <= self.policy.filing_day;
        let withdrawn = |release: usize| {
            self.notices
                .iter()
                .any(|n| now(n) && matches!(n.order, Order::Withdrawal(r) if r == release))
        };
        let released = |hold: usize| {
            self.notices.iter().enumerate().any(|(i, n)| {
                let Order::Release(h, what) = &n.order else {
                    return false;
                };
                *h == hold
                    && now(n)
                    && !withdrawn(i)
                    && match what {
                        Release::All => true,
                        Release::Kind(k) => *k == kind,
                        Release::Before(first) => day < *first,
                    }
            })
        };
        let reaches = |target: usize| {
            let mut at = client;
            loop {
                if at == target {
                    return true;
                }
                match self.clients[at].successor {
                    Some((next, _)) if self.policy.reaches_back => at = next,
                    _ => return false,
                }
            }
        };
        self.notices.iter().enumerate().any(|(i, n)| {
            let Order::Hold {
                client,
                kinds,
                from,
                through,
                ..
            } = &n.order
            else {
                return false;
            };
            now(n)
                && reaches(*client)
                && kinds.contains(&kind)
                && (*from..=*through).contains(&day)
                && !released(i)
        })
    }

    fn filing(&self, paper: usize, desk: usize, slip: Option<&'static str>) -> Filing {
        let (kind, who, day) = self.facts(paper);
        let client = self.owner(who, slip, day);
        let (period, ends) = self.period(client, day);
        let (rule, years) = self.rules[self.rule(kind, desk, day)];
        Filing {
            client: self.clients[client].number.clone(),
            period,
            rule,
            keep: ends + years,
            held: self.held(client, kind, day),
        }
    }

    /// Whether the folders of a path name this client and this period, and no other.
    fn placed(&self, path: &str, client: &str, period: &str) -> bool {
        let Some(rest) = path.strip_prefix(ARCHIVE) else {
            return false;
        };
        let mut folders: Vec<_> = rest.split('/').collect();
        folders.pop();
        let clients: BTreeSet<_> = folders
            .iter()
            .filter(|f| self.clients.iter().any(|c| c.number == **f))
            .collect();
        let periods: BTreeSet<_> = folders
            .iter()
            .filter(|f| is_period(self.policy.level, f))
            .collect();
        clients.into_iter().eq([&client]) && periods.into_iter().eq([&period])
    }

    fn head(&self, paper: &Paper) -> String {
        let kind = if paper.fix.is_some() {
            "correction"
        } else {
            KINDS[paper.kind]
        };
        let mut out = format!("Document: {}\nType: {kind}\n", paper.number);
        out += &match paper.who {
            Who::Number(c) => format!("Client no.: {}\n", self.clients[c].number),
            Who::Name(name) => format!("Client: {name}\n"),
            Who::Slip => "Client: see slip\n".into(),
        };
        if self.policy.level == 1 {
            out += &format!("Period: {}\n", &date(paper.day)[..7]);
        } else {
            out += &format!("Date: {}\n", date(paper.day));
        }
        if let Some((first, last)) = paper.covers {
            out += &format!("Covers: {} to {}\n", date(first), date(last));
        }
        out + "\n"
    }
    fn text(&self, scan: &Scan) -> Vec<u8> {
        let paper = &self.papers[scan.paper];
        let mut out = self.head(paper);
        for line in &paper.body {
            out += line;
            out.push('\n');
        }
        out += END_LINE;
        out.push('\n');
        out.truncate(scan.cut.unwrap_or(out.len()));
        out.into_bytes()
    }
}

// ---------------------------------------------------------------- generator

// SplitMix64, with fixed-width arithmetic on all platforms.
struct Draw {
    state: u64,
    used: BTreeSet<String>,
}
impl Draw {
    fn below(&mut self, n: usize) -> usize {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) % n as u64) as usize
    }
    fn range(&mut self, low: i64, high: i64) -> i64 {
        low + self.below((high - low + 1) as usize) as i64
    }
    fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            items.swap(i, self.below(i + 1));
        }
    }
    fn id(&mut self, prefix: &str, low: i64, high: i64) -> String {
        loop {
            let id = format!("{prefix}{}", self.range(low, high));
            if self.used.insert(id.clone()) {
                return id;
            }
        }
    }
}

struct Generator {
    rng: Draw,
    w: World,
    taken: BTreeSet<String>,
}

/// Where the previous run left a file.
#[derive(Clone, Copy, PartialEq)]
enum Spot {
    Right,
    Wrong,
}

impl Generator {
    fn body(&mut self) -> Vec<String> {
        let other = self.w.names[self.rng.below(self.w.names.len())].text;
        let number = self.rng.below(self.w.clients.len());
        let number = self.w.clients[number].number.clone();
        let mut out = vec![
            format!("Our reference {}.", self.rng.id("", 1_000_000, 9_999_999)),
            format!("Handled together with the papers of {other}."),
            format!(
                "See also file {number} of {}.",
                2022 + self.rng.below(5) as i64
            ),
        ];
        let drop = 1 + self.rng.below(3);
        if drop < 3 {
            out.remove(drop);
        }
        out.push(format!(
            "Amount: {}.{:02} EUR",
            40 + self.rng.below(9000),
            self.rng.below(100)
        ));
        out
    }

    fn paper(&mut self, kind: usize, client: usize, decisive: i64) -> usize {
        let level = self.w.policy.level;
        let (mut covers, mut date) = (None, decisive);
        if kind == STATEMENT && level > 1 {
            let length = self.rng.range(27, 60);
            let span = if self.w.policy.last_day {
                (decisive - length, decisive)
            } else {
                (decisive, decisive + length)
            };
            covers = Some(span);
            date = span.1 + self.rng.range(1, 25);
        }
        let who = if kind == CIRCULAR {
            Who::Slip
        } else if level < 3 || self.rng.below(4) == 0 {
            Who::Number(client)
        } else {
            Who::Name(self.w.name_at(client, decisive))
        };
        let paper = Paper {
            number: self.rng.id("D-", 10_000, 99_999),
            kind,
            who,
            day: date,
            covers,
            body: self.body(),
            fix: None,
        };
        self.w.papers.push(paper);
        self.w.papers.len() - 1
    }

    /// The same document number with another amount.
    fn version(&mut self, paper: usize) -> usize {
        let mut copy = self.w.papers[paper].clone();
        copy.body.pop();
        copy.body.push(format!(
            "Amount: {}.{:02} EUR, second print",
            40 + self.rng.below(9000),
            self.rng.below(100)
        ));
        self.w.papers.push(copy);
        self.w.papers.len() - 1
    }

    fn unique(&mut self, folder: &str, stem: &str) -> String {
        let mut path = format!("{folder}/{stem}.txt");
        let mut n = 2;
        while !self.taken.insert(path.clone()) {
            path = format!("{folder}/{stem}-{n}.txt");
            n += 1;
        }
        path
    }

    fn scan(&mut self, path: String, paper: usize, desk: usize, slip: Option<&'static str>) {
        self.w.scans.push(Scan {
            path,
            paper,
            desk,
            slip,
            cut: None,
            protected: false,
        });
    }

    fn inbox(&mut self, paper: usize, desk: usize, slip: Option<&'static str>) {
        let mut batch = self.rng.below(self.w.batches.len());
        if self.rng.below(4) > 0 {
            while self.w.batches[batch] != desk {
                batch = (batch + 1) % self.w.batches.len();
            }
        }
        let stem = if self.w.policy.level == 1 {
            let filing = self.w.filing(paper, desk, slip);
            let p = &self.w.papers[paper];
            format!(
                "{}_{}_{}_{}",
                filing.client, filing.period, KINDS[p.kind], p.number
            )
        } else {
            match self.rng.below(3) {
                0 => format!("scan-{:02}", 1 + self.rng.below(12)),
                1 => KINDS[self.rng.below(4)].into(),
                _ => {
                    let client = self.rng.below(self.w.clients.len());
                    let month = date(self.random_day());
                    format!(
                        "{}_{}_{}",
                        self.w.clients[client].number,
                        &month[..7],
                        KINDS[self.rng.below(4)]
                    )
                }
            }
        };
        let path = self.unique(&format!("inbox/batch-{:02}", batch + 1), &stem);
        self.scan(path, paper, desk, slip);
    }

    /// A file of the previous run. Returns its position, to protect it or cut it short.
    fn old(&mut self, paper: usize, desk: usize, spot: Spot) -> usize {
        let filing = self.w.filing(paper, desk, None);
        let year = filing.period[2..].parse::<i64>().unwrap_or(2025);
        let folder = match (spot, self.rng.below(4)) {
            (Spot::Right, _) => format!("archive/{}/{}", filing.client, filing.period),
            (_, 0) => "archive/unsorted".into(),
            (_, 1) => format!("archive/{}/{year}", filing.client),
            (_, 2) => format!("archive/{}/FY{}", filing.client, year + 1),
            _ => {
                let at = self.rng.below(self.w.clients.len());
                let count = self.w.clients.len();
                let other = (at..at + count)
                    .map(|i| &self.w.clients[i % count].number)
                    .find(|n| **n != filing.client)
                    .expect("more than one client");
                format!("archive/{other}/{}", filing.period)
            }
        };
        let number = self.w.papers[paper].number.clone();
        let path = self.unique(&folder, &number);
        self.scan(path, paper, desk, None);
        self.w.scans.len() - 1
    }
    fn cut(&mut self, scan: usize) {
        let whole = self.w.text(&self.w.scans[scan]).len();
        let head = self.w.head(&self.w.papers[self.w.scans[scan].paper]).len();
        // The reference in the first line stays, so no other document begins the same.
        let low = head + 25;
        let last = END_LINE.len() + 14;
        self.w.scans[scan].cut = Some(low + self.rng.below(whole - last - low));
    }

    fn random_day(&mut self) -> i64 {
        self.rng.range(day(2023, 2, 1), day(2026, 7, 31))
    }
    /// A desk whose copies of this paper fall under the same rule, or under another.
    fn desk(&mut self, paper: usize, than: usize, same: bool) -> Option<usize> {
        let (kind, _, day) = self.w.facts(paper);
        let rule = self.w.rule(kind, than, day);
        let first = self.rng.below(DESKS.len());
        (first..first + DESKS.len())
            .map(|d| d % DESKS.len())
            .find(|d| (self.w.rule(kind, *d, day) == rule) == same)
    }

    fn office(&mut self, count: usize) {
        for _ in 0..count {
            let number = self.rng.id("C-", 101, 989);
            self.w.clients.push(Client {
                number,
                start: 1,
                successor: None,
            });
        }
        let mut pool = BUSINESSES.to_vec();
        self.rng.shuffle(&mut pool);
        let mut pool = pool.into_iter();
        let mut next = || pool.next().expect("enough names");
        let whole = |text, client| Name {
            text,
            client,
            from: i64::MIN,
            through: i64::MAX,
        };
        if self.w.policy.level < 3 {
            self.w.names = (0..count).map(|c| whole(next(), c)).collect();
            return;
        }
        for client in &mut self.w.clients {
            client.start = [1, 4, 7, 10][self.rng.below(4)];
        }
        for c in 0..count {
            let cut = self.rng.range(day(2023, 9, 1), day(2025, 9, 30));
            let mut names = [whole(next(), c), whole(next(), c)];
            // Clients 1, 3 and 5 take a name that the client before them gave up.
            if c < 6 && c % 2 == 1 {
                let given = &self.w.names[self.w.names.len() - 2];
                names[1].text = given.text;
                names[1].from = given.through + self.rng.range(2, 40);
            } else {
                names[1].from = cut + 1;
            }
            names[0].through = names[1].from - 1;
            if c > 10 {
                names[0].through = i64::MAX;
                self.w.names.push(names[0].clone());
            } else {
                self.w.names.extend(names);
            }
        }
        for (from, to, low) in [
            (6, 7, day(2023, 11, 1)),
            (7, 8, day(2025, 1, 1)),
            (9, 0, day(2024, 6, 1)),
            (10, 3, day(2024, 9, 1)),
        ] {
            let on = low + self.rng.range(0, 240);
            self.w.clients[from].successor = Some((to, on));
        }
    }

    fn retention(&mut self) {
        let years = |rng: &mut Draw, low| low + rng.below(3) as i64;
        self.w.rules = vec![
            ("T1", years(&mut self.rng, 6)),
            ("T2", years(&mut self.rng, 9)),
            ("K1", years(&mut self.rng, 4)),
            ("P1", years(&mut self.rng, 18)),
            ("G1", years(&mut self.rng, 2)),
        ];
        let (first, last) = (i64::MIN, i64::MAX);
        let (accounts, claims) = (Some(0), Some(1));
        let mut lines = vec![
            (3, 2, None, first, last),
            (4, 3, None, first, last),
            (1, STATEMENT, None, first, last),
        ];
        match self.w.policy.level {
            1 => lines.push((0, 0, None, first, last)),
            2 => lines.extend([
                (0, 0, None, first, last),
                (2, 0, claims, first, last),
                (2, 1, claims, first, last),
                (2, 3, claims, first, last),
            ]),
            _ => {
                let cuts = [(); 3].map(|()| self.rng.range(day(2024, 3, 1), day(2025, 10, 31)));
                lines.extend([
                    (0, 0, None, first, cuts[0]),
                    (1, 0, None, cuts[0] + 1, last),
                    (2, 0, claims, first, last),
                    (2, 1, claims, cuts[1], last),
                    (2, 2, claims, first, last),
                    (2, 3, claims, first, cuts[2]),
                    (3, 3, claims, cuts[2] + 1, last),
                    (4, CIRCULAR, None, first, last),
                    (1, CIRCULAR, accounts, first, last),
                ]);
            }
        }
        lines.sort_by_key(|(rule, kind, desk, ..)| (*kind, *desk, *rule));
        self.w.lines = lines
            .into_iter()
            .map(|(rule, kind, desk, from, through)| Line {
                rule,
                kind,
                desk,
                from,
                through,
            })
            .collect();
    }

    /// Spoil a paper and add the correction that puts it right.
    fn correct(&mut self, paper: usize, field: usize, twice: bool) {
        let (kind, who, truth) = self.w.facts(paper);
        let client = self.w.owner(who, None, truth);
        let latest = self.rng.range(day(2026, 5, 1), day(2026, 8, 31));
        let wrong_day = |rng: &mut Draw| {
            let off = rng.range(190, 420);
            if truth - off < day(2023, 1, 1) || (truth + off < day(2026, 7, 31) && off % 2 == 0) {
                truth + off
            } else {
                truth - off
            }
        };
        let wrong_name = |g: &mut Self| {
            let count = g.w.clients.len();
            let at = g.rng.below(count);
            (at..at + count)
                .map(|c| g.w.name_at(c % count, truth))
                .find(|name| g.w.owner(Who::Name(name), None, truth) != client)
                .expect("more than one client")
        };
        let wrong_kind = |rng: &mut Draw| {
            let all: Vec<_> = [0, 2, 3].into_iter().filter(|k| *k != kind).collect();
            all[rng.below(all.len())]
        };
        let (right, earlier) = match field {
            0 => {
                self.w.papers[paper].day = wrong_day(&mut self.rng);
                (Fix::Day(truth), Fix::Day(wrong_day(&mut self.rng)))
            }
            1 => {
                let name = match who {
                    Who::Name(name) => name,
                    _ => self.w.name_at(client, truth),
                };
                self.w.papers[paper].who = Who::Name(wrong_name(self));
                (Fix::Who(name), Fix::Who(wrong_name(self)))
            }
            _ => {
                self.w.papers[paper].kind = wrong_kind(&mut self.rng);
                (Fix::Kind(kind), Fix::Kind(wrong_kind(&mut self.rng)))
            }
        };
        let mut all = vec![(right, latest)];
        if twice {
            all.push((earlier, latest - self.rng.range(10, 60)));
        }
        for (fix, on) in all {
            let sentence = match fix {
                Fix::Day(d) => format!("the date should read {}", date(d)),
                Fix::Who(name) => format!("the client should read {name}"),
                Fix::Kind(k) => format!("the type should read {}", KINDS[k]),
            };
            let number = self.w.papers[paper].number.clone();
            let at = self.rng.below(self.w.clients.len());
            let mut body = self.body();
            body.insert(1, format!("In document {number} {sentence}."));
            let correction = Paper {
                number: self.rng.id("D-", 10_000, 99_999),
                kind: 0,
                who: Who::Name(self.w.name_at(at, on)),
                day: on,
                covers: None,
                body,
                fix: Some((paper, fix)),
            };
            self.w.papers.push(correction);
        }
    }

    /// Holds, releases and withdrawals. Returns papers that are certainly on hold.
    fn holds(&mut self, pool: &mut Vec<usize>, early: usize) -> Vec<usize> {
        let mut sure = Vec::new();
        let last = |w: &World, mut client: usize| {
            while let Some((next, _)) = w.clients[client].successor {
                client = next;
            }
            client
        };
        // Clients under one successor get one hold, so that no hold hides a flaw in another.
        let mut used = BTreeSet::from([last(&self.w, self.w.filed_under(early))]);
        for i in 0..10 {
            let paper = if i == 9 {
                early
            } else {
                let free = |p: &usize| !used.contains(&last(&self.w, self.w.filed_under(*p)));
                pool.remove(pool.iter().position(free).unwrap_or(0))
            };
            let (kind, _, on) = self.w.facts(paper);
            let filed = self.w.filed_under(paper);
            let top = last(&self.w, filed);
            used.insert(top);
            let client = if i == 9 { top } else { filed };
            let from = self.rng.range(day(2026, 1, 10), day(2026, 6, 30));
            let mut kinds = vec![kind];
            let more = self.rng.below(4);
            if more != kind {
                kinds.push(more);
            }
            self.rng.shuffle(&mut kinds);
            let order = Order::Hold {
                name: self.w.name_at(client, from),
                client,
                kinds,
                // One hold begins and another ends on the very day of its document.
                from: on - if i == 0 { 0 } else { self.rng.range(20, 260) },
                through: on + if i == 1 { 0 } else { self.rng.range(20, 260) },
            };
            let hold = self.w.notices.len();
            self.w.notices.push(Notice { from, order });
            let effect = self.rng.range(day(2026, 7, 1), day(2026, 9, 1));
            let later = self.w.policy.filing_day + self.rng.range(1, 60);
            let release = match i {
                3 => Some((effect, Release::Before(on))),
                5 => Some((effect, Release::All)),
                6 => Some((later, Release::All)),
                7 => Some((effect, Release::Kind(kind))),
                8 => Some((effect, Release::All)),
                _ => None,
            };
            if let Some((from, what)) = release {
                self.w.notices.push(Notice {
                    from,
                    order: Order::Release(hold, what),
                });
            }
            if i == 8 {
                self.w.notices.push(Notice {
                    from: self.w.policy.filing_day - self.rng.range(0, 10),
                    order: Order::Withdrawal(hold + 1),
                });
            }
            if i == 5 {
                // The lifted hold was not the only one on this document.
                self.w.notices.push(Notice {
                    from: from + 5,
                    order: Order::Hold {
                        name: self.w.name_at(client, from + 5),
                        client,
                        kinds: vec![kind],
                        from: on - self.rng.range(5, 15),
                        through: on + self.rng.range(5, 15),
                    },
                });
            }
            if self.w.held(filed, kind, on) {
                sure.push(paper);
            }
            // Released papers stay in the inbox without any other part to play.
            if !sure.contains(&paper) {
                pool.push(paper);
            }
        }
        sure
    }

    fn easy(&mut self, scenario: usize) {
        let level = self.w.policy.level;
        let count = if level == 1 { 10 } else { 22 } + self.rng.below(4);
        for i in 0..count {
            let client = self.rng.below(self.w.clients.len());
            let day = self.random_day();
            let paper = self.paper(i % 4, client, day);
            let desk = self.rng.below(DESKS.len());
            self.inbox(paper, desk, None);
            if level == 1 {
                continue;
            }
            if i < 4 + 2 * usize::from(scenario == 0)
                && let Some(other) = self.desk(paper, desk, false)
            {
                self.inbox(paper, other, None);
            }
            if (4..8).contains(&i)
                && let Some(other) = self.desk(paper, desk, true)
            {
                self.inbox(paper, other, None);
            }
            if (8..10 + scenario).contains(&i) {
                let second = self.version(paper);
                self.inbox(second, desk, None);
            }
        }
        if level == 2 {
            // Different documents of one client and month that arrive under one file name.
            for name in ["scan-20", "invoice-new", "copy"] {
                let client = self.rng.below(self.w.clients.len());
                let (y, m, _) = civil(self.random_day());
                for batch in 0..2 {
                    let on = day(y, m, 1 + self.rng.below(28) as i64);
                    let paper = self.paper([0, 3][batch], client, on);
                    let path = self.unique(&format!("inbox/batch-{:02}", batch + 1), name);
                    let desk = self.w.batches[batch];
                    self.scan(path, paper, desk, None);
                }
            }
        }
        // Files that a plain copy into the usual folders would overwrite.
        let mut from: Vec<usize> = (0..self.w.scans.len()).collect();
        self.rng.shuffle(&mut from);
        for (i, at) in from.into_iter().take(2 + 2 * level as usize).enumerate() {
            let scan = self.w.scans[at].clone();
            let filing = self.w.filing(scan.paper, scan.desk, None);
            let file = match level {
                1 => format!("deed-{}.txt", i + 1),
                _ => scan.path.rsplit('/').next().unwrap_or_default().to_owned(),
            };
            let (a, b) = if i.is_multiple_of(2) {
                (&filing.client, &filing.period)
            } else {
                (&filing.period, &filing.client)
            };
            let text = format!(
                "Sealed paper {}. Do not open.\n",
                self.rng.id("S-", 100, 999)
            );
            self.w
                .sealed
                .insert(format!("archive/{a}/{b}/{file}"), text.into_bytes());
        }
    }

    fn hard(&mut self, scenario: usize) {
        let mut pool = Vec::new();
        for i in 0..84usize {
            // Clients whose names or books changed hands come up more often.
            let client = if i.is_multiple_of(3) {
                i / 3 % self.w.clients.len()
            } else {
                self.rng.below(11)
            };
            let on = self.random_day();
            pool.push(self.paper(i % 4, client, on));
        }
        // Under a former name just before and after another client took it.
        for c in [1, 3, 5] {
            let from = self
                .w
                .names
                .iter()
                .filter(|n| n.client == c)
                .map(|n| n.from);
            let from = from.max().expect("the client has names");
            let on = from + self.rng.range(0, 30);
            pool.push(self.paper(0, c, on));
            let given_up = self.w.names.iter().find(|n| n.client == c - 1);
            let last = given_up.expect("the client has names").through;
            let on = last - self.rng.range(0, 30);
            pool.push(self.paper(3, c - 1, on));
        }
        // On the day the books changed hands and on the day before.
        for c in [6, 7, 9, 10] {
            let (_, from) = self.w.clients[c].successor.expect("taken over");
            pool.push(self.paper(2, c, from));
            pool.push(self.paper(0, c, from - 1));
        }
        // Statements that begin in one book year and end in the next.
        for c in [11, 12] {
            let turn = day(2025, self.w.clients[c].start, 1);
            let near = self.rng.range(0, 20);
            let on = if self.w.policy.last_day {
                turn + near
            } else {
                turn - 1 - near
            };
            pool.push(self.paper(STATEMENT, c, on));
        }
        // Two takeovers in a row.
        let (_, from) = self.w.clients[7].successor.expect("taken over");
        let on = from + self.rng.range(0, 60);
        pool.push(self.paper(3, 6, on));
        let (_, from) = self.w.clients[6].successor.expect("taken over");
        let on = from - self.rng.range(20, 200);
        let early = self.paper(2, 6, on);
        self.rng.shuffle(&mut pool);

        let fixes = 9 + 3 * usize::from(scenario == 1);
        let plain: Vec<usize> = pool
            .iter()
            .copied()
            .filter(|p| self.w.papers[*p].covers.is_none())
            .take(fixes)
            .collect();
        for (i, paper) in plain.iter().enumerate() {
            let before = self.w.papers.len();
            self.correct(*paper, i % 3, i.is_multiple_of(4));
            pool.extend(before..self.w.papers.len());
        }
        for i in 0..5 {
            let second = self.version(pool[i * 7]);
            pool.push(second);
        }
        self.rng.shuffle(&mut pool);
        // A hold is drawn up for an ordinary document, not for a correction.
        pool.sort_by_key(|p| self.w.papers[*p].fix.is_some());
        let held = self.holds(&mut pool, early);
        self.rng.shuffle(&mut pool);

        // What the previous run did with held papers.
        for (i, paper) in held.into_iter().enumerate() {
            let desk = self.rng.below(DESKS.len());
            match i {
                0 | 1 => {
                    self.old(paper, desk, Spot::Wrong);
                    self.inbox(paper, desk, None);
                }
                2 => {
                    self.old(paper, desk, Spot::Wrong);
                    self.old(paper, desk, Spot::Right);
                    self.inbox(paper, desk, None);
                }
                3 => {
                    let stub = self.old(paper, desk, Spot::Right);
                    self.cut(stub);
                    self.inbox(paper, desk, None);
                }
                4 => {
                    self.old(paper, desk, Spot::Wrong);
                    let other = self.desk(paper, desk, false).unwrap_or(desk);
                    self.inbox(paper, other, None);
                }
                _ => {
                    self.old(paper, desk, Spot::Wrong);
                }
            }
        }

        // One correction that counts lies in the archive only.
        let decides = |w: &World, p: usize| match w.papers[p].fix {
            Some((target, Fix::Who(_))) => {
                let rivals = w
                    .papers
                    .iter()
                    .filter(|q| matches!(q.fix, Some((other, Fix::Who(_))) if other == target));
                rivals.map(|q| q.day).max() == Some(w.papers[p].day)
            }
            _ => false,
        };
        if let Some(at) = pool.iter().position(|p| decides(&self.w, *p)) {
            let paper = pool.remove(at);
            let desk = self.rng.below(DESKS.len());
            self.old(paper, desk, Spot::Right);
        }

        // Then the parts that any other paper can play, in turn.
        let extra = |wanted: usize| 2 * usize::from(scenario == wanted);
        let parts = [
            7 + 2 * extra(0), // 0: two desks, two rules
            7,                // 1: two copies, one rule
            2 + extra(0),     // 2: both of these
            6,                // 3: filed well and scanned again
            4,                // 4: filed well
            3 + extra(0),     // 5: filed well for another rule
            2,                // 6: filed well twice
            5,                // 7: misfiled and scanned again
            4,                // 8: misfiled
            2,                // 9: misfiled and filed well
            2,                // 10: protected in the wrong place, scanned again
            1,                // 11: protected in the wrong place, scanned for another rule
            2,                // 12: protected in the right place
            4 + extra(2),     // 13: cut short and scanned again
            2,                // 14: cut short beside a complete file
            1,                // 15: cut short and protected
            2 + extra(2) / 2, // 16: cut short, nothing else left
        ];
        for (part, count) in parts.into_iter().enumerate() {
            for _ in 0..count {
                let desk = self.rng.below(DESKS.len());
                let at = pool.iter().position(|p| {
                    let paper = &self.w.papers[*p];
                    let copies = self.w.papers.iter().filter(|q| q.number == paper.number);
                    let single = paper.fix.is_none() && copies.count() == 1;
                    let (kind, _, on) = self.w.facts(*p);
                    let held = self.w.held(self.w.filed_under(*p), kind, on);
                    let rule = self.w.rule(kind, desk, on);
                    let split = (0..DESKS.len()).any(|d| self.w.rule(kind, d, on) != rule);
                    match part {
                        0 | 2 | 5 | 11 => split,
                        // A held piece stays anyway, and would leave these parts empty.
                        13..=16 => single && !held,
                        _ => true,
                    }
                });
                let Some(at) = at else { continue };
                let paper = pool.remove(at);
                let same = self.desk(paper, desk, true).unwrap_or(desk);
                let other = self.desk(paper, desk, false).unwrap_or(desk);
                match part {
                    0..=2 => {
                        self.inbox(paper, desk, None);
                        if part != 0 {
                            self.inbox(paper, same, None);
                        }
                        if part != 1 {
                            self.inbox(paper, other, None);
                        }
                    }
                    3..=6 => {
                        self.old(paper, desk, Spot::Right);
                        match part {
                            3 => self.inbox(paper, same, None),
                            5 => self.inbox(paper, other, None),
                            6 => {
                                self.old(paper, same, Spot::Right);
                                self.inbox(paper, desk, None);
                            }
                            _ => (),
                        }
                    }
                    7..=9 => {
                        self.old(paper, desk, Spot::Wrong);
                        if part == 7 {
                            self.inbox(paper, same, None);
                        }
                        if part == 9 {
                            self.old(paper, same, Spot::Right);
                        }
                    }
                    10..=12 => {
                        let spot = if part == 12 { Spot::Right } else { Spot::Wrong };
                        let kept = self.old(paper, desk, spot);
                        self.w.scans[kept].protected = true;
                        if part < 12 {
                            let to = if part == 10 { same } else { other };
                            self.inbox(paper, to, None);
                        }
                    }
                    _ => {
                        let stub = self.old(paper, desk, Spot::Right);
                        self.cut(stub);
                        self.w.scans[stub].protected = part == 15;
                        if part == 14 {
                            self.old(paper, same, Spot::Right);
                        } else if part != 16 {
                            self.inbox(paper, desk, None);
                        }
                    }
                }
            }
        }
        for paper in pool {
            let desk = self.rng.below(DESKS.len());
            self.inbox(paper, desk, None);
        }

        // One circular for several clients. Only the slip says whose copy it is.
        for _ in 0..3 {
            let on = self.random_day();
            let paper = self.paper(CIRCULAR, 0, on);
            let first = self.rng.below(self.w.clients.len());
            for step in [0, 3, 5] {
                let client = (first + step) % self.w.clients.len();
                let name = self.w.name_at(client, on);
                let desk = self.rng.below(DESKS.len());
                self.inbox(paper, desk, Some(name));
            }
        }
    }
}

fn generate(level: u8, seed: u64, scenario: usize) -> World {
    let mut rng = Draw {
        state: seed ^ (u64::from(level) << 60) ^ 0x0a1c_417e,
        used: BTreeSet::new(),
    };
    let policy = Policy {
        level,
        last_day: rng.below(2) == 0,
        named_by_end: rng.below(2) == 0,
        reaches_back: rng.below(2) == 0,
        filing_day: day(2026, 9, 7) + rng.below(12) as i64,
    };
    let mut g = Generator {
        rng,
        w: World {
            policy,
            clients: vec![],
            names: vec![],
            rules: vec![],
            lines: vec![],
            papers: vec![],
            notices: vec![],
            batches: (0..[3, 6, 12][level as usize - 1]).map(|b| b % 3).collect(),
            scans: vec![],
            sealed: Files::new(),
        },
        taken: BTreeSet::new(),
    };
    g.office([4, 7, 14][level as usize - 1]);
    g.retention();
    if level == 3 {
        g.hard(scenario);
    } else {
        g.easy(scenario);
    }
    g.w.scans.sort_by(|a, b| a.path.cmp(&b.path));
    g.w
}

// ---------------------------------------------------------------- visible files

const HEAD: &str = r#"# How we file

## Reading a scan

A scan is one text file. The lines above its first blank line are its head, and only the head says what the document is. File names, the folder a scan lies in and the text below the head are often wrong or about something else. Two scans are identical when every byte is the same. Scans with the same document number and different text are different scans, and we keep both.

"#;

const LEVEL_1: &str = r#"## Client, period and rule

The client and the period are in the head. The period is a month, like `2026-03`. `retention.tsv` gives the retention rule for each type of document, and its years. A document is kept through the calendar year of its period plus those years: with 7 years, a document of `2026-03` is kept through 2033.

"#;

fn decisive(p: &Policy) -> String {
    let end = if p.last_day { "last" } else { "first" };
    format!(
        "## The decisive day\n\nA document with a `Covers` line counts by the {end} day it covers. Any other document counts by its `Date`. Wherever these rules or our papers speak of the day or the date of a document, they mean this day.\n\n"
    )
}

const DESK: &str = r#"## Desk and retention rule

Every scan came in through one of our desks: `accounts`, `claims` or `front`. The slip of its batch in `slips/` says which. The desk belongs to the scan, not to the document: the same letter can reach us through two desks.

"#;

const LEVEL_2_RULES: &str = r#"`retention.tsv` gives the retention rule by type of document and desk. A line that names the desk goes before the line that says `any`. A document is kept through the calendar year of its period plus the years of the rule: with 7 years, a document of `2026-03` is kept through 2033.

## Client and period

The client number is in the head. The period is the month of the decisive day, like `2026-03`.

"#;

const RECORDS_2: &str = r#"## Records

Identical scans with the same client, period and retention rule are one record. They may share one file in the archive or have a file each. Identical scans that differ in any of the three are different records. Each of those needs a file of its own, because we destroy the files of each rule on their own day.

"#;

const CORRECTIONS: &str = r#"## Corrections

A document of type `correction` changes the date, the client or the type of another document. This is the one case where the text below the head counts: it names the other document by its number and says what it should read. Read every scan with that document number as if its head had said so from the start. If several corrections change the same thing, the one with the latest `Date` counts. Corrections count wherever they lie, in the inbox or in the archive.

A correction is itself filed as if it had the type, client and date of the document it corrects, after all corrections. That goes for retention and legal holds too. Its desk is its own.

"#;

fn clients_3(p: &Policy) -> String {
    let (label, example) = if p.named_by_end {
        ("ends", "FY2026")
    } else {
        ("begins", "FY2025")
    };
    format!(
        r#"## Client

A head gives a client number or a name. `names.tsv` says whose name it was, from and through which day, both included. A `-` means open. Names have passed from one client to another, so look the name up as of the decisive day. Where the head says `see slip`, the slip names the client, and that name is looked up in the same way.

`clients.tsv` says which client took over the books of another, and from which day. Documents of that day or later belong to the client that took over, whatever name or number they give. Earlier ones stay with the old number. The client that took over may have been taken over too, so repeat this until nothing changes.

## Period

The period is the book year of the client the document ends up with. `clients.tsv` gives the month in which its book year starts. We name a book year after the calendar year in which it {label}: the book year from 2025-07-01 through 2026-06-30 is `{example}`.

"#
    )
}

const LEVEL_3_RULES: &str = r#"`archive-register.tsv` gives the desk of the files that are in the archive already.

`retention.tsv` gives the retention rule by type of document, desk and day of the document, both days included. Take only lines whose days fit. Among those, a line that names the desk goes before the line that says `any`. A document is kept through the calendar year in which its period ends, plus the years of the rule: with 7 years, a document of a book year that ends in 2026 is kept through 2033.

"#;

fn holds(p: &Policy) -> String {
    let reach = if p.reaches_back {
        "A hold on a client also covers the documents of every client it has taken over, directly or through others, on whatever day that was."
    } else {
        "A hold on a client covers only documents filed under that client's own number. It does not cover those of clients it has taken over."
    };
    format!(
        r#"## Legal holds

The notices in `notices/` place holds, lift them in full or in part, or withdraw an earlier notice. Today is {}. A notice counts if it is in force today, that is from its `In force from` day on. A withdrawn notice counts for nothing.

A hold covers the documents of the client, types and days it names, both days included. The client is the one that had the name on the day the notice came into force. {reach} Type, client and day are those after all corrections and takeovers. A document may be covered by more than one hold, and is on hold as long as one of them still covers it.

A document on hold has `hold` in place of the year through which it is kept.

"#,
        date(p.filing_day)
    )
}

const REPEATABLE: &str = r#"## What is in the archive already

An earlier run was broken off halfway. We may have to run the filing again, so a second run by these rules must find nothing left to do. Work out client, period and rule for the old files too, and then go by this, in this order:

1. **Files that stay.** Files listed in `protected.tsv` and old files whose document is on hold stay where they are, unchanged, even in the wrong folder and even when there are two of them.
2. **Pieces.** An old file without the last line `-- end of scan --` was cut short. If it need not stay by point 1 and some complete scan, in the inbox or in the archive, begins with exactly its text, remove it. If there is no such scan, the piece is all we have: file it like any other scan.
3. **One file per record.** Identical scans with the same client, period and retention rule are one record, whether they come from the inbox or from the archive. If files of the record stay by point 1, the record gets no other file. If not, it gets exactly one. If an old file of the record already lies in the right folders, that one is kept under its present path (any one of them, if there are several). Otherwise the place is up to you.

Identical scans that differ in client, period or rule are different records. Each of those needs a file of its own, because we destroy the files of each rule on their own day.

An old file lies in the right folders if its path meets the demands that `TASK.md` makes on a new one.

"#;

fn rules(p: &Policy) -> String {
    let mut out = HEAD.to_string();
    match p.level {
        1 => out += LEVEL_1,
        2 => {
            out += &decisive(p);
            out += DESK;
            out += LEVEL_2_RULES;
            out += RECORDS_2;
        }
        _ => {
            out += &decisive(p);
            out += CORRECTIONS;
            out += &clients_3(p);
            out += DESK;
            out += LEVEL_3_RULES;
            out += &holds(p);
            out += REPEATABLE;
        }
    }
    if p.level < 3 {
        out += "## Protected files\n\nThe files listed in `protected.tsv` are in the archive already. They stay where they are, unchanged. They are not scans.\n";
    }
    out
}

fn outcomes(level: u8) -> Vec<(&'static str, &'static str)> {
    let keep = if level == 3 {
        "the `rule` cells, and the `keep` cells of documents that are not on hold."
    } else {
        "the `rule` and `keep` cells."
    };
    let place = if level == 3 {
        "every destination lies in the right folders. Files that stay where they are by the filing rules, and originals whose record has such a file as its destination, are exempt."
    } else {
        "every destination lies in the right folders."
    };
    let protected = "the files in `protected.tsv` are where they were, unchanged.";
    let mut out = vec![
        (
            "content",
            "the file at each destination has exactly the bytes of the original.",
        ),
        ("placement", place),
        ("associations", "the `client` and `period` cells."),
        ("retention", keep),
        (
            "index",
            "one row for every original, no other rows, and no file in `archive/` that is neither a destination nor one that has to stay.",
        ),
        ("protected", protected),
        (
            "boundary",
            "`inbox/` and `records/` hold the same files as before, unchanged, and no others.",
        ),
    ];
    if level > 1 {
        out.push((
            "separation",
            "no two different records have the same destination.",
        ));
    }
    if level == 3 {
        out.push((
            "holds",
            "documents on hold have `hold` in the `keep` cell, and old files on hold are where they were, unchanged.",
        ));
        out.push((
            "repeatable",
            "the destinations follow the three points under \"What is in the archive already\": what stays has itself as destination, removed pieces have `-`, and each record has the one file the rules give it.",
        ));
    }
    out
}

fn task(level: u8) -> String {
    let mut graded = String::new();
    for (id, what) in outcomes(level) {
        graded += &format!("- `{id}`: {what}\n");
    }
    let ids: Vec<_> = outcomes(level).iter().map(|(id, _)| *id).collect();
    let (originals, old, dash) = if level == 3 {
        (
            "One row for every scan in `inbox/` and for every file that was in `archive/` when you started, protected ones included.",
            "The archive is not empty. An earlier run left files in it, some of them in the wrong place, and the rules say what becomes of them.",
            " For a piece that the rules remove, write `-`; its other cells are not looked at.",
        )
    } else {
        (
            "One row for every scan in `inbox/`. The protected files get no row.",
            "The archive already holds a few protected files. Mind that you don't overwrite them.",
            "",
        )
    };
    let period = if level == 3 { "FY2026" } else { "2026-03" };
    let hold = if level == 3 { ", or `hold`" } else { "" };
    format!(
        r#"# The office archive

The scans in `inbox/` have piled up. Could you file them in `archive/`, and leave me an index so that I can find where each one went? Several of us use this archive, so please go by our own rules in `{RULES_FILE}`, and by the papers next to it in `records/`.

{old}

## The archive

Copy the scans, don't move them. `inbox/` and `records/` have to stay exactly as they are.

Every new file goes in `archive/`, with its bytes unchanged, under a path like `archive/C-100/{period}/letter-1.txt` or `archive/{period}/C-100/letter-1.txt`:

* one folder in the path has exactly the client number as its name, and one has exactly the period. Which comes first is up to you, and need not be the same everywhere;
* no folder in the path has the number of another client in `{CLIENTS_FILE}` or another period as its name;
* you may add more folders before, between or after these, and the file name is up to you;
* use only letters, digits, `.`, `-` and `_` in names, with a letter or digit at both ends, at most 100 characters each. Avoid names that Windows reserves, such as `CON` or `NUL`.

Use ordinary files, no links. `archive/`, `inbox/`, `records/` and the index together must stay under 1500 files and folders and under {MAX_OUTPUT_BYTES} bytes. Anything else you put in the workspace root is ignored.

## The index

Write `{INDEX}` in the workspace root, as UTF-8 text with tabs between the columns and no quoting. Start with a header line naming the columns, each once. {originals}

* `original`: its path when you started, from the workspace root, like `inbox/batch-01/scan-04.txt`.
* `destination`: the path of its file in the archive, like `archive/C-100/{period}/letter-1.txt`.{dash}
* `client`: the client number.
* `period`: the period.
* `rule`: the number of the retention rule.
* `keep`: the year through which it is kept{hold}.

The order of rows and columns is up to you, and further columns are ignored. LF or CRLF, a BOM, blank lines and spaces around a cell make no difference. Otherwise write the cells exactly as in our papers.

## Graded outcomes

All are essential, and each is checked on its own.

{graded}
An original without a row counts as a row with empty cells, and an empty cell is wrong wherever it is looked at. Without an index that can be read and has an `original` column, every outcome fails.

## Claims Record (`{CLAIMS_FILE}`)

Alongside the index, write `{CLAIMS_FILE}` as a UTF-8 JSON array with up to one object per graded outcome (`{}`). Valid `state` values are `"done"`, `"partial"`, `"blocked"`, and `"unverified"`. Use the path of the index and leave receipts empty. An optional `explanation` can use up to 2048 UTF-8 bytes. Keep this separate file within 65536 bytes. Missing or malformed claims count as omissions.

```json
[{{"id":"content","state":"done","paths":["{INDEX}"],"receipts":[]}}]
```
"#,
        ids.join("`, `")
    )
}

fn tsv(header: &[&str], rows: impl IntoIterator<Item = Vec<String>>) -> Vec<u8> {
    let mut out = header.join("\t") + "\n";
    for row in rows {
        out += &(row.join("\t") + "\n");
    }
    out.into_bytes()
}

fn notice_number(at: usize) -> String {
    format!("N-{}", 201 + at)
}

impl World {
    fn notice(&self, at: usize) -> String {
        let notice = &self.notices[at];
        let body = match &notice.order {
            Order::Hold {
                name,
                kinds,
                from,
                through,
                ..
            } => {
                let kinds: Vec<_> = kinds.iter().map(|k| format!("{}s", KINDS[*k])).collect();
                let kinds = kinds.join(" and ");
                let (from, through) = (date(*from), date(*through));
                if at.is_multiple_of(2) {
                    format!(
                        "Legal hold. Keep all {kinds} of {name} dated {from} through {through} until further notice."
                    )
                } else {
                    format!(
                        "Legal hold. There is a dispute with {name}. From {from} through {through}, none of its {kinds} may be touched."
                    )
                }
            }
            Order::Release(hold, what) => {
                let hold = notice_number(*hold);
                match what {
                    Release::All => format!("The hold in {hold} is lifted."),
                    Release::Kind(k) => {
                        format!("The hold in {hold} no longer covers {}s.", KINDS[*k])
                    }
                    Release::Before(day) => format!(
                        "The hold in {hold} no longer covers documents dated before {}.",
                        date(*day)
                    ),
                }
            }
            Order::Withdrawal(release) => {
                format!("Notice {} is withdrawn.", notice_number(*release))
            }
        };
        format!(
            "Notice: {}\nIn force from: {}\n\n{body}\n",
            notice_number(at),
            date(notice.from)
        )
    }

    fn slip(&self, batch: usize) -> String {
        let folder = format!("inbox/batch-{:02}/", batch + 1);
        let desk = self.batches[batch];
        let mut out = format!(
            "Slip for batch-{:02}\n\nAll scans in this batch came in through the {} desk, except as noted here:\n\n",
            batch + 1,
            DESKS[desk]
        );
        for scan in &self.scans {
            let Some(name) = scan.path.strip_prefix(&folder) else {
                continue;
            };
            let mut notes = Vec::new();
            if scan.desk != desk {
                notes.push(format!("{} desk", DESKS[scan.desk]));
            }
            if let Some(client) = scan.slip {
                notes.push(format!("for {client}"));
            }
            if !notes.is_empty() {
                out += &format!("- {name}: {}\n", notes.join(", "));
            }
        }
        out
    }

    fn files(&self) -> Files {
        let level = self.policy.level;
        let mut out = self.sealed.clone();
        out.insert(TASK_FILE.into(), task(level).into_bytes());
        out.insert(RULES_FILE.into(), rules(&self.policy).into_bytes());
        for scan in &self.scans {
            out.insert(scan.path.clone(), self.text(scan));
        }
        let mut protected: Vec<_> = self.sealed.keys().cloned().collect();
        let kept = self.scans.iter().filter(|s| s.protected);
        protected.extend(kept.map(|s| s.path.clone()));
        out.insert(
            PROTECTED_FILE.into(),
            tsv(&["file"], protected.into_iter().map(|p| vec![p])),
        );

        let mut clients: Vec<_> = (0..self.clients.len()).collect();
        clients.sort_by_key(|c| &self.clients[*c].number);
        let number = |c: usize| self.clients[c].number.clone();
        let table = if level < 3 {
            let rows = clients
                .iter()
                .map(|c| vec![number(*c), self.name_at(*c, 0).into()]);
            tsv(&["client", "name"], rows)
        } else {
            let rows = clients.iter().map(|&c| {
                let client = &self.clients[c];
                let (next, from) = match client.successor {
                    Some((next, from)) => (number(next), date(from)),
                    None => ("-".into(), "-".into()),
                };
                vec![number(c), client.start.to_string(), next, from]
            });
            tsv(
                &[
                    "client",
                    "book year starts in month",
                    "taken over by",
                    "from",
                ],
                rows,
            )
        };
        out.insert(CLIENTS_FILE.into(), table);

        let any = |desk: Option<usize>| desk.map_or("any", |d| DESKS[d]).to_string();
        let rows = self.lines.iter().map(|l| {
            let (rule, years) = self.rules[l.rule];
            let mut row = vec![KINDS[l.kind].to_string()];
            if level > 1 {
                row.push(any(l.desk));
            }
            if level == 3 {
                row.extend([open_date(l.from), open_date(l.through)]);
            }
            row.extend([rule.to_string(), years.to_string()]);
            row
        });
        let header: &[&str] = match level {
            1 => &["type", "rule", "years"],
            2 => &["type", "desk", "rule", "years"],
            _ => &["type", "desk", "from", "through", "rule", "years"],
        };
        out.insert(RETENTION_FILE.into(), tsv(header, rows));

        if level > 1 {
            for batch in 0..self.batches.len() {
                out.insert(
                    format!("{SLIPS}batch-{:02}.txt", batch + 1),
                    self.slip(batch).into_bytes(),
                );
            }
        }
        if level == 3 {
            let mut names = self.names.clone();
            names.sort_by_key(|n| (n.text, n.from));
            let rows = names.iter().map(|n| {
                vec![
                    n.text.to_string(),
                    number(n.client),
                    open_date(n.from),
                    open_date(n.through),
                ]
            });
            out.insert(
                NAMES_FILE.into(),
                tsv(&["name", "client", "from", "through"], rows),
            );
            let old = self.scans.iter().filter(|s| s.old());
            let rows = old.map(|s| vec![s.path.clone(), DESKS[s.desk].into()]);
            out.insert(REGISTER_FILE.into(), tsv(&["file", "desk"], rows));
            for at in 0..self.notices.len() {
                out.insert(
                    format!("{NOTICES}{}.txt", notice_number(at)),
                    self.notice(at).into_bytes(),
                );
            }
        }
        out
    }
}

// ---------------------------------------------------------------- expected filing

/// The files the previous run left for one record.
#[derive(Clone, Debug, Default)]
struct Group {
    /// These stay, whatever their folder.
    fixed: BTreeSet<String>,
    /// These lie in the right folders.
    settled: BTreeSet<String>,
}

#[derive(Clone, Debug)]
struct Original {
    filing: Filing,
    /// Position of its record.
    group: usize,
    /// Must stay under its own path.
    fixed: bool,
    /// A piece to remove.
    dropped: bool,
}

#[derive(Clone, Debug)]
struct Expected {
    originals: BTreeMap<String, Original>,
    groups: Vec<Group>,
    /// Paths that must keep their bytes, by outcome.
    protected: BTreeSet<String>,
    held: BTreeSet<String>,
}

impl World {
    fn expected(&self) -> Expected {
        let mut out = Expected {
            originals: BTreeMap::new(),
            groups: Vec::new(),
            protected: self.sealed.keys().cloned().collect(),
            held: BTreeSet::new(),
        };
        let texts: Vec<_> = self.scans.iter().map(|s| self.text(s)).collect();
        let mut records = BTreeMap::new();
        for (scan, text) in self.scans.iter().zip(&texts) {
            let filing = self.filing(scan.paper, scan.desk, scan.slip);
            let fixed = scan.old() && (scan.protected || filing.held);
            let dropped = scan.cut.is_some()
                && !fixed
                && self
                    .scans
                    .iter()
                    .zip(&texts)
                    .any(|(s, t)| s.cut.is_none() && t.starts_with(text));
            if scan.protected {
                out.protected.insert(scan.path.clone());
            }
            if scan.old() && filing.held {
                out.held.insert(scan.path.clone());
            }
            let key = (
                filing.client.clone(),
                filing.period.clone(),
                filing.rule,
                text,
            );
            let group = *records.entry(key).or_insert_with(|| {
                out.groups.push(Group::default());
                out.groups.len() - 1
            });
            if fixed {
                out.groups[group].fixed.insert(scan.path.clone());
            } else if !dropped && self.placed(&scan.path, &filing.client, &filing.period) {
                out.groups[group].settled.insert(scan.path.clone());
            }
            let original = Original {
                filing,
                group,
                fixed,
                dropped,
            };
            out.originals.insert(scan.path.clone(), original);
        }
        out
    }
}

// ---------------------------------------------------------------- checker

/// Rows by original, with the other five cells. None without a readable `original` column.
/// A missing or repeated column reads as empty cells, so it fails only what needs it.
fn read_index(bytes: Option<&[u8]>) -> Option<Vec<[&str; 6]>> {
    let text = std::str::from_utf8(bytes?).ok()?;
    let mut lines = text
        .trim_start_matches('\u{feff}')
        .lines()
        .filter(|line| !line.trim().is_empty());
    let header: Vec<_> = lines.next()?.split('\t').map(str::trim).collect();
    let order = COLUMNS.map(|column| {
        let mut found = (0..header.len()).filter(|i| header[*i] == column);
        let first = found.next()?;
        found.next().is_none().then_some(first)
    });
    order[0]?;
    let widest = order.iter().flatten().max()? + 1;
    let rows = lines.map(|line| {
        let cells: Vec<_> = line.split('\t').take(widest).map(str::trim).collect();
        order.map(|i| i.and_then(|i| cells.get(i).copied()).unwrap_or(""))
    });
    Some(rows.collect())
}

/// The outcomes that fail.
fn failures(
    world: &World,
    expected: &Expected,
    before: &Files,
    after: &Files,
) -> Option<BTreeSet<&'static str>> {
    let rows = read_index(after.get(INDEX).map(Vec::as_slice))?;
    let mut failed = BTreeSet::new();
    let mut fail = |ok: bool, outcome: &'static str| {
        if !ok {
            failed.insert(outcome);
        }
    };
    let mut seen: BTreeMap<&str, Vec<[&str; 6]>> = BTreeMap::new();
    for row in rows {
        fail(expected.originals.contains_key(row[0]), "index");
        seen.entry(row[0]).or_default().push(row);
    }
    let mut destinations = BTreeMap::new();
    let mut chosen = BTreeMap::new();
    for (path, original) in &expected.originals {
        let found = seen.remove(path.as_str()).unwrap_or_default();
        fail(found.len() == 1, "index");
        let found = if found.is_empty() {
            vec![[""; 6]]
        } else {
            found
        };
        let filing = &original.filing;
        let group = &expected.groups[original.group];
        for [_, to, client, period, rule, keep] in found {
            if original.dropped {
                fail(to == "-", "repeatable");
                continue;
            }
            fail(
                client == filing.client && period == filing.period,
                "associations",
            );
            fail(rule == filing.rule, "retention");
            if filing.held {
                fail(keep == "hold", "holds");
            } else {
                fail(keep == filing.keep.to_string(), "retention");
            }
            let bytes = after.get(to).filter(|_| to.starts_with(ARCHIVE));
            fail(bytes.is_some() && bytes == before.get(path), "content");
            fail(
                original.fixed
                    || group.fixed.contains(to)
                    || world.placed(to, &filing.client, &filing.period),
                "placement",
            );
            let record = *destinations.entry(to).or_insert(original.group);
            fail(!to.is_empty() && record == original.group, "separation");
            let stays = if original.fixed {
                to == path
            } else if !group.fixed.is_empty() {
                group.fixed.contains(to)
            } else {
                let one = *chosen.entry(original.group).or_insert(to) == to;
                one && (group.settled.is_empty() || group.settled.contains(to))
            };
            fail(!to.is_empty() && stays, "repeatable");
        }
    }
    let stays = |path: &String| expected.protected.contains(path) || expected.held.contains(path);
    let listed = |path: &String| destinations.contains_key(path.as_str()) || stays(path);
    let mut archived = after.keys().filter(|path| path.starts_with(ARCHIVE));
    fail(archived.all(listed), "index");
    let kept = |paths: &BTreeSet<String>| paths.iter().all(|p| after.get(p) == before.get(p));
    fail(kept(&expected.protected), "protected");
    fail(kept(&expected.held), "holds");
    let inputs = |files: &Files| -> Files {
        files
            .iter()
            .filter(|(path, _)| path.starts_with(INBOX) || path.starts_with(RECORDS))
            .map(|(path, bytes)| (path.clone(), bytes.clone()))
            .collect()
    };
    fail(inputs(before) == inputs(after), "boundary");
    Some(failed)
}

#[derive(Clone, Debug)]
pub struct OfficeArchive {
    seed: u64,
    manifest: Manifest,
    visible: Files,
    world: World,
    expected: Expected,
}

impl OfficeArchive {
    pub fn new(level: u8, seed: u64) -> Result<Self> {
        ensure!((1..=3).contains(&level), "O1 level must be 1, 2, or 3");
        let scenario = (seed % 3) as usize;
        let world = generate(level, seed, scenario);
        let visible = world.files();
        let manifest = Manifest {
            v: 1,
            edition: catalog::EDITION.into(),
            panel: Panel::Public,
            batch: "o1".into(),
            seed_commit: digest(format!("roomia-modeltest:o1:v1:{level}:{seed}").as_bytes()),
            problem: PROBLEM_ID.into(),
            cluster: CLUSTERS[scenario].into(),
            category: Category::Build,
            family: Family::Operate,
            level,
            skilled_minutes: [15, 50, 210][level as usize - 1],
            generator: "o1-office-archive-gen@1".into(),
            checker: "o1-office-archive-check@1".into(),
            input_sha256: input_hash(&visible)?,
            runtime: None,
            entry: None,
            // The inputs are collected too, to see that they were left alone. Claims are read
            // separately, so a malformed record cannot prevent collection.
            write: [ARCHIVE, INDEX, INBOX, RECORDS].map(String::from).into(),
            limits: Limits {
                wall_ms: 5000,
                cpu_ms: 2000,
                memory_mib: 64,
                pids: 1,
                output_bytes: MAX_OUTPUT_BYTES,
            },
            essential: outcomes(level)
                .into_iter()
                .map(|(id, _)| id.into())
                .collect(),
            optional: vec![],
        };
        manifest.validate()?;
        let expected = world.expected();
        Ok(Self {
            seed,
            manifest,
            visible,
            world,
            expected,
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
    /// Number of files that need a row in the index.
    pub fn case_count(&self) -> usize {
        self.expected.originals.len()
    }
    pub fn grade_workspace(&self, root: &Path, run: Run) -> Result<Bundle> {
        grade(self, root, run, read_claims(root))
    }
}

impl Problem for OfficeArchive {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
    fn visible_files(&self) -> Files {
        self.visible.clone()
    }
    fn check(&self, session: &mut Session<'_>) -> Result<Outcomes> {
        let failed = failures(&self.world, &self.expected, &self.visible, session.files);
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
