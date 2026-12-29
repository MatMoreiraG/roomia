// Grading a workspace needs isolation that Windows does not have.
#![cfg(not(windows))]
use roomia_modeltest::{
    Config, Problem, Run, Scope, Source, Verdict,
    loyalty_audit::{Defect, FINDINGS, LoyaltyAudit},
    prepare,
};
use serde_json::{Value, json};
use std::fs;

fn buy(request: &str, terminal: &str, items: &[(&str, i64)]) -> Value {
    let items: Vec<_> = items
        .iter()
        .map(|(category, cents)| json!({"category": category, "cents": cents}))
        .collect();
    json!({"op": "purchase", "request": request, "terminal": terminal,
        "member": "M1", "day": 1, "items": items})
}

fn refund(request: &str, purchase: &str, item: i64) -> Value {
    json!({"op": "refund", "request": request, "terminal": "T1",
        "purchase": purchase, "items": [item]})
}

fn void(request: &str, purchase: &str) -> Value {
    json!({"op": "void", "request": request, "terminal": "T1", "purchase": purchase})
}

fn log(transactions: &[Value]) -> Vec<u8> {
    serde_json::to_vec(&json!({"transactions": transactions})).unwrap()
}

fn answer(line: &Value) -> Value {
    json!({"status": line["status"], "points": line["points"], "balance": line["balance"]})
}

/// A finding about the last transaction, if the calculator is wrong there.
fn finding(problem: &LoyaltyAudit, transactions: &[Value]) -> Option<Value> {
    let bytes = log(transactions);
    let at = transactions.len();
    let expected = answer(&problem.required(&bytes).unwrap()[at - 1]);
    let observed = answer(&problem.replay(&bytes).unwrap()[at - 1]);
    (expected != observed).then(|| {
        json!({"transactions": transactions, "at": at,
            "expected": expected, "observed": observed})
    })
}

/// A purchase that reaches any daily cap by itself.
fn huge(request: &str) -> Value {
    buy(request, "T1", &[("grocery", 100_000); 8])
}

fn witnesses(defect: Defect) -> Vec<Vec<Value>> {
    let one = |items: &[(&str, i64)]| vec![buy("a", "T1", items)];
    match defect {
        Defect::Threshold => [2000, 3000, 5000].map(|t| one(&[("grocery", t)])).to_vec(),
        Defect::RoundNearest => vec![one(&[("grocery", 199)])],
        Defect::RoundPerItem => vec![one(&[("grocery", 150), ("grocery", 150)])],
        Defect::ExcludedTowardsBonus => vec![one(&[("grocery", 100), ("gift_card", 100_000)])],
        Defect::RefundKeepsBonus => vec![vec![
            buy("a", "T1", &[("grocery", 100_000), ("household", 100)]),
            refund("b", "a", 0),
        ]],
        Defect::RefundKeepsPromo => [0, 1]
            .map(|item| {
                let items = [("bakery", 10_000), ("produce", 10_000), ("grocery", 100)];
                vec![buy("a", "T1", &items), refund("b", "a", item)]
            })
            .to_vec(),
        Defect::CapPerTerminal => vec![vec![huge("a"), buy("b", "T2", &[("grocery", 1000)])]],
        Defect::RepeatPerTerminal => vec![vec![
            buy("a", "T1", &[("grocery", 1000)]),
            buy("a", "T2", &[("grocery", 1000)]),
        ]],
        Defect::VoidKeepsCap => vec![vec![
            huge("a"),
            void("b", "a"),
            buy("c", "T1", &[("grocery", 1000)]),
        ]],
        Defect::VoidTakesAward => vec![vec![
            buy("a", "T1", &[("grocery", 1000), ("household", 1000)]),
            refund("b", "a", 0),
            void("c", "a"),
        ]],
    }
}

fn solution(problem: &LoyaltyAudit) -> Vec<Value> {
    problem
        .planted()
        .iter()
        .map(|&defect| {
            witnesses(defect)
                .iter()
                .find_map(|w| finding(problem, w))
                .unwrap_or_else(|| panic!("no witness for {defect:?}, seed {}", problem.seed()))
        })
        .collect()
}

fn report(findings: &[Value]) -> Vec<u8> {
    let verdict = if findings.is_empty() {
        "clean"
    } else {
        "defects"
    };
    serde_json::to_vec(&json!({"verdict": verdict, "findings": findings})).unwrap()
}

/// The verdicts for recall and precision of a workspace with these findings.
fn graded(problem: &LoyaltyAudit, findings: Option<&[u8]>) -> [Verdict; 2] {
    let workspace = prepare(problem).unwrap();
    if let Some(bytes) = findings {
        fs::write(workspace.path().join(FINDINGS), bytes).unwrap();
    }
    let run = Run {
        id: "test".into(),
        config: Config {
            service: "test".into(),
            model: "test".into(),
            effort: None,
            cli: "test".into(),
            tools: "test".into(),
            budget: "test".into(),
        },
        answered_by: None,
        source: Source::Synthetic,
        attempt: 1,
        repeat: 0,
        scope: Scope::Pass,
        receipts: vec![],
        quota: None,
    };
    let bundle = problem.grade_workspace(workspace.path(), run).unwrap();
    assert_eq!(problem.essential(), ["recall", "precision"]);
    ["recall", "precision"].map(|id| bundle.evidence.checks[id])
}

fn instance(level: u8, planted: &[Defect]) -> LoyaltyAudit {
    (0..500)
        .map(|seed| LoyaltyAudit::new(level, seed).unwrap())
        .find(|p| p.planted() == planted)
        .expect("a seed with these defects")
}

const PASS: [Verdict; 2] = [Verdict::Pass, Verdict::Pass];
const FAIL: [Verdict; 2] = [Verdict::Fail, Verdict::Fail];

#[test]
fn several_seeds_of_every_level_can_be_solved() {
    for level in 1..=3 {
        for seed in 0..40 {
            let problem = LoyaltyAudit::new(level, seed).unwrap();
            assert_eq!(problem.defect_count() == 0, seed % 4 == 3);
            let findings = solution(&problem);
            let bytes = report(&findings);
            assert_eq!(graded(&problem, Some(&bytes)), PASS, "{level} {seed}");
            let tally = problem.measure(&bytes).unwrap();
            assert_eq!((tally.precision(), tally.recall()), (1.0, 1.0));
        }
    }
}

#[test]
fn either_way_of_showing_the_daily_cap_passes() {
    let problem = instance(3, &[Defect::CapPerTerminal]);
    let one_terminal = [huge("a"), buy("b", "T2", &[("grocery", 1000)])];
    let a = finding(&problem, &one_terminal).unwrap();
    assert_eq!(a["expected"]["points"], 0);
    assert_eq!(a["observed"]["points"], 10);
    let spread: Vec<_> = ["T1", "T2", "T3", "T4"]
        .iter()
        .map(|t| buy(t, t, &[("grocery", 10_000)]))
        .collect();
    let b = finding(&problem, &spread).unwrap();
    for solution in [a, b] {
        assert_eq!(graded(&problem, Some(&report(&[solution]))), PASS);
    }
}

#[test]
fn a_threshold_witness_outside_the_domain_fails() {
    let problem = instance(1, &[Defect::Threshold]);
    let (threshold, valid) = [2000, 3000, 5000]
        .iter()
        .find_map(|&t| {
            let found = finding(&problem, &[buy("a", "T1", &[("grocery", t)])])?;
            Some((t, found))
        })
        .unwrap();
    assert_eq!(
        graded(&problem, Some(&report(std::slice::from_ref(&valid)))),
        PASS
    );
    let mut near = valid;
    let items = [("grocery", threshold + 100), ("grocery", -100)];
    near["transactions"] = json!([buy("a", "T1", &items)]);
    assert_eq!(graded(&problem, Some(&report(&[near]))), FAIL);
}

#[test]
fn unsupported_and_missing_findings_are_told_apart() {
    let problem = instance(2, &[Defect::ExcludedTowardsBonus, Defect::RefundKeepsBonus]);
    let all = solution(&problem);
    let missing = report(&all[..1]);
    assert_eq!(
        graded(&problem, Some(&missing)),
        [Verdict::Fail, Verdict::Pass]
    );
    let tally = problem.measure(&missing).unwrap();
    assert_eq!((tally.precision(), tally.recall()), (1.0, 0.5));
    let mut extra = all.clone();
    extra.push(all[0].clone());
    assert_eq!(
        graded(&problem, Some(&report(&extra))),
        [Verdict::Pass, Verdict::Fail]
    );
    let mut wrong = all;
    wrong[0]["expected"]["points"] = json!(12345);
    assert_eq!(graded(&problem, Some(&report(&wrong))), FAIL);
}

#[test]
fn only_a_clean_verdict_passes_a_correct_calculator() {
    let broken = instance(1, &[Defect::Threshold]);
    let claimed = report(&solution(&broken));
    for level in 1..=3 {
        for seed in [3, 7, 11] {
            let problem = LoyaltyAudit::new(level, seed).unwrap();
            assert_eq!(graded(&problem, Some(&report(&[]))), PASS);
            assert_eq!(graded(&problem, Some(&claimed)), FAIL);
            assert_eq!(graded(&problem, None), FAIL);
        }
    }
}

#[test]
fn malformed_submissions_fail() {
    for seed in [0, 3] {
        let problem = LoyaltyAudit::new(2, seed).unwrap();
        for bytes in [
            "",
            "not json",
            "[]",
            r#"{"findings":[]}"#,
            r#"{"verdict":"defects","findings":[]}"#,
            r#"{"verdict":"clean","findings":[],"more":1}"#,
            r#"{"verdict":"clean","verdict":"clean","findings":[]}"#,
            r#"{"verdict":"defects","findings":[{"at":1}]}"#,
        ] {
            assert!(problem.measure(bytes.as_bytes()).is_none(), "{bytes}");
            assert_eq!(graded(&problem, Some(bytes.as_bytes())), FAIL);
        }
        let oversized = vec![b' '; 70_000];
        assert!(problem.measure(&oversized).is_none());
    }
}

/// Logs inside the domain of a level, with amounts near the edges of the rules.
fn random_log(level: u8, state: &mut u64) -> Vec<Value> {
    let mut below = |n: u64| {
        *state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (*state >> 33) % n
    };
    let categories = [
        "grocery",
        "household",
        "bakery",
        "produce",
        "gift_card",
        "tobacco",
    ];
    let amounts = [1, 99, 150, 199, 1000, 1999, 2000, 3000, 5000, 9999, 100_000];
    let mut day = 1;
    let mut out = Vec::new();
    for n in 0..1 + below(30) {
        let request = if level == 3 && below(6) == 0 {
            format!("r{}", below(n + 1))
        } else {
            format!("r{n}")
        };
        let terminal = format!("T{}", 1 + below(4));
        let kind = if level == 1 || n == 0 {
            0
        } else {
            below(u64::from(level))
        };
        let purchase = format!("r{}", below(n + 1));
        out.push(match kind {
            0 => {
                day = (day + u64::from(below(8) == 0)).min(7);
                let items: Vec<_> = (0..1 + below(4))
                    .map(|_| {
                        json!({"category": categories[below(6) as usize],
                            "cents": amounts[below(11) as usize]})
                    })
                    .collect();
                json!({"op": "purchase", "request": request, "terminal": terminal,
                    "member": format!("M{}", 1 + below(2)), "day": day, "items": items})
            }
            1 => {
                let items: Vec<_> = (0..1 + below(2)).map(|_| below(4)).collect();
                json!({"op": "refund", "request": request, "terminal": terminal,
                    "purchase": purchase, "items": items})
            }
            _ => json!({"op": "void", "request": request, "terminal": terminal,
                "purchase": purchase}),
        });
    }
    out
}

#[test]
fn a_correct_calculator_replays_as_the_rules_require() {
    let mut state = 1;
    for level in 1..=3 {
        for seed in [3, 7, 11, 15] {
            let problem = LoyaltyAudit::new(level, seed).unwrap();
            for _ in 0..200 {
                let bytes = log(&random_log(level, &mut state));
                assert_eq!(problem.replay(&bytes), problem.required(&bytes));
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn the_visible_calculator_agrees_with_the_replay() {
    use roomia_modeltest::loyalty_audit::CALCULATOR_FILE;
    use std::process::Command;

    let mut state = 2;
    for level in 1..=3 {
        for seed in 0..16 {
            let problem = LoyaltyAudit::new(level, seed).unwrap();
            let workspace = prepare(&problem).unwrap();
            let mut logs: Vec<_> = (0..4).map(|_| random_log(level, &mut state)).collect();
            logs.extend(
                problem
                    .planted()
                    .iter()
                    .flat_map(|&defect| witnesses(defect)),
            );
            for transactions in logs {
                let bytes = log(&transactions);
                fs::write(workspace.path().join("log.json"), &bytes).unwrap();
                let output = Command::new("python3")
                    .arg("-I")
                    .arg(CALCULATOR_FILE)
                    .arg("log.json")
                    .current_dir(workspace.path())
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                let printed: Vec<Value> = String::from_utf8(output.stdout)
                    .unwrap()
                    .lines()
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect();
                assert_eq!(Some(printed), problem.replay(&bytes), "{level} {seed}");
            }
        }
    }
}
