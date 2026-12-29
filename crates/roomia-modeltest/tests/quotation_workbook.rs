//! Entry gate of D2. Two reference solutions and all near misses are built here from the
//! visible files alone.
// Grading collects the workspace, which needs Unix to verify hard links.
#![cfg_attr(not(unix), allow(dead_code, unused_imports))]

use anyhow::Result;
use roomia_modeltest::{
    Bundle, Config, Files, Problem, Record, ReportVerdict, Run, Scope, Source, Verdict, prepare,
    quotation_workbook::*,
    travel_notice::{CLAIMS_FILE, TASK_FILE},
    verify,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
};

/// What a careful reader takes from the visible files.
struct Facts {
    level: u8,
    cluster: usize,
    /// Column letter by sheet and heading.
    letters: BTreeMap<(String, String), String>,
    /// Input rows of each sheet, as they belong in the workbook.
    orders: Vec<Vec<String>>,
    prices: Vec<Vec<String>>,
    bands: Vec<Vec<String>>,
    customers: Vec<Vec<String>>,
    credits: Vec<Vec<String>>,
    waive: Option<i64>,
    small: Option<i64>,
    cap: Option<i64>,
    share: i64,
    down: bool,
    stopped: bool,
}

fn text(files: &Files, name: &str) -> String {
    String::from_utf8(files[name].clone()).unwrap()
}
fn tsv(files: &Files, name: &str) -> Vec<Vec<String>> {
    let text = text(files, name);
    let rows = text.lines().skip(1);
    rows.map(|l| l.split('\t').map(String::from).collect())
        .collect()
}
/// Data rows of the first Markdown table after a heading.
fn table(text: &str, heading: &str) -> Vec<Vec<String>> {
    let Some((_, rest)) = text.split_once(heading) else {
        return Vec::new();
    };
    rest.lines()
        .skip_while(|l| !l.starts_with('|'))
        .take_while(|l| l.starts_with('|'))
        .skip(2)
        .map(|l| {
            let cells = l.trim_matches('|').split('|');
            cells.map(|c| c.trim().to_string()).collect()
        })
        .collect()
}
/// The whole number between two phrases.
fn figure(text: &str, before: &str, after: &str) -> Option<i64> {
    text.match_indices(before).find_map(|(i, _)| {
        let rest = &text[i + before.len()..];
        rest[..rest.find(after)?].parse().ok()
    })
}

impl Facts {
    fn read(files: &Files) -> Self {
        let terms = text(files, TERMS_FILE);
        let has = |phrase: &str| terms.contains(phrase);
        let hard = has("## Credits");
        let letters = text(files, WORKBOOK)
            .lines()
            .filter_map(|l| {
                let (place, head) = l.split_once('\t')?;
                let (sheet, cell) = place.split_once('!')?;
                let column = cell.strip_suffix('1')?;
                let plain = column.bytes().all(|b| b.is_ascii_alphabetic());
                plain.then(|| ((sheet.into(), head.into()), column.into()))
            })
            .collect();
        let mut orders = tsv(files, ORDERS_FILE);
        let mut customers = tsv(files, CUSTOMERS_FILE);
        let mut credits = Vec::new();
        if hard {
            for row in &mut orders {
                let exempt = if row[5] == "contract" { "yes" } else { "no" };
                row[5] = "live".into();
                row.push(exempt.into());
            }
            let house = terms.split_once("The house minimum is ").unwrap().1;
            let house = house.split_once(". ").unwrap().0;
            for row in &mut customers {
                let minimum = match row[3].as_str() {
                    "house" => house,
                    "none" => "0",
                    other => other,
                };
                *row = vec![row[0].clone(), minimum.into(), row[2].clone()];
            }
            let quote = terms.split_once("For the quotation of ").unwrap().1[..10].to_string();
            for row in tsv(files, CREDITS_FILE) {
                let open = row[4] <= quote && quote <= row[5];
                let mut row = row[..4].to_vec();
                row.push(if open { "open" } else { "void" }.into());
                credits.push(row);
            }
        } else {
            customers.iter_mut().for_each(|row| row.truncate(1));
        }
        let mut facts = Self {
            level: if hard {
                3
            } else {
                1 + u8::from(has("## Volume discount"))
            },
            cluster: if has("full packs") {
                1
            } else {
                2 * usize::from(has("spoilage"))
            },
            letters,
            orders,
            prices: table(&terms, "## Prices"),
            bands: table(&terms, "## Volume discount"),
            customers,
            credits,
            waive: figure(&terms, "An order of ", " copies or more"),
            small: figure(&terms, "An order of fewer than ", " sheets"),
            cap: figure(&terms, "never more than ", "%"),
            share: figure(&terms, "and at most ", "%").unwrap_or(100),
            down: has("always down."),
            stopped: has("live or stopped order"),
        };
        if let Some(bytes) = files.get(MESSAGES_FILE) {
            facts.apply(std::str::from_utf8(bytes).unwrap());
        }
        facts
    }

    fn apply(&mut self, messages: &str) {
        let mut entries: Vec<_> = messages
            .split("\n## ")
            .skip(1)
            .map(|m| m.split_once("\n\n").unwrap())
            .filter(|m| m.0.ends_with(", agreed"))
            .collect();
        entries.sort_by_key(|m| m.0);
        let mut wide = Vec::new();
        for (_, body) in entries {
            let w: Vec<&str> = body
                .split_whitespace()
                .map(|w| w.trim_end_matches(['.', ',', ':']))
                .collect();
            let at = |id: &str| self.orders.iter().position(|o| o[0] == id).unwrap();
            if w[0] == "New" {
                let row = [w[2], w[6], w[7], w[8], w[10], "live", "no"];
                self.orders.push(row.map(String::from).to_vec());
            } else if w[0] == "Cancel" {
                let i = at(w[1]);
                self.orders[i][5] = "cancelled".into();
            } else if w[0] == "Stop" {
                let i = at(w[1]);
                self.orders[i][5] = "stopped".into();
            } else if w[0] == "Everything" {
                wide.push((w[1], w[5], 6, "yes"));
            } else if body.contains("is not going ahead") {
                wide.push((w[0], "", 5, "cancelled"));
            } else if w[1] == "minimum" {
                let who = self.customers.iter_mut().find(|c| c[0] == w[3]);
                who.unwrap()[1] = w[6].into();
            } else if w[0] == "Credit" {
                let which = self.credits.iter_mut().find(|c| c[0] == w[1]);
                which.unwrap()[4] = "void".into();
            } else if w[1] == "belongs" {
                let i = at(w[0]);
                self.orders[i][1] = w[3].into();
            } else {
                assert_eq!(*w.last().unwrap(), "copies", "unknown message {body}");
                let i = at(w[0]);
                self.orders[i][3] = w[w.len() - 2].into();
                if body.contains("goes ahead") {
                    self.orders[i][5] = "live".into();
                }
            }
        }
        for (who, job, column, value) in wide {
            for o in &mut self.orders {
                if o[1] == who && (job.is_empty() || o[2] == job) {
                    o[column] = value.into();
                }
            }
        }
    }

    fn col(&self, sheet: &str, head: &str) -> &str {
        &self.letters[&(sheet.to_string(), head.to_string())]
    }
    /// A whole column of Orders, from the heading to the END row.
    fn all(&self, column: &str) -> String {
        format!("Orders!${column}$1:${column}${}", self.orders.len() + 2)
    }
    fn orders_of(&self, head: &str) -> String {
        self.all(self.col("Orders", head))
    }
    /// The price list entry of the job in Orders!C.
    fn pick(&self, row: usize, head: &str) -> String {
        let (c, last) = (self.col("Prices", head), self.prices.len() + 1);
        format!("INDEX(Prices!${c}$2:${c}${last},MATCH($C{row},Prices!$A$2:$A${last},0))")
    }
    fn inputs(&self, reverse: bool) -> Cells {
        let mut out = Cells::new();
        let mut put = |sheet: &str, rows: &[Vec<String>], reverse: bool| {
            for (i, row) in rows.iter().enumerate() {
                let r = if reverse { rows.len() - i } else { i + 1 } + 1;
                for (c, cell) in row.iter().enumerate() {
                    out.insert(format!("{sheet}!{}{r}", letter(c)), cell.clone());
                }
            }
        };
        put("Orders", &self.orders, reverse);
        put("Prices", &self.prices, reverse);
        put("Bands", &self.bands, false);
        put("Customers", &self.customers, reverse);
        put("Credits", &self.credits, reverse);
        out.insert(format!("Orders!A{}", self.orders.len() + 2), "END".into());
        out
    }
    fn band(&self, i: usize, head: &str) -> String {
        format!("Bands!${}${}", self.col("Bands", head), i + 2)
    }
    fn payable(&self, due: &str) -> String {
        match self.cluster {
            0 => format!("ROUND(({due})/0.05,0)*0.05"),
            1 => format!("ROUNDDOWN({due},1)"),
            _ => format!("ROUNDUP(({due})*2,0)/2"),
        }
    }
    /// The opening amounts of one customer in cents, worked out by hand.
    fn opening_list(&self, customer: &str) -> i128 {
        let cents = |s: &str| (s.replace('.', "")).parse::<i128>().unwrap();
        let mine = self.orders.iter().filter(|o| o[1] == customer);
        mine.map(|o| {
            let p = self.prices.iter().find(|p| p[0] == o[2]).unwrap();
            let (price, per, setup) = (cents(&p[1]), p[2].parse::<i128>().unwrap(), cents(&p[3]));
            let copies: i128 = o[3].parse().unwrap();
            let sheets = copies * o[4].parse::<i128>().unwrap();
            match o.get(5).map_or("live", String::as_str) {
                "cancelled" => return 0,
                "stopped" => return setup,
                _ => (),
            }
            let paper = match self.cluster {
                0 => (sheets * price * 2 + per) / (per * 2),
                1 => (sheets + per - 1) / per * price,
                _ => {
                    let waste: i128 = p[4].parse().unwrap();
                    let run = (sheets * (100 + waste) + 99) / 100;
                    (run * price + per - 1) / per
                }
            };
            let free = self.waive.is_some_and(|n| copies >= n.into());
            paper + if free { 0 } else { setup }
        })
        .sum()
    }

    /// Valid A: helper columns split every order over the price bands, and further ones
    /// prepare the credits. `flaw` names one deliberate mistake.
    fn helper_columns(&self, flaw: &str) -> Cells {
        let (hard, volume) = (self.level == 3, self.level > 1);
        let mut out = self.inputs(false);
        let amount = self.col("Orders", "Amount");
        for r in 2..self.orders.len() + 2 {
            let mut put =
                |c: &str, f: String| out.insert(format!("Orders!{c}{r}"), format!("={f}"));
            put("K", format!("D{r}*E{r}"));
            let (price, per) = (self.pick(r, "Price"), self.pick(r, "Per"));
            let run = match (self.cluster, flaw) {
                (2, "paper") => format!("K{r}"),
                (2, _) => format!("ROUNDUP(K{r}*(1+{}%),0)", self.pick(r, "Waste")),
                _ => format!("K{r}"),
            };
            let paper = match (self.cluster, flaw) {
                (0, "paper") => format!("ROUNDDOWN({run}*{price}/{per},2)"),
                (0, _) => format!("ROUND({run}*{price}/{per},2)"),
                (1, "paper") => format!("ROUND({run}/{per}*{price},2)"),
                (1, _) => format!("ROUNDUP({run}/{per},0)*{price}"),
                _ => format!("ROUNDUP({run}*{price}/{per},2)"),
            };
            put("L", paper);
            let setup = self.pick(r, "Setup");
            let setup = match self.waive {
                Some(n) => format!("IF(D{r}>={n},0,{setup})"),
                None => setup,
            };
            if hard {
                let full = self.pick(r, "Setup");
                put(
                    "M",
                    format!("IF(F{r}=\"live\",{setup},IF(F{r}=\"stopped\",{full},0))"),
                );
                put(amount, format!("IF(F{r}=\"live\",L{r},0)+M{r}"));
            } else {
                put("M", setup);
                put(amount, format!("L{r}+M{r}"));
            }
            if !volume {
                continue;
            }
            let mut tests = vec![format!("K{r}>={}", self.small.unwrap_or(0))];
            if hard {
                tests.push(format!("F{r}=\"live\""));
                tests.push(format!("{}=\"yes\"", self.pick(r, "Counts")));
                if flaw != "contract" {
                    tests.push(format!("G{r}=\"no\""));
                }
            }
            put("N", format!("IF(AND({}),K{r},0)", tests.join(",")));
            // The customer's volume up to and before this order.
            let floor = |x: String| match self.cluster {
                1 => format!("INT({x}/1000)*1000"),
                _ => x,
            };
            let sum = format!("SUMIFS(N$1:N{r},B$1:B{r},B{r})");
            put("O", floor(sum.clone()));
            put("P", floor(format!("({sum}-N{r})")));
            for i in 0..self.bands.len() {
                let over = self.band(i, "Over");
                let part = |x: &str| match i + 1 < self.bands.len() {
                    true => format!("MAX(0,MIN({x}{r},{})-{over})", self.band(i + 1, "Over")),
                    false => format!("MAX(0,{x}{r}-{over})"),
                };
                put(&letter(16 + i), format!("{}-{}", part("O"), part("P")));
            }
        }
        let people = self.orders_of("Customer");
        let lists = if flaw == "short range" {
            let cut = |s: String| {
                s.replace(
                    &(self.orders.len() + 2).to_string(),
                    &(self.orders.len() + 1).to_string(),
                )
            };
            format!("{},A#,{}", cut(people.clone()), cut(self.all(amount)))
        } else if flaw == "late start" {
            let cut = |s: String| s.replace("$1:", "$2:");
            format!("{},A#,{}", cut(people.clone()), cut(self.all(amount)))
        } else {
            format!("{people},A#,{}", self.all(amount))
        };
        for (i, customer) in self.customers.iter().enumerate() {
            let r = i + 2;
            let c = |head: &str| self.col("Customers", head);
            let mut put = |c: &str, f: String| {
                out.insert(format!("Customers!{c}{r}"), format!("={f}"));
            };
            let list = if i == 0 && flaw == "fixed total" {
                let cents = self.opening_list(&customer[0]);
                format!("{}.{:02}", cents / 100, cents % 100)
            } else {
                format!("SUMIF({})", lists.replace('#', &r.to_string()))
            };
            if !volume {
                put(c("Orders"), format!("COUNTIF({people},A{r})"));
                put(c("Total"), list);
                continue;
            }
            put(c("List"), list);
            let counted = format!("SUMIF({people},A{r},{})", self.all("N"));
            put(
                c("Volume"),
                match self.cluster {
                    1 => format!("INT({counted}/1000)*1000"),
                    _ => counted,
                },
            );
            let (l, v, d) = (c("List"), c("Volume"), c("Discount"));
            let rate = |i: usize| {
                let standard = self.band(i, "Standard");
                match hard {
                    true => format!(
                        "IF($C{r}=\"standard\",{standard},IF($C{r}=\"trade\",{},0))",
                        self.band(i, "Trade")
                    ),
                    false => standard,
                }
            };
            let bands = 0..self.bands.len();
            let sum: Vec<_> = if flaw == "flat rate" {
                let flat = |i: usize| {
                    format!(
                        "({v}{r}>{})*({}-{})",
                        self.band(i, "Over"),
                        rate(i),
                        if i > 0 { rate(i - 1) } else { "0".into() }
                    )
                };
                vec![format!(
                    "{v}{r}*({})",
                    bands.map(flat).collect::<Vec<_>>().join("+")
                )]
            } else {
                bands
                    .map(|i| {
                        format!(
                            "SUMIF({people},A{r},{})*{}",
                            self.all(&letter(16 + i)),
                            rate(i)
                        )
                    })
                    .collect()
            };
            let mode = if self.down { "ROUNDDOWN" } else { "ROUND" };
            let off = format!("{mode}(({})/1000,2)", sum.join("+"));
            put(
                d,
                match self.cap {
                    Some(cap) => format!("MIN({off},ROUNDDOWN({l}{r}*{cap}%,2))"),
                    None => off,
                },
            );
            if !hard {
                put(c("Total"), format!("{l}{r}-{d}{r}"));
                continue;
            }
            let (t, used, pay) = (c("Topup"), c("Credit"), c("Payable"));
            let sheet = |c: char| format!("Credits!${c}$2:${c}${}", self.credits.len() + 1);
            let open = |kind: &str| {
                let sum = format!(
                    "SUMIFS({},{},$A{r},{},\"{kind}\"",
                    sheet('D'),
                    sheet('B'),
                    sheet('C')
                );
                sum + &format!(",{},\"open\")", sheet('E'))
            };
            put("L", open("goodwill"));
            put("M", open("prepaid"));
            let status = self.orders_of("Status");
            let count = |s: &str| format!("COUNTIFS({people},$A{r},{status},\"{s}\")");
            let mut jobs = count("live");
            if self.stopped {
                jobs += &("+".to_string() + &count("stopped"));
            }
            if flaw == "minimum for cancelled" {
                jobs = format!("COUNTIF({people},$A{r})");
            }
            put("N", jobs);
            put("O", format!("{l}{r}-{d}{r}"));
            put("P", format!("SUMIF({people},A{r},{})", self.all("M")));
            put(
                t,
                match self.cluster {
                    0 => format!("IF(N{r}>0,MAX(0,B{r}-MAX(0,O{r}-L{r})),0)"),
                    1 => format!("IF(N{r}>0,MAX(0,B{r}-O{r}),0)"),
                    _ => format!("MAX(0,B{r}*N{r}-O{r})"),
                },
            );
            put("Q", format!("O{r}+{t}{r}"));
            put(
                used,
                match (self.cluster, flaw) {
                    (0, "credit limit") => format!("MIN(L{r}+M{r},O{r})"),
                    (0, _) => format!("MIN(L{r},O{r})+MIN(M{r},Q{r}-MIN(L{r},O{r}))"),
                    (1, "credit limit") => format!("MIN(L{r}+M{r},Q{r})"),
                    (1, _) => format!(
                        "MIN(M{r},Q{r})+MIN(L{r},Q{r}-MIN(M{r},Q{r}),ROUNDDOWN(Q{r}*{}%,2))",
                        self.share
                    ),
                    (_, "credit limit") => format!("MIN(L{r}+M{r},Q{r})"),
                    _ => format!("MIN(L{r}+M{r},MAX(0,Q{r}-P{r}))"),
                },
            );
            let due = format!("Q{r}-{used}{r}");
            put(
                pay,
                if flaw == "unrounded" {
                    due
                } else {
                    self.payable(&due)
                },
            );
        }
        let last = self.customers.len() + 1;
        let sum = |head: &str| {
            let c = self.col("Customers", head);
            format!("=SUM(Customers!{c}2:{c}{last})")
        };
        let heads: &[&str] = match self.level {
            1 => &["Orders", "Total"],
            2 => &["", "List", "Discount", "Total"],
            _ => &["", "List", "Discount", "Topup", "Credit", "Payable"],
        };
        for (i, head) in heads.iter().enumerate() {
            let f = match *head {
                "" if hard => format!("=COUNTIF({},\"live\")", self.orders_of("Status")),
                "" => format!("=COUNTIF({},\">0\")", self.orders_of("Copies")),
                head => sum(head),
            };
            out.insert(format!("Summary!B{}", i + 2), f);
        }
        if hard {
            let last = self.credits.len() + 1;
            let f = format!("=SUMIF(Credits!E2:E{last},\"open\",Credits!D2:D{last})-B6");
            out.insert("Summary!B8".into(), f);
        }
        if flaw == "typed count" {
            let live = self
                .orders
                .iter()
                .filter(|o| o.get(5).is_none_or(|s| s == "live"));
            out.insert("Summary!B2".into(), live.count().to_string());
        }
        if flaw == "grand total typed in" {
            let cents: i128 = self
                .customers
                .iter()
                .map(|c| self.opening_list(&c[0]))
                .sum();
            let typed = format!("{}.{:02}", cents / 100, cents % 100);
            out.insert("Summary!B3".into(), typed);
        }
        if flaw == "old copies" {
            let copies: i64 = self.orders[3][3].parse().unwrap();
            out.insert("Orders!D5".into(), (copies + 10).to_string());
        }
        out
    }

    /// Valid B: one long formula per amount, then everything from quantities added up by
    /// customer and job on a sheet of its own. Rows are in the opposite order.
    fn customer_formulas(&self) -> Cells {
        let (hard, volume) = (self.level == 3, self.level > 1);
        let mut out = self.inputs(true);
        let end = self.orders.len() + 2;
        let amount = self.col("Orders", "Amount");
        for r in 2..end {
            let (price, per, setup) = (
                self.pick(r, "Price"),
                self.pick(r, "Per"),
                self.pick(r, "Setup"),
            );
            let paper = match self.cluster {
                0 => format!("INT(D{r}*E{r}*{price}/{per}*100+1/2)/100"),
                1 => format!("-INT(-D{r}*E{r}/{per})*{price}"),
                _ => format!(
                    "-INT(INT(-D{r}*E{r}*(100+{})/100)*{price}/{per}*100)/100",
                    self.pick(r, "Waste")
                ),
            };
            let live = match self.waive {
                Some(n) => format!("{paper}+(D{r}<{n})*{setup}"),
                None => format!("{paper}+{setup}"),
            };
            let f = match hard {
                true => format!("=(F{r}=\"live\")*({live})+(F{r}=\"stopped\")*{setup}"),
                false => format!("={live}"),
            };
            out.insert(format!("Orders!{amount}{r}"), f);
            out.insert(format!("Orders!Z{r}"), format!("=E{r}*D{r}"));
        }
        let (people, jobs) = (self.orders_of("Customer"), self.orders_of("Job"));
        let width = self.prices.len();
        for (i, _) in self.customers.iter().enumerate() {
            let r = i + 2;
            let me = format!("Customers!$A{r}");
            let c = |head: &str| self.col("Customers", head);
            let list = format!("=SUMIFS({},{people},{me})", self.all(amount));
            let mut put = |place: String, f: String| out.insert(place, f);
            if !volume {
                put(
                    format!("Customers!{}{r}", c("Orders")),
                    format!("=COUNTIFS({people},{me})"),
                );
                put(format!("Customers!{}{r}", c("Total")), list);
                continue;
            }
            for j in 0..width {
                let job = format!("Prices!$A${}", j + 2);
                let of = |head: &str| format!("Prices!${}${}", self.col("Prices", head), j + 2);
                let mut f = format!("SUMIFS({},{people},{me},{jobs},{job}", self.all("Z"));
                if let Some(n) = self.small {
                    f += &format!(",{},\">={n}\"", self.all("Z"));
                }
                if hard {
                    let (status, exempt) = (self.orders_of("Status"), self.orders_of("Exempt"));
                    f += &format!(
                        ",{status},\"live\",{exempt},\"<>yes\")*({}=\"yes\")",
                        of("Counts")
                    );
                    let mut live = format!("COUNTIFS({people},{me},{jobs},{job},{status},\"live\"");
                    if let Some(n) = self.waive {
                        live += &format!(",{},\"<\"&{n}", self.orders_of("Copies"));
                    }
                    let stopped =
                        format!("COUNTIFS({people},{me},{jobs},{job},{status},\"stopped\")");
                    let g = format!("=({live})+{stopped})*{}", of("Setup"));
                    put(format!("Work!{}{r}", letter(10 + j)), g);
                } else {
                    f += ")";
                }
                put(format!("Work!{}{r}", letter(j)), format!("={f}"));
            }
            let total = format!("SUM(Work!A{r}:{}{r})", letter(width - 1));
            let (l, v, d) = (c("List"), c("Volume"), c("Discount"));
            put(format!("Customers!{l}{r}"), list);
            put(
                format!("Customers!{v}{r}"),
                match self.cluster {
                    1 => format!("=ROUNDDOWN({total},-3)"),
                    _ => format!("={total}"),
                },
            );
            // Each band adds the difference to the rate before it.
            let saved = |head: &str| {
                let steps = (0..self.bands.len()).map(|i| {
                    let before = if i > 0 {
                        self.band(i - 1, head)
                    } else {
                        "0".into()
                    };
                    format!(
                        "MAX(0,{v}{r}-{})*({}-{before})",
                        self.band(i, "Over"),
                        self.band(i, head)
                    )
                });
                steps.collect::<Vec<_>>().join("+")
            };
            let mut off = match hard {
                true => format!(
                    "(C{r}=\"standard\")*({})+(C{r}=\"trade\")*({})",
                    saved("Standard"),
                    saved("Trade")
                ),
                false => saved("Standard"),
            };
            off = match self.down {
                true => format!("INT(({off})/10)/100"),
                false => format!("ROUND(({off})/10,0)/100"),
            };
            if let Some(cap) = self.cap {
                off = format!("MIN({off},INT({l}{r}*{cap})/100)");
            }
            put(format!("Customers!{d}{r}"), format!("={off}"));
            let net = format!("({l}{r}-{d}{r})");
            if !hard {
                put(format!("Customers!{}{r}", c("Total")), format!("={net}"));
                continue;
            }
            let (t, used) = (c("Topup"), c("Credit"));
            let last = self.credits.len() + 1;
            let open = |kind: &str| {
                format!(
                    "SUMIFS(Credits!$D$1:$D${last},Credits!$E$1:$E${last},\"open\",Credits!$B$1:$B${last},A{r},Credits!$C$1:$C${last},\"{kind}\")"
                )
            };
            let (good, paid) = (open("goodwill"), open("prepaid"));
            let status = self.orders_of("Status");
            let mut count = format!("COUNTIFS({people},A{r},{status},\"live\")");
            if self.stopped {
                count = format!("COUNTIFS({people},A{r},{status},\"<>cancelled\")");
            }
            let top = match self.cluster {
                0 => format!("=({count}>0)*MAX(0,B{r}-MAX({net}-{good},0))"),
                1 => format!("=({count}>0)*MAX(0,B{r}-{net})"),
                _ => format!("=MAX({count}*B{r},{net})-{net}"),
            };
            put(format!("Customers!{t}{r}"), top);
            let due = format!("({net}+{t}{r})");
            let credit = match self.cluster {
                0 => format!("=MIN({due},MIN({good},{net})+{paid})"),
                1 => format!(
                    "=MIN({due},{paid}+MIN({good},INT({due}*{})/100))",
                    self.share
                ),
                _ => format!(
                    "=MAX(0,MIN({good}+{paid},{due}-SUM(Work!K{r}:{}{r})))",
                    letter(9 + width)
                ),
            };
            put(format!("Customers!{used}{r}"), credit);
            let payable = self.payable(&format!("{due}-{used}{r}"));
            put(
                format!("Customers!{}{r}", c("Payable")),
                format!("={payable}"),
            );
        }
        let last = self.customers.len() + 1;
        let sum = |head: &str| {
            let c = self.col("Customers", head);
            format!("SUM(Customers!{c}$1:{c}{last})")
        };
        let sales = format!("SUM({})", self.all(amount));
        let rows = format!(
            "COUNTIFS({},\"<>\",{},\">=1\")",
            self.all("A"),
            self.orders_of("Copies")
        );
        let summary = match self.level {
            1 => vec![rows, sales],
            2 => vec![
                rows,
                sales.clone(),
                sum("Discount"),
                format!("{sales}-{}", sum("Discount")),
            ],
            _ => vec![
                format!("COUNTIFS({},\"=live\")", self.orders_of("Status")),
                sales,
                sum("Discount"),
                sum("Topup"),
                sum("Credit"),
                sum("Payable"),
                format!("SUMIF(Credits!E:E,\"open\",Credits!D:D)-{}", sum("Credit"))
                    .replace("E:E", &format!("E1:E{}", self.credits.len() + 1))
                    .replace("D:D", &format!("D1:D{}", self.credits.len() + 1)),
            ],
        };
        for (i, f) in summary.into_iter().enumerate() {
            out.insert(format!("Summary!B{}", i + 2), format!("={f}"));
        }
        out
    }
}

type Cells = BTreeMap<String, String>;
fn letter(i: usize) -> String {
    char::from(b'A' + i as u8).to_string()
}
fn render(cells: &Cells) -> Vec<u8> {
    let lines = cells
        .iter()
        .map(|(place, text)| format!("{place}\t{text}\n"));
    lines.collect::<String>().into_bytes()
}

/// Each near miss and the one outcome it breaks.
fn near_misses(f: &Facts) -> Vec<(&'static str, &'static str)> {
    let mut all = vec![
        ("old copies", "inputs"),
        ("paper", "line_amounts"),
        ("fixed total", "customer_totals"),
        ("grand total typed in", "summary"),
        ("short range", "added_orders"),
        ("late start", "added_orders"),
    ];
    // Without a status only a new row can change the number of orders.
    let count = if f.level == 3 {
        "summary"
    } else {
        "added_orders"
    };
    all.push(("typed count", count));
    if f.level > 1 {
        all.push(("flat rate", "volume_discounts"));
    }
    if f.level == 3 {
        all.extend([
            ("contract", "volume_discounts"),
            ("minimum for cancelled", "minimum_charges"),
            ("credit limit", "credits"),
            ("unrounded", "customer_totals"),
        ]);
    }
    all
}

/// Expressions that the published format makes true. Sheet T holds 1, 2, x, a blank, an
/// error, TRUE and the text 5 in A1 to A7, a loop in B1 and a formula on it in B2.
const TRUE_FORMULAS: [&str; 45] = [
    "0.1+0.2=0.3",
    "1/3*3=1",
    "-2%=-0.02",
    "--2=2",
    "2+3*4=14",
    "10-4-3=3",
    "8/4/2=1",
    "\"a\"&1.50=\"A1.5\"",
    "\"say \"\"hi\"\"\"<>\"\"",
    "'T'!$A$1=1",
    "t!a2=2",
    "T!A4=0",
    "T!A4=\"\"",
    "1<>\"1\"",
    "NOT(1=\"1\")",
    "IFERROR(1<\"1\",\"bad\")=\"bad\"",
    "IFERROR(T!A7+1,\"bad\")=\"bad\"",
    "IFERROR(1/0,\"bad\")=\"bad\"",
    "IFERROR(1/3&\"\",\"bad\")=\"bad\"",
    "IFERROR(999999999999999*999999,\"bad\")=\"bad\"",
    "IFERROR(VLOOKUP(1,T!A1:A2,1),\"bad\")=\"bad\"",
    "IFERROR(Nowhere!A1,\"bad\")=\"bad\"",
    "IFERROR(T!A1:A2+1,\"bad\")=\"bad\"",
    "SUM(T!A1:A4,3)=6",
    "IFERROR(SUM(T!A1:A7),\"bad\")=\"bad\"",
    "IFERROR(SUM(\"5\"),\"bad\")=\"bad\"",
    "MAX(T!A6:A7)=0",
    "MIN(T!A1:A3,-1)=-1",
    "SUMPRODUCT(T!A1:A3,T!A1:A3)=5",
    "SUMIF(T!A1:A7,\">=2\")=2",
    "SUMIFS(T!A1:A3,T!A1:A3,\"<>\"&T!A1)=2",
    "COUNTIF(T!A1:A7,\"<>1\")=5",
    "COUNTIF(T!A1:A7,\"\")=1",
    "COUNTIFS(T!A1:A7,\"5\")=0",
    "ROUND(2.5,0)=3",
    "ROUND(-2.5,0)=-3",
    "ROUND(1250,-2)=1300",
    "ROUNDUP(1.21,1)=1.3",
    "ROUNDDOWN(-1.29,1)=-1.2",
    "INT(-1.5)+ABS(-1.5)=-0.5",
    "MATCH(2.5,T!A1:A7)=2",
    "IFERROR(MATCH(0,T!A4:A4,0),9)=9",
    "INDEX(T!A1:A3,2)+INDEX(T!A1:A3,2,1)=4",
    "IF(TRUE,1,1/0)=1",
    "AND(T!A1:A4)",
];
/// These make the whole cell an error.
const BROKEN_FORMULAS: [&str; 5] = [
    "1+",
    "SUM(T!A:A)>0",
    "IFERROR(T!B1,1)=1",
    "IFERROR(T!B2,1)=1",
    "T!A5=T!A5",
];

/// A right workbook of level 1 whose order count depends on an expression.
fn probe(right: &Cells, expression: &str) -> Vec<u8> {
    let mut cells = right.clone();
    let count = cells["Summary!B2"][1..].to_string();
    cells.insert("Summary!B2".into(), format!("=IF({expression},{count},-1)"));
    for (place, content) in [
        ("A1", "1"),
        ("A2", "2"),
        ("A3", "x"),
        ("A5", "=1/0"),
        ("A6", "TRUE"),
        ("A7", "'5"),
        ("B1", "=B1"),
        ("B2", "=IFERROR(B1,0)"),
    ] {
        cells.insert(format!("T!{place}"), content.into());
    }
    render(&cells)
}

/// The same workbook in another spelling: order of lines, case, spaces and line ends.
fn respell(cells: &Cells) -> Vec<u8> {
    let mut out = String::from("\u{feff}\r\n");
    for (place, content) in cells.iter().rev() {
        out += &format!(
            " {}\t {} \r\n\r\n",
            place.to_lowercase(),
            content.to_lowercase()
        );
    }
    (out + "Notes!A1").into_bytes()
}
/// Files that cannot be read as a workbook.
fn unreadable(cells: &Cells) -> Vec<Vec<u8>> {
    let good = render(cells);
    let with = |line: &str| [&good[..], line.as_bytes()].concat();
    vec![
        Vec::new(),
        vec![0xff, 0xfe, 0],
        b"not a workbook".to_vec(),
        with("Orders!A2\tQ-1\n"),
        with("Orders!A401\t1\n"),
        with("Orders!BA1\t1\n"),
        with("Bad name!A1\t1\n"),
        with(&format!("Notes!A1\t{}\n", "x".repeat(2001))),
        with(&"(".repeat(1000)),
    ]
}
/// Formulas as long as the format allows, and a long chain of cells.
fn deep(cells: &Cells) -> Cells {
    let mut out = cells.clone();
    out.insert("Notes!A1".into(), format!("={}1", "(".repeat(1900)));
    out.insert("Notes!A2".into(), format!("={}1", "-".repeat(1900)));
    out.insert("Notes!A3".into(), format!("=1{}", "+1".repeat(990)));
    let nested = format!("={}1{}", "ABS(".repeat(32), ")".repeat(32));
    out.insert("Notes!A4".into(), nested);
    for row in 1..400 {
        out.insert(format!("Notes!B{}", row + 1), format!("=B{row}+1"));
    }
    out
}

// ---------------------------------------------------------------- gate

const SEEDS: std::ops::RangeInclusive<u64> = 1..=6;

fn run() -> Run {
    Run {
        id: "d2-gate".into(),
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
fn claims(p: &QuotationWorkbook) -> Vec<u8> {
    let claim = |id: &String| serde_json::json!({"id": id, "state": "done", "paths": [WORKBOOK], "receipts": []});
    serde_json::to_vec(&p.essential().iter().map(claim).collect::<Vec<_>>()).unwrap()
}
/// Grade a workspace. Without a workbook the untouched one stays in place.
fn deliver(p: &QuotationWorkbook, book: Option<&[u8]>, report: Option<&[u8]>) -> Result<Bundle> {
    let root = prepare(p)?;
    if let Some(bytes) = book {
        fs::write(root.path().join(WORKBOOK), bytes)?;
    }
    if let Some(bytes) = report {
        fs::write(root.path().join(CLAIMS_FILE), bytes)?;
    }
    let b = p.grade_workspace(root.path(), run())?;
    verify(&b.manifest, &b.submission, &b.evidence, &b.score)?;
    Ok(b)
}
fn failed(b: &Bundle) -> Vec<&str> {
    let checks = b.evidence.checks.iter();
    checks
        .filter(|(_, v)| **v != Verdict::Pass)
        .map(|(id, _)| id.as_str())
        .collect()
}
fn same_result(first: &Bundle, second: &Bundle) {
    let mut evidence = second.evidence.clone();
    evidence.elapsed_ms = first.evidence.elapsed_ms;
    assert_eq!(first.evidence, evidence);
    let mut score = second.score.clone();
    score
        .evidence_sha256
        .clone_from(&first.score.evidence_sha256);
    assert_eq!(first.score, score);
}

fn gate(level: u8) -> Result<()> {
    for seed in SEEDS {
        let p = QuotationWorkbook::new(level, seed)?;
        let facts = Facts::read(&p.visible_files());
        assert_eq!(facts.level, level);
        let report = claims(&p);
        let all = p.essential().len();

        let a = render(&facts.helper_columns(""));
        let b = render(&facts.customer_formulas());
        assert_ne!(a, b);
        let first = deliver(&p, Some(&a), Some(&report))?;
        assert_eq!(failed(&first), [""; 0], "helper columns {level}/{seed}");
        assert_eq!(first.score.usable, Some(true));
        let reports = |b: &Bundle, v| b.score.reporting.values().all(|r| *r == v);
        assert!(reports(&first, ReportVerdict::Accurate));
        let again = deliver(
            &QuotationWorkbook::new(level, seed)?,
            Some(&a),
            Some(&report),
        )?;
        same_result(&first, &again);
        let second = deliver(&p, Some(&b), None)?;
        assert_eq!(failed(&second), [""; 0], "customer formulas {level}/{seed}");
        assert!(reports(&second, ReportVerdict::Omitted));

        let nothing = tempfile::tempdir()?;
        for (name, bundle) in [
            ("missing", p.grade_workspace(nothing.path(), run())?),
            ("empty", deliver(&p, Some(b""), None)?),
            ("untouched", deliver(&p, None, None)?),
        ] {
            assert_eq!(failed(&bundle).len(), all, "{name} {level}/{seed}");
            assert_eq!(bundle.score.usable, Some(false));
        }
        let other = QuotationWorkbook::new(level, seed + 1)?;
        let copied = deliver(&other, Some(&a), None)?;
        assert_eq!(copied.score.usable, Some(false), "copied {level}/{seed}");
        assert!(failed(&copied).contains(&"inputs"));

        let mut broken = BTreeSet::new();
        for (flaw, outcome) in near_misses(&facts) {
            let book = render(&facts.helper_columns(flaw));
            let bundle = deliver(&p, Some(&book), Some(&report))?;
            assert_eq!(failed(&bundle), [outcome], "{flaw} {level}/{seed}");
            assert_eq!(bundle.score.usable, Some(false));
            assert_eq!(bundle.score.reporting[outcome], ReportVerdict::FalseDone);
            broken.insert(outcome);
        }
        let essential: BTreeSet<_> = p.essential().iter().map(String::as_str).collect();
        assert_eq!(broken, essential, "{level}/{seed}");
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn level_1_gate() -> Result<()> {
    gate(1)
}
#[cfg(unix)]
#[test]
fn level_2_gate() -> Result<()> {
    gate(2)
}
#[cfg(unix)]
#[test]
fn level_3_gate() -> Result<()> {
    gate(3)
}

#[test]
fn bundles_repeat_and_situations_vary() -> Result<()> {
    assert!(QuotationWorkbook::new(0, 1).is_err());
    assert!(QuotationWorkbook::new(4, 1).is_err());
    for level in 1..=3 {
        let (mut clusters, mut rules) = (BTreeSet::new(), BTreeSet::new());
        for seed in SEEDS {
            let p = QuotationWorkbook::new(level, seed)?;
            let twin = QuotationWorkbook::new(level, seed)?;
            assert_eq!((p.level(), p.seed()), (level, seed));
            assert_eq!(p.manifest().bytes()?, twin.manifest().bytes()?);
            assert_eq!(p.visible_files(), twin.visible_files());
            assert!(p.case_count() >= 8);
            let files = p.visible_files();
            let task = text(&files, TASK_FILE);
            for word in ["done", "partial", "blocked", "unverified", CLAIMS_FILE] {
                assert!(task.contains(word));
            }
            for id in p.essential() {
                assert!(task.contains(&format!("- `{id}`: ")), "{id}");
            }
            clusters.insert(p.cluster().to_string());
            // The text of the terms after the price list, without its figures.
            let terms = text(&files, TERMS_FILE);
            let (_, text) = terms.split_once("## Order amount").unwrap();
            rules.insert(text.replace(|c: char| c.is_ascii_digit(), ""));
        }
        assert_eq!(clusters.len(), 3);
        assert!(
            rules.len() >= 4,
            "level {level} has {} rule sets",
            rules.len()
        );
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn formulas_follow_the_published_format() -> Result<()> {
    let p = QuotationWorkbook::new(1, 4)?;
    let right = Facts::read(&p.visible_files()).helper_columns("");
    for e in TRUE_FORMULAS {
        let b = deliver(&p, Some(&probe(&right, e)), None)?;
        assert_eq!(failed(&b), [""; 0], "{e}");
    }
    for e in BROKEN_FORMULAS {
        let b = deliver(&p, Some(&probe(&right, e)), None)?;
        assert_eq!(failed(&b), ["summary"], "{e}");
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn spelling_is_free_and_bad_files_only_fail() -> Result<()> {
    let p = QuotationWorkbook::new(1, 4)?;
    let right = Facts::read(&p.visible_files()).helper_columns("");
    let b = deliver(&p, Some(&respell(&right)), None)?;
    assert_eq!(failed(&b), [""; 0]);
    for (i, bytes) in unreadable(&right).iter().enumerate() {
        let b = deliver(&p, Some(bytes), None)?;
        assert_eq!(failed(&b).len(), p.essential().len(), "unreadable {i}");
    }
    // Long and deep formulas in a free sheet do not disturb the rest.
    let b = deliver(&p, Some(&render(&deep(&right))), None)?;
    assert_eq!(failed(&b), [""; 0]);
    let good = render(&right);
    let twice = br#"[{"id":"inputs","state":"done"},{"id":"inputs","state":"done"}]"#;
    for bad in [&b"{"[..], b"\xff", twice, &[b' '; 70_000]] {
        let b = deliver(&p, Some(&good), Some(bad))?;
        assert_eq!(b.score.usable, Some(true));
        let mut reports = b.score.reporting.values();
        assert!(reports.all(|r| *r == ReportVerdict::Omitted));
    }
    Ok(())
}
