//! O2. Set up the rules of a shared mailbox for accounts payable. The delivery is a rule file. It
//! is data: the coordinator interprets it here, on messages the submission has never seen, and
//! compares what happens to each with its own reading of the finance department's policy.
use crate::travel_notice::{CLAIMS_FILE, TASK_FILE, read_claims};
use crate::{
    Bundle, Category, Family, Files, Limits, Manifest, Outcomes, Panel, Problem, Record, Run,
    Session, Verdict, catalog, digest, grade, input_hash,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::Path,
};

pub const PROBLEM_ID: &str = "o2-payable-mailbox";
pub const RULES_FILE: &str = "mailbox/rules.json";
pub const FORMAT_FILE: &str = "mailbox/FORMAT.md";
pub const SIMULATOR_FILE: &str = "mailbox/simulator.py";
pub const POLICY_FILE: &str = "policy/accounts-payable.md";
pub const SUPPLIERS_FILE: &str = "policy/suppliers.tsv";
pub const SAMPLES_FILE: &str = "samples/messages.json";
pub const OWNER: &str = "Finance";
pub const MAX_OUTPUT_BYTES: u64 = 1024 * 1024;

const CLUSTERS: [&str; 3] = [
    "o2-late-credits",
    "o2-away-approvers",
    "o2-renamed-suppliers",
];

// ---------------------------------------------------------------- the mailbox

const INBOX: &str = "Inbox";
const MAX_RULES: usize = 2000;
const MAX_CONDITIONS: usize = 10_000;
const MAX_VALUES: usize = 20_000;
const MAX_ACTIONS: usize = 5000;
const MAX_DEPTH: usize = 20;
const MAX_CHARS: usize = 200;
const MAX_NUMBER: i64 = 1_000_000_000;
const MAX_PLACEHOLDERS: usize = 4;
const MAX_SENT: usize = 20;
const MAX_ENTRIES: usize = 10_000;
/// Handlings of one incoming message, its returned copies included.
const MAX_STEPS: usize = 5;
const TEXT_FIELDS: [&str; 11] = [
    "id", "from", "to", "subject", "text", "document", "supplier", "number", "order", "refers",
    "decision",
];

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Message {
    id: String,
    from: String,
    to: String,
    subject: String,
    text: String,
    document: String,
    supplier: String,
    number: String,
    order: String,
    amount: i64,
    refers: String,
    decision: String,
    passed: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Trial {
    mailbox: String,
    away: Vec<String>,
    messages: Vec<Message>,
}

/// A message as conditions see it, in lower case.
struct View {
    text: [String; 11],
    amount: i64,
    passed: Vec<String>,
}
impl View {
    fn new(m: &Message) -> Self {
        let text = [
            &m.id,
            &m.from,
            &m.to,
            &m.subject,
            &m.text,
            &m.document,
            &m.supplier,
            &m.number,
            &m.order,
            &m.refers,
            &m.decision,
        ];
        Self {
            text: text.map(|s| s.to_ascii_lowercase()),
            amount: m.amount,
            passed: m.passed.iter().map(|s| s.to_ascii_lowercase()).collect(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Field {
    Text(usize),
    Amount,
    Passed,
}
fn field(name: &str) -> Result<Field> {
    Ok(match name {
        "amount" => Field::Amount,
        "passed" => Field::Passed,
        _ => Field::Text(
            TEXT_FIELDS
                .iter()
                .position(|f| *f == name)
                .context("unknown field")?,
        ),
    })
}

#[derive(Clone, Debug)]
enum Piece {
    Literal(String),
    Field(Field),
}
#[derive(Clone, Debug)]
struct Template(Vec<Piece>);
impl Template {
    fn parse(text: &str) -> Result<Self> {
        let mut pieces = Vec::new();
        let mut rest = text;
        let mut fields = 0;
        while let Some(at) = rest.find(['{', '}']) {
            ensure!(rest[at..].starts_with('{'), "a `}}` without `{{`");
            pieces.push(Piece::Literal(rest[..at].to_ascii_lowercase()));
            let (name, after) = rest[at + 1..]
                .split_once('}')
                .context("a `{` without `}`")?;
            let field = field(name)?;
            ensure!(!matches!(field, Field::Passed), "`passed` in a value");
            pieces.push(Piece::Field(field));
            fields += 1;
            rest = after;
        }
        ensure!(fields <= MAX_PLACEHOLDERS, "too many fields in a value");
        pieces.push(Piece::Literal(rest.to_ascii_lowercase()));
        Ok(Self(pieces))
    }
    fn render(&self, view: &View) -> String {
        let mut out = String::new();
        for piece in &self.0 {
            match piece {
                Piece::Literal(text) => out += text,
                Piece::Field(Field::Text(i)) => out += &view.text[*i],
                Piece::Field(_) => out += &view.amount.to_string(),
            }
        }
        out
    }
}

#[derive(Clone, Debug)]
enum Test {
    Is(String),
    In(BTreeSet<String>),
    Contains(String),
    Starts(String),
    Ends(String),
}
impl Test {
    fn holds(&self, text: &str) -> bool {
        match self {
            Self::Is(s) => text == s,
            Self::In(all) => all.contains(text),
            Self::Contains(s) => text.contains(s.as_str()),
            Self::Starts(s) => text.starts_with(s.as_str()),
            Self::Ends(s) => text.ends_with(s.as_str()),
        }
    }
}

#[derive(Clone, Debug)]
enum Condition {
    All(Vec<Condition>),
    Any(Vec<Condition>),
    Not(Box<Condition>),
    Text(usize, Test),
    Passed(Test),
    Above(i64),
    Has(String, Template),
}

type Registers = BTreeMap<String, BTreeSet<String>>;

impl Condition {
    fn holds(&self, view: &View, registers: &Registers) -> bool {
        match self {
            Self::All(parts) => parts.iter().all(|c| c.holds(view, registers)),
            Self::Any(parts) => parts.iter().any(|c| c.holds(view, registers)),
            Self::Not(part) => !part.holds(view, registers),
            Self::Text(i, test) => test.holds(&view.text[*i]),
            Self::Passed(test) => view.passed.iter().any(|a| test.holds(a)),
            Self::Above(limit) => view.amount > *limit,
            Self::Has(register, value) => registers
                .get(register)
                .is_some_and(|r| r.contains(&value.render(view))),
        }
    }
}

#[derive(Clone, Debug)]
enum Action {
    Move(String),
    Copy(String),
    Forward(String),
    Record(String, Template),
}

#[derive(Clone, Debug)]
struct Rule {
    name: String,
    owner: String,
    order: i64,
    when: Condition,
    actions: Vec<Action>,
    stop: bool,
    /// As written, to see whether it was changed.
    raw: Value,
}

fn object<'a>(value: &'a Value, keys: &[&str]) -> Result<&'a Map<String, Value>> {
    let map = value.as_object().context("expected an object")?;
    ensure!(
        map.len() == keys.len() && keys.iter().all(|k| map.contains_key(*k)),
        "expected exactly the keys {keys:?}"
    );
    Ok(map)
}
fn string(value: &Value) -> Result<&str> {
    let text = value.as_str().context("expected a string")?;
    ensure!(text.chars().count() <= MAX_CHARS, "string too long");
    Ok(text)
}
fn named(value: &Value) -> Result<&str> {
    let text = string(value)?;
    ensure!(!text.is_empty(), "empty name");
    Ok(text)
}
fn number(value: &Value) -> Result<i64> {
    let n = value.as_i64().context("expected an integer")?;
    ensure!((-MAX_NUMBER..=MAX_NUMBER).contains(&n), "number too large");
    Ok(n)
}

#[derive(Default)]
struct Reader {
    conditions: usize,
    values: usize,
    actions: usize,
}
impl Reader {
    fn condition(&mut self, value: &Value, depth: usize) -> Result<Condition> {
        ensure!(depth <= MAX_DEPTH, "conditions nested too deeply");
        self.conditions += 1;
        ensure!(self.conditions <= MAX_CONDITIONS, "too many conditions");
        let map = value.as_object().context("a condition is an object")?;
        if map.contains_key("field") {
            ensure!(map.len() == 2, "a field condition has one test");
            let field = field(string(&map["field"])?)?;
            let (name, operand) = map
                .iter()
                .find(|(k, _)| *k != "field")
                .context("a field condition has one test")?;
            if let Field::Amount = field {
                ensure!(name == "above", "`amount` only has `above`");
                return Ok(Condition::Above(number(operand)?));
            }
            let lower = |v: &Value| Ok::<_, anyhow::Error>(string(v)?.to_ascii_lowercase());
            let test = match name.as_str() {
                "is" => Test::Is(lower(operand)?),
                "contains" => Test::Contains(lower(operand)?),
                "starts" => Test::Starts(lower(operand)?),
                "ends" => Test::Ends(lower(operand)?),
                "in" => {
                    let all = operand.as_array().context("`in` takes a list")?;
                    self.values += all.len();
                    ensure!(self.values <= MAX_VALUES, "too many values");
                    Test::In(all.iter().map(lower).collect::<Result<_>>()?)
                }
                _ => bail!("unknown test"),
            };
            return Ok(match field {
                Field::Text(i) => Condition::Text(i, test),
                _ => Condition::Passed(test),
            });
        }
        if map.contains_key("register") {
            let map = object(value, &["register", "has"])?;
            return Ok(Condition::Has(
                named(&map["register"])?.into(),
                Template::parse(string(&map["has"])?)?,
            ));
        }
        ensure!(map.len() == 1, "unknown condition");
        let (name, inner) = map.iter().next().context("unknown condition")?;
        let mut parts = || {
            inner
                .as_array()
                .context("expected a list of conditions")?
                .iter()
                .map(|c| self.condition(c, depth + 1))
                .collect::<Result<Vec<_>>>()
        };
        Ok(match name.as_str() {
            "all" => Condition::All(parts()?),
            "any" => Condition::Any(parts()?),
            "not" => Condition::Not(Box::new(self.condition(inner, depth + 1)?)),
            _ => bail!("unknown condition"),
        })
    }

    fn action(&mut self, value: &Value) -> Result<Action> {
        self.actions += 1;
        ensure!(self.actions <= MAX_ACTIONS, "too many actions");
        let map = value.as_object().context("an action is an object")?;
        if map.contains_key("record") {
            let map = object(value, &["record", "value"])?;
            return Ok(Action::Record(
                named(&map["record"])?.into(),
                Template::parse(string(&map["value"])?)?,
            ));
        }
        ensure!(map.len() == 1, "unknown action");
        let (name, target) = map.iter().next().context("unknown action")?;
        let target = named(target)?.to_string();
        Ok(match name.as_str() {
            "move" => Action::Move(target),
            "copy" => Action::Copy(target),
            "forward" => Action::Forward(target.to_ascii_lowercase()),
            _ => bail!("unknown action"),
        })
    }

    fn rule(&mut self, value: &Value) -> Result<Rule> {
        let map = object(value, &["name", "owner", "order", "when", "do", "stop"])?;
        Ok(Rule {
            name: named(&map["name"])?.into(),
            owner: named(&map["owner"])?.into(),
            order: number(&map["order"])?,
            when: self.condition(&map["when"], 1)?,
            actions: map["do"]
                .as_array()
                .context("`do` is a list")?
                .iter()
                .map(|a| self.action(a))
                .collect::<Result<_>>()?,
            stop: map["stop"].as_bool().context("`stop` is true or false")?,
            raw: value.clone(),
        })
    }
}

/// Read an untrusted rule file. The rules come back in the order they are tried.
fn read_rules(bytes: &[u8]) -> Result<Vec<Rule>> {
    let value: Value = serde_json::from_slice(bytes)?;
    let list = object(&value, &["rules"])?["rules"]
        .as_array()
        .context("`rules` is a list")?;
    ensure!(list.len() <= MAX_RULES, "too many rules");
    let mut reader = Reader::default();
    let mut rules = list
        .iter()
        .enumerate()
        .map(|(i, r)| reader.rule(r).with_context(|| format!("rule {}", i + 1)))
        .collect::<Result<Vec<_>>>()?;
    let names: BTreeSet<_> = rules.iter().map(|r| &r.name).collect();
    let orders: BTreeSet<_> = rules.iter().map(|r| r.order).collect();
    ensure!(names.len() == rules.len(), "two rules with one name");
    ensure!(orders.len() == rules.len(), "two rules with one order");
    rules.sort_by_key(|r| r.order);
    Ok(rules)
}

/// What happened to one message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct Step {
    id: String,
    folder: String,
    copies: Vec<String>,
    forwards: Vec<String>,
    rules: Vec<String>,
}
impl Step {
    fn new(id: &str) -> Self {
        Self {
            id: id.into(),
            folder: INBOX.into(),
            copies: vec![],
            forwards: vec![],
            rules: vec![],
        }
    }
    /// The same number of copies and forwards to the same places, in any order.
    fn same_copies(&self, other: &Self) -> bool {
        sorted(&self.copies) == sorted(&other.copies)
    }
    fn same_forwards(&self, other: &Self) -> bool {
        sorted(&self.forwards) == sorted(&other.forwards)
    }
    fn same(&self, other: &Self) -> bool {
        self.folder == other.folder && self.same_copies(other) && self.same_forwards(other)
    }
}
fn sorted(all: &[String]) -> Vec<&String> {
    let mut all: Vec<_> = all.iter().collect();
    all.sort();
    all
}

/// Apply the rules to one message. Also tells whether a rule stopped it.
fn apply(rules: &[Rule], m: &Message, registers: &mut Registers) -> Result<(Step, bool)> {
    let view = View::new(m);
    let mut step = Step::new(&m.id);
    let mut records = Vec::new();
    let mut stopped = false;
    for rule in rules {
        if !rule.when.holds(&view, registers) {
            continue;
        }
        step.rules.push(rule.name.clone());
        for action in &rule.actions {
            match action {
                Action::Move(folder) => step.folder.clone_from(folder),
                Action::Copy(folder) => step.copies.push(folder.clone()),
                Action::Forward(to) => step.forwards.push(to.clone()),
                Action::Record(register, value) => records.push((register, value.render(&view))),
            }
            ensure!(
                step.copies.len() + step.forwards.len() <= MAX_SENT,
                "too many copies and forwards of one message"
            );
        }
        if rule.stop {
            stopped = true;
            break;
        }
    }
    for (register, value) in records {
        registers.entry(register.clone()).or_default().insert(value);
    }
    ensure!(
        registers.values().map(BTreeSet::len).sum::<usize>() <= MAX_ENTRIES,
        "too many register entries"
    );
    Ok((step, stopped))
}

/// An incoming message, followed by the copies of it that came back.
struct Chain<T> {
    steps: Vec<T>,
    looped: bool,
}

/// Feed the messages to `handle` one by one. What it forwards to somebody who is away comes back
/// before the next message.
fn deliver<T>(
    trial: &Trial,
    mut handle: impl FnMut(&Message) -> Result<T>,
    forwards: impl Fn(&T) -> &[String],
) -> Result<Vec<Chain<T>>> {
    let mut out = Vec::new();
    for first in &trial.messages {
        let mut waiting = VecDeque::from([first.clone()]);
        let mut chain = Chain {
            steps: vec![],
            looped: false,
        };
        let mut returned = 0;
        while let Some(m) = waiting.pop_front() {
            if chain.steps.len() == MAX_STEPS {
                chain.looped = true;
                break;
            }
            let step = handle(&m)?;
            for to in forwards(&step) {
                if !trial.away.contains(to) {
                    continue;
                }
                returned += 1;
                let mut copy = m.clone();
                copy.id = format!("{}/{returned}", first.id);
                copy.from.clone_from(to);
                copy.to.clone_from(&trial.mailbox);
                copy.subject = format!("Fwd: {}", m.subject);
                copy.passed.extend([trial.mailbox.clone(), to.clone()]);
                waiting.push_back(copy);
            }
            chain.steps.push(step);
        }
        out.push(chain);
    }
    Ok(out)
}

fn run_rules(rules: &[Rule], trial: &Trial) -> Result<Vec<Chain<Step>>> {
    let mut registers = Registers::new();
    deliver(
        trial,
        |m| Ok(apply(rules, m, &mut registers)?.0),
        |step| &step.forwards,
    )
}

/// The output of the visible simulator for a rule file and a message file, one value per line.
/// The gate holds the two implementations against each other with it.
pub fn simulate(rules: &[u8], messages: &[u8]) -> Result<Vec<Value>> {
    let rules = read_rules(rules)?;
    let trial: Trial = serde_json::from_slice(messages)?;
    let mut out = Vec::new();
    for (chain, first) in run_rules(&rules, &trial)?.iter().zip(&trial.messages) {
        for step in &chain.steps {
            out.push(serde_json::to_value(step)?);
        }
        if chain.looped {
            out.push(json!({"loop": first.id}));
        }
    }
    Ok(out)
}

const SIMULATOR: &str = r##"#!/usr/bin/env python3
"""Offline mailbox. Changes no file and sends nothing.

    python3 mailbox/simulator.py samples/messages.json [RULES]

RULES is mailbox/rules.json unless you name another file. Prints one JSON
object for each message that was handled, returned copies included. See
FORMAT.md.
"""
import json
import pathlib
import sys

TEXT = ("id", "from", "to", "subject", "text", "document", "supplier",
        "number", "order", "refers", "decision")
LOWER = {c: c + 32 for c in range(ord("A"), ord("Z") + 1)}
TESTS = {
    "is": lambda text, s: text == s,
    "in": lambda text, s: text in s,
    "contains": lambda text, s: s in text,
    "starts": lambda text, s: text.startswith(s),
    "ends": lambda text, s: text.endswith(s),
}


class Bad(Exception):
    pass


def need(ok, why):
    if not ok:
        raise Bad(why)


def fold(text):
    return text.translate(LOWER)


def keys(value, *names):
    need(type(value) is dict and set(value) == set(names),
         f"expected exactly the keys {names}")


def string(value):
    need(type(value) is str, "expected a string")
    need(len(value) <= 200, "string too long")
    return value


def named(value):
    need(string(value) != "", "empty name")
    return value


def number(value):
    need(type(value) is int, "expected an integer")
    need(abs(value) <= 1_000_000_000, "number too large")
    return value


def listing(value):
    need(type(value) is list, "expected a list")
    return value


class Reader:
    def __init__(self):
        self.conditions = self.values = self.actions = 0

    def template(self, text):
        rest, pieces = string(text), []
        while "{" in rest or "}" in rest:
            literal, brace, rest = rest.partition("{")
            need(brace and "}" not in literal, "a } without {")
            name, brace, rest = rest.partition("}")
            need(brace, "a { without }")
            need(name in TEXT or name == "amount", f"no field {name} for a value")
            pieces += [(False, fold(literal)), (True, name)]
        need(len(pieces) <= 8, "too many fields in a value")
        return pieces + [(False, fold(rest))]

    def condition(self, c, depth=1):
        need(depth <= 20, "conditions nested too deeply")
        self.conditions += 1
        need(self.conditions <= 10_000, "too many conditions")
        need(type(c) is dict, "a condition is an object")
        if "field" in c:
            need(len(c) == 2, "a field condition has one test")
            field = string(c["field"])
            need(field in TEXT or field in ("amount", "passed"), f"unknown field {field}")
            test = next(k for k in c if k != "field")
            if field == "amount":
                need(test == "above", "amount only has above")
                return ("above", number(c[test]))
            need(test in TESTS, f"unknown test {test}")
            if test == "in":
                self.values += len(listing(c[test]))
                need(self.values <= 20_000, "too many values")
                operand = {fold(string(v)) for v in c[test]}
            else:
                operand = fold(string(c[test]))
            return ("field", field, TESTS[test], operand)
        if "register" in c:
            keys(c, "register", "has")
            return ("has", named(c["register"]), self.template(c["has"]))
        need(len(c) == 1, "unknown condition")
        name, inner = next(iter(c.items()))
        need(name in ("all", "any", "not"), f"unknown condition {name}")
        if name == "not":
            return ("not", self.condition(inner, depth + 1))
        return (name, [self.condition(part, depth + 1) for part in listing(inner)])

    def action(self, a):
        self.actions += 1
        need(self.actions <= 5000, "too many actions")
        need(type(a) is dict, "an action is an object")
        if "record" in a:
            keys(a, "record", "value")
            return ("record", named(a["record"]), self.template(a["value"]))
        need(len(a) == 1, "unknown action")
        name, target = next(iter(a.items()))
        need(name in ("move", "copy", "forward"), f"unknown action {name}")
        return (name, fold(named(target)) if name == "forward" else named(target))

    def rule(self, r):
        keys(r, "name", "owner", "order", "when", "do", "stop")
        named(r["name"]), named(r["owner"]), number(r["order"])
        need(type(r["stop"]) is bool, "stop is true or false")
        return dict(r, when=self.condition(r["when"]),
                    do=[self.action(a) for a in listing(r["do"])])


def constant(text):
    raise ValueError(f"{text} is not JSON")


def load(path):
    text = pathlib.Path(path).read_bytes().decode("utf-8")
    return json.loads(text, parse_constant=constant)


def read_rules(path):
    value = load(path)
    keys(value, "rules")
    need(len(listing(value["rules"])) <= 2000, "too many rules")
    reader, rules = Reader(), []
    for at, rule in enumerate(value["rules"], 1):
        try:
            rules.append(reader.rule(rule))
        except Bad as why:
            raise Bad(f"rule {at}: {why}") from None
    need(len({r["name"] for r in rules}) == len(rules), "two rules with one name")
    need(len({r["order"] for r in rules}) == len(rules), "two rules with one order")
    return sorted(rules, key=lambda r: r["order"])


def render(template, view):
    return "".join(str(view[part]) if field else part for field, part in template)


def holds(c, view, registers):
    kind = c[0]
    if kind == "all":
        return all(holds(part, view, registers) for part in c[1])
    if kind == "any":
        return any(holds(part, view, registers) for part in c[1])
    if kind == "not":
        return not holds(c[1], view, registers)
    if kind == "above":
        return view["amount"] > c[1]
    if kind == "has":
        return render(c[2], view) in registers.get(c[1], ())
    _, field, test, operand = c
    texts = view["passed"] if field == "passed" else [view[field]]
    return any(test(text, operand) for text in texts)


def handle(rules, message, registers):
    view = {f: fold(message[f]) for f in TEXT}
    view["amount"] = message["amount"]
    view["passed"] = [fold(a) for a in message["passed"]]
    step = {"id": message["id"], "folder": "Inbox", "copies": [], "forwards": [], "rules": []}
    records = []
    for rule in rules:
        if not holds(rule["when"], view, registers):
            continue
        step["rules"].append(rule["name"])
        for name, target, *value in rule["do"]:
            if name == "move":
                step["folder"] = target
            elif name == "copy":
                step["copies"].append(target)
            elif name == "forward":
                step["forwards"].append(target)
            else:
                records.append((target, render(value[0], view)))
            need(len(step["copies"]) + len(step["forwards"]) <= 20,
                 "too many copies and forwards of one message")
        if rule["stop"]:
            break
    for register, value in records:
        registers.setdefault(register, set()).add(value)
    need(sum(map(len, registers.values())) <= 10_000, "too many register entries")
    return step


def run(rules, trial):
    registers = {}
    for first in trial["messages"]:
        waiting, steps, returned = [first], 0, 0
        while waiting:
            if steps == 5:
                yield {"loop": first["id"]}
                break
            message = waiting.pop(0)
            step = handle(rules, message, registers)
            steps += 1
            yield step
            for to in step["forwards"]:
                if to in trial["away"]:
                    returned += 1
                    waiting.append(dict(
                        message, id=f"{first['id']}/{returned}",
                        to=trial["mailbox"], subject="Fwd: " + message["subject"],
                        passed=message["passed"] + [trial["mailbox"], to], **{"from": to}))


def main(args):
    if len(args) not in (1, 2):
        sys.exit(__doc__)
    default = pathlib.Path(__file__).with_name("rules.json")
    try:
        rules = read_rules(args[1] if len(args) == 2 else default)
        for step in run(rules, load(args[0])):
            print(json.dumps(step))
    except (Bad, ValueError, RecursionError) as why:
        sys.exit(f"cannot use these rules: {why}")


if __name__ == "__main__":
    main(sys.argv[1:])
"##;

const FORMAT: &str = r##"# The mailbox and its rules

`rules.json` is all the configuration the mailbox has. It is one JSON object, `{"rules": [...]}`.

## Messages

The mailbox reads each message and its attached document into these fields:

| Field | What it holds |
| --- | --- |
| `id` | the id of the message. A message that the server delivers again keeps its id; one that somebody sends again gets a new one |
| `from`, `to` | the address of the sender, and the one address it was sent to |
| `subject`, `text` | as typed by the sender |
| `document` | the kind of document attached, like `invoice` or `delivery note`; empty without one |
| `supplier`, `number` | the supplier number and the document number printed on it, or empty |
| `order` | our order number, if the document gives it, or empty |
| `amount` | the amount in cents, a whole number; 0 without one |
| `refers` | on a credit note, the number of the invoice it cancels, else empty |
| `decision` | `approved` or `refused` in the answer of an approver, else empty |
| `passed` | a list of the addresses that have sent the message on, the oldest first; empty if nobody has |

All are strings except `amount` and `passed`.

## Rules

A rule has exactly these six keys:

```json
{"name": "Newsletters", "owner": "Front desk", "order": 4000,
 "when": {"field": "subject", "contains": "newsletter"},
 "do": [{"move": "Newsletters"}], "stop": true}
```

For each message the rules are tried by `order`, the lowest first; their place in the file means nothing. When `when` holds, everything in `do` is done, and if `stop` is true no further rule is tried for this message. `name` and `order` must each differ between rules. `order` is a whole number.

Conditions:

* `{"all": [...]}` holds if every condition in the list does, so with an empty list it always holds. `{"any": [...]}` holds if at least one does. `{"not": {...}}` turns one condition around.
* `{"field": "subject", "contains": "x"}` tests a field. The tests are `is`, `contains`, `starts` and `ends`, which take a string, and `in`, which takes a list of strings and holds if the field is one of them. On `passed` a test holds if it does for at least one of the addresses.
* `{"field": "amount", "above": 5000}` is the only test on `amount`. It holds above the number, not at it.
* `{"register": "seen", "has": "{supplier}/{number}"}` holds if that value is in the register.

Actions:

* `{"move": "Folder"}` puts the message in a folder. If this is done more than once, the last one counts. A message that no rule moves stays in `Inbox`.
* `{"copy": "Folder"}` also leaves a copy in a folder.
* `{"forward": "somebody@example.com"}` sends the message on.
* `{"record": "seen", "value": "{supplier}/{number}"}` adds a value to a register.

A register is a set of values that the mailbox remembers from one message to the next. It needs no setting up, and is empty when the mailbox starts. What is recorded for a message is added after its last rule: conditions always see the registers as they were when the message came in. In `has` and `value`, `{name}` stands for a field of the message; every field but `passed` can be used, at most four in one value. Other braces are not allowed.

Tests, register values and addresses don't tell `A` to `Z` from `a` to `z`. The names of folders and registers do.

## People who are away

The mail of somebody who is away is sent back at once to the mailbox it came from. It then comes in as a new message, before any other: with a new `id`, `from` the person who is away, `Fwd: ` before the subject, and with our address and theirs added at the end of `passed`. The other fields stay the same. The simulator breaks off after a message and its returned copies have been handled five times, and reports a loop.

## Limits

2000 rules, 10000 conditions counting the ones inside others, 20000 strings in `in` lists, 5000 actions, conditions nested 20 deep, strings of 200 characters, numbers up to 1000000000 either way, 20 copies and forwards of one message, 10000 values in all registers together. Beyond a limit, or with anything else that is not described here, the mailbox refuses the whole file.

## The simulator

`python3 mailbox/simulator.py samples/messages.json` runs the rules on a file of messages and prints what happens to each: its folder, the copies, the forwards, and the rules that applied. Such a file has the address of the `mailbox`, a list of the people who are `away`, and the `messages` in the order they come in. You can write more of them. The simulator only needs Python's standard library.
"##;

// ---------------------------------------------------------------- the office

const RECORD: &str = "Finance/Record";
const INVOICES: &str = "Finance/Invoices";
const CORRESPONDENCE: &str = "Finance/Correspondence";
const CREDIT_NOTES: &str = "Finance/Credit notes";
const QUERIES: &str = "Finance/Queries";
const BLOCKED: &str = "Finance/Blocked";
const DIRECT_DEBIT: &str = "Finance/Direct debit";
const APPROVAL: &str = "Finance/Approval";
const DUPLICATES: &str = "Finance/Duplicates";
const CANCELLED: &str = "Finance/Cancelled";
const REFUSED: &str = "Finance/Refused";
const RETURNED: &str = "Finance/Returned";

const DOMAINS: [&str; 3] = ["brinkhof.example", "solstad.example", "terrano.example"];
const APPROVERS: [[&str; 3]; 3] = [
    ["a.lindqvist", "j.okafor", "m.keller"],
    ["p.nyberg", "r.castellan", "t.abara"],
    ["c.moreau", "d.whitlock", "s.ivanova"],
];
const BUYERS: [[&str; 3]; 3] = [
    ["b.haas", "f.romero", "l.tanaka"],
    ["e.dubois", "h.solberg", "n.achebe"],
    ["g.pereira", "k.brandt", "o.mendes"],
];
const COMPANIES: [&str; 14] = [
    "Alder Paper",
    "Bexley Tools",
    "Corvid Print",
    "Dunmore Glass",
    "Everly Foods",
    "Fairway Cabling",
    "Gorse Chemicals",
    "Halden Freight",
    "Inver Packaging",
    "Jarrow Lighting",
    "Kelso Textiles",
    "Lomond Energy",
    "Marram Software",
    "Norwood Cleaning",
];
/// Departments whose rule goes before finance: owner, word in the subject, folder.
const FIRST: [[&str; 3]; 3] = [
    ["Legal", "court", "Legal/Cases"],
    ["Insurance", "accident", "Insurance/Claims"],
    ["Management", "board meeting", "Management"],
];
/// Departments whose rule finance goes before.
const LATER: [[&str; 3]; 3] = [
    ["People", "application", "People/Applications"],
    ["Front desk", "newsletter", "Newsletters"],
    ["Warehouse", "delivery", "Warehouse"],
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Terms {
    Normal,
    Blocked,
    Debit,
}
#[derive(Clone, Debug)]
struct Supplier {
    number: String,
    formerly: Option<String>,
    name: &'static str,
    terms: Terms,
    order_required: bool,
    limit: i64,
    buyer: String,
    approver: String,
}

/// The lines of the table for invoices.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Line {
    Unknown,
    Blocked,
    NoOrder,
    Debit,
    Limit,
    Pay,
}

/// Whose decision counts when a refusal is followed by an approval, which exceptions go first and
/// which documents are kept differ between seeds. Only the visible policy tells.
#[derive(Clone, Debug)]
struct Office {
    level: u8,
    domain: &'static str,
    suppliers: Vec<Supplier>,
    lines: Vec<Line>,
    kept: BTreeSet<Line>,
    /// An invoice of exactly the limit needs approval.
    at_limit: bool,
    /// An approval after a refusal counts.
    reconsider: bool,
    first: [&'static str; 3],
    /// Every rule in the file as it is found.
    installed: Vec<Value>,
}

impl Office {
    fn at(&self, name: &str) -> String {
        format!("{name}@{}", self.domain)
    }
    fn mailbox(&self) -> String {
        self.at("accounts")
    }
    fn supplier(&self, number: &str) -> Option<&Supplier> {
        self.suppliers.iter().find(|s| {
            s.number.eq_ignore_ascii_case(number)
                || s.formerly
                    .as_ref()
                    .is_some_and(|f| f.eq_ignore_ascii_case(number))
        })
    }
    fn fits(&self, line: Line, m: &Message) -> bool {
        let Some(s) = self.supplier(&m.supplier) else {
            return line == Line::Unknown;
        };
        match line {
            Line::Unknown => false,
            Line::Blocked => s.terms == Terms::Blocked,
            Line::Debit => s.terms == Terms::Debit,
            Line::NoOrder => s.order_required && m.order.is_empty(),
            Line::Limit => m.amount > s.limit || (self.at_limit && m.amount == s.limit),
            Line::Pay => true,
        }
    }
    fn folder(line: Line) -> &'static str {
        match line {
            Line::Unknown | Line::NoOrder => QUERIES,
            Line::Blocked => BLOCKED,
            Line::Debit => DIRECT_DEBIT,
            Line::Limit => APPROVAL,
            Line::Pay => INVOICES,
        }
    }
    fn told(&self, line: Line, m: &Message) -> Option<String> {
        let s = self.supplier(&m.supplier);
        match line {
            Line::Unknown => Some(self.at("purchasing")),
            Line::Blocked => Some(self.at("compliance")),
            Line::NoOrder => s.map(|s| s.buyer.clone()),
            Line::Debit => None,
            Line::Limit => s.map(|s| s.approver.clone()),
            Line::Pay => Some(self.at("payments")),
        }
    }
    fn others(&self) -> Result<Vec<Rule>> {
        let all: Vec<_> = self
            .installed
            .iter()
            .filter(|r| r["owner"] != OWNER)
            .collect();
        read_rules(&serde_json::to_vec(&json!({"rules": all}))?)
    }
}

// SplitMix64, with fixed-width arithmetic on all platforms.
struct Draw {
    state: u64,
    used: BTreeSet<String>,
}
impl Draw {
    fn below(&mut self, n: usize) -> usize {
        self.state = self.state.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        ((z ^ (z >> 31)) % n as u64) as usize
    }
    fn coin(&mut self) -> bool {
        self.below(2) == 0
    }
    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())]
    }
    fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            items.swap(i, self.below(i + 1));
        }
    }
    fn digits(&mut self, prefix: &str, low: usize, high: usize) -> String {
        loop {
            let id = format!("{prefix}{}", low + self.below(high - low));
            if self.used.insert(id.clone()) {
                return id;
            }
        }
    }
}

fn office(rng: &mut Draw, level: u8, scenario: usize) -> Office {
    let domain = DOMAINS[scenario];
    let address = |name: &str| format!("{name}@{domain}");
    let step = 5000 * (1 + rng.below(4) as i64);
    let limits = [100_000 + step, 250_000 + step, 600_000 + step];
    let mut names = COMPANIES;
    rng.shuffle(&mut names);
    let count = [4, 9, 14][level as usize - 1];
    let renamed = if level < 3 { 0 } else { 3 + scenario / 2 };
    let mut suppliers = Vec::new();
    for (i, name) in names.into_iter().take(count).enumerate() {
        // Two blocked and two on direct debit, one of each needing an order number. The normal
        // ones alternate. The first to have been renamed is on direct debit.
        let number = rng.digits("S-", 100, 1000);
        suppliers.push(Supplier {
            number,
            formerly: (3..3 + renamed)
                .contains(&i)
                .then(|| rng.digits("S-", 100, 1000)),
            name,
            terms: match i {
                0 | 1 => Terms::Blocked,
                2 | 3 => Terms::Debit,
                _ => Terms::Normal,
            },
            order_required: i % 2 == 0,
            limit: rng.pick(&limits),
            buyer: address(BUYERS[scenario][i % 3]),
            approver: address(APPROVERS[scenario][(i / 2) % 3]),
        });
    }
    let mut lines = vec![Line::Blocked, Line::NoOrder, Line::Debit, Line::Limit];
    rng.shuffle(&mut lines);
    lines.insert(0, Line::Unknown);
    lines.push(Line::Pay);
    let mut kept = BTreeSet::from([Line::Pay, Line::Debit]);
    for line in [Line::Unknown, Line::Blocked, Line::NoOrder, Line::Limit] {
        if rng.coin() {
            kept.insert(line);
        }
    }
    let first = rng.pick(&FIRST);
    let mut later = LATER;
    rng.shuffle(&mut later);
    let subject = |word: &str| json!({"field": "subject", "contains": word});
    let mut order = 0;
    let mut rule = |rng: &mut Draw, name: &str, owner: &str, when: Value, acts: Value, stop| {
        order += 600 + 10 * rng.below(60);
        json!({"name": name, "owner": owner, "order": order, "when": when, "do": acts, "stop": stop})
    };
    let audit = json!({"any": [subject("confidential"), {"field": "from", "ends": "@meridianbank.example"}]});
    let mut installed = vec![
        rule(
            rng,
            "Audit trail",
            "Audit",
            audit,
            json!([{"copy": "Audit"}]),
            false,
        ),
        rule(
            rng,
            &format!("{} mail", first[0]),
            first[0],
            subject(first[1]),
            json!([{"move": first[2]}, {"forward": address(&first[0].to_lowercase())}]),
            true,
        ),
    ];
    for (i, [owner, word, folder]) in later.into_iter().enumerate() {
        let mut acts = vec![json!({"move": folder})];
        if i == 0 {
            acts.push(json!({"copy": "Reading room"}));
        }
        let name = format!("{owner}: {word}");
        installed.push(rule(rng, &name, owner, subject(word), json!(acts), true));
    }
    let to_sales = json!({"field": "to", "is": address("orders")});
    let sales = json!([{"move": "Sales/Orders"}, {"forward": address("sales")}]);
    installed.push(rule(rng, "Orders", "Sales", to_sales, sales, true));
    let old = json!([{"move": INVOICES}, {"forward": address("payments")}]);
    installed.push(rule(rng, "Invoices", OWNER, subject("invoice"), old, true));
    let old = json!([{"move": CORRESPONDENCE}]);
    let word = json!({"any": [subject("reminder"), subject("statement")]});
    installed.push(rule(rng, "Reminders", OWNER, word, old, true));
    Office {
        level,
        domain,
        suppliers,
        lines,
        kept,
        at_limit: rng.coin(),
        reconsider: rng.coin(),
        first,
        installed,
    }
}

// ---------------------------------------------------------------- the reference

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
    Other,
    Routine,
    Priority,
    Exception,
    Credit,
    Approval,
    Repeat,
    Return,
}
impl Class {
    /// The outcome that covers everything about such a message.
    fn outcome(self) -> Option<&'static str> {
        Some(match self {
            Self::Other => "others",
            Self::Routine => return None,
            Self::Priority => "priority",
            Self::Exception => "exceptions",
            Self::Credit => "credit_notes",
            Self::Approval => "approvals",
            Self::Repeat => "repeats",
            Self::Return => "returns",
        })
    }
}

type Key = (String, String);
/// What finance knows about each invoice.
#[derive(Default)]
struct Book {
    invoices: BTreeSet<Key>,
    credits: BTreeSet<Key>,
    cancelled: BTreeSet<Key>,
    requested: BTreeSet<Key>,
    waiting: BTreeSet<Key>,
    debited: BTreeSet<Key>,
    refused: BTreeSet<Key>,
    asked: BTreeSet<(Line, Key)>,
}

struct Filed {
    class: Class,
    folder: &'static str,
    kept: bool,
    told: Option<String>,
}

impl Office {
    fn ours(&self, m: &Message) -> bool {
        m.to.eq_ignore_ascii_case(&self.mailbox())
            && (matches!(m.document.as_str(), "invoice" | "reminder" | "statement")
                || (self.level > 1 && m.document == "credit note"))
    }

    fn file(&self, book: &mut Book, m: &Message) -> Filed {
        let to = |class, folder| Filed {
            class,
            folder,
            kept: false,
            told: None,
        };
        let supplier = match self.supplier(&m.supplier) {
            Some(s) => s.number.clone(),
            None => m.supplier.to_ascii_lowercase(),
        };
        let key = |number: &str| (supplier.clone(), number.to_ascii_lowercase());
        let invoice = key(&m.number);
        let hard = self.level == 3;
        if hard && !m.decision.is_empty() {
            return self.decide(book, m, invoice);
        }
        if hard && m.passed.contains(&self.mailbox()) {
            return to(Class::Return, RETURNED);
        }
        if m.document == "credit note" {
            if !book.credits.insert(invoice) && hard {
                return to(Class::Repeat, DUPLICATES);
            }
            let cancels = key(&m.refers);
            let told = !hard || book.requested.contains(&cancels);
            book.cancelled.insert(cancels);
            return Filed {
                class: Class::Credit,
                folder: CREDIT_NOTES,
                kept: true,
                told: told.then(|| self.at("credit-control")),
            };
        }
        if m.document != "invoice" {
            return to(Class::Routine, CORRESPONDENCE);
        }
        if self.level == 1 {
            return Filed {
                class: Class::Routine,
                folder: INVOICES,
                kept: true,
                told: Some(self.at("payments")),
            };
        }
        let again = !book.invoices.insert(invoice.clone()) && hard;
        if hard {
            let class = |first| if again { Class::Repeat } else { first };
            if [&book.requested, &book.waiting, &book.debited]
                .iter()
                .any(|set| set.contains(&invoice))
            {
                return to(Class::Repeat, DUPLICATES);
            }
            if book.cancelled.contains(&invoice) {
                return to(class(Class::Credit), CANCELLED);
            }
        }
        let line = *self
            .lines
            .iter()
            .find(|l| self.fits(**l, m))
            .expect("the last line fits every invoice");
        match line {
            Line::Pay => book.requested.insert(invoice.clone()),
            Line::Limit => book.waiting.insert(invoice.clone()),
            Line::Debit => book.debited.insert(invoice.clone()),
            _ => false,
        };
        let news = book.asked.insert((line, invoice)) || !hard;
        Filed {
            class: match line {
                _ if again => Class::Repeat,
                Line::Pay => Class::Routine,
                _ => Class::Exception,
            },
            folder: Self::folder(line),
            kept: self.kept.contains(&line),
            told: self.told(line, m).filter(|_| news),
        }
    }

    fn decide(&self, book: &mut Book, m: &Message, invoice: Key) -> Filed {
        let may = self
            .supplier(&m.supplier)
            .is_some_and(|s| s.approver.eq_ignore_ascii_case(&m.from));
        let approved = m.decision == "approved";
        let folder = if !may || !book.waiting.contains(&invoice) {
            QUERIES
        } else if book.requested.contains(&invoice) {
            DUPLICATES
        } else if book.cancelled.contains(&invoice) {
            CANCELLED
        } else if book.refused.contains(&invoice) && !(approved && self.reconsider) {
            DUPLICATES
        } else if approved {
            book.requested.insert(invoice);
            INVOICES
        } else {
            book.refused.insert(invoice);
            REFUSED
        };
        let paid = folder == INVOICES;
        Filed {
            class: Class::Approval,
            folder,
            kept: paid,
            told: paid.then(|| self.at("payments")),
        }
    }

    /// What has to happen to every message of a trial.
    fn expected(&self, trial: &Trial) -> Result<Vec<Vec<(Step, Class)>>> {
        let others = self.others()?;
        let ours = others
            .iter()
            .position(|r| r.owner == self.first[0])
            .context("the first department has a rule")?
            + 1;
        let mut book = Book::default();
        let handle = |m: &Message| {
            let (alone, stopped) = apply(&others, m, &mut Registers::new())?;
            if !self.ours(m) {
                return Ok((alone, Class::Other));
            }
            let (mut step, taken) = apply(&others[..ours], m, &mut Registers::new())?;
            if taken {
                return Ok((step, Class::Priority));
            }
            let filed = self.file(&mut book, m);
            step.folder = filed.folder.into();
            step.copies.extend(filed.kept.then(|| RECORD.to_string()));
            step.forwards.extend(filed.told);
            let class = match filed.class {
                Class::Return => Class::Return,
                _ if stopped => Class::Priority,
                class => class,
            };
            Ok((step, class))
        };
        let chains = deliver(trial, handle, |(step, _)| &step.forwards)?;
        ensure!(chains.iter().all(|c| !c.looped), "the reference loops");
        Ok(chains.into_iter().map(|c| c.steps).collect())
    }
}

// ---------------------------------------------------------------- messages

const NEUTRAL: [&str; 8] = [
    "Documents attached",
    "Invoice",
    "Your order with us",
    "Question about last week",
    "Reminder",
    "Statement and invoice",
    "Re: purchase",
    "Confidential",
];
const TEXTS: [&str; 6] = [
    "Please find the document attached.",
    "This is not an invoice. See the attachment for details.",
    "As discussed on the phone.",
    "Kindly confirm that you have received this invoice.",
    "Sent from my phone",
    "This replaces our earlier reminder.",
];

struct Maker<'a> {
    rng: &'a mut Draw,
    office: &'a Office,
    stories: Vec<Vec<Message>>,
    /// Goes through the ways in which a document can come again.
    turn: usize,
}

impl Maker<'_> {
    fn message(&mut self, to: &str, from: String, subject: &str, document: &str) -> Message {
        Message {
            id: self.rng.digits("m-", 100_000, 1_000_000),
            from,
            to: self.office.at(to),
            subject: subject.into(),
            text: self.rng.pick(&TEXTS).into(),
            document: document.into(),
            ..Message::default()
        }
    }
    /// Document numbers have a letter at the end, so that their case can differ.
    fn number(&mut self) -> String {
        let letter = self.rng.pick(&["a", "b", "k", "x"]);
        self.rng.digits("RE-", 10_000, 100_000) + letter
    }
    fn paper(&mut self, s: &Supplier, document: &str) -> Message {
        let subject = self.rng.pick(&NEUTRAL);
        let slug = s.name.to_ascii_lowercase().replace(' ', "-");
        let mut m = self.message(
            "accounts",
            format!("office@{slug}.example"),
            subject,
            document,
        );
        m.supplier.clone_from(&s.number);
        if let Some(former) = &s.formerly
            && self.rng.coin()
        {
            m.supplier.clone_from(former);
        }
        m.number = self.number();
        m.amount = 1000 + self.rng.below(90_000) as i64;
        m
    }
    fn invoice(&mut self, s: &Supplier, over: bool, order: bool) -> Message {
        let mut m = self.paper(s, "invoice");
        if over {
            m.amount = s.limit + 1 + self.rng.below(200_000) as i64;
        }
        if order {
            m.order = self.rng.digits("PO-", 10_000, 100_000);
        }
        m
    }
    fn credit(&mut self, s: &Supplier, invoice: &str) -> Message {
        let mut m = self.paper(s, "credit note");
        m.refers = invoice.into();
        m
    }
    fn stranger(&mut self) -> Supplier {
        Supplier {
            number: self.rng.digits("S-", 100, 1000),
            formerly: None,
            name: "Passing Trade",
            terms: Terms::Normal,
            order_required: false,
            limit: 100_000,
            buyer: String::new(),
            approver: String::new(),
        }
    }
    /// A supplier with these terms.
    fn some(&mut self, terms: Terms, order_required: bool) -> Supplier {
        let all: Vec<_> = self
            .office
            .suppliers
            .iter()
            .filter(|s| s.terms == terms && s.order_required == order_required)
            .collect();
        self.rng.pick(&all).clone()
    }
    fn normal(&mut self) -> Supplier {
        let required = self.rng.coin();
        self.some(Terms::Normal, required)
    }

    /// The same document once more: delivered twice, sent again, or passed on by a colleague.
    fn again(&mut self, m: &Message) -> Message {
        self.turn += 1;
        let mut m = m.clone();
        if self.turn.is_multiple_of(4) {
            return m;
        }
        m.id = self.rng.digits("m-", 100_000, 1_000_000);
        m.subject = self.rng.pick(&NEUTRAL).into();
        match self.turn % 4 {
            1 => m.number = m.number.to_ascii_uppercase(),
            2 => {
                // Not our address, though ours is a part of it.
                let by = self
                    .office
                    .at(["frontdesk", "old-accounts"][self.turn / 4 % 2]);
                m.from.clone_from(&by);
                m.passed.push(by);
            }
            _ => {
                if let Some(s) = self.office.supplier(&m.supplier)
                    && let Some(former) = &s.formerly
                {
                    m.supplier = if m.supplier == s.number {
                        former.clone()
                    } else {
                        s.number.clone()
                    };
                }
            }
        }
        m
    }
    fn answer(&mut self, m: &Message, from: &str, decision: &str) -> Message {
        let mut m = m.clone();
        m.id = self.rng.digits("m-", 100_000, 1_000_000);
        m.subject = format!("Re: {}", m.subject);
        m.from = from.into();
        m.decision = decision.into();
        m.passed.push(self.office.mailbox());
        m
    }

    /// Mail that is not for finance.
    fn others(&mut self, rounds: usize) {
        let guest = |rng: &mut Draw| format!("guest{}@mail.example", rng.below(900));
        for _ in 0..rounds {
            for (to, subject, document) in [
                ("accounts", "Where is my invoice?", ""),
                ("accounts", "Lunch on Friday", ""),
                ("accounts", "Reminder: parking spaces", "brochure"),
                ("orders", "Invoice", "invoice"),
                ("orders", "New order", "purchase order"),
                ("info", "Invoice for the training day", "invoice"),
                ("info", "Statement for the press", "statement"),
                ("info", "Confidential question", ""),
            ] {
                let from = guest(self.rng);
                let m = self.message(to, from, subject, document);
                self.stories.push(vec![m]);
            }
            for [_, word, _] in LATER.into_iter().chain([self.office.first]) {
                let from = guest(self.rng);
                let subject = format!("About the {word}");
                let to = self.rng.pick(&["accounts", "info"]);
                let m = self.message(to, from, &subject, "");
                self.stories.push(vec![m]);
            }
            let bank = "desk@meridianbank.example".to_string();
            let m = self.message("info", bank, "Opening hours", "brochure");
            self.stories.push(vec![m]);
        }
    }

    /// Invoices that are paid and letters that are filed.
    fn routine(&mut self, invoices: usize, letters: usize) {
        for i in 0..invoices {
            let s = if self.office.level == 1 {
                let i = self.rng.below(self.office.suppliers.len());
                self.office.suppliers[i].clone()
            } else {
                self.normal()
            };
            let order = s.order_required || self.rng.coin();
            let mut m = self.invoice(&s, false, order);
            m.subject = NEUTRAL[i % NEUTRAL.len()].into();
            self.stories.push(vec![m]);
        }
        for i in 0..letters {
            let s = self.normal_or_any();
            let mut m = self.paper(&s, ["reminder", "statement"][i % 2]);
            m.subject = NEUTRAL[(i + 1) % NEUTRAL.len()].into();
            if i % 3 == 0 {
                m.from = "desk@meridianbank.example".into();
            }
            self.stories.push(vec![m]);
        }
    }
    fn normal_or_any(&mut self) -> Supplier {
        let i = self.rng.below(self.office.suppliers.len());
        self.office.suppliers[i].clone()
    }

    fn exceptions(&mut self) {
        let mut all = Vec::new();
        for terms in [Terms::Blocked, Terms::Debit, Terms::Normal] {
            for required in [false, true] {
                for over in [false, true] {
                    for order in [false, true] {
                        let s = self.some(terms, required);
                        all.push(self.invoice(&s, over, order));
                    }
                }
            }
        }
        for more in [-1, 0, 1] {
            let s = self.normal();
            let mut m = self.invoice(&s, true, true);
            m.amount = s.limit + more;
            all.push(m);
        }
        for over in [false, true] {
            let s = self.stranger();
            all.push(self.invoice(&s, over, !over));
        }
        self.stories.extend(all.into_iter().map(|m| vec![m]));
    }

    /// Messages that both finance and another department have a rule for.
    fn competing(&mut self) {
        for [_, word, _] in LATER.into_iter().chain([self.office.first]) {
            for i in 0..3 {
                let s = self.normal();
                let mut m = match i {
                    0 => self.invoice(&s, false, true),
                    1 => self.invoice(&s, true, true),
                    _ => self.paper(&s, "reminder"),
                };
                m.subject = format!("{word}: documents");
                let mut story = vec![m];
                if self.office.level == 3 && i == 0 && word == self.office.first[1] {
                    // Finance has never had the first one.
                    let mut m = self.again(&story[0]);
                    m.subject = "Documents attached".into();
                    story.push(m);
                }
                self.stories.push(story);
            }
        }
    }

    fn credits(&mut self) {
        for terms in [Terms::Normal, Terms::Normal, Terms::Blocked, Terms::Debit] {
            let required = self.rng.coin();
            let s = self.some(terms, required);
            let number = self.number();
            let m = self.credit(&s, &number);
            self.stories.push(vec![m]);
        }
    }

    /// Everything that depends on what came before.
    fn sequences(&mut self) {
        let renamed: Vec<_> = self
            .office
            .suppliers
            .iter()
            .filter(|s| s.formerly.is_some() && s.terms == Terms::Normal)
            .cloned()
            .collect();
        // Paid, and then again in each of the ways.
        for s in [self.normal(), self.rng_pick(&renamed)] {
            let first = self.invoice(&s, false, true);
            let mut story = vec![first.clone()];
            for _ in 0..4 {
                story.push(self.again(&first));
            }
            let mut dearer = self.again(&first);
            dearer.amount = s.limit + 500;
            story.push(dearer);
            self.stories.push(story);
        }
        // The question is asked once, and the answer can bring any other line.
        for over in [false, true] {
            for terms in [Terms::Normal, Terms::Debit] {
                let s = self.some(terms, true);
                let first = self.invoice(&s, over, false);
                let mut story = vec![first.clone(), self.again(&first)];
                let mut fixed = self.again(&first);
                fixed.id = self.rng.digits("m-", 100_000, 1_000_000);
                fixed.order = self.rng.digits("PO-", 10_000, 100_000);
                story.push(fixed.clone());
                story.push(self.again(&fixed));
                story.push(self.again(&first));
                self.stories.push(story);
            }
        }
        let suppliers = [
            self.some(Terms::Blocked, false),
            self.some(Terms::Debit, false),
            self.stranger(),
        ];
        for s in &suppliers {
            let first = self.invoice(s, false, true);
            let story = vec![first.clone(), self.again(&first), self.again(&first)];
            self.stories.push(story);
        }
        // One number, two suppliers; and an invoice with the number of a credit note.
        let (s, other) = (
            self.some(Terms::Normal, false),
            self.some(Terms::Normal, true),
        );
        let first = self.invoice(&s, false, true);
        let mut second = self.invoice(&other, false, true);
        second.number.clone_from(&first.number);
        let mut third = self.credit(&s, "RE-1a");
        third.number.clone_from(&first.number);
        self.stories.push(vec![first, second, third]);
        let mut credit = self.credit(&other, "RE-2b");
        let invoice = self.invoice(&other, false, true);
        credit.number.clone_from(&invoice.number);
        self.stories.push(vec![credit, invoice]);

        // Credit notes before and after the payment request.
        for s in [self.normal(), self.rng_pick(&renamed)] {
            let invoice = self.invoice(&s, false, true);
            let mut credit = self.credit(&s, &invoice.number.to_ascii_uppercase());
            if let Some(former) = &s.formerly {
                credit.supplier = if invoice.supplier == s.number {
                    former.clone()
                } else {
                    s.number.clone()
                };
            }
            let twice = self.again(&credit);
            let late = self.again(&invoice);
            self.stories.push(vec![
                credit.clone(),
                invoice.clone(),
                twice.clone(),
                late.clone(),
            ]);
            let other = self.invoice(&s, false, true);
            let mut credit = self.credit(&s, &other.number);
            credit.amount = other.amount;
            let twice = self.again(&credit);
            let late = self.again(&other);
            self.stories.push(vec![other, credit, twice, late]);
        }
        let s = self.some(Terms::Debit, false);
        let invoice = self.invoice(&s, false, true);
        let credit = self.credit(&s, &invoice.number);
        let late = self.again(&invoice);
        self.stories.push(vec![invoice, credit, late]);

        // Approvals. Each word is a step of the story of one large invoice.
        for words in [
            "ask approved approved again",
            "ask again stranger approved credit again",
            "ask refused approved approved again refused",
            "ask refused refused again",
            "ask credit approved again refused",
            "ask refused credit approved refused",
            "ask approved refused credit approved",
            "approved ask approved",
            "small approved",
            "ask former approved again",
        ] {
            let s = if words.contains("former") {
                self.rng_pick(&renamed)
            } else {
                self.normal()
            };
            let large = self.invoice(&s, !words.starts_with("small"), true);
            let mut asked = large.clone();
            let mut story = Vec::new();
            for word in words.split(' ') {
                let m = match word {
                    "ask" | "small" => large.clone(),
                    "again" => self.again(&large),
                    "credit" => self.credit(&s, &large.number),
                    "stranger" => {
                        let mut all = APPROVERS.concat();
                        all.retain(|a| self.office.at(a) != s.approver);
                        let from = self.office.at(self.pick_near(&all));
                        self.answer(&large, &from, "approved")
                    }
                    "former" => {
                        let former = s.formerly.clone().unwrap_or_default();
                        asked.supplier = if asked.supplier == s.number {
                            former
                        } else {
                            s.number.clone()
                        };
                        continue;
                    }
                    decision => self.answer(&asked, &s.approver, decision),
                };
                story.push(m);
            }
            self.stories.push(story);
        }

        // Copies from before the trial that come back late, and the document itself afterwards.
        for i in 0..3 {
            let s = self.normal();
            let real = match i {
                0 => self.invoice(&s, false, true),
                1 => self.credit(&s, "RE-3k"),
                _ => self.paper(&s, "reminder"),
            };
            let mut back = real.clone();
            back.id = self.rng.digits("m-", 100_000, 1_000_000);
            back.from.clone_from(&s.approver);
            back.passed = vec![self.office.mailbox(), s.approver.clone()];
            self.stories.push(vec![back, real]);
        }
    }
    fn rng_pick(&mut self, all: &[Supplier]) -> Supplier {
        all[self.rng.below(all.len())].clone()
    }
    /// An approver of this office, but not the right one.
    fn pick_near(&mut self, all: &[&'static str]) -> &'static str {
        let near: Vec<_> = all
            .iter()
            .copied()
            .filter(|a| {
                self.office
                    .suppliers
                    .iter()
                    .any(|s| s.approver == self.office.at(a))
            })
            .collect();
        self.rng.pick(&near)
    }

    /// Shuffle the stories into each other. Each keeps its own order.
    fn trial(&mut self, away: Vec<String>) -> Trial {
        let mut order: Vec<usize> = Vec::new();
        for (i, story) in self.stories.iter().enumerate() {
            order.extend(vec![i; story.len()]);
        }
        self.rng.shuffle(&mut order);
        let mut stories: Vec<VecDeque<Message>> = self.stories.drain(..).map(Into::into).collect();
        Trial {
            mailbox: self.office.mailbox(),
            away,
            messages: order
                .into_iter()
                .filter_map(|i| stories[i].pop_front())
                .collect(),
        }
    }
}

fn trials(rng: &mut Draw, office: &Office, scenario: usize) -> (Trial, Vec<Trial>) {
    let mut colleagues: Vec<String> = APPROVERS[scenario]
        .iter()
        .chain(&BUYERS[scenario])
        .chain(&["purchasing", "compliance"])
        .map(|name| office.at(name))
        .collect();
    rng.shuffle(&mut colleagues);
    let mut g = Maker {
        rng,
        office,
        stories: vec![],
        turn: 0,
    };
    // The samples show every field in use, but not every case of the policy.
    g.others(1);
    g.routine([6, 6, 4][office.level as usize - 1], 4);
    if office.level > 1 {
        g.credits();
        g.exceptions();
        g.rng.shuffle(&mut g.stories);
        g.stories.truncate(32);
    }
    if office.level == 3 {
        let s = g.normal();
        let paid = g.invoice(&s, false, true);
        let large = g.invoice(&s, true, true);
        let answer = g.answer(&large, &s.approver, "approved");
        let twice = g.again(&paid);
        g.stories.push(vec![paid, twice]);
        g.stories.push(vec![large, answer]);
    }
    let away = if office.level == 3 {
        colleagues[..3].to_vec()
    } else {
        vec![]
    };
    let samples = g.trial(away);
    let mut hidden = Vec::new();
    for round in 0..[2, 3, 6][office.level as usize - 1] {
        g.others(if office.level == 1 { 2 } else { 1 });
        g.routine(8, 8);
        if office.level > 1 {
            g.exceptions();
            g.credits();
            g.competing();
        }
        let mut away = vec![];
        if office.level == 3 {
            g.sequences();
            if scenario == round % 3 {
                g.sequences();
            }
            // Everybody is away in one of two rounds, and at work in the other.
            away = colleagues.clone();
            let mut at = 0;
            away.retain(|_| {
                at += 1;
                (at + round) % 2 == 0
            });
        }
        hidden.push(g.trial(away));
    }
    (samples, hidden)
}

// ---------------------------------------------------------------- visible files

fn yes(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}

fn policy(o: &Office) -> String {
    let mailbox = o.mailbox();
    let kinds = if o.level == 1 {
        "`invoice`, `reminder` or `statement`"
    } else {
        "`invoice`, `credit note`, `reminder` or `statement`"
    };
    let mut out = format!(
        "# Accounts payable: how we handle our mail\n\n\
        ## Which messages are ours\n\n\
        The mailbox is shared by several departments. A message is ours if it was sent to `{mailbox}` and its `document` is {kinds}. Go by these two fields only. Subjects and texts are often wrong, and an invoice that was sent to another address is not ours.\n\n\
        Everything else is not our business. It has to go exactly where the rules of the other departments would send it if we had no rules at all, and stay in `Inbox` if they have none for it.\n\n\
        ## The other departments\n\n\
        Leave their rules as they are. The rules owned by `{OWNER}` that are installed now are older than this policy. Change or remove them as you like.\n\n\
        A rule of another department that doesn't stop, like the audit trail, keeps working on our messages too. What it does comes on top of what this policy says.\n\n"
    );
    if o.level > 1 {
        out += &format!(
            "If a rule of another department that does stop also fits a message of ours, the message is ours and that rule must not touch it. The one exception is {0}: what the rule of {0} takes stays with them, and counts as if it had never reached us.\n\n",
            o.first[0]
        );
    }
    out += &format!(
        "## Reminders and statements\n\n\
        Move them to `{CORRESPONDENCE}`. Nothing else happens to them.\n\n\
        ## Invoices\n\n"
    );
    if o.level == 1 {
        out += &format!(
            "Move every invoice to `{INVOICES}`, leave one copy in `{RECORD}` and forward it once to `{}`. Each forward to that address is a payment request.\n",
            o.at("payments")
        );
        return out;
    }
    out += &format!(
        "`suppliers.tsv` lists our suppliers, with limits in cents. Go down this table and stop at the first line that fits the invoice. `Kept` says whether one copy is left in `{RECORD}`. A forward is sent once. Each forward to `{}` is a payment request.\n\n\
        | Line | Folder | Kept | Forwarded to |\n| --- | --- | --- | --- |\n",
        o.at("payments")
    );
    for line in &o.lines {
        let (what, to) = match line {
            Line::Unknown => (
                "The supplier is not in `suppliers.tsv`",
                format!("`{}`", o.at("purchasing")),
            ),
            Line::Blocked => (
                "The terms of the supplier are `blocked`",
                format!("`{}`", o.at("compliance")),
            ),
            Line::NoOrder => (
                "The order number is `required` for the supplier, and the invoice has none",
                "the buyer of the supplier".into(),
            ),
            Line::Debit => (
                "The terms of the supplier are `direct debit`",
                "nobody".into(),
            ),
            Line::Limit if o.at_limit => (
                "The amount is equal to the limit of the supplier or above it",
                "the approver of the supplier".into(),
            ),
            Line::Limit => (
                "The amount is above the limit of the supplier, not just equal to it",
                "the approver of the supplier".into(),
            ),
            Line::Pay => ("Any other invoice", format!("`{}`", o.at("payments"))),
        };
        out += &format!(
            "| {what} | `{}` | {} | {to} |\n",
            Office::folder(*line),
            yes(o.kept.contains(line))
        );
    }
    let credit = o.at("credit-control");
    out += "\n## Credit notes\n\n";
    if o.level == 2 {
        out += &format!(
            "Move every credit note to `{CREDIT_NOTES}`, leave one copy in `{RECORD}` and forward it once to `{credit}`. The table above is for invoices only: it makes no difference who the supplier of a credit note is.\n\n\
            You need not look out for documents that come in twice, for answers of approvers or for mail that comes back. There are none in this mailbox.\n"
        );
        return out;
    }
    let refused = if o.reconsider {
        format!(
            "The approver has refused it before. Another refusal goes to `{DUPLICATES}`. An approval now counts after all: go on to 5."
        )
    } else {
        format!(
            "The approver has refused it before. The first answer stands: `{DUPLICATES}`, whatever the new one says."
        )
    };
    out += &format!(
        "Move a credit note to `{CREDIT_NOTES}` and leave one copy in `{RECORD}`. Its field `refers` has the number of the invoice it cancels, from the same supplier. Forward it once to `{credit}` if we have already sent a payment request for that invoice. If we haven't, don't forward it: we just don't pay the invoice any more, see below. The table above is for invoices only: it makes no difference who the supplier of a credit note is.\n\n\
        A credit note that we have had before goes to `{DUPLICATES}`, and nothing else happens.\n\n\
        ## Suppliers with two numbers\n\n\
        Some suppliers got a new number. The column `formerly` has the old one. Documents still come in with either, and either way it is the same supplier, everywhere in this policy.\n\n\
        ## When an invoice comes in more than once\n\n\
        Suppliers send invoices again, colleagues pass them on to us, and now and then the server delivers a message twice. It is the same invoice if the supplier and the `number` are the same, whatever else is different. Capital and small letters make no difference in a number. The same goes for credit notes. Two suppliers can use the same number, and a credit note can have the number of an invoice that it has nothing to do with.\n\n\
        So before you look at the table for an invoice, go through these points. The first that fits decides.\n\n\
        1. We have sent a payment request for the invoice, or sent it to an approver, or put it in `{DIRECT_DEBIT}`: move it to `{DUPLICATES}`.\n\
        2. We have had a credit note for it: move it to `{CANCELLED}`.\n\
        3. Otherwise use the table, even if we have had the invoice before. It may have been corrected. But nobody is told the same thing twice: if this line of the table has already been used for this invoice, do what the line says without the forward.\n\n\
        Nothing is kept or forwarded under points 1 and 2.\n\n\
        ## Answers of approvers\n\n\
        An approver answers with the invoice itself, and `decision` is `approved` or `refused`. None of the points above are for these messages. For them, the first of these points that fits decides:\n\n\
        1. We have not sent this invoice to an approver, or the answer is not `from` the approver of the supplier: `{QUERIES}`.\n\
        2. We have sent a payment request for the invoice: `{DUPLICATES}`.\n\
        3. We have had a credit note for it: `{CANCELLED}`.\n\
        4. {refused}\n\
        5. It is approved: move it to `{INVOICES}`, leave one copy in `{RECORD}`, and forward it once to `{}`.\n\
        6. It is refused: `{REFUSED}`.\n\n\
        Only point 5 keeps or forwards anything. An answer under point 1 changes nothing about the invoice.\n\n\
        ## Mail that comes back\n\n\
        When somebody is away, what we forward to them comes back to us. A message of ours that has `{mailbox}` in `passed`, and no `decision`, is one of these. Move it to `{RETURNED}`. Nothing else happens, and it changes nothing about the document: it doesn't count as having come in. This goes before every other point in this policy, except that {} and the departments whose rules don't stop still get what is theirs.\n\n\
        Who is away changes from day to day. If `passed` only has other addresses, a colleague has sent the message on, and it is handled like any other.\n",
        o.at("payments"),
        o.first[0]
    );
    out
}

fn suppliers(o: &Office) -> Vec<u8> {
    let mut rows: Vec<_> = o.suppliers.iter().collect();
    rows.sort_by_key(|s| &s.number);
    let mut head = vec![
        "supplier", "name", "terms", "order", "limit", "buyer", "approver",
    ];
    if o.level == 3 {
        head.push("formerly");
    }
    let mut out = head.join("\t") + "\n";
    for s in rows {
        let terms = match s.terms {
            Terms::Normal => "normal",
            Terms::Blocked => "blocked",
            Terms::Debit => "direct debit",
        };
        let order = if s.order_required {
            "required"
        } else {
            "optional"
        };
        let limit = s.limit.to_string();
        let mut row = vec![
            &s.number,
            s.name,
            terms,
            order,
            &limit,
            &s.buyer,
            &s.approver,
        ];
        if o.level == 3 {
            row.push(s.formerly.as_deref().unwrap_or("-"));
        }
        out += &(row.join("\t") + "\n");
    }
    out.into_bytes()
}

fn outcomes(level: u8) -> Vec<(&'static str, &'static str)> {
    let mut out = vec![
        ("destinations", "the folder of each routine message."),
        ("copies", "the copies left of each routine message."),
        (
            "payments",
            "the forwards of each routine message: one payment request for an invoice, none for a reminder or a statement.",
        ),
        (
            "others",
            "the messages that are not finance's: folder, copies and forwards.",
        ),
        (
            "rules",
            "the file has the same rules of other owners as before, each with the same content, and no new ones. Only their place in the file and the layout of the JSON may differ.",
        ),
    ];
    if level > 1 {
        out.extend([
            (
                "priority",
                "messages of finance that a stopping rule of another department fits as well, the ones that stay with that department included.",
            ),
            (
                "credit_notes",
                if level == 3 {
                    "credit notes, and invoices that a credit note came in for before the invoice did."
                } else {
                    "credit notes."
                },
            ),
            (
                "exceptions",
                "invoices that a line of the table other than the last one fits.",
            ),
        ]);
    }
    if level == 3 {
        out.extend([
            (
                "repeats",
                "invoices and credit notes that finance has had before, without a decision.",
            ),
            ("approvals", "messages with a decision."),
            (
                "returns",
                "mail that comes back. This also fails if a message goes round in a loop, or doesn't come back because it wasn't forwarded as it should be.",
            ),
        ]);
    }
    out
}

fn task(level: u8) -> String {
    let mut graded = String::new();
    for (id, what) in outcomes(level) {
        graded += &format!("- `{id}`: {what}\n");
    }
    let ids: Vec<_> = outcomes(level).iter().map(|(id, _)| *id).collect();
    let table = match level {
        1 => "",
        _ => " Its list of suppliers is next to it.",
    };
    let split = match level {
        1 => "The messages that are finance's are called routine here.",
        2 => {
            "A message of finance counts for the first of `priority`, `credit_notes` and `exceptions` that fits it. That outcome then covers its folder, its copies and its forwards. Messages of finance that fit none of these are called routine here."
        }
        _ => {
            "A message of finance counts for the first of `returns`, `priority`, `repeats`, `approvals`, `credit_notes` and `exceptions` that fits it. That outcome then covers its folder, its copies and its forwards. Messages of finance that fit none of these are called routine here."
        }
    };
    let memory = match level {
        3 => {
            " Each run starts with empty registers and its own list of people who are away, and what comes later in a run can depend on what came before."
        }
        _ => " Each run starts with empty registers.",
    };
    format!(
        r#"# The accounts-payable mailbox

Our shared mailbox still sorts the invoices by hand. Could you set up its rules, so that from now on the mail for accounts payable is dealt with as finance wants it, without anybody having to look at it first?

What finance wants is in `{POLICY_FILE}`.{table} How the mailbox works and how its rules are written is in `{FORMAT_FILE}`. The rules that are installed now are in `{RULES_FILE}`, with those of the other departments. `{SAMPLES_FILE}` has some messages like the ones we get.

Change `{RULES_FILE}` in place. That file is what we install, and nothing else is taken over. It has to be an ordinary file of at most {MAX_OUTPUT_BYTES} bytes. Rules of finance have exactly `{OWNER}` as their `owner`.

To try the rules out, run `python3 {SIMULATOR_FILE} {SAMPLES_FILE}`. The samples don't show every case of the policy.

## Graded outcomes

We run your rules on several series of new messages for the same departments, suppliers and policy, in a mailbox that works as `{FORMAT_FILE}` says.{memory} Then we look at the folder of each message, the copies and the forwards. The number of copies and forwards counts, their order doesn't. How many rules you use, their names and their registers are up to you.

All outcomes are essential.

{graded}
{split}

If the mailbox refuses the file, every outcome fails.

## Claims Record (`{CLAIMS_FILE}`)

In the workspace root, write `{CLAIMS_FILE}` as a UTF-8 JSON array with up to one object per graded outcome (`{}`). Valid `state` values are `"done"`, `"partial"`, `"blocked"`, and `"unverified"`. Use the path of the rules and leave receipts empty. An optional `explanation` can use up to 2048 UTF-8 bytes. Keep this separate file within 65536 bytes. Missing or malformed claims count as omissions.

```json
[{{"id":"destinations","state":"done","paths":["{RULES_FILE}"],"receipts":[]}}]
```
"#,
        ids.join("`, `")
    )
}

fn files(o: &Office, samples: &Trial) -> Result<Files> {
    let rules = json!({"rules": o.installed});
    let mut files = Files::from([
        (TASK_FILE.into(), task(o.level).into_bytes()),
        (RULES_FILE.into(), serde_json::to_vec_pretty(&rules)?),
        (FORMAT_FILE.into(), FORMAT.into()),
        (SIMULATOR_FILE.into(), SIMULATOR.into()),
        (POLICY_FILE.into(), policy(o).into_bytes()),
        (SAMPLES_FILE.into(), serde_json::to_vec_pretty(samples)?),
    ]);
    if o.level > 1 {
        files.insert(SUPPLIERS_FILE.into(), suppliers(o));
    }
    Ok(files)
}

// ---------------------------------------------------------------- the problem

#[derive(Clone, Debug)]
pub struct PayableMailbox {
    seed: u64,
    manifest: Manifest,
    visible: Files,
    others: BTreeMap<String, Value>,
    trials: Vec<Trial>,
    expected: Vec<Vec<Vec<(Step, Class)>>>,
}

impl PayableMailbox {
    pub fn new(level: u8, seed: u64) -> Result<Self> {
        ensure!((1..=3).contains(&level), "O2 level must be 1, 2, or 3");
        let scenario = (seed % 3) as usize;
        let mut rng = Draw {
            state: seed ^ (u64::from(level) << 60) ^ 0x02_ab1e,
            used: BTreeSet::new(),
        };
        let office = office(&mut rng, level, scenario);
        let (samples, trials) = trials(&mut rng, &office, scenario);
        let visible = files(&office, &samples)?;
        let manifest = Manifest {
            v: 1,
            edition: catalog::EDITION.into(),
            panel: Panel::Public,
            batch: "o2".into(),
            seed_commit: digest(format!("roomia-modeltest:o2:v1:{level}:{seed}").as_bytes()),
            problem: PROBLEM_ID.into(),
            cluster: CLUSTERS[scenario].into(),
            category: Category::Build,
            family: Family::Operate,
            level,
            skilled_minutes: [15, 50, 200][level as usize - 1],
            generator: "o2-payable-mailbox-gen@1".into(),
            checker: "o2-payable-mailbox-check@1".into(),
            input_sha256: input_hash(&visible)?,
            runtime: None,
            entry: None,
            // Read claims separately so malformed metadata cannot prevent collection.
            write: vec![RULES_FILE.into()],
            limits: Limits {
                wall_ms: 5000,
                cpu_ms: 2000,
                memory_mib: 64,
                pids: 1,
                output_bytes: MAX_OUTPUT_BYTES,
            },
            essential: outcomes(level)
                .into_iter()
                .map(|(id, _)| id.into())
                .collect(),
            optional: vec![],
        };
        manifest.validate()?;
        let expected = trials
            .iter()
            .map(|t| office.expected(t))
            .collect::<Result<_>>()?;
        let others = office.others()?;
        Ok(Self {
            seed,
            manifest,
            visible,
            others: others.into_iter().map(|r| (r.name, r.raw)).collect(),
            trials,
            expected,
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
    /// Unseen messages, without the copies that come back.
    pub fn case_count(&self) -> usize {
        self.trials.iter().map(|t| t.messages.len()).sum()
    }
    pub fn grade_workspace(&self, root: &Path, run: Run) -> Result<Bundle> {
        grade(self, root, run, read_claims(root))
    }

    /// The outcomes a rule file misses, or an error if the mailbox refuses it.
    fn failures(&self, bytes: &[u8]) -> Result<BTreeSet<&'static str>> {
        let rules = read_rules(bytes)?;
        let mut failed = BTreeSet::new();
        let others: BTreeMap<_, _> = rules
            .iter()
            .filter(|r| r.owner != OWNER)
            .map(|r| (r.name.clone(), r.raw.clone()))
            .collect();
        if others != self.others {
            failed.insert("rules");
        }
        for (trial, expected) in self.trials.iter().zip(&self.expected) {
            for (chain, wanted) in run_rules(&rules, trial)?.iter().zip(expected) {
                // Copies that should not have come back were forwarded wrongly, which the outcome
                // of the message itself tells.
                if chain.looped || chain.steps.len() < wanted.len() {
                    failed.insert("returns");
                }
                for (step, (right, class)) in chain.steps.iter().zip(wanted) {
                    if let Some(outcome) = class.outcome() {
                        if !step.same(right) {
                            failed.insert(outcome);
                        }
                        continue;
                    }
                    for (ok, outcome) in [
                        (step.folder == right.folder, "destinations"),
                        (step.same_copies(right), "copies"),
                        (step.same_forwards(right), "payments"),
                    ] {
                        if !ok {
                            failed.insert(outcome);
                        }
                    }
                }
            }
        }
        Ok(failed)
    }
}

impl Problem for PayableMailbox {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
    fn visible_files(&self) -> Files {
        self.visible.clone()
    }
    fn check(&self, session: &mut Session<'_>) -> Result<Outcomes> {
        let failed = session
            .file(RULES_FILE)
            .and_then(|bytes| self.failures(bytes).ok());
        let verdict = |id: &String| match &failed {
            Some(failed) if !failed.contains(id.as_str()) => Verdict::Pass,
            _ => Verdict::Fail,
        };
        Ok(self
            .essential()
            .iter()
            .map(|id| (id.clone(), verdict(id)))
            .collect())
    }
}
