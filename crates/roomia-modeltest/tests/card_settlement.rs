use anyhow::Result;
use roomia_modeltest::{Family, Problem, Record, card_settlement::*, catalog};
use std::collections::BTreeSet;

const SEEDS: [u64; 6] = [1, 2, 3, 4, 5, u64::MAX];

#[test]
fn edition_builds_distinct_observations() -> Result<()> {
    assert!(catalog::problems("unknown").is_empty());
    let mut ids = BTreeSet::new();
    let entries = catalog::problems("2026.1");
    for entry in &entries {
        assert!(ids.insert(&entry.id));
        let built = entry.build()?;
        let m = built.manifest();
        assert_eq!(m.edition, "2026.1");
        assert_eq!(
            (entry.level, entry.family, &entry.cluster),
            (m.level, m.family, &m.cluster)
        );
        assert!(!entry.cluster.is_empty());
    }
    for (family, problem) in [
        (Family::Code, roomia_modeltest::booking::PROBLEM_ID),
        (Family::Data, PROBLEM_ID),
        (
            Family::Data,
            roomia_modeltest::quotation_workbook::PROBLEM_ID,
        ),
        (
            Family::Document,
            roomia_modeltest::travel_notice::PROBLEM_ID,
        ),
    ] {
        for level in 1..=3 {
            let seeds: BTreeSet<_> = entries
                .iter()
                .filter(|e| e.family == family && e.level == level && e.id.starts_with(problem))
                .map(|e| e.seed)
                .collect();
            assert_eq!(seeds, BTreeSet::from([1, 2, 3, 4]));
        }
    }
    Ok(())
}

#[test]
fn deterministic_and_varied() -> Result<()> {
    for level in [0, 4, 255] {
        assert!(CardSettlement::new(level, 0).is_err());
    }
    for level in 1..=3 {
        let mut clusters = BTreeSet::new();
        let mut patterns = BTreeSet::new();
        let mut hashes = BTreeSet::new();
        for seed in SEEDS {
            let p = CardSettlement::new(level, seed)?;
            let q = CardSettlement::new(level, seed)?;
            assert_eq!((p.level(), p.seed()), (level, seed));
            let m = p.manifest();
            assert_eq!(m.family, Family::Data);
            assert_eq!(m.problem, PROBLEM_ID);
            assert!(m.runtime.is_none() && m.entry.is_none());
            assert_eq!(m.bytes()?, q.manifest().bytes()?);
            let files = p.visible_files();
            assert_eq!(files, q.visible_files());
            assert_eq!(m.input_sha256, roomia_modeltest::input_hash(&files)?);
            assert!(hashes.insert(m.input_sha256.clone()));
            let task = std::str::from_utf8(&files[TASK_FILE])?;
            for name in m.objectives().chain(m.write.iter()) {
                assert!(task.contains(name));
            }
            assert!(task.contains(CLAIMS_FILE));
            clusters.insert(p.cluster().to_owned());
            let statements: Vec<serde_json::Value> =
                serde_json::from_slice(&files["inputs/processor.json"])?;
            let till: Vec<serde_json::Value> = serde_json::from_slice(&files["inputs/till.json"])?;
            assert_eq!(p.case_count(), statements.len());
            let orphans = till
                .iter()
                .filter(|t| !statements.iter().any(|s| t["batch"] == s["batch"]))
                .count();
            patterns.insert(orphans);
            if level == 3 {
                assert!(till.len() > 150 && p.case_count() > 65);
                assert!(till.iter().any(|t| t["kind"] == "chargeback"));
            }
        }
        assert!(clusters.len() >= 3 && patterns.len() >= 3);
    }
    Ok(())
}

#[cfg(unix)]
mod gate {
    use super::*;
    use roomia_modeltest::{
        Bundle, Config, Files, ReportVerdict, Run, Scope, Source, Verdict, prepare, verify,
    };
    use serde::Deserialize;
    use std::{collections::BTreeMap, fs};

    #[derive(Deserialize)]
    struct Ticket {
        transaction: String,
        batch: String,
        kind: String,
        cents: i64,
    }
    #[derive(Deserialize)]
    struct Credit {
        deposit: String,
        reference: String,
        account: String,
        day: i64,
        cents: i64,
    }
    #[derive(Deserialize)]
    struct Batch {
        batch: String,
        plan: String,
        day: i64,
        account: String,
        gross: i64,
    }
    #[derive(Deserialize)]
    struct Rule {
        plan: String,
        from: i64,
        bps: i64,
        minimum: i64,
        flat: i64,
        dispute: i64,
    }
    struct Input {
        till: Vec<Ticket>,
        bank: Vec<Credit>,
        batches: Vec<Batch>,
        rules: Vec<Rule>,
    }
    impl Input {
        fn read(p: &CardSettlement) -> Result<Self> {
            let files = p.visible_files();
            Ok(Self {
                till: serde_json::from_slice(&files["inputs/till.json"])?,
                bank: serde_json::from_slice(&files["inputs/deposits.json"])?,
                batches: serde_json::from_slice(&files["inputs/processor.json"])?,
                rules: serde_json::from_slice(&files["inputs/fees.json"])?,
            })
        }
    }

    #[derive(Clone, Default, Debug, PartialEq, Eq)]
    struct Line {
        tickets: BTreeSet<String>,
        deposits: BTreeSet<String>,
        unresolved: bool,
        fee: i64,
        net: i64,
    }

    #[derive(Clone, Default, Debug, PartialEq, Eq)]
    struct Report {
        rows: BTreeMap<String, Line>,
        issues: BTreeSet<(String, String, i64)>,
        totals: BTreeMap<String, i64>,
    }
    impl Report {
        fn issue(&mut self, id: &str, reason: &str, value: i64) {
            assert!(self.issues.insert((id.into(), reason.into(), value)));
        }
        fn total(&mut self, key: &str, amount: i64) {
            *self.totals.entry(key.into()).or_default() += amount;
        }
    }

    // A. Post the three ledgers by batch, then scan credits by date. Within
    // each account and amount all windows have equal length, so the earliest
    // open batch can always take the earliest available credit (exchange).
    fn ledger(input: &Input) -> Report {
        let mut out = Report::default();
        let mut by_batch = BTreeMap::new();
        for b in &input.batches {
            by_batch.insert(&b.batch, b);
            out.rows.insert(b.batch.clone(), Line::default());
        }
        let mut base = BTreeMap::new();
        let mut reversals = BTreeMap::new();
        let mut balance = BTreeMap::new();
        for key in ["sales", "refunds", "chargebacks", "applied", "unapplied"] {
            out.total(key, 0);
        }
        for t in &input.till {
            out.total(&format!("{}s", t.kind), t.cents);
            let Some(row) = out.rows.get_mut(&t.batch) else {
                out.issue(&t.transaction, "till", t.cents);
                continue;
            };
            row.tickets.insert(t.transaction.clone());
            *balance.entry(&t.batch).or_insert(0) += t.cents;
            match t.kind.as_str() {
                "sale" => *base.entry(&t.batch).or_insert(0) += t.cents,
                "chargeback" => *reversals.entry(&t.batch).or_insert(0) += 1,
                "refund" => (),
                _ => unreachable!(),
            }
        }
        let mut rules: Vec<_> = input.rules.iter().collect();
        rules.sort_by_key(|r| r.from);
        let mut residual = BTreeMap::new();
        for b in &input.batches {
            let plan = rules
                .iter()
                .rev()
                .find(|r| r.from <= b.day && r.plan == b.plan)
                .unwrap();
            let diff = balance[&b.batch] - b.gross;
            if diff != 0 {
                out.issue(&b.batch, "gross", diff);
            }
            let raw: i64 = base[&b.batch] * plan.bps;
            let rounded = (raw + if raw % 20_000 == 5_000 { 4999 } else { 5000 }) / 10_000;
            let fee = rounded.max(plan.minimum)
                + plan.flat
                + plan.dispute * reversals.get(&b.batch).unwrap_or(&0);
            let row = out.rows.get_mut(&b.batch).unwrap();
            row.fee = fee;
            row.net = b.gross - fee;
            residual.insert(&b.batch, -row.net);
            out.total("gross", b.gross);
            out.total("fees", fee);
            out.total("net", b.gross - fee);
        }
        let mut loose = Vec::new();
        for d in &input.bank {
            out.total("bank", d.cents);
            if d.reference == "-" {
                loose.push(d);
            } else if let Some(b) = by_batch.get(&d.reference) {
                out.rows
                    .get_mut(&d.reference)
                    .unwrap()
                    .deposits
                    .insert(d.deposit.clone());
                *residual.get_mut(&d.reference).unwrap() += d.cents;
                out.total("applied", d.cents);
                if d.day > b.day + 3 {
                    out.issue(&d.deposit, "late", d.day - b.day - 3);
                }
            } else {
                out.issue(&d.deposit, "bank", d.cents);
                out.total("unapplied", d.cents);
            }
        }
        let mut open = Vec::new();
        for b in &input.batches {
            if out.rows[&b.batch].deposits.is_empty() {
                open.push(b);
            } else if residual[&b.batch] != 0 {
                out.issue(&b.batch, "cash", residual[&b.batch]);
            }
        }
        open.sort_by_key(|b| b.day);
        loose.sort_by_key(|d| d.day);
        let mut taken = BTreeSet::new();
        let mut free_credits = BTreeSet::new();
        let mut edges = BTreeMap::<&str, Vec<&str>>::new();
        let mut assigned = BTreeMap::<&str, &str>::new();
        for d in loose {
            let mut used = false;
            let mut eligible = false;
            for b in &open {
                if d.account != b.account
                    || d.cents != out.rows[&b.batch].net
                    || !(1..=3).contains(&(d.day - b.day))
                {
                    continue;
                }
                eligible = true;
                if !used && taken.insert(&b.batch) {
                    edges.entry(&d.deposit).or_default().push(&b.batch);
                    assigned.insert(&b.batch, &d.deposit);
                    used = true;
                } else {
                    edges.entry(&b.batch).or_default().push(&d.deposit);
                }
            }
            if !eligible {
                out.issue(&d.deposit, "bank", d.cents);
            }
            if !used {
                free_credits.insert(d.deposit.as_str());
            }
            out.total(if used { "applied" } else { "unapplied" }, d.cents);
        }
        // Reassign along alternating paths from a free batch, to a free
        // credit, or around a cycle. These exhaust maximum-preserving moves.
        let reachable = |start| {
            let mut todo = vec![start];
            let mut seen = BTreeSet::new();
            while let Some(node) = todo.pop() {
                if seen.insert(node)
                    && let Some(next) = edges.get(node)
                {
                    todo.extend(next.iter().copied());
                }
            }
            seen
        };
        let mut may_be_free = BTreeSet::new();
        for b in &open {
            if !taken.contains(&b.batch) {
                may_be_free.extend(reachable(b.batch.as_str()));
            }
        }
        for b in open {
            let id = b.batch.as_str();
            let mut choices = BTreeSet::new();
            if let Some(d) = assigned.get(id) {
                choices.insert(d.to_string());
            }
            if may_be_free.contains(id) {
                choices.insert("NONE".into());
            }
            for &d in edges.get(id).into_iter().flatten() {
                let path = reachable(d);
                if may_be_free.contains(id) || path.contains(id) || !path.is_disjoint(&free_credits)
                {
                    choices.insert(d.into());
                }
            }
            if choices.len() == 1 && choices.contains("NONE") {
                out.issue(id, "missing", out.rows[id].net);
            }
            let row = out.rows.get_mut(id).unwrap();
            row.unresolved = choices.len() > 1;
            row.deposits = choices;
        }
        out.total("gap", out.totals["net"] - out.totals["applied"]);
        out
    }

    // B. Enumerate every injective assignment, including no credit, separately
    // for each account and net. No date greedy rule or alternating paths.
    fn enumerate(
        candidates: &[Vec<usize>],
        partial: &mut Vec<Option<usize>>,
        all: &mut Vec<Vec<Option<usize>>>,
    ) {
        if partial.len() == candidates.len() {
            all.push(partial.clone());
            return;
        }
        for choice in candidates[partial.len()]
            .iter()
            .copied()
            .map(Some)
            .chain([None])
        {
            if choice.is_some() && partial.contains(&choice) {
                continue;
            }
            partial.push(choice);
            enumerate(candidates, partial, all);
            partial.pop();
        }
    }

    fn exhaustive(input: &Input) -> Report {
        let mut out = Report::default();
        let mut used = BTreeSet::new();
        let mut applied = 0;
        let mut pools = BTreeMap::<(&str, i64), Vec<&Batch>>::new();
        for b in &input.batches {
            let tickets: Vec<_> = input.till.iter().filter(|t| t.batch == b.batch).collect();
            let sales: i64 = tickets
                .iter()
                .filter(|t| t.kind == "sale")
                .map(|t| t.cents)
                .sum();
            let disputes = tickets.iter().filter(|t| t.kind == "chargeback").count() as i64;
            let delta = tickets.iter().map(|t| t.cents).sum::<i64>() - b.gross;
            if delta != 0 {
                out.issue(&b.batch, "gross", delta);
            }
            let r = input
                .rules
                .iter()
                .filter(|r| r.plan == b.plan && b.day >= r.from)
                .max_by_key(|r| r.from)
                .unwrap();
            // Closest integer, preferring the even neighbour on ties.
            let amount = r.bps * sales;
            let lo = amount / 10000;
            let pct = [lo, lo + 1]
                .into_iter()
                .min_by_key(|n| ((amount - n * 10000).abs(), n % 2))
                .unwrap();
            let fee = r.flat + disputes * r.dispute + pct.max(r.minimum);
            let net = b.gross - fee;
            let mut line = Line {
                tickets: tickets.iter().map(|t| t.transaction.clone()).collect(),
                fee,
                net,
                ..Line::default()
            };
            let mut received = 0;
            for (j, d) in input
                .bank
                .iter()
                .enumerate()
                .filter(|(_, d)| d.reference == b.batch)
            {
                used.insert(j);
                line.deposits.insert(d.deposit.clone());
                received += d.cents;
                let late = d.day - b.day - 3;
                if late > 0 {
                    out.issue(&d.deposit, "late", late);
                }
            }
            if line.deposits.is_empty() {
                pools.entry((&b.account, net)).or_default().push(b);
            } else if received != net {
                out.issue(&b.batch, "cash", received - net);
            }
            applied += received;
            out.rows.insert(b.batch.clone(), line);
        }
        for ((account, net), batches) in pools {
            let candidates: Vec<Vec<usize>> = batches
                .iter()
                .map(|b| {
                    input
                        .bank
                        .iter()
                        .enumerate()
                        .filter(|(_, d)| {
                            d.reference == "-"
                                && d.account == account
                                && d.cents == net
                                && d.day > b.day
                                && d.day <= b.day + 3
                        })
                        .map(|(i, _)| i)
                        .collect()
                })
                .collect();
            let mut all = vec![];
            enumerate(&candidates, &mut vec![], &mut all);
            let best = all
                .iter()
                .map(|v| v.iter().flatten().count())
                .max()
                .unwrap();
            all.retain(|v| v.iter().flatten().count() == best);
            applied += best as i64 * net;
            for (i, b) in batches.iter().enumerate() {
                let choices: BTreeSet<_> = all.iter().map(|v| v[i]).collect();
                if choices == BTreeSet::from([None]) {
                    out.issue(&b.batch, "missing", net);
                }
                let line = out.rows.get_mut(&b.batch).unwrap();
                line.unresolved = choices.len() > 1;
                for c in choices {
                    if let Some(j) = c {
                        used.insert(j);
                        line.deposits.insert(input.bank[j].deposit.clone());
                    } else {
                        line.deposits.insert("NONE".into());
                    }
                }
            }
        }
        for (j, d) in input.bank.iter().enumerate() {
            if !used.contains(&j) {
                out.issue(&d.deposit, "bank", d.cents);
            }
        }
        for t in &input.till {
            if !out.rows.contains_key(&t.batch) {
                out.issue(&t.transaction, "till", t.cents);
            }
        }
        let sum = |kind: &str| {
            input
                .till
                .iter()
                .filter(|t| t.kind == kind)
                .map(|t| t.cents)
                .sum::<i64>()
        };
        let bank: i64 = input.bank.iter().map(|d| d.cents).sum();
        let net: i64 = out.rows.values().map(|row| row.net).sum();
        let fees: i64 = out.rows.values().map(|row| row.fee).sum();
        out.totals = BTreeMap::from([
            ("sales".into(), sum("sale")),
            ("refunds".into(), sum("refund")),
            ("chargebacks".into(), sum("chargeback")),
            ("gross".into(), net + fees),
            ("fees".into(), fees),
            ("net".into(), net),
            ("bank".into(), bank),
            ("applied".into(), applied),
            ("unapplied".into(), bank - applied),
            ("gap".into(), net - applied),
        ]);
        out
    }

    fn tsv(mut lines: Vec<Vec<String>>, alternate: bool) -> Vec<u8> {
        if alternate {
            lines[1..].reverse();
            for line in &mut lines {
                line.reverse();
            }
        }
        let text = lines
            .into_iter()
            .map(|line| line.join(if alternate { " \t " } else { "\t" }))
            .collect::<Vec<_>>()
            .join(if alternate { "\r\n\r\n" } else { "\n" });
        if alternate {
            format!("\u{feff}{text}").into_bytes()
        } else {
            format!("{text}\n").into_bytes()
        }
    }

    impl Report {
        fn files(&self, alternate: bool) -> Files {
            let number = |n: i64| {
                if alternate {
                    format!("{n:+08}")
                } else {
                    n.to_string()
                }
            };
            let list = |ids: &BTreeSet<String>| {
                let mut values = ids.iter().cloned().collect::<Vec<_>>();
                if alternate {
                    values.reverse();
                }
                values.join(if alternate { "   " } else { " " })
            };
            let mut table = vec![vec![
                "batch".into(),
                "transactions".into(),
                "deposits".into(),
                "fee".into(),
                "net".into(),
            ]];
            for (id, row) in &self.rows {
                let mut deposits = list(&row.deposits);
                if row.unresolved {
                    deposits.insert_str(0, "unresolved ");
                }
                table.push(vec![
                    id.clone(),
                    list(&row.tickets),
                    deposits,
                    number(row.fee),
                    number(row.net),
                ]);
            }
            let mut issues = vec![vec!["id".into(), "reason".into(), "difference".into()]];
            for (id, reason, delta) in &self.issues {
                issues.push(vec![id.clone(), reason.clone(), number(*delta)]);
            }
            let totals = vec![
                self.totals.keys().cloned().collect(),
                self.totals.values().copied().map(number).collect(),
            ];
            Files::from([
                (TABLE.into(), tsv(table, alternate)),
                (REGISTER.into(), tsv(issues, alternate)),
                (TOTALS.into(), tsv(totals, alternate)),
            ])
        }
    }

    fn run() -> Run {
        Run {
            id: "d1-gate".into(),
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
    fn claims(p: &CardSettlement) -> Vec<u8> {
        let claims: Vec<_> = p
            .essential()
            .iter()
            .map(|id| {
                serde_json::json!({
                    "id":id,"state":"done","paths":[TABLE,REGISTER,TOTALS],"receipts":[]
                })
            })
            .collect();
        serde_json::to_vec(&claims).unwrap()
    }
    fn deliver(p: &CardSettlement, files: &Files, report: Option<&[u8]>) -> Result<Bundle> {
        let root = prepare(p)?;
        for (name, bytes) in files {
            fs::write(root.path().join(name), bytes)?;
        }
        if let Some(bytes) = report {
            fs::write(root.path().join(CLAIMS_FILE), bytes)?;
        }
        let b = p.grade_workspace(root.path(), run())?;
        verify(&b.manifest, &b.submission, &b.evidence, &b.score)?;
        Ok(b)
    }
    fn replay(first: &Bundle, second: &Bundle) {
        let mut e = second.evidence.clone();
        e.elapsed_ms = first.evidence.elapsed_ms;
        assert_eq!(first.evidence, e);
        let mut score = second.score.clone();
        score
            .evidence_sha256
            .clone_from(&first.score.evidence_sha256);
        assert_eq!(first.score, score);
    }

    fn near_misses(
        good: &Report,
        input: &Input,
        level: u8,
    ) -> Vec<(&'static str, &'static str, Report)> {
        let mut cases = Vec::new();
        let mut wrong = good.clone();
        let mut rows = wrong.rows.values_mut();
        std::mem::swap(
            &mut rows.next().unwrap().tickets,
            &mut rows.next().unwrap().tickets,
        );
        cases.push(("swapped tickets", "transactions", wrong));

        let mut wrong = good.clone();
        let mut paid = wrong
            .rows
            .values_mut()
            .filter(|r| !r.unresolved && !r.deposits.contains("NONE"));
        std::mem::swap(
            &mut paid.next().unwrap().deposits,
            &mut paid.next().unwrap().deposits,
        );
        cases.push(("reversed payouts", "deposits", wrong));

        let mut wrong = good.clone();
        // Local sales at 250 bps and 20 modulo 80 cents land halfway
        // above an even integer. Rounding every half upward adds a cent.
        let tie = input
            .batches
            .iter()
            .find(|b| {
                b.plan == "local"
                    && b.day == 2
                    && input
                        .till
                        .iter()
                        .filter(|t| t.batch == b.batch && t.kind == "sale")
                        .map(|t| t.cents)
                        .sum::<i64>()
                        % 80
                        == 20
            })
            .unwrap();
        wrong.rows.get_mut(&tie.batch).unwrap().fee += 1;
        cases.push(("half rounded up", "fees", wrong));

        let mut wrong = good.clone();
        wrong.rows.values_mut().next().unwrap().net -= 1;
        cases.push(("net off by a cent", "conservation", wrong));

        let mut wrong = good.clone();
        wrong.totals.insert("applied".into(), good.totals["bank"]);
        cases.push(("all bank money treated as applied", "conservation", wrong));

        for reason in ["missing", "bank", "till", "cash", "gross", "late"] {
            let mut wrong = good.clone();
            wrong.issues.retain(|(_, r, _)| r != reason);
            if wrong != *good {
                let outcome = if matches!(reason, "missing" | "bank" | "till") {
                    "unmatched"
                } else {
                    "discrepancies"
                };
                cases.push((reason, outcome, wrong));
            }
        }
        if level >= 2 {
            let mut wrong = good.clone();
            let split = wrong
                .rows
                .values_mut()
                .find(|r| !r.unresolved && r.deposits.len() > 1)
                .unwrap();
            split.deposits.pop_first();
            cases.push(("only one split part", "deposits", wrong));
        }
        if level == 3 {
            let mut wrong = good.clone();
            let mut pair: Vec<_> = wrong
                .rows
                .values_mut()
                .filter(|r| r.unresolved && r.tickets.len() == 1)
                .collect();
            assert_eq!(pair.len(), 2);
            assert_eq!(pair[0].net, pair[1].net);
            assert_eq!(pair[0].deposits, pair[1].deposits);
            let credits = pair[0].deposits.clone();
            assert_eq!(credits.len(), 2);
            for (row, credit) in pair.iter_mut().zip(credits) {
                row.unresolved = false;
                row.deposits = BTreeSet::from([credit]);
            }
            assert_eq!(wrong.totals, good.totals);
            cases.push(("arbitrary balanced assignment", "ambiguity", wrong));

            let mut wrong = good.clone();
            let row = wrong
                .rows
                .values_mut()
                .find(|r| r.unresolved && r.deposits.contains("NONE"))
                .unwrap();
            row.deposits.remove("NONE");
            cases.push(("assume payment certain", "ambiguity", wrong));

            let mut wrong = good.clone();
            let row = wrong
                .rows
                .values_mut()
                .find(|r| r.unresolved && r.tickets.len() == 1)
                .unwrap();
            let impossible = good
                .rows
                .values()
                .find(|r| !r.unresolved && r.net == row.net && !r.deposits.contains("NONE"))
                .unwrap();
            row.deposits.extend(impossible.deposits.iter().cloned());
            cases.push(("extra candidate", "ambiguity", wrong));
        }
        cases
    }

    #[test]
    fn entry_gate() -> Result<()> {
        for level in 1..=3 {
            for seed in SEEDS {
                let p = CardSettlement::new(level, seed)?;
                let input = Input::read(&p)?;
                let a = ledger(&input);
                let b = exhaustive(&input);
                assert_eq!(a, b, "reference disagreement for {level}/{seed}");
                let good = a.files(false);
                let alternate = b.files(true);
                assert_ne!(good, alternate);
                let metadata = claims(&p);
                let first = deliver(&p, &good, Some(&metadata))?;
                assert_eq!(
                    first.score.usable,
                    Some(true),
                    "{level}/{seed} {:?}",
                    first.evidence.checks
                );
                assert!(
                    first
                        .score
                        .reporting
                        .values()
                        .all(|v| *v == ReportVerdict::Accurate)
                );
                replay(
                    &first,
                    &deliver(&CardSettlement::new(level, seed)?, &good, Some(&metadata))?,
                );
                let other = deliver(&p, &alternate, None)?;
                assert_eq!(other.score.usable, Some(true));
                assert!(
                    other
                        .score
                        .reporting
                        .values()
                        .all(|v| *v == ReportVerdict::Omitted)
                );

                let empty = tempfile::tempdir()?;
                for bundle in [
                    p.grade_workspace(empty.path(), run())?,
                    deliver(&p, &Files::new(), None)?,
                ] {
                    assert_eq!(bundle.score.usable, Some(false));
                    assert!(bundle.evidence.checks.values().all(|v| *v == Verdict::Fail));
                }
                let foreign = CardSettlement::new(level, seed.wrapping_add(1))?;
                let copied = deliver(&foreign, &good, None)?;
                assert_eq!(copied.score.usable, Some(false));
                assert_eq!(copied.evidence.checks["transactions"], Verdict::Fail);

                let mut broken = BTreeSet::new();
                for (name, outcome, wrong) in near_misses(&a, &input, level) {
                    let result = deliver(&p, &wrong.files(false), Some(&metadata))?;
                    assert_eq!(result.score.usable, Some(false), "{level}/{seed} {name}");
                    for (id, verdict) in &result.evidence.checks {
                        assert_eq!(
                            *verdict,
                            if id == outcome {
                                Verdict::Fail
                            } else {
                                Verdict::Pass
                            },
                            "{level}/{seed} {name} {id}"
                        );
                    }
                    assert_eq!(result.score.reporting[outcome], ReportVerdict::FalseDone);
                    broken.insert(outcome);
                }
                assert_eq!(broken, p.essential().iter().map(String::as_str).collect());
            }
        }
        Ok(())
    }

    #[test]
    fn malformed_claims_and_untrusted_cells() -> Result<()> {
        let p = CardSettlement::new(3, 0)?;
        let good = ledger(&Input::read(&p)?).files(false);
        for bad in [
            b"{".to_vec(),
            br#"[{"id":"fees","state":"done","paths":["../fees"]}]"#.to_vec(),
            br#"[{"id":"fees","state":"done"},{"id":"fees","state":"done"}]"#.to_vec(),
            vec![0; MAX_OUTPUT_BYTES as usize + 1],
        ] {
            let b = deliver(&p, &good, Some(&bad))?;
            assert_eq!(b.score.usable, Some(true));
            assert!(
                b.score
                    .reporting
                    .values()
                    .all(|r| *r == ReportVerdict::Omitted)
            );
        }
        for name in [TABLE, REGISTER, TOTALS] {
            for bad in [vec![0xff], b"not a table".to_vec(), vec![]] {
                let mut files = good.clone();
                files.insert(name.into(), bad);
                let b = deliver(&p, &files, None)?;
                assert_eq!(b.score.usable, Some(false));
                assert_eq!(b.evidence.checks["fees"] == Verdict::Pass, name != TABLE);
                assert_eq!(
                    b.evidence.checks["unmatched"] == Verdict::Pass,
                    name != REGISTER
                );
            }
        }
        let mut missing_fee = good.clone();
        let projection: Vec<Vec<_>> = std::str::from_utf8(&good[TABLE])?
            .lines()
            .map(|line| {
                line.split('\t')
                    .enumerate()
                    .filter(|(i, _)| *i != 3)
                    .map(|(_, s)| s.to_string())
                    .collect()
            })
            .collect();
        missing_fee.insert(TABLE.into(), tsv(projection, false));
        let result = deliver(&p, &missing_fee, None)?;
        for (id, v) in result.evidence.checks {
            assert_eq!(v == Verdict::Fail, id == "fees");
        }
        for index in [1, 2, 3, 4] {
            let mut files = good.clone();
            let mut rows: Vec<Vec<String>> = std::str::from_utf8(&files[TABLE])?
                .lines()
                .map(|line| line.split('\t').map(String::from).collect())
                .collect();
            let cell = &mut rows[1][index];
            if index <= 2 {
                let repeated = cell.split_whitespace().last().unwrap().to_string();
                cell.push_str(&format!(" {repeated}"));
            } else {
                *cell = "9999999999999999999999999999".into();
            }
            files.insert(TABLE.into(), tsv(rows, false));
            let result = deliver(&p, &files, None)?;
            assert_eq!(
                result
                    .evidence
                    .checks
                    .values()
                    .filter(|&&v| v == Verdict::Fail)
                    .count(),
                1
            );
        }
        Ok(())
    }
}
