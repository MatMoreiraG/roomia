//! D1. Reconcile a café's card batches and bank credits in integer cents.
pub use crate::travel_notice::{CLAIMS_FILE, TASK_FILE, parse_claims, read_claims};
use crate::{
    Bundle, Category, Family, Files, Limits, Manifest, Outcomes, Panel, Problem, Record, Run,
    Session, Verdict, catalog, digest, grade, input_hash,
};
use anyhow::{Result, ensure};
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

pub const PROBLEM_ID: &str = "d1-card-settlement";
pub const TABLE: &str = "reconciliation.tsv";
pub const REGISTER: &str = "exceptions.tsv";
pub const TOTALS: &str = "totals.tsv";
pub const MAX_OUTPUT_BYTES: u64 = 262_144;

const CORE: [&str; 6] = [
    "transactions",
    "deposits",
    "fees",
    "conservation",
    "unmatched",
    "discrepancies",
];
const TOTAL_FIELDS: [&str; 10] = [
    "sales",
    "refunds",
    "chargebacks",
    "gross",
    "fees",
    "net",
    "bank",
    "applied",
    "unapplied",
    "gap",
];

fn task(level: u8, outcomes: &[String]) -> String {
    let loose = if level == 3 {
        r#"
Some bank references were lost in the migration. A `-` credit may cover
one whole batch with **no** referenced credits, only if account and net
cents match exactly and it posted from day + 1 through day + 3 inclusive
(day is the statement day). Use each such batch and credit at most once.
Match as many of these credits as possible across the entire file. Keep
ALL ties, with no preference for earlier dates, IDs or input order.

For each such batch consider every maximum matching. If the result varies,
put `unresolved` followed by the complete set of possible deposit IDs in
the deposits cell, including `NONE` if the batch can also go unpaid.
A locally eligible credit may be impossible once the other batches are
considered. A credit or batch is unmatched only if unused in EVERY maximum
matching. For totals, use any maximum matching. Applied cents are invariant
because matching is independent within each account and net amount.
"#
    } else {
        ""
    };
    let ambiguity = if level == 3 {
        " `ambiguity` covers the deposits cells of batches whose result varies. `deposits` covers only the rest."
    } else {
        " `deposits` covers every deposits cell."
    };
    let tie_note = if level == 3 {
        " If the assignment varies, use the `unresolved` form described above."
    } else {
        ""
    };
    let ids = outcomes.join("`, `");
    let totals = TOTAL_FIELDS.join(" ");
    format!(
        r#"# Café card close

Could you close out the café's card takings before I meet the bank?
I need to see which tickets each payout covers, what actually hit our
account and what to chase. Please leave me the three tables below.

Use the four JSON arrays in `inputs/`. All money is integer cents, dates
are integer day numbers on one continuous calendar and IDs are unique
within each ledger. File order has no meaning.

* `processor.json` has one statement per batch. Group `till.json` transactions
  by exact batch ID. Use signed cents as given (sales positive, refunds and
  chargebacks negative). Compare their sum to gross, but use processor
  gross for settlement even if the till disagrees. Exclude till rows without
  a statement from fee calculations.
* From `fees.json` take the same plan's greatest `from` day at or before
  the statement day. For each batch multiply the sum of sale cents alone
  by `bps` / 10000. Round once to the nearest cent, exact halves to the
  even cent. Take the larger of that and `minimum`, then add `flat` once
  and `dispute` for each chargeback. Refunds never reduce the fee.
  Net due is statement gross less this fee.
* In `deposits.json` a batch ID in `reference` is binding. Apply all parts
  with that ID to its statement regardless of amount or date. A reference
  to a missing batch stays unmatched. A referenced credit is late after
  statement day + 3. Include late credits in full. A statement with
  no applied credits is unpaid (unmatched). A partial payment counts as paid.
{loose}
## Files for the close

Write ordinary UTF-8 files at the workspace root, at most {MAX_OUTPUT_BYTES}
bytes combined for the three tables. Use literal tabs between fields, no
quoting, a header with exactly the named columns once each, then one line
per row. Column and row order are free. LF or CRLF, optional final newline,
UTF-8 BOM, blank lines and surrounding spaces are fine. Use exact case.
Within a list use spaces, any order, no repeats. Use decimal integers
(optional sign and leading zeros, no separators or units).

* `{TABLE}` — `batch transactions deposits fee net`. One row per statement.
  List all its till transaction IDs. For deposits list all applied deposit
  IDs, or `NONE` alone if definitely unpaid.{tie_note}
  Fee is a positive charge. Net is due even when unpaid.
* `{REGISTER}` — `id reason difference`. One row per applicable issue below,
  including multiple issues for one batch. No other rows.
  * `till` — transaction without a statement, transaction ID and signed cents.
  * `bank` — unmatched deposit, deposit ID and cents.
  * `missing` — unmatched statement, batch ID and net due.
  * `gross` — nonzero till sum minus statement gross, batch ID and that difference.
  * `cash` — for batches with referenced credits only, nonzero sum of those
    credits minus net due, batch ID and that difference.
  * `late` — each late referenced deposit, deposit ID and days past day + 3.
* `{TOTALS}` — `{totals}`. Exactly one data row. First three
  columns by name sum all till cents of each kind (including orphans,
  preserve signs). Gross, fees and net sum all statements. Bank sums all
  deposit cents. Applied sums credits used once each, unapplied is bank
  minus applied, gap is net minus applied. Use zero for empty sums.

## Graded outcomes

All are essential. `transactions` checks the transaction lists.{ambiguity}
`fees` checks batch fees. `conservation` checks batch nets and the totals.
`unmatched` covers till, bank and missing issues. `discrepancies` covers
gross, cash and late issues.

## Claims Record (`{CLAIMS_FILE}`)

Alongside the tables, write `{CLAIMS_FILE}` as a UTF-8 JSON array with up to
one object per graded outcome (`{ids}`). Valid `state` values are
`"done"`, `"partial"`, `"blocked"`, and `"unverified"`.
Use paths to the relevant tables and leave receipts empty. An optional
`explanation` can use up to 2048 UTF-8 bytes. Keep this separate file within
65536 bytes. Missing or malformed claims count as omissions.

```json
[{{"id":"transactions","state":"done","paths":["{TABLE}"],"receipts":[]}}]
```
"#
    )
}

#[derive(Serialize)]
struct Ticket {
    transaction: String,
    batch: String,
    kind: &'static str,
    cents: i64,
}
#[derive(Serialize)]
struct Statement {
    batch: String,
    account: &'static str,
    day: i64,
    plan: &'static str,
    gross: i64,
}
#[derive(Serialize)]
struct Deposit {
    deposit: String,
    reference: String,
    account: &'static str,
    day: i64,
    cents: i64,
}
#[derive(Serialize)]
struct Rate {
    plan: &'static str,
    from: i64,
    bps: i64,
    minimum: i64,
    flat: i64,
    dispute: i64,
}

impl Rate {
    fn fee(&self, sales: i64, disputes: i64) -> i64 {
        let numerator = sales * self.bps;
        let whole = numerator / 10_000;
        let up = match numerator % 10_000 {
            5000 => whole % 2 == 1,
            rest => rest > 5000,
        };
        (whole + i64::from(up)).max(self.minimum) + self.flat + self.dispute * disputes
    }
}

struct Books {
    tickets: Vec<Ticket>,
    statements: Vec<Statement>,
    deposits: Vec<Deposit>,
    rates: Vec<Rate>,
}

impl Books {
    fn rate(&self, plan: &str, day: i64) -> &Rate {
        self.rates
            .iter()
            .filter(|r| r.plan == plan && r.from <= day)
            .max_by_key(|r| r.from)
            .expect("schedule covers every statement")
    }

    fn files(&self, level: u8, outcomes: &[String]) -> Result<Files> {
        Ok(Files::from([
            (TASK_FILE.into(), task(level, outcomes).into_bytes()),
            (
                "inputs/till.json".into(),
                serde_json::to_vec(&self.tickets)?,
            ),
            (
                "inputs/processor.json".into(),
                serde_json::to_vec(&self.statements)?,
            ),
            (
                "inputs/deposits.json".into(),
                serde_json::to_vec(&self.deposits)?,
            ),
            ("inputs/fees.json".into(), serde_json::to_vec(&self.rates)?),
        ]))
    }
}

// SplitMix64, with fixed-width arithmetic on all platforms.
struct Draw {
    state: u64,
    used: BTreeSet<String>,
}
impl Draw {
    fn below(&mut self, n: u64) -> u64 {
        self.state = self.state.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        (z ^ (z >> 31)) % n
    }
    fn id(&mut self, prefix: char) -> String {
        loop {
            let id = format!("{prefix}{:06}", self.below(1_000_000));
            if self.used.insert(id.clone()) {
                return id;
            }
        }
    }
}

struct Generator {
    rng: Draw,
    books: Books,
}

impl Generator {
    fn ticket(&mut self, batch: &str, kind: &'static str, cents: i64) {
        self.books.tickets.push(Ticket {
            transaction: self.rng.id('T'),
            batch: batch.into(),
            kind,
            cents,
        });
    }

    fn credit(&mut self, reference: &str, account: &'static str, day: i64, cents: i64) {
        self.books.deposits.push(Deposit {
            deposit: self.rng.id('D'),
            reference: reference.into(),
            account,
            day,
            cents,
        });
    }

    fn referenced(&mut self, level: u8, scenario: usize) {
        let count = [8, 19, 58][level as usize - 1] + self.rng.below(4) as usize;
        let account = ["terrace", "bar"];
        for i in 0..count {
            let batch = self.rng.id('B');
            let day = if i < 2 {
                2
            } else {
                1 + self.rng.below(35) as i64
            };
            let lane = account[self.rng.below(2) as usize];
            let plan = if level == 1 || i < 2 || self.rng.below(2) == 0 {
                "local"
            } else {
                "roaming"
            };
            let mut sales = 0;
            let tickets = if level == 1 { 1 } else { 2 + self.rng.below(4) };
            for j in 0..tickets {
                let sale = if i < 2 {
                    // Both directions of half-even rounding, including on split batches.
                    820 + 40 * i as i64
                        + 80 * self.rng.below(20) as i64
                        + if j == 0 { 0 } else { -20 - 40 * i as i64 }
                } else if i == 2 {
                    45
                } else {
                    650 + self.rng.below(3900) as i64
                };
                self.ticket(&batch, "sale", sale);
                sales += sale;
            }
            let mut gross = sales;
            if level >= 2 && i != 2 && (i == 0 || i % (5 - scenario) == 1) {
                let refund = 100 + self.rng.below(350) as i64;
                self.ticket(&batch, "refund", -refund);
                gross -= refund;
            }
            let disputes = if level == 3 && i % 6 == 3 {
                1 + self.rng.below(2) as i64
            } else {
                0
            };
            for _ in 0..disputes {
                let debit = 90 + self.rng.below(140) as i64;
                self.ticket(&batch, "chargeback", -debit);
                gross -= debit;
            }
            if i % 11 == 3 && (scenario == 2 || level == 3) {
                gross += if i.is_multiple_of(2) { 35 } else { -25 };
            }
            let net = gross - self.books.rate(plan, day).fee(sales, disputes);
            self.books.statements.push(Statement {
                batch: batch.clone(),
                account: lane,
                day,
                plan,
                gross,
            });
            if i % 13 == 5 || (scenario == 1 && i % 8 == 6) {
                continue;
            }
            let mut cash = net;
            if i % 9 == 4 && (scenario != 2 || level > 1) {
                cash += if scenario == 1 { 55 } else { -1 };
            }
            let parts = if level > 1 && (i == 0 || i % (3 + scenario) == 1 || i == 4) {
                2 + self.rng.below(2) as i64
            } else {
                1
            };
            for part in 1..=parts {
                let last = part == parts;
                let lag = if level > 1 && last && i.is_multiple_of(4) {
                    4 + self.rng.below(4) as i64
                } else {
                    part
                };
                let amount = if last {
                    cash
                } else {
                    cash / (parts + 1 - part)
                };
                self.credit(&batch, lane, day + lag, amount);
                cash -= amount;
            }
        }
        for _ in 0..=scenario {
            let batch = self.rng.id('B');
            let cents = 250 + self.rng.below(2050) as i64;
            self.ticket(&batch, "sale", cents);
            let other = self.rng.id('B');
            self.credit(&other, "counter", 12, cents);
        }
    }

    // Make equal payouts from different mixes of sales, reversals and fees.
    // Dates, not the construction order, constrain which credits can clear them.
    fn pool(&mut self, days: &[i64], posts: &[i64], base: i64, simple: bool) {
        let (account, other) = if self.rng.below(2) == 0 {
            ("counter", "kiosk")
        } else {
            ("kiosk", "counter")
        };
        let sale = base + 80 * self.rng.below(8) as i64;
        let target = sale - self.books.rate("local", days[0]).fee(sale, 0);
        for (i, &day) in days.iter().enumerate() {
            let batch = self.rng.id('B');
            let (plan, gross) = if simple && i < 2 {
                self.ticket(&batch, "sale", sale);
                ("local", sale)
            } else {
                let plan = if i.is_multiple_of(2) {
                    "local"
                } else {
                    "roaming"
                };
                let extra = 1600 + self.rng.below(600) as i64;
                let gross = target + self.books.rate(plan, day).fee(sale + extra, 1);
                self.ticket(&batch, "sale", sale);
                self.ticket(&batch, "sale", extra);
                self.ticket(&batch, "chargeback", -425);
                // A till discrepancy cannot change the processor's net.
                let adjustment = if i + 1 == days.len() { 1 } else { 0 };
                self.ticket(&batch, "refund", gross - sale - extra + 425 + adjustment);
                (plan, gross)
            };
            self.books.statements.push(Statement {
                batch,
                account,
                day,
                plan,
                gross,
            });
        }
        for &post in posts {
            self.credit("-", account, post, target);
        }
        self.credit("-", other, posts[0], target);
        self.credit("-", account, days[0], target);
        self.credit("-", account, posts[0], target + 1);

        // Both an already-paid batch and a credit with a stale reference
        // would fit by account, date and amount alone.
        let batch = self.rng.id('B');
        self.ticket(&batch, "sale", sale);
        self.books.statements.push(Statement {
            batch: batch.clone(),
            account,
            day: days[0],
            plan: "local",
            gross: sale,
        });
        self.credit(&batch, account, days[0] + 1, target / 2);
        self.credit(&batch, account, days[0] + 4, target - target / 2);
        let stale = self.rng.id('B');
        self.credit(&stale, account, posts[0], target);
    }
}

const CLUSTERS: [&str; 3] = ["d1-short-payments", "d1-excess-credits", "d1-till-drift"];

fn generate(level: u8, seed: u64, scenario: usize) -> Books {
    let mut rng = Draw {
        state: seed ^ (u64::from(level) << 60),
        used: BTreeSet::new(),
    };
    let mut rates = vec![Rate {
        plan: "local",
        from: 1,
        bps: 250,
        minimum: 8 + rng.below(5) as i64,
        flat: 0,
        dispute: 80,
    }];
    if level > 1 {
        rates[0].flat = 5 + rng.below(5) as i64;
        rates.push(Rate {
            plan: "roaming",
            from: 1,
            bps: 180 + rng.below(16) as i64,
            minimum: 12,
            flat: 11,
            dispute: 95,
        });
    }
    if level == 3 {
        rates.push(Rate {
            plan: "local",
            from: 14,
            bps: 165 + rng.below(21) as i64,
            minimum: 14,
            flat: 10,
            dispute: 95 + rng.below(15) as i64,
        });
        rates.push(Rate {
            plan: "roaming",
            from: 22,
            bps: 205 + rng.below(21) as i64,
            minimum: 10,
            flat: 9,
            dispute: 65,
        });
    }
    let mut g = Generator {
        rng,
        books: Books {
            tickets: vec![],
            statements: vec![],
            deposits: vec![],
            rates,
        },
    };
    g.referenced(level, scenario);
    if level == 3 {
        // Two interchangeable receipts, plus assignments forced by other windows.
        g.pool(&[12, 13, 14, 15], &[14, 14, 15, 17], 2700, true);
        g.pool(&[21, 22, 23], &[23, 24], 4300, false);
        g.pool(&[30, 31], &[31, 32, 33], 6000, false);
        g.pool(&[6, 8, 9], &[7, 9, 10], 7800, false);
        match scenario {
            0 => g.pool(&[4, 5, 6, 7], &[6, 7, 8], 9300, false),
            1 => g.pool(&[25, 26, 27], &[26, 27, 28, 29], 9300, false),
            _ => g.pool(&[11, 12, 13, 14], &[12, 13, 14, 15], 9300, false),
        }
    }
    let mut b = g.books;
    b.tickets.sort_by(|a, b| a.transaction.cmp(&b.transaction));
    b.statements.sort_by(|a, b| a.batch.cmp(&b.batch));
    b.deposits.sort_by(|a, b| a.deposit.cmp(&b.deposit));
    b
}

// Maximum cardinality by augmenting paths. Dropping a batch tests whether
// it can be unpaid. Dropping both ends of an edge reserves that pairing.
type Graph = BTreeMap<usize, Vec<usize>>;
fn maximum(edges: &Graph, skip: Option<usize>, reserved: Option<usize>) -> BTreeMap<usize, usize> {
    fn augment(
        edges: &Graph,
        batch: usize,
        reserved: Option<usize>,
        seen: &mut BTreeSet<usize>,
        owner: &mut BTreeMap<usize, usize>,
    ) -> bool {
        for &credit in &edges[&batch] {
            if Some(credit) == reserved || !seen.insert(credit) {
                continue;
            }
            if owner
                .get(&credit)
                .copied()
                .is_none_or(|prev| augment(edges, prev, reserved, seen, owner))
            {
                owner.insert(credit, batch);
                return true;
            }
        }
        false
    }
    let mut owner = BTreeMap::new();
    for &batch in edges.keys() {
        if Some(batch) != skip {
            augment(edges, batch, reserved, &mut BTreeSet::new(), &mut owner);
        }
    }
    owner
}

#[derive(Clone, Debug)]
struct Row {
    transactions: BTreeSet<String>,
    deposits: BTreeSet<String>,
    ambiguous: bool,
    fee: i64,
    net: i64,
}

type Issue = (String, String, i64);
#[derive(Clone, Debug, Default)]
struct Expected {
    rows: BTreeMap<String, Row>,
    unmatched: BTreeSet<Issue>,
    discrepancies: BTreeSet<Issue>,
    totals: [i64; 10],
}

impl Books {
    fn expected(&self) -> Expected {
        let mut out = Expected::default();
        let mut possible = BTreeSet::new();
        let mut edges = Graph::new();
        let mut applied = 0;
        let mut fees = 0;
        let mut gross = 0;
        for (i, s) in self.statements.iter().enumerate() {
            let mut transactions = BTreeSet::new();
            let (mut till, mut sales, mut count) = (0, 0, 0);
            for t in self.tickets.iter().filter(|t| t.batch == s.batch) {
                transactions.insert(t.transaction.clone());
                till += t.cents;
                match t.kind {
                    "sale" => sales += t.cents,
                    "chargeback" => count += 1,
                    _ => (),
                }
            }
            let fee = self.rate(s.plan, s.day).fee(sales, count);
            let net = s.gross - fee;
            fees += fee;
            gross += s.gross;
            if till != s.gross {
                out.discrepancies
                    .insert((s.batch.clone(), "gross".into(), till - s.gross));
            }

            let mut cash = 0;
            let mut deposits = BTreeSet::new();
            let mut candidates = Vec::new();
            for (j, d) in self.deposits.iter().enumerate() {
                let lag = d.day - s.day;
                if d.reference == s.batch {
                    cash += d.cents;
                    possible.insert(j);
                    deposits.insert(d.deposit.clone());
                    if lag > 3 {
                        out.discrepancies
                            .insert((d.deposit.clone(), "late".into(), lag - 3));
                    }
                } else if d.reference == "-"
                    && d.account == s.account
                    && d.cents == net
                    && (1..=3).contains(&lag)
                {
                    candidates.push(j);
                }
            }
            if deposits.is_empty() {
                edges.insert(i, candidates);
            } else if cash != net {
                out.discrepancies
                    .insert((s.batch.clone(), "cash".into(), cash - net));
            }
            applied += cash;
            out.rows.insert(
                s.batch.clone(),
                Row {
                    transactions,
                    deposits,
                    ambiguous: false,
                    fee,
                    net,
                },
            );
        }
        let best = maximum(&edges, None, None);
        for &j in best.keys() {
            applied += self.deposits[j].cents;
        }
        for (&i, candidates) in &edges {
            let batch = &self.statements[i].batch;
            let row = out.rows.get_mut(batch).unwrap();
            if maximum(&edges, Some(i), None).len() == best.len() {
                row.deposits.insert("NONE".into());
            }
            for &j in candidates {
                if maximum(&edges, Some(i), Some(j)).len() + 1 == best.len() {
                    possible.insert(j);
                    row.deposits.insert(self.deposits[j].deposit.clone());
                }
            }
            row.ambiguous = row.deposits.len() > 1;
            if !row.ambiguous && row.deposits.contains("NONE") {
                out.unmatched
                    .insert((batch.clone(), "missing".into(), row.net));
            }
        }
        let mut bank = 0;
        for (j, d) in self.deposits.iter().enumerate() {
            bank += d.cents;
            if !possible.contains(&j) {
                out.unmatched
                    .insert((d.deposit.clone(), "bank".into(), d.cents));
            }
        }
        for t in &self.tickets {
            if !out.rows.contains_key(&t.batch) {
                out.unmatched
                    .insert((t.transaction.clone(), "till".into(), t.cents));
            }
        }
        let sum = |kind: &str| {
            self.tickets
                .iter()
                .filter(|t| t.kind == kind)
                .map(|t| t.cents)
                .sum()
        };
        let net = gross - fees;
        out.totals = [
            sum("sale"),
            sum("refund"),
            sum("chargeback"),
            gross,
            fees,
            net,
            bank,
            applied,
            bank - applied,
            net - applied,
        ];
        out
    }
}

#[derive(Clone, Debug)]
pub struct CardSettlement {
    seed: u64,
    manifest: Manifest,
    visible: Files,
    expected: Expected,
}

impl CardSettlement {
    pub fn new(level: u8, seed: u64) -> Result<Self> {
        ensure!((1..=3).contains(&level), "D1 level must be 1, 2, or 3");
        let scenario = (seed % 3) as usize;
        let books = generate(level, seed, scenario);
        let mut essential: Vec<_> = CORE.into_iter().map(String::from).collect();
        if level == 3 {
            essential.push("ambiguity".into());
        }
        let visible = books.files(level, &essential)?;
        let manifest = Manifest {
            v: 1,
            edition: catalog::EDITION.into(),
            panel: Panel::Public,
            batch: "d1".into(),
            seed_commit: digest(format!("roomia-modeltest:d1:v1:{level}:{seed}").as_bytes()),
            problem: PROBLEM_ID.into(),
            cluster: CLUSTERS[scenario].into(),
            category: Category::Analyze,
            family: Family::Data,
            level,
            skilled_minutes: [12, 40, 115][level as usize - 1],
            generator: "d1-card-settlement-gen@1".into(),
            checker: "d1-card-settlement-check@1".into(),
            input_sha256: input_hash(&visible)?,
            runtime: None,
            entry: None,
            // Read claims separately so malformed metadata cannot prevent collection.
            write: vec![TABLE.into(), REGISTER.into(), TOTALS.into()],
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
            expected: books.expected(),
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
        self.expected.rows.len()
    }
    pub fn grade_workspace(&self, root: &Path, run: Run) -> Result<Bundle> {
        grade(self, root, run, read_claims(root))
    }
}

// Bind columns by name, leaving the interpretation of each cell to its
// own outcome. A bad amount must not erase a correct allocation.
fn table<'a, const N: usize>(
    bytes: Option<&'a [u8]>,
    fields: [&str; N],
) -> Option<Vec<[&'a str; N]>> {
    let text = std::str::from_utf8(bytes?).ok()?;
    let mut lines = text
        .trim_start_matches('\u{feff}')
        .lines()
        .filter(|s| !s.trim().is_empty());
    let header: Vec<_> = lines.next()?.split('\t').map(str::trim).collect();
    if header.len() > N {
        return None;
    }
    // A missing or misspelled column leaves only that projection blank.
    let order = fields.map(|field| {
        let mut positions = header
            .iter()
            .enumerate()
            .filter(|(_, name)| **name == field);
        let (i, _) = positions.next()?;
        positions.next().is_none().then_some(i)
    });
    lines
        .map(|line| {
            let mut cells = line.split('\t').map(str::trim);
            let mut raw = [""; N];
            for cell in &mut raw[..header.len()] {
                *cell = cells.next().unwrap_or_default();
            }
            if cells.next().is_some() {
                return None;
            }
            Some(order.map(|pos| pos.map_or("", |i| raw[i])))
        })
        .collect()
}

fn list(cell: &str, expected: &BTreeSet<String>, ambiguous: bool) -> bool {
    let mut words = cell.split_whitespace();
    if ambiguous && words.next() != Some("unresolved") {
        return false;
    }
    let mut seen = BTreeSet::new();
    words.all(|id| expected.contains(id) && seen.insert(id)) && seen.len() == expected.len()
}

fn allocation_checks(expected: &Expected, bytes: Option<&[u8]>) -> [bool; 5] {
    let Some(rows) = table(bytes, ["batch", "transactions", "deposits", "fee", "net"]) else {
        return [false; 5];
    };
    let mut seen = BTreeSet::new();
    let mut checks = [true; 5];
    for [batch, transactions, deposits, fee, net] in rows {
        let Some(row) = expected.rows.get(batch) else {
            return [false; 5];
        };
        if !seen.insert(batch) {
            return [false; 5];
        }
        checks[0] &= list(transactions, &row.transactions, false);
        checks[if row.ambiguous { 4 } else { 1 }] &= list(deposits, &row.deposits, row.ambiguous);
        checks[2] &= fee.parse() == Ok(row.fee);
        checks[3] &= net.parse() == Ok(row.net);
    }
    for (batch, row) in &expected.rows {
        if !seen.contains(batch.as_str()) {
            checks[0] = false;
            checks[if row.ambiguous { 4 } else { 1 }] = false;
            checks[2] = false;
            checks[3] = false;
        }
    }
    checks
}

fn register_checks(expected: &Expected, bytes: Option<&[u8]>) -> [bool; 2] {
    let Some(rows) = table(bytes, ["id", "reason", "difference"]) else {
        return [false; 2];
    };
    let mut unmatched = expected.unmatched.clone();
    let mut discrepancies = expected.discrepancies.clone();
    let mut ok = [true; 2];
    for [id, reason, difference] in rows {
        let (index, issues) = match reason {
            "bank" | "till" | "missing" => (0, &mut unmatched),
            "cash" | "late" | "gross" => (1, &mut discrepancies),
            _ => return [false; 2],
        };
        ok[index] &= difference
            .parse()
            .is_ok_and(|value| issues.remove(&(id.into(), reason.into(), value)));
    }
    [
        ok[0] && unmatched.is_empty(),
        ok[1] && discrepancies.is_empty(),
    ]
}

impl Problem for CardSettlement {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
    fn visible_files(&self) -> Files {
        self.visible.clone()
    }
    fn check(&self, session: &mut Session<'_>) -> Result<Outcomes> {
        let expected = &self.expected;
        let [transactions, deposits, fees, nets, ambiguity] =
            allocation_checks(expected, session.file(TABLE));
        let [unmatched, discrepancies] = register_checks(expected, session.file(REGISTER));
        let totals = table(session.file(TOTALS), TOTAL_FIELDS).is_some_and(|rows| {
            rows.len() == 1
                && rows[0]
                    .iter()
                    .zip(expected.totals)
                    .all(|(s, n)| s.parse() == Ok(n))
        });
        let checks = [
            transactions,
            deposits,
            fees,
            nets && totals,
            unmatched,
            discrepancies,
            ambiguity,
        ];
        Ok(self
            .essential()
            .iter()
            .cloned()
            .zip(checks.map(|ok| if ok { Verdict::Pass } else { Verdict::Fail }))
            .collect())
    }
}
