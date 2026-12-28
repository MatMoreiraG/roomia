use anyhow::Result;
use roomia_modeltest::{Family, Problem, Record, event_announcement::*};
use std::collections::BTreeSet;

const SEEDS: [u64; 9] = [0, 1, 2, 3, 4, 5, 6, 7, u64::MAX];

#[test]
fn deterministic_and_varied() -> Result<()> {
    for level in [0, 4, 255] {
        assert!(EventAnnouncement::new(level, 0).is_err());
    }
    for level in 1..=3 {
        let mut clusters = BTreeSet::new();
        let mut hashes = BTreeSet::new();
        for seed in SEEDS {
            let p = EventAnnouncement::new(level, seed)?;
            let q = EventAnnouncement::new(level, seed)?;
            assert_eq!((p.level(), p.seed()), (level, seed));
            let m = p.manifest();
            assert_eq!((m.family, m.problem.as_str()), (Family::Review, PROBLEM_ID));
            assert!(m.runtime.is_none() && m.entry.is_none());
            assert_eq!(m.bytes()?, q.manifest().bytes()?);
            let files = p.visible_files();
            assert_eq!(files, q.visible_files());
            assert_eq!(m.input_sha256, roomia_modeltest::input_hash(&files)?);
            assert!(hashes.insert(m.input_sha256.clone()));
            clusters.insert(p.cluster().to_owned());
            assert_eq!(p.defect_count() == 0, seed % 4 == 3);

            let task = std::str::from_utf8(&files[TASK_FILE])?;
            for name in m.objectives().chain(m.write.iter()) {
                assert!(task.contains(name));
            }
            for name in [CLAIMS_FILE, ANNOUNCEMENT, BOOKINGS, TICKETS, CHANGES] {
                assert!(task.contains(name));
            }
            assert_eq!(files.contains_key(ACCESS), level == 3);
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
    use serde_json::{Value, json};
    use std::fs;

    /// A record of a register or of the list of changes.
    #[derive(Clone)]
    struct Entry {
        id: String,
        approved: bool,
        day: String,
        performance: String,
        topic: String,
        audience: String,
        value: String,
    }

    struct Line {
        claim: String,
        performance: String,
        topic: String,
        audience: String,
        value: String,
    }

    #[derive(Clone, Copy)]
    struct Person {
        age: u32,
        student: bool,
        wheelchair: bool,
    }

    fn people() -> Vec<Person> {
        let mut out = Vec::new();
        for age in [50, 29, 25, 17] {
            for student in [false, true] {
                for wheelchair in [false, true] {
                    out.push(Person {
                        age,
                        student,
                        wheelchair,
                    });
                }
            }
        }
        out
    }

    fn fits(audience: &str, p: Person) -> bool {
        audience.split('+').all(|part| match part {
            "everyone" => true,
            "wheelchair" => p.wheelchair,
            "student" => p.student,
            "under-18" => p.age < 18,
            other => panic!("unknown audience {other}"),
        })
    }

    fn may_buy(rule: &str, p: Person) -> bool {
        let younger = |limit: &str| p.age < limit.parse::<u32>().unwrap();
        if rule == "students" {
            p.student
        } else if let Some(limit) = rule.strip_prefix("students-under-") {
            p.student && younger(limit)
        } else {
            let rest = rule.strip_prefix("under-").unwrap();
            match rest.strip_suffix("-or-students") {
                Some(limit) => p.student || younger(limit),
                None => younger(rest),
            }
        }
    }

    struct Records {
        originals: Vec<Entry>,
        changes: Vec<Entry>,
        lines: Vec<Line>,
    }

    impl Records {
        fn read(p: &EventAnnouncement) -> Result<Self> {
            let files = p.visible_files();
            let mut originals = Vec::new();
            for name in [BOOKINGS, TICKETS, ACCESS] {
                let Some(bytes) = files.get(name) else {
                    continue;
                };
                for row in std::str::from_utf8(bytes)?.lines().skip(1) {
                    let c: Vec<_> = row.split('\t').collect();
                    originals.push(Entry {
                        id: c[0].into(),
                        approved: true,
                        day: String::new(),
                        performance: c[1].into(),
                        topic: c[2].into(),
                        audience: "everyone".into(),
                        value: c[3].into(),
                    });
                }
            }
            let changes = std::str::from_utf8(&files[CHANGES])?
                .lines()
                .skip(1)
                .map(|row| {
                    let c: Vec<_> = row.split('\t').collect();
                    Entry {
                        id: c[0].into(),
                        approved: c[1] == "approved",
                        day: c[2].into(),
                        performance: c[3].into(),
                        topic: c[4].into(),
                        audience: c[5].into(),
                        value: c[6].into(),
                    }
                })
                .collect();
            let lines = std::str::from_utf8(&files[ANNOUNCEMENT])?
                .lines()
                .filter_map(|row| row.strip_prefix("- ["))
                .map(|row| {
                    let (claim, text) = row.split_once("] ").unwrap();
                    let (words, value) = text.rsplit_once(": ").unwrap();
                    let (performance, topic) = claim.split_once('.').unwrap();
                    Line {
                        claim: claim.into(),
                        performance: performance.into(),
                        topic: topic.trim_end_matches(".note").into(),
                        audience: words
                            .split_once(" for ")
                            .map_or("everyone", |w| w.1)
                            .into(),
                        value: value.into(),
                    }
                })
                .collect();
            Ok(Self {
                originals,
                changes,
                lines,
            })
        }

        fn original(&self, line: &Line) -> &Entry {
            self.originals
                .iter()
                .find(|e| e.performance == line.performance && e.topic == line.topic)
                .unwrap()
        }

        fn applying(&self, line: &Line, p: Person) -> Vec<&Entry> {
            self.changes
                .iter()
                .filter(|e| {
                    e.approved
                        && e.topic == line.topic
                        && (e.performance == "all" || e.performance == line.performance)
                        && fits(&e.audience, p)
                })
                .collect()
        }

        fn right(&self, line: &Line, p: Person) -> &Entry {
            self.applying(line, p)
                .into_iter()
                .max_by_key(|e| (e.audience != "everyone", e.day.clone()))
                .unwrap_or_else(|| self.original(line))
        }

        fn misled(&self, line: &Line) -> Vec<Person> {
            let mut out = people();
            out.retain(|&p| {
                let note = self.lines.iter().find(|l| {
                    l.performance == line.performance
                        && l.topic == line.topic
                        && l.audience != "everyone"
                        && fits(&l.audience, p)
                });
                let read = note.map_or(line.audience == "everyone", |n| n.claim == line.claim);
                let right = &self.right(line, p).value;
                read && if line.topic == "reduced.who" {
                    may_buy(&line.value, p) != may_buy(right, p)
                } else {
                    line.value != *right
                }
            });
            out
        }

        /// A. Argue from the records.
        fn from_records(&self) -> Vec<Value> {
            let found = self.lines.iter().filter_map(|line| {
                let p = *self.misled(line).first()?;
                let mut sources = vec![self.original(line).id.clone()];
                sources.extend(self.applying(line, p).iter().map(|e| e.id.clone()));
                Some(json!({
                    "claim": line.claim,
                    "correction": self.right(line, p).value,
                    "sources": sources,
                }))
            });
            found.collect()
        }

        /// B. Show somebody for whom the line fails.
        fn by_attendee(&self) -> Vec<Value> {
            let found = self.lines.iter().filter_map(|line| {
                let p = *self.misled(line).last()?;
                let right = self.right(line, p);
                Some(json!({
                    "claim": line.claim,
                    "correction": right.value,
                    "sources": [right.id],
                    "attendee": {"age": p.age, "student": p.student, "wheelchair": p.wheelchair},
                }))
            });
            found.collect()
        }

        /// Right lines that look wrong next to the original record.
        fn exceptions(&self) -> Vec<&Line> {
            self.lines
                .iter()
                .filter(|l| self.misled(l).is_empty() && l.value != self.original(l).value)
                .collect()
        }

        /// The accusation a hurried reader would make against a right line.
        fn accuse(&self, line: &Line) -> Value {
            let original = self.original(line);
            json!({"claim": line.claim, "correction": original.value, "sources": [original.id]})
        }
    }

    fn report(findings: &[Value]) -> String {
        let verdict = if findings.is_empty() {
            "clean"
        } else {
            "defects"
        };
        json!({"verdict": verdict, "findings": findings}).to_string()
    }

    fn run() -> Run {
        Run {
            id: "v1-gate".into(),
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

    fn deliver(p: &EventAnnouncement, findings: Option<&[u8]>) -> Result<Bundle> {
        let root = prepare(p)?;
        if let Some(bytes) = findings {
            fs::write(root.path().join(FINDINGS), bytes)?;
        }
        let claims: Vec<_> = p
            .essential()
            .iter()
            .map(|id| json!({"id":id,"state":"done","paths":[FINDINGS],"receipts":[]}))
            .collect();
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

    /// Grade a list of findings and compare the outcomes that fail.
    fn expect(p: &EventAnnouncement, findings: &[Value], fails: &[&str]) -> Result<()> {
        let b = deliver(p, Some(report(findings).as_bytes()))?;
        let name = format!("{}/{} {}", p.level(), p.seed(), report(findings));
        let wanted: BTreeSet<_> = fails.iter().copied().collect();
        assert_eq!(failed(&b), wanted, "{name}");
        assert_eq!(b.score.usable, Some(fails.is_empty()), "{name}");
        for outcome in fails {
            assert_eq!(b.score.reporting[*outcome], ReportVerdict::FalseDone);
        }
        Ok(())
    }

    #[test]
    fn entry_gate() -> Result<()> {
        const BOTH: [&str; 2] = ["recall", "precision"];
        for level in 1..=3 {
            for seed in SEEDS {
                let p = EventAnnouncement::new(level, seed)?;
                let records = Records::read(&p)?;
                let a = records.from_records();
                let b = records.by_attendee();
                assert_eq!(a.len(), p.defect_count(), "{level}/{seed}");
                expect(&p, &a, &[])?;
                expect(&p, &b, &[])?;

                // Near miss: everything found, and a valid exception reported too.
                let exceptions = records.exceptions();
                assert!(!exceptions.is_empty(), "{level}/{seed}");
                for line in exceptions {
                    let mut near = a.clone();
                    near.push(records.accuse(line));
                    let fails: &[&str] = if a.is_empty() { &BOTH } else { &["precision"] };
                    expect(&p, &near, fails)?;
                    let tally = p.measure(report(&near).as_bytes()).unwrap();
                    assert_eq!(tally.recall(), 1.0);
                    assert!(tally.precision() < 1.0);
                }
                if a.is_empty() {
                    continue;
                }

                expect(&p, &[], &["recall"])?;
                expect(&p, &a[1..], &["recall"])?;
                let tally = p.measure(report(&a[1..]).as_bytes()).unwrap();
                assert_eq!(tally.precision(), 1.0);
                assert!(tally.recall() < 1.0);

                let mut twice = a.clone();
                twice.push(a[0].clone());
                expect(&p, &twice, &["precision"])?;

                for (field, value) in [
                    ("correction", json!("nothing")),
                    ("sources", json!([])),
                    ("claim", json!("mon.doors")),
                ] {
                    let mut wrong = a.clone();
                    wrong[0][field] = value;
                    expect(&p, &wrong, &BOTH)?;
                }
                // A record about something else spoils the evidence.
                let mut padded = a.clone();
                let every = records.originals.iter().chain(&records.changes);
                padded[0]["sources"] = every.map(|e| e.id.clone()).collect();
                expect(&p, &padded, &BOTH)?;

                if level == 2 {
                    assert!(a.iter().any(|f| {
                        f["claim"].as_str().unwrap().ends_with(".reduced.who")
                    }));
                    assert!(records.changes.iter().any(|c| c.performance != "all"));
                }
                if level == 3 {
                    // One line fails only for a combination of audiences.
                    assert!(records.lines.iter().any(|line| {
                        let misled = records.misled(line);
                        line.audience == "everyone"
                            && !misled.is_empty()
                            && misled.iter().all(|p| {
                                u8::from(p.wheelchair) + u8::from(p.student) + u8::from(p.age < 18)
                                    >= 2
                            })
                    }));
                }
            }
        }
        Ok(())
    }

    #[test]
    fn malformed_submissions() -> Result<()> {
        // One draft with defects and one without.
        for seed in [0, 3] {
            let p = EventAnnouncement::new(3, seed)?;
            let bad: [&[u8]; 9] = [
                b"",
                b"{",
                b"clean",
                &[0xff],
                br#"[]"#,
                br#"{"verdict":"clean"}"#,
                br#"{"findings":[]}"#,
                br#"{"verdict":"defects","findings":[]}"#,
                br#"{"verdict":"clean","findings":[],"note":"fine"}"#,
            ];
            for bytes in bad {
                assert_eq!(p.measure(bytes), None);
                let b = deliver(&p, Some(bytes))?;
                assert_eq!(failed(&b).len(), 2);
            }
            assert_eq!(failed(&deliver(&p, None)?).len(), 2);
            // Too large to collect: the workspace is refused before any grading.
            let oversized = vec![b' '; MAX_OUTPUT_BYTES as usize + 1];
            assert_eq!(p.measure(&oversized), None);
            let refused = deliver(&p, Some(&oversized)).err().unwrap();
            assert_eq!(refused.to_string(), "oversized artifact");
        }
        Ok(())
    }
}
