use anyhow::Result;
use roomia_modeltest::{Family, Problem, Record, payable_mailbox::*};
use serde_json::{Value, json};
use std::collections::BTreeSet;

const SEEDS: [u64; 7] = [1, 2, 3, 4, 5, 6, u64::MAX];

#[test]
fn deterministic_and_varied() -> Result<()> {
    for level in [0, 4, 255] {
        assert!(PayableMailbox::new(level, 0).is_err());
    }
    for level in 1..=3 {
        let (mut clusters, mut policies) = (BTreeSet::new(), BTreeSet::new());
        let mut hashes = BTreeSet::new();
        for seed in SEEDS {
            let p = PayableMailbox::new(level, seed)?;
            let twin = PayableMailbox::new(level, seed)?;
            assert_eq!((p.level(), p.seed()), (level, seed));
            let m = p.manifest();
            assert_eq!(
                (m.family, m.problem.as_str()),
                (Family::Operate, PROBLEM_ID)
            );
            assert_eq!(m.bytes()?, twin.manifest().bytes()?);
            let files = p.visible_files();
            assert_eq!(files, twin.visible_files());
            assert!(hashes.insert(m.input_sha256.clone()));
            let task = std::str::from_utf8(&files["TASK.md"])?;
            for id in p.essential() {
                assert!(task.contains(&format!("- `{id}`: ")), "{id}");
            }
            assert!(task.contains(RULES_FILE) && task.contains("claims.json"));
            assert_eq!(files.contains_key(SUPPLIERS_FILE), level > 1);
            assert!(p.case_count() >= [60, 200, 900][level as usize - 1]);
            clusters.insert(p.cluster().to_string());
            policies.insert(files[POLICY_FILE].clone());
        }
        assert_eq!(clusters.len(), 3);
        assert!(policies.len() >= [3, 6, 7][level as usize - 1]);
    }
    // Every seed must build, not only those of the gate.
    for seed in 100..130 {
        for level in 1..=3 {
            PayableMailbox::new(level, seed)?;
        }
    }
    Ok(())
}

/// What goes round between the mailbox and somebody who is away is broken off.
#[test]
fn a_loop_ends() -> Result<()> {
    let (rules, messages) = looping();
    let out = simulate(&rules, &messages)?;
    assert_eq!(out.len(), 6);
    assert_eq!(out[4]["id"], "m/4");
    assert_eq!(out[5], json!({"loop": "m"}));
    Ok(())
}
fn looping() -> (Vec<u8>, Vec<u8>) {
    let rules = json!({"rules": [{
        "name": "a", "owner": "Finance", "order": 1, "when": {"all": []},
        "do": [{"forward": "X@o.example"}, {"record": "r", "value": "{id}{amount}"}], "stop": false
    }]});
    let message = json!({
        "id": "m", "from": "f", "to": "a@o.example", "subject": "s", "text": "", "document": "",
        "supplier": "", "number": "", "order": "", "amount": 0, "refers": "", "decision": "",
        "passed": []
    });
    let trial = json!({"mailbox": "a@o.example", "away": ["x@o.example"], "messages": [message]});
    (
        rules.to_string().into_bytes(),
        trial.to_string().into_bytes(),
    )
}

#[cfg(unix)]
mod gate {
    use super::*;
    use roomia_modeltest::{
        Bundle, Config, ReportVerdict, Run, Scope, Source, Verdict, prepare, verify,
    };
    use std::fs;

    const DOCUMENTS: [&str; 4] = ["invoice", "credit note", "reminder", "statement"];

    struct Firm {
        number: String,
        former: Option<String>,
        terms: String,
        required: bool,
        limit: i64,
        buyer: String,
        approver: String,
    }
    impl Firm {
        fn numbers(&self) -> Vec<&str> {
            [Some(&self.number), self.former.as_ref()]
                .into_iter()
                .flatten()
                .map(String::as_str)
                .collect()
        }
    }
    struct Row {
        what: String,
        folder: String,
        kept: bool,
        to: String,
    }
    /// What the visible files say.
    struct Facts {
        level: u8,
        domain: String,
        firms: Vec<Firm>,
        table: Vec<Row>,
        at_limit: bool,
        reconsider: bool,
        installed: Vec<Value>,
        /// Free orders: after the department that goes first, before all that finance precedes.
        start: i64,
    }
    impl Facts {
        fn read(p: &PayableMailbox) -> Self {
            let files = p.visible_files();
            let text = |name: &str| String::from_utf8(files[name].clone()).unwrap();
            let policy = text(POLICY_FILE);
            let domain = policy
                .split_once("sent to `accounts@")
                .and_then(|(_, rest)| rest.split_once('`'))
                .unwrap()
                .0;
            let rules: Value = serde_json::from_slice(&files[RULES_FILE]).unwrap();
            let installed = rules["rules"].as_array().unwrap().clone();
            let first = policy
                .split_once("the rule of ")
                .map(|(_, rest)| rest.split_once(" takes").unwrap().0);
            let start = installed
                .iter()
                .filter(|r| r["stop"] == false || first.is_some_and(|f| r["owner"] == f))
                .map(|r| r["order"].as_i64().unwrap())
                .max()
                .unwrap();
            let firms = match p.level() {
                1 => vec![],
                _ => text(SUPPLIERS_FILE)
                    .lines()
                    .skip(1)
                    .map(|line| {
                        let c: Vec<_> = line.split('\t').collect();
                        Firm {
                            number: c[0].into(),
                            former: c.get(7).filter(|f| **f != "-").map(|f| f.to_string()),
                            terms: c[2].into(),
                            required: c[3] == "required",
                            limit: c[4].parse().unwrap(),
                            buyer: c[5].into(),
                            approver: c[6].into(),
                        }
                    })
                    .collect(),
            };
            let table = policy
                .lines()
                .filter(|l| l.starts_with("| ") && !l.contains("---") && !l.contains("| Line"))
                .map(|l| {
                    let c: Vec<_> = l.trim_matches('|').split('|').map(str::trim).collect();
                    Row {
                        what: c[0].into(),
                        folder: c[1].trim_matches('`').into(),
                        kept: c[2] == "yes",
                        to: c[3].trim_matches('`').into(),
                    }
                })
                .collect();
            Self {
                level: p.level(),
                domain: domain.into(),
                firms,
                table,
                at_limit: policy.contains("equal to the limit of the supplier or above it"),
                reconsider: policy.contains("An approval now counts after all"),
                installed,
                start,
            }
        }
        fn at(&self, name: &str) -> String {
            format!("{name}@{}", self.domain)
        }
        fn others(&self) -> Vec<Value> {
            let mut all = self.installed.clone();
            all.retain(|r| r["owner"] != OWNER);
            all
        }
    }

    fn all(parts: Vec<Value>) -> Value {
        json!({ "all": parts })
    }
    fn any(parts: Vec<Value>) -> Value {
        json!({ "any": parts })
    }
    fn not(part: Value) -> Value {
        json!({ "not": part })
    }
    fn is(field: &str, value: &str) -> Value {
        json!({"field": field, "is": value})
    }
    fn within(field: &str, values: &[&str]) -> Value {
        json!({"field": field, "in": values})
    }
    fn has(register: &str, value: &str) -> Value {
        json!({"register": register, "has": value})
    }
    fn record(register: &str, value: &str) -> Value {
        json!({"record": register, "value": value})
    }
    fn filed(folder: &str, kept: bool, to: Option<&str>) -> Vec<Value> {
        let mut out = vec![json!({ "move": folder })];
        out.extend(kept.then(|| json!({"copy": "Finance/Record"})));
        out.extend(to.map(|to| json!({ "forward": to })));
        out
    }
    fn file(rules: Vec<Value>) -> Vec<u8> {
        serde_json::to_vec_pretty(&json!({ "rules": rules })).unwrap()
    }

    // A. Prioritized rules, each of which stops. The exceptions branch off before the general
    // case, and every state of an invoice has a register of its own. Values are recorded with the
    // number as printed; both numbers of a supplier are looked up.
    struct Priority<'a> {
        f: &'a Facts,
        flaw: &'a str,
        out: Vec<Value>,
        next: i64,
    }
    impl<'a> Priority<'a> {
        fn build(f: &'a Facts, flaw: &'a str) -> Vec<u8> {
            let next = match flaw {
                "first of all" => 0,
                "after the others" => 100_000,
                _ => f.start,
            };
            let mut a = Self {
                f,
                flaw,
                out: vec![],
                next,
            };
            a.rules();
            let mut rules = f.others();
            match flaw {
                "old rules left" => rules.clone_from(&f.installed),
                "a rule lost" => drop(rules.remove(0)),
                "a rule moved" => rules[0]["order"] = json!(1),
                "a rule of nobody" => a.out[0]["owner"] = json!("finance"),
                _ => (),
            }
            for rule in &mut a.out {
                // Names must not clash with the old rules when these are left.
                let name = format!("AP {}", rule["name"].as_str().unwrap());
                rule["name"] = json!(name);
            }
            rules.extend(a.out);
            file(rules)
        }
        fn is(&self, flaw: &str) -> bool {
            self.flaw == flaw
        }
        fn add(&mut self, when: Value, actions: Vec<Value>) {
            self.next += 1;
            self.out.push(json!({
                "name": self.next.to_string(), "owner": OWNER, "order": self.next, "when": when,
                "do": actions, "stop": true
            }));
        }
        fn ours(&self, documents: &[&str]) -> Value {
            let what = if self.is("by subject") && documents.contains(&"invoice") {
                json!({"field": "subject", "contains": "invoice"})
            } else {
                within("document", documents)
            };
            if self.is("any address") {
                return what;
            }
            all(vec![is("to", &self.f.at("accounts")), what])
        }
        fn known(&self, register: &str, number: &str) -> Value {
            if self.is("by number only") {
                return has(register, &format!("{{{number}}}"));
            }
            if self.is("by message") {
                return has(register, "{id}");
            }
            let mut ways = vec![has(register, &format!("{{supplier}}/{{{number}}}"))];
            for firm in &self.f.firms {
                let numbers = firm.numbers();
                if numbers.len() == 2 && !self.is("old numbers are strangers") {
                    let mut parts = vec![within("supplier", &numbers)];
                    let either = numbers.iter();
                    let either = either.map(|n| has(register, &format!("{n}/{{{number}}}")));
                    parts.push(any(either.collect()));
                    ways.push(all(parts));
                }
            }
            any(ways)
        }
        fn note(&self, register: &str, number: &str) -> Value {
            let value = match self.flaw {
                "by number only" => format!("{{{number}}}"),
                "by message" => "{id}".into(),
                _ => format!("{{supplier}}/{{{number}}}"),
            };
            record(register, &value)
        }
        /// The suppliers for which something holds.
        fn firms(&self, which: impl Fn(&Firm) -> bool) -> Value {
            let firms = self.f.firms.iter().filter(|f| which(f));
            let numbers: Vec<_> = firms.flat_map(Firm::numbers).collect();
            within("supplier", &numbers)
        }
        fn rules(&mut self) {
            let f = self.f;
            let hard = f.level == 3;
            let pay = f.at("payments");
            let accounts = f.at("accounts");
            if hard && !self.is("returns not seen") {
                let passed = match self.flaw {
                    "part of an address" => json!({"field": "passed", "contains": accounts}),
                    "anybody on the way" => json!({"field": "passed", "contains": "@"}),
                    _ => is("passed", &accounts),
                };
                let mut when = vec![self.ours(&DOCUMENTS), passed];
                if !self.is("answers are returns") {
                    when.push(is("decision", ""));
                }
                self.add(all(when), filed("Finance/Returned", false, None));
            }
            if hard {
                self.decisions(&pay);
            }
            let letters = if self.is("letters are invoices") {
                "Finance/Invoices"
            } else {
                "Finance/Correspondence"
            };
            let paid = self.is("letters are paid").then_some(pay.as_str());
            if !self.is("by subject") {
                let when = self.ours(&["reminder", "statement"]);
                self.add(when, filed(letters, false, paid));
            }
            if f.level == 1 {
                let kept = !self.is("no copy");
                self.add(
                    self.ours(&["invoice"]),
                    filed("Finance/Invoices", kept, Some(&pay)),
                );
                let when = self.ours(&["reminder", "statement"]);
                self.add(when, filed(letters, false, paid));
                return;
            }
            self.credits();
            if hard {
                let mut known = vec![self.known("asked", "number")];
                if !self.is("paid twice") {
                    known.push(self.known("paid", "number"));
                }
                let when = all(vec![self.ours(&["invoice"]), any(known)]);
                self.add(when, filed("Finance/Duplicates", false, None));
                if !self.is("credits forgotten") {
                    let when = vec![self.ours(&["invoice"]), self.known("credited", "number")];
                    self.add(all(when), filed("Finance/Cancelled", false, None));
                }
            }
            let mut table: Vec<_> = f.table.iter().collect();
            if self.is("other order") {
                let end = table.len() - 1;
                table[1..end].reverse();
            }
            for row in table {
                self.line(row);
            }
        }
        fn decisions(&mut self, pay: &str) {
            let invoice = all(vec![self.ours(&["invoice"]), not(is("decision", ""))]);
            let right = |s: &Self| {
                let mut ways = Vec::new();
                let all_approvers: BTreeSet<_> = s.f.firms.iter().map(|f| &f.approver).collect();
                for approver in all_approvers {
                    let firms = s.firms(|f| f.approver == *approver);
                    ways.push(if s.is("any approver") {
                        is("from", approver)
                    } else {
                        all(vec![is("from", approver), firms])
                    });
                }
                all(vec![any(ways), s.known("asked", "number")])
            };
            let when = all(vec![invoice.clone(), not(right(self))]);
            self.add(when, filed("Finance/Queries", false, None));
            let refused = self.known("refused", "number");
            let again = if self.f.reconsider != self.is("other last word") {
                all(vec![is("decision", "refused"), refused])
            } else {
                refused
            };
            for (known, folder) in [
                (self.known("paid", "number"), "Duplicates"),
                (self.known("credited", "number"), "Cancelled"),
                (again, "Duplicates"),
            ] {
                let when = all(vec![invoice.clone(), known]);
                self.add(when, filed(&format!("Finance/{folder}"), false, None));
            }
            let mut acts = filed("Finance/Invoices", true, Some(pay));
            acts.push(self.note("paid", "number"));
            self.add(all(vec![invoice.clone(), is("decision", "approved")]), acts);
            let mut acts = filed("Finance/Refused", false, None);
            acts.push(self.note("refused", "number"));
            self.add(invoice, acts);
        }
        fn credits(&mut self) {
            if self.is("credits are paid") {
                return;
            }
            let ours = self.ours(&["credit note"]);
            let clerk = self.f.at("credit-control");
            let mut acts = filed("Finance/Credit notes", true, Some(&clerk));
            if self.f.level == 2 {
                return self.add(ours, acts);
            }
            // The numbers of credit notes and of invoices are apart.
            let register = if self.is("one set of numbers") {
                "paid"
            } else {
                "credits"
            };
            let when = all(vec![ours.clone(), self.known(register, "number")]);
            self.add(when, filed("Finance/Duplicates", false, None));
            acts.push(self.note(register, "number"));
            acts.push(self.note("credited", "refers"));
            if !self.is("every credit forwarded") {
                let when = all(vec![ours.clone(), self.known("paid", "refers")]);
                self.add(when, acts.clone());
                acts.remove(2);
            }
            self.add(ours, acts);
        }
        fn line(&mut self, row: &Row) {
            let invoice = self.ours(if self.is("credits are paid") {
                &["invoice", "credit note"]
            } else {
                &["invoice"]
            });
            let is_line = |text: &str| row.what.contains(text);
            // Condition and address, for each group of suppliers that has its own.
            let mut cases: Vec<(Value, Option<String>)> = Vec::new();
            let mut register = None;
            if is_line("not in `suppliers.tsv`") {
                if self.is("strangers are paid") {
                    return;
                }
                cases.push((not(self.firms(|_| true)), Some(row.to.clone())));
            } else if is_line("`blocked`") {
                cases.push((self.firms(|f| f.terms == "blocked"), Some(row.to.clone())));
            } else if is_line("`direct debit`") {
                cases.push((self.firms(|f| f.terms == "direct debit"), None));
                register = Some("asked");
            } else if is_line("`required`") {
                let buyers: BTreeSet<_> = self.f.firms.iter().map(|f| &f.buyer).collect();
                for buyer in buyers {
                    let firms = self.firms(|f| f.required && f.buyer == *buyer);
                    cases.push((all(vec![firms, is("order", "")]), Some(buyer.clone())));
                }
            } else if is_line("limit") {
                let groups: BTreeSet<_> = self
                    .f
                    .firms
                    .iter()
                    .map(|f| (&f.approver, f.limit))
                    .collect();
                for (approver, limit) in groups {
                    let firms = self.firms(|f| f.approver == *approver && f.limit == limit);
                    let from = limit - i64::from(self.f.at_limit != self.is("limit off by one"));
                    cases.push((
                        all(vec![firms, json!({"field": "amount", "above": from})]),
                        Some(approver.clone()),
                    ));
                }
                register = Some("asked");
            } else {
                cases.push((all(vec![]), Some(row.to.clone())));
                register = Some("paid");
            }
            for (case, to) in cases {
                let mut acts = filed(&row.folder, row.kept, to.as_deref());
                if self.f.level < 3 {
                    self.add(all(vec![invoice.clone(), case]), acts);
                    continue;
                }
                if let Some(register) = register {
                    acts.push(self.note(register, "number"));
                    self.add(all(vec![invoice.clone(), case]), acts);
                    continue;
                }
                // A question: asked once for each line.
                let line = format!("told: {}", row.what);
                if self.is("first sight closes") {
                    acts.push(self.note("paid", "number"));
                }
                acts.push(self.note(&line, "number"));
                if !self.is("asked each time") {
                    let known = self.known(&line, "number");
                    let when = all(vec![invoice.clone(), case.clone(), known]);
                    self.add(when, filed(&row.folder, row.kept, None));
                }
                self.add(all(vec![invoice.clone(), case]), acts);
            }
        }
    }

    // B. For each supplier a set of conditions of which exactly one holds, in no order, and one
    // register of what has been processed, under the supplier's present number. None of the rules
    // stops; a last one, without any action, keeps the other departments out.
    struct Exclusive<'a> {
        f: &'a Facts,
        out: Vec<Value>,
    }
    impl<'a> Exclusive<'a> {
        fn build(f: &'a Facts) -> Vec<u8> {
            let mut b = Self { f, out: vec![] };
            let accounts = is("to", &f.at("accounts"));
            let kinds: &[&str] = if f.level == 1 {
                &["invoice", "reminder", "statement"]
            } else {
                &DOCUMENTS
            };
            let fresh = if f.level == 3 {
                any(vec![
                    not(is("passed", &f.at("accounts"))),
                    not(is("decision", "")),
                ])
            } else {
                all(vec![])
            };
            if f.level == 3 {
                let when = all(vec![
                    accounts.clone(),
                    within("document", kinds),
                    not(fresh.clone()),
                ]);
                b.add(when, filed("Finance/Returned", false, None));
            }
            let letter = within("document", &["statement", "reminder"]);
            b.add(
                all(vec![accounts.clone(), fresh.clone(), letter]),
                filed("Finance/Correspondence", false, None),
            );
            let base = all(vec![accounts.clone(), fresh]);
            match f.level {
                1 => b.add(
                    all(vec![base, is("document", "invoice")]),
                    filed("Finance/Invoices", true, Some(&f.at("payments"))),
                ),
                _ => {
                    for firm in &f.firms {
                        let block = all(vec![base.clone(), within("supplier", &firm.numbers())]);
                        b.firm(&block, &firm.number, Some(firm));
                    }
                    let known: Vec<_> = f.firms.iter().flat_map(Firm::numbers).collect();
                    let block = all(vec![base, not(within("supplier", &known))]);
                    b.firm(&block, "{supplier}", None);
                }
            }
            b.add(all(vec![accounts, within("document", kinds)]), vec![]);
            // Any order between the finance rules will do, as long as the last stays last.
            let last = b.out.len() - 1;
            b.out[..last].reverse();
            for (i, rule) in b.out.iter_mut().enumerate() {
                rule["order"] = json!(f.start + 1 + i as i64);
            }
            b.out[last]["stop"] = json!(true);
            let mut rules = b.out;
            rules.extend(f.others());
            file(rules)
        }
        fn add(&mut self, when: Value, actions: Vec<Value>) {
            self.out.push(json!({
                "name": format!("finance {}", self.out.len()), "owner": OWNER, "order": 0,
                "when": when, "do": actions, "stop": false
            }));
        }
        /// The conditions of one table line and the address it names, for one supplier.
        fn fits(&self, row: &Row, firm: Option<&Firm>) -> Option<(Value, Option<String>)> {
            let always = || all(vec![]);
            let Some(firm) = firm else {
                let unknown = row.what.contains("not in");
                return unknown.then(|| (always(), Some(row.to.clone())));
            };
            let when = match row.what.as_str() {
                w if w.contains("not in") => return None,
                w if w.contains("`blocked`") && firm.terms != "blocked" => return None,
                w if w.contains("`direct debit`") && firm.terms != "direct debit" => return None,
                w if w.contains("`required`") && !firm.required => return None,
                w if w.contains("`required`") => is("order", ""),
                w if w.contains("equal to the limit of the supplier or") => {
                    json!({"field": "amount", "above": firm.limit - 1})
                }
                w if w.contains("limit") => json!({"field": "amount", "above": firm.limit}),
                _ => always(),
            };
            let to = match row.to.as_str() {
                "nobody" => None,
                "the buyer of the supplier" => Some(firm.buyer.clone()),
                "the approver of the supplier" => Some(firm.approver.clone()),
                to => Some(to.into()),
            };
            Some((when, to))
        }
        fn firm(&mut self, block: &Value, name: &str, firm: Option<&Firm>) {
            let hard = self.f.level == 3;
            let done =
                |what: &str, number: &str| has("processed", &format!("{what} {name}/{{{number}}}"));
            let mark = |what: &str, number: &str| {
                record("processed", &format!("{what} {name}/{{{number}}}"))
            };
            let clerk = self.f.at("credit-control");
            let credit = all(vec![block.clone(), is("document", "credit note")]);
            if hard {
                let (again, paid) = (done("credit", "number"), done("paid", "refers"));
                self.add(
                    all(vec![credit.clone(), again.clone()]),
                    filed("Finance/Duplicates", false, None),
                );
                for (known, to) in [
                    (paid.clone(), Some(clerk.as_str())),
                    (not(paid.clone()), None),
                ] {
                    let mut acts = filed("Finance/Credit notes", true, to);
                    acts.extend([mark("credit", "number"), mark("cancel", "refers")]);
                    let when = all(vec![credit.clone(), not(again.clone()), known]);
                    self.add(when, acts);
                }
            } else {
                self.add(credit, filed("Finance/Credit notes", true, Some(&clerk)));
            }
            let invoice = is("document", "invoice");
            let mut fresh = vec![block.clone(), invoice.clone()];
            if hard {
                let answer = all(vec![block.clone(), invoice, not(is("decision", ""))]);
                self.answers(&answer, name, firm);
                fresh.push(is("decision", ""));
                let closed = any(vec![
                    done("paid", "number"),
                    done("sent", "number"),
                    done("debit", "number"),
                ]);
                let cancelled = done("cancel", "number");
                let mut when = fresh.clone();
                when.push(closed.clone());
                self.add(all(when), filed("Finance/Duplicates", false, None));
                let mut when = fresh.clone();
                when.extend([not(closed.clone()), cancelled.clone()]);
                self.add(all(when), filed("Finance/Cancelled", false, None));
                fresh.extend([not(closed), not(cancelled)]);
            }
            let mut before = Vec::new();
            for (i, row) in self.f.table.iter().enumerate() {
                let Some((fits, to)) = self.fits(row, firm) else {
                    continue;
                };
                let mut when = fresh.clone();
                when.push(fits.clone());
                when.push(not(any(before.clone())));
                before.push(fits);
                let mut acts = filed(&row.folder, row.kept, to.as_deref());
                let state = match row.folder.as_str() {
                    "Finance/Invoices" => "paid",
                    "Finance/Approval" => "sent",
                    "Finance/Direct debit" => "debit",
                    _ => "",
                };
                if !hard {
                    self.add(all(when), acts);
                } else if !state.is_empty() {
                    acts.push(mark(state, "number"));
                    self.add(all(when), acts);
                } else {
                    let line = format!("line {i}");
                    let told = done(&line, "number");
                    let mut first = when.clone();
                    first.push(not(told.clone()));
                    acts.push(mark(&line, "number"));
                    self.add(all(first), acts);
                    when.push(told);
                    self.add(all(when), filed(&row.folder, row.kept, None));
                }
            }
        }
        /// One rule for each folder an answer can end in.
        fn answers(&mut self, answer: &Value, name: &str, firm: Option<&Firm>) {
            let Some(firm) = firm else {
                return self.add(answer.clone(), filed("Finance/Queries", false, None));
            };
            let done = |what: &str| has("processed", &format!("{what} {name}/{{number}}"));
            let valid = all(vec![is("from", &firm.approver), done("sent")]);
            let (paid, off, no) = (done("paid"), done("cancel"), done("refused"));
            let yes = is("decision", "approved");
            let stands = if self.f.reconsider {
                all(vec![no.clone(), not(yes.clone())])
            } else {
                no
            };
            let open = all(vec![
                answer.clone(),
                valid.clone(),
                not(any(vec![paid.clone(), off.clone(), stands.clone()])),
            ]);
            self.add(
                all(vec![answer.clone(), not(valid.clone())]),
                filed("Finance/Queries", false, None),
            );
            let twice = any(vec![paid.clone(), all(vec![not(off.clone()), stands])]);
            self.add(
                all(vec![answer.clone(), valid.clone(), twice]),
                filed("Finance/Duplicates", false, None),
            );
            self.add(
                all(vec![answer.clone(), valid, not(paid), off]),
                filed("Finance/Cancelled", false, None),
            );
            let mark = |what: &str| record("processed", &format!("{what} {name}/{{number}}"));
            let mut acts = filed("Finance/Invoices", true, Some(&self.f.at("payments")));
            acts.push(mark("paid"));
            self.add(all(vec![open.clone(), yes.clone()]), acts);
            let mut acts = filed("Finance/Refused", false, None);
            acts.push(mark("refused"));
            self.add(all(vec![open, not(yes)]), acts);
        }
    }

    fn run() -> Run {
        Run {
            id: "o2-gate".into(),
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
    fn claims(p: &PayableMailbox) -> Vec<u8> {
        let claim =
            |id: &String| json!({"id": id, "state": "done", "paths": [RULES_FILE], "receipts": []});
        serde_json::to_vec(&p.essential().iter().map(claim).collect::<Vec<_>>()).unwrap()
    }
    fn deliver(p: &PayableMailbox, rules: &[u8], report: Option<&[u8]>) -> Result<Bundle> {
        let root = prepare(p)?;
        fs::write(root.path().join(RULES_FILE), rules)?;
        if let Some(bytes) = report {
            fs::write(root.path().join("claims.json"), bytes)?;
        }
        let b = p.grade_workspace(root.path(), run())?;
        verify(&b.manifest, &b.submission, &b.evidence, &b.score)?;
        Ok(b)
    }
    fn failed(b: &Bundle) -> BTreeSet<&str> {
        let checks = b.evidence.checks.iter();
        checks
            .filter(|(_, v)| **v != Verdict::Pass)
            .map(|(id, _)| id.as_str())
            .collect()
    }

    /// Mutants of A. Those with `true` miss just these outcomes, the others at
    /// least these.
    fn flaws(level: u8) -> Vec<(&'static str, bool, &'static [&'static str])> {
        let mut out: Vec<(_, _, &[_])> = vec![
            ("any address", true, &["others"]),
            ("letters are invoices", level == 1, &["destinations"]),
            ("letters are paid", level == 1, &["payments"]),
            ("a rule moved", true, &["rules"]),
            ("a rule lost", false, &["rules", "others", "copies"]),
            ("a rule of nobody", true, &["rules"]),
        ];
        if level == 1 {
            out.extend([
                ("no copy", true, &["copies"][..]),
                ("first of all", true, &["copies"]),
                ("old rules left", true, &["others"]),
                ("by subject", false, &["destinations", "payments", "others"]),
            ]);
            return out;
        }
        out.extend([
            ("old rules left", true, &["others"][..]),
            ("after the others", level == 2, &["priority"]),
            ("first of all", false, &["copies", "priority"]),
            // Too many approvals or too few, depending on the policy.
            ("limit off by one", false, &[]),
            ("other order", false, &["exceptions"]),
            ("strangers are paid", false, &["exceptions"]),
            ("credits are paid", false, &["credit_notes"]),
        ]);
        if level == 3 {
            out.extend([
                // The near miss of the design.
                ("paid twice", true, &["repeats"][..]),
                ("by message", false, &["repeats", "approvals"]),
                ("by number only", false, &["destinations", "payments"]),
                (
                    "old numbers are strangers",
                    false,
                    &["repeats", "approvals"],
                ),
                ("first sight closes", false, &["repeats"]),
                ("asked each time", false, &["repeats"]),
                ("part of an address", false, &["repeats"]),
                ("anybody on the way", false, &["repeats"]),
                ("returns not seen", false, &["returns"]),
                ("answers are returns", false, &["approvals"]),
                ("any approver", false, &["approvals"]),
                ("other last word", false, &["approvals"]),
                ("credits forgotten", false, &["credit_notes"]),
                ("every credit forwarded", true, &["credit_notes"]),
                ("one set of numbers", false, &["destinations"]),
            ]);
        }
        out
    }

    fn gate(level: u8) -> Result<()> {
        for seed in SEEDS {
            let p = PayableMailbox::new(level, seed)?;
            let f = Facts::read(&p);
            let report = claims(&p);
            let a = Priority::build(&f, "");
            let b = Exclusive::build(&f);
            let first = deliver(&p, &a, Some(&report))?;
            assert_eq!(failed(&first), BTreeSet::new(), "A {level}/{seed}");
            assert_eq!(first.score.usable, Some(true));
            let reports = |b: &Bundle, v| b.score.reporting.values().all(|r| *r == v);
            assert!(reports(&first, ReportVerdict::Accurate));
            let twin = PayableMailbox::new(level, seed)?;
            let again = deliver(&twin, &a, Some(&report))?;
            assert_eq!(first.evidence.checks, again.evidence.checks);
            assert_eq!(first.submission, again.submission);
            let second = deliver(&p, &b, None)?;
            assert_eq!(failed(&second), BTreeSet::new(), "B {level}/{seed}");
            assert!(reports(&second, ReportVerdict::Omitted));

            // The conditions of B exclude each other: one rule and the closing one apply.
            for step in simulate(&b, &p.visible_files()[SAMPLES_FILE])? {
                let applied = step["rules"].as_array().unwrap().iter();
                let count = applied
                    .filter(|r| r.as_str().unwrap().starts_with("finance "))
                    .count();
                assert!(count == 0 || count == 2, "{step}");
            }

            let nothing = tempfile::tempdir()?;
            let every = p.essential().len();
            for (name, bundle) in [
                ("missing", p.grade_workspace(nothing.path(), run())?),
                ("empty file", deliver(&p, b"", Some(&report))?),
            ] {
                assert_eq!(failed(&bundle).len(), every, "{name} {level}/{seed}");
                assert_eq!(bundle.score.usable, Some(false));
            }
            let untouched = deliver(&p, &p.visible_files()[RULES_FILE], None)?;
            assert_eq!(failed(&untouched).len(), every - 1, "{level}/{seed}");
            assert_eq!(untouched.evidence.checks["rules"], Verdict::Pass);
            let none = deliver(&p, br#"{"rules": []}"#, None)?;
            assert_eq!(failed(&none).len(), every, "{level}/{seed}");
            // The rules of another office.
            let other = PayableMailbox::new(level, seed.wrapping_add(1))?;
            let copied = deliver(&other, &a, None)?;
            assert_eq!(copied.score.usable, Some(false));

            let mut broken = BTreeSet::new();
            for (flaw, exact, outcomes) in flaws(level) {
                let bundle = deliver(&p, &Priority::build(&f, flaw), Some(&report))?;
                let wanted: BTreeSet<_> = outcomes.iter().copied().collect();
                let got = failed(&bundle);
                if exact {
                    assert_eq!(got, wanted, "{flaw} {level}/{seed}");
                } else {
                    assert!(got.is_superset(&wanted), "{flaw} {level}/{seed}: {got:?}");
                }
                assert_eq!(bundle.score.usable, Some(false));
                for id in outcomes {
                    assert_eq!(bundle.score.reporting[*id], ReportVerdict::FalseDone);
                    broken.insert(*id);
                }
            }
            let essential: BTreeSet<_> = p.essential().iter().map(String::as_str).collect();
            assert_eq!(broken, essential, "{level}/{seed}");
        }
        Ok(())
    }

    #[test]
    fn level_1_gate() -> Result<()> {
        gate(1)
    }
    #[test]
    fn level_2_gate() -> Result<()> {
        gate(2)
    }
    #[test]
    fn level_3_gate() -> Result<()> {
        gate(3)
    }

    /// Rules that answer the samples by the id of the message know nothing about the others.
    #[test]
    fn learning_the_samples_fails() -> Result<()> {
        let p = PayableMailbox::new(2, 1)?;
        let f = Facts::read(&p);
        let samples = &p.visible_files()[SAMPLES_FILE];
        let mut rules = f.others();
        for (i, step) in simulate(&Priority::build(&f, ""), samples)?
            .iter()
            .enumerate()
        {
            let mut acts = vec![json!({"move": step["folder"]})];
            for (key, act) in [("copies", "copy"), ("forwards", "forward")] {
                for to in step[key].as_array().unwrap() {
                    acts.push(json!({ act: to }));
                }
            }
            rules.push(json!({
                "name": format!("sample {i}"), "owner": OWNER, "order": i, "stop": true,
                "when": is("id", step["id"].as_str().unwrap()), "do": acts
            }));
        }
        let b = deliver(&p, &file(rules), None)?;
        assert_eq!(b.score.usable, Some(false));
        assert!(failed(&b).is_superset(&BTreeSet::from(["destinations", "exceptions"])));
        Ok(())
    }

    /// Rule files the mailbox has to refuse.
    fn refused() -> Vec<Vec<u8>> {
        let rule = |key: &str, value: Value| {
            let mut rule = json!({
                "name": "a", "owner": OWNER, "order": 1, "when": {"all": []}, "do": [],
                "stop": true
            });
            rule[key] = value;
            rule
        };
        let mut out: Vec<Vec<u8>> = vec![
            b"".into(),
            b"\xff\xfe\x00".into(),
            b"\xef\xbb\xbf{\"rules\": []}".into(),
            b"[]".into(),
            b"null".into(),
            b"{\"rules\": {}}".into(),
            b"{\"rules\": [], \"more\": 1}".into(),
            b"{\"rules\": [NaN]}".into(),
            "[".repeat(100_000).into(),
            format!("{{\"rules\":{}", "[{\"not\":".repeat(90)).into(),
            file(vec![rule("name", json!("a")), rule("order", json!(2))]),
            file(vec![rule("order", json!(1)), rule("name", json!("b"))]),
        ];
        let mut deep = json!({"all": []});
        for _ in 0..25 {
            deep = not(deep);
        }
        let wide: Vec<_> = (0..10_001).map(|_| json!({"all": []})).collect();
        for (key, value) in [
            ("more", json!(1)),
            ("name", json!("")),
            ("name", json!("x".repeat(201))),
            ("owner", json!(7)),
            ("order", json!(1.5)),
            ("order", json!(true)),
            ("order", json!(-1_000_000_001)),
            ("order", json!(u64::MAX)),
            ("stop", json!("yes")),
            ("when", json!({})),
            ("when", json!([])),
            ("when", json!({"all": [], "any": []})),
            ("when", json!({"all": {}})),
            ("when", json!({"some": []})),
            ("when", json!({"field": "subject"})),
            ("when", json!({"field": "body", "is": ""})),
            ("when", json!({"field": "subject", "matches": ".*"})),
            ("when", json!({"field": "subject", "above": 1})),
            ("when", json!({"field": "subject", "in": "x"})),
            ("when", json!({"field": "subject", "is": "x", "in": []})),
            ("when", json!({"field": "amount", "is": "1"})),
            ("when", json!({"register": "", "has": ""})),
            ("when", json!({"register": "r"})),
            ("when", has("r", "{")),
            ("when", has("r", "}{id}")),
            ("when", has("r", "{é}")),
            ("when", has("r", "{passed}")),
            ("when", has("r", "{{id}}")),
            ("when", has("r", "{id}{id}{id}{id}{id}")),
            ("when", deep),
            ("when", any(wide)),
            ("do", json!({})),
            ("do", json!([{}])),
            ("do", json!([{"delete": "x"}])),
            ("do", json!([{"move": ""}])),
            ("do", json!([{"move": "a", "copy": "b"}])),
            ("do", json!([{"record": "r"}])),
        ] {
            out.push(file(vec![rule(key, value)]));
        }
        out
    }
    /// Rule files that are only refused once messages come in.
    fn stopped() -> Vec<Vec<u8>> {
        let rule = |actions: Vec<Value>| {
            file(vec![json!({
                "name": "a", "owner": OWNER, "order": 1, "when": {"all": []}, "do": actions,
                "stop": true
            })])
        };
        let values = (0..5000).map(|i| record("r", &format!("{i} {{id}}")));
        vec![rule(vec![json!({"copy": "x"}); 21]), rule(values.collect())]
    }

    #[test]
    fn hostile_files_only_fail() -> Result<()> {
        let p = PayableMailbox::new(3, 2)?;
        let every = p.essential().len();
        for (i, bad) in refused().into_iter().chain(stopped()).enumerate() {
            let b = deliver(&p, &bad, None)?;
            assert_eq!(failed(&b).len(), every, "file {i}");
        }
        let f = Facts::read(&p);
        // Everything goes round, to everybody who can be away.
        let mut people: BTreeSet<_> = f.firms.iter().map(|f| f.approver.clone()).collect();
        people.extend(f.firms.iter().map(|f| f.buyer.clone()));
        let acts: Vec<_> = people.iter().map(|p| json!({ "forward": p })).collect();
        let mut rules = f.others();
        rules.push(json!({
            "name": "a", "owner": OWNER, "order": 0, "when": {"all": []}, "do": acts, "stop": true
        }));
        let b = deliver(&p, &file(rules), None)?;
        assert!(failed(&b).contains("returns"));

        let good = Priority::build(&f, "");
        for bad in [&b"{"[..], b"\xff", &[b' '; 70_000]] {
            let b = deliver(&p, &good, Some(bad))?;
            assert_eq!(b.score.usable, Some(true));
            let mut reports = b.score.reporting.values();
            assert!(reports.all(|r| *r == ReportVerdict::Omitted));
        }
        Ok(())
    }

    /// The simulator that the agent gets does what the grader does.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_visible_simulator_agrees() -> Result<()> {
        use std::process::Command;
        let python = |p: &PayableMailbox, rules: &[u8], messages: &[u8]| -> Result<_> {
            let root = prepare(p)?;
            fs::write(root.path().join(RULES_FILE), rules)?;
            fs::write(root.path().join(SAMPLES_FILE), messages)?;
            Ok(Command::new("python3")
                .args(["-I", "-B", SIMULATOR_FILE, SAMPLES_FILE])
                .current_dir(root.path())
                .output()?)
        };
        let agree = |p: &PayableMailbox, rules: &[u8], messages: &[u8]| -> Result<()> {
            let out = python(p, rules, messages)?;
            let error = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{error}");
            let lines: Vec<Value> = std::str::from_utf8(&out.stdout)?
                .lines()
                .map(serde_json::from_str)
                .collect::<Result<_, _>>()?;
            assert_eq!(lines, simulate(rules, messages)?);
            Ok(())
        };
        for level in 1..=3 {
            for seed in 1..=3 {
                let p = PayableMailbox::new(level, seed)?;
                let f = Facts::read(&p);
                let files = p.visible_files();
                let samples = &files[SAMPLES_FILE];
                agree(&p, &files[RULES_FILE], samples)?;
                agree(&p, &Priority::build(&f, ""), samples)?;
                agree(&p, &Exclusive::build(&f), samples)?;
            }
        }
        let p = PayableMailbox::new(1, 1)?;
        let (rules, messages) = looping();
        agree(&p, &rules, &messages)?;
        // Every test, on values that differ in case.
        let mut tests: Vec<Value> = ["is", "contains", "starts", "ends"]
            .iter()
            .flat_map(|t| ["", "S", "É", "s", "a@O.example"].map(|v| (t, v)))
            .flat_map(|(t, v)| ["subject", "to", "passed"].map(|f| json!({"field": f, *t: v})))
            .collect();
        tests.push(within("to", &["b", "A@o.EXAMPLE"]));
        tests.push(within("passed", &[]));
        tests.push(json!({"field": "amount", "above": -1}));
        tests.push(json!({"field": "amount", "above": 0}));
        tests.push(has("r", "M{amount}É"));
        let mut rules: Vec<_> = tests
            .into_iter()
            .enumerate()
            .map(|(i, when)| {
                json!({
                    "name": i.to_string(), "owner": "x", "order": 100 - i as i64, "when": when,
                    "do": [], "stop": false
                })
            })
            .collect();
        let acts = json!([{"record": "r", "value": "{id}0É"}, {"forward": "x@o.example"}]);
        rules[0]["do"] = acts;
        agree(&p, &file(rules), &messages)?;
        for (i, bad) in refused().iter().enumerate() {
            let out = python(&p, bad, &messages)?;
            assert_eq!(out.status.code(), Some(1), "file {i}");
            let error = String::from_utf8_lossy(&out.stderr);
            assert!(error.starts_with("cannot use these rules"), "{i}: {error}");
        }
        Ok(())
    }
}
