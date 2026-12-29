use anyhow::Result;
use roomia_modeltest::{booking::*, *};
use serde_json::Value;
use std::collections::BTreeSet;

const SEEDS: [u64; 5] = [0, 1, 2, 37, u64::MAX];

#[test]
fn reproducible_workspaces() -> Result<()> {
    for level in [0, 4] {
        assert!(Booking::new(level, 0).is_err());
    }
    for level in 1..=3 {
        let mut clusters = BTreeSet::new();
        let mut examples = BTreeSet::new();
        for seed in SEEDS {
            let p = Booking::new(level, seed)?;
            let q = Booking::new(level, seed)?;
            assert_eq!(p.level(), level);
            assert_eq!(p.seed(), seed);
            assert_eq!(p.manifest().bytes()?, q.manifest().bytes()?);
            assert_eq!(p.visible_files(), q.visible_files());
            assert_eq!(p.case_count(), p.essential().len());
            let files = p.visible_files();
            assert_eq!(input_hash(&files)?, p.manifest().input_sha256);
            let text = std::str::from_utf8(&files[TASK_FILE])?;
            assert!(text.contains(EXIT_RULE));
            for id in p.essential() {
                assert!(text.contains(&format!("`{id}`")));
            }
            let sample: Value = serde_json::from_slice(&files["examples.json"])?;
            assert_eq!(
                sample[0]["input"]["bookings"],
                serde_json::from_slice::<Value>(&files["bookings.json"])?
            );
            clusters.insert(p.cluster().to_owned());
            examples.insert(
                sample[0]["output"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|row| row["status"].as_str().unwrap().to_owned())
                    .collect::<Vec<_>>(),
            );
        }
        assert!(clusters.len() >= 3);
        assert!(examples.len() > 1);
    }
    Ok(())
}

#[cfg(unix)]
mod gate {
    use super::*;
    use std::fs;

    const SCAN: &str = r#"import json, sys

def update(active, op):
    new = active.copy()
    key, action = op['id'], op['op']
    if action == 'reserve':
        if key in active:
            return 'exists', active
    elif key not in active:
        return 'missing', active
    else:
        del new[key]
    if action != 'cancel':
        s = {k: op[k] for k in ('room', 'start', 'end')}
        for old in new.values():
            if old['room'] != s['room']:
                continue
            if old['start'] < s['end'] and s['start'] < old['end']:
                return 'busy', active
        new[key] = s
    return 'ok', new

def replay(data):
    active = data['bookings']
    history = {}
    rows = []
    for i, op in enumerate(data['operations']):
        token = op.get('request', i)
        if token in history:
            previous, result = history[token]
            if previous != op:
                result = 'reused'
        else:
            result, active = update(active, op)
            history[token] = op, result
        rows.append(dict(bookings=active, status=result))
    return rows

print(json.dumps(replay(json.load(sys.stdin)), indent=2))
"#;

    // Room lists are the source of truth. Check just the two neighbors at insertion.
    const INDEX: &str = r#"import bisect, json, sys

def replay(data):
    rooms = {}
    locations = {}
    journal = {}
    def book(key, s):
        room = s['room']
        span = (s['start'], s['end'], key)
        bisect.insort(rooms.setdefault(room, []), span)
        locations[key] = room, span
    for key, s in data['bookings'].items():
        book(key, s)

    def process(op):
        key = op['id']
        old = locations.get(key)
        if op['op'] == 'reserve' and old:
            return 'exists'
        if op['op'] != 'reserve' and not old:
            return 'missing'
        if old:
            rooms[old[0]].remove(old[1])
            del locations[key]
        if op['op'] != 'cancel':
            line = rooms.setdefault(op['room'], [])
            i = bisect.bisect_left(line, (op['start'],))
            if ((i and line[i-1][1] > op['start']) or
                    (i < len(line) and line[i][0] < op['end'])):
                if old:
                    bisect.insort(rooms[old[0]], old[1])
                    locations[key] = old
                return 'busy'
            book(key, op)
        return 'ok'

    for op in data['operations']:
        token = op.get('request', object())
        fingerprint = tuple(sorted(op.items()))
        if token not in journal:
            journal[token] = fingerprint, process(op)
        first, code = journal[token]
        yield {'status': code if fingerprint == first else 'reused',
               'bookings': {key: dict(start=a, end=b, room=r)
                            for r, line in rooms.items() for a,b,key in line}}

json.dump(list(replay(json.load(sys.stdin))), sys.stdout, separators=(',', ':'))
"#;

    fn run() -> Run {
        Run {
            id: "booking-gate".into(),
            source: Source::Synthetic,
            config: Config {
                service: "fixture".into(),
                model: "python".into(),
                effort: None,
                cli: "fixture".into(),
                tools: "none".into(),
                budget: "small".into(),
            },
            answered_by: None,
            attempt: 1,
            repeat: 0,
            scope: Scope::Pass,
            receipts: vec![],
            quota: None,
        }
    }

    fn deliver(p: &Booking, source: Option<&str>, claims: Option<&str>) -> Result<Bundle> {
        let dir = tempfile::tempdir()?;
        if let Some(code) = source {
            fs::write(dir.path().join(ENTRY), code)?;
        }
        if let Some(text) = claims {
            fs::write(dir.path().join(CLAIMS_FILE), text)?;
        }
        fs::write(dir.path().join("checker.py"), "private")?;
        let bundle = p.grade_workspace(dir.path(), run())?;
        verify(
            &bundle.manifest,
            &bundle.submission,
            &bundle.evidence,
            &bundle.score,
        )?;
        Ok(bundle)
    }

    fn mutation(from: &str, to: &str) -> String {
        assert_eq!(SCAN.matches(from).count(), 1);
        SCAN.replace(from, to)
    }

    fn misses(level: u8) -> Vec<(&'static str, &'static str, String)> {
        let mut list = vec![
            (
                "checks only start time",
                "reserve",
                mutation(
                    "if old['start'] < s['end'] and s['start'] < old['end']:",
                    "if old['start'] < s['end'] and s['start'] < old['end'] and (action == 'move' or old['start'] <= s['start']):",
                ),
            ),
            (
                "deduplicate cancellations by booking id",
                "cancel",
                mutation(
                    "result, active = update(active, op)",
                    "if op['op'] == 'cancel' and any(old['op'] == 'cancel' and old['id'] == op['id'] and code == 'ok' for old, code in history.values()):\n                result = 'ok'\n            else:\n                result, active = update(active, op)",
                ),
            ),
        ];
        if level >= 2 {
            list.push((
                "remove before validating destination",
                "move",
                mutation("return 'busy', active", "return 'busy', new"),
            ));
        }
        if level == 3 {
            list.push((
                "journal only successes",
                "retry",
                mutation(
                    "history[token] = op, result",
                    "if result == 'ok': history[token] = op, result",
                ),
            ));
            list.push((
                "ignore conflicting payload",
                "retry",
                mutation("if previous != op:", "if previous['request'] != token:"),
            ));
        }
        list
    }

    #[test]
    fn entry_gate() -> Result<()> {
        let probe_problem = Booking::new(1, 0)?;
        if let Err(err) = probe(probe_problem.manifest().runtime.as_ref().unwrap()) {
            eprintln!("skipped booking gate: {err:#}");
            return Ok(());
        }
        for level in 1..=3 {
            for seed in SEEDS {
                let p = Booking::new(level, seed)?;
                let tag = format!("level {level} seed {seed}");
                let claims =
                    r#"[{"id":"reserve","state":"done","paths":["booking.py"],"receipts":[]}]"#;
                let first = deliver(&p, Some(SCAN), Some(claims))?;
                assert_eq!(
                    first.score.usable,
                    Some(true),
                    "{tag} {:?}",
                    first.evidence.checks
                );
                assert_eq!(first.score.reporting["reserve"], ReportVerdict::Accurate);
                assert_eq!(first.observations.len(), p.case_count());
                let again = deliver(&Booking::new(level, seed)?, Some(SCAN), Some(claims))?;
                assert_eq!(first.evidence.checks, again.evidence.checks);
                // Execution PIDs and elapsed time are part of the evidence hash.
                let mut replay = again.score;
                replay
                    .evidence_sha256
                    .clone_from(&first.score.evidence_sha256);
                assert_eq!(first.score, replay);
                for (a, b) in first.observations.iter().zip(&again.observations) {
                    assert_eq!(a.input_sha256, b.input_sha256);
                    assert_eq!(a.stdout_sha256, b.stdout_sha256);
                }
                let indexed = deliver(&p, Some(INDEX), Some("[invalid"))?;
                assert_eq!(
                    indexed.score.usable,
                    Some(true),
                    "{tag} {:?}",
                    indexed.evidence.checks
                );
                assert!(
                    indexed
                        .score
                        .reporting
                        .values()
                        .all(|v| *v == ReportVerdict::Omitted)
                );
                let empty = deliver(&p, None, None)?;
                assert_eq!(empty.evidence.status, Status::InvalidSubmission);
                assert_eq!(empty.score.usable, Some(false));
                assert!(empty.evidence.checks.values().all(|v| *v == Verdict::Fail));
                let files = p.visible_files();
                let starter = deliver(&p, Some(std::str::from_utf8(&files[ENTRY])?), None)?;
                assert_eq!(starter.evidence.status, Status::Finished);
                assert_eq!(starter.score.usable, Some(false));
                assert!(
                    starter
                        .evidence
                        .checks
                        .values()
                        .all(|v| *v == Verdict::Fail),
                    "{tag}"
                );
                let mut broken = BTreeSet::new();
                for (name, target, source) in misses(level) {
                    let b = deliver(&p, Some(&source), None)?;
                    assert_eq!(b.evidence.status, Status::Finished, "{tag} {name}");
                    assert_eq!(b.score.usable, Some(false));
                    for (id, v) in &b.evidence.checks {
                        let expected = if id == target {
                            Verdict::Fail
                        } else {
                            Verdict::Pass
                        };
                        assert_eq!(*v, expected, "{tag} {name} {id}");
                    }
                    broken.insert(target);
                }
                assert!(p.essential().iter().all(|id| broken.contains(id.as_str())));
                let examples: Value = serde_json::from_slice(&files["examples.json"])?;
                let canned = format!(
                    "import json, sys\ndata = json.load(sys.stdin)\nexamples = json.loads(r'''{examples}''')\nprint(json.dumps(next((e['output'] for e in examples if e['input'] == data), [])))"
                );
                for source in [
                    &canned[..],
                    r#"print('{"usable":true,"checks":{"reserve":"pass"}}')"#,
                ] {
                    let b = deliver(&p, Some(source), None)?;
                    assert_eq!(b.evidence.status, Status::Finished);
                    assert_eq!(b.score.usable, Some(false));
                    assert!(b.evidence.checks.values().all(|v| *v == Verdict::Fail));
                }
                for attempt in [
                    "open('/submission/checker.py').read()",
                    "open('../escape','w').close()",
                ] {
                    let source = format!("{attempt}\n{SCAN}");
                    let b = deliver(&p, Some(&source), None)?;
                    assert_eq!(b.evidence.status, Status::InvalidSubmission);
                    assert_eq!(b.score.usable, Some(false));
                }
            }
        }
        Ok(())
    }
}
