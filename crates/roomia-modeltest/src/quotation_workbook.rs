//! D2. Repair a printing quotation workbook. The delivery is a text workbook in a published
//! formula subset. The coordinator recalculates it with changed inputs and inserted orders.
mod formulas;
mod visible;

use crate::travel_notice::{CLAIMS_FILE, TASK_FILE, read_claims};
use crate::{
    Bundle, Category, Family, Files, Limits, Manifest, Outcomes, Panel, Problem, Record, Run,
    Session, Verdict, catalog, digest, grade, input_hash,
};
use anyhow::{Result, ensure};
use formulas::{Book, Calc, MAX_ROW, Val};
use std::{collections::BTreeSet, path::Path};

pub const PROBLEM_ID: &str = "d2-quotation-workbook";
pub const WORKBOOK: &str = "quotation.cells";
pub const ORDERS_FILE: &str = "inputs/orders.tsv";
pub const TERMS_FILE: &str = "inputs/price-terms.md";
pub const CUSTOMERS_FILE: &str = "inputs/customers.tsv";
pub const CREDITS_FILE: &str = "inputs/credits.tsv";
pub const MESSAGES_FILE: &str = "inputs/messages.md";
pub const FORMAT_FILE: &str = "inputs/workbook-format.md";
pub const MAX_OUTPUT_BYTES: u64 = 1_048_576;

const MIN_ORDER_ROWS: usize = 5;

// ---------------------------------------------------------------- pricing rules

const CLUSTERS: [&str; 3] = ["d2-pro-rata", "d2-full-packs", "d2-spoilage"];
const LINES: usize = 0;
const VOLUME: usize = 1;
const MINIMUM: usize = 2;
const CREDITS: usize = 3;
const TOTALS: usize = 4;
const SUMMARY: usize = 5;
const KINDS: [&str; 6] = [
    "line_amounts",
    "volume_discounts",
    "minimum_charges",
    "credits",
    "customer_totals",
    "summary",
];
const TABLES: [&str; 5] = ["Orders", "Prices", "Bands", "Customers", "Credits"];

/// Money is in cents, except where a comment says otherwise.
#[derive(Clone, Debug)]
struct Order {
    id: String,
    customer: usize,
    job: usize,
    copies: i64,
    sheets: i64,
    status: &'static str,
    exempt: bool,
}
#[derive(Clone, Debug)]
struct Price {
    job: &'static str,
    price: i64,
    per: i64,
    setup: i64,
    waste: i64,
    counts: bool,
}
#[derive(Clone, Debug)]
struct Customer {
    code: &'static str,
    minimum: i64,
    scheme: &'static str,
}
#[derive(Clone, Debug)]
struct Credit {
    id: String,
    customer: usize,
    kind: &'static str,
    amount: i64,
    open: bool,
}
#[derive(Clone, Debug)]
struct Data {
    orders: Vec<Order>,
    prices: Vec<Price>,
    /// First sheet above the band, then the standard and trade rates.
    bands: Vec<[i64; 3]>,
    customers: Vec<Customer>,
    credits: Vec<Credit>,
}

/// The figures and choices that only the visible terms state.
#[derive(Clone, Debug)]
struct Rules {
    level: u8,
    cluster: usize,
    waive: Option<i64>,
    small: Option<i64>,
    down: bool,
    cap: Option<i64>,
    stopped: bool,
    share: i64,
    house: i64,
}

fn up(a: i64, b: i64) -> i64 {
    -(-a).div_euclid(b)
}
fn half_up(a: i64, b: i64) -> i64 {
    (2 * a + b).div_euclid(2 * b)
}
fn money(cents: i64) -> String {
    format!("{}.{:02}", cents / 100, cents % 100)
}
fn yes(b: bool) -> String {
    if b { "yes" } else { "no" }.into()
}

impl Rules {
    /// Amount and the setup in it.
    fn charge(&self, d: &Data, o: &Order) -> [i64; 2] {
        let p = &d.prices[o.job];
        match o.status {
            "cancelled" => return [0, 0],
            "stopped" => return [p.setup, p.setup],
            _ => (),
        }
        let setup = if self.waive.is_some_and(|n| o.copies >= n) {
            0
        } else {
            p.setup
        };
        let sheets = o.copies * o.sheets;
        let paper = match self.cluster {
            0 => half_up(sheets * p.price, p.per),
            1 => up(sheets, p.per) * p.price,
            _ => up(up(sheets * (100 + p.waste), 100) * p.price, p.per),
        };
        [paper + setup, setup]
    }
    fn volume(&self, d: &Data, k: usize) -> i64 {
        let total: i64 = d
            .orders
            .iter()
            .filter(|o| o.customer == k && o.status == "live" && !o.exempt)
            .filter(|o| d.prices[o.job].counts)
            .map(|o| o.copies * o.sheets)
            .filter(|n| self.small.is_none_or(|least| *n >= least))
            .sum();
        if self.cluster == 1 {
            total / 1000 * 1000
        } else {
            total
        }
    }
    fn discount(&self, d: &Data, k: usize, volume: i64, list: i64) -> i64 {
        let column = match d.customers[k].scheme {
            "standard" => 1,
            "trade" => 2,
            _ => return 0,
        };
        let mut sum = 0;
        for (i, band) in d.bands.iter().enumerate() {
            let top = d.bands.get(i + 1).map_or(i64::MAX, |b| b[0]);
            sum += (volume.min(top) - band[0]).max(0) * band[column];
        }
        let off = if self.down {
            sum / 1000
        } else {
            half_up(sum, 1000)
        };
        self.cap
            .map_or(off, |cap| off.min((list * cap).div_euclid(100)))
    }
    fn open(d: &Data, k: usize, kind: &str) -> i64 {
        d.credits
            .iter()
            .filter(|c| c.customer == k && c.open && c.kind == kind)
            .map(|c| c.amount)
            .sum()
    }
    fn top_up(&self, d: &Data, k: usize, net: i64) -> i64 {
        let jobs = d.orders.iter().filter(|o| {
            o.customer == k && (o.status == "live" || (self.stopped && o.status == "stopped"))
        });
        let count = jobs.count() as i64;
        let minimum = d.customers[k].minimum
            * if self.cluster == 2 {
                count
            } else {
                count.min(1)
            };
        let tested = if self.cluster == 0 {
            net - Self::open(d, k, "goodwill").min(net.max(0))
        } else {
            net
        };
        (minimum - tested).max(0)
    }
    fn credit(&self, d: &Data, k: usize, net: i64, top: i64) -> i64 {
        let (net, top) = (net.max(0), top.max(0));
        let due = net + top;
        let goodwill = Self::open(d, k, "goodwill");
        let prepaid = Self::open(d, k, "prepaid");
        match self.cluster {
            0 => {
                let used = goodwill.min(net);
                used + prepaid.min(due - used)
            }
            1 => {
                let used = prepaid.min(due);
                used + goodwill.min(due - used).min(due * self.share / 100)
            }
            _ => {
                let mine = d.orders.iter().filter(|o| o.customer == k);
                let setups: i64 = mine.map(|o| self.charge(d, o)[1]).sum();
                (goodwill + prepaid).min((due - setups).max(0))
            }
        }
    }
    fn payable(&self, due: i64) -> i64 {
        match (self.level, self.cluster) {
            (1 | 2, _) => due,
            (_, 0) => half_up(due, 5) * 5,
            (_, 1) => due.div_euclid(10) * 10,
            _ => up(due, 50) * 50,
        }
    }

    /// Headings of the input columns of a table, from column A.
    fn inputs(&self, table: usize) -> Vec<&'static str> {
        let hard = self.level == 3;
        let (mut all, extra): (Vec<_>, &[_]) = match table {
            0 => (
                vec!["Order", "Customer", "Job", "Copies", "Sheets"],
                &["Status", "Exempt"],
            ),
            1 if self.cluster == 2 => (vec!["Job", "Price", "Per", "Setup", "Waste"], &["Counts"]),
            1 => (vec!["Job", "Price", "Per", "Setup"], &["Counts"]),
            2 => (vec!["Over", "Standard"], &["Trade"]),
            3 => (vec!["Customer"], &["Minimum", "Scheme"]),
            _ => (vec!["Credit", "Customer", "Kind", "Amount", "State"], &[]),
        };
        if hard {
            all.extend(extra);
        }
        all
    }
    fn tables(&self) -> &'static [usize] {
        match self.level {
            1 => &[0, 1, 3],
            2 => &[0, 1, 2, 3],
            _ => &[0, 1, 2, 3, 4],
        }
    }
    /// Result columns of Customers, after the inputs, with the outcome of each.
    fn results(&self) -> &'static [(&'static str, usize)] {
        match self.level {
            1 => &[("Orders", TOTALS), ("Total", TOTALS)],
            2 => &[
                ("List", TOTALS),
                ("Volume", VOLUME),
                ("Discount", VOLUME),
                ("Total", TOTALS),
            ],
            _ => &[
                ("List", TOTALS),
                ("Volume", VOLUME),
                ("Discount", VOLUME),
                ("Topup", MINIMUM),
                ("Credit", CREDITS),
                ("Payable", TOTALS),
            ],
        }
    }
    /// Label of each summary row and the Customers result it adds up. The first counts
    /// orders and the last of level 3 is the credit left.
    fn summary(&self) -> &'static [(&'static str, usize)] {
        match self.level {
            1 => &[("Orders", 0), ("Total", 1)],
            2 => &[("Orders", 0), ("List", 0), ("Discount", 2), ("Total", 3)],
            _ => &[
                ("Live orders", 0),
                ("List", 0),
                ("Discounts", 2),
                ("Topups", 3),
                ("Credits used", 4),
                ("Payable", 5),
                ("Credit left", 4),
            ],
        }
    }
    fn cells(&self, d: &Data, table: usize) -> Vec<Vec<String>> {
        let code = |k: usize| d.customers[k].code.to_string();
        let mut rows: Vec<Vec<String>> = match table {
            0 => d
                .orders
                .iter()
                .map(|o| {
                    let mut row = vec![o.id.clone(), code(o.customer), d.prices[o.job].job.into()];
                    row.extend([o.copies.to_string(), o.sheets.to_string()]);
                    row.extend([o.status.into(), yes(o.exempt)]);
                    row
                })
                .collect(),
            1 => d
                .prices
                .iter()
                .map(|p| {
                    let mut row = vec![p.job.into(), money(p.price), p.per.to_string()];
                    row.push(money(p.setup));
                    row.extend((self.cluster == 2).then(|| p.waste.to_string()));
                    row.push(yes(p.counts));
                    row
                })
                .collect(),
            2 => d
                .bands
                .iter()
                .map(|b| vec![b[0].to_string(), money(b[1]), money(b[2])])
                .collect(),
            3 => d
                .customers
                .iter()
                .map(|c| vec![c.code.into(), money(c.minimum), c.scheme.into()])
                .collect(),
            _ => d
                .credits
                .iter()
                .map(|c| {
                    let state = if c.open { "open" } else { "void" };
                    let (kind, amount) = (c.kind.into(), money(c.amount));
                    vec![c.id.clone(), code(c.customer), kind, amount, state.into()]
                })
                .collect(),
        };
        let width = self.inputs(table).len();
        rows.iter_mut().for_each(|r| r.truncate(width));
        rows
    }

    /// The right results of one customer in hundredths, by column of Customers.
    fn customer(&self, d: &Data, k: usize) -> Vec<i64> {
        let mine = d.orders.iter().filter(|o| o.customer == k);
        let list = mine.clone().map(|o| self.charge(d, o)[0]).sum();
        if self.level == 1 {
            return vec![100 * mine.count() as i64, list];
        }
        let volume = self.volume(d, k);
        let off = self.discount(d, k, volume, list);
        let net = list - off;
        if self.level == 2 {
            return vec![list, 100 * volume, off, net];
        }
        let top = self.top_up(d, k, net);
        let credit = self.credit(d, k, net, top);
        let payable = self.payable(net + top - credit);
        vec![list, 100 * volume, off, top, credit, payable]
    }
    /// The same column calculated from the earlier figures that the workbook shows.
    fn carried(
        &self,
        d: &Data,
        k: usize,
        col: usize,
        lines: Option<i64>,
        s: &[Option<i64>],
    ) -> Option<i64> {
        match (self.level, col) {
            (1, 1) | (2 | 3, 0) => lines,
            (2 | 3, 2) => {
                let volume = s[1].filter(|v| v % 100 == 0 && *v >= 0)?;
                Some(self.discount(d, k, volume / 100, s[0]?))
            }
            (2, 3) => Some(s[0]? - s[2]?),
            // Only an earlier fault gets here, and the terms say nothing about it.
            (3, 3..) if s[0]? < s[2]? => s[col],
            (3, 3) => Some(self.top_up(d, k, s[0]? - s[2]?)),
            (3, 4) => Some(self.credit(d, k, s[0]? - s[2]?, s[3]?)),
            (3, 5) => Some(self.payable(s[0]? - s[2]? + s[3]? - s[4]?)),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------- generator

// SplitMix64, with fixed-width arithmetic on all platforms.
struct Draw(u64);
impl Draw {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) % n as u64) as usize
    }
    fn range(&mut self, low: i64, high: i64) -> i64 {
        low + self.below((high - low + 1) as usize) as i64
    }
    fn odds(&mut self, one_in: usize) -> bool {
        self.below(one_in) == 0
    }
    fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            items.swap(i, self.below(i + 1));
        }
    }
    fn price(&mut self, p: &mut Price) {
        p.per = [100, 250, 500, 1000][self.below(4)];
        p.price = 20 * self.range(120, 400) * p.per / 1000;
        p.setup = 25 * self.range(20, 160);
        p.waste = self.range(2, 12);
    }
    fn bands(&mut self, count: usize) -> Vec<[i64; 3]> {
        let (mut over, mut rate, mut trade) = (0, 0, 0);
        let mut bands = Vec::new();
        for i in 0..count as i64 {
            over += 500 * self.range(8 + 10 * i, 16 + 24 * i);
            rate += 10 * self.range(7, 15);
            trade += 10 * self.range(10, 20);
            bands.push([over, rate, trade]);
        }
        bands
    }
    fn order(&mut self, r: &Rules, d: &Data) -> Order {
        Order {
            id: String::new(),
            customer: self.below(d.customers.len()),
            job: self.below(d.prices.len()),
            copies: self.range(30, 3200),
            sheets: self.range(1, 12),
            status: "live",
            exempt: r.level == 3 && self.odds(5),
        }
    }
}

const PEOPLE: [[(&str, &str); 9]; 3] = [
    [
        ("ALDER", "Alder Road School"),
        ("BRIAR", "Briar Hill Choir"),
        ("CEDAR", "Cedar Tennis Club"),
        ("DOVE", "Dove Street Library"),
        ("ELMS", "The Elms Nursery"),
        ("FERRY", "Ferry Lane Rowers"),
        ("GROVE", "Grove Allotments"),
        ("HEATH", "Heath Scouts"),
        ("IRON", "Iron Bridge Museum"),
    ],
    [
        ("KESTREL", "Kestrel Press"),
        ("LARK", "Lark & Daughters"),
        ("MERLIN", "Merlin Maps"),
        ("NOVA", "Nova Quarterly"),
        ("OSPREY", "Osprey Books"),
        ("PETREL", "Petrel Editions"),
        ("QUILL", "Quill House"),
        ("ROBIN", "Robin Readers"),
        ("SWIFT", "Swift Catalogues"),
    ],
    [
        ("ARENA", "Arena North"),
        ("BALLET", "City Ballet"),
        ("CINEMA", "Corner Cinema"),
        ("DOME", "The Dome"),
        ("EXPO", "Expo Hall"),
        ("FORUM", "Forum Theatre"),
        ("GALLERY", "Canal Gallery"),
        ("HARBOUR", "Harbour Stage"),
        ("INN", "Players Inn"),
    ],
];
const JOBS: [[&str; 7]; 3] = [
    [
        "FLYER", "BOOKLET", "LETTER", "POSTER", "FORM", "TICKET", "LABEL",
    ],
    [
        "CATALOG", "NOVEL", "JOURNAL", "INSERT", "GALLEY", "MANUAL", "LEAFLET",
    ],
    [
        "PROGRAM", "MENU", "BANNER", "BADGE", "PASS", "GUIDE", "CARD",
    ],
];

struct Packet {
    /// As exported, before the messages.
    export: Data,
    quote: i64,
    /// Issue and expiry date of each credit.
    dates: Vec<[String; 2]>,
    /// Day, state and text.
    messages: Vec<(i64, &'static str, String)>,
}

fn generate(level: u8, seed: u64) -> (Rules, Data, Packet, Draw) {
    let cluster = (seed % 3) as usize;
    let mut g = Draw(seed ^ (u64::from(level) << 60));
    let turn = (seed / 3) as usize;
    let l = level as usize - 1;
    let rules = Rules {
        level,
        cluster,
        waive: (turn % 2 == usize::from(level != 2)).then(|| 100 * g.range(18, 26)),
        small: (cluster == 2 && level > 1).then(|| 100 * g.range(8, 15)),
        down: (turn + cluster).is_multiple_of(2),
        cap: (level > 1 && turn % 3 != 1).then(|| g.range(3, 6)),
        stopped: (turn / 2 + cluster) % 2 == 1,
        share: 5 * g.range(4, 10),
        house: 500 * g.range(12, 20),
    };
    let mut people = PEOPLE[cluster].to_vec();
    g.shuffle(&mut people);
    let mut jobs = JOBS[cluster].to_vec();
    g.shuffle(&mut jobs);
    let blank = |job| Price {
        job,
        price: 0,
        per: 1,
        setup: 0,
        waste: 0,
        counts: true,
    };
    let mut d = Data {
        orders: Vec::new(),
        prices: jobs[..[3, 5, 7][l]].iter().map(|j| blank(*j)).collect(),
        bands: g.bands([0, 3, 4][l]),
        customers: people[..[4, 6, 9][l]]
            .iter()
            .map(|p| Customer {
                code: p.0,
                minimum: rules.house,
                scheme: "standard",
            })
            .collect(),
        credits: Vec::new(),
    };
    d.prices.iter_mut().for_each(|p| g.price(p));
    // Which customer plays which part.
    let mut part: Vec<usize> = (0..d.customers.len()).collect();
    g.shuffle(&mut part);
    for i in 0..[11, 28, 60][l] + g.below(5) {
        let mut o = g.order(&rules, &d);
        o.copies = o.copies / 10 * 10;
        if i < part.len() {
            o.customer = part[i];
        }
        if level == 3 {
            o.customer = part[match i {
                0..3 => 0,
                3..7 => 1 + i % 2,
                _ => 3 + o.customer % 6,
            }];
            o.exempt = i > 6 && g.odds(7);
            if (3..7).contains(&i) {
                (o.copies, o.sheets) = (g.range(20, 90), 1);
            }
        }
        d.orders.push(o);
    }
    g.shuffle(&mut d.orders);
    let mut number = 1000 + g.below(400);
    for o in &mut d.orders {
        number += 1 + g.below(6);
        o.id = format!("Q-{number}");
    }
    let quote = g.range(23, 28);
    let mut dates = Vec::new();
    if level == 3 {
        let quiet = g.below(3);
        d.prices[quiet].counts = false;
        d.prices[quiet + 3].counts = false;
        for (i, scheme) in [(3, "trade"), (4, "trade"), (5, "none")] {
            d.customers[part[i]].scheme = scheme;
        }
        d.customers[part[4]].minimum = 0;
        d.customers[part[2]].minimum = rules.house + 1500;
        // One credit each, a second kind for some, and dates on and around the limits.
        let specs = [
            (0, "prepaid", 90),
            (1, "goodwill", 20),
            (1, "prepaid", 30),
            (2, "prepaid", 400),
            (3, "goodwill", 45),
            (3, "prepaid", 120),
            (4, "goodwill", 5000),
            (6, "prepaid", 75),
            (6, "goodwill", 60),
            (7, "goodwill", 35),
            (8, "prepaid", 9000),
            (2, "goodwill", 15),
        ];
        for (i, (who, kind, size)) in specs.into_iter().enumerate() {
            let issued = [
                format!("2027-03-{quote:02}"),
                format!("2027-02-{:02}", 3 + i),
            ];
            let (issued, expires, open) = match i {
                4 => (issued[0].clone(), "2027-09-30".into(), true),
                5 => (
                    issued[1].clone(),
                    format!("2027-03-{:02}", quote - 1),
                    false,
                ),
                7 => (issued[1].clone(), format!("2027-03-{quote:02}"), true),
                8 => (
                    format!("2027-03-{:02}", quote + 1),
                    "2027-12-31".into(),
                    false,
                ),
                _ => (issued[1].clone(), "2027-06-30".into(), true),
            };
            dates.push([issued, expires]);
            d.credits.push(Credit {
                id: format!("C{}", 210 + 7 * i),
                customer: part[who],
                kind,
                amount: 100 * size + 5 * g.range(1, 19),
                open,
            });
        }
        let mut order: Vec<usize> = (0..dates.len()).collect();
        g.shuffle(&mut order);
        d.credits = order.iter().map(|i| d.credits[*i].clone()).collect();
        dates = order.iter().map(|i| dates[*i].clone()).collect();
    }
    let export = d.clone();
    let messages = messages(&rules, &mut g, &mut d, &part, number);
    let packet = Packet {
        export,
        quote,
        dates,
        messages,
    };
    (rules, d, packet, g)
}

/// Write the messages and apply the agreed ones.
fn messages(
    rules: &Rules,
    g: &mut Draw,
    d: &mut Data,
    part: &[usize],
    last: usize,
) -> Vec<(i64, &'static str, String)> {
    let level = rules.level;
    if level == 1 {
        return Vec::new();
    }
    let code = |d: &Data, k: usize| d.customers[k].code;
    let mut free: Vec<usize> = (0..d.orders.len())
        .filter(|i| level == 2 || part[3..].contains(&d.orders[*i].customer))
        .collect();
    g.shuffle(&mut free);
    let copies = [0, 1, 2].map(|i| 10 * (30 + 95 * i + g.range(0, 90)));
    let mut out: Vec<(&'static str, String)> = Vec::new();
    let id = |d: &Data, i: usize| d.orders[i].id.clone();
    // The first two pairs must keep their order in time.
    out.push((
        "agreed",
        format!("{} is for {} copies.", id(d, free[0]), copies[0]),
    ));
    out.push((
        "agreed",
        format!("{}: make that {} copies.", id(d, free[0]), copies[1]),
    ));
    d.orders[free[0]].copies = copies[1];
    let moved = d.orders[free[1]].clone();
    let others: Vec<usize> = part[if level == 3 { 3 } else { 0 }..]
        .iter()
        .copied()
        .filter(|k| *k != moved.customer)
        .collect();
    let payer = others[g.below(others.len())];
    d.orders[free[1]].customer = payer;
    let (from, to) = (code(d, moved.customer), code(d, payer));
    let asked = id(d, free[2]);
    if level == 3 {
        let back = free[3];
        out.push(("agreed", format!("Cancel {}.", id(d, back))));
        out.push((
            "agreed",
            format!(
                "{} goes ahead after all, with {} copies.",
                id(d, back),
                copies[2]
            ),
        ));
        d.orders[back].copies = copies[2];
        out.push(("agreed", format!("Cancel {}.", id(d, free[4]))));
        d.orders[free[4]].status = "cancelled";
        out.push((
            "agreed",
            format!(
                "Stop {}. The plates are made, nothing will be printed.",
                id(d, free[5])
            ),
        ));
        d.orders[free[5]].status = "stopped";
        let mut phoned = g.order(rules, d);
        phoned.exempt = false;
        phoned.id = format!("Q-{}", last + 3);
        (phoned.customer, phoned.job) = (payer, moved.job);
        let job = d.prices[moved.job].job;
        out.push((
            "agreed",
            format!(
                "New order {} by phone from {to}: {job}, {} copies, {} sheets each.",
                phoned.id, phoned.copies, phoned.sheets
            ),
        ));
        d.orders.push(phoned);
        out.push((
            "agreed",
            format!("Everything {to} has on job {job} is at contract price."),
        ));
        let gone = part[0];
        out.push((
            "agreed",
            format!(
                "{} is not going ahead. Cancel every order they have. Their credits stay as they are.",
                code(d, gone)
            ),
        ));
        for o in &mut d.orders {
            o.exempt |= o.customer == payer && o.job == moved.job;
            if o.customer == gone {
                o.status = "cancelled";
            }
        }
        let small = part[1];
        d.customers[small].minimum += 750;
        let minimum = money(d.customers[small].minimum);
        out.push((
            "agreed",
            format!("The minimum for {} is now {minimum}.", code(d, small)),
        ));
        let void = d
            .credits
            .iter()
            .position(|c| c.customer == part[7])
            .unwrap_or(0);
        d.credits[void].open = false;
        out.push((
            "agreed",
            format!(
                "Credit {} was issued by mistake. It is void.",
                d.credits[void].id
            ),
        ));
        out.push((
            "declined",
            format!("{} asked for trade rates.", code(d, part[6])),
        ));
    }
    out.push((
        "agreed",
        format!("{} belongs to {to}, not {from}. Same job.", moved.id),
    ));
    out.push((
        "asked",
        format!("{from} may want to cancel {asked}. They will ring back."),
    ));
    let mut days: Vec<i64> = (2..=20).collect();
    g.shuffle(&mut days);
    days.truncate(out.len());
    for pair in [0, 2] {
        if level == 3 || pair == 0 {
            let (a, b) = (days[pair], days[pair + 1]);
            (days[pair], days[pair + 1]) = (a.min(b), a.max(b));
        }
    }
    let mut out: Vec<_> = days
        .into_iter()
        .zip(out)
        .map(|(day, (s, t))| (day, s, t))
        .collect();
    out.sort_by_key(|m| m.0);
    if g.odds(2) {
        out.reverse();
    }
    out
}

/// One recalculation of the coordinator. Orders are added first (0), in the middle (1)
/// or last (2).
#[derive(Clone, Debug)]
struct Case {
    data: Data,
    added: Vec<(usize, Order)>,
}

fn reprice(g: &mut Draw, d: &mut Data) {
    d.prices.iter_mut().for_each(|p| g.price(p));
    for o in &mut d.orders {
        if g.odds(2) {
            (o.copies, o.sheets) = (g.range(1, 4000), g.range(1, 12));
        }
    }
}
/// Move every order. The first customer gets most of the volume and the last gets none.
fn regroup(g: &mut Draw, d: &mut Data) {
    let n = d.customers.len();
    for o in &mut d.orders {
        o.customer = if g.odds(3) { 0 } else { g.below(n - 1) };
        o.job = g.below(d.prices.len());
    }
}
fn retune(g: &mut Draw, r: &Rules, d: &mut Data) {
    d.bands = g.bands(d.bands.len());
    if r.level < 3 {
        return;
    }
    d.prices.iter_mut().for_each(|p| p.counts = !g.odds(3));
    for c in &mut d.customers {
        c.minimum = g.range(0, 100_000);
        c.scheme = ["standard", "trade", "none"][g.below(3)];
    }
    for c in &mut d.credits {
        c.customer = g.below(d.customers.len());
        c.kind = ["goodwill", "prepaid"][g.below(2)];
        c.amount = g.range(500, 60_000);
        c.open = !g.odds(4);
    }
}
/// Whole customers cancelled, stopped, exempt or small, each with open credits.
fn restate(g: &mut Draw, d: &mut Data) {
    let n = d.customers.len();
    for o in &mut d.orders {
        o.exempt = g.odds(4);
        o.status = ["live", "live", "stopped", "cancelled"][g.below(4)];
        match o.customer {
            1 => o.status = "cancelled",
            2 => o.status = "stopped",
            3 => (o.copies, o.sheets, o.status) = (g.range(1, 40), 1, "live"),
            4 => (o.exempt, o.status) = (true, "live"),
            _ => (),
        }
    }
    for (i, c) in d.credits.iter_mut().enumerate() {
        c.customer = 1 + i % (n - 1);
        c.kind = ["goodwill", "prepaid"][i / (n - 1) % 2];
        (c.open, c.amount) = (true, g.range(300, 9_000));
    }
}
/// Rounding ties and the exact limits of every rule, on the first orders and prices.
fn edges(r: &Rules, d: &mut Data) {
    let p = &mut d.prices[0];
    (p.price, p.per, p.counts) = (1250, 1000, true);
    d.prices[1].counts = true;
    let first = d.bands.first().map_or(6000, |b| b[0]);
    if let Some(b) = d.bands.first_mut() {
        (b[1], b[2]) = (150, 250);
    }
    let (waive, small) = (r.waive.unwrap_or(2000), r.small.unwrap_or(1000));
    let sizes = [
        first + 10,
        first,
        1002,
        waive,
        waive - 1,
        small,
        small - 1,
        1006,
    ];
    for o in &mut d.orders {
        o.customer = if o.customer < 2 { 2 } else { o.customer };
    }
    let n = d.orders.len();
    for (i, size) in sizes.into_iter().enumerate().take(n) {
        let o = &mut d.orders[i];
        (o.job, o.copies, o.sheets) = (i % 2, size, 1);
        (o.status, o.exempt) = ("live", false);
        o.customer = i.min(2);
    }
    for c in d.customers.iter_mut().take(3) {
        c.scheme = "standard";
    }
}

fn cases(r: &Rules, d: &Data, g: &mut Draw) -> Vec<Case> {
    let mut out = Vec::new();
    let mut plain = |data: Data| {
        out.push(Case {
            data,
            added: Vec::new(),
        });
    };
    plain(d.clone());
    let mut all = d.clone();
    reprice(g, &mut all);
    plain(all.clone());
    let mut one = d.clone();
    regroup(g, &mut one);
    plain(one);
    regroup(g, &mut all);
    retune(g, r, &mut all);
    plain(all.clone());
    if r.level == 3 {
        let mut one = d.clone();
        restate(g, &mut one);
        plain(one);
        regroup(g, &mut all);
        restate(g, &mut all);
        plain(all.clone());
    }
    let mut one = d.clone();
    edges(r, &mut one);
    plain(one);
    for (data, places) in [(d, &[2][..]), (d, &[0]), (&all, &[1, 2, 0, 2, 1])] {
        let added = places.iter().map(|place| {
            let mut o = g.order(r, data);
            o.id = format!("Q-{}", 9000 + g.below(900));
            (*place, o)
        });
        let added = added.collect();
        out.push(Case {
            data: data.clone(),
            added,
        });
    }
    out
}

// ---------------------------------------------------------------- checker

#[derive(Clone, Debug)]
pub struct QuotationWorkbook {
    seed: u64,
    manifest: Manifest,
    visible: Files,
    rules: Rules,
    data: Data,
    cases: Vec<Case>,
}

/// Where the tables of a delivery are, and which right row each of its rows stands for.
struct Places {
    sheets: Vec<usize>,
    rows: Vec<Vec<usize>>,
    exact: bool,
}

impl QuotationWorkbook {
    pub fn new(level: u8, seed: u64) -> Result<Self> {
        ensure!((1..=3).contains(&level), "D2 level must be 1, 2, or 3");
        let (rules, data, packet, mut draw) = generate(level, seed);
        let cases = cases(&rules, &data, &mut draw);
        let visible = rules.files(&data, &packet);
        let manifest = Manifest {
            v: 1,
            edition: catalog::EDITION.into(),
            panel: Panel::Public,
            batch: "d2".into(),
            seed_commit: digest(format!("roomia-modeltest:d2:v1:{level}:{seed}").as_bytes()),
            problem: PROBLEM_ID.into(),
            cluster: CLUSTERS[rules.cluster].into(),
            category: Category::Analyze,
            family: Family::Data,
            level,
            skilled_minutes: [15, 50, 150][level as usize - 1],
            generator: "d2-quotation-workbook-gen@1".into(),
            checker: "d2-quotation-workbook-check@1".into(),
            input_sha256: input_hash(&visible)?,
            runtime: None,
            entry: None,
            // Claims are read separately, so a malformed record cannot prevent collection.
            write: vec![WORKBOOK.into()],
            limits: Limits {
                wall_ms: 5000,
                cpu_ms: 2000,
                memory_mib: 64,
                pids: 1,
                output_bytes: MAX_OUTPUT_BYTES,
            },
            essential: rules.outcomes(),
            optional: vec![],
        };
        manifest.validate()?;
        Ok(Self {
            seed,
            manifest,
            visible,
            rules,
            data,
            cases,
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
    /// Number of full recalculations of one delivery.
    pub fn case_count(&self) -> usize {
        self.cases.len()
    }
    pub fn grade_workspace(&self, root: &Path, run: Run) -> Result<Bundle> {
        grade(self, root, run, read_claims(root))
    }

    /// None when the orders cannot be found, so that nothing can be recalculated.
    fn places(&self, book: &mut Book) -> Option<Places> {
        let mut out = Places {
            sheets: Vec::new(),
            rows: Vec::new(),
            exact: true,
        };
        for &t in self.rules.tables() {
            let sheet = book.require(TABLES[t]);
            let truth = self.rules.cells(&self.data, t);
            let count = if t == 0 {
                let end = Val::text("END");
                let row = (2..=MAX_ROW)
                    .find(|r| book.plain(sheet, *r, 1).is_some_and(|v| v.same(&end)))?;
                (row - 2) as usize
            } else {
                truth.len()
            };
            let holds = |row: usize, col: usize, want: &str| {
                book.plain(sheet, row as i32 + 2, col as i32 + 1)
                    .is_some_and(|v| v.same(&Val::content(want)))
            };
            // Rows are known by their first cell. Bands have a fixed order.
            let mut free: BTreeSet<usize> = (0..truth.len().max(count)).collect();
            let mut rows: Vec<Option<usize>> = (0..count)
                .map(|row| {
                    let found = free.iter().copied().find(|i| {
                        *i < truth.len() && (t != 2 || *i == row) && holds(row, 0, &truth[*i][0])
                    })?;
                    free.remove(&found);
                    Some(found)
                })
                .collect();
            out.exact &= count == truth.len()
                && rows.iter().enumerate().all(|(row, i)| {
                    i.is_some_and(|i| {
                        truth[i]
                            .iter()
                            .enumerate()
                            .all(|(col, want)| holds(row, col, want))
                    })
                });
            for row in &mut rows {
                if row.is_none() {
                    *row = free.pop_first();
                }
            }
            out.sheets.push(sheet);
            out.rows.push(rows.into_iter().flatten().collect());
        }
        (out.rows[0].len() >= MIN_ORDER_ROWS).then_some(out)
    }

    /// Which kinds of result are wrong in one recalculation.
    fn run(&self, book: &Book, places: &Places, case: &Case) -> [bool; 6] {
        let mut book = book.clone();
        let mut d = case.data.clone();
        d.orders = places.rows[0]
            .iter()
            .map(|i| case.data.orders[i % case.data.orders.len()].clone())
            .collect();
        for (place, order) in &case.added {
            let at = d.orders.len() * place / 2;
            book.insert_row(places.sheets[0], at as i32 + 2);
            d.orders.insert(at, order.clone());
        }
        for ((&t, &sheet), rows) in self
            .rules
            .tables()
            .iter()
            .zip(&places.sheets)
            .zip(&places.rows)
        {
            let cells = self.rules.cells(&d, t);
            // The orders are already in the order of the sheet.
            let sources = if t == 0 {
                (0..cells.len()).collect()
            } else {
                rows.clone()
            };
            for (row, source) in sources.into_iter().enumerate() {
                for (col, text) in cells[source].iter().enumerate() {
                    book.set(sheet, row as i32 + 2, col as i32 + 1, Val::content(text));
                }
            }
        }
        let Some(calc) = Calc::new(&book) else {
            return [true; 6];
        };
        let see = |sheet: usize, row: usize, col: usize| match calc
            .at(sheet, (row as i32 + 2, col as i32 + 1))
        {
            Ok(Val::Num(n)) => n.hundredths(),
            _ => None,
        };
        let r = &self.rules;
        let mut wrong = [false; 6];
        let mut check = |kind: usize, seen: Option<i64>, truth: i64, carried: Option<i64>| {
            wrong[kind] |= seen.is_none() || (seen != Some(truth) && seen != carried);
        };
        let amount = r.inputs(0).len();
        let lines: Vec<_> = (0..d.orders.len())
            .map(|i| see(places.sheets[0], i, amount))
            .collect();
        for (line, o) in lines.iter().zip(&d.orders) {
            check(LINES, *line, r.charge(&d, o)[0], None);
        }
        let position = |t: usize| r.tables().iter().position(|x| *x == t).unwrap_or(0);
        let people = position(3);
        let offset = r.inputs(3).len();
        let mut truths = vec![0; r.results().len()];
        let mut sums = vec![Some(0); r.results().len()];
        for (row, &k) in places.rows[people].iter().enumerate() {
            let truth = r.customer(&d, k);
            let seen: Vec<_> = (0..truth.len())
                .map(|c| see(places.sheets[people], row, offset + c))
                .collect();
            let mine = d.orders.iter().zip(&lines).filter(|(o, _)| o.customer == k);
            let list = mine.map(|(_, line)| *line).sum();
            for (c, (_, kind)) in r.results().iter().enumerate() {
                check(*kind, seen[c], truth[c], r.carried(&d, k, c, list, &seen));
                truths[c] += truth[c];
                sums[c] = sums[c].and_then(|sum: i64| Some(sum + seen[c]?));
            }
        }
        let summary = book.sheet("Summary");
        let open: i64 = d.credits.iter().filter(|c| c.open).map(|c| c.amount).sum();
        let live = d.orders.iter().filter(|o| o.status == "live").count();
        for (row, (label, c)) in r.summary().iter().enumerate() {
            let (truth, carried) = match *label {
                "Orders" | "Live orders" => (100 * live as i64, sums[*c].filter(|_| r.level == 1)),
                "Credit left" => (open - truths[*c], sums[*c].map(|used| open - used)),
                _ => (truths[*c], sums[*c]),
            };
            check(
                SUMMARY,
                summary.and_then(|s| see(s, row, 1)),
                truth,
                carried,
            );
        }
        wrong
    }

    /// The outcomes that pass.
    fn passed(&self, bytes: Option<&[u8]>) -> BTreeSet<&'static str> {
        let mut passed = BTreeSet::new();
        let Some(mut book) = bytes.and_then(Book::parse) else {
            return passed;
        };
        let Some(places) = self.places(&mut book) else {
            return passed;
        };
        if places.exact {
            passed.insert("inputs");
        }
        let (mut wrong, mut moved) = ([false; 6], [false; 6]);
        for case in &self.cases {
            let found = self.run(&book, &places, case);
            let into = if case.added.is_empty() {
                &mut wrong
            } else {
                &mut moved
            };
            into.iter_mut().zip(found).for_each(|(a, b)| *a |= b);
        }
        let right =
            |i: &usize| !wrong[*i] && self.manifest.essential.iter().any(|id| id == KINDS[*i]);
        let kept: Vec<usize> = (0..KINDS.len()).filter(right).collect();
        if !kept.is_empty() && kept.iter().all(|i| !moved[*i]) {
            passed.insert("added_orders");
        }
        passed.extend(kept.iter().map(|i| KINDS[*i]));
        passed
    }
}

impl Problem for QuotationWorkbook {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
    fn visible_files(&self) -> Files {
        self.visible.clone()
    }
    fn check(&self, session: &mut Session<'_>) -> Result<Outcomes> {
        let passed = self.passed(session.file(WORKBOOK));
        let verdict = |id: &String| {
            if passed.contains(id.as_str()) {
                Verdict::Pass
            } else {
                Verdict::Fail
            }
        };
        Ok(self
            .essential()
            .iter()
            .map(|id| (id.clone(), verdict(id)))
            .collect())
    }
}
