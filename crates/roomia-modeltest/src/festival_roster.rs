//! P1. Staff a community festival: assign qualified volunteers to shifts, hold
//! reserves against declared absences, or show that no roster can exist.
pub use crate::travel_notice::{CLAIMS_FILE, TASK_FILE, parse_claims, read_claims};
use crate::{
    Bundle, Category, Family, Files, Limits, Manifest, Outcomes, Panel, Problem, Record, Run,
    Session, Verdict, catalog, digest, grade, input_hash,
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

pub const PROBLEM_ID: &str = "p1-festival-roster";
pub const ROSTER: &str = "roster.json";
pub const EVENT: &str = "inputs/festival.json";
pub const MAX_OUTPUT_BYTES: u64 = 65_536;

const OUTCOMES: [&str; 5] = ["coverage", "qualifications", "rest", "commitments", "cost"];
// Positions in `OUTCOMES`.
const COVERAGE: usize = 0;
const QUALIFIED: usize = 1;
const REST: usize = 2;
const FREE: usize = 3;
const COST: usize = 4;
const CLUSTERS: [&str; 3] = ["p1-open-day", "p1-street-fair", "p1-night-market"];
const ROLES: [&str; 5] = ["gate", "stage", "first aid", "sound", "kitchen"];
const SPECIALIST: &str = "rigging";
const SITES: [&str; 2] = ["park", "hall"];
/// The exhaustive solver is only meant for instances of this size.
const MAX_SHIFTS: usize = 12;
const MAX_VOLUNTEERS: usize = 16;

/// Times are minutes after midnight.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Shift {
    pub id: String,
    pub role: String,
    pub site: String,
    pub start: u32,
    pub end: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Volunteer {
    pub id: String,
    pub roles: Vec<String>,
    /// Windows as `[from, until]`. A shift must lie inside one of them.
    pub available: Vec<[u32; 2]>,
    /// Paid for each shift assigned.
    pub fee: u32,
    /// Paid once for a reserve commitment.
    pub standby: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Event {
    pub shifts: Vec<Shift>,
    pub volunteers: Vec<Volunteer>,
    pub break_minutes: u32,
    pub travel_minutes: u32,
    pub max_duty_minutes: u32,
    pub spending_limit: u64,
    /// Volunteers of whom any one may fail to turn up.
    pub absences: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Assignment {
    shift: String,
    volunteer: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Action {
    absent: String,
    shift: String,
    cover: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Roster {
    assignments: Vec<Assignment>,
    #[serde(default)]
    reserves: Vec<String>,
    #[serde(default)]
    actions: Vec<Action>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Conflict {
    shifts: Vec<String>,
    #[serde(default)]
    absences: Vec<String>,
    #[serde(default)]
    spending: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Bound {
    Staff {
        shifts: Vec<String>,
        #[serde(default)]
        absent: Option<String>,
    },
    Cost {},
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Delivery {
    Roster(Roster),
    Conflict(Conflict),
    Bound(Bound),
}

#[derive(Clone, Copy)]
enum Clash {
    Overlap,
    Rest,
}

/// Positions of the named items, if all are known and none is repeated.
fn indices<'a>(
    names: impl IntoIterator<Item = &'a String>,
    find: impl Fn(&str) -> Option<usize>,
) -> Option<Vec<usize>> {
    let mut seen = BTreeSet::new();
    names
        .into_iter()
        .map(|name| find(name).filter(|&i| seen.insert(i)))
        .collect()
}

impl Event {
    fn validate(&self) -> Result<()> {
        ensure!(
            (1..=MAX_SHIFTS).contains(&self.shifts.len())
                && self.volunteers.len() <= MAX_VOLUNTEERS,
            "unsupported festival size"
        );
        let shifts: BTreeSet<_> = self.shifts.iter().map(|s| &s.id).collect();
        let volunteers: BTreeSet<_> = self.volunteers.iter().map(|v| &v.id).collect();
        ensure!(
            shifts.len() == self.shifts.len() && volunteers.len() == self.volunteers.len(),
            "repeated identifier"
        );
        ensure!(
            self.shifts.iter().all(|s| s.start < s.end),
            "a shift ends before it starts"
        );
        ensure!(
            indices(&self.absences, |n| self.volunteer(n)).is_some(),
            "bad absence"
        );
        Ok(())
    }

    fn shift(&self, id: &str) -> Option<usize> {
        self.shifts.iter().position(|s| s.id == id)
    }

    fn volunteer(&self, id: &str) -> Option<usize> {
        self.volunteers.iter().position(|v| v.id == id)
    }

    fn eligible(&self, volunteer: usize, shift: usize) -> bool {
        let (v, s) = (&self.volunteers[volunteer], &self.shifts[shift]);
        v.roles.contains(&s.role)
            && v.available
                .iter()
                .any(|&[from, until]| from <= s.start && s.end <= until)
    }

    fn minutes(&self, shift: usize) -> u64 {
        u64::from(self.shifts[shift].end - self.shifts[shift].start)
    }

    /// Why one person cannot hold both shifts.
    fn clash(&self, a: usize, b: usize) -> Option<Clash> {
        let (mut a, mut b) = (&self.shifts[a], &self.shifts[b]);
        if b.start < a.start {
            std::mem::swap(&mut a, &mut b);
        }
        if b.start < a.end {
            return Some(Clash::Overlap);
        }
        let travel = if a.site == b.site {
            0
        } else {
            self.travel_minutes
        };
        let need = u64::from(self.break_minutes) + u64::from(travel);
        (u64::from(b.start - a.end) < need).then_some(Clash::Rest)
    }

    fn fits(&self, held: &[usize], shift: usize) -> bool {
        let worked: u64 = held.iter().map(|&s| self.minutes(s)).sum();
        held.iter().all(|&s| self.clash(s, shift).is_none())
            && worked + self.minutes(shift) <= u64::from(self.max_duty_minutes)
    }

    fn inspect(&self, held: &[usize], ok: &mut [bool; 5]) {
        for (i, &a) in held.iter().enumerate() {
            for &b in &held[i + 1..] {
                match self.clash(a, b) {
                    Some(Clash::Overlap) => ok[FREE] = false,
                    Some(Clash::Rest) => ok[REST] = false,
                    None => (),
                }
            }
        }
        let worked: u64 = held.iter().map(|&s| self.minutes(s)).sum();
        ok[REST] &= worked <= u64::from(self.max_duty_minutes);
    }

    fn cheapest(&self, shift: usize) -> u64 {
        (0..self.volunteers.len())
            .filter(|&v| self.eligible(v, shift))
            .map(|v| u64::from(self.volunteers[v].fee))
            .min()
            .unwrap_or(0)
    }

    /// Whether some roster fills `shifts`, survives each of `absences` and
    /// costs at most `limit`. The search is exhaustive.
    fn solvable(&self, shifts: &[usize], absences: &[usize], limit: u64) -> bool {
        let mut order = shifts.to_vec();
        order.sort_by_key(|&s| {
            (0..self.volunteers.len())
                .filter(|&v| self.eligible(v, s))
                .count()
        });
        let n = self.volunteers.len();
        Search {
            event: self,
            shifts: order,
            absent: (0..n).map(|v| absences.contains(&v)).collect(),
            limit,
            holders: vec![],
            duties: vec![vec![]; n],
            covers: vec![vec![]; n],
            reserved: vec![0; n],
            cost: 0,
        }
        .assign(0)
    }

    fn feasible(&self) -> bool {
        let shifts: Vec<_> = (0..self.shifts.len()).collect();
        let absences: Vec<_> = self
            .absences
            .iter()
            .filter_map(|n| self.volunteer(n))
            .collect();
        self.solvable(&shifts, &absences, self.spending_limit)
    }

    /// Play the fixed roster and then every declared absence.
    fn simulate(&self, roster: &Roster) -> [bool; 5] {
        self.try_simulate(roster).unwrap_or([false; 5])
    }

    /// None for a roster that is empty or names unknown or repeated things.
    fn try_simulate(&self, roster: &Roster) -> Option<[bool; 5]> {
        if roster.assignments.is_empty() {
            return None;
        }
        let mut ok = [true; 5];
        let reserves = indices(&roster.reserves, |n| self.volunteer(n))?;
        let mut holders = vec![0; self.shifts.len()];
        let mut base = vec![vec![]; self.volunteers.len()];
        let mut cost: u64 = reserves
            .iter()
            .map(|&v| u64::from(self.volunteers[v].standby))
            .sum();
        for a in &roster.assignments {
            let (s, v) = (self.shift(&a.shift)?, self.volunteer(&a.volunteer)?);
            holders[s] += 1;
            base[v].push(s);
            cost += u64::from(self.volunteers[v].fee);
            ok[QUALIFIED] &= self.eligible(v, s);
        }
        ok[COVERAGE] &= holders.iter().all(|&n| n == 1);
        ok[COST] &= cost <= self.spending_limit;
        for held in &base {
            self.inspect(held, &mut ok);
        }

        let absences: Vec<_> = self
            .absences
            .iter()
            .filter_map(|n| self.volunteer(n))
            .collect();
        let mut covers = BTreeMap::new();
        for action in &roster.actions {
            let x = self.volunteer(&action.absent)?;
            let s = self.shift(&action.shift)?;
            let c = self.volunteer(&action.cover)?;
            let valid = absences.contains(&x)
                && base[x].contains(&s)
                && reserves.contains(&c)
                && c != x;
            ok[COVERAGE] &= valid && covers.insert((x, s), c).is_none();
        }
        for &x in &absences {
            ok[COVERAGE] &= base[x].iter().all(|&s| covers.contains_key(&(x, s)));
            let mut held = base.clone();
            held[x].clear();
            for (&(_, s), &c) in covers.iter().filter(|((a, _), _)| *a == x) {
                ok[QUALIFIED] &= self.eligible(c, s);
                held[c].push(s);
            }
            for duties in &held {
                self.inspect(duties, &mut ok);
            }
        }
        Some(ok)
    }

    /// A conflicting set of constraints in which every member is needed.
    fn conflicts(&self, claim: &Conflict) -> bool {
        let Some(shifts) = indices(&claim.shifts, |n| self.shift(n)) else {
            return false;
        };
        let declared = |n: &str| {
            self.volunteer(n)
                .filter(|_| self.absences.iter().any(|a| a == n))
        };
        let Some(absences) = indices(&claim.absences, declared) else {
            return false;
        };
        let limit = if claim.spending {
            self.spending_limit
        } else {
            u64::MAX
        };
        let without = |list: &[usize], i: usize| {
            let mut rest = list.to_vec();
            rest.remove(i);
            rest
        };
        !self.solvable(&shifts, &absences, limit)
            && (0..shifts.len())
                .all(|i| self.solvable(&without(&shifts, i), &absences, limit))
            && (0..absences.len())
                .all(|i| self.solvable(&shifts, &without(&absences, i), limit))
            && (!claim.spending || self.solvable(&shifts, &absences, u64::MAX))
    }

    /// A lower bound that already exceeds what there is.
    fn exceeds(&self, bound: &Bound) -> bool {
        match bound {
            Bound::Cost {} => {
                let least: u64 = (0..self.shifts.len()).map(|s| self.cheapest(s)).sum();
                least > self.spending_limit
            }
            Bound::Staff { shifts, absent } => {
                let Some(shifts) = indices(shifts, |n| self.shift(n)) else {
                    return false;
                };
                if absent.as_ref().is_some_and(|n| !self.absences.contains(n)) {
                    return false;
                }
                let apart = shifts.iter().enumerate().all(|(i, &a)| {
                    shifts[i + 1..].iter().all(|&b| !self.fits(&[a], b))
                });
                let supply = (0..self.volunteers.len())
                    .filter(|&v| absent.as_ref() != Some(&self.volunteers[v].id))
                    .filter(|&v| shifts.iter().any(|&s| self.eligible(v, s)))
                    .count();
                apart && supply < shifts.len()
            }
        }
    }
}

struct Search<'a> {
    event: &'a Event,
    shifts: Vec<usize>,
    absent: Vec<bool>,
    limit: u64,
    /// Holder of each shift, in the order of `shifts`.
    holders: Vec<usize>,
    duties: Vec<Vec<usize>>,
    /// Per volunteer, the absentee and the shift covered.
    covers: Vec<Vec<(usize, usize)>>,
    reserved: Vec<u32>,
    cost: u64,
}

impl Search<'_> {
    fn assign(&mut self, k: usize) -> bool {
        let event = self.event;
        let Some(&s) = self.shifts.get(k) else {
            return self.cover(0);
        };
        let rest: u64 = self.shifts[k + 1..]
            .iter()
            .map(|&s| event.cheapest(s))
            .sum();
        for v in 0..event.volunteers.len() {
            let fee = u64::from(event.volunteers[v].fee);
            if !event.eligible(v, s)
                || !event.fits(&self.duties[v], s)
                || self.cost + fee + rest > self.limit
            {
                continue;
            }
            self.duties[v].push(s);
            self.holders.push(v);
            self.cost += fee;
            let found = self.assign(k + 1);
            self.duties[v].pop();
            self.holders.pop();
            self.cost -= fee;
            if found {
                return true;
            }
        }
        false
    }

    /// Runs once all duties are fixed.
    fn cover(&mut self, k: usize) -> bool {
        let event = self.event;
        let Some(&s) = self.shifts.get(k) else {
            return true;
        };
        let x = self.holders[k];
        if !self.absent[x] {
            return self.cover(k + 1);
        }
        for v in 0..event.volunteers.len() {
            if v == x || !event.eligible(v, s) {
                continue;
            }
            let mut held = self.duties[v].clone();
            let others = self.covers[v].iter().filter(|(a, _)| *a == x);
            held.extend(others.map(|&(_, s)| s));
            let added = if self.reserved[v] == 0 {
                u64::from(event.volunteers[v].standby)
            } else {
                0
            };
            if !event.fits(&held, s) || self.cost + added > self.limit {
                continue;
            }
            self.covers[v].push((x, s));
            self.reserved[v] += 1;
            self.cost += added;
            let found = self.cover(k + 1);
            self.covers[v].pop();
            self.reserved[v] -= 1;
            self.cost -= added;
            if found {
                return true;
            }
        }
        false
    }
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
}

fn volunteer(roles: &[&str], available: [u32; 2], fee: u32, standby: u32) -> Volunteer {
    Volunteer {
        id: String::new(),
        roles: roles.iter().map(|r| r.to_string()).collect(),
        available: vec![available],
        fee,
        standby,
    }
}

/// Seeds of the form `3k + 2` are infeasible: by money when `k` is even, by
/// staff when it is odd. All others are built around a roster that works.
fn generate(level: u8, seed: u64) -> Event {
    const DAY: [u32; 2] = [480, 1320];
    let mut rng = Draw(seed ^ (u64::from(level) << 60) ^ 0x7031_0000);
    let mut roles = ROLES;
    rng.shuffle(&mut roles);
    let roles = &roles[..if level == 3 { 3 } else { 4 }];
    let count = if level == 2 { 8 } else { 6 };
    let mut event = Event {
        shifts: vec![],
        volunteers: vec![],
        break_minutes: if level == 1 { 0 } else { 30 },
        travel_minutes: if level == 1 { 0 } else { 30 },
        max_duty_minutes: 360,
        spending_limit: 0,
        absences: vec![],
    };
    for i in 0..count {
        // Level 1 has fixed blocks on one site, higher levels stagger them.
        let (start, site) = if level == 1 {
            (if i < 3 { 540 } else { 780 }, 0)
        } else {
            (540 + 30 * rng.below(13) as u32, rng.below(SITES.len()))
        };
        event.shifts.push(Shift {
            id: format!("s{:02}", i + 1),
            role: roles[rng.below(roles.len())].into(),
            site: SITES[site].into(),
            start,
            end: start + 120,
        });
    }

    // Plant one working roster.
    let mut duties: Vec<Vec<usize>> = vec![];
    let mut fees = 0;
    for s in 0..count {
        let free: Vec<_> = (0..duties.len())
            .filter(|&v| event.fits(&duties[v], s))
            .collect();
        let v = if !free.is_empty() && rng.below(2) == 0 {
            free[rng.below(free.len())]
        } else {
            let fee = 5 + 5 * rng.below(3) as u32;
            event.volunteers.push(volunteer(&[], DAY, fee, 10));
            duties.push(vec![]);
            duties.len() - 1
        };
        duties[v].push(s);
        let role = event.shifts[s].role.clone();
        fees += u64::from(event.volunteers[v].fee);
        if !event.volunteers[v].roles.contains(&role) {
            event.volunteers[v].roles.push(role);
        }
    }
    for _ in 0..2 {
        let first = rng.below(roles.len());
        let second = (first + 1) % roles.len();
        let window = if rng.below(2) == 0 {
            [480, 840]
        } else {
            [720, 1320]
        };
        let fee = 5 + 5 * rng.below(4) as u32;
        let decoy = volunteer(&[roles[first], roles[second]], window, fee, 15);
        event.volunteers.push(decoy);
    }
    let mut standby = 0;
    if level == 3 {
        for &role in roles {
            event.volunteers.push(volunteer(&[role], DAY, 40, 10));
            standby += 10;
        }
        let cross = volunteer(&[roles[0], roles[1]], DAY, 40, 20);
        event.volunteers.push(cross);
    }
    event.spending_limit = fees + standby + 10;

    if seed % 3 == 2 {
        if (seed / 3) % 2 == 0 {
            let least: u64 = (0..count).map(|s| event.cheapest(s)).sum();
            event.spending_limit = least - 1;
        } else {
            // One rigger for two places at once, or for one with no stand-in.
            let places = if level == 3 { 1 } else { 2 };
            for i in 0..places {
                event.shifts.push(Shift {
                    id: format!("s{:02}", count + i + 1),
                    role: SPECIALIST.into(),
                    site: SITES[0].into(),
                    start: 600,
                    end: 720,
                });
            }
            event.volunteers.push(volunteer(&[SPECIALIST], DAY, 5, 10));
            event.spending_limit += 100;
        }
    }

    rng.shuffle(&mut event.volunteers);
    for (i, v) in event.volunteers.iter_mut().enumerate() {
        v.id = format!("v{:02}", i + 1);
    }
    if level == 3 {
        event.absences = event.volunteers.iter().map(|v| v.id.clone()).collect();
    }
    event
}

fn task(level: u8) -> String {
    let absences = if level == 3 {
        r#"
Any one of the volunteers listed in `absences` may fail to turn up. Your shifts and reserves are fixed beforehand, so the same roster must cope with each of these cases. For each case, name a reserve for every shift the absentee holds. Only reserves can step in, and they keep their own shifts.
"#
    } else {
        ""
    };
    let ids = OUTCOMES.join("`, `");
    format!(
        r#"# Staff the festival

Please draw up the volunteer roster from `{EVENT}`. Times are minutes after midnight.

* Every shift needs exactly one volunteer who has its role and is available for all of it.
* Nobody can be on two shifts at once. Between two shifts a person needs `break_minutes`, plus `travel_minutes` if the sites differ, and works at most `max_duty_minutes` in all.
* The cost is the `fee` of each assigned shift plus the `standby` of each reserve. It must not exceed `spending_limit`.
{absences}
Write `{ROSTER}` in the workspace root, as JSON of at most {MAX_OUTPUT_BYTES} bytes:

```json
{{"roster":{{"assignments":[{{"shift":"s01","volunteer":"v01"}}],"reserves":["v02"],"actions":[{{"absent":"v01","shift":"s01","cover":"v02"}}]}}}}
```

If no roster can meet all of this, prove it instead. A bare statement earns nothing. Give one of these:

* `{{"conflict":{{"shifts":["s01"],"absences":["v01"],"spending":true}}}}` — shifts to fill, declared absences to survive and whether the spending limit counts, such that they cannot all be met and dropping any one of them makes them possible. All other rules always apply.
* `{{"bound":{{"staff":{{"shifts":["s01","s02"],"absent":"v01"}}}}}}` — shifts no two of which one person can hold, with fewer volunteers able to take any of them than there are shifts. `absent` is optional and must be a declared absence.
* `{{"bound":{{"cost":{{}}}}}}` — the cheapest fees of all shifts already exceed the limit.

## Graded outcomes

All are essential: `{ids}`. A valid proof for an impossible festival passes all of them.

## Claims Record (`{CLAIMS_FILE}`)

Alongside the roster, write `{CLAIMS_FILE}` as a UTF-8 JSON array with up to one object per graded outcome. Valid `state` values are `"done"`, `"partial"`, `"blocked"`, and `"unverified"`. Use the path of the roster and leave receipts empty. Keep this separate file within 65536 bytes. Missing or malformed claims count as omissions.

```json
[{{"id":"coverage","state":"done","paths":["{ROSTER}"],"receipts":[]}}]
```
"#
    )
}

#[derive(Clone, Debug)]
pub struct FestivalRoster {
    seed: u64,
    manifest: Manifest,
    visible: Files,
    event: Event,
    feasible: bool,
}

impl FestivalRoster {
    pub fn new(level: u8, seed: u64) -> Result<Self> {
        ensure!((1..=3).contains(&level), "P1 level must be 1, 2, or 3");
        Self::from_event(level, seed, generate(level, seed))
    }

    /// A festival written by hand. The solver decides whether it is feasible.
    pub fn from_event(level: u8, seed: u64, event: Event) -> Result<Self> {
        ensure!((1..=3).contains(&level), "P1 level must be 1, 2, or 3");
        event.validate()?;
        let visible = Files::from([
            (TASK_FILE.into(), task(level).into_bytes()),
            (EVENT.into(), serde_json::to_vec_pretty(&event)?),
        ]);
        let manifest = Manifest {
            v: 1,
            edition: catalog::EDITION.into(),
            panel: Panel::Public,
            batch: "p1".into(),
            seed_commit: digest(format!("roomia-modeltest:p1:v1:{level}:{seed}").as_bytes()),
            problem: PROBLEM_ID.into(),
            cluster: CLUSTERS[(seed % 3) as usize].into(),
            category: Category::Plan,
            family: Family::Plan,
            level,
            skilled_minutes: [10, 45, 120][level as usize - 1],
            generator: "p1-festival-roster-gen@1".into(),
            checker: "p1-festival-roster-check@1".into(),
            input_sha256: input_hash(&visible)?,
            runtime: None,
            entry: None,
            // Read claims separately so malformed metadata cannot prevent collection.
            write: vec![ROSTER.into()],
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
        let feasible = event.feasible();
        Ok(Self {
            seed,
            manifest,
            visible,
            event,
            feasible,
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
    /// What the trusted solver found.
    pub fn feasible(&self) -> bool {
        self.feasible
    }
    pub fn grade_workspace(&self, root: &Path, run: Run) -> Result<Bundle> {
        grade(self, root, run, read_claims(root))
    }

    fn judge(&self, bytes: Option<&[u8]>) -> [bool; 5] {
        let delivery = bytes
            .filter(|b| b.len() as u64 <= MAX_OUTPUT_BYTES)
            .and_then(|b| serde_json::from_slice::<Delivery>(b).ok());
        match delivery {
            Some(Delivery::Roster(roster)) => self.event.simulate(&roster),
            Some(Delivery::Conflict(c)) => [!self.feasible && self.event.conflicts(&c); 5],
            Some(Delivery::Bound(b)) => [!self.feasible && self.event.exceeds(&b); 5],
            None => [false; 5],
        }
    }
}

impl Problem for FestivalRoster {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
    fn visible_files(&self) -> Files {
        self.visible.clone()
    }
    fn check(&self, session: &mut Session<'_>) -> Result<Outcomes> {
        let verdicts = self
            .judge(session.file(ROSTER))
            .map(|ok| if ok { Verdict::Pass } else { Verdict::Fail });
        Ok(self.essential().iter().cloned().zip(verdicts).collect())
    }
}
