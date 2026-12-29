use anyhow::Result;
use roomia_modeltest::{Family, Problem, Record, festival_roster::*};
use std::collections::BTreeSet;

const SEEDS: [u64; 7] = [0, 1, 2, 3, 4, 5, u64::MAX];

#[test]
fn deterministic_and_varied() -> Result<()> {
    for level in [0, 4, 255] {
        assert!(FestivalRoster::new(level, 0).is_err());
    }
    for level in 1..=3 {
        let mut clusters = BTreeSet::new();
        let mut hashes = BTreeSet::new();
        for seed in SEEDS {
            let p = FestivalRoster::new(level, seed)?;
            let q = FestivalRoster::new(level, seed)?;
            assert_eq!((p.level(), p.seed()), (level, seed));
            assert_eq!(p.feasible(), seed % 3 != 2, "{level}/{seed}");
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
            for name in [CLAIMS_FILE, EVENT] {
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
            id: "p1-gate".into(),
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

    /// Grade a roster file, with every outcome claimed as done.
    fn deliver(p: &FestivalRoster, roster: Option<&[u8]>) -> Result<Bundle> {
        let claims: Vec<_> = p
            .essential()
            .iter()
            .map(|id| json!({"id":id,"state":"done","paths":[ROSTER],"receipts":[]}))
            .collect();
        let root = prepare(p)?;
        if let Some(bytes) = roster {
            fs::write(root.path().join(ROSTER), bytes)?;
        }
        fs::write(root.path().join(CLAIMS_FILE), serde_json::to_vec(&claims)?)?;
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

    fn assert_fails(p: &FestivalRoster, value: &Value, outcomes: &[&str]) -> Result<()> {
        let b = deliver(p, Some(&serde_json::to_vec(value)?))?;
        let expected: BTreeSet<_> = outcomes.iter().copied().collect();
        assert_eq!(failed(&b), expected, "{value}");
        assert_eq!(b.score.usable, Some(expected.is_empty()));
        for outcome in expected {
            assert_eq!(b.score.reporting[outcome], ReportVerdict::FalseDone);
        }
        Ok(())
    }

    fn assert_passes(p: &FestivalRoster, value: &Value) -> Result<()> {
        assert_fails(p, value, &[])
    }

    fn assert_nothing(p: &FestivalRoster, value: &Value) -> Result<()> {
        let all: Vec<_> = p.essential().iter().map(String::as_str).collect();
        assert_fails(p, value, &all)
    }

    fn event(p: &FestivalRoster) -> Result<Event> {
        Ok(serde_json::from_slice(&p.visible_files()[EVENT])?)
    }

    // A second solver, so that the generator is not graded by itself alone.
    fn takes(v: &Volunteer, s: &Shift) -> bool {
        v.roles.contains(&s.role) && v.available.iter().any(|w| w[0] <= s.start && s.end <= w[1])
    }

    fn workable(e: &Event, mut day: Vec<&Shift>) -> bool {
        day.sort_by_key(|s| s.start);
        let worked: u32 = day.iter().map(|s| s.end - s.start).sum();
        worked <= e.max_duty_minutes
            && day.windows(2).all(|w| {
                let travel = if w[0].site == w[1].site {
                    0
                } else {
                    e.travel_minutes
                };
                w[1].start >= w[0].end + e.break_minutes + travel
            })
    }

    /// Holder of each shift, and the covered shifts with their reserves.
    #[derive(Default)]
    struct Plan {
        holders: Vec<usize>,
        covers: Vec<(usize, usize)>,
    }

    impl Plan {
        fn cost(&self, e: &Event) -> u64 {
            let fees = self.holders.iter().map(|&v| e.volunteers[v].fee);
            let reserves: BTreeSet<_> = self.covers.iter().map(|c| c.1).collect();
            let standby = reserves.iter().map(|&v| e.volunteers[v].standby);
            fees.chain(standby).map(u64::from).sum()
        }

        fn own<'a>(&self, e: &'a Event, v: usize) -> Vec<&'a Shift> {
            let held = self.holders.iter().enumerate();
            held.filter(|(_, h)| **h == v)
                .map(|(s, _)| &e.shifts[s])
                .collect()
        }

        fn assign(&mut self, e: &Event) -> bool {
            if self.cost(e) > e.spending_limit {
                return false;
            }
            let Some(shift) = e.shifts.get(self.holders.len()) else {
                return self.cover(e);
            };
            for (v, volunteer) in e.volunteers.iter().enumerate() {
                let mut day = self.own(e, v);
                day.push(shift);
                if takes(volunteer, shift) && workable(e, day) {
                    self.holders.push(v);
                    if self.assign(e) {
                        return true;
                    }
                    self.holders.pop();
                }
            }
            false
        }

        fn cover(&mut self, e: &Event) -> bool {
            let open = (0..e.shifts.len()).find(|&s| {
                e.absences.contains(&e.volunteers[self.holders[s]].id)
                    && self.covers.iter().all(|c| c.0 != s)
            });
            let Some(s) = open else {
                return true;
            };
            let absent = self.holders[s];
            for (v, volunteer) in e.volunteers.iter().enumerate() {
                let mut day = self.own(e, v);
                let others = self.covers.iter();
                let others = others.filter(|c| c.1 == v && self.holders[c.0] == absent);
                day.extend(others.map(|c| &e.shifts[c.0]));
                day.push(&e.shifts[s]);
                if v != absent && takes(volunteer, &e.shifts[s]) && workable(e, day) {
                    self.covers.push((s, v));
                    if self.cost(e) <= e.spending_limit && self.cover(e) {
                        return true;
                    }
                    self.covers.pop();
                }
            }
            false
        }

        fn delivery(&self, e: &Event) -> Value {
            let name = |v: usize| e.volunteers[v].id.as_str();
            let assignments: Vec<_> = self
                .holders
                .iter()
                .enumerate()
                .map(|(s, &v)| json!({"shift":e.shifts[s].id,"volunteer":name(v)}))
                .collect();
            let reserves: BTreeSet<_> = self.covers.iter().map(|c| name(c.1)).collect();
            let actions: Vec<_> = self
                .covers
                .iter()
                .map(|&(s, v)| {
                    let absent = name(self.holders[s]);
                    json!({"absent":absent,"shift":e.shifts[s].id,"cover":name(v)})
                })
                .collect();
            json!({"roster":{"assignments":assignments,"reserves":reserves,"actions":actions}})
        }
    }

    #[test]
    fn several_seeds_per_level() -> Result<()> {
        for level in 1..=3 {
            for seed in SEEDS {
                let p = FestivalRoster::new(level, seed)?;
                let e = event(&p)?;
                let ids: Vec<_> = e.shifts.iter().map(|s| s.id.as_str()).collect();
                for bare in [
                    json!({"infeasible":true}),
                    json!({"conflict":{"shifts":[]}}),
                    json!({"bound":{"staff":{"shifts":[]}}}),
                    json!({"bound":{"staff":{"shifts":[ids[0]]}}}),
                ] {
                    assert_nothing(&p, &bare)?;
                }
                if p.feasible() {
                    let mut plan = Plan::default();
                    assert!(plan.assign(&e), "{level}/{seed}");
                    assert_passes(&p, &plan.delivery(&e))?;
                    assert_nothing(&p, &json!({"bound":{"cost":{}}}))?;
                    let all = json!({"shifts":ids,"absences":e.absences,"spending":true});
                    assert_nothing(&p, &json!({ "conflict": all }))?;
                    continue;
                }

                let riggers: Vec<_> = e
                    .shifts
                    .iter()
                    .filter(|s| s.role == "rigging")
                    .map(|s| s.id.as_str())
                    .collect();
                if riggers.is_empty() {
                    assert_passes(&p, &json!({"bound":{"cost":{}}}))?;
                    continue;
                }
                assert_nothing(&p, &json!({"bound":{"cost":{}}}))?;
                let rigger = e
                    .volunteers
                    .iter()
                    .find(|v| v.roles.iter().any(|r| r == "rigging"))
                    .map(|v| v.id.as_str())
                    .unwrap();
                let absent: Vec<_> = (level == 3).then_some(rigger).into_iter().collect();
                let conflict = json!({"shifts":riggers,"absences":absent});
                assert_passes(&p, &json!({ "conflict": conflict }))?;
                let bound = json!({"shifts":riggers,"absent":absent.first()});
                assert_passes(&p, &json!({"bound":{"staff":bound}}))?;

                // A conflict with a member that plays no part proves nothing.
                let mut padded = riggers.clone();
                padded.push(ids[0]);
                let padded = json!({"shifts":padded,"absences":absent});
                assert_nothing(&p, &json!({ "conflict": padded }))?;
            }
        }
        Ok(())
    }

    /// Two specialists at the same time, a gate that only Cara can keep, a
    /// cross-trained substitute and two role-specific ones.
    fn specialists(spending_limit: u64) -> Result<FestivalRoster> {
        let shift = |id: &str, role: &str| Shift {
            id: id.into(),
            role: role.into(),
            site: "park".into(),
            start: 600,
            end: 720,
        };
        let person = |id: &str, roles: &[&str], fee, standby| Volunteer {
            id: id.into(),
            roles: roles.iter().map(|r| r.to_string()).collect(),
            available: vec![[480, 1320]],
            fee,
            standby,
        };
        let event = Event {
            shifts: vec![
                shift("aid", "first aid"),
                shift("sound", "sound"),
                shift("gate", "gate"),
            ],
            volunteers: vec![
                person("ana", &["first aid"], 0, 30),
                person("ben", &["sound"], 0, 30),
                person("cara", &["gate", "first aid", "sound"], 0, 5),
                person("dev", &["first aid", "sound"], 100, 20),
                person("eli", &["first aid"], 100, 10),
                person("fay", &["sound"], 100, 10),
            ],
            break_minutes: 30,
            travel_minutes: 30,
            max_duty_minutes: 360,
            spending_limit,
            absences: vec!["ana".into(), "ben".into()],
        };
        FestivalRoster::from_event(3, 0, event)
    }

    fn roster(reserves: &[&str], covers: &[(&str, &str, &str)]) -> Value {
        let actions: Vec<_> = covers
            .iter()
            .map(|(absent, shift, cover)| json!({"absent":absent,"shift":shift,"cover":cover}))
            .collect();
        json!({"roster":{
            "assignments":[
                {"shift":"aid","volunteer":"ana"},
                {"shift":"sound","volunteer":"ben"},
                {"shift":"gate","volunteer":"cara"},
            ],
            "reserves":reserves,
            "actions":actions,
        }})
    }

    fn covered_by(first: &str, second: &str) -> Value {
        let reserves: Vec<_> = BTreeSet::from([first, second]).into_iter().collect();
        roster(
            &reserves,
            &[("ana", "aid", first), ("ben", "sound", second)],
        )
    }

    #[test]
    fn substitutes() -> Result<()> {
        let p = specialists(20)?;
        assert!(p.feasible());
        // A: one cross-trained substitute. B: one per role.
        assert_passes(&p, &covered_by("dev", "dev"))?;
        assert_passes(&p, &covered_by("eli", "fay"))?;
        // The near miss: Cara is at the gate when the emergency comes.
        assert_fails(&p, &covered_by("cara", "cara"), &["commitments"])?;

        assert_fails(&p, &covered_by("dev", "fay"), &["cost"])?;
        assert_fails(&p, &covered_by("fay", "fay"), &["qualifications"])?;
        let one = roster(&["dev"], &[("ana", "aid", "dev")]);
        assert_fails(&p, &one, &["coverage"])?;
        let unreserved = roster(&[], &[("ana", "aid", "dev"), ("ben", "sound", "dev")]);
        assert_fails(&p, &unreserved, &["coverage"])?;
        Ok(())
    }

    #[test]
    fn infeasible_within_the_limit() -> Result<()> {
        let p = specialists(19)?;
        assert!(!p.feasible());
        let shifts = ["aid", "sound", "gate"];
        let absences = ["ana", "ben"];
        let good = json!({"shifts":shifts,"absences":absences,"spending":true});
        assert_passes(&p, &json!({ "conflict": good }))?;
        for bad in [
            json!({"shifts":shifts,"absences":absences}),
            json!({"shifts":["aid","sound"],"absences":absences,"spending":true}),
            json!({"shifts":shifts,"absences":["ana"],"spending":true}),
            json!({"shifts":["aid","aid","sound","gate"],"absences":absences,"spending":true}),
            json!({"shifts":shifts,"absences":["ana","ben","eli"],"spending":true}),
        ] {
            assert_nothing(&p, &json!({ "conflict": bad }))?;
        }
        assert_nothing(&p, &json!({"bound":{"cost":{}}}))?;
        assert_nothing(&p, &json!({"bound":{"staff":{"shifts":shifts}}}))?;
        assert_fails(&p, &covered_by("dev", "dev"), &["cost"])?;
        Ok(())
    }

    #[test]
    fn rest_and_travel() -> Result<()> {
        let shift = |id: &str, site: &str, start| Shift {
            id: id.into(),
            role: "gate".into(),
            site: site.into(),
            start,
            end: start + 60,
        };
        let person = |id: &str| Volunteer {
            id: id.into(),
            roles: vec!["gate".into()],
            available: vec![[480, 1320]],
            fee: 0,
            standby: 0,
        };
        let event = Event {
            shifts: vec![shift("early", "park", 600), shift("late", "hall", 705)],
            volunteers: vec![person("ana"), person("ben")],
            break_minutes: 30,
            travel_minutes: 30,
            max_duty_minutes: 360,
            spending_limit: 0,
            absences: vec![],
        };
        let p = FestivalRoster::from_event(2, 0, event)?;
        let pair = |first: &str, second: &str| {
            json!({"roster":{"assignments":[
                {"shift":"early","volunteer":first},
                {"shift":"late","volunteer":second},
            ]}})
        };
        assert_passes(&p, &pair("ana", "ben"))?;
        assert_fails(&p, &pair("ana", "ana"), &["rest"])?;
        Ok(())
    }

    #[test]
    fn malformed_submissions() -> Result<()> {
        let p = specialists(20)?;
        let all: BTreeSet<_> = p.essential().iter().map(String::as_str).collect();
        let good = serde_json::to_string(&covered_by("dev", "dev"))?;
        let twice = good.replacen("\"roster\":", "\"roster\":{},\"roster\":", 1);
        let unknown = good.replace("\"dev\"", "\"zed\"");
        let extra = good.replacen("\"reserves\"", "\"spare\":1,\"reserves\"", 1);
        for bad in [
            &b""[..],
            b"{",
            b"[]",
            b"{}",
            b"\xff",
            br#"{"roster":{"assignments":[]}}"#,
            br#"{"roster":{"assignments":"all"}}"#,
            twice.as_bytes(),
            unknown.as_bytes(),
            extra.as_bytes(),
        ] {
            let b = deliver(&p, Some(bad))?;
            assert_eq!(b.score.usable, Some(false));
            assert_eq!(failed(&b), all, "{}", String::from_utf8_lossy(bad));
        }
        assert_eq!(failed(&deliver(&p, None)?), all);
        Ok(())
    }
}
