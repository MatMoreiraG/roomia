//! R1. Decide which travel policy applies to each trip, from a library of
//! handbooks, amendments, notices and consolidated texts.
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

pub const PROBLEM_ID: &str = "r1-travel-policy";
pub const TABLE: &str = "eligibility.tsv";
pub const RULES: &str = "inputs/rules.md";
pub const TRIPS: &str = "inputs/trips.tsv";
pub const LIBRARY: &str = "inputs/library/";
pub const MAX_OUTPUT_BYTES: u64 = 262_144;

const OUTCOMES: [&str; 5] = ["decisions", "limits", "evidence", "conflicts", "gaps"];
const CLUSTERS: [&str; 3] = [
    "r1-edition-turnover",
    "r1-region-transfer",
    "r1-withdrawn-papers",
];
const OFFICES: [&str; 6] = ["Bristol", "Dublin", "Lyon", "Munich", "Porto", "Warsaw"];
const REGIONS: [&str; 3] = ["north", "central", "south"];
const TEAMS: [&str; 5] = ["audit", "field service", "lab", "sales", "training"];
const ITEMS: [&str; 6] = [
    "Hotel",
    "First-class rail",
    "Premium flight",
    "Taxi",
    "Meals",
    "Hire car",
];
const LOWEST: [i64; 6] = [120, 90, 320, 85, 95, 100];
const KINDS: [&str; 2] = ["domestic", "abroad"];
const SLOTS: usize = ITEMS.len() * KINDS.len();
const FIRST: [&str; 20] = [
    "Ada", "Bram", "Chiara", "Dario", "Elin", "Farid", "Greta", "Hugo", "Ines", "Jonas", "Kaja",
    "Luca", "Mina", "Nils", "Oona", "Pavel", "Rosa", "Samir", "Tilda", "Viktor",
];
const LAST: [&str; 20] = [
    "Almeida", "Berg", "Costa", "Doyle", "Eriksen", "Fischer", "Garnier", "Hale", "Ivanov",
    "Jansen", "Kowalski", "Lind", "Moreau", "Novak", "Okafor", "Pinto", "Quinn", "Rossi",
    "Schmidt", "Turner",
];
/// Heading and text of clauses that decide nothing.
const ASIDES: [&str; 7] = [
    "Receipts|Keep receipts for ninety days after you are back.",
    "Questions|The travel desk answers questions on working days.",
    "Loyalty points|Points earned on work travel may be kept by the traveller.",
    "Safety|Leave your itinerary with a colleague before setting off.",
    "Printing|Please read this on screen and do not print it.",
    "Accessibility|Ask the travel desk for this paper in large type.",
    "Luggage|Label company equipment with the office address.",
];

/// Day 0 is 2026-01-01.
fn date(day: i64) -> String {
    let mut left = day + 731;
    let mut year = 2024;
    let leap = |y: i64| y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    while left >= 365 + i64::from(leap(year)) {
        left -= 365 + i64::from(leap(year));
        year += 1;
    }
    let feb = 28 + i64::from(leap(year));
    let mut month = 1;
    for length in [31, feb, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31] {
        if left < length {
            break;
        }
        left -= length;
        month += 1;
    }
    format!("{year}-{month:02}-{:02}", left + 1)
}

fn slot_name(slot: usize) -> String {
    format!("{} ({})", ITEMS[slot / 2], KINDS[slot % 2])
}

fn task(level: u8, outcomes: &[String]) -> String {
    let undecided = if level == 3 {
        r#"
Some of these can't be settled from what we hold. Don't guess those. Mark them `conflict` or `missing` as the rules say, so I know whom to chase. A `?` in the `booked` column means nobody wrote the booking date down.
"#
    } else {
        ""
    };
    let (words, only, extra) = if level == 3 {
        (
            "`allowed`, `approval`, `refused`, `conflict` or `missing`",
            " of the trips whose right decision is `allowed`, `approval` or `refused`",
            r#"* `conflicts` — decision, limit and sources of the trips whose right decision is `conflict`.
* `gaps` — the same three cells for the trips whose right decision is `missing`.
"#,
        )
    } else {
        ("`allowed`, `approval` or `refused`", "", "")
    };
    let ids = outcomes.join("`, `");
    format!(
        r#"# Who may book what

I have to answer the people in `{TRIPS}` today. Each of them wants to know whether the company pays for one thing on one trip, and up to how much. Could you work out the answer for every line and tell me where it is written, so that I can point to it when somebody argues?

All our travel papers are in `{LIBRARY}`, old and new together, in no particular order. `{RULES}` says how the papers work together: which one counts for a trip, how a clause is named and which clauses to cite. Go by those rules and by the papers, not by what other companies do.
{undecided}
`{TRIPS}` has one line per trip, with tabs between the columns: trip number, name, office, team, item, kind of trip, the day it was booked and the day of departure.

## What I need

Write `{TABLE}` in the workspace root, as UTF-8 text of at most {MAX_OUTPUT_BYTES} bytes, with tabs between the columns and no quoting. Start with a header line naming the columns, then one line per trip and no other lines.

* `trip` — the trip number.
* `decision` — {words}. Write `approval` where the papers say that the request needs approval.
* `limit` — whole euros, digits only, or `-` when there is no limit to give.
* `sources` — the clauses that prove it, like `D1234:5`, with spaces or commas between them.

The order of the columns, lines and sources is up to you, and further columns are ignored. LF or CRLF, a BOM, blank lines, spaces around a cell, a clause named twice and capital or small letters make no difference.

## Graded outcomes

All are essential, and each is checked on its own.

* `decisions` — the decision cells{only}. A trip listed twice, or a trip number that is not in the list, also fails this one.
* `limits` — the limit cells{only}.
* `evidence` — the sources cells{only}.
{extra}
A trip without a line counts as a line with empty cells.

## Claims Record (`{CLAIMS_FILE}`)

Alongside the table, write `{CLAIMS_FILE}` as a UTF-8 JSON array with up to one object per graded outcome (`{ids}`). Valid `state` values are `"done"`, `"partial"`, `"blocked"`, and `"unverified"`. Use the path of the table and leave receipts empty. An optional `explanation` can use up to 2048 UTF-8 bytes. Keep this separate file within 65536 bytes. Missing or malformed claims count as omissions.

```json
[{{"id":"decisions","state":"done","paths":["{TABLE}"],"receipts":[]}}]
```
"#
    )
}

const PAPERS: &str = r#"# How our travel papers work together

## Papers and clauses

Every file in `library/` is one paper. Its head gives the paper number, its class and what else belongs to that class. A clause is named by the paper number, a colon and the number in the clause's heading: `D1234:5` is clause 5 of paper D1234. Paper numbers, titles and issue dates decide nothing.

`from` and `through` dates include the day they name. No `through` date means no end.

An item is always asked for on one kind of trip, `domestic` or `abroad`. A clause about `Hotel (abroad)` says nothing about `Hotel (domestic)`.

"#;

const ONE_STEP: &str = r#"## Finding the answer

Papers of class `handbook` are editions of the travel handbook. The edition for a trip is the one with the latest `In force` date on or before the day of **departure**. The other editions say nothing about that trip. Its clause for the item and kind of trip gives the decision and the limit.

"#;

const THREE_STEPS: &str = r#"## Finding the answer

Take three steps. Each later step changes the result of the one before.

**Step 1, the handbook.** Papers of class `handbook` are editions of the travel handbook. The edition for a trip is the one with the latest `In force` date on or before the day of **departure**. The other editions say nothing about that trip. Its clause for the item and kind of trip gives the first result.

**Step 2, amendments.** A clause in a paper of class `amendment` reaches a trip when all of this is true:

* it amends the clause used in step 1. An amendment ends together with the edition it amends, unless the next edition lists it as carried forward. It then also amends the clause of that next edition on the same item and kind of trip, with its own dates and scope unchanged;
* the trip's office and team are in its scope;
* the trip fits its dates. The clause says whether the day of booking or the day of departure counts;
* it has not been withdrawn for the trip.

**Step 3, office notices.** A clause in a paper of class `notice` reaches a trip when it is about the same item and kind of trip, office, team and dates fit in the same way, it has not been withdrawn for the trip, **and** the handbook clause used in step 1 says that offices may vary it. If that clause says they may not, no notice reaches the trip. It makes no difference who in the office signed a notice.

A clause changes only what it mentions. If it gives only a limit, the decision so far stays. If it gives only a decision, the limit so far stays. A limit that rises or falls does so from the limit so far. If the last decision is `refused`, there is no limit, whatever was said before.

If several clauses reach a trip in the same step and at least one of them names a team, those that name no team drop out of that step.

"#;

const TIES: &str = r#"If more than one clause is still left in the same step, they have equal standing. A later date, a smaller area or a higher number does not put one above the other. Work the trip out to the end once with each of them. If every way ends in the same decision and limit, that is the answer. If not, the trip is a `conflict`.

"#;

const REGIONS_AND_WITHDRAWALS: &str = r#"**Regions.** The paper of class `directory` says which offices form a region. The region an office is in on the day of departure counts.

**Withdrawals.** A paper may withdraw a clause of another paper from a date on. The withdrawn clause does not reach trips departing on or after that date. A paper of class `amendment` may withdraw clauses of amendments and of notices. A notice may withdraw only clauses of notices of its own office. Any other withdrawal has no effect.

"#;

const MISSING: &str = r#"**Rate cards.** Where a clause takes its limit from a rate card, the limit is the figure in that card's clause for the trip's office.

## What we do not have

The library is everything we hold.

* If the limit rests on a rate card that is not in the library, or on a card with no clause for the trip's office, the trip is `missing`. It does not rest on the card if a later step sets another limit or the last decision is `refused`.
* A trip with `?` as its booking date may have been booked on any day up to and including the day of departure. If the same clauses reach it whichever day that was, the `?` makes no difference. If not, the trip is `missing`.

"#;

const CONSOLIDATED_ONE: &str = r#"## Consolidated texts

A paper of class `consolidated text` restates handbook clauses for the departure dates it covers. It has the same standing as the handbook, for the items and kinds of trip it has a clause for.

"#;

const CONSOLIDATED: &str = r#"## Consolidated texts

A paper of class `consolidated text` restates steps 1 and 2 for the departure dates it covers, for each item and kind of trip it has a clause for. It has the same standing as the papers it restates, and for those it is complete. Its clause without the word `Schedule` restates the handbook clause. Its `Schedule` clauses restate the amendments, each already worked into a full decision and limit. Office, team and dates of a `Schedule` clause work as in step 2, and clauses that name a team make the others drop out as above. Notices are not in it, so step 3 still has to be taken.

"#;

const CITE_ONE: &str = r#"## Which clauses to cite

Cite the handbook clause that gives the answer, or the clause of a consolidated text that restates it and covers the trip. Citing both is fine.

Do not cite any other clause that gives a decision or a limit: the evidence fails with it. Clauses that give neither may be added, but prove nothing.
"#;

const CITE: &str = r#"## Which clauses to cite

Cite all of these for a trip that is allowed, needs approval or is refused:

* the handbook clause used in step 1, always;
* the clause that set the final decision, if a later step set it, also when it repeats the decision before it;
* unless the final decision is `refused`: the clause that last set the limit to a figure, and every later clause that made it rise or fall.

In place of the handbook clause or an amendment clause you may cite the clause that restates it in a consolidated text that covers the trip. Mixing is fine.

You may add other clauses that reach the trip, also those that dropped out or were overridden, and the clauses of a covering consolidated text that restate them. Do not cite any other clause that gives or changes a decision or a limit: it does not count for the trip, and the evidence fails with it. Clauses that do neither (regions, withdrawals, carried forward, advice) may be added, but prove nothing.
"#;

const CITE_UNDECIDED: &str = r#"
Some more cases:

* If the limit came from a rate card, cite the clause of the card too, along with the clause that names the card.
* If several clauses of equal standing all lead to the same answer, the clauses for any one of those ways are enough.
* For a `conflict`, cite every clause still left in the step where the ways part.
* For a `missing` trip, cite at least one clause that names the rate card we lack (or the card that lacks the office), or that reaches the trip for some booking days and not for others.
* With `?` as booking date, a clause that reaches the trip for some booking day counts as reaching it.
* The clause for the trip's office on a rate card may be added if a clause that reaches the trip names that card.

The limit of a `conflict` or `missing` trip is `-`.
"#;

fn rules(level: u8) -> String {
    let parts: &[&str] = match level {
        1 => &[PAPERS, ONE_STEP, CONSOLIDATED_ONE, CITE_ONE],
        2 => &[
            PAPERS,
            THREE_STEPS,
            REGIONS_AND_WITHDRAWALS,
            CONSOLIDATED,
            CITE,
        ],
        _ => &[
            PAPERS,
            THREE_STEPS,
            TIES,
            REGIONS_AND_WITHDRAWALS,
            MISSING,
            CONSOLIDATED,
            CITE,
            CITE_UNDECIDED,
        ],
    };
    parts.concat()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Decision {
    Allowed,
    Approval,
    Refused,
}

#[derive(Clone, Copy, Debug)]
enum Limit {
    Set(i64),
    Shift(i64),
    Card(usize),
}

#[derive(Clone, Copy, Debug)]
struct Change {
    decision: Option<Decision>,
    limit: Option<Limit>,
}

#[derive(Clone, Copy, Debug)]
struct Base {
    change: Change,
    open: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Area {
    Everywhere,
    Region(usize),
    Office(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Basis {
    Booked,
    Departs,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Amend { edition: usize },
    Notice,
}

#[derive(Clone, Copy, Debug)]
struct Rule {
    slot: usize,
    step: Step,
    carried: bool,
    area: Area,
    team: Option<usize>,
    basis: Basis,
    from: i64,
    through: Option<i64>,
    change: Change,
}

/// `office` is the office whose notice withdraws the clause, or none for an amendment paper.
#[derive(Clone, Copy, Debug)]
struct Withdrawal {
    target: usize,
    from: i64,
    office: Option<usize>,
}

struct Card {
    number: String,
    held: bool,
    lines: BTreeMap<usize, i64>,
}

struct Trip {
    id: String,
    name: String,
    office: usize,
    team: usize,
    slot: usize,
    booked: Option<i64>,
    departs: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Clause {
    Aside(usize),
    Purpose,
    Base(usize, usize),
    Carried,
    Rule(usize),
    Withdraw(usize),
    General(usize, usize),
    Entry(usize, usize),
    Line(usize, usize),
    Regions,
    Transfer,
}

struct Paper {
    number: String,
    title: String,
    class: &'static str,
    issued: i64,
    head: String,
    clauses: Vec<Clause>,
}

// SplitMix64, with fixed-width arithmetic on all platforms.
#[derive(Default)]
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
    fn days(&mut self, n: usize) -> i64 {
        self.below(n) as i64
    }
    fn coin(&mut self) -> bool {
        self.below(2) == 0
    }
    fn unused(&mut self, mut make: impl FnMut(&mut Self) -> String) -> String {
        loop {
            let text = make(self);
            if self.used.insert(text.clone()) {
                return text;
            }
        }
    }
    fn paper(&mut self) -> String {
        self.unused(|rng| format!("D{}", 1000 + rng.below(9000)))
    }
    fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            let j = self.below(i + 1);
            items.swap(i, j);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Motif {
    Quiet,
    Plain,
    Carried,
    Lapsed,
    Team,
    Stacked,
    Closed,
    Withdrawn,
    BadWithdrawal,
    Move,
    MoveClash,
    NoticeClash,
    AmendClash,
    Twins,
    Card,
    CardGone,
    Blank,
}

fn motifs(level: u8, scenario: usize) -> Vec<Motif> {
    use Motif::*;
    let mut out = match (level, scenario) {
        (1, _) => vec![],
        (2, 0) => vec![Plain, Carried, Lapsed, Team, Plain],
        (2, 1) => vec![Plain, Plain, Stacked, Closed, Team],
        (2, _) => vec![Plain, Withdrawn, Stacked, Carried, Team],
        _ => {
            let mut all = vec![
                Team,
                Stacked,
                Closed,
                NoticeClash,
                AmendClash,
                Twins,
                Card,
                CardGone,
                Blank,
            ];
            all.extend(match scenario {
                0 => [Carried, Lapsed, Withdrawn],
                1 => [Move, MoveClash, Carried],
                _ => [Withdrawn, BadWithdrawal, Move],
            });
            all
        }
    };
    out.resize(SLOTS, Quiet);
    out
}

#[derive(Default)]
struct World {
    level: u8,
    rng: Draw,
    /// First day of the new handbook edition.
    turn: i64,
    home: [usize; 6],
    /// Office, new region, day.
    transfer: Option<(usize, usize, i64)>,
    base: [Vec<Base>; 2],
    /// Slots the consolidated text of the new edition restates, and its last day.
    restated: Vec<bool>,
    restated_through: Option<i64>,
    rules: Vec<Rule>,
    withdrawals: Vec<Withdrawal>,
    cards: Vec<Card>,
    trips: Vec<Trip>,
    amounts: BTreeSet<(usize, i64)>,
    papers: Vec<Paper>,
    place: BTreeMap<Clause, String>,
    /// Clauses that give neither a decision nor a limit.
    neutral: BTreeSet<String>,
}

fn limited(limit: Limit) -> Change {
    Change {
        decision: None,
        limit: Some(limit),
    }
}

impl World {
    fn euros(&mut self, slot: usize) -> i64 {
        loop {
            let n = LOWEST[slot / 2] + 5 * self.rng.days(40);
            if self.amounts.insert((slot, n)) {
                return n;
            }
        }
    }

    fn full(&mut self, slot: usize, not: Option<Decision>, refuse: bool) -> Change {
        use Decision::*;
        let mut choices = vec![Allowed, Approval];
        if refuse {
            choices.push(Refused);
        }
        choices.retain(|d| Some(*d) != not);
        let decision = choices[self.rng.below(choices.len())];
        Change {
            decision: Some(decision),
            limit: (decision != Refused).then(|| Limit::Set(self.euros(slot))),
        }
    }

    fn shift(&mut self) -> Change {
        let by = 5 * (1 + self.rng.days(6));
        limited(Limit::Shift(if self.rng.coin() { by } else { -by }))
    }

    fn only_limit(&mut self, slot: usize) -> Change {
        if self.rng.coin() {
            limited(Limit::Set(self.euros(slot)))
        } else {
            self.shift()
        }
    }

    fn some_change(&mut self, slot: usize, base: Change) -> Change {
        if base.decision == Some(Decision::Refused) {
            return self.full(slot, base.decision, false);
        }
        match self.rng.below(4) {
            0 => self.full(slot, base.decision, true),
            1 => {
                let mut change = self.full(slot, base.decision, false);
                change.limit = None;
                change
            }
            _ => self.only_limit(slot),
        }
    }

    fn rule(
        &mut self,
        slot: usize,
        step: Step,
        area: Area,
        basis: Basis,
        from: i64,
        change: Change,
    ) -> usize {
        self.rules.push(Rule {
            slot,
            step,
            carried: false,
            area,
            team: None,
            basis,
            from,
            through: None,
            change,
        });
        self.rules.len() - 1
    }

    fn amend(&mut self, slot: usize, area: Area, basis: Basis, from: i64, change: Change) -> usize {
        let step = Step::Amend { edition: 1 };
        self.rule(slot, step, area, basis, from, change)
    }

    fn notice(&mut self, slot: usize, office: usize, from: i64, change: Change) -> usize {
        let area = Area::Office(office);
        self.rule(slot, Step::Notice, area, Basis::Departs, from, change)
    }

    fn ask(&mut self, slot: usize, office: usize, team: usize, booked: Option<i64>, departs: i64) {
        let id = self
            .rng
            .unused(|rng| format!("T{}", 10_000 + rng.below(90_000)));
        let name = self.rng.unused(|rng| {
            let first = FIRST[rng.below(FIRST.len())];
            format!("{first} {}", LAST[rng.below(LAST.len())])
        });
        self.trips.push(Trip {
            id,
            name,
            office,
            team,
            slot,
            booked,
            departs,
        });
    }

    fn trip(&mut self, slot: usize, office: usize, team: usize, booked: i64, departs: i64) {
        self.ask(slot, office, team, Some(booked), departs);
    }

    fn region(&self, office: usize, day: i64) -> usize {
        match self.transfer {
            Some((moved, to, from)) if moved == office && day >= from => to,
            _ => self.home[office],
        }
    }

    fn within(&self, area: Area, office: usize, day: i64) -> bool {
        match area {
            Area::Everywhere => true,
            Area::Region(r) => self.region(office, day) == r,
            Area::Office(o) => office == o,
        }
    }

    fn members(&self, region: usize) -> Vec<usize> {
        (0..OFFICES.len())
            .filter(|&o| self.home[o] == region)
            .collect()
    }

    /// Plant one situation in a slot, with trips on both sides of each of its edges.
    fn plant(&mut self, motif: Motif, slot: usize, old: usize, moving: usize) {
        use Basis::*;
        let e = self.turn;
        let j = self.rng.days(9);
        let mut stable: Vec<usize> = (0..REGIONS.len())
            .filter(|&r| r != self.home[moving])
            .collect();
        self.rng.shuffle(&mut stable);
        let r = stable[0];
        let mut pair = self.members(r);
        self.rng.shuffle(&mut pair);
        let (o, p) = (pair[0], pair[1]);
        let q = self.members(stable[1])[self.rng.below(2)];
        let t = self.rng.below(TEAMS.len());
        let u = (t + 1 + self.rng.below(TEAMS.len() - 1)) % TEAMS.len();
        let either = if self.rng.coin() {
            Area::Region(r)
        } else {
            Area::Office(o)
        };
        let base = self.base[1][slot].change;
        match motif {
            Motif::Quiet => {
                self.trip(slot, o, t, e - 12 + j, e + 15 + 3 * j);
            }
            Motif::Plain => {
                let from = e + 30 + j;
                let basis = if self.rng.coin() { Booked } else { Departs };
                let change = self.some_change(slot, base);
                let rule = self.amend(slot, either, basis, from, change);
                self.trip(slot, o, u, from, from + 14);
                self.trip(slot, o, t, from - 1, from + 9);
                self.trip(slot, q, t, from + 3, from + 20);
                self.trip(slot, p, u, from + 2, from + 25);
                if self.rng.coin() {
                    let through = from + 60;
                    self.rules[rule].through = Some(through);
                    self.trip(slot, o, u, through - 5, through + 1);
                }
            }
            Motif::Carried | Motif::Lapsed => {
                let area = self.rules[old].area;
                let mut offices: Vec<_> = (0..OFFICES.len()).filter(|&o| o != moving).collect();
                offices.sort_by_key(|&o| !self.within(area, o, e));
                self.trip(slot, offices[0], u, e - 3, e + 10 + j);
                self.trip(slot, offices[0], t, e + 20 + j, e + 50 + j);
                self.trip(slot, offices[4], u, e + 11, e + 30 + j);
            }
            Motif::Team => {
                let wide = self.full(slot, base.decision, true);
                let team = self.full(slot, wide.decision, true);
                let from = e + 35 + j;
                self.amend(slot, Area::Region(r), Departs, e + 15 + j, wide);
                let rule = self.amend(slot, Area::Everywhere, Booked, from, team);
                self.rules[rule].team = Some(t);
                self.trip(slot, o, t, from, from + 12);
                self.trip(slot, p, u, from + 1, from + 15);
                self.trip(slot, q, t, from + 4, from + 9);
                self.trip(slot, q, u, from + 6, from + 11);
                self.trip(slot, o, t, from - 1, from + 5);
            }
            Motif::Stacked => {
                let f = e + 20 + j;
                let first = self.shift();
                let second = if self.rng.coin() {
                    limited(Limit::Shift(if self.rng.coin() { 35 } else { -35 }))
                } else {
                    let mut change = self.full(slot, base.decision, false);
                    change.limit = None;
                    change
                };
                self.amend(slot, Area::Region(r), Booked, f, first);
                self.notice(slot, o, f + 30, second);
                self.trip(slot, o, u, f, f + 30);
                self.trip(slot, o, t, f - 1, f + 33);
                self.trip(slot, p, t, f + 2, f + 36);
                self.trip(slot, o, u, f + 1, f + 29);
            }
            Motif::Closed => {
                let change = self.full(slot, base.decision, true);
                self.notice(slot, o, e - 60, change);
                self.trip(slot, o, u, e - 20, e + 12);
                self.trip(slot, o, t, e + 30, e + 44 + j);
                self.trip(slot, p, u, e + 5, e + 25);
                self.trip(slot, o, u, e - 30, e - 4);
            }
            Motif::Withdrawn => {
                let w = e + 70 + j;
                let change = self.some_change(slot, base);
                let target = self.amend(slot, Area::Region(r), Departs, e + 15, change);
                self.withdraw(target, w, None);
                let change = self.full(slot, base.decision, true);
                let target = self.notice(slot, p, w, change);
                self.withdraw(target, w + 20, Some(p));
                self.trip(slot, o, u, e + 30, w - 1);
                self.trip(slot, o, t, w - 10, w);
                self.trip(slot, p, u, w - 20, w + 15);
                self.trip(slot, p, t, w + 2, w + 20);
                self.trip(slot, q, t, w - 30, w - 3);
            }
            Motif::BadWithdrawal => {
                let w = e + 50 + j;
                let change = self.some_change(slot, base);
                let target = self.amend(slot, Area::Office(o), Departs, e + 15, change);
                self.withdraw(target, w, Some(o));
                let change = self.full(slot, base.decision, true);
                let target = self.notice(slot, o, w + 30, change);
                self.withdraw(target, w + 35, Some(q));
                self.trip(slot, o, u, w - 9, w);
                self.trip(slot, o, t, w + 4, w + 29);
                self.trip(slot, o, u, w + 7, w + 36);
                self.trip(slot, q, u, w + 1, w + 31);
            }
            Motif::Move | Motif::MoveClash => {
                let (_, to, m) = self.transfer.expect("planted with a transfer");
                let left = self.home[moving];
                let new = self.members(to)[self.rng.below(2)];
                let one = self.full(slot, base.decision, true);
                let two = if motif == Motif::Move {
                    let mate = self.members(left).into_iter().find(|&o| o != moving);
                    let mate = mate.expect("two offices in a region");
                    self.amend(slot, Area::Region(left), Departs, e + 10, one);
                    self.trip(slot, moving, t, m - 10, m);
                    self.trip(slot, mate, u, m - 5, m + 4);
                    self.full(slot, one.decision, true)
                } else {
                    self.amend(slot, Area::Office(moving), Booked, e + 15, one);
                    self.trip(slot, moving, t, e + 30, m + 5);
                    self.trip(slot, moving, u, e + 14, m + 9);
                    limited(Limit::Set(self.euros(slot)))
                };
                self.amend(slot, Area::Region(to), Departs, e + 20, two);
                self.trip(slot, moving, u, e + 21, m - 1);
                self.trip(slot, new, t, m - 7, m + 6);
            }
            Motif::NoticeClash => {
                let one = self.full(slot, base.decision, true);
                let two = self.full(slot, one.decision, true);
                let three = self.full(slot, two.decision, true);
                let first = self.notice(slot, o, e + 10 + j, one);
                match self.rng.below(3) {
                    0 => self.rules[first].through = Some(e + 100),
                    1 => self.withdraw(first, e + 101, None),
                    _ => self.withdraw(first, e + 101, Some(o)),
                }
                self.notice(slot, o, e + 60 + j, two);
                let last = self.notice(slot, o, e + 60 + j, three);
                self.rules[last].team = Some(t);
                self.trip(slot, o, u, e + 20, e + 35 + j);
                self.trip(slot, o, u, e + 50, e + 60 + j);
                self.trip(slot, o, u, e + 70, e + 100);
                self.trip(slot, o, t, e + 55, e + 85);
                self.trip(slot, o, u, e + 90, e + 101);
                self.trip(slot, p, u, e + 60, e + 82);
            }
            Motif::AmendClash => {
                let one = self.only_limit(slot);
                let two = limited(Limit::Set(self.euros(slot)));
                self.amend(slot, Area::Region(r), Departs, e + 25 + j, one);
                let second = self.amend(slot, Area::Office(o), Booked, e + 30, two);
                // An office cannot settle this by withdrawing an amendment.
                self.withdraw(second, e + 55, Some(o));
                let change = self.full(slot, base.decision, true);
                self.notice(slot, o, e + 95, change);
                self.trip(slot, o, u, e + 30, e + 50 + j);
                self.trip(slot, p, t, e + 31, e + 52);
                self.trip(slot, o, u, e + 29, e + 60);
                self.trip(slot, o, t, e + 60, e + 94);
                self.trip(slot, o, t, e + 70, e + 95);
            }
            Motif::Twins => {
                let Some(Limit::Set(now)) = base.limit else {
                    unreachable!("planted on a clause with a figure");
                };
                let amount = self.euros(slot);
                let by = if self.rng.coin() { 15 } else { -15 };
                let shifted = limited(Limit::Shift(by));
                self.amend(slot, Area::Region(r), Booked, e + 45 + j, shifted);
                self.notice(slot, o, e + 20, limited(Limit::Set(amount)));
                let other = limited(Limit::Shift(amount - now));
                self.notice(slot, o, e + 30 + j, other);
                self.trip(slot, o, u, e + 10, e + 40 + j);
                self.trip(slot, o, t, e + 44 + j, e + 70);
                self.trip(slot, o, u, e + 45 + j, e + 75);
                self.trip(slot, p, u, e + 50 + j, e + 80);
                self.trip(slot, o, u, e + 5, e + 29 + j);
            }
            Motif::Card => {
                let mut lines = BTreeMap::new();
                for office in 0..OFFICES.len() {
                    if office != q && office != moving {
                        lines.insert(office, self.euros(slot));
                    }
                }
                self.base[1][slot].change.limit = Some(self.card(true, lines));
                let f = e + 40 + j;
                let change = limited(Limit::Set(self.euros(slot)));
                self.amend(slot, Area::Office(q), Booked, f, change);
                self.trip(slot, o, u, e + 9, e + 28 + j);
                self.trip(slot, p, t, e + 35, e + 77);
                self.trip(slot, q, u, f - 1, f + 10);
                self.trip(slot, q, t, f, f + 12);
                self.trip(slot, moving, u, e + 20, e + 35 + j);
            }
            Motif::CardGone => {
                let mut change = self.full(slot, base.decision, false);
                change.limit = Some(self.card(false, BTreeMap::new()));
                let f = e + 25 + j;
                self.amend(slot, Area::Region(r), Booked, f, change);
                let limit = limited(Limit::Set(self.euros(slot)));
                self.notice(slot, o, e + 80, limit);
                let refused = Change {
                    decision: Some(Decision::Refused),
                    limit: None,
                };
                self.notice(slot, p, e + 95, refused);
                self.trip(slot, p, u, f, e + 60);
                self.trip(slot, o, t, f + 3, e + 79);
                self.trip(slot, o, u, f + 9, e + 80);
                self.trip(slot, p, t, e + 70, e + 95);
                self.trip(slot, p, u, f - 1, e + 50);
                self.trip(slot, q, u, f + 4, e + 66);
            }
            Motif::Blank => {
                let f = e + 40 + j;
                let change = self.some_change(slot, base);
                let rule = self.amend(slot, either, Booked, f, change);
                self.withdraw(rule, f + 30, None);
                self.ask(slot, o, u, None, f + 20);
                self.ask(slot, o, t, None, f + 30);
                self.ask(slot, o, u, None, f + 29);
                self.ask(slot, o, t, None, f - 1);
                self.ask(slot, q, u, None, f + 15);
                self.ask(slot, p, t, None, f);
                self.trip(slot, o, u, f, f + 10);
            }
        }
    }

    fn withdraw(&mut self, target: usize, from: i64, office: Option<usize>) {
        self.withdrawals.push(Withdrawal {
            target,
            from,
            office,
        });
    }

    fn card(&mut self, held: bool, lines: BTreeMap<usize, i64>) -> Limit {
        let number = self.rng.paper();
        self.cards.push(Card {
            number,
            held,
            lines,
        });
        Limit::Card(self.cards.len() - 1)
    }

    fn generate(level: u8, seed: u64, scenario: usize) -> Self {
        let mut rng = Draw {
            state: seed ^ (u64::from(level) << 60) ^ 0x7231_0000,
            used: BTreeSet::new(),
        };
        let mut home = [0, 0, 1, 1, 2, 2];
        rng.shuffle(&mut home);
        let turn = 40 + rng.days(50);
        let moving = rng.below(OFFICES.len());
        let mut w = Self {
            level,
            rng,
            turn,
            home,
            ..Self::default()
        };
        if level == 3 {
            let to = (home[moving] + 1 + w.rng.below(2)) % REGIONS.len();
            w.transfer = Some((moving, to, turn + 55 + w.rng.days(20)));
            w.restated_through = Some(turn + 80 + w.rng.days(20));
        }
        let mut plan = motifs(level, scenario);
        w.rng.shuffle(&mut plan);
        for (slot, motif) in plan.iter().enumerate() {
            use Motif::*;
            let refuse = matches!(motif, Quiet | Lapsed | Team | Closed | NoticeClash | Move);
            let new = w.full(slot, None, refuse);
            let old = w.full(slot, new.decision, *motif != Carried);
            let open = match motif {
                Closed => [true, false],
                Stacked | Withdrawn | BadWithdrawal | NoticeClash | AmendClash | Twins
                | CardGone => [w.rng.coin(), true],
                _ => [w.rng.coin(), w.rng.coin()],
            };
            for (edition, change) in [old, new].into_iter().enumerate() {
                let open = open[edition];
                w.base[edition].push(Base { change, open });
            }
            w.restated.push(!matches!(
                motif,
                Withdrawn | BadWithdrawal | MoveClash | AmendClash | Card | CardGone | Blank
            ));
        }
        for (slot, &motif) in plan.iter().enumerate() {
            let old = if level > 1 {
                w.old_amendment(slot, motif, moving)
            } else {
                0
            };
            w.plant(motif, slot, old, moving);
        }
        w.trips.sort_by(|a, b| a.id.cmp(&b.id));
        w.file_papers();
        w
    }

    /// Every clause of the old edition was amended too. Some trips leave before it ends.
    fn old_amendment(&mut self, slot: usize, motif: Motif, moving: usize) -> usize {
        let office = (moving + 1 + self.rng.below(5)) % OFFICES.len();
        let area = if self.home[office] != self.home[moving] && self.rng.coin() {
            Area::Region(self.home[office])
        } else {
            Area::Office(office)
        };
        let base = self.base[0][slot].change;
        let change = if motif == Motif::Carried {
            self.only_limit(slot)
        } else {
            self.some_change(slot, base)
        };
        let step = Step::Amend { edition: 0 };
        let from = self.turn - 150 - self.rng.days(60);
        let rule = self.rule(slot, step, area, Basis::Departs, from, change);
        self.rules[rule].carried = motif == Motif::Carried;
        if self.level == 3 || slot.is_multiple_of(3) {
            let other = (office + 1 + self.rng.below(5)) % OFFICES.len();
            let asked = if self.rng.below(3) > 0 { office } else { other };
            let team = self.rng.below(TEAMS.len());
            let departs = self.turn - 1 - self.rng.days(4) * 5;
            let booked = departs - 8 - self.rng.days(9);
            self.trip(slot, asked, team, booked, departs);
        }
        rule
    }

    fn paper(
        &mut self,
        title: &str,
        class: &'static str,
        head: String,
        issued: i64,
        mut clauses: Vec<Clause>,
    ) {
        if self.rng.coin() {
            clauses.push(Clause::Aside(self.rng.below(ASIDES.len())));
        }
        self.rng.shuffle(&mut clauses);
        clauses.insert(0, Clause::Purpose);
        let number = self.rng.paper();
        self.papers.push(Paper {
            number,
            title: title.into(),
            class,
            issued,
            head,
            clauses,
        });
    }

    /// Deal clauses about the same slot to different papers, and withdrawals
    /// to papers other than the one they are about.
    fn deal(&mut self, mut pool: Vec<usize>, withdrawals: &[usize], office: Option<usize>) {
        pool.sort_by_key(|&i| (self.rules[i].slot, i));
        let n = pool.len().div_ceil(3).max(pool.len().min(2));
        let mut stacks = vec![vec![]; n];
        for (k, i) in pool.into_iter().enumerate() {
            stacks[k % n].push(Clause::Rule(i));
        }
        for &i in withdrawals {
            let target = Clause::Rule(self.withdrawals[i].target);
            match stacks.iter().position(|s| !s.contains(&target)) {
                Some(k) => stacks[k].push(Clause::Withdraw(i)),
                None => stacks.push(vec![Clause::Withdraw(i)]),
            }
        }
        for stack in stacks {
            let days = stack.iter().map(|c| match *c {
                Clause::Rule(i) => self.rules[i].from,
                Clause::Withdraw(i) => self.withdrawals[i].from,
                _ => unreachable!("only dealt clauses"),
            });
            let first = days.min().expect("no empty stack");
            let issued = first - 8 - self.rng.days(20);
            if let Some(o) = office {
                let title = format!("{} office notice", OFFICES[o]);
                let head = format!("Office: {}\n", OFFICES[o]);
                self.paper(&title, "notice", head, issued, stack);
            } else {
                let title = "Travel handbook amendment";
                self.paper(title, "amendment", String::new(), issued, stack);
            }
        }
    }

    fn file_papers(&mut self) {
        let turn = self.turn;
        for edition in 0..2 {
            let from = if edition == 0 { turn - 330 } else { turn };
            let mut clauses: Vec<_> = (0..SLOTS).map(|s| Clause::Base(edition, s)).collect();
            if edition == 1 && self.level > 1 {
                clauses.push(Clause::Carried);
            }
            let head = format!("In force: from {}\n", date(from));
            self.paper("Travel handbook", "handbook", head, from - 20, clauses);

            let mut clauses = Vec::new();
            for slot in (0..SLOTS).filter(|&s| edition == 0 || self.restated[s]) {
                clauses.push(Clause::General(edition, slot));
                for (i, rule) in self.rules.iter().enumerate() {
                    if rule.slot == slot && amends(rule, edition) {
                        clauses.push(Clause::Entry(edition, i));
                    }
                }
            }
            let last = if edition == 0 {
                Some(turn - 1)
            } else {
                self.restated_through
            };
            let last = last.map_or(String::new(), |day| format!(" through {}", date(day)));
            let head = format!("Covers: departures from {}{last}\n", date(from));
            let title = "Consolidated travel text";
            self.paper(title, "consolidated text", head, from + 90, clauses);
        }
        if self.level > 1 {
            let by = |w: &World, office| -> Vec<usize> {
                let all = 0..w.withdrawals.len();
                all.filter(|&i| w.withdrawals[i].office == office).collect()
            };
            let of = |w: &World, test: &dyn Fn(&Rule) -> bool| -> Vec<usize> {
                (0..w.rules.len()).filter(|&i| test(&w.rules[i])).collect()
            };
            let pool = of(self, &|r| r.step == Step::Amend { edition: 0 });
            self.deal(pool, &[], None);
            let pool = of(self, &|r| r.step == Step::Amend { edition: 1 });
            let withdrawals = by(self, None);
            self.deal(pool, &withdrawals, None);
            for o in 0..OFFICES.len() {
                let mine = |r: &Rule| r.step == Step::Notice && r.area == Area::Office(o);
                let pool = of(self, &mine);
                let withdrawals = by(self, Some(o));
                self.deal(pool, &withdrawals, Some(o));
            }
            let mut clauses = vec![Clause::Regions];
            if self.transfer.is_some() {
                clauses.push(Clause::Transfer);
            }
            let title = "Office directory";
            self.paper(title, "directory", String::new(), turn - 45, clauses);
        }
        for card in 0..self.cards.len() {
            if self.cards[card].held {
                let offices = self.cards[card].lines.keys();
                let lines: Vec<_> = offices.map(|&o| Clause::Line(card, o)).collect();
                self.paper("Rate card", "rate card", String::new(), turn - 25, lines);
                let paper = self.papers.last_mut().expect("just added");
                paper.number.clone_from(&self.cards[card].number);
            }
        }
        for paper in &self.papers {
            for (i, clause) in paper.clauses.iter().enumerate() {
                let place = format!("{}:{}", paper.number, i + 1);
                if matches!(
                    clause,
                    Clause::Aside(_)
                        | Clause::Purpose
                        | Clause::Carried
                        | Clause::Withdraw(_)
                        | Clause::Regions
                        | Clause::Transfer
                ) {
                    self.neutral.insert(place.clone());
                }
                self.place.insert(*clause, place);
            }
        }
    }

    fn result(&self, change: Change) -> String {
        const SAME: &str = "the limit does not change";
        let limit = match change.limit {
            Some(Limit::Set(n)) => format!("EUR {n}"),
            Some(Limit::Card(c)) => format!(
                "the figure for the trip's office in rate card {}",
                self.cards[c].number
            ),
            Some(Limit::Shift(n)) => {
                let verb = if n > 0 { "rises" } else { "falls" };
                let by = n.abs();
                return format!("the limit {verb} by EUR {by}; the decision does not change");
            }
            None => String::new(),
        };
        match (change.decision, limit.is_empty()) {
            (Some(Decision::Refused), _) => "the request is refused".into(),
            (Some(Decision::Allowed), true) => format!("the request is allowed; {SAME}"),
            (Some(Decision::Allowed), false) => format!("the request is allowed up to {limit}"),
            (Some(Decision::Approval), true) => format!("the request needs approval; {SAME}"),
            (Some(Decision::Approval), false) => {
                format!("the request needs approval, up to {limit}")
            }
            (None, _) => format!("the limit becomes {limit}; the decision does not change"),
        }
    }

    fn sentence(&self, index: usize, change: Change) -> String {
        let rule = &self.rules[index];
        let mut scope = match rule.area {
            Area::Everywhere => "every office".into(),
            Area::Region(r) => format!("offices in the {} region", REGIONS[r]),
            Area::Office(o) => format!("the {} office", OFFICES[o]),
        };
        if let Some(team) = rule.team {
            scope.push_str(&format!(", {} team only", TEAMS[team]));
        }
        let verb = match rule.basis {
            Basis::Booked => "booked",
            Basis::Departs => "departing",
        };
        let mut dates = format!("trips {verb} from {}", date(rule.from));
        if let Some(day) = rule.through {
            dates.push_str(&format!(" through {}", date(day)));
        }
        let result = self.result(change);
        if index.is_multiple_of(2) {
            format!("For {scope}, {dates}: {result}.")
        } else {
            let upper = result.replacen("the", "The", 1);
            format!("{upper}. This covers {scope}, {dates}.")
        }
    }

    /// An amendment worked into the clause of an edition, as a full result.
    fn worked(&self, edition: usize, rule: &Rule) -> Change {
        let base = self.base[edition][rule.slot].change;
        let limit = match (rule.change.limit, base.limit) {
            (Some(Limit::Shift(by)), Some(Limit::Set(n))) => Some(Limit::Set(n + by)),
            (limit, before) => limit.or(before),
        };
        Change {
            decision: rule.change.decision.or(base.decision),
            limit,
        }
    }

    fn text(&self, class: &str, clause: Clause) -> (String, String) {
        match clause {
            Clause::Purpose => (
                "Purpose".into(),
                format!("This {class} is part of the company's travel papers."),
            ),
            Clause::Aside(i) => {
                let (heading, body) = ASIDES[i].split_once('|').expect("a heading and a text");
                (heading.into(), body.into())
            }
            Clause::Base(edition, slot) | Clause::General(edition, slot) => {
                let base = &self.base[edition][slot];
                let mut text = self.result(base.change).replacen("the", "The", 1);
                text.push_str(match (self.level, base.open) {
                    (1, _) => ".",
                    (_, true) => ". Offices may vary this clause.",
                    (_, false) => ". Offices may not vary this clause.",
                });
                (slot_name(slot), text)
            }
            Clause::Entry(edition, i) => (
                format!("Schedule: {}", slot_name(self.rules[i].slot)),
                self.sentence(i, self.worked(edition, &self.rules[i])),
            ),
            Clause::Rule(i) => {
                let rule = &self.rules[i];
                let mut text = self.sentence(i, rule.change);
                if let Step::Amend { edition } = rule.step {
                    let target = &self.place[&Clause::Base(edition, rule.slot)];
                    text.push_str(&format!(" Amends {target}."));
                }
                (slot_name(rule.slot), text)
            }
            Clause::Withdraw(i) => {
                let w = &self.withdrawals[i];
                let target = &self.place[&Clause::Rule(w.target)];
                let from = date(w.from);
                (
                    "Earlier papers".into(),
                    format!("{target} is withdrawn for trips departing from {from}."),
                )
            }
            Clause::Carried => {
                let rules = self.rules.iter().enumerate().filter(|(_, r)| r.carried);
                let mut kept: Vec<_> = rules
                    .map(|(i, _)| self.place[&Clause::Rule(i)].as_str())
                    .collect();
                if kept.is_empty() {
                    kept.push("none");
                }
                let kept = kept.join(", ");
                (
                    "Carried forward".into(),
                    format!("Amendment clauses carried forward into this edition: {kept}."),
                )
            }
            Clause::Line(card, office) => (
                OFFICES[office].into(),
                format!("EUR {}.", self.cards[card].lines[&office]),
            ),
            Clause::Regions => {
                let lines = REGIONS.iter().enumerate().map(|(r, name)| {
                    let offices = self.members(r).into_iter().map(|o| OFFICES[o]);
                    format!(
                        "* {name} region: {}",
                        offices.collect::<Vec<_>>().join(", ")
                    )
                });
                ("Regions".into(), lines.collect::<Vec<_>>().join("\n"))
            }
            Clause::Transfer => {
                let (office, to, day) = self.transfer.expect("a transfer clause needs one");
                let (left, to) = (REGIONS[self.home[office]], REGIONS[to]);
                let (office, day) = (OFFICES[office], date(day));
                (
                    "Transfers".into(),
                    format!(
                        "The {office} office belongs to the {to} region, and no longer to the {left} region, from {day}."
                    ),
                )
            }
        }
    }

    fn files(&self, outcomes: &[String]) -> Files {
        let mut trips = String::from("trip\tname\toffice\tteam\titem\tkind\tbooked\tdeparts\n");
        for t in &self.trips {
            trips.push_str(&format!(
                "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                t.id,
                t.name,
                OFFICES[t.office],
                TEAMS[t.team],
                ITEMS[t.slot / 2],
                KINDS[t.slot % 2],
                t.booked.map_or("?".into(), date),
                date(t.departs)
            ));
        }
        let mut files = Files::from([
            (TASK_FILE.into(), task(self.level, outcomes).into_bytes()),
            (RULES.into(), rules(self.level).into_bytes()),
            (TRIPS.into(), trips.into_bytes()),
        ]);
        for paper in &self.papers {
            let mut text = format!(
                "# {}\n\nPaper: {}\nClass: {}\nIssued: {}\n{}",
                paper.title,
                paper.number,
                paper.class,
                date(paper.issued),
                paper.head
            );
            for (i, &clause) in paper.clauses.iter().enumerate() {
                let (heading, body) = self.text(paper.class, clause);
                text.push_str(&format!("\n## {}. {heading}\n\n{body}\n", i + 1));
            }
            files.insert(format!("{LIBRARY}{}.md", paper.number), text.into_bytes());
        }
        files
    }
}

/// Whether an amendment has a say on the trips of an edition.
fn amends(rule: &Rule, edition: usize) -> bool {
    matches!(rule.step, Step::Amend { edition: e } if e == edition || rule.carried)
}

/// A clause one way of reaching the answer rests on.
#[derive(Clone, Copy, Debug)]
enum Node {
    Base,
    Rule(usize),
    Line(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Decided,
    Conflict,
    Missing,
}

/// One path through the authority graph: each requirement is met by any of
/// the clauses with authority for it, and one complete way is enough.
type Way = Vec<BTreeSet<String>>;

#[derive(Clone, Debug)]
struct Answer {
    kind: Kind,
    decision: &'static str,
    limit: Option<i64>,
    ways: Vec<Way>,
    allowed: BTreeSet<String>,
}

impl Answer {
    fn cited(&self, cell: &str) -> bool {
        let cited: BTreeSet<String> = cell
            .split(|c: char| c.is_whitespace() || c == ',')
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_uppercase)
            .collect();
        cited.is_subset(&self.allowed)
            && self
                .ways
                .iter()
                .any(|way| way.iter().all(|options| !options.is_disjoint(&cited)))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Amount {
    None,
    Euros(i64),
    Unknown,
}

/// Where one way through the steps ends, and the clauses that got it there.
struct End {
    decision: Decision,
    amount: Amount,
    decided: Node,
    limited: Vec<Node>,
}

impl World {
    fn edition(&self, trip: &Trip) -> usize {
        usize::from(trip.departs >= self.turn)
    }

    fn change(&self, trip: &Trip, node: Node) -> Change {
        match node {
            Node::Rule(i) => self.rules[i].change,
            _ => self.base[self.edition(trip)][trip.slot].change,
        }
    }

    fn reaches(&self, index: usize, trip: &Trip, booked: i64) -> bool {
        let rule = &self.rules[index];
        let edition = self.edition(trip);
        let in_step = match rule.step {
            Step::Amend { .. } => amends(rule, edition),
            Step::Notice => self.base[edition][rule.slot].open,
        };
        let day = match rule.basis {
            Basis::Booked => booked,
            Basis::Departs => trip.departs,
        };
        in_step
            && rule.slot == trip.slot
            && self.within(rule.area, trip.office, trip.departs)
            && rule.team.is_none_or(|t| t == trip.team)
            && day >= rule.from
            && rule.through.is_none_or(|last| day <= last)
            && !self.withdrawals.iter().any(|w| {
                let entitled = match w.office {
                    None => true,
                    Some(o) => rule.step == Step::Notice && rule.area == Area::Office(o),
                };
                w.target == index && entitled && trip.departs >= w.from
            })
    }

    /// All clauses with authority for a node, for this trip.
    fn authorities(&self, trip: &Trip, node: Node) -> BTreeSet<String> {
        let edition = self.edition(trip);
        let covered = edition == 0
            || self
                .restated_through
                .is_none_or(|last| trip.departs <= last);
        let (original, copy) = match node {
            Node::Base => (
                Clause::Base(edition, trip.slot),
                Some(Clause::General(edition, trip.slot)),
            ),
            Node::Rule(i) => (Clause::Rule(i), Some(Clause::Entry(edition, i))),
            Node::Line(card) => (Clause::Line(card, trip.office), None),
        };
        let mut out = BTreeSet::from([self.place[&original].clone()]);
        if covered {
            out.extend(copy.and_then(|c| self.place.get(&c)).cloned());
        }
        out
    }

    /// The clauses still standing in one step, after those naming a team push out the rest.
    fn standing(&self, reach: &BTreeSet<usize>, notices: bool) -> Vec<usize> {
        let mut left: Vec<_> = reach
            .iter()
            .copied()
            .filter(|&i| (self.rules[i].step == Step::Notice) == notices)
            .collect();
        if left.iter().any(|&i| self.rules[i].team.is_some()) {
            left.retain(|&i| self.rules[i].team.is_some());
        }
        left
    }

    fn follow(&self, trip: &Trip, path: impl Iterator<Item = Node>) -> Result<End> {
        let mut end = End {
            decision: Decision::Refused,
            amount: Amount::None,
            decided: Node::Base,
            limited: vec![],
        };
        for node in path {
            let change = self.change(trip, node);
            if let Some(decision) = change.decision {
                end.decision = decision;
                end.decided = node;
            }
            match change.limit {
                None => (),
                Some(Limit::Set(n)) => {
                    end.amount = Amount::Euros(n);
                    end.limited = vec![node];
                }
                Some(Limit::Shift(by)) => {
                    ensure!(end.amount != Amount::None, "no limit to change");
                    if let Amount::Euros(n) = &mut end.amount {
                        *n += by;
                        ensure!(*n > 0, "limit below zero");
                    }
                    end.limited.push(node);
                }
                Some(Limit::Card(card)) => {
                    end.limited = vec![node];
                    end.amount = Amount::Unknown;
                    if let Some(&n) = self.cards[card].lines.get(&trip.office) {
                        end.amount = Amount::Euros(n);
                        end.limited.push(Node::Line(card));
                    }
                }
            }
        }
        if end.decision == Decision::Refused {
            end.amount = Amount::None;
            end.limited.clear();
        } else {
            ensure!(end.amount != Amount::None, "a permission without a limit");
        }
        Ok(end)
    }

    fn answer(&self, trip: &Trip) -> Result<Answer> {
        // Between two edges of a booking window nothing can change.
        let mut days: Vec<_> = match trip.booked {
            Some(day) => vec![day],
            None => self
                .rules
                .iter()
                .filter(|r| r.basis == Basis::Booked)
                .flat_map(|r| {
                    [r.from - 1, r.from]
                        .into_iter()
                        .chain(r.through)
                        .chain(r.through.map(|d| d + 1))
                })
                .chain([trip.departs])
                .collect(),
        };
        days.retain(|&day| day <= trip.departs);
        ensure!(!days.is_empty(), "a trip departs before it is booked");
        let reach: Vec<BTreeSet<usize>> = days
            .iter()
            .map(|&day| {
                (0..self.rules.len())
                    .filter(|&i| self.reaches(i, trip, day))
                    .collect()
            })
            .collect();
        let some: BTreeSet<usize> = reach.iter().flatten().copied().collect();

        let mut allowed = self.neutral.clone();
        for node in some.iter().map(|&i| Node::Rule(i)).chain([Node::Base]) {
            allowed.extend(self.authorities(trip, node));
            if let Some(Limit::Card(card)) = self.change(trip, node).limit
                && self.cards[card].lines.contains_key(&trip.office)
            {
                allowed.extend(self.authorities(trip, Node::Line(card)));
            }
        }
        let mut answer = Answer {
            kind: Kind::Missing,
            decision: "missing",
            limit: None,
            ways: vec![],
            allowed,
        };

        let turning = some.iter().filter(|i| reach.iter().any(|r| !r.contains(i)));
        let turning: BTreeSet<_> = turning
            .flat_map(|&i| self.authorities(trip, Node::Rule(i)))
            .collect();
        if !turning.is_empty() {
            answer.ways.push(vec![turning]);
            return Ok(answer);
        }

        let steps = [false, true].map(|notices| self.standing(&some, notices));
        let options = |step: &[usize]| -> Vec<Option<Node>> {
            if step.is_empty() {
                return vec![None];
            }
            step.iter().map(|&i| Some(Node::Rule(i))).collect()
        };
        let mut ends = Vec::new();
        for amendment in options(&steps[0]) {
            for notice in options(&steps[1]) {
                let path = [Some(Node::Base), amendment, notice];
                ends.push(self.follow(trip, path.into_iter().flatten())?);
            }
        }
        let first = &ends[0];
        if ends.iter().any(|end| end.amount == Amount::Unknown) {
            ensure!(ends.len() == 1, "a gap and a tie on one trip");
            // The first limiting clause is the one that names the card.
            answer
                .ways
                .push(vec![self.authorities(trip, first.limited[0])]);
            return Ok(answer);
        }
        if ends
            .iter()
            .any(|end| (end.decision, end.amount) != (first.decision, first.amount))
        {
            let tied: Vec<_> = steps.iter().filter(|step| step.len() > 1).collect();
            ensure!(tied.len() == 1, "ties in more than one step");
            let way = tied[0].iter().map(|&i| Node::Rule(i));
            answer.kind = Kind::Conflict;
            answer.decision = "conflict";
            answer
                .ways
                .push(way.map(|n| self.authorities(trip, n)).collect());
            return Ok(answer);
        }
        answer.kind = Kind::Decided;
        answer.decision = match first.decision {
            Decision::Allowed => "allowed",
            Decision::Approval => "approval",
            Decision::Refused => "refused",
        };
        if let Amount::Euros(n) = first.amount {
            answer.limit = Some(n);
        }
        for end in &ends {
            let nodes = [Node::Base, end.decided].into_iter();
            let nodes = nodes.chain(end.limited.iter().copied());
            answer
                .ways
                .push(nodes.map(|n| self.authorities(trip, n)).collect());
        }
        Ok(answer)
    }
}

#[derive(Clone, Debug)]
pub struct TravelPolicy {
    seed: u64,
    manifest: Manifest,
    visible: Files,
    expected: BTreeMap<String, Answer>,
}

impl TravelPolicy {
    pub fn new(level: u8, seed: u64) -> Result<Self> {
        ensure!((1..=3).contains(&level), "R1 level must be 1, 2, or 3");
        let scenario = (seed % 3) as usize;
        let world = World::generate(level, seed, scenario);
        let expected = world
            .trips
            .iter()
            .map(|t| Ok((t.id.clone(), world.answer(t)?)))
            .collect::<Result<BTreeMap<_, _>>>()?;
        let graded = if level == 3 { 5 } else { 3 };
        let essential: Vec<_> = OUTCOMES[..graded].iter().map(|s| s.to_string()).collect();
        let visible = world.files(&essential);
        let manifest = Manifest {
            v: 1,
            edition: catalog::EDITION.into(),
            panel: Panel::Public,
            batch: "r1".into(),
            seed_commit: digest(format!("roomia-modeltest:r1:v1:{level}:{seed}").as_bytes()),
            problem: PROBLEM_ID.into(),
            cluster: CLUSTERS[scenario].into(),
            category: Category::Analyze,
            family: Family::Read,
            level,
            skilled_minutes: [15, 55, 200][level as usize - 1],
            generator: "r1-travel-policy-gen@1".into(),
            checker: "r1-travel-policy-check@1".into(),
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

/// Rows as trip, decision, limit and sources. A missing or repeated column
/// reads as empty cells, so that it fails only the outcomes that need it.
fn rows(bytes: Option<&[u8]>) -> Option<Vec<[&str; 4]>> {
    let text = std::str::from_utf8(bytes?).ok()?;
    let mut lines = text
        .trim_start_matches('\u{feff}')
        .lines()
        .filter(|s| !s.trim().is_empty());
    let header: Vec<_> = lines.next()?.split('\t').map(str::trim).collect();
    let order = ["trip", "decision", "limit", "sources"].map(|field| {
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

fn checks(expected: &BTreeMap<String, Answer>, bytes: Option<&[u8]>) -> [bool; 5] {
    let Some(rows) = rows(bytes) else {
        return [false; 5];
    };
    let mut ok = [true; 5];
    let mut judge = |answer: &Answer, [decision, limit, sources]: [&str; 3]| {
        let right = [
            decision.eq_ignore_ascii_case(answer.decision),
            match answer.limit {
                Some(n) => limit.parse() == Ok(n),
                None => limit == "-",
            },
            answer.cited(sources),
        ];
        match answer.kind {
            Kind::Decided => (0..3).for_each(|i| ok[i] &= right[i]),
            Kind::Conflict => ok[3] &= right == [true; 3],
            Kind::Missing => ok[4] &= right == [true; 3],
        }
    };
    let mut seen = BTreeSet::new();
    let mut stray = false;
    for [trip, decision, limit, sources] in rows {
        let trip = trip.to_ascii_uppercase();
        match expected.get(&trip) {
            Some(answer) => judge(answer, [decision, limit, sources]),
            None => stray = true,
        }
        stray |= !seen.insert(trip);
    }
    for (trip, answer) in expected {
        if !seen.contains(trip) {
            judge(answer, [""; 3]);
        }
    }
    ok[0] &= !stray;
    ok
}

impl Problem for TravelPolicy {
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
