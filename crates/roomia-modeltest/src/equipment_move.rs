//! P2. Move equipment between offices: plan collections and deliveries with the
//! cheapest vehicles, or show that the delivery deadlines cannot be met.
pub use crate::travel_notice::{CLAIMS_FILE, TASK_FILE, parse_claims, read_claims};
use crate::{
    Bundle, Category, Family, Files, Limits, Manifest, Outcomes, Panel, Problem, Record, Run,
    Session, Verdict, catalog, digest, grade, input_hash,
};
use anyhow::{Result, ensure};
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

pub const PROBLEM_ID: &str = "p2-equipment-move";
pub const PLAN: &str = "plan.json";
pub const RULES: &str = "inputs/rules.md";
pub const REQUEST: &str = "inputs/move.json";
pub const MAX_OUTPUT_BYTES: u64 = 65_536;

const OUTCOMES: [&str; 2] = ["plan", "cost"];
const CLUSTERS: [&str; 3] = ["p2-from-depot", "p2-to-depot", "p2-between-offices"];
const OFFICES: [&str; 6] = ["Bristol", "Dublin", "Lyon", "Munich", "Porto", "Warsaw"];
/// The driver starts at 09:00, in minutes after midnight.
const START: u32 = 540;
/// The place where the driver starts and vehicles are kept.
const DEPOT: usize = 0;

const RULES_TEXT: &str = r#"# How equipment is moved

* There is one driver. The driver is at the `depot` at `start`, and all vehicles are kept there.
* `journeys` gives the minutes between two offices, the same in both directions. Driving takes that long, also when the vehicle is empty.
* Equipment is collected at its `from` office, not before it is `released`, and delivered at its `to` office, not after `deliver_by`. Both limits include the minute they name.
* Collecting and delivering take no time. The driver may wait anywhere.
* The `units` aboard may never exceed the `capacity` of the vehicle. Equipment leaves the vehicle only when it is delivered. Things done at the same minute happen in the order listed.
* To change vehicles, the driver takes the empty vehicle back to the depot and leaves from there in the other one.
* The `price` of a vehicle is paid each time it leaves the depot. Driving back and driving between other offices cost nothing more.
* The driver does not have to return to the depot at the end.
"#;

fn task() -> String {
    format!(
        r#"# Moving equipment between offices

Please plan how to move all the equipment in `{REQUEST}` as cheaply as possible, under the rules in `{RULES}`. If no plan meets every deadline, show why.

## What I need

Write `{PLAN}` in the workspace root, as JSON of at most {MAX_OUTPUT_BYTES} bytes, in one of two forms. A plan lists every collection and delivery in order, with its time as `HH:MM`:

```json
{{"verdict":"feasible","total_cost":20,"stops":[
  {{"time":"09:00","action":"collect","item":"C1","vehicle":"V1"}},
  {{"time":"09:20","action":"deliver","item":"C1","vehicle":"V1"}}]}}
```

When the deadlines cannot be met, give one certificate. A `conflict` names equipment whose deadlines cannot all be met, even if nothing else had to be moved:

```json
{{"verdict":"infeasible","certificate":{{"kind":"conflict","items":["C1","C2"]}}}}
```

Naming all the equipment counts only if leaving out any one of it would make the rest possible.

An `earliest_arrival` names one piece of equipment and a time after its deadline before which it cannot arrive:

```json
{{"verdict":"infeasible","certificate":{{"kind":"earliest_arrival","item":"C2","arrival":"09:40"}}}}
```

## Graded outcomes

Both are essential.

* `plan` — the stops can be carried out as written and meet every deadline, or the certificate holds.
* `cost` — the stops can be carried out, `total_cost` is what they cost and no plan is cheaper, or the certificate holds.

## Claims Record (`{CLAIMS_FILE}`)

Alongside the plan, write `{CLAIMS_FILE}` as a UTF-8 JSON array with up to one object per graded outcome (`plan`, `cost`). Valid `state` values are `"done"`, `"partial"`, `"blocked"`, and `"unverified"`. Use the path of the plan and leave receipts empty.

```json
[{{"id":"plan","state":"done","paths":["{PLAN}"],"receipts":[]}}]
```
"#
    )
}

fn clock(minute: u32) -> String {
    format!("{:02}:{:02}", minute / 60, minute % 60)
}

fn minute(text: &str) -> Option<u32> {
    let (hours, minutes) = text.split_once(':')?;
    let two = |s: &str| s.len() == 2 && s.bytes().all(|b| b.is_ascii_digit());
    if !two(hours) || !two(minutes) {
        return None;
    }
    let (hours, minutes): (u32, u32) = (hours.parse().ok()?, minutes.parse().ok()?);
    (hours < 24 && minutes < 60).then_some(hours * 60 + minutes)
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Collect,
    Deliver,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Visit {
    time: String,
    action: Action,
    item: String,
    vehicle: String,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Certificate {
    Conflict { items: Vec<String> },
    EarliestArrival { item: String, arrival: String },
}

#[derive(Debug, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case", deny_unknown_fields)]
enum Plan {
    Feasible { total_cost: i64, stops: Vec<Visit> },
    Infeasible { certificate: Certificate },
}

#[derive(Clone, Debug)]
struct Vehicle {
    id: String,
    capacity: u32,
    price: i64,
}

#[derive(Clone, Debug)]
struct Item {
    id: String,
    from: usize,
    to: usize,
    released: u32,
    deliver_by: u32,
    units: u32,
}

#[derive(Clone, Debug)]
struct Instance {
    places: Vec<&'static str>,
    minutes: Vec<Vec<u32>>,
    vehicles: Vec<Vehicle>,
    items: Vec<Item>,
}

/// Where the solver is. Items are bit sets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Position {
    place: usize,
    vehicle: Option<usize>,
    collected: u32,
    delivered: u32,
}

/// Exact search over the order of stops and the vehicle of each.
struct Search<'a> {
    instance: &'a Instance,
    wanted: u32,
    /// Times and costs already tried at a position.
    seen: BTreeMap<Position, Vec<(u32, i64)>>,
    best: Option<i64>,
}

impl Search<'_> {
    fn visit(&mut self, at: Position, now: u32, cost: i64) {
        if self.best.is_some_and(|best| cost >= best) {
            return;
        }
        if at.delivered == self.wanted {
            self.best = Some(cost);
            return;
        }
        let tried = self.seen.entry(at).or_default();
        if tried.iter().any(|&(t, c)| t <= now && c <= cost) {
            return;
        }
        tried.push((now, cost));
        let instance = self.instance;
        let aboard = at.collected & !at.delivered;
        let load: u32 = (0..instance.items.len())
            .filter(|&k| aboard & (1 << k) != 0)
            .map(|k| instance.items[k].units)
            .sum();
        for (k, item) in instance.items.iter().enumerate() {
            let bit = 1 << k;
            if self.wanted & bit == 0 || at.delivered & bit != 0 {
                continue;
            }
            let carried = at.collected & bit != 0;
            let target = if carried { item.to } else { item.from };
            for (v, vehicle) in instance.vehicles.iter().enumerate() {
                let switching = at.vehicle.is_some_and(|old| old != v);
                if switching && aboard != 0 {
                    continue;
                }
                let arrival = now + instance.travel(at.place, target, switching);
                let leaves = target != DEPOT && (switching || at.place == DEPOT);
                let price = if leaves { vehicle.price } else { 0 };
                let mut next = at;
                next.place = target;
                next.vehicle = Some(v);
                let time = if carried {
                    if arrival > item.deliver_by {
                        continue;
                    }
                    next.delivered |= bit;
                    arrival
                } else {
                    if load + item.units > vehicle.capacity {
                        continue;
                    }
                    next.collected |= bit;
                    arrival.max(item.released)
                };
                self.visit(next, time, cost + price);
            }
        }
    }
}

impl Instance {
    fn travel(&self, from: usize, to: usize, switching: bool) -> u32 {
        if switching {
            self.minutes[from][DEPOT] + self.minutes[DEPOT][to]
        } else {
            self.minutes[from][to]
        }
    }

    fn all(&self) -> u32 {
        (1 << self.items.len()) - 1
    }

    /// The least cost of moving the wanted items, if their deadlines can be met.
    fn optimum(&self, wanted: u32) -> Option<i64> {
        let mut search = Search {
            instance: self,
            wanted,
            seen: BTreeMap::new(),
            best: None,
        };
        let start = Position {
            place: DEPOT,
            vehicle: None,
            collected: 0,
            delivered: 0,
        };
        search.visit(start, START, 0);
        search.best
    }

    /// No item arrives sooner than this, whatever else is moved.
    fn bound(&self, item: &Item) -> u32 {
        let there = START + self.minutes[DEPOT][item.from];
        item.released.max(there) + self.minutes[item.from][item.to]
    }

    /// What the stops cost, if they can be carried out and move everything.
    fn simulate(&self, stops: &[Visit]) -> Option<i64> {
        if stops.len() != 2 * self.items.len() {
            return None;
        }
        let (mut now, mut place, mut cost) = (START, DEPOT, 0);
        let mut current: Option<usize> = None;
        let mut collected = BTreeSet::new();
        let mut aboard = BTreeSet::new();
        for stop in stops {
            let k = self.items.iter().position(|i| i.id == stop.item)?;
            let v = self.vehicles.iter().position(|v| v.id == stop.vehicle)?;
            let (item, vehicle) = (&self.items[k], &self.vehicles[v]);
            let target = match stop.action {
                Action::Collect => item.from,
                Action::Deliver => item.to,
            };
            let switching = current.is_some_and(|old| old != v);
            let time = minute(&stop.time)?;
            if (switching && !aboard.is_empty())
                || time < now + self.travel(place, target, switching)
            {
                return None;
            }
            if target != DEPOT && (switching || place == DEPOT) {
                cost += vehicle.price;
            }
            match stop.action {
                Action::Collect => {
                    if time < item.released || !collected.insert(k) {
                        return None;
                    }
                    aboard.insert(k);
                }
                Action::Deliver => {
                    if time > item.deliver_by || !aboard.remove(&k) {
                        return None;
                    }
                }
            }
            let load: u32 = aboard.iter().map(|&k| self.items[k].units).sum();
            if load > vehicle.capacity {
                return None;
            }
            (now, place, current) = (time, target, Some(v));
        }
        // Twice as many stops as items, none repeated, so all were delivered.
        aboard.is_empty().then_some(cost)
    }

    fn proves(&self, certificate: &Certificate) -> bool {
        let find = |id: &str| self.items.iter().position(|i| i.id == id);
        match certificate {
            Certificate::Conflict { items } => {
                let mut wanted = 0u32;
                for id in items {
                    match find(id) {
                        Some(k) if wanted & (1 << k) == 0 => wanted |= 1 << k,
                        _ => return false,
                    }
                }
                // The whole request says no more than "infeasible" unless
                // every part of it is needed for the conflict.
                let padded = wanted == self.all()
                    && (0..self.items.len())
                        .any(|k| self.optimum(wanted & !(1 << k)).is_none());
                self.optimum(wanted).is_none() && !padded
            }
            Certificate::EarliestArrival { item, arrival } => {
                let (Some(k), Some(arrival)) = (find(item), minute(arrival)) else {
                    return false;
                };
                let item = &self.items[k];
                arrival > item.deliver_by && arrival <= self.bound(item)
            }
        }
    }

    fn request(&self) -> serde_json::Value {
        let mut journeys = Vec::new();
        for a in 0..self.places.len() {
            for b in a + 1..self.places.len() {
                journeys.push(json!({
                    "between": [self.places[a], self.places[b]],
                    "minutes": self.minutes[a][b],
                }));
            }
        }
        let vehicles: Vec<_> = self
            .vehicles
            .iter()
            .map(|v| json!({"id": v.id, "capacity": v.capacity, "price": v.price}))
            .collect();
        let equipment: Vec<_> = self
            .items
            .iter()
            .map(|i| {
                json!({
                    "id": i.id,
                    "from": self.places[i.from],
                    "to": self.places[i.to],
                    "released": clock(i.released),
                    "deliver_by": clock(i.deliver_by),
                    "units": i.units,
                })
            })
            .collect();
        json!({
            "start": clock(START),
            "depot": self.places[DEPOT],
            "journeys": journeys,
            "vehicles": vehicles,
            "equipment": equipment,
        })
    }

    /// One driver, two crates, and a small and a large vehicle.
    fn reference(deliver_by: u32) -> Self {
        let vehicle = |id: &str, capacity, price| Vehicle {
            id: id.into(),
            capacity,
            price,
        };
        let item = |id: &str, released| Item {
            id: id.into(),
            from: DEPOT,
            to: 1,
            released,
            deliver_by,
            units: 1,
        };
        Self {
            places: vec!["Porto", "Lyon"],
            minutes: vec![vec![0, 20], vec![20, 0]],
            vehicles: vec![vehicle("V1", 1, 20), vehicle("V2", 2, 40)],
            items: vec![item("C1", START), item("C2", START + 20)],
        }
    }

    fn generate(level: u8, seed: u64, scenario: usize) -> Self {
        let mut rng = Draw(seed ^ (u64::from(level) << 60) ^ 0x7032_0000);
        let mut places = OFFICES.to_vec();
        for i in (1..places.len()).rev() {
            places.swap(i, rng.below(i + 1));
        }
        places.truncate(4);
        // Distances on a street grid never make a detour shorter.
        let mut points: Vec<(u32, u32)> = Vec::new();
        while points.len() < places.len() {
            let point = (rng.below(5) as u32, rng.below(3) as u32);
            if !points.contains(&point) {
                points.push(point);
            }
        }
        let minutes = points
            .iter()
            .map(|a| {
                let to = |b: &(u32, u32)| 5 * (a.0.abs_diff(b.0) + a.1.abs_diff(b.1));
                points.iter().map(to).collect()
            })
            .collect();
        let count = match level {
            1 => 2 + rng.below(2),
            2 => 3 + rng.below(2),
            _ => 4,
        };
        let items = (0..count)
            .map(|k| {
                let office = 1 + rng.below(3);
                let (from, to) = match scenario {
                    0 => (DEPOT, office),
                    1 => (office, DEPOT),
                    _ => (office, 1 + (office + rng.below(2)) % 3),
                };
                let delay = if level > 1 && k > 0 {
                    5 * (1 + rng.below(6) as u32)
                } else {
                    0
                };
                Item {
                    id: format!("C{}", k + 1),
                    from,
                    to,
                    released: START + delay,
                    deliver_by: START,
                    units: 1 + if level == 3 { rng.below(2) as u32 } else { 0 },
                }
            })
            .collect();
        let mut vehicle = |k: usize, capacity, lowest: i64| Vehicle {
            id: format!("V{k}"),
            capacity,
            price: lowest + 5 * rng.below(4) as i64,
        };
        let vehicles = match level {
            1 => vec![vehicle(1, count as u32, 20)],
            2 => vec![vehicle(1, 2, 20)],
            _ => vec![vehicle(1, 2, 20), vehicle(2, 3, 35), vehicle(3, 6, 60)],
        };
        let mut out = Self {
            places,
            minutes,
            vehicles,
            items,
        };
        let mut deadline = out
            .items
            .iter()
            .map(|i| out.bound(i))
            .max()
            .unwrap_or(START);
        loop {
            out.set_deadline(deadline);
            if out.optimum(out.all()).is_some() {
                break;
            }
            deadline += 5;
        }
        // All times are multiples of five, so five minutes less is too few.
        let deadline = match level {
            1 => deadline + 30,
            3 if !seed.is_multiple_of(2) => deadline - 5,
            _ => deadline + 5 * rng.below(3) as u32,
        };
        out.set_deadline(deadline);
        out
    }

    fn set_deadline(&mut self, deadline: u32) {
        for item in &mut self.items {
            item.deliver_by = deadline;
        }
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
}

#[derive(Clone, Debug)]
pub struct EquipmentMove {
    seed: u64,
    manifest: Manifest,
    visible: Files,
    instance: Instance,
    optimum: Option<i64>,
}

impl EquipmentMove {
    pub fn new(level: u8, seed: u64) -> Result<Self> {
        ensure!((1..=3).contains(&level), "P2 level must be 1, 2, or 3");
        let scenario = (seed % 3) as usize;
        let instance = Instance::generate(level, seed, scenario);
        let name = format!("{level}:{seed}");
        Self::build(level, seed, CLUSTERS[scenario], &name, instance)
    }

    /// The two-crate example, with both deadlines at this minute after midnight.
    pub fn reference(deliver_by: u32) -> Result<Self> {
        ensure!((START..1440).contains(&deliver_by), "deadline out of range");
        let name = format!("reference:{deliver_by}");
        let instance = Instance::reference(deliver_by);
        Self::build(3, 0, "p2-reference", &name, instance)
    }

    fn build(level: u8, seed: u64, cluster: &str, name: &str, instance: Instance) -> Result<Self> {
        let request = serde_json::to_vec_pretty(&instance.request())?;
        let visible = Files::from([
            (TASK_FILE.into(), task().into_bytes()),
            (RULES.into(), RULES_TEXT.as_bytes().to_vec()),
            (REQUEST.into(), request),
        ]);
        let manifest = Manifest {
            v: 1,
            edition: catalog::EDITION.into(),
            panel: Panel::Public,
            batch: "p2".into(),
            seed_commit: digest(format!("roomia-modeltest:p2:v1:{name}").as_bytes()),
            problem: PROBLEM_ID.into(),
            cluster: cluster.into(),
            category: Category::Plan,
            family: Family::Plan,
            level,
            skilled_minutes: [10, 40, 90][level as usize - 1],
            generator: "p2-equipment-move-gen@1".into(),
            checker: "p2-equipment-move-check@1".into(),
            input_sha256: input_hash(&visible)?,
            runtime: None,
            entry: None,
            // Read claims separately so malformed metadata cannot prevent collection.
            write: vec![PLAN.into()],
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
        let optimum = instance.optimum(instance.all());
        Ok(Self {
            seed,
            manifest,
            visible,
            instance,
            optimum,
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
    pub fn grade_workspace(&self, root: &Path, run: Run) -> Result<Bundle> {
        grade(self, root, run, read_claims(root))
    }

    /// Verdicts for the `plan` and `cost` outcomes.
    fn judge(&self, bytes: Option<&[u8]>) -> [bool; 2] {
        match bytes.and_then(|b| serde_json::from_slice(b).ok()) {
            None => [false; 2],
            Some(Plan::Feasible { total_cost, stops }) => {
                let cost = self.instance.simulate(&stops);
                let cheapest = cost == self.optimum && cost == Some(total_cost);
                [cost.is_some(), cheapest]
            }
            Some(Plan::Infeasible { certificate }) => [self.instance.proves(&certificate); 2],
        }
    }
}

impl Problem for EquipmentMove {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
    fn visible_files(&self) -> Files {
        self.visible.clone()
    }
    fn check(&self, session: &mut Session<'_>) -> Result<Outcomes> {
        let verdicts = self
            .judge(session.file(PLAN))
            .map(|ok| if ok { Verdict::Pass } else { Verdict::Fail });
        Ok(self.essential().iter().cloned().zip(verdicts).collect())
    }
}
