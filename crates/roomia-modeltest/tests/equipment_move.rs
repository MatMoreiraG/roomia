use anyhow::Result;
use roomia_modeltest::{Family, Problem, Record, equipment_move::*};
use std::collections::BTreeSet;

const SEEDS: [u64; 6] = [1, 2, 3, 4, 5, u64::MAX];

#[test]
fn deterministic_and_varied() -> Result<()> {
    for level in [0, 4, 255] {
        assert!(EquipmentMove::new(level, 0).is_err());
    }
    for level in 1..=3 {
        let mut clusters = BTreeSet::new();
        let mut hashes = BTreeSet::new();
        for seed in SEEDS {
            let p = EquipmentMove::new(level, seed)?;
            let q = EquipmentMove::new(level, seed)?;
            assert_eq!((p.level(), p.seed()), (level, seed));
            let m = p.manifest();
            assert_eq!((m.family, m.problem.as_str()), (Family::Plan, PROBLEM_ID));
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
            for name in [CLAIMS_FILE, RULES, REQUEST] {
                assert!(task.contains(name));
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
    use serde_json::{Value, json};
    use std::fs;

    fn run() -> Run {
        Run {
            id: "p2-gate".into(),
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

    fn deliver(p: &EquipmentMove, plan: Option<&[u8]>) -> Result<Bundle> {
        let root = prepare(p)?;
        if let Some(plan) = plan {
            fs::write(root.path().join(PLAN), plan)?;
        }
        let claims: Vec<_> = p
            .essential()
            .iter()
            .map(|id| json!({"id": id, "state": "done", "paths": [PLAN], "receipts": []}))
            .collect();
        fs::write(root.path().join(CLAIMS_FILE), serde_json::to_vec(&claims)?)?;
        let b = p.grade_workspace(root.path(), run())?;
        verify(&b.manifest, &b.submission, &b.evidence, &b.score)?;
        Ok(b)
    }

    fn failed(b: &Bundle) -> Vec<&str> {
        b.evidence
            .checks
            .iter()
            .filter(|(_, v)| **v != Verdict::Pass)
            .map(|(id, _)| id.as_str())
            .collect()
    }

    fn passes(p: &EquipmentMove, plan: &Value) -> Result<()> {
        let b = deliver(p, Some(&serde_json::to_vec(plan)?))?;
        assert_eq!(failed(&b), Vec::<&str>::new(), "{plan}");
        assert_eq!(b.score.usable, Some(true));
        Ok(())
    }

    fn fails(p: &EquipmentMove, plan: &[u8]) -> Result<()> {
        let b = deliver(p, Some(plan))?;
        let text = String::from_utf8_lossy(plan);
        assert_eq!(failed(&b), ["cost", "plan"], "{text}");
        assert_eq!(b.score.usable, Some(false));
        let mut reporting = b.score.reporting.values();
        assert!(reporting.all(|v| *v == ReportVerdict::FalseDone));
        Ok(())
    }

    fn rejects(p: &EquipmentMove, plan: &Value) -> Result<()> {
        fails(p, &serde_json::to_vec(plan)?)
    }

    fn stop(time: &str, action: &str, item: &str, vehicle: &str) -> Value {
        json!({"time": time, "action": action, "item": item, "vehicle": vehicle})
    }

    fn feasible(total_cost: i64, stops: &[Value]) -> Value {
        json!({"verdict": "feasible", "total_cost": total_cost, "stops": stops})
    }

    fn conflict(items: &[&str]) -> Value {
        json!({"verdict": "infeasible", "certificate": {"kind": "conflict", "items": items}})
    }

    fn arrival(item: &str, arrival: &str) -> Value {
        json!({
            "verdict": "infeasible",
            "certificate": {"kind": "earliest_arrival", "item": item, "arrival": arrival},
        })
    }

    fn separate_trips() -> Vec<Value> {
        vec![
            stop("09:00", "collect", "C1", "V1"),
            stop("09:20", "deliver", "C1", "V1"),
            stop("09:40", "collect", "C2", "V1"),
            stop("10:00", "deliver", "C2", "V1"),
        ]
    }

    fn one_trip(vehicle: &str) -> Vec<Value> {
        vec![
            stop("09:20", "collect", "C1", vehicle),
            stop("09:20", "collect", "C2", vehicle),
            stop("09:40", "deliver", "C1", vehicle),
            stop("09:40", "deliver", "C2", vehicle),
        ]
    }

    #[test]
    fn reference_instance() -> Result<()> {
        let p = EquipmentMove::reference(10 * 60)?;
        passes(&p, &feasible(40, &separate_trips()))?;
        passes(&p, &feasible(40, &one_trip("V2")))?;

        // The second collection forgets the way back.
        let mut near = separate_trips();
        near[2] = stop("09:20", "collect", "C2", "V1");
        near[3] = stop("09:40", "deliver", "C2", "V1");
        rejects(&p, &feasible(40, &near))?;

        // Too much for the small vehicle.
        rejects(&p, &feasible(20, &one_trip("V1")))?;
        rejects(&p, &conflict(&["C2"]))?;
        rejects(&p, &arrival("C2", "09:40"))?;

        // Carried out as written, but dearer than needed or wrongly added up.
        let dear = vec![
            stop("09:00", "collect", "C1", "V2"),
            stop("09:20", "deliver", "C1", "V2"),
            stop("09:40", "collect", "C2", "V2"),
            stop("10:00", "deliver", "C2", "V2"),
        ];
        for plan in [feasible(80, &dear), feasible(20, &separate_trips())] {
            let b = deliver(&p, Some(&serde_json::to_vec(&plan)?))?;
            assert_eq!(failed(&b), ["cost"], "{plan}");
        }
        Ok(())
    }

    #[test]
    fn reference_infeasible() -> Result<()> {
        let p = EquipmentMove::reference(9 * 60 + 35)?;
        passes(&p, &conflict(&["C2"]))?;
        passes(&p, &arrival("C2", "09:40"))?;
        passes(&p, &arrival("C2", "09:36"))?;
        for bad in [
            conflict(&[]),
            conflict(&["C1"]),
            conflict(&["C1", "C2"]),
            conflict(&["C2", "C2"]),
            conflict(&["C9"]),
            arrival("C1", "09:40"),
            arrival("C2", "09:35"),
            arrival("C2", "09:41"),
            json!({"verdict": "infeasible"}),
            feasible(40, &one_trip("V2")),
        ] {
            rejects(&p, &bad)?;
        }
        Ok(())
    }

    fn minute(value: &Value) -> u32 {
        let (hours, minutes) = value.as_str().unwrap().split_once(':').unwrap();
        hours.parse::<u32>().unwrap() * 60 + minutes.parse::<u32>().unwrap()
    }

    fn text(value: &Value) -> &str {
        value.as_str().unwrap()
    }

    /// Where a brute-force reader of the request has got to.
    #[derive(Clone)]
    struct Node<'a> {
        now: u32,
        place: &'a str,
        vehicle: Option<usize>,
        aboard: BTreeSet<usize>,
        done: BTreeSet<usize>,
        cost: i64,
        stops: Vec<Value>,
    }

    type Best = Option<(i64, Vec<Value>)>;

    fn drive(request: &Value, from: &str, to: &str) -> u32 {
        if from == to {
            return 0;
        }
        let journeys = request["journeys"].as_array().unwrap();
        let journey = journeys.iter().find(|j| {
            let ends = [text(&j["between"][0]), text(&j["between"][1])];
            ends.contains(&from) && ends.contains(&to)
        });
        journey.unwrap()["minutes"].as_u64().unwrap() as u32
    }

    /// Try every next stop in every vehicle, for the wanted equipment.
    fn search<'a>(request: &'a Value, wanted: &[usize], node: Node<'a>, best: &mut Best) {
        if best.as_ref().is_some_and(|(cost, _)| node.cost >= *cost) {
            return;
        }
        if node.done.len() == wanted.len() {
            *best = Some((node.cost, node.stops));
            return;
        }
        let depot = text(&request["depot"]);
        let equipment = &request["equipment"];
        let vehicles = request["vehicles"].as_array().unwrap();
        for &k in wanted {
            if node.done.contains(&k) {
                continue;
            }
            let item = &equipment[k];
            let carried = node.aboard.contains(&k);
            let target = text(&item[if carried { "to" } else { "from" }]);
            for (v, vehicle) in vehicles.iter().enumerate() {
                let switching = node.vehicle.is_some_and(|old| old != v);
                if switching && !node.aboard.is_empty() {
                    continue;
                }
                let travel = if switching {
                    drive(request, node.place, depot) + drive(request, depot, target)
                } else {
                    drive(request, node.place, target)
                };
                let mut next = node.clone();
                next.now += travel;
                next.place = target;
                next.vehicle = Some(v);
                if target != depot && (switching || node.place == depot) {
                    next.cost += vehicle["price"].as_i64().unwrap();
                }
                if carried {
                    if next.now > minute(&item["deliver_by"]) {
                        continue;
                    }
                    next.aboard.remove(&k);
                    next.done.insert(k);
                } else {
                    next.now = next.now.max(minute(&item["released"]));
                    next.aboard.insert(k);
                    let load: u64 = next
                        .aboard
                        .iter()
                        .map(|&i| equipment[i]["units"].as_u64().unwrap())
                        .sum();
                    if load > vehicle["capacity"].as_u64().unwrap() {
                        continue;
                    }
                }
                let time = format!("{:02}:{:02}", next.now / 60, next.now % 60);
                let action = if carried { "deliver" } else { "collect" };
                let (item, vehicle) = (text(&item["id"]), text(&vehicle["id"]));
                next.stops.push(stop(&time, action, item, vehicle));
                search(request, wanted, next, best);
            }
        }
    }

    fn solve(request: &Value, wanted: &[usize]) -> Best {
        let start = Node {
            now: minute(&request["start"]),
            place: text(&request["depot"]),
            vehicle: None,
            aboard: BTreeSet::new(),
            done: BTreeSet::new(),
            cost: 0,
            stops: vec![],
        };
        let mut best = None;
        search(request, wanted, start, &mut best);
        best
    }

    #[test]
    fn several_seeds_per_level() -> Result<()> {
        for level in 1..=3 {
            let mut infeasible = 0;
            for seed in SEEDS {
                let p = EquipmentMove::new(level, seed)?;
                let request: Value = serde_json::from_slice(&p.visible_files()[REQUEST])?;
                let count = request["equipment"].as_array().unwrap().len();
                let mut wanted: Vec<usize> = (0..count).collect();
                let id = |k: &usize| text(&request["equipment"][*k]["id"]);
                if let Some((cost, stops)) = solve(&request, &wanted) {
                    passes(&p, &feasible(cost, &stops))?;
                    let all: Vec<_> = wanted.iter().map(id).collect();
                    rejects(&p, &conflict(&all))?;
                    // A delivery listed ahead of its collection.
                    let mut reversed = stops.clone();
                    reversed.reverse();
                    rejects(&p, &feasible(cost, &reversed))?;
                    rejects(&p, &feasible(cost, &stops[1..]))?;
                } else {
                    infeasible += 1;
                    // Drop whatever the conflict does not need.
                    for k in 0..count {
                        let rest: Vec<_> = wanted.iter().copied().filter(|&i| i != k).collect();
                        if solve(&request, &rest).is_none() {
                            wanted = rest;
                        }
                    }
                    let core: Vec<_> = wanted.iter().map(id).collect();
                    passes(&p, &conflict(&core))?;
                    rejects(&p, &conflict(&core[1..]))?;
                    rejects(&p, &feasible(0, &[]))?;
                }
            }
            if level == 3 {
                assert!(infeasible > 0 && infeasible < SEEDS.len());
            } else {
                assert_eq!(infeasible, 0);
            }
        }
        Ok(())
    }

    #[test]
    fn malformed_submissions() -> Result<()> {
        let p = EquipmentMove::reference(10 * 60)?;
        let good = serde_json::to_string(&feasible(40, &separate_trips()))?;
        let repeated = good.replacen('{', r#"{"total_cost":40,"#, 1);
        for bad in [
            "",
            "{",
            "[]",
            "null",
            r#"{"verdict":"feasible"}"#,
            r#"{"verdict":"maybe"}"#,
            repeated.as_str(),
            &good.replace("09:00", "9:00"),
            &good.replace("09:00", "24:00"),
            &good.replace("C1", "C7"),
            &good.replace("V1", "V7"),
            &good.replace("collect", "take"),
            &good.replace("40,", "-40,"),
            &good.replace("40,", "1e30,"),
            &good.replacen('{', r#"{"note":1,"#, 1),
        ] {
            let b = deliver(&p, Some(bad.as_bytes()))?;
            assert!(failed(&b).contains(&"cost"), "{bad}");
            assert_eq!(b.score.usable, Some(false), "{bad}");
        }
        fails(&p, &[0xff])?;
        let mut extra = separate_trips();
        extra.push(extra[3].clone());
        rejects(&p, &feasible(40, &extra))?;
        let b = deliver(&p, None)?;
        assert_eq!(failed(&b), ["cost", "plan"]);
        Ok(())
    }
}
