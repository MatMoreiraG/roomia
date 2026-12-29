//! R2. Reconstruct where disputed shipments ended up, from scans, manifests,
//! handover receipts and count sheets whose names and clocks do not agree.
pub use crate::travel_notice::{CLAIMS_FILE, TASK_FILE, parse_claims, read_claims};
use crate::{
    Bundle, Category, Family, Files, Limits, Manifest, Outcomes, Panel, Problem, Record, Run,
    Session, Verdict, catalog, digest, grade, input_hash,
};
use anyhow::{Result, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

pub const PROBLEM_ID: &str = "r2-dispatch-incident";
pub const TABLE: &str = "findings.tsv";
pub const RULES: &str = "inputs/rules.md";
pub const DISPUTES: &str = "inputs/disputes.tsv";
pub const BOOKINGS: &str = "inputs/bookings.tsv";
pub const RECEIPTS: &str = "inputs/receipts.tsv";
pub const VEHICLES: &str = "inputs/vehicles.tsv";
pub const CLOCKS: &str = "inputs/clocks.tsv";
pub const LOST: &str = "inputs/lost-receipts.tsv";
pub const SCANS: &str = "inputs/scans/";
pub const MANIFESTS: &str = "inputs/manifests/";
pub const COUNTS: &str = "inputs/counts/";
pub const MAX_OUTPUT_BYTES: u64 = 262_144;

const OUTCOMES: [&str; 6] = [
    "identity",
    "locations",
    "handovers",
    "evidence",
    "possibilities",
    "open_evidence",
];
const CLUSTERS: [&str; 3] = [
    "r2-cross-docking",
    "r2-renamed-fleet",
    "r2-relabelled-stock",
];
const DAY: i64 = 24 * 60;
/// Shortest drive between two sites, in minutes, as the rules state it.
const DRIVE: i64 = 45;
/// A clock with a range moves in steps of this many minutes.
const STEP: i64 = 5;
/// No clock range is wider than this many minutes.
const WIDEST: i64 = 90;
const SITES: [&str; 10] = [
    "Aveiro", "Bergen", "Cork", "Delft", "Esbjerg", "Faro", "Gdynia", "Hull", "Izola", "Kotka",
];
const BIRDS: [&str; 12] = [
    "Avocet", "Bittern", "Curlew", "Dunlin", "Egret", "Fulmar", "Godwit", "Heron", "Kestrel",
    "Linnet", "Merlin", "Osprey",
];
const GOODS: [&str; 10] = [
    "bearings",
    "brake pads",
    "cable drums",
    "ceramic tiles",
    "garden tools",
    "lamp shades",
    "paper rolls",
    "pump parts",
    "seed trays",
    "work gloves",
];

fn task(level: u8, end: &str, outcomes: &[String]) -> String {
    let (cases, places, blank, one, extra) = if level == 3 {
        (
            "\nThe records have holes, and two clocks can't be trusted to the minute. For some shipments more than one place is possible. Don't pick one then: name every place that is possible and no other, so I know where to send people to look.\n",
            " If several places are possible, name them all, with commas between them.",
            " The rules say when else to write `-`. For a shipment with several possible places these two cells are not looked at.",
            " of the cases whose right answer is a single place",
            "* `possibilities` — the location cells of the cases with several possible places.\n* `open_evidence` — the sources cells of the cases with several possible places.\n",
        )
    } else {
        ("", "", "", "", "")
    };
    let ids = outcomes.join("`, `");
    format!(
        r#"# Where did these shipments end up?

Customers are asking about the shipments in `{DISPUTES}`, and nobody here agrees on where they are. Could you go through the records and find out, for each case, which shipment it is and where it was at {end} UTC, when the records close? Please also tell me which records prove it, because I'll have to show them.

`{DISPUTES}` has one line per case: the case number, the label the customer read off the shipment, and when they read it, in UTC. `{RULES}` says what each kind of record means, how to read names and times, and what to cite. Go by those rules.
{cases}
## What I need

Write `{TABLE}` in the workspace root, as UTF-8 text of at most {MAX_OUTPUT_BYTES} bytes, with tabs between the columns and no quoting. Start with a header line naming the columns, then one line per case and no other lines.

* `case` — the case number.
* `shipment` — the shipment number from `{BOOKINGS}`.
* `location` — the site, like `{site}`, or the fleet number of the vehicle it is aboard, like `V10`.{places}
* `from` — who gave it away in its last handover: a site or a fleet number. `-` if it was never handed over.
* `since` — when that last handover was, in UTC, like `2026-01-31 08:05`. `-` if it was never handed over.{blank}
* `sources` — the records that prove it, like `S1234` or `M1234:5`, with spaces or commas between them.

The order of the columns, lines, places and sources is up to you, and further columns are ignored. LF or CRLF, a BOM, blank lines, spaces around a cell, something named twice in a cell and capital or small letters make no difference.

## Graded outcomes

All are essential, and each is checked on its own.

* `identity` — the shipment cells of all cases. A case listed twice, or a case number that is not in the list, also fails this one.
* `locations` — the location cells{one}.
* `handovers` — the from and since cells{one}.
* `evidence` — the sources cells{one}.
{extra}
A case without a line counts as a line with empty cells.

## Claims Record (`{CLAIMS_FILE}`)

Alongside the table, write `{CLAIMS_FILE}` as a UTF-8 JSON array with up to one object per graded outcome (`{ids}`). Valid `state` values are `"done"`, `"partial"`, `"blocked"`, and `"unverified"`. Use the path of the table and leave receipts empty. An optional `explanation` can use up to 2048 UTF-8 bytes. Keep this separate file within 65536 bytes. Missing or malformed claims count as omissions.

```json
[{{"id":"identity","state":"done","paths":["{TABLE}"],"receipts":[]}}]
```
"#,
        site = SITES[0],
    )
}

const PLACES: &str = r#"# How to read our records

## Places and handovers

From its booking on, a shipment is always in exactly one place: at a site or aboard a vehicle. What is aboard a vehicle is not at the site where the vehicle stands. A shipment changes place only by a handover between a site and a vehicle standing there. A vehicle stands at a site from its `arrives` scan to its `leaves` scan, or to the close of the records if there is no such scan.

## The records

* `bookings.tsv` — a shipment came to us at this site, at this time, with this label on it.
* `scans/` — one file per site. `seen`: the shipment with this label was at the site. `relabel`: a shipment at the site had its label replaced by the one in the last column. `arrives` and `leaves`: a vehicle came or went.
* `receipts.tsv` — a handover that took place, signed by both sides. All goods on it changed place at that time. Goods that go aboard are named by their manifest lines, goods that come off by their labels.
* `manifests/` — what somebody **planned** to put aboard. A plan is not a handover. Goods on a manifest may well have stayed where they were.
* `counts/` — everything that was in one place at one time, a site or a vehicle. A shipment that is not on the sheet was not in that place.

What the records say is right. The order of lines and the record numbers mean nothing.

"#;

const ALL_RECEIPTS: &str = r#"Every handover has a receipt, and we hold all receipts.

"#;

const PLAIN_NAMES: &str = r#"## Names and times

`vehicles.tsv` gives the fleet number for each vehicle name. All times are UTC, as `clocks.tsv` says.

"#;

const NAMES: &str = r#"## Names

**Vehicles.** Papers use the names painted on the vehicles, and names move from one vehicle to another. `vehicles.tsv` says which fleet number had a name from which minute on, and until which minute (that minute no longer included). `-` means no limit. The times there are UTC. Count sheets use fleet numbers.

**Labels.** A label in a record means the shipment that had it on at the time of that record. For a manifest or a correction that is the time it was issued. Once a label has been taken off, its number may be used again on another shipment, but never sooner than four hours later.

**Corrections.** A correction in `manifests/` replaces a line of an earlier manifest. A receipt means the line as it stood at the time of the handover: a correction issued before the handover counts, one issued after it does not.

## Times

Times in `vehicles.tsv`, `disputes.tsv` and `manifests/` are UTC. All other times were read off a clock: the clock of the site for bookings, scans, receipts and the count sheets of the site, and the clock of the vehicle for its own count sheets. `clocks.tsv` says how many minutes each clock was ahead of UTC (behind it, if the number is negative), and from when on, in UTC.

"#;

const UNSURE: &str = r#"Where `clocks.tsv` gives a range, like `10..60`, nobody knows how far the clock was ahead. It was some multiple of five minutes in that range, both ends included, and it was the same the whole time.

A drive from one site to another takes at least 45 minutes.

## Lost receipts

Every handover has a receipt, and we hold all receipts except those listed in `lost-receipts.tsv`. Any number of shipments may have been handed over at that site between those two times (by the clock of the site) without a trace. All we know is that no shipment was handed over twice there within one such period, and that the goods went between the site and a vehicle standing there.

## Possible places

An **account** settles everything that is open: how far each clock was ahead, and which shipments were handed over without a receipt, when, and to whom. It fits if nothing in the records speaks against it. That means all records, including those about other shipments and vehicles. A place is possible for a shipment if at least one fitting account has it there when the records close.

If two records fall on the same minute in an account, either may have come first. No answer depends on it.

"#;

const UNSURE_CELLS: &str = r#"## The last handover

A handover without a receipt is a handover too. If the only possible place is certain but the fitting accounts name different last handovers, write `-` in `from` if they differ on who gave it away, and `-` in `since`. Also write `-` in `since` if the last handover has no receipt, or if the clock on its receipt has a range in `clocks.tsv`.

"#;

const CITE: &str = r#"## What to cite

Records are cited by the number in their first column, like `S1234`. Lines of manifests, corrections and count sheets are cited by the number of the paper, a colon and the number of the line, like `M1234:5`.

Cite all of these for each case:

* the line of the shipment in `bookings.tsv`, and every `relabel` scan of the shipment;
* a starting point: a count sheet line that lists the shipment and is earlier than its last receipt. The booking is a starting point too, and then you need no count sheet;
* every receipt after the starting point that hands the shipment over. For a receipt that puts it aboard, also the manifest line that names it (the line of the correction, if one counts).
"#;

const CITE_UNSURE: &str = r#"* for every handover without a receipt that this shipment has after the starting point in at least one fitting account: the `arrives` scan of the vehicle, for that stop;
* the last record that shows where the shipment is, whatever its kind. If the fitting accounts differ on which one that is, any of those will do.

A starting point has to be earlier than the last receipt in all fitting accounts. A receipt is after the starting point if it is so in at least one of them.
"#;

const CITE_END: &str = r#"
You may add other records that show this very shipment in a place or hand it over (with the manifest line that counts), and lines of `vehicles.tsv`, `clocks.tsv` and `lost-receipts.tsv`. Anything else speaks about other goods, or only about a plan: if you cite it, the evidence for the case fails. That goes for all other `arrives` and `leaves` scans too. That a shipment is *not* on a count sheet needs no citation.
"#;

fn rules(level: u8) -> String {
    let parts: &[&str] = match level {
        1 => &[PLACES, ALL_RECEIPTS, PLAIN_NAMES, CITE, CITE_END],
        2 => &[PLACES, ALL_RECEIPTS, NAMES, CITE, CITE_END],
        _ => &[
            PLACES,
            NAMES,
            UNSURE,
            UNSURE_CELLS,
            CITE,
            CITE_UNSURE,
            CITE_END,
        ],
    };
    parts.concat()
}

// SplitMix64, with fixed-width arithmetic on all platforms.
#[derive(Clone, Default)]
struct Draw {
    state: u64,
    used: BTreeSet<String>,
}
impl Draw {
    fn below(&mut self, n: usize) -> usize {
        self.state = self.state.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        ((z ^ (z >> 31)) % n as u64) as usize
    }
    fn minutes(&mut self, n: i64) -> i64 {
        self.below(n.max(1) as usize) as i64
    }
    /// True in `n` of five cases.
    fn fifths(&mut self, n: usize) -> bool {
        self.below(5) < n
    }
    fn unused(&mut self, mut make: impl FnMut(&mut Self) -> String) -> String {
        loop {
            let text = make(self);
            if self.used.insert(text.clone()) {
                return text;
            }
        }
    }
    fn number(&mut self, prefix: &str) -> String {
        self.unused(|rng| format!("{prefix}{}", 1000 + rng.below(9000)))
    }
    fn label(&mut self) -> String {
        self.unused(|rng| {
            let mut letter = || char::from(b'A' + rng.below(26) as u8);
            let (a, b) = (letter(), letter());
            format!("{a}{b}{}", 100 + rng.below(900))
        })
    }
    fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            let j = self.below(i + 1);
            items.swap(i, j);
        }
    }
}

/// Sites come first, then vehicles.
type Place = usize;
const NOWHERE: Place = usize::MAX;

/// All times are true UTC minutes since midnight of the first day.
#[derive(Clone, Copy, Debug)]
struct Stop {
    vehicle: Place,
    site: Place,
    arrive: i64,
    unload: i64,
    load: i64,
    leave: Option<i64>,
}

#[derive(Clone, Copy, Debug)]
struct Gap {
    site: Place,
    from: i64,
    through: i64,
}

#[derive(Clone, Copy, Debug)]
struct Unsure {
    clock: Place,
    low: i64,
    high: i64,
}

#[derive(Clone, Debug, Default)]
struct Parcel {
    number: String,
    goods: &'static str,
    /// Each label with the minute it was put on.
    labels: Vec<(i64, String)>,
    /// Each place with the minute it got there, from the booking on.
    path: Vec<(i64, Place)>,
    traits: BTreeSet<Trait>,
}

impl Parcel {
    fn place(&self, at: i64) -> Option<Place> {
        let before = self.path.iter().take_while(|(from, _)| *from <= at);
        before.last().map(|(_, place)| *place)
    }
    fn worn(&self, at: i64) -> usize {
        let before = self.labels.iter().take_while(|(from, _)| *from <= at);
        before.count().saturating_sub(1)
    }
    fn label(&self, at: i64) -> &str {
        &self.labels[self.worn(at)].1
    }
}

/// What makes a shipment worth disputing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Trait {
    /// Still where it was when a later manifest planned to take it along.
    Planned,
    /// Went aboard on a line of a correction.
    Corrected,
    /// Went aboard before the correction of its line came, though the clock at
    /// the site already showed a later time.
    Uncorrected,
    /// Handed over just before the name of the vehicle moved on.
    Renamed,
    Relabelled,
    /// Wears a label another shipment wore before.
    Reused,
    /// Many handovers and a count between them.
    Travelled,
    /// One possible place, reached without a receipt.
    Untraced,
    /// Other shipments or vehicles rule out a place its own records leave open.
    Narrowed,
    /// Taking the clocks at the middle of their ranges gives other places.
    Clocked,
    Open,
    WideOpen,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Booking,
    Relabel,
    Seen,
    Sheet,
    Receipt,
    /// A sheet of `place` that does not list the shipment.
    Absent,
    /// From here on a vehicle may take or give goods without a receipt. `place` is the stop.
    Opens,
    Closes,
}

/// One thing the records say about a shipment.
#[derive(Clone, Debug)]
struct Item {
    kind: Kind,
    clock: Place,
    at: i64,
    from: Place,
    place: Place,
    /// Which of its labels names the shipment, where the time of the record decides it.
    label: Option<usize>,
    ids: Vec<String>,
}

impl Item {
    fn shows(&self) -> bool {
        !matches!(self.kind, Kind::Absent | Kind::Opens | Kind::Closes)
    }
}

struct Scan {
    id: String,
    site: Place,
    at: i64,
    action: &'static str,
    subject: String,
    new: String,
}

struct Paper {
    id: String,
    folder: &'static str,
    text: String,
}

#[derive(Default)]
struct World {
    level: u8,
    scenario: usize,
    rng: Draw,
    first_day: i64,
    end: i64,
    /// Site names, then fleet numbers.
    places: Vec<String>,
    sites: usize,
    /// For each clock the minutes ahead of UTC, and from when on.
    clocks: Vec<Vec<(i64, i64)>>,
    unsure: Vec<Unsure>,
    /// For each vehicle its names, and from when on.
    names: Vec<Vec<(i64, String)>>,
    stops: Vec<Stop>,
    /// The `arrives` scan of each stop.
    arrivals: Vec<String>,
    gaps: Vec<Gap>,
    parcels: Vec<Parcel>,
    items: Vec<Vec<Item>>,
    minutes: BTreeSet<i64>,
    scans: Vec<Scan>,
    bookings: Vec<String>,
    receipts: Vec<String>,
    papers: Vec<Paper>,
    /// Records that only help to read others.
    neutral: BTreeSet<String>,
}

/// One course of events for a shipment, for given clocks.
#[derive(Clone, Debug)]
struct Course {
    place: Place,
    /// Handovers without a receipt: position of the next item, stop and giver.
    hidden: Vec<(usize, usize, Place)>,
}

/// One way to prove a case: each requirement is met by any of its records.
type Way = Vec<BTreeSet<String>>;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Answer {
    shipment: String,
    places: BTreeSet<String>,
    from: String,
    since: String,
    ways: Vec<Way>,
    allowed: BTreeSet<String>,
}

fn words(cell: &str) -> BTreeSet<String> {
    cell.split(|c: char| c.is_whitespace() || c == ',')
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_uppercase)
        .collect()
}

impl Answer {
    fn cited(&self, cell: &str) -> bool {
        let cited = words(cell);
        cited.is_subset(&self.allowed)
            && self
                .ways
                .iter()
                .any(|way| way.iter().all(|options| !options.is_disjoint(&cited)))
    }
}

/// What all fitting accounts say about one shipment, added up.
#[derive(Clone, Default)]
struct Tally {
    places: BTreeSet<Place>,
    /// For each starting point the records needed after it.
    after: BTreeMap<usize, BTreeSet<String>>,
    /// Starting points that may come after the last receipt.
    late: BTreeSet<usize>,
    last: BTreeSet<usize>,
    /// Giver and time of the last handover.
    moved: BTreeSet<(Option<Place>, Option<i64>)>,
}

impl World {
    /// The next minute at which nothing else happens.
    fn free(&mut self, mut at: i64) -> i64 {
        while !self.minutes.insert(at) {
            at += 1;
        }
        at
    }

    fn ahead(&self, clock: Place, at: i64) -> i64 {
        let rows = self.clocks[clock].iter();
        let row = rows.take_while(|(from, _)| *from <= at).last();
        row.map_or(0, |(_, ahead)| *ahead)
    }

    fn time(&self, at: i64) -> String {
        // Days to a civil date, counting years from March.
        let day = self.first_day + at.div_euclid(DAY) + 719_468;
        let era = day.div_euclid(146_097);
        let doe = day.rem_euclid(146_097);
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let month = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = yoe + era * 400 + i64::from(month <= 2);
        let minute = at.rem_euclid(DAY);
        format!(
            "{year}-{month:02}-{:02} {:02}:{:02}",
            doy - (153 * mp + 2) / 5 + 1,
            minute / 60,
            minute % 60
        )
    }

    /// The time as read off a clock.
    fn stamp(&self, clock: Place, at: i64) -> String {
        self.time(at + self.ahead(clock, at))
    }

    fn name(&self, vehicle: Place, at: i64) -> &str {
        let names = &self.names[vehicle - self.sites];
        let row = names.iter().take_while(|(from, _)| *from <= at).last();
        &row.expect("named from the start").1
    }

    fn sure(&self, clock: Place) -> bool {
        self.unsure.iter().all(|u| u.clock != clock)
    }

    fn generate(level: u8, scenario: usize, rng: Draw) -> Option<Self> {
        let size = usize::from(level) - 1;
        let mut w = Self {
            level,
            scenario,
            rng,
            sites: [4, 5, 5][size],
            end: [2, 2, 3][size] * DAY,
            ..Self::default()
        };
        // Some day in 2026, away from both ends.
        w.first_day = 20_454 + 20 + w.rng.minutes(320);
        let mut names = SITES;
        w.rng.shuffle(&mut names);
        w.places = names[..w.sites].iter().map(|s| s.to_string()).collect();
        for _ in 0..[2, 4, 5][size] {
            let number = w.rng.unused(|rng| format!("V{}", 11 + rng.below(89)));
            w.places.push(number);
        }
        w.drive();
        if level == 3 && !w.lose_receipts() {
            return None;
        }
        w.set_clocks();
        w.hand_over();
        if level > 1 {
            w.relabel();
        }
        if !w.paint_names() {
            return None;
        }
        w.write_papers();
        Some(w)
    }

    fn drive(&mut self) {
        for vehicle in self.sites..self.places.len() {
            let mut at = 5 * 60 + self.rng.minutes(180);
            let mut site = self.rng.below(self.sites);
            while at < self.end - 200 {
                let arrive = self.free(at);
                let length = 45 + self.rng.minutes(75);
                let late = 5 + self.rng.minutes(10);
                let unload = self.free(arrive + late);
                let late = length / 2 + self.rng.minutes(10);
                let load = self.free(unload.max(arrive + late) + 1);
                let leave = self.free(load.max(arrive + length) + 1);
                at = leave + 60 + self.rng.minutes(120);
                if at.rem_euclid(DAY) > 21 * 60 || at.rem_euclid(DAY) < 5 * 60 {
                    let next = (leave.div_euclid(DAY) + 1) * DAY;
                    at = next + 5 * 60 + self.rng.minutes(180);
                }
                let stays = at >= self.end - 200 && self.rng.fifths(2);
                self.stops.push(Stop {
                    vehicle,
                    site,
                    arrive,
                    unload,
                    load,
                    leave: (!stays).then_some(leave),
                });
                site = (site + 1 + self.rng.below(self.sites - 1)) % self.sites;
            }
        }
        self.stops.sort_by_key(|s| s.arrive);
    }

    /// Lose the receipts of a busy time at two sites on the last day.
    fn lose_receipts(&mut self) -> bool {
        for busy in [3, 2] {
            let day = self.end / DAY - 1;
            let mut best = (0, None);
            for first in &self.stops {
                let from = first.arrive - 10;
                let through = from + 270;
                let taken = self.gaps.iter().any(|g| g.site == first.site);
                if first.arrive.div_euclid(DAY) != day || taken || through > (day + 1) * DAY - 60 {
                    continue;
                }
                let there = self.stops.iter().filter(|s| {
                    s.site == first.site
                        && s.arrive < through - 15
                        && s.leave.unwrap_or(self.end) > from
                });
                let there: BTreeSet<_> = there.map(|s| s.vehicle).collect();
                if there.len() > best.0 {
                    best = (there.len(), Some((first.site, from, through)));
                }
            }
            let Some((site, from, through)) = best.1.filter(|_| best.0 >= busy) else {
                return false;
            };
            let from = self.free(from);
            let through = self.free(through);
            self.gaps.push(Gap {
                site,
                from,
                through,
            });
        }
        true
    }

    #[allow(clippy::needless_range_loop)]
    fn set_clocks(&mut self) {
        let mut ahead = [60, 120, 75, 0, -35];
        self.rng.shuffle(&mut ahead);
        for place in 0..self.places.len() {
            let minutes = match self.level {
                1 => 0,
                _ if place < self.sites => ahead[place],
                _ => [0, 0, 15, -20][self.rng.below(4)],
            };
            self.clocks.push(vec![(0, minutes)]);
        }
        if self.level == 1 {
            return;
        }
        if let Some(&gap) = self.gaps.first() {
            let there = self.stops.iter().filter(|s| {
                s.site == gap.site && s.arrive < gap.through && s.leave.is_none_or(|l| l > gap.from)
            });
            let there: Vec<_> = there.map(|s| s.vehicle).collect();
            let vehicle = there[self.rng.below(there.len())];
            for clock in [gap.site, vehicle] {
                let now = self.clocks[clock][0].1;
                self.unsure.push(Unsure {
                    clock,
                    low: now - STEP * (5 + self.rng.minutes(5)),
                    high: now + STEP * (5 + self.rng.minutes(5)),
                });
            }
        }
        // One of the other sites puts its clock forward.
        let sure: Vec<_> = (0..self.sites).filter(|&s| self.sure(s)).collect();
        let site = sure[self.rng.below(sure.len())];
        let from = DAY + 9 * 60 + self.rng.minutes(300);
        let from = self.free(from);
        let now = self.clocks[site][0].1;
        self.clocks[site].push((from, now + 60));
    }

    fn gap(&self, site: Place, at: i64) -> Option<usize> {
        self.gaps
            .iter()
            .position(|g| g.site == site && (g.from..=g.through).contains(&at))
    }

    fn hand_over(&mut self) {
        let size = usize::from(self.level) - 1;
        for _ in 0..[10, 24, 42][size] {
            let at = 120 + self.rng.minutes([400, 600, 1000][size]);
            let at = self.free(at);
            let place = self.rng.below(self.sites);
            let label = self.rng.label();
            let number = self
                .rng
                .unused(|rng| format!("SH{}", 10_000 + rng.below(90_000)));
            self.parcels.push(Parcel {
                number,
                goods: GOODS[self.rng.below(GOODS.len())],
                labels: vec![(at, label)],
                path: vec![(at, place)],
                traits: BTreeSet::new(),
            });
        }
        let mut turns: Vec<_> = self
            .stops
            .iter()
            .enumerate()
            .flat_map(|(i, s)| [(s.unload, i, false), (s.load, i, true)])
            .collect();
        turns.sort_unstable();
        let mut lost = vec![BTreeSet::new(); self.parcels.len()];
        let mut came_by = vec![None; self.parcels.len()];
        for (at, i, load) in turns {
            let stop = self.stops[i];
            let gap = self.gap(stop.site, at);
            for (p, parcel) in self.parcels.iter_mut().enumerate() {
                let (since, place) = *parcel.path.last().expect("booked");
                let moves = if load {
                    // Booked long enough to be on a manifest, however its clock is read.
                    place == stop.site
                        && since + if parcel.path.len() == 1 { 180 } else { 0 } <= at
                        && came_by[p] != Some(i)
                        && self.rng.fifths(2)
                } else {
                    place == stop.vehicle && self.rng.fifths(3)
                };
                if !moves || gap.is_some_and(|g| !lost[p].insert(g)) {
                    continue;
                }
                let to = if load { stop.vehicle } else { stop.site };
                parcel.path.push((at, to));
                came_by[p] = Some(i);
            }
        }
    }

    /// Put new labels on some shipments while they are at a site.
    fn relabel(&mut self) {
        let mut plan = Vec::new();
        let often = if self.scenario == 2 { 3 } else { 2 };
        for p in 0..self.parcels.len() {
            let path = self.parcels[p].path.clone();
            for (k, &(from, place)) in path.iter().enumerate() {
                let until = path.get(k + 1).map_or(self.end, |next| next.0);
                // On an unsure clock, a manifest could seem to name a label nobody had yet.
                let fits = place < self.sites && self.sure(place) && until - from > 60;
                if fits && self.rng.fifths(often) {
                    let at = from + 20 + self.rng.minutes(until - from - 45);
                    plan.push((self.free(at), p, place));
                }
            }
        }
        plan.sort_unstable();
        let mut last = vec![0; self.parcels.len()];
        let mut off: Vec<(i64, String)> = Vec::new();
        for (at, p, site) in plan {
            // A customer must have had time to read each label.
            if at - self.parcels[p].labels.last().expect("booked").0 < 260 || last[p] == 2 {
                continue;
            }
            last[p] += 1;
            let old = self.parcels[p].label(at).to_owned();
            let own = &self.parcels[p].labels;
            let again = off.iter().position(|(taken, label)| {
                taken + 260 <= at && own.iter().all(|(_, l)| l != label)
            });
            let new = match again.filter(|_| self.rng.fifths(3)) {
                Some(i) => {
                    self.parcels[p].traits.insert(Trait::Reused);
                    off.remove(i).1
                }
                None => self.rng.label(),
            };
            self.parcels[p].traits.insert(Trait::Relabelled);
            self.parcels[p].labels.push((at, new.clone()));
            off.push((at, old.clone()));
            let id = self.rng.number("S");
            self.scans.push(Scan {
                id,
                site,
                at,
                action: "relabel",
                subject: old,
                new,
            });
        }
    }

    /// Name the vehicles, and move a name just after a handover, before the
    /// clock of the site would say so.
    fn paint_names(&mut self) -> bool {
        let mut birds = BIRDS.to_vec();
        self.rng.shuffle(&mut birds);
        let fleet = self.places.len() - self.sites;
        for bird in birds.drain(..fleet) {
            self.names.push(vec![(0, bird.into())]);
        }
        if self.level == 1 {
            return true;
        }
        let mut changed = 0;
        let mut after = DAY / 2;
        for _ in 0..if self.scenario == 1 { 2 } else { 1 } {
            // The last handover of some shipment, so that its answer has the name in it.
            let ends = |w: &Self, at| {
                let all = w.parcels.iter();
                all.filter(|p| p.path.last().expect("booked").0 == at)
                    .count()
            };
            let turns = self.stops.iter();
            let mut turns = turns.flat_map(|&s| [(s, s.unload), (s, s.load)]);
            let found = turns.find(|(s, at)| {
                *at > after
                    && self.sure(s.site)
                    && self.ahead(s.site, *at) >= 60
                    && self.gap(s.site, *at).is_none()
                    && ends(self, *at) > 0
            });
            drop(turns);
            let Some((s, last)) = found else { break };
            let at = last + 4 + self.rng.minutes(40);
            let at = self.free(at);
            for parcel in &mut self.parcels {
                if parcel.path.last().expect("booked").0 == last {
                    parcel.traits.insert(Trait::Renamed);
                }
            }
            let one = s.vehicle - self.sites;
            let name = self.name(s.vehicle, at).to_owned();
            // A name never comes back to a vehicle that had it.
            let new: Vec<_> = (0..fleet)
                .filter(|&v| self.names[v].iter().all(|(_, n)| *n != name))
                .collect();
            let two = new[self.rng.below(new.len())];
            self.names[two].push((at, name));
            let fresh = birds.pop().expect("more names than vehicles");
            self.names[one].push((at, fresh.into()));
            changed += 1;
            after = at + DAY / 2;
        }
        // No name may depend on a clock nobody can read.
        let clear = self
            .stops
            .iter()
            .filter(|s| !self.sure(s.site))
            .all(|stop| {
                let names = &self.names[stop.vehicle - self.sites];
                let last = stop.leave.unwrap_or(self.end);
                names
                    .iter()
                    .skip(1)
                    .all(|(at, _)| *at < stop.arrive - WIDEST || *at > last + WIDEST)
            });
        changed > 0 && clear
    }

    fn write_papers(&mut self) {
        self.items = vec![vec![]; self.parcels.len()];
        for p in 0..self.parcels.len() {
            let id = self.rng.number("B");
            let (at, place) = self.parcels[p].path[0];
            self.show(
                p,
                Kind::Booking,
                place,
                at,
                NOWHERE,
                place,
                vec![id.clone()],
            );
            self.bookings.push(id);
        }
        for i in 0..self.scans.len() {
            let Scan { id, site, at, .. } = &self.scans[i];
            let (id, site, at) = (id.clone(), *site, *at);
            let worn = |p: &Parcel| p.labels.iter().skip(1).any(|(on, _)| *on == at);
            let p = self.parcels.iter().position(worn).expect("relabelled");
            self.show(p, Kind::Relabel, site, at, site, site, vec![id]);
            // It was read by its old label.
            let item = self.items[p].last_mut().expect("just added");
            item.label = item.label.map(|n| n - 1);
        }
        self.write_gates();
        self.write_plans();
        self.write_sightings();
        self.write_sheets();
        for (i, stop) in self.stops.iter().enumerate() {
            for gap in self.gaps.iter().filter(|g| g.site == stop.site) {
                let from = gap.from.max(stop.arrive);
                let through = gap.through.min(stop.leave.unwrap_or(self.end));
                if from >= through {
                    continue;
                }
                for (kind, at) in [(Kind::Opens, from), (Kind::Closes, through)] {
                    for items in &mut self.items {
                        items.push(Item {
                            kind,
                            clock: stop.site,
                            at,
                            from: NOWHERE,
                            place: i,
                            label: None,
                            ids: vec![],
                        });
                    }
                }
            }
        }
        for items in &mut self.items {
            items.sort_by_key(|item| item.at);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn show(
        &mut self,
        parcel: usize,
        kind: Kind,
        clock: Place,
        at: i64,
        from: Place,
        place: Place,
        ids: Vec<String>,
    ) {
        let label = Some(self.parcels[parcel].worn(at));
        self.items[parcel].push(Item {
            kind,
            clock,
            at,
            from,
            place,
            label,
            ids,
        });
    }

    fn write_gates(&mut self) {
        for i in 0..self.stops.len() {
            let stop = self.stops[i];
            let gates = [(Some(stop.arrive), "arrives"), (stop.leave, "leaves")];
            for (at, action) in gates {
                let Some(at) = at else { continue };
                let id = self.rng.number("S");
                if action == "arrives" {
                    self.arrivals.push(id.clone());
                }
                let subject = self.name(stop.vehicle, at).to_owned();
                self.scans.push(Scan {
                    id,
                    site: stop.site,
                    at,
                    action,
                    subject,
                    new: String::new(),
                });
            }
        }
    }

    /// Manifests with their corrections, and the receipts of what really happened.
    fn write_plans(&mut self) {
        for i in 0..self.stops.len() {
            let stop = self.stops[i];
            let (site, vehicle, at) = (stop.site, stop.vehicle, stop.load);
            let took = |w: &Self, at, place| -> Vec<usize> {
                let all = 0..w.parcels.len();
                all.filter(|&p| w.parcels[p].path.contains(&(at, place)))
                    .collect()
            };
            let off = took(self, stop.unload, site);
            if !off.is_empty() && self.gap(site, stop.unload).is_none() {
                let id = self.rng.number("R");
                let mut labels: Vec<_> = off
                    .iter()
                    .map(|&p| self.parcels[p].label(stop.unload).to_owned())
                    .collect();
                labels.sort();
                let goods = format!("labels {}", labels.join(", "));
                self.receipt(&id, stop, stop.unload, false, &goods);
                for p in off {
                    let ids = vec![id.clone()];
                    self.show(p, Kind::Receipt, site, stop.unload, vehicle, site, ids);
                }
            }

            let aboard = took(self, at, vehicle);
            let issued = at - 45 - self.rng.minutes(80);
            let mut stayed: Vec<_> = (0..self.parcels.len())
                .filter(|&p| {
                    let parcel = &self.parcels[p];
                    parcel.place(at) == Some(site) && parcel.path[0].0 + WIDEST < issued
                })
                .collect();
            self.rng.shuffle(&mut stayed);
            // Shipments that will still be there at the end make the better bait.
            stayed.sort_by_key(|&p| self.parcels[p].path.last().expect("booked").0 > at);
            let planned = stayed.len().min(1 + self.rng.below(2));
            let mut lines: Vec<_> = aboard.iter().map(|&p| (p, true)).collect();
            lines.extend(stayed.drain(..planned).map(|p| (p, false)));
            if lines.is_empty() {
                continue;
            }
            for &(p, went) in &lines {
                let parcel = &mut self.parcels[p];
                if !went && parcel.path.last().expect("booked").0 < at {
                    parcel.traits.insert(Trait::Planned);
                }
            }
            self.rng.shuffle(&mut lines);

            let number = self.rng.number("M");
            let signed = !aboard.is_empty() && self.gap(site, at).is_none();
            let ahead = self.ahead(site, at);
            // The line, the shipment it wrongly names, and when the correction came.
            let mut correction = None;
            if self.level > 1 && signed && self.sure(site) && ahead >= 60 && !stayed.is_empty() {
                let k = lines.iter().position(|(_, went)| *went).expect("signed");
                let other = stayed[0];
                let when = if self.rng.fifths(3) {
                    at + 3 + self.rng.minutes(ahead - 10)
                } else {
                    at - 3 - self.rng.minutes(35)
                };
                let label = |p: usize, t| self.parcels[p].label(t).to_owned();
                let right = lines[k].0;
                correction = Some(if when > at {
                    (k, label(right, issued), label(other, when), when)
                } else {
                    (k, label(other, issued), label(right, when), when)
                });
                let name = if when > at {
                    Trait::Uncorrected
                } else {
                    Trait::Corrected
                };
                self.parcels[right].traits.insert(name);
            }
            let to = (site + 1 + self.rng.below(self.sites - 1)) % self.sites;
            let next = self.stops[i + 1..].iter().find(|s| s.vehicle == vehicle);
            let mut text = format!(
                "# Manifest {number}\n\nVehicle: {}\nFrom: {}\nTo: {}\nPlanned departure: {} UTC\nIssued: {} UTC\n\n",
                self.name(vehicle, issued),
                self.places[site],
                self.places[next.map_or(to, |s| s.site)],
                self.time(at + 10),
                self.time(issued),
            );
            for (k, (p, _)) in lines.iter().enumerate() {
                let label = match &correction {
                    Some((line, first, ..)) if *line == k => first,
                    _ => self.parcels[*p].label(issued),
                };
                text.push_str(&format!("{}. {label}\n", k + 1));
            }
            self.papers.push(Paper {
                id: number.clone(),
                folder: MANIFESTS,
                text,
            });
            let mut counting: Vec<_> = (1..=lines.len()).map(|k| format!("{number}:{k}")).collect();
            if let Some((k, _, second, when)) = correction {
                let id = self.rng.number("M");
                let text = format!(
                    "# Correction {id}\n\nCorrects: {number}\nIssued: {} UTC\n\n1. Line {} now reads {second}\n",
                    self.time(when),
                    k + 1
                );
                if when < at {
                    counting[k] = format!("{id}:1");
                }
                self.papers.push(Paper {
                    id,
                    folder: MANIFESTS,
                    text,
                });
            }
            if !signed {
                continue;
            }
            let id = self.rng.number("R");
            let mut signed_for = Vec::new();
            for (k, &(p, went)) in lines.iter().enumerate() {
                if went {
                    signed_for.push((k + 1).to_string());
                    let ids = vec![id.clone(), counting[k].clone()];
                    self.show(p, Kind::Receipt, site, at, site, vehicle, ids);
                    // The manifest names it, by the label of an earlier time.
                    self.items[p].last_mut().expect("just added").label = None;
                }
            }
            let goods = format!("{number} lines {}", signed_for.join(", "));
            self.receipt(&id, stop, at, true, &goods);
        }
    }

    fn receipt(&mut self, id: &str, stop: Stop, at: i64, load: bool, goods: &str) {
        let site = self.places[stop.site].as_str();
        let vehicle = self.name(stop.vehicle, at);
        let (from, to) = if load {
            (site, vehicle)
        } else {
            (vehicle, site)
        };
        let time = self.stamp(stop.site, at);
        let row = format!("{id}\t{site}\t{time}\t{from}\t{to}\t{goods}\n");
        self.receipts.push(row);
    }

    fn write_sightings(&mut self) {
        for p in 0..self.parcels.len() {
            for _ in 0..self.rng.below(if self.level == 3 { 2 } else { 3 }) {
                let booked = self.parcels[p].path[0].0;
                let at = booked + 10 + self.rng.minutes(self.end - booked - 30);
                let at = self.free(at);
                let site = self.parcels[p].place(at).expect("booked by then");
                if site >= self.sites {
                    continue;
                }
                let id = self.rng.number("S");
                self.scans.push(Scan {
                    id: id.clone(),
                    site,
                    at,
                    action: "seen",
                    subject: self.parcels[p].label(at).into(),
                    new: String::new(),
                });
                self.show(p, Kind::Seen, site, at, site, site, vec![id]);
            }
        }
    }

    fn write_sheets(&mut self) {
        let mut plan = Vec::new();
        for place in 0..self.places.len() {
            // Everybody counts early on the second day, and some again later.
            plan.push((place, DAY + 100 + self.rng.minutes(120)));
            let again = if self.level == 3 { 1 } else { 3 };
            if self.rng.fifths(again) {
                let from = DAY + 12 * 60;
                plan.push((place, from + self.rng.minutes(self.end - from - 30)));
            }
        }
        // Drivers check their load around their stop, by their own clock.
        let mut telling = self.telling_delay();
        for gap in &self.gaps {
            for stop in self.stops.iter().filter(|s| s.site == gap.site) {
                let there = stop.arrive < gap.through && stop.leave.is_none_or(|l| l > gap.from);
                if !there {
                    continue;
                }
                if self.sure(stop.vehicle)
                    && !self.sure(stop.site)
                    && let Some(leave) = stop.leave
                    && let Some(delay) = telling.take()
                {
                    plan.push((stop.vehicle, leave + delay));
                } else if !self.sure(stop.vehicle) || self.rng.fifths(1) {
                    let edge = if self.rng.fifths(3) {
                        stop.leave.unwrap_or(stop.load)
                    } else {
                        stop.arrive
                    };
                    plan.push((stop.vehicle, edge - 45 + self.rng.minutes(90)));
                }
            }
        }
        for (place, at) in plan {
            let at = self.free(at);
            let id = self.rng.number("C");
            let mut there: Vec<_> = (0..self.parcels.len())
                .filter(|&p| self.parcels[p].place(at) == Some(place))
                .collect();
            self.rng.shuffle(&mut there);
            let mut text = format!(
                "# Count sheet {id}\n\nPlace: {}\nTime: {}\n\n",
                self.places[place],
                self.stamp(place, at)
            );
            for (k, &p) in there.iter().enumerate() {
                let line = format!("{id}:{}", k + 1);
                text.push_str(&format!("{}. {}\n", k + 1, self.parcels[p].label(at)));
                self.show(p, Kind::Sheet, place, at, place, place, vec![line]);
            }
            if there.is_empty() {
                text.push_str("Nothing there.\n");
            }
            for p in (0..self.parcels.len()).filter(|p| !there.contains(p)) {
                self.show(p, Kind::Absent, place, at, place, place, vec![]);
                self.items[p].last_mut().expect("just added").label = None;
            }
            self.papers.push(Paper {
                id,
                folder: COUNTS,
                text,
            });
        }
    }

    /// How long after a stop at the site with the unsure clock a count is still
    /// surely later than the stop, but only because of the drives of all vehicles.
    fn telling_delay(&self) -> Option<i64> {
        let site = self.unsure.first()?.clock;
        let readings = self.readings();
        let latest = readings.iter().map(|r| r[site]).max()?;
        let fits = readings.iter().filter(|r| self.drivable(r));
        let delay = fits.map(|r| r[site]).max()? + 2;
        (delay < latest).then_some(delay)
    }

    /// Every reading of the clocks, as minutes to add to the true times by clock.
    fn readings(&self) -> Vec<Vec<i64>> {
        let mut out = vec![vec![0; self.places.len()]];
        for unsure in &self.unsure {
            let now = self.clocks[unsure.clock][0].1;
            let mut next = Vec::new();
            for reading in &out {
                let mut ahead = unsure.low;
                while ahead <= unsure.high {
                    let mut reading = reading.clone();
                    reading[unsure.clock] = now - ahead;
                    next.push(reading);
                    ahead += STEP;
                }
            }
            out = next;
        }
        out
    }

    /// Whether every vehicle can have made its stops.
    fn drivable(&self, reading: &[i64]) -> bool {
        (self.sites..self.places.len()).all(|vehicle| {
            let mut stops: Vec<_> = self
                .stops
                .iter()
                .filter(|s| s.vehicle == vehicle)
                .map(|s| {
                    let by = reading[s.site];
                    (s.arrive + by, s.leave.map_or(i64::MAX, |leave| leave + by))
                })
                .collect();
            stops.sort_unstable();
            stops
                .windows(2)
                .all(|pair| pair[0].1.saturating_add(DRIVE) <= pair[1].0)
        })
    }

    /// Items in the order of a reading. `reverse` turns around those of the same minute.
    fn order(items: &[Item], reading: &[i64], reverse: bool) -> Vec<(i64, usize)> {
        let mut order: Vec<_> = items
            .iter()
            .enumerate()
            .map(|(i, item)| (item.at + reading[item.clock], i))
            .collect();
        order.sort_unstable_by_key(|&(at, i)| (at, if reverse { usize::MAX - i } else { i }));
        order
    }

    /// Every course that fits the records about one shipment, in the given order.
    fn courses(&self, items: &[Item], order: &[(i64, usize)]) -> Vec<Course> {
        let mut courses = vec![Course {
            place: NOWHERE,
            hidden: vec![],
        }];
        let mut open: Vec<usize> = Vec::new();
        let mut worn = 0;
        let mut now = i64::MIN;
        for (pos, &(at, i)) in order.iter().enumerate() {
            if at > now {
                let mut more = Vec::new();
                for &s in &open {
                    let stop = self.stops[s];
                    for course in &courses {
                        // One period per site, and one handover per period.
                        let used = course
                            .hidden
                            .iter()
                            .any(|&(_, h, _)| self.stops[h].site == stop.site);
                        let to = match course.place {
                            place if place == stop.site => stop.vehicle,
                            place if place == stop.vehicle => stop.site,
                            _ => continue,
                        };
                        if !used {
                            let mut course = course.clone();
                            course.hidden.push((pos, s, course.place));
                            course.place = to;
                            more.push(course);
                        }
                    }
                }
                courses.extend(more);
            }
            now = at;
            let item = &items[i];
            if item.label.is_some_and(|label| label != worn) {
                return vec![];
            }
            match item.kind {
                Kind::Opens => open.push(item.place),
                Kind::Closes => open.retain(|s| *s != item.place),
                Kind::Absent => courses.retain(|c| c.place != item.place),
                Kind::Booking | Kind::Receipt => {
                    courses.retain(|c| c.place == item.from);
                    courses.iter_mut().for_each(|c| c.place = item.place);
                }
                Kind::Relabel | Kind::Seen | Kind::Sheet => {
                    courses.retain(|c| c.place == item.place);
                }
            }
            worn += usize::from(item.kind == Kind::Relabel);
            if courses.is_empty() {
                break;
            }
        }
        courses
    }

    fn count(&self, tally: &mut Tally, items: &[Item], order: &[(i64, usize)], course: &Course) {
        tally.places.insert(course.place);
        let kind = |&(_, (_, i)): &(usize, &(i64, usize))| items[*i].kind;
        let line = || order.iter().enumerate();
        let receipt = line().rfind(|x| kind(x) == Kind::Receipt);
        let hidden = course.hidden.last();
        tally.moved.insert(match (receipt, hidden) {
            (Some((pos, _)), Some(&(next, _, from))) if next > pos => (Some(from), None),
            (None, Some(&(.., from))) => (Some(from), None),
            (Some((_, &(_, i))), _) => {
                let item = &items[i];
                (Some(item.from), self.sure(item.clock).then_some(item.at))
            }
            (None, None) => (None, None),
        });
        let last = line().rfind(|(_, (_, i))| items[*i].shows());
        tally.last.extend(last.map(|(_, &(_, i))| i));
        for (pos, &(_, start)) in line() {
            if !matches!(items[start].kind, Kind::Booking | Kind::Sheet) {
                continue;
            }
            let needs = tally.after.entry(start).or_default();
            for &(_, i) in &order[pos + 1..] {
                if items[i].kind == Kind::Receipt {
                    needs.extend(items[i].ids.iter().cloned());
                }
            }
            for &(next, stop, _) in &course.hidden {
                if next > pos {
                    needs.insert(self.arrivals[stop].clone());
                }
            }
            if items[start].kind == Kind::Sheet && receipt.is_none_or(|(last, _)| last < pos) {
                tally.late.insert(start);
            }
        }
    }

    /// Whether a reading takes every clock at the middle of its range.
    fn middle(&self, reading: &[i64]) -> bool {
        self.unsure.iter().all(|u| {
            let middle = u.low + (u.high - u.low) / STEP / 2 * STEP;
            reading[u.clock] == self.clocks[u.clock][0].1 - middle
        })
    }

    /// The answer for every shipment, and what it depends on.
    fn solve(&self, reverse: bool) -> Vec<(Answer, BTreeSet<Trait>)> {
        let mut tallies = vec![Tally::default(); self.parcels.len()];
        let mut alone = vec![BTreeSet::new(); self.parcels.len()];
        let mut middle = alone.clone();
        // Most readings leave most shipments with the same order of records, and
        // only the order matters. Each order is followed and counted once.
        let mut known = vec![BTreeMap::new(); self.parcels.len()];
        for reading in self.readings() {
            let mut keys = Vec::new();
            for (p, items) in self.items.iter().enumerate() {
                let order = Self::order(items, &reading, reverse);
                let mut before = i64::MIN;
                let key: Vec<_> = order
                    .iter()
                    .map(|&(at, i)| (i, std::mem::replace(&mut before, at) == at))
                    .collect();
                if !known[p].contains_key(&key) {
                    let courses = self.courses(items, &order);
                    alone[p].extend(courses.iter().map(|c| c.place));
                    known[p].insert(key.clone(), (order, courses, false));
                }
                keys.push(key);
            }
            let dead = |(p, key): (usize, &Vec<_>)| known[p][key].1.is_empty();
            if !self.drivable(&reading) || keys.iter().enumerate().any(dead) {
                continue;
            }
            let middling = self.middle(&reading);
            for (p, key) in keys.iter().enumerate() {
                let (order, courses, counted) = known[p].get_mut(key).expect("just added");
                if middling {
                    middle[p].extend(courses.iter().map(|c| c.place));
                }
                if !std::mem::replace(counted, true) {
                    for course in courses.iter() {
                        self.count(&mut tallies[p], &self.items[p], order, course);
                    }
                }
            }
        }
        let all = tallies.iter().enumerate();
        all.map(|(p, tally)| {
            let mut traits = BTreeSet::new();
            for (places, name) in [(&alone[p], Trait::Narrowed), (&middle[p], Trait::Clocked)] {
                if !places.is_empty() && *places != tally.places {
                    traits.insert(name);
                }
            }
            (self.answer(p, tally), traits)
        })
        .collect()
    }

    fn answer(&self, p: usize, tally: &Tally) -> Answer {
        let items = &self.items[p];
        let identity: BTreeSet<&String> = items
            .iter()
            .filter(|i| matches!(i.kind, Kind::Booking | Kind::Relabel))
            .flat_map(|i| &i.ids)
            .collect();
        let one = |id: &String| BTreeSet::from([id.clone()]);
        let mut allowed = self.neutral.clone();
        for item in items {
            allowed.extend(item.ids.iter().cloned());
        }
        let mut ways = Vec::new();
        for (&start, needs) in &tally.after {
            allowed.extend(needs.iter().cloned());
            if tally.late.contains(&start) {
                continue;
            }
            let ids = identity.iter().copied().chain(&items[start].ids);
            let mut way: Way = ids.chain(needs).map(one).collect();
            if self.level == 3 {
                way.push(
                    tally
                        .last
                        .iter()
                        .map(|&i| items[i].ids[0].clone())
                        .collect(),
                );
            }
            ways.push(way);
        }
        let givers: BTreeSet<_> = tally.moved.iter().map(|m| m.0).collect();
        let from = match givers.first() {
            Some(Some(place)) if givers.len() == 1 => self.places[*place].clone(),
            _ => "-".into(),
        };
        let since = match tally.moved.first() {
            Some((_, Some(at))) if tally.moved.len() == 1 => self.time(*at),
            _ => "-".into(),
        };
        Answer {
            shipment: self.parcels[p].number.clone(),
            places: tally
                .places
                .iter()
                .map(|&i| self.places[i].to_ascii_uppercase())
                .collect(),
            from,
            since,
            ways,
            allowed,
        }
    }

    /// A label and a time to read it that name the shipment beyond doubt.
    fn reading_of(&mut self, p: usize) -> Option<(String, i64)> {
        let labels = &self.parcels[p].labels;
        let mut spans: Vec<_> = labels
            .iter()
            .enumerate()
            .map(|(k, (from, label))| {
                let until = labels.get(k + 1).map_or(self.end, |next| next.0);
                (from + WIDEST + 10, until - WIDEST - 10, label.clone())
            })
            .filter(|(from, until, _)| from < until)
            .collect();
        // A label with two bearers is the better question.
        let shared = |label: &str| {
            let all = self.parcels.iter().flat_map(|p| &p.labels);
            all.filter(|(_, l)| l == label).count() > 1
        };
        if spans.iter().any(|(.., label)| shared(label)) {
            spans.retain(|(.., label)| shared(label));
        }
        if spans.is_empty() {
            return None;
        }
        let (from, until, label) = spans.swap_remove(self.rng.below(spans.len()));
        Some((label, from + self.rng.minutes(until - from)))
    }

    /// What the cases must have among them, how many there are, and how many at
    /// least have several possible places.
    fn wanted(&self) -> (&'static [Trait], usize, usize) {
        use Trait::*;
        match self.level {
            1 => (&[Planned], 1, 0),
            2 => (
                &[
                    Planned,
                    Corrected,
                    Uncorrected,
                    Renamed,
                    Relabelled,
                    Reused,
                    Travelled,
                ],
                9,
                0,
            ),
            _ => (
                &[
                    Planned,
                    Corrected,
                    Uncorrected,
                    Renamed,
                    Reused,
                    Travelled,
                    Untraced,
                    Narrowed,
                    Clocked,
                    WideOpen,
                ],
                16,
                6,
            ),
        }
    }

    /// Choose the shipments to ask about, or give up on this world.
    fn disputes(&mut self) -> Option<BTreeSet<usize>> {
        use Trait::{Open, Travelled};
        let (needed, count, open) = self.wanted();
        let mut all: Vec<_> = (0..self.parcels.len()).collect();
        self.rng.shuffle(&mut all);
        if self.level == 1 {
            all.retain(|&p| self.parcels[p].traits.contains(&Travelled));
        }
        let mut chosen = BTreeSet::new();
        let has = |w: &Self, p: usize, t: Trait| w.parcels[p].traits.contains(&t);
        for &want in needed {
            if !chosen.iter().any(|&p| has(self, p, want)) {
                chosen.insert(*all.iter().find(|&&p| has(self, p, want))?);
            }
        }
        let undecided = |w: &Self, chosen: &BTreeSet<usize>| {
            chosen.iter().filter(|&&p| has(w, p, Open)).count()
        };
        for &p in &all {
            if undecided(self, &chosen) < open && has(self, p, Open) {
                chosen.insert(p);
            }
        }
        if undecided(self, &chosen) < open {
            return None;
        }
        for &p in &all {
            if chosen.len() < count && !has(self, p, Open) {
                chosen.insert(p);
            }
        }
        (chosen.len() == count).then_some(chosen)
    }

    /// Files and answers, or nothing if this world does not ask enough.
    fn finish(mut self, outcomes: &[String]) -> Result<Option<(Files, BTreeMap<String, Answer>)>> {
        for prefix in ["N", "K", "L"] {
            let count = match prefix {
                "N" => self.names.iter().map(Vec::len).sum(),
                "K" => self.clocks.iter().map(Vec::len).sum(),
                _ => self.gaps.len(),
            };
            for _ in 0..count {
                let id = self.rng.number(prefix);
                self.neutral.insert(id);
            }
        }
        // Solving takes time, so look first at what the world itself must have.
        let (needed, ..) = self.wanted();
        let early = [
            Trait::Planned,
            Trait::Corrected,
            Trait::Uncorrected,
            Trait::Renamed,
            Trait::Reused,
        ];
        let lacks = |t: &Trait| self.parcels.iter().all(|p| !p.traits.contains(t));
        if needed.iter().any(|t| early.contains(t) && lacks(t)) {
            return Ok(None);
        }
        let answers = self.solve(false);
        for (parcel, (answer, _)) in self.parcels.iter().zip(&answers) {
            let (_, place) = *parcel.path.last().expect("booked");
            let place = self.places[place].to_ascii_uppercase();
            ensure!(answer.places.contains(&place), "the truth does not fit");
        }
        for (p, (answer, traits)) in answers.iter().enumerate() {
            self.parcels[p].traits.extend(traits);
            let hidden = answer.from != "-" && answer.since == "-";
            let untraced = hidden && {
                let last = self.parcels[p].path.last().expect("booked").0;
                let mut items = self.items[p].iter();
                !items.any(|i| i.kind == Kind::Receipt && i.at == last)
            };
            let handed = self.items[p].iter().filter(|i| i.kind == Kind::Receipt);
            let travelled = handed.count() >= 3 && answer.ways.len() > 1;
            // A later record that shows it aboard would give the name away.
            let last = self.items[p].iter().rfind(|i| i.shows()).expect("booked");
            if answer.from.starts_with(|c| c != 'V') && last.kind != Kind::Receipt {
                self.parcels[p].traits.remove(&Trait::Renamed);
            }
            let single = answer.places.len() == 1;
            if !single {
                self.parcels[p].traits.remove(&Trait::Planned);
            }
            for (is, name) in [
                (single && untraced, Trait::Untraced),
                (single && travelled, Trait::Travelled),
                (!single, Trait::Open),
                (answer.places.len() > 2, Trait::WideOpen),
            ] {
                if is {
                    self.parcels[p].traits.insert(name);
                }
            }
        }
        let Some(chosen) = self.disputes() else {
            return Ok(None);
        };
        // No answer may depend on two records of the same minute.
        if answers != self.solve(true) {
            return Ok(None);
        }
        let mut cases = BTreeMap::new();
        let mut rows = BTreeMap::new();
        for p in chosen {
            let Some((label, at)) = self.reading_of(p) else {
                return Ok(None);
            };
            let case = self.rng.unused(|rng| format!("Q{}", 100 + rng.below(900)));
            let row = format!("{case}\t{label}\t{}\n", self.time(at));
            rows.insert(case.clone(), row);
            cases.insert(case, answers[p].0.clone());
        }
        let rows: String = rows.into_values().collect();
        let mut files = self.files(outcomes);
        files.insert(DISPUTES.into(), format!("case\tlabel\tread\n{rows}").into());
        Ok(Some((files, cases)))
    }

    fn files(&self, outcomes: &[String]) -> Files {
        let table = |header: &str, mut rows: Vec<String>| {
            rows.sort();
            format!("{header}\n{}", rows.concat()).into_bytes()
        };
        let mut neutral = self.neutral.iter();
        // Sorted, so clocks (K) come first, then lost receipts (L) and names (N).
        let mut id = || neutral.next().expect("one number per line").as_str();

        let mut clocks = Vec::new();
        for (clock, rows) in self.clocks.iter().enumerate() {
            for (k, (from, ahead)) in rows.iter().enumerate() {
                let from = if k == 0 { "-".into() } else { self.time(*from) };
                let unsure = self.unsure.iter().find(|u| u.clock == clock);
                let ahead = unsure.map_or(ahead.to_string(), |u| format!("{}..{}", u.low, u.high));
                let place = &self.places[clock];
                clocks.push(format!("{}\t{place}\t{from}\t{ahead}\n", id()));
            }
        }
        let mut lost = Vec::new();
        for gap in &self.gaps {
            lost.push(format!(
                "{}\t{}\t{}\t{}\n",
                id(),
                self.places[gap.site],
                self.stamp(gap.site, gap.from),
                self.stamp(gap.site, gap.through)
            ));
        }
        let mut vehicles = Vec::new();
        for (v, names) in self.names.iter().enumerate() {
            for (k, (from, name)) in names.iter().enumerate() {
                let from = if k == 0 { "-".into() } else { self.time(*from) };
                let until = names.get(k + 1).map_or("-".into(), |n| self.time(n.0));
                let number = &self.places[self.sites + v];
                vehicles.push(format!("{}\t{name}\t{number}\t{from}\t{until}\n", id()));
            }
        }
        let bookings = self.parcels.iter().zip(&self.bookings).map(|(p, id)| {
            let (at, site) = p.path[0];
            format!(
                "{id}\t{}\t{}\t{}\t{}\t{}\n",
                p.number,
                p.goods,
                p.labels[0].1,
                self.places[site],
                self.stamp(site, at)
            )
        });
        let receipts = self.receipts.clone();
        let mut files = Files::from([
            (
                TASK_FILE.into(),
                task(self.level, &self.time(self.end), outcomes).into_bytes(),
            ),
            (RULES.into(), rules(self.level).into_bytes()),
            (
                BOOKINGS.into(),
                table(
                    "record\tshipment\tgoods\tlabel\tsite\ttime",
                    bookings.collect(),
                ),
            ),
            (
                RECEIPTS.into(),
                table("record\tsite\ttime\tfrom\tto\tgoods", receipts),
            ),
            (
                CLOCKS.into(),
                table("record\tclock\tfrom\tminutes ahead of UTC", clocks),
            ),
            (
                VEHICLES.into(),
                table("record\tname\tvehicle\tfrom\tuntil", vehicles),
            ),
        ]);
        if !lost.is_empty() {
            files.insert(LOST.into(), table("record\tsite\tfrom\tthrough", lost));
        }
        for (site, name) in self.places[..self.sites].iter().enumerate() {
            let mut scans: Vec<_> = self.scans.iter().filter(|s| s.site == site).collect();
            // Only the easy level has its scans in the order they were made.
            if self.level == 1 {
                scans.sort_by_key(|s| s.at);
            } else {
                scans.sort_by_key(|s| &s.id);
            }
            let mut text = String::from("record\ttime\taction\tsubject\tnew label\n");
            for s in scans {
                let time = self.stamp(site, s.at);
                let (id, action, subject, new) = (&s.id, s.action, &s.subject, &s.new);
                text.push_str(&format!("{id}\t{time}\t{action}\t{subject}\t{new}\n"));
            }
            files.insert(format!("{SCANS}{name}.tsv"), text.into_bytes());
        }
        for paper in &self.papers {
            let name = format!("{}{}.md", paper.folder, paper.id);
            files.insert(name, paper.text.clone().into_bytes());
        }
        files
    }
}

#[derive(Clone, Debug)]
pub struct DispatchIncident {
    seed: u64,
    manifest: Manifest,
    visible: Files,
    expected: BTreeMap<String, Answer>,
}

impl DispatchIncident {
    pub fn new(level: u8, seed: u64) -> Result<Self> {
        ensure!((1..=3).contains(&level), "R2 level must be 1, 2, or 3");
        let scenario = (seed % 3) as usize;
        let graded = if level == 3 { 6 } else { 4 };
        let essential: Vec<_> = OUTCOMES[..graded].iter().map(|s| s.to_string()).collect();
        let mut rng = Draw {
            state: seed ^ (u64::from(level) << 60) ^ 0x7232_0000,
            used: BTreeSet::new(),
        };
        let mut found = None;
        for _ in 0..5000 {
            // Each attempt gets a state of its own from the same stream.
            let state = (rng.below(1 << 31) as u64) << 31 | rng.below(1 << 31) as u64;
            let draw = Draw {
                state,
                used: BTreeSet::new(),
            };
            if let Some(world) = World::generate(level, scenario, draw) {
                found = world.finish(&essential)?;
            }
            if found.is_some() {
                break;
            }
        }
        let Some((visible, expected)) = found else {
            anyhow::bail!("no incident worth asking about");
        };
        let manifest = Manifest {
            v: 1,
            edition: catalog::EDITION.into(),
            panel: Panel::Public,
            batch: "r2".into(),
            seed_commit: digest(format!("roomia-modeltest:r2:v1:{level}:{seed}").as_bytes()),
            problem: PROBLEM_ID.into(),
            cluster: CLUSTERS[scenario].into(),
            category: Category::Analyze,
            family: Family::Read,
            level,
            skilled_minutes: [15, 60, 240][level as usize - 1],
            generator: "r2-dispatch-incident-gen@1".into(),
            checker: "r2-dispatch-incident-check@1".into(),
            input_sha256: input_hash(&visible)?,
            runtime: None,
            entry: None,
            // Read claims separately so malformed metadata cannot prevent collection.
            write: vec![TABLE.into()],
            limits: Limits {
                wall_ms: 5000,
                cpu_ms: 2000,
                memory_mib: 64,
                pids: 1,
                output_bytes: MAX_OUTPUT_BYTES,
            },
            essential,
            optional: vec![],
        };
        manifest.validate()?;
        Ok(Self {
            seed,
            manifest,
            visible,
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
    pub fn case_count(&self) -> usize {
        self.expected.len()
    }
    pub fn grade_workspace(&self, root: &Path, run: Run) -> Result<Bundle> {
        grade(self, root, run, read_claims(root))
    }
}

const COLUMNS: [&str; 6] = ["case", "shipment", "location", "from", "since", "sources"];

/// Rows in the order of `COLUMNS`. A missing or repeated column reads as
/// empty cells, so that it fails only the outcomes that need it.
fn rows(bytes: Option<&[u8]>) -> Option<Vec<[&str; 6]>> {
    let text = std::str::from_utf8(bytes?).ok()?;
    let mut lines = text
        .trim_start_matches('\u{feff}')
        .lines()
        .filter(|s| !s.trim().is_empty());
    let header: Vec<_> = lines.next()?.split('\t').map(str::trim).collect();
    let order = COLUMNS.map(|field| {
        let mut found = (0..header.len()).filter(|&i| header[i].eq_ignore_ascii_case(field));
        let first = found.next()?;
        found.next().is_none().then_some(first)
    });
    let rows = lines.map(|line| {
        let cells: Vec<_> = line.split('\t').map(str::trim).collect();
        order.map(|i| i.and_then(|i| cells.get(i).copied()).unwrap_or(""))
    });
    Some(rows.collect())
}

fn checks(expected: &BTreeMap<String, Answer>, bytes: Option<&[u8]>) -> [bool; 6] {
    let Some(rows) = rows(bytes) else {
        return [false; 6];
    };
    let mut ok = [true; 6];
    let mut judge = |answer: &Answer, [shipment, location, from, since, sources]: [&str; 5]| {
        ok[0] &= shipment.eq_ignore_ascii_case(&answer.shipment);
        let located = words(location) == answer.places;
        let proved = answer.cited(sources);
        if answer.places.len() == 1 {
            ok[1] &= located;
            ok[2] &= from.eq_ignore_ascii_case(&answer.from) && since == answer.since;
            ok[3] &= proved;
        } else {
            ok[4] &= located;
            ok[5] &= proved;
        }
    };
    let mut seen = BTreeSet::new();
    let mut stray = false;
    for [case, cells @ ..] in rows {
        let case = case.to_ascii_uppercase();
        match expected.get(&case) {
            Some(answer) => judge(answer, cells),
            None => stray = true,
        }
        stray |= !seen.insert(case);
    }
    for (case, answer) in expected {
        if !seen.contains(case) {
            judge(answer, [""; 5]);
        }
    }
    ok[0] &= !stray;
    ok
}

impl Problem for DispatchIncident {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
    fn visible_files(&self) -> Files {
        self.visible.clone()
    }
    fn check(&self, session: &mut Session<'_>) -> Result<Outcomes> {
        let verdicts = checks(&self.expected, session.file(TABLE))
            .map(|ok| if ok { Verdict::Pass } else { Verdict::Fail });
        Ok(self.essential().iter().cloned().zip(verdicts).collect())
    }
}
