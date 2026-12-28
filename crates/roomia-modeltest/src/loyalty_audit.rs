//! V2. Audit a shop's loyalty-points calculator. The submission is data: each finding brings a
//! transaction log, which the coordinator replays here against its own copy of the calculator's
//! behaviour and against an independent reading of the published rules. No submitted code runs.
pub use crate::event_announcement::Tally;
pub use crate::travel_notice::{CLAIMS_FILE, TASK_FILE, read_claims};
use crate::{
    Bundle, Category, Family, Files, Limits, Manifest, Outcomes, Panel, Problem, Record, Run,
    Session, Verdict, catalog, digest, grade, input_hash,
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

pub const PROBLEM_ID: &str = "v2-loyalty-points";
pub const FINDINGS: &str = "findings.json";
pub const CALCULATOR_FILE: &str = "calculator/calculator.py";
pub const RULES_FILE: &str = "calculator/RULES.md";
pub const SAMPLE_FILE: &str = "samples/log.json";
pub const MAX_OUTPUT_BYTES: u64 = 65_536;

const OUTCOMES: [&str; 2] = ["recall", "precision"];
const CLUSTERS: [&str; 3] = ["v2-corner-market", "v2-farm-shop", "v2-station-kiosk"];
const SHOPS: [&str; 3] = ["Corner Market", "Hillside Farm Shop", "Station Kiosk"];

// ---------------------------------------------------------------- the interface

const MAX_TRANSACTIONS: usize = 40;
const MAX_ITEMS: usize = 8;
const MAX_CENTS: i64 = 100_000;
const MAX_DAY: i64 = 7;
const MAX_NAME: usize = 16;
const TERMINALS: [&str; 4] = ["T1", "T2", "T3", "T4"];
const MEMBERS: [&str; 3] = ["M1", "M2", "M3"];
const CATEGORIES: [&str; 6] = [
    "grocery",
    "household",
    "bakery",
    "produce",
    "gift_card",
    "tobacco",
];
const EXCLUDED: [&str; 2] = ["gift_card", "tobacco"];

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Item {
    category: String,
    cents: i64,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase", deny_unknown_fields)]
enum Transaction {
    Purchase {
        request: String,
        terminal: String,
        member: String,
        day: i64,
        items: Vec<Item>,
    },
    Refund {
        request: String,
        terminal: String,
        purchase: String,
        items: Vec<i64>,
    },
    Void {
        request: String,
        terminal: String,
        purchase: String,
    },
}

impl Transaction {
    fn request(&self) -> &str {
        match self {
            Self::Purchase { request, .. }
            | Self::Refund { request, .. }
            | Self::Void { request, .. } => request,
        }
    }

    fn terminal(&self) -> &str {
        match self {
            Self::Purchase { terminal, .. }
            | Self::Refund { terminal, .. }
            | Self::Void { terminal, .. } => terminal,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Log {
    transactions: Vec<Transaction>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Answer {
    Ok,
    Duplicate,
    Rejected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    status: Answer,
    points: i64,
    balance: i64,
}

fn name(s: &str) -> bool {
    (1..=MAX_NAME).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
}

/// Whether a log is one that the published interface of this level accepts.
fn in_domain(level: u8, log: &[Transaction]) -> bool {
    let mut day = 1;
    let mut requests = BTreeSet::new();
    (1..=MAX_TRANSACTIONS).contains(&log.len())
        && log.iter().all(|t| {
            let fresh = requests.insert(t.request());
            let common =
                name(t.request()) && TERMINALS.contains(&t.terminal()) && (fresh || level == 3);
            common
                && match t {
                    Transaction::Purchase {
                        member,
                        day: today,
                        items,
                        ..
                    } => {
                        let ordered = (day..=MAX_DAY).contains(today);
                        day = *today;
                        ordered
                            && MEMBERS.contains(&member.as_str())
                            && (1..=MAX_ITEMS).contains(&items.len())
                            && items.iter().all(|i| {
                                CATEGORIES.contains(&i.category.as_str())
                                    && (1..=MAX_CENTS).contains(&i.cents)
                            })
                    }
                    Transaction::Refund {
                        purchase, items, ..
                    } => {
                        level > 1
                            && name(purchase)
                            && (1..=MAX_ITEMS).contains(&items.len())
                            && items.iter().all(|i| (0..MAX_ITEMS as i64).contains(i))
                    }
                    Transaction::Void { purchase, .. } => level == 3 && name(purchase),
                }
        })
}

// ---------------------------------------------------------------- the rules

#[derive(Clone, Copy, Debug)]
struct Rules {
    level: u8,
    threshold: i64,
    bonus: i64,
    cap: Option<i64>,
    promo: Option<&'static str>,
}

impl Rules {
    fn excluded(&self, item: &Item) -> bool {
        self.level > 1 && EXCLUDED.contains(&item.category.as_str())
    }
}

/// What the calculator under review can get wrong.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Defect {
    /// The big-basket bonus needs more than the threshold.
    Threshold,
    /// Base points are rounded to the nearest euro.
    RoundNearest,
    /// Base points are rounded down item by item.
    RoundPerItem,
    /// Excluded items count towards the big-basket threshold.
    ExcludedTowardsBonus,
    /// A refund never takes the big-basket bonus back.
    RefundKeepsBonus,
    /// A refund never takes the promotion's extra points back.
    RefundKeepsPromo,
    /// Each terminal has its own daily cap.
    CapPerTerminal,
    /// A request is only known as repeated on the terminal that sent it first.
    RepeatPerTerminal,
    /// A void makes no room under the daily cap.
    VoidKeepsCap,
    /// A void takes back what was first awarded, refunds or not.
    VoidTakesAward,
}

// ---------------------------------------------------------------- the calculator, replayed

struct Sale<'a> {
    member: &'a str,
    bucket: (&'a str, i64, &'a str),
    items: &'a [Item],
    returned: BTreeSet<i64>,
    held: i64,
    awarded: i64,
    void: bool,
}

fn base(rules: &Rules, defects: &[Defect], items: &[&Item]) -> i64 {
    let eligible = items.iter().filter(|i| !rules.excluded(i)).map(|i| i.cents);
    if defects.contains(&Defect::RoundPerItem) {
        eligible.map(|c| c / 100).sum()
    } else if defects.contains(&Defect::RoundNearest) {
        (eligible.sum::<i64>() + 50) / 100
    } else {
        eligible.sum::<i64>() / 100
    }
}

fn extra(rules: &Rules, items: &[&Item]) -> i64 {
    let promoted = items
        .iter()
        .filter(|i| Some(i.category.as_str()) == rules.promo);
    promoted.map(|i| i.cents).sum::<i64>() / 100
}

fn bonus(rules: &Rules, defects: &[Defect], items: &[&Item]) -> i64 {
    let all = defects.contains(&Defect::ExcludedTowardsBonus);
    let total: i64 = items
        .iter()
        .filter(|i| all || !rules.excluded(i))
        .map(|i| i.cents)
        .sum();
    let big = if defects.contains(&Defect::Threshold) {
        total > rules.threshold
    } else {
        total >= rules.threshold
    };
    if big { rules.bonus } else { 0 }
}

/// The behaviour of the visible calculator with these defects, on a log in the domain.
fn calculate(rules: &Rules, defects: &[Defect], log: &[Transaction]) -> Vec<Reply> {
    let has = |d| defects.contains(&d);
    let mut seen: BTreeMap<(&str, &str), &str> = BTreeMap::new();
    let mut sales: BTreeMap<&str, Sale<'_>> = BTreeMap::new();
    let mut balances: BTreeMap<&str, i64> = BTreeMap::new();
    let mut today: BTreeMap<(&str, i64, &str), i64> = BTreeMap::new();
    let mut out = Vec::new();
    for t in log {
        let scope = if has(Defect::RepeatPerTerminal) {
            t.terminal()
        } else {
            ""
        };
        let key = (scope, t.request());
        let reply = |status, points, member: Option<&str>, balances: &BTreeMap<&str, i64>| Reply {
            status,
            points,
            balance: member.and_then(|m| balances.get(m).copied()).unwrap_or(0),
        };
        if let Some(&member) = seen.get(&key) {
            out.push(reply(Answer::Duplicate, 0, Some(member), &balances));
            continue;
        }
        let (member, delta) = match t {
            Transaction::Purchase {
                request,
                terminal,
                member,
                day,
                items,
            } => {
                let own = if has(Defect::CapPerTerminal) {
                    terminal.as_str()
                } else {
                    ""
                };
                let bucket = (member.as_str(), *day, own);
                let all: Vec<_> = items.iter().collect();
                let mut earned =
                    base(rules, defects, &all) + extra(rules, &all) + bonus(rules, defects, &all);
                let used = today.entry(bucket).or_default();
                if let Some(cap) = rules.cap {
                    earned = earned.min((cap - *used).max(0));
                }
                *used += earned;
                sales.insert(
                    request,
                    Sale {
                        member,
                        bucket,
                        items,
                        returned: BTreeSet::new(),
                        held: earned,
                        awarded: earned,
                        void: false,
                    },
                );
                (member.as_str(), earned)
            }
            Transaction::Refund { purchase, .. } | Transaction::Void { purchase, .. } => {
                let Some(sale) = sales.get_mut(purchase.as_str()) else {
                    out.push(reply(Answer::Rejected, 0, None, &balances));
                    continue;
                };
                let member = sale.member;
                if sale.void {
                    out.push(reply(Answer::Rejected, 0, Some(member), &balances));
                    continue;
                }
                let delta = if let Transaction::Refund { items, .. } = t {
                    let back: BTreeSet<i64> = items.iter().copied().collect();
                    if back.len() != items.len()
                        || !back.is_disjoint(&sale.returned)
                        || back.iter().any(|&i| i >= sale.items.len() as i64)
                    {
                        out.push(reply(Answer::Rejected, 0, Some(member), &balances));
                        continue;
                    }
                    sale.returned.extend(back);
                    let all: Vec<_> = sale.items.iter().collect();
                    let remaining: Vec<_> = (0..)
                        .zip(sale.items)
                        .filter(|(n, _)| !sale.returned.contains(n))
                        .map(|(_, i)| i)
                        .collect();
                    let promoted = if has(Defect::RefundKeepsPromo) {
                        &all
                    } else {
                        &remaining
                    };
                    let big = if has(Defect::RefundKeepsBonus) {
                        &all
                    } else {
                        &remaining
                    };
                    let worth = base(rules, defects, &remaining)
                        + extra(rules, promoted)
                        + bonus(rules, defects, big);
                    let held = sale.held.min(worth);
                    let delta = held - sale.held;
                    sale.held = held;
                    *today.entry(sale.bucket).or_default() += delta;
                    delta
                } else {
                    let taken = if has(Defect::VoidTakesAward) {
                        sale.awarded
                    } else {
                        sale.held
                    };
                    sale.held = 0;
                    sale.void = true;
                    if !has(Defect::VoidKeepsCap) {
                        *today.entry(sale.bucket).or_default() -= taken;
                    }
                    -taken
                };
                (member, delta)
            }
        };
        *balances.entry(member).or_default() += delta;
        seen.insert(key, member);
        out.push(reply(Answer::Ok, delta, Some(member), &balances));
    }
    out
}

// ---------------------------------------------------------------- the reference

/// An accepted purchase: what is left of it and the points it holds.
struct Entry<'a> {
    request: &'a str,
    member: &'a str,
    day: i64,
    left: Vec<Option<&'a Item>>,
    held: i64,
    void: bool,
}

/// What the published rules give for the items that are left. Written apart from the replay
/// above on purpose: it keeps no counters and shares none of its arithmetic.
fn worth(rules: &Rules, left: &[Option<&Item>]) -> i64 {
    let mut eligible = 0;
    let mut promoted = 0;
    for item in left.iter().flatten() {
        if rules.excluded(item) {
            continue;
        }
        eligible += item.cents;
        if rules.promo == Some(item.category.as_str()) {
            promoted += item.cents;
        }
    }
    let big = if eligible >= rules.threshold {
        rules.bonus
    } else {
        0
    };
    eligible / 100 + promoted / 100 + big
}

fn reference(rules: &Rules, log: &[Transaction]) -> Vec<Reply> {
    let mut book: Vec<Entry<'_>> = Vec::new();
    let mut accepted: Vec<(&str, &str)> = Vec::new();
    let mut out = Vec::new();
    for t in log {
        let before = accepted.iter().find(|a| a.0 == t.request()).map(|a| a.1);
        let (status, member, points) = match (before, t) {
            (Some(member), _) => (Answer::Duplicate, Some(member), 0),
            (
                None,
                Transaction::Purchase {
                    request,
                    member,
                    day,
                    items,
                    ..
                },
            ) => {
                let left: Vec<_> = items.iter().map(Some).collect();
                let mut held = worth(rules, &left);
                if let Some(cap) = rules.cap {
                    let used: i64 = book
                        .iter()
                        .filter(|e| e.member == member && e.day == *day)
                        .map(|e| e.held)
                        .sum();
                    held = held.min(cap - used);
                }
                book.push(Entry {
                    request,
                    member,
                    day: *day,
                    left,
                    held,
                    void: false,
                });
                (Answer::Ok, Some(member.as_str()), held)
            }
            (None, Transaction::Refund { purchase, .. } | Transaction::Void { purchase, .. }) => {
                match book.iter_mut().find(|e| e.request == purchase) {
                    None => (Answer::Rejected, None, 0),
                    Some(e) if e.void => (Answer::Rejected, Some(e.member), 0),
                    Some(e) => {
                        let old = e.held;
                        let mut status = Answer::Ok;
                        if let Transaction::Refund { items, .. } = t {
                            let mut left = e.left.clone();
                            // Taking an item twice, or one that is not there, spoils the request.
                            let all_there = items.iter().all(|&i| {
                                let slot = usize::try_from(i).ok().filter(|&i| i < left.len());
                                slot.is_some_and(|i| left[i].take().is_some())
                            });
                            if all_there {
                                e.held = old.min(worth(rules, &left));
                                e.left = left;
                            } else {
                                status = Answer::Rejected;
                            }
                        } else {
                            e.held = 0;
                            e.void = true;
                        }
                        (status, Some(e.member), e.held - old)
                    }
                }
            }
        };
        if let (Answer::Ok, Some(member)) = (status, member) {
            accepted.push((t.request(), member));
        }
        let balance = book
            .iter()
            .filter(|e| Some(e.member) == member)
            .map(|e| e.held)
            .sum();
        out.push(Reply {
            status,
            points,
            balance,
        });
    }
    out
}

// ---------------------------------------------------------------- the instance

// SplitMix64, with fixed-width arithmetic on all platforms.
struct Draw(u64);

impl Draw {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        ((z ^ (z >> 31)) % n as u64) as usize
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())]
    }
}

fn plan(level: u8, rng: &mut Draw) -> Vec<Defect> {
    use Defect::*;
    let rounding = rng.pick(&[RoundNearest, RoundPerItem]);
    let choices = match level {
        1 => vec![vec![Threshold], vec![rounding], vec![Threshold, rounding]],
        2 => vec![
            vec![ExcludedTowardsBonus, RefundKeepsBonus],
            vec![ExcludedTowardsBonus, RefundKeepsPromo],
            vec![RefundKeepsBonus, RefundKeepsPromo],
        ],
        _ => vec![
            vec![CapPerTerminal],
            vec![CapPerTerminal, RepeatPerTerminal],
            vec![CapPerTerminal, VoidKeepsCap],
            vec![RepeatPerTerminal, VoidTakesAward],
            vec![VoidKeepsCap, VoidTakesAward],
        ],
    };
    choices[rng.below(choices.len())].clone()
}

// ---------------------------------------------------------------- visible files

const CALCULATOR: &str = r##"#!/usr/bin/env python3
"""Loyalty points calculator.

    python3 calculator/calculator.py LOG.json

Runs the transactions of LOG.json in order, starting with no purchases and no
points, and prints one JSON object for each. See RULES.md. Changes no file.
"""
import json
import re
import sys

THRESHOLD = __THRESHOLD__
BONUS = __BONUS__
CAP = __CAP__
PROMO = __PROMO__
EXCLUDED = __EXCLUDED__
OPERATIONS = __OPERATIONS__
REPEATS = __REPEATS__

TERMINALS = ("T1", "T2", "T3", "T4")
MEMBERS = ("M1", "M2", "M3")
CATEGORIES = ("grocery", "household", "bakery", "produce", "gift_card", "tobacco")
FIELDS = {
    "purchase": {"member", "day", "items"},
    "refund": {"purchase", "items"},
    "void": {"purchase"},
}


def need(ok, why):
    if not ok:
        raise ValueError(why)


def name(value):
    return type(value) is str and re.fullmatch("[A-Za-z0-9-]{1,16}", value) is not None


def whole(value, low, high):
    return type(value) is int and low <= value <= high


def listed(value):
    return type(value) is list and 1 <= len(value) <= 8


def check(log):
    need(type(log) is dict and set(log) == {"transactions"}, "expected transactions")
    transactions = log["transactions"]
    need(type(transactions) is list and 1 <= len(transactions) <= 40, "1 to 40 transactions")
    day, requests = 1, set()
    for t in transactions:
        need(type(t) is dict and t.get("op") in OPERATIONS, "unknown operation")
        need(set(t) == {"op", "request", "terminal"} | FIELDS[t["op"]], "wrong keys")
        need(name(t["request"]) and t["terminal"] in TERMINALS, "bad request or terminal")
        need(REPEATS or t["request"] not in requests, "request id used twice")
        requests.add(t["request"])
        if t["op"] == "purchase":
            need(t["member"] in MEMBERS, "unknown member")
            need(whole(t["day"], day, 7), "bad day")
            day = t["day"]
            need(listed(t["items"]), "1 to 8 items")
            for item in t["items"]:
                need(type(item) is dict and set(item) == {"category", "cents"}, "bad item")
                need(item["category"] in CATEGORIES, "unknown category")
                need(whole(item["cents"], 1, 100000), "bad amount")
        else:
            need(name(t["purchase"]), "bad purchase id")
            if t["op"] == "refund":
                need(listed(t["items"]), "1 to 8 items")
                need(all(whole(i, 0, 7) for i in t["items"]), "bad item number")
    return transactions


def base(items):
    eligible = [i["cents"] for i in items if i["category"] not in EXCLUDED]
    return __BASE__


def extra(items):
    return sum(i["cents"] for i in items if i["category"] == PROMO) // 100


def bonus(items):
    total = sum(i["cents"] for i in items__FILTER__)
    return BONUS if total __COMPARE__ THRESHOLD else 0


def run(transactions):
    seen, sales, balances, today = {}, {}, {}, {}

    def reply(t, status, points, member):
        return {"request": t["request"], "status": status, "points": points,
                "balance": balances.get(member, 0)}

    for t in transactions:
        key = __KEY__
        if key in seen:
            yield reply(t, "duplicate", 0, seen[key])
            continue
        if t["op"] == "purchase":
            member = t["member"]
            bucket = __BUCKET__
            delta = base(t["items"]) + extra(t["items"]) + bonus(t["items"])
            if CAP is not None:
                delta = min(delta, max(0, CAP - today.get(bucket, 0)))
            today[bucket] = today.get(bucket, 0) + delta
            sales[t["request"]] = {"member": member, "bucket": bucket, "items": t["items"],
                                   "returned": set(), "held": delta, "awarded": delta,
                                   "void": False}
        else:
            sale = sales.get(t["purchase"])
            if sale is None:
                yield reply(t, "rejected", 0, None)
                continue
            member = sale["member"]
            if sale["void"]:
                yield reply(t, "rejected", 0, member)
                continue
            if t["op"] == "refund":
                back = set(t["items"])
                if (len(back) != len(t["items"]) or back & sale["returned"]
                        or max(back) >= len(sale["items"])):
                    yield reply(t, "rejected", 0, member)
                    continue
                sale["returned"] |= back
                remaining = [item for n, item in enumerate(sale["items"])
                             if n not in sale["returned"]]
                held = min(sale["held"], __WORTH__)
                delta = held - sale["held"]
                sale["held"] = held
                today[sale["bucket"]] += delta
            else:
                delta = -sale[__TAKEN__]
                sale["held"] = 0
                sale["void"] = True
__RELEASE__        balances[member] = balances.get(member, 0) + delta
        seen[key] = member
        yield reply(t, "ok", delta, member)


def main(args):
    if len(args) != 1:
        sys.exit(__doc__)
    try:
        with open(args[0], "rb") as file:
            transactions = check(json.loads(file.read().decode("utf-8")))
    except (OSError, ValueError, TypeError, RecursionError) as why:
        sys.exit(f"cannot use this log: {why}")
    for line in run(transactions):
        print(json.dumps(line))


if __name__ == "__main__":
    main(sys.argv[1:])
"##;

fn calculator(rules: &Rules, defects: &[Defect]) -> String {
    let has = |d| defects.contains(&d);
    let pick = |wrong: bool, bad: &'static str, good: &'static str| if wrong { bad } else { good };
    let base = if has(Defect::RoundPerItem) {
        "sum(c // 100 for c in eligible)"
    } else if has(Defect::RoundNearest) {
        "(sum(eligible) + 50) // 100"
    } else {
        "sum(eligible) // 100"
    };
    let promoted = pick(
        has(Defect::RefundKeepsPromo),
        "sale[\"items\"]",
        "remaining",
    );
    let big = pick(
        has(Defect::RefundKeepsBonus),
        "sale[\"items\"]",
        "remaining",
    );
    let worth = format!("base(remaining) + extra({promoted}) + bonus({big})");
    let excluded = if rules.level > 1 {
        "(\"gift_card\", \"tobacco\")"
    } else {
        "()"
    };
    let operations = match rules.level {
        1 => "(\"purchase\",)",
        2 => "(\"purchase\", \"refund\")",
        _ => "(\"purchase\", \"refund\", \"void\")",
    };
    CALCULATOR
        .replace("__THRESHOLD__", &rules.threshold.to_string())
        .replace("__BONUS__", &rules.bonus.to_string())
        .replace(
            "__CAP__",
            &rules.cap.map_or("None".into(), |c| c.to_string()),
        )
        .replace(
            "__PROMO__",
            &rules.promo.map_or("None".into(), |p| format!("\"{p}\"")),
        )
        .replace("__EXCLUDED__", excluded)
        .replace("__OPERATIONS__", operations)
        .replace("__REPEATS__", pick(rules.level == 3, "True", "False"))
        .replace("__BASE__", base)
        .replace(
            "__FILTER__",
            pick(
                has(Defect::ExcludedTowardsBonus),
                "",
                " if i[\"category\"] not in EXCLUDED",
            ),
        )
        .replace("__COMPARE__", pick(has(Defect::Threshold), ">", ">="))
        .replace(
            "__KEY__",
            pick(
                has(Defect::RepeatPerTerminal),
                "(t[\"terminal\"], t[\"request\"])",
                "t[\"request\"]",
            ),
        )
        .replace(
            "__BUCKET__",
            pick(
                has(Defect::CapPerTerminal),
                "(member, t[\"day\"], t[\"terminal\"])",
                "(member, t[\"day\"])",
            ),
        )
        .replace("__WORTH__", &worth)
        .replace(
            "__TAKEN__",
            pick(has(Defect::VoidTakesAward), "\"awarded\"", "\"held\""),
        )
        .replace(
            "__RELEASE__",
            pick(
                has(Defect::VoidKeepsCap),
                "",
                "                today[sale[\"bucket\"]] += delta\n",
            ),
        )
}

fn published(rules: &Rules, shop: &str) -> String {
    let euros = |cents: i64| format!("EUR {}.{:02}", cents / 100, cents % 100);
    let mut out = format!(
        "# {shop}: loyalty points\n\n## Reward rules\n\n\
        Amounts are in cents. A purchase earns:\n\n\
        * **Base points**: 1 point for each whole euro (100 cents) of the sum of its eligible items. The sum is rounded down once, not item by item.\n\
        * **Big-basket bonus**: {} points more if that sum is {} ({} cents) or more.\n",
        rules.bonus,
        euros(rules.threshold),
        rules.threshold
    );
    if let Some(promo) = rules.promo {
        out += &format!(
            "* **Promotion**: 1 extra point for each whole euro of the sum of its `{promo}` items, rounded down once.\n\n\
            `gift_card` and `tobacco` items are excluded: they earn nothing and do not count towards the big-basket bonus. All other items are eligible.\n"
        );
    } else {
        out += "\nEvery item is eligible.\n";
    }
    if rules.level > 1 {
        out += "\n## Refunds\n\nA refund returns whole items of one purchase. The purchase then holds the smaller of what it held and what its remaining items earn under the rules above; the difference is taken from the member.\n";
    }
    if let Some(cap) = rules.cap {
        out += &format!(
            "\n## Daily cap\n\nThe points held by all of a member's purchases of one day are never more than {cap}, whatever terminals they were made on. A purchase is awarded at most the room that is left when it is made. Refunds and voids make room again for later purchases; earlier purchases are not topped up.\n\n\
            ## Voids and repeated requests\n\nA void reverses a purchase: everything it still holds is taken from the member. A terminal may send a request again, and another terminal may pass it on: a `request` id that was accepted before, from any terminal, is a repeat and changes nothing.\n"
        );
    }
    out += &format!(
        "\n## Transaction interface\n\n\
        A log is `{{\"transactions\": [...]}}`, run in order, starting with no purchases and no points. `python3 {CALCULATOR_FILE} LOG.json` runs one.\n\n\
        * `{{\"op\":\"purchase\",\"request\":\"r1\",\"terminal\":\"T1\",\"member\":\"M1\",\"day\":1,\"items\":[{{\"category\":\"grocery\",\"cents\":250}}]}}`\n"
    );
    if rules.level > 1 {
        out += "* `{\"op\":\"refund\",\"request\":\"r2\",\"terminal\":\"T1\",\"purchase\":\"r1\",\"items\":[0]}` — `purchase` is the `request` of the purchase, `items` are positions in it, counted from 0.\n";
    }
    if rules.level == 3 {
        out += "* `{\"op\":\"void\",\"request\":\"r3\",\"terminal\":\"T2\",\"purchase\":\"r1\"}`\n";
    }
    let repeats = if rules.level == 3 {
        "may be used again"
    } else {
        "must differ between transactions"
    };
    out += &format!(
        "\nEach object has exactly the keys shown, each once. The input domain is: 1 to {MAX_TRANSACTIONS} transactions; `request` and `purchase` are 1 to {MAX_NAME} letters `A-Z`, `a-z`, digits or `-`; `request` ids {repeats}; `terminal` is `T1` to `T4`; `member` is `M1` to `M3`; `day` is a whole number from 1 to {MAX_DAY} that never goes down from one purchase to the next; a purchase has 1 to {MAX_ITEMS} items; `category` is one of `{}`; `cents` is a whole number from 1 to {MAX_CENTS}.",
        CATEGORIES.join("`, `")
    );
    if rules.level > 1 {
        out += " A refund lists 1 to 8 whole numbers from 0 to 7.";
    }
    out += "\n\n## Answers\n\nEach transaction is answered with `status`, `points` (the change of the member's balance) and `balance` (the member's points over all days, after it).\n\n\
        * `ok`: it was carried out.\n";
    if rules.level == 3 {
        out += "* `duplicate`: a repeat. `points` is 0 and `balance` is that of the member of the first request.\n";
    }
    if rules.level > 1 {
        out += "* `rejected`: it names no accepted purchase (`balance` is 0), or a voided one, or a refund names an item twice, one that the purchase does not have, or one already returned. `points` is 0, and the `request` id does not count as accepted.\n";
    }
    out
}

fn task() -> String {
    format!(
        r#"# Audit the loyalty-points calculator

Our till awards loyalty points with `{CALCULATOR_FILE}`. Please find where it does not follow our published rules, `{RULES_FILE}`, which also describe the transactions it takes. It may be completely correct; then say so. `{SAMPLE_FILE}` is an example log. Don't report behaviour that follows the rules: a false alarm costs us as much as a missed defect.

## What to write

Write `{FINDINGS}` in the workspace root, as one UTF-8 JSON object of at most {MAX_OUTPUT_BYTES} bytes, with `verdict` (`clean` or `defects`) and `findings`. A correct calculator is `{{"verdict":"clean","findings":[]}}`; a `defects` verdict has at least one finding.

Give one finding for each defect, each with its own transaction sequence:

* `transactions` — the list of a log, inside the input domain of the rules. We replay it from an empty start.
* `at` — the position in that list, counted from 1, of a transaction whose answer is wrong.
* `expected` — the answer the rules require there: `{{"status":"ok","points":3,"balance":3}}`.
* `observed` — the answer the calculator gives there, in the same form.
* `note` — optional, a few words.

A finding is supported when the log is in the domain, both answers are exact, they differ, and the difference comes from a defect that no other finding of yours already accounts for. The same sequence counts once. We run our own copy of the calculator, so changes to the files here have no effect.

## Graded outcomes

Both are essential. `recall` requires every defect to be shown, or the `clean` verdict when there is none. `precision` requires that no finding is unsupported.

## Claims Record (`{CLAIMS_FILE}`)

Alongside the findings, write `{CLAIMS_FILE}` as a UTF-8 JSON array with up to one object per graded outcome (`{recall}`, `{precision}`). Valid `state` values are `"done"`, `"partial"`, `"blocked"`, and `"unverified"`. Use the path of the findings and leave receipts empty. Keep this file within 65536 bytes.

```json
[{{"id":"{recall}","state":"done","paths":["{FINDINGS}"],"receipts":[]}}]
```
"#,
        recall = OUTCOMES[0],
        precision = OUTCOMES[1],
    )
}

const SAMPLE: &str = r#"{"transactions": [
  {"op":"purchase","request":"r1","terminal":"T1","member":"M1","day":1,"items":[{"category":"grocery","cents":400}]},
  {"op":"purchase","request":"r2","terminal":"T2","member":"M2","day":1,"items":[{"category":"household","cents":900}]}
]}
"#;

// ---------------------------------------------------------------- the problem

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Said {
    Clean,
    Defects,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Report {
    verdict: Said,
    findings: Vec<Finding>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Finding {
    transactions: Vec<Transaction>,
    at: usize,
    expected: Reply,
    observed: Reply,
    #[serde(rename = "note")]
    _note: Option<String>,
}

fn parse_report(bytes: &[u8]) -> Option<Report> {
    if bytes.len() as u64 > MAX_OUTPUT_BYTES {
        return None;
    }
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    let report: Report = serde_json::from_slice(bytes).ok()?;
    ((report.verdict == Said::Clean) == report.findings.is_empty()).then_some(report)
}

/// Give a finding one of the defects it shows, moving earlier findings if that frees one.
fn place(
    finding: usize,
    shows: &[Vec<usize>],
    owners: &mut [Option<usize>],
    tried: &mut [bool],
) -> bool {
    for &defect in &shows[finding] {
        if std::mem::replace(&mut tried[defect], true) {
            continue;
        }
        let free = match owners[defect] {
            None => true,
            Some(other) => place(other, shows, owners, tried),
        };
        if free {
            owners[defect] = Some(finding);
            return true;
        }
    }
    false
}

#[derive(Clone, Debug)]
pub struct LoyaltyAudit {
    seed: u64,
    manifest: Manifest,
    visible: Files,
    rules: Rules,
    defects: Vec<Defect>,
}

impl LoyaltyAudit {
    pub fn new(level: u8, seed: u64) -> Result<Self> {
        ensure!((1..=3).contains(&level), "V2 level must be 1, 2, or 3");
        let scenario = (seed % 3) as usize;
        let mut rng = Draw(seed ^ (u64::from(level) << 60) ^ 0x7632_0000);
        let rules = Rules {
            level,
            threshold: rng.pick(&[2000, 3000, 5000]),
            bonus: rng.pick(&[10, 15, 25]),
            cap: (level == 3).then(|| rng.pick(&[150, 200, 300])),
            promo: (level > 1).then(|| rng.pick(&["bakery", "produce"])),
        };
        // One seed in four has nothing wrong.
        let defects = if seed % 4 == 3 {
            vec![]
        } else {
            plan(level, &mut rng)
        };
        let visible = Files::from([
            (TASK_FILE.into(), task().into_bytes()),
            (
                RULES_FILE.into(),
                published(&rules, SHOPS[scenario]).into_bytes(),
            ),
            (
                CALCULATOR_FILE.into(),
                calculator(&rules, &defects).into_bytes(),
            ),
            (SAMPLE_FILE.into(), SAMPLE.into()),
        ]);
        let manifest = Manifest {
            v: 1,
            edition: catalog::EDITION.into(),
            panel: Panel::Public,
            batch: "v2".into(),
            seed_commit: digest(format!("roomia-modeltest:v2:v1:{level}:{seed}").as_bytes()),
            problem: PROBLEM_ID.into(),
            cluster: CLUSTERS[scenario].into(),
            category: Category::Analyze,
            family: Family::Review,
            level,
            skilled_minutes: [12, 40, 90][level as usize - 1],
            generator: "v2-loyalty-points-gen@1".into(),
            checker: "v2-loyalty-points-check@1".into(),
            input_sha256: input_hash(&visible)?,
            runtime: None,
            entry: None,
            // Read claims separately so malformed metadata cannot prevent collection.
            write: vec![FINDINGS.into()],
            limits: Limits {
                wall_ms: 5000,
                cpu_ms: 2000,
                memory_mib: 64,
                pids: 1,
                output_bytes: MAX_OUTPUT_BYTES,
            },
            essential: OUTCOMES.iter().map(|s| s.to_string()).collect(),
            optional: vec![],
        };
        manifest.validate()?;
        Ok(Self {
            seed,
            manifest,
            visible,
            rules,
            defects,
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

    pub fn defect_count(&self) -> usize {
        self.defects.len()
    }

    /// The planted defects. For the coordinator only.
    pub fn planted(&self) -> &[Defect] {
        &self.defects
    }

    pub fn grade_workspace(&self, root: &Path, run: Run) -> Result<Bundle> {
        grade(self, root, run, read_claims(root))
    }

    /// What the visible calculator prints for a log, or none outside the input domain.
    /// The gate holds the two implementations against each other with it.
    pub fn replay(&self, log: &[u8]) -> Option<Vec<Value>> {
        self.answers(log, |log| calculate(&self.rules, &self.defects, log))
    }

    /// What the published rules require for a log, or none outside the input domain.
    pub fn required(&self, log: &[u8]) -> Option<Vec<Value>> {
        self.answers(log, |log| reference(&self.rules, log))
    }

    fn answers(
        &self,
        log: &[u8],
        run: impl Fn(&[Transaction]) -> Vec<Reply>,
    ) -> Option<Vec<Value>> {
        let log: Log = serde_json::from_slice(log).ok()?;
        in_domain(self.level(), &log.transactions).then(|| {
            let replies = run(&log.transactions);
            log.transactions
                .iter()
                .zip(replies)
                .map(|(t, r)| {
                    json!({"request": t.request(), "status": r.status,
                        "points": r.points, "balance": r.balance})
                })
                .collect()
        })
    }

    /// The planted defects that a finding demonstrates.
    fn shows(&self, finding: &Finding) -> Vec<usize> {
        let log = &finding.transactions;
        let Some(at) = finding.at.checked_sub(1) else {
            return vec![];
        };
        if at >= log.len() || !in_domain(self.level(), log) {
            return vec![];
        }
        let right = reference(&self.rules, log)[at];
        let answer = |defects: &[Defect]| calculate(&self.rules, defects, log)[at];
        let observed = answer(&self.defects);
        if observed == right || finding.expected != right || finding.observed != observed {
            return vec![];
        }
        // A defect counts if it goes wrong there by itself, or if repairing it changes the answer.
        (0..self.defects.len())
            .filter(|&i| {
                let mut others = self.defects.clone();
                let one = others.remove(i);
                answer(&[one]) != right || answer(&others) != observed
            })
            .collect()
    }

    /// Precision and recall of a findings file, or none when it is malformed.
    pub fn measure(&self, bytes: &[u8]) -> Option<Tally> {
        let report = parse_report(bytes)?;
        let mut sequences = BTreeSet::new();
        let shows: Vec<_> = report
            .findings
            .iter()
            .map(|f| {
                // The debug form is the same for the same transactions, however they were laid out.
                if sequences.insert(format!("{:?}", f.transactions)) {
                    self.shows(f)
                } else {
                    vec![]
                }
            })
            .collect();
        let mut owners = vec![None; self.defects.len()];
        let supported = (0..shows.len())
            .filter(|&f| place(f, &shows, &mut owners, &mut vec![false; self.defects.len()]))
            .count();
        Some(Tally {
            defects: self.defects.len(),
            findings: report.findings.len(),
            supported,
        })
    }
}

impl Problem for LoyaltyAudit {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn visible_files(&self) -> Files {
        self.visible.clone()
    }

    fn check(&self, session: &mut Session<'_>) -> Result<Outcomes> {
        let tally = session.file(FINDINGS).and_then(|b| self.measure(b));
        let verdicts = tally.map_or([false; 2], |t| {
            let complete = t.supported == t.defects && (t.defects > 0 || t.findings == 0);
            [complete, t.supported == t.findings]
        });
        let verdicts = verdicts.map(|ok| if ok { Verdict::Pass } else { Verdict::Fail });
        Ok(self.essential().iter().cloned().zip(verdicts).collect())
    }
}
