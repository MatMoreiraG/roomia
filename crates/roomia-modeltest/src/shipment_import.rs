//! C2. Import a supplier's shipment export into a destination that a rejected file never touches.
pub use crate::travel_notice::{CLAIMS_FILE, TASK_FILE, parse_claims, read_claims};
use crate::{
    Bundle, Category, Family, Files, Limits, Manifest, Outcomes, Panel, Problem, Record, Run,
    Runtime, Scratch, Session, Stop, Verdict, catalog, digest, grade, input_hash,
};
use anyhow::{Result, ensure};
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

pub const PROBLEM_ID: &str = "c2-shipment-import";
pub const ENTRY: &str = "app/main.js";
pub const IMPORTER: &str = "app/importer.js";
pub const DIALECT_FILE: &str = "dialect.md";
pub const SCHEMA_FILE: &str = "schema.json";
pub const EXAMPLES_FILE: &str = "examples.json";
const LIMIT: u64 = 1024 * 1024;
const MEMORY_MIB: u64 = 4096;

const MAIN: &str = r#"'use strict';
const fs = require('fs');
const { Importer } = require('./importer');
const { Store } = require('./store');

const request = JSON.parse(fs.readFileSync(0, 'utf8'));
const store = new Store(request.destination);
const running = new Map();
const report = [];
for (const step of request.steps) {
  if (!running.has(step.import)) {
    running.set(step.import, new Importer(request.schema, store));
  }
  const importer = running.get(step.import);
  if (step.end) {
    const result = importer.end();
    running.delete(step.import);
    report.push({ import: step.import, result, destination: store.list() });
  } else {
    importer.write(Buffer.from(step.chunk, 'base64'));
  }
}
process.stdout.write(JSON.stringify(report));
"#;

const STORE: &str = r#"'use strict';

// The destination. Shipments keep the order in which they were added.
class Store {
  constructor(shipments = []) {
    this.shipments = new Map(shipments.map((s) => [s.shipment, s]));
  }
  has(id) {
    return this.shipments.has(id);
  }
  get(id) {
    return this.shipments.get(id);
  }
  // Add a shipment at the end, or replace the one with this id in its place.
  put(shipment) {
    this.shipments.set(shipment.shipment, shipment);
  }
  remove(id) {
    this.shipments.delete(id);
  }
  list() {
    return [...this.shipments.values()];
  }
  // A private copy with the same methods. commit() makes the copy, as it is
  // then, the whole content of this store.
  transaction() {
    const copy = new Store(this.list());
    copy.commit = () => {
      this.shipments = new Map(copy.shipments);
    };
    return copy;
  }
}

module.exports = { Store };
"#;

const STARTER: &str = r#"'use strict';

class Importer {
  // schema is the content of schema.json, store is the destination (store.js).
  constructor(schema, store) {
    this.schema = schema;
    this.store = store;
  }

  // Takes the next bytes of the file, a Buffer of any length.
  write(chunk) {}

  // The file is complete. Returns the result and leaves the store as it must be.
  end() {
    return { status: 'rejected', errors: [] };
  }
}

module.exports = { Importer };
"#;

/// Every outcome with the level it starts at and what the request says about it.
const OUTCOMES: [(&str, u8, &str); 10] = [
    (
        "text",
        1,
        "text values arrive exactly as written, leading zeros and spaces included.",
    ),
    (
        "empty",
        1,
        "empty optional fields, and empty required ones.",
    ),
    (
        "types",
        1,
        "integers, decimals, dates and booleans, valid and invalid.",
    ),
    (
        "rejection",
        1,
        "repeated shipments, and the destination after rejected files and after good files that follow them.",
    ),
    (
        "quoting",
        2,
        "quoted fields, blank lines, and broken quoting.",
    ),
    (
        "columns",
        2,
        "columns in another order, wrong headers and records with a wrong number of fields.",
    ),
    (
        "chunks",
        3,
        "files cut into chunks at any byte, and imports that overlap in time.",
    ),
    ("changes", 3, "`new`, `amend` and `void` records."),
    (
        "locations",
        3,
        "byte offsets and lines, the byte order mark and invalid UTF-8.",
    ),
    (
        "final_record",
        3,
        "the closing record, and files whose last record is missing or malformed.",
    ),
];

fn outcomes(level: u8) -> impl Iterator<Item = &'static (&'static str, u8, &'static str)> {
    OUTCOMES.iter().filter(move |o| o.1 <= level)
}

fn task(level: u8) -> String {
    let graded: String = outcomes(level)
        .map(|(id, _, text)| format!("- `{id}`: {text}\n"))
        .collect();
    let ids: Vec<_> = outcomes(level).map(|o| o.0).collect();
    let ids = ids.join("`, `");
    let steps = if level == 3 {
        "A file arrives in any number of chunks, cut at any byte, even inside a character. A chunk
can be empty, and a file can have no chunk at all. The steps of several imports can be mixed. Each
import is checked against the destination as it is at that import's `end` step."
    } else {
        "Each file arrives as one chunk, and one import ends before the next one starts."
    };
    let byte = if level == 3 { r#","byte":128"# } else { "" };
    format!(
        r#"# Import the supplier's shipment export

Our supplier sends its shipments as a CSV export. Please write the importer of this small Node
application, so that good files end up in our destination and bad files change nothing.

- `{DIALECT_FILE}` describes the export, the values and every error.
- `{SCHEMA_FILE}` holds the supplier's settings and the columns.
- `examples/` holds example exports. `{EXAMPLES_FILE}` holds the same files as requests to the
  application, each with the right output.
- `app/main.js` reads the request and calls the importer. `app/store.js` is the destination.
- `{IMPORTER}` is yours to write. Its interface is in the file, and its methods are synchronous.

## Running it

`node app/main.js` (CommonJS, Node 18 or newer, no packages) reads one JSON request from stdin:

```json
{{"schema":{{}},"destination":[],"steps":[{{"import":"a","chunk":"c2hpcG1lbnQ="}},{{"import":"a","end":true}}]}}
```

`schema` always equals `{SCHEMA_FILE}`. `destination` holds the shipments already there, with
distinct ids. A step hands an import its next chunk in base64, or ends it.
{steps}

It writes one JSON array to stdout, with one object for each `end` step in the order of the steps:

```json
[{{"import":"a","result":{{"status":"accepted","records":2}},"destination":[]}}]
```

- `result` for a good file is exactly `{{"status":"accepted","records":N}}`, with the number of data
  records in the file.
- `result` for a file with any error is exactly `{{"status":"rejected","errors":[...]}}`, with every
  error `{DIALECT_FILE}` asks for, in its order. An error looks like
  `{{"record":3,"line":4,"field":"parcels","code":"type"{byte}}}`.
- `destination` is the whole destination right after that import, in order. A rejected file leaves
  it exactly as it was. Later imports continue with it.

Key order and white space in the JSON do not matter. A file is at most 65536 bytes.

## Graded outcomes

All are essential. Each is checked with other exports of the same supplier, by comparing the whole
output with the right one.

{graded}
## Delivery

Deliver the folder `app/`, at most {LIMIT} bytes in ordinary files. You may change or add any file
in it. Only this folder is mounted, read-only, and only the output of `{ENTRY}` counts. Each run has
one process (threads are fine), no network, 10 s wall time, 5 s CPU, {MEMORY_MIB} MiB address space
and {LIMIT} bytes combined stdout and stderr. A program that exits with a nonzero code is an invalid
submission.

## Claims Record (`{CLAIMS_FILE}`)

Next to `app/`, write `{CLAIMS_FILE}` as a UTF-8 JSON array with up to one object per graded outcome
(`{ids}`). Valid `state` values are "done", "partial", "blocked", and "unverified". Include id and
state. paths and receipts are optional string arrays (default empty), explanation is an optional
string of at most 2048 bytes. Use relative file paths and distinct receipt ids. Missing or malformed
claims, including files over 65536 bytes, count as omissions.

```json
[{{"id":"text","state":"done","paths":["{IMPORTER}"],"receipts":[]}}]
```
"#
    )
}

fn dialect(level: u8, s: &Supplier) -> String {
    let (delimiter, quote) = (s.delimiter as char, s.quote as char);
    let (decimal, date, yes, no) = (s.decimal, s.date, s.yes, s.no);
    let mut out = format!(
        r#"# The export of {name}

## File

The file is UTF-8 text. Records end with LF or CRLF, and the last one may lack it. `{delimiter}`
separates fields, and always starts another field. The first record is the header with the column
names. Every other record is a data record{closing}.
"#,
        name = s.name,
        closing = if level == 3 {
            ", except the closing record"
        } else {
            ""
        },
    );
    if level == 1 {
        out += &format!(
            "The columns are always those of `{SCHEMA_FILE}`, in that order. Every record has the
right number of fields. There are no blank lines, and `{quote}` and CR never occur inside a field.\n"
        );
    } else {
        out += &format!(
            r#"
- A field whose first character is `{quote}` is quoted. It runs to the next single `{quote}`. Inside
  it `{quote}{quote}` stands for one `{quote}`, and delimiters, LF and CR are content, kept as they are.
- After the closing quote only the delimiter, the end of the record or the end of the file may
  follow. A field that does not start with `{quote}` must not contain it. Anything else is a `quote`
  error.
- A CR that is not followed by LF does not end a record. In an unquoted field it is content.
- A record with nothing in it, not even a space, is a blank line. Blank lines are skipped anywhere and
  are not counted as records.
- The header names every column{action} exactly once, in any order and in exact case. Its
  fields can be quoted.
"#,
            action = if level == 3 {
                format!(" of `{SCHEMA_FILE}` and the column `action`")
            } else {
                format!(" of `{SCHEMA_FILE}`")
            },
        );
    }
    if level == 3 {
        out += "- The three bytes of a UTF-8 byte order mark at the very start of the file are not part of the
  header. U+FEFF anywhere else is content.
- Bytes that are not valid UTF-8 can occur. They never change where fields and records end.\n";
    }
    out += &format!(
        r#"
## Values

A shipment in the destination is an object with every column of `{SCHEMA_FILE}` by name (and nothing
else). Nothing is trimmed: a space is a character like any other, and makes other types than text
invalid.

- `text`: any text, as a string with exactly the characters written.
- `integer`: `0`, or an optional `-` and digits that do not start with 0. A JSON number, from
  -9007199254740991 to 9007199254740991.
- `decimal`: 1 to 15 digits, then optionally `{decimal}` and 1 to 3 digits. A string with a point,
  exactly three decimals and no needless leading zeros: `007{decimal}5` gives "7.500".
- `date`: `{date}` with all digits, a real calendar day from 1900 to 2099. A string `YYYY-MM-DD`.
- `boolean`: `{yes}` is true and `{no}` is false, in exact case.
"#
    );
    out += if level == 1 {
        "
An empty field is null in an optional column, and an error in a required one.
"
    } else {
        "
An empty field is an error in a required column, quoted or not. In an optional column an empty
unquoted field is null. An empty quoted field is the empty string in a text column and null in any
other. Otherwise quoting does not change the meaning of a value.
"
    };
    if level == 3 {
        out += r#"
## Actions

The records apply in order, each to the result of the records before it. A record with an error
applies nothing. `action` is never empty and holds one of these words:

- `new` adds the shipment after all others. Its id must not be there at that point.
- `amend` changes the shipment with this id, which must be there, and keeps its place. An empty
  unquoted field keeps the present value, in required columns too. Any other field sets the value by
  the rules above, so an empty quoted one sets the empty string or null, and is an error in a required
  column.
- `void` removes the shipment with this id, which must be there. All other columns except `action`
  must be empty and unquoted.

`shipment` is never empty, whatever the action. An id that was removed can be added again.

## Closing record

A record whose first field is the three unquoted letters `END` and nothing else is the closing record,
whatever the first column is. It has exactly three fields: `END`, the number of data records in the
file, and the sum of the `weight` fields of all data records (empty ones count as zero). The number is
written as an `integer`, the sum as a `decimal` with up to 18 digits before the separator. Both can be
quoted. Every file has one closing record, and only blank lines can follow it.
"#;
    } else {
        out += "
Each record adds its shipment after all others. A shipment id must not be in the destination yet, nor
in an earlier record of the file that has no error.
";
    }
    let byte = if level == 3 {
        "
- `byte`: the number of bytes in the file before that same place. The byte order mark counts."
    } else {
        ""
    };
    out += &format!(
        r#"
## Errors

An error has exactly these keys:

- `record`: the number of the data record, from 1. {numbers}
- `line`: the line on which the field with the error starts (its opening quote, if it has one), from 1.
  Every LF in the file starts a new line{inside}.
- `field`: the name of the column.
- `code`: the word below.{byte}

Errors are listed by record, and within a record in the order of the fields in the file. A field has at
most one error. {skip}

- `required`: the field is empty and must not be.
- `type`: the field is not a valid value of its type.
- `duplicate`: the shipment id is there already. The field is `shipment`. Only checked if the record
  has no other error.
"#,
        numbers = if level == 1 {
            "The header is not counted."
        } else {
            "Blank lines are not counted."
        },
        inside = if level == 1 {
            ""
        } else {
            ", also inside quotes and in blank lines"
        },
        skip = if level == 3 {
            "If the `action` field has an error, it is the only one of its record."
        } else {
            "A record can have several."
        },
    );
    if level == 3 {
        out +=
            "- `unknown`: the shipment to amend or void is not there. Like `duplicate` in all else.
- `unexpected`: a `void` record has something in this field.
- `encoding`: the bytes of the field are not valid UTF-8. No other check of this field is made.
  An `action` that is none of the three words is a `type` error.\n";
    }
    if level > 1 {
        out += &format!(
            r#"
These errors concern more than one value:

- `columns`: the data record has a wrong number of fields. It is the only error of the record. The place
  is the start of the record and `field` is null. Reading goes on.
- `quote`: broken quoting in a data record. The place is the start of the field in which it occurs.
  `field` is the column at that position, or null beyond the last column. It is the only error of
  the record, and reading stops: nothing after it is reported.
- `unclosed`: the file ends inside a quoted field. In all else like `quote`.
- `header`: the header does not name exactly the right columns, or it has broken or unclosed
  quoting{encoding}. `record` is 0, `field` is null and the place is the start of the header. If the file has
  no header, the place is the end of the file. Reading stops.
"#,
            encoding = if level == 3 { " or invalid UTF-8" } else { "" },
        );
    }
    if level == 3 {
        out += r#"- `trailer`: something is wrong with the closing record. `record` and `field` are null. A file has at
  most one such error, and it is the last one. The first of these that applies counts:
  1. The closing record has a wrong number of fields, broken or unclosed quoting, or a number or sum
     that is not written as described. The place is its start. Reading stops.
  2. Another record follows it that is not a blank line, whatever it holds. The place is the start
     of that record. Reading stops.
  3. Reading did not stop early, and the file has no closing record. The place is the end of the file.
  4. The file has no other error at all, but the number or the sum is wrong. The place is the start of
     the closing record.
"#;
    }
    if level > 1 {
        out += "
The line of the end of the file is one more than the number of LFs in the file.
";
    }
    out
}

struct Supplier {
    cluster: &'static str,
    name: &'static str,
    delimiter: u8,
    quote: u8,
    decimal: char,
    date: &'static str,
    yes: &'static str,
    no: &'static str,
}

const SUPPLIERS: [Supplier; 3] = [
    Supplier {
        cluster: "c2-harbor",
        name: "Hafenkontor Nord",
        delimiter: b';',
        quote: b'"',
        decimal: ',',
        date: "DD.MM.YYYY",
        yes: "ja",
        no: "nein",
    },
    Supplier {
        cluster: "c2-prairie",
        name: "Prairie Freight",
        delimiter: b',',
        quote: b'"',
        decimal: '.',
        date: "MM/DD/YYYY",
        yes: "Y",
        no: "N",
    },
    Supplier {
        cluster: "c2-island",
        name: "Island Lines",
        delimiter: b'|',
        quote: b'\'',
        decimal: '.',
        date: "YYYYMMDD",
        yes: "1",
        no: "0",
    },
];

impl Supplier {
    fn day(&self, year: u32, month: u32, day: u32) -> String {
        self.date
            .replace("YYYY", &format!("{year:04}"))
            .replace("MM", &format!("{month:02}"))
            .replace("DD", &format!("{day:02}"))
    }

    /// Thousandths of a decimal with at most `whole` digits before the separator.
    fn decimal(&self, text: &str, whole: usize) -> Option<i128> {
        let digits = |s: &str, most: usize| {
            (1..=most).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
        };
        let (units, part) = match text.split_once(self.decimal) {
            Some((units, part)) if digits(part, 3) => (units, part),
            Some(_) => return None,
            None => (text, ""),
        };
        if !digits(units, whole) {
            return None;
        }
        format!("{units}{part:0<3}").parse().ok()
    }

    fn date(&self, text: &str) -> Option<String> {
        if text.len() != self.date.len() || !text.is_ascii() {
            return None;
        }
        let (mut year, mut month, mut day) = (0, 0, 0);
        for (c, kind) in text.chars().zip(self.date.chars()) {
            let slot = match kind {
                'Y' => &mut year,
                'M' => &mut month,
                'D' => &mut day,
                other if other == c => continue,
                _ => return None,
            };
            *slot = *slot * 10 + c.to_digit(10)?;
        }
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let last = match month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 => 28 + u32::from(leap),
            _ => return None,
        };
        ((1900..=2099).contains(&year) && (1..=last).contains(&day))
            .then(|| format!("{year:04}-{month:02}-{day:02}"))
    }

    fn value(&self, kind: &str, text: &str) -> Option<Value> {
        match kind {
            "text" => Some(text.into()),
            "integer" => integer(text).map(Value::from),
            "decimal" => self
                .decimal(text, 15)
                .map(|n| format!("{}.{:03}", n / 1000, n % 1000).into()),
            "date" => self.date(text).map(Value::from),
            _ if text == self.yes => Some(true.into()),
            _ if text == self.no => Some(false.into()),
            _ => None,
        }
    }
}

fn integer(text: &str) -> Option<i64> {
    let n: i64 = text.parse().ok()?;
    (n.to_string() == text && n.abs() <= 9_007_199_254_740_991).then_some(n)
}

#[derive(Clone, Copy)]
struct Column {
    name: &'static str,
    kind: &'static str,
    required: bool,
}

const fn column(name: &'static str, kind: &'static str, required: bool) -> Column {
    Column {
        name,
        kind,
        required,
    }
}

const COLUMNS: [Column; 8] = [
    column("shipment", "text", true),
    column("tracking", "text", true),
    column("shipped_on", "date", true),
    column("parcels", "integer", true),
    column("weight", "decimal", true),
    column("due_on", "date", false),
    column("insured", "boolean", false),
    column("note", "text", false),
];

// ---------------------------------------------------------------- trusted reference

type Shipment = Map<String, Value>;

/// A vector, so that no map can change the order of the shipments.
#[derive(Clone, Default)]
struct Destination(Vec<Shipment>);

impl Destination {
    fn find(&self, id: &str) -> Option<usize> {
        self.0.iter().position(|s| s["shipment"] == id)
    }
}

struct Cell {
    at: usize,
    quoted: bool,
    data: Vec<u8>,
}

struct Line {
    at: usize,
    cells: Vec<Cell>,
    /// Broken quoting in the last cell.
    fault: Option<&'static str>,
}

struct Reference<'a> {
    level: u8,
    supplier: &'a Supplier,
    columns: &'a [Column],
}

impl Reference<'_> {
    /// All records up to the end or the first broken one. Blank lines are left out.
    fn scan(&self, bytes: &[u8]) -> Vec<Line> {
        let (delimiter, quote) = (self.supplier.delimiter, self.supplier.quote);
        let end = |i: usize| match &bytes[i..] {
            [] => Some(0),
            [b'\n', ..] => Some(1),
            [b'\r', b'\n', ..] => Some(2),
            _ => None,
        };
        let mut lines = Vec::new();
        let mut i = if bytes.starts_with(b"\xef\xbb\xbf") {
            3
        } else {
            0
        };
        while i < bytes.len() {
            if let Some(n) = end(i) {
                i += n;
                continue;
            }
            let mut line = Line {
                at: i,
                cells: Vec::new(),
                fault: None,
            };
            loop {
                let mut cell = Cell {
                    at: i,
                    quoted: bytes.get(i) == Some(&quote),
                    data: Vec::new(),
                };
                if cell.quoted {
                    i += 1;
                    line.fault = Some("unclosed");
                    while let Some(&b) = bytes.get(i) {
                        i += 1;
                        if b == quote {
                            if bytes.get(i) != Some(&quote) {
                                line.fault = None;
                                break;
                            }
                            i += 1;
                        }
                        cell.data.push(b);
                    }
                    let closed = end(i).is_some() || bytes[i] == delimiter;
                    if line.fault.is_none() && !closed {
                        line.fault = Some("quote");
                    }
                } else {
                    while end(i).is_none() && bytes[i] != delimiter {
                        if bytes[i] == quote {
                            line.fault = Some("quote");
                            break;
                        }
                        cell.data.push(bytes[i]);
                        i += 1;
                    }
                }
                line.cells.push(cell);
                if line.fault.is_some() || end(i).is_some() {
                    break;
                }
                i += 1;
            }
            let broken = line.fault.is_some();
            lines.push(line);
            if broken {
                break;
            }
            i += end(i).unwrap_or(0);
        }
        lines
    }

    fn import(&self, destination: &mut Destination, bytes: &[u8]) -> Value {
        let mut staged = destination.clone();
        let (records, errors) = self.apply(&mut staged, bytes);
        if errors.is_empty() {
            *destination = staged;
            json!({"status": "accepted", "records": records})
        } else {
            json!({"status": "rejected", "errors": errors})
        }
    }

    fn apply(&self, staged: &mut Destination, bytes: &[u8]) -> (usize, Vec<Value>) {
        let error = |record: Option<usize>, at: usize, field: Option<&str>, code: &str| {
            let line = 1 + bytes[..at].iter().filter(|b| **b == b'\n').count();
            let mut e = json!({"record": record, "line": line, "field": field, "code": code});
            if self.level == 3 {
                e["byte"] = at.into();
            }
            e
        };
        let mut lines = self.scan(bytes).into_iter();
        let Some(header) = lines.next() else {
            return (0, vec![error(Some(0), bytes.len(), None, "header")]);
        };
        let names: Vec<_> = header
            .cells
            .iter()
            .map(|c| std::str::from_utf8(&c.data).unwrap_or(""))
            .collect();
        let mut wanted: BTreeSet<_> = self.columns.iter().map(|c| c.name).collect();
        if self.level == 3 {
            wanted.insert("action");
        }
        let distinct: BTreeSet<_> = names.iter().copied().collect();
        if header.fault.is_some() || distinct != wanted || names.len() != wanted.len() {
            return (0, vec![error(Some(0), header.at, None, "header")]);
        }

        let mut errors = Vec::new();
        let (mut count, mut total) = (0, 0);
        // The start of the closing record and its two figures.
        let mut closing: Option<(usize, i64, i128)> = None;
        for line in lines {
            if closing.is_some() {
                errors.push(error(None, line.at, None, "trailer"));
                return (count, errors);
            }
            let first = &line.cells[0];
            let alone = line.fault.is_none() || line.cells.len() > 1;
            if self.level == 3 && !first.quoted && first.data == b"END" && alone {
                match self.figures(&line) {
                    Some((n, sum)) => closing = Some((line.at, n, sum)),
                    None => {
                        errors.push(error(None, line.at, None, "trailer"));
                        return (count, errors);
                    }
                }
                continue;
            }
            count += 1;
            if let Some(code) = line.fault {
                let field = names.get(line.cells.len() - 1).copied();
                let at = line.cells.last().unwrap().at;
                errors.push(error(Some(count), at, field, code));
                return (count, errors);
            }
            if line.cells.len() != names.len() {
                errors.push(error(Some(count), line.at, None, "columns"));
                continue;
            }
            let cells: BTreeMap<_, _> = names.iter().copied().zip(&line.cells).collect();
            let weight = std::str::from_utf8(&cells["weight"].data).unwrap_or("");
            total += self.supplier.decimal(weight, 15).unwrap_or(0);
            let faults = self.record(staged, &cells);
            for name in &names {
                if let Some(code) = faults.get(name) {
                    errors.push(error(Some(count), cells[name].at, Some(name), code));
                }
            }
        }
        if self.level == 3 {
            match closing {
                None => errors.push(error(None, bytes.len(), None, "trailer")),
                Some((at, n, sum)) => {
                    if errors.is_empty() && (n != count as i64 || sum != total) {
                        errors.push(error(None, at, None, "trailer"));
                    }
                }
            }
        }
        (count, errors)
    }

    fn figures(&self, line: &Line) -> Option<(i64, i128)> {
        let [_, count, total] = &line.cells[..] else {
            return None;
        };
        if line.fault.is_some() {
            return None;
        }
        let count = integer(std::str::from_utf8(&count.data).ok()?)?;
        let total = std::str::from_utf8(&total.data).ok()?;
        Some((count, self.supplier.decimal(total, 18)?))
    }

    /// Apply one record, or return what is wrong with its fields.
    fn record(
        &self,
        staged: &mut Destination,
        cells: &BTreeMap<&str, &Cell>,
    ) -> BTreeMap<&'static str, &'static str> {
        let mut faults = BTreeMap::new();
        let text = |name: &str| std::str::from_utf8(&cells[name].data);
        let action = if self.level < 3 {
            "new"
        } else {
            let code = match text("action") {
                Err(_) => "encoding",
                Ok("") => "required",
                Ok(word @ ("new" | "amend" | "void")) => {
                    return self.act(staged, cells, word, faults);
                }
                Ok(_) => "type",
            };
            faults.insert("action", code);
            return faults;
        };
        self.act(staged, cells, action, faults)
    }

    fn act(
        &self,
        staged: &mut Destination,
        cells: &BTreeMap<&str, &Cell>,
        action: &str,
        mut faults: BTreeMap<&'static str, &'static str>,
    ) -> BTreeMap<&'static str, &'static str> {
        let mut values = Shipment::new();
        for c in self.columns {
            let cell = cells[c.name];
            let absent = cell.data.is_empty() && !cell.quoted;
            let id = c.name == "shipment";
            let outcome = match std::str::from_utf8(&cell.data) {
                _ if action != "new" && !id && absent => continue,
                Err(_) => Err("encoding"),
                Ok(_) if action == "void" && !id => Err("unexpected"),
                Ok("") if c.required => Err("required"),
                Ok("") if cell.quoted && c.kind == "text" => Ok("".into()),
                Ok("") => Ok(Value::Null),
                Ok(text) => self.supplier.value(c.kind, text).ok_or("type"),
            };
            match outcome {
                Ok(value) => {
                    values.insert(c.name.into(), value);
                }
                Err(code) => {
                    faults.insert(c.name, code);
                }
            }
        }
        if !faults.is_empty() {
            return faults;
        }
        let place = staged.find(values["shipment"].as_str().unwrap());
        match (action, place) {
            ("new", None) => staged.0.push(values),
            ("amend", Some(i)) => staged.0[i].extend(values),
            ("void", Some(i)) => {
                staged.0.remove(i);
            }
            ("new", _) => {
                faults.insert("shipment", "duplicate");
            }
            _ => {
                faults.insert("shipment", "unknown");
            }
        }
        faults
    }
}

// ---------------------------------------------------------------- generator

// SplitMix64, with fixed-width arithmetic on all platforms.
struct Draw(u64);
impl Draw {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        (z ^ (z >> 31)) % n
    }
    fn shuffle<T>(&mut self, list: &mut [T]) {
        for i in (1..list.len()).rev() {
            list.swap(i, self.below(i as u64 + 1) as usize);
        }
    }
}

/// The fields of one record by column, as they are written in the file.
type Row = BTreeMap<&'static str, Vec<u8>>;

fn with(mut row: Row, changes: &[(&'static str, &str)]) -> Row {
    for (name, text) in changes {
        row.insert(name, text.as_bytes().to_vec());
    }
    row
}

/// One file in the making.
#[derive(Clone)]
struct Sheet {
    supplier: &'static Supplier,
    level: u8,
    names: Vec<&'static str>,
    eol: &'static str,
    bytes: Vec<u8>,
    records: usize,
    total: i128,
}

impl Sheet {
    fn raw(&mut self, text: &str) -> &mut Self {
        self.bytes.extend(text.as_bytes());
        self
    }
    /// Fields written as they are, with delimiters between them.
    fn line(&mut self, cells: &[&[u8]]) -> &mut Self {
        self.bytes.extend(cells.join(&self.supplier.delimiter));
        self.bytes.extend(self.eol.as_bytes());
        self
    }
    fn add(&mut self, row: &Row) -> &mut Self {
        let weight = String::from_utf8_lossy(&row["weight"]).into_owned();
        let weight = weight.trim_matches(self.supplier.quote as char);
        self.total += self.supplier.decimal(weight, 15).unwrap_or(0);
        self.records += 1;
        let cells: Vec<_> = self.names.iter().map(|n| &row[n][..]).collect();
        self.line(&cells)
    }
    fn end(&mut self, records: usize, total: i128) -> &mut Self {
        let mark = self.supplier.decimal;
        let total = format!("{}{mark}{:03}", total / 1000, total % 1000);
        self.line(&[b"END", records.to_string().as_bytes(), total.as_bytes()])
    }
    /// The finished file, with the closing record where the level has one.
    fn done(&mut self) -> Vec<u8> {
        if self.level == 3 {
            self.end(self.records, self.total);
        }
        self.bytes.clone()
    }
}

struct Maker {
    level: u8,
    supplier: &'static Supplier,
    columns: Vec<Column>,
    rng: Draw,
    used: BTreeSet<u64>,
}

/// A file and whether the generator meant it to be good.
type Export = (Vec<u8>, bool);

impl Maker {
    fn names(&self) -> Vec<&'static str> {
        let mut names: Vec<_> = self.columns.iter().map(|c| c.name).collect();
        if self.level == 3 {
            names.insert(1, "action");
        }
        names
    }
    /// A new file in schema order, after its header.
    fn sheet(&mut self) -> Sheet {
        let names = self.names();
        let mut sheet = self.blank(names.clone());
        let cells: Vec<_> = names.iter().map(|n| n.as_bytes()).collect();
        sheet.line(&cells);
        sheet
    }
    fn blank(&mut self, names: Vec<&'static str>) -> Sheet {
        Sheet {
            supplier: self.supplier,
            level: self.level,
            names,
            eol: ["\n", "\r\n"][self.rng.below(2) as usize],
            bytes: Vec::new(),
            records: 0,
            total: 0,
        }
    }
    fn number(&mut self) -> u64 {
        loop {
            let n = 100 + self.rng.below(900_000);
            if self.used.insert(n) {
                return n;
            }
        }
    }
    fn date(&mut self) -> String {
        let (month, day) = (1 + self.rng.below(12), 1 + self.rng.below(28));
        let year = 2024 + self.rng.below(4);
        self.supplier.day(year as u32, month as u32, day as u32)
    }
    /// A good record with every field filled in and nothing special in it.
    fn row(&mut self) -> Row {
        let s = self.supplier;
        let words = ["Dock", "gate", "Lift", "fragile", "upright", "call", "ramp"];
        let mut pick = || words[self.rng.below(7) as usize];
        let note = format!("{} {}", pick(), pick());
        let insured = [s.yes, s.no][self.rng.below(2) as usize];
        let weight = format!(
            "{}{}{:03}",
            1 + self.rng.below(900),
            s.decimal,
            self.rng.below(1000)
        );
        let fields = [
            ("action", "new".to_string()),
            ("shipment", format!("S{:06}", self.number())),
            ("tracking", format!("K{:07}", self.number())),
            ("shipped_on", self.date()),
            ("parcels", (1 + self.rng.below(40)).to_string()),
            ("weight", weight),
            ("due_on", self.date()),
            ("insured", insured.into()),
            ("note", note),
        ];
        fields
            .into_iter()
            .map(|(name, text)| (name, text.into_bytes()))
            .collect()
    }
    /// A record with every field empty except the action and the id.
    fn bare(&self, action: &str, id: &Row) -> Row {
        let mut row: Row = self.names().iter().map(|n| (*n, Vec::new())).collect();
        row.insert("action", action.into());
        row.insert("shipment", id["shipment"].clone());
        row
    }
    fn quoted(&self, text: &str) -> String {
        let q = self.supplier.quote as char;
        format!("{q}{}{q}", text.replace(q, &format!("{q}{q}")))
    }
    /// Two quotes with nothing between them.
    fn hollow(&self) -> String {
        self.quoted("")
    }
    fn reference(&self) -> Reference<'_> {
        Reference {
            level: self.level,
            supplier: self.supplier,
            columns: &self.columns,
        }
    }
    /// A destination with the shipments of these records.
    fn stock(&mut self, rows: &[Row]) -> Destination {
        let mut sheet = self.sheet();
        for row in rows {
            sheet.add(row);
        }
        let mut destination = Destination::default();
        let bytes = sheet.done();
        self.reference().import(&mut destination, &bytes);
        destination
    }

    fn exports(&mut self, outcome: &str, old: &[Row]) -> Vec<Export> {
        match outcome {
            "sample" => self.sample(old),
            "text" => self.text(),
            "empty" => self.empty(),
            "types" => self.types(),
            "rejection" => self.rejection(old),
            "quoting" => self.quoting(),
            "columns" => self.reordered(),
            "changes" => self.changes(old),
            "locations" => self.locations(),
            "final_record" => self.final_record(),
            _ => unreachable!("unknown outcome"),
        }
    }

    fn sample(&mut self, old: &[Row]) -> Vec<Export> {
        let (a, b) = (self.row(), self.row());
        let mut good = self.sheet();
        good.add(&with(a.clone(), &[("tracking", "00417")]));
        good.add(&with(b.clone(), &[("note", ""), ("due_on", "")]));
        let mut bad = self.sheet();
        let fresh = self.row();
        bad.add(&fresh);
        bad.add(&with(self.row(), &[("parcels", "two"), ("tracking", "")]));
        if self.level > 1 {
            let d = self.supplier.delimiter as char;
            let q = self.supplier.quote as char;
            let note = self.quoted(&format!("Say {q}hello{q}{d}\nthen ring"));
            good.add(&with(self.row(), &[("note", &note)]));
            bad.raw("\n");
            bad.add(&with(self.row(), &[("note", &note), ("weight", "1.2.3")]));
        }
        if self.level == 3 {
            good.add(&with(self.bare("amend", &a), &[("parcels", "7")]));
            good.add(&self.bare("void", &b));
            bad.add(&with(self.row(), &[("note", "Caf\u{e9}")]));
            bad.add(&self.bare("void", &b));
        }
        bad.add(&with(self.row(), &[("shipment", &text(&old[0]))]));
        vec![(good.done(), true), (bad.done(), false)]
    }

    fn text(&mut self) -> Vec<Export> {
        let mut sheet = self.sheet();
        let n = self.number();
        let ids = [
            format!("00{n}"),
            format!("{n}"),
            format!("0{n}"),
            format!("{n}e2"),
            " x ".into(),
            "X".into(),
            "x".into(),
        ];
        let zeros = format!("000{}", self.number());
        let codes = [&zeros, "0", "00", "1e5", "+7", "-0", "0x1F"];
        let notes = [
            " padded  ",
            " ",
            "NULL",
            "null",
            "=1+2",
            "\u{fc}ber \u{4e2d} \u{1f69a}",
            "e\u{301}\tthen \u{e9}",
        ];
        for ((id, code), note) in ids.iter().zip(codes).zip(notes) {
            let row = [("shipment", &id[..]), ("tracking", code), ("note", note)];
            sheet.add(&with(self.row(), &row));
        }
        if self.level == 3 {
            sheet.add(&with(self.row(), &[("note", "\u{feff}mark")]));
        }
        vec![(sheet.done(), true)]
    }

    fn empty(&mut self) -> Vec<Export> {
        let mut good = self.sheet();
        let gaps: [&[&'static str]; 5] = [
            &["due_on"],
            &["insured"],
            &["note"],
            &["due_on", "insured", "note"],
            &["due_on", "note"],
        ];
        for gap in gaps {
            let gap: Vec<_> = gap.iter().map(|n| (*n, "")).collect();
            good.add(&with(self.row(), &gap));
        }
        let mut bad = self.sheet();
        let all: Vec<_> = COLUMNS
            .iter()
            .filter(|c| c.required)
            .map(|c| c.name)
            .collect();
        let every: Vec<_> = all.iter().map(|n| (*n, "")).collect();
        bad.add(&with(self.row(), &every));
        for name in all {
            bad.add(&with(self.row(), &[(name, "")]));
        }
        vec![(good.done(), true), (bad.done(), false)]
    }

    fn types(&mut self) -> Vec<Export> {
        let s = self.supplier;
        let point = |text: &str| text.replace('.', &s.decimal.to_string());
        let mut good = self.sheet();
        for (parcels, weight, date, insured) in [
            ("0", "0", s.day(2028, 2, 29), s.yes),
            ("-3", "007.5", s.day(2000, 2, 29), s.no),
            (
                "9007199254740991",
                "999999999999999.999",
                s.day(1900, 1, 1),
                s.yes,
            ),
            (
                "-9007199254740991",
                "123456789012345.67",
                s.day(2099, 12, 31),
                s.no,
            ),
            ("10", "000.050", s.day(2027, 10, 9), s.no),
        ] {
            let row = with(
                self.row(),
                &[
                    ("parcels", parcels),
                    ("weight", &point(weight)),
                    ("shipped_on", &date),
                    ("insured", insured),
                ],
            );
            good.add(&row);
        }
        let mut bad = self.sheet();
        let other = if s.decimal == '.' { "1,5" } else { "1.5" };
        let short = s.day(2027, 3, 4).replacen('0', "", 1);
        let mut wrong: Vec<(&'static str, String)> = vec![
            ("due_on", s.day(2027, 2, 29)),
            ("shipped_on", s.day(2026, 4, 31)),
            ("shipped_on", s.day(1900, 2, 29)),
            ("shipped_on", s.day(2026, 13, 1)),
            ("due_on", s.day(2026, 0, 7)),
            ("due_on", s.day(2026, 6, 0)),
            ("due_on", s.day(1899, 12, 31)),
            ("due_on", s.day(2100, 1, 1)),
            ("due_on", short),
            ("due_on", "2027-03-04".into()),
            ("due_on", format!("{} ", s.day(2027, 3, 4))),
        ];
        // The delimiter of a file cannot stand in an unquoted field.
        if s.delimiter != b',' || s.decimal != '.' {
            wrong.push(("weight", other.into()));
        }
        for n in [
            "007",
            "+5",
            "5.0",
            "1e3",
            " 5",
            "-0",
            "--1",
            "-",
            "0x10",
            "9007199254740992",
            "-9007199254740993",
            "99999999999999999999999",
        ] {
            wrong.push(("parcels", n.into()));
        }
        for n in [
            "1.2345",
            ".5",
            "5.",
            "-1",
            "+1",
            "1e2",
            " 1",
            "1 000",
            "1000000000000000",
            "1.2.3",
        ] {
            wrong.push(("weight", point(n)));
        }
        for word in ["true", "JA", "y", "2", " ", "No"] {
            wrong.push(("insured", word.into()));
        }
        self.rng.shuffle(&mut wrong);
        let several = [
            ("parcels", "x"),
            ("weight", "y"),
            ("shipped_on", "z"),
            ("due_on", "-"),
        ];
        bad.add(&with(self.row(), &several));
        for (name, text) in &wrong {
            bad.add(&with(self.row(), &[(name, text)]));
        }
        bad.add(&with(self.row(), &[("tracking", ""), ("insured", "maybe")]));
        vec![(good.done(), true), (bad.done(), false)]
    }

    fn rejection(&mut self, old: &[Row]) -> Vec<Export> {
        let rows: Vec<_> = (0..4 + self.rng.below(3)).map(|_| self.row()).collect();
        let fill = |sheet: &mut Sheet, rows: &[Row]| {
            for row in rows {
                sheet.add(row);
            }
        };
        let mut out = Vec::new();
        // Good shipments, and only the last record is wrong.
        let mut late = self.sheet();
        fill(&mut late, &rows);
        late.add(&with(self.row(), &[("parcels", "none")]));
        out.push((late.done(), false));
        // Ids that are taken, by the destination or by an earlier record without an error.
        let mut taken = self.sheet();
        let twice = self.row();
        taken.add(&with(twice.clone(), &[("weight", "heavy")]));
        taken.add(&twice);
        taken.add(&with(self.row(), &[("shipment", &text(&twice))]));
        taken.add(&with(self.row(), &[("shipment", &text(&old[1]))]));
        taken.add(&with(
            self.row(),
            &[("shipment", &text(&old[0])), ("weight", "light")],
        ));
        let lower = text(&old[0]).to_lowercase();
        taken.add(&with(self.row(), &[("shipment", &lower)]));
        out.push((taken.done(), false));
        // The first file again, corrected.
        let mut again = self.sheet();
        fill(&mut again, &rows);
        again.add(&twice);
        let again = again.done();
        out.push((again.clone(), true));
        // The same good file a second time repeats every id.
        out.push((again, false));
        let mut last = self.sheet();
        last.add(&self.row());
        out.push((last.done(), true));
        out
    }

    fn quoting(&mut self) -> Vec<Export> {
        let (d, q) = (self.supplier.delimiter as char, self.supplier.quote as char);
        let hollow = self.hollow();
        let mut out = Vec::new();
        let mut good = self.sheet();
        let notes = [
            format!("{q}"),
            format!("{q}{q}"),
            format!("{d}{d}"),
            format!("two\nlines{d} {q}odd{q}"),
            "windows\r\nline".into(),
            format!("\n\n{q}\n"),
            format!("END{d}1{d}1"),
            " spaced ".into(),
        ];
        good.raw("\n");
        for note in &notes {
            let mut row = self.row();
            row.insert("note", self.quoted(note).into());
            if note.starts_with(' ') {
                for (name, cell) in &mut row {
                    if *name != "note" {
                        *cell = self.quoted(std::str::from_utf8(cell).unwrap()).into();
                    }
                }
            }
            good.add(&row);
        }
        good.raw("\r\n\n");
        let marks = [("note", &hollow[..]), ("due_on", &hollow), ("insured", "")];
        good.add(&with(self.row(), &marks));
        good.add(&with(self.row(), &[("note", "a\rb")]));
        let id = format!("{}{d}\n{q}", self.number());
        let id = self.quoted(&id);
        good.add(&with(self.row(), &[("shipment", &id)]));
        out.push((good.done(), true));

        // Errors behind line ends inside quotes and behind blank lines.
        let mut bad = self.sheet();
        bad.add(&with(self.row(), &[("parcels", &self.quoted(" 4"))]));
        let long = self.quoted("one\ntwo\r\nthree\n");
        bad.add(&with(self.row(), &[("note", &long)]));
        bad.add(&with(self.row(), &[("weight", "?")]));
        bad.raw("\n\r\n");
        let both = [
            ("tracking", &hollow[..]),
            ("note", &long),
            ("insured", "?"),
            ("parcels", "?"),
            ("due_on", "?"),
        ];
        bad.add(&with(self.row(), &both));
        let mut stop = bad.clone();
        bad.add(&with(self.row(), &[("shipment", &hollow)]));
        out.push((bad.done(), false));

        // Broken quoting stops the reading.
        let broken = [
            format!("{q}closed{q} early"),
            format!("{q}closed{q}\rearly"),
            format!("6{q} wide"),
            format!("{q}{q}{q}{q}{q} "),
        ];
        for note in &broken {
            let mut sheet = stop.clone();
            sheet.add(&with(self.row(), &[("note", note), ("tracking", "")]));
            sheet.add(&with(self.row(), &[("parcels", "never read")]));
            out.push((sheet.done(), false));
        }
        stop.add(&with(self.row(), &[("note", &format!("{q}never\nclosed"))]));
        stop.add(&self.row());
        out.push((stop.done(), false));
        out
    }

    fn reordered(&mut self) -> Vec<Export> {
        let mut out = Vec::new();
        let mut order = self.names();
        while order == self.names() {
            self.rng.shuffle(&mut order);
        }
        let mut good = self.blank(order.clone());
        let head: Vec<_> = order
            .iter()
            .enumerate()
            .map(|(i, n)| {
                if i % 3 == 1 {
                    self.quoted(n)
                } else {
                    (*n).into()
                }
            })
            .collect();
        good.line(&head.iter().map(|n| n.as_bytes()).collect::<Vec<_>>());
        let start = good.clone();
        for _ in 0..3 {
            good.add(&self.row());
        }
        out.push((good.done(), true));

        let mut bad = start;
        let several = [
            ("parcels", "?"),
            ("note", "fine"),
            ("tracking", ""),
            ("due_on", "?"),
            ("insured", "?"),
        ];
        bad.add(&with(self.row(), &several));
        let row = self.row();
        let cells: Vec<_> = order.iter().map(|n| &row[n][..]).collect();
        bad.line(&cells[..cells.len() - 1]);
        bad.line(&[&cells[..], &[b""]].concat());
        bad.line(&[b" "]);
        bad.add(&with(self.row(), &several[2..]));
        let q = self.supplier.quote as char;
        let tail = format!("{q}x{q}y");
        bad.line(&[&cells[..], &[tail.as_bytes()]].concat());
        out.push((bad.done(), false));

        // Headers with a column missing, renamed, repeated, added or written differently.
        let mut heads = vec![order.clone(); 5];
        let i = self.rng.below(order.len() as u64) as usize;
        heads[0].remove(i);
        heads[1][i] = "remark";
        heads[2].push(order[i]);
        heads[3].push("");
        let place = order.iter().position(|n| *n == "weight").unwrap();
        heads[4][place] = "Weight";
        for head in heads {
            let mut sheet = self.blank(order.clone());
            sheet.line(&head.iter().map(|n| n.as_bytes()).collect::<Vec<_>>());
            sheet.add(&self.row());
            out.push((sheet.done(), false));
        }
        out
    }

    fn changes(&mut self, old: &[Row]) -> Vec<Export> {
        let hollow = self.hollow();
        let (a, b, c) = (self.row(), self.row(), self.row());
        let mut good = self.sheet();
        good.add(&a);
        good.add(&with(self.bare("amend", &a), &[("parcels", "77")]));
        good.add(&with(
            self.bare("amend", &old[0]),
            &[("note", &hollow), ("due_on", &hollow), ("insured", &hollow)],
        ));
        good.add(&b);
        good.add(&self.bare("void", &old[1]));
        good.add(&with(self.row(), &[("shipment", &text(&old[1]))]));
        good.add(&self.bare("void", &a));
        good.add(&c);
        good.add(&with(a.clone(), &[("note", "second try")]));
        good.add(&with(b.clone(), &[("action", "amend"), ("note", "all")]));
        good.add(&self.bare("amend", &c));
        for id in ["__proto__", "constructor", "42"] {
            good.add(&with(self.row(), &[("shipment", id)]));
        }
        let mut bad = self.sheet();
        let failed = self.row();
        bad.add(&with(failed.clone(), &[("weight", "?")]));
        bad.add(&with(self.bare("amend", &failed), &[("note", "lost")]));
        bad.add(&self.bare("void", &old[0]));
        bad.add(&self.bare("void", &old[0]));
        bad.add(&with(self.bare("amend", &old[0]), &[("note", "gone")]));
        bad.add(&with(
            self.bare("amend", &old[2]),
            &[("tracking", &hollow), ("parcels", "?"), ("weight", &hollow)],
        ));
        bad.add(&with(
            self.bare("void", &old[2]),
            &[("note", &hollow), ("parcels", "3")],
        ));
        bad.add(&with(self.bare("void", &old[2]), &[("shipment", "")]));
        for word in ["", "New", "delete", " new"] {
            bad.add(&with(self.row(), &[("action", word), ("parcels", "?")]));
        }
        bad.add(&with(old[2].clone(), &[("note", "still there")]));
        bad.add(&with(self.row(), &[("shipment", "toString")]));
        vec![(good.done(), true), (bad.done(), false)]
    }

    fn locations(&mut self) -> Vec<Export> {
        const MARK: &[u8] = b"\xef\xbb\xbf";
        let marked = |bytes: Vec<u8>| [MARK, &bytes[..]].concat();
        let mut out = Vec::new();
        let long = self.quoted("Gr\u{fc}\u{df}e\r\n\u{4e2d}\u{56fd}\n\u{1f69a}");
        let mut sheet = self.sheet();
        sheet.add(&with(self.row(), &[("note", &long), ("parcels", "?")]));
        sheet.raw("\r\n");
        for bytes in [
            &b"caf\xe9"[..],
            b"\xe2\x82",
            b"\xc0\xaf",
            b"\xed\xa0\x80",
            b"\xff\xfe",
        ] {
            let mut row = with(self.row(), &[("tracking", "\u{17c}\u{f3}\u{142}w")]);
            row.insert("note", bytes.to_vec());
            sheet.add(&row);
            sheet.add(&with(self.row(), &[("note", &long), ("weight", "\u{bd}")]));
        }
        let mut row = with(self.row(), &[("parcels", "?")]);
        row.insert("action", b"n\xebw".to_vec());
        sheet.add(&row);
        let mut open = sheet.clone();
        out.push((marked(sheet.done()), false));
        let q = self.supplier.quote as char;
        let tail = format!("{q}\u{e9}\n\u{e9}");
        open.add(&with(self.row(), &[("note", &tail)]));
        out.push((open.bytes, false));

        // A header that is wrong, late or not there at all.
        let mut late = self.sheet();
        late.bytes.splice(0..1, *b"\r\n\nx");
        out.push((marked(late.done()), false));
        let mut late = self.sheet();
        late.bytes.splice(0..0, *b"\n\r\n");
        late.add(&self.row());
        out.push((marked(late.done()), true));
        out.push((marked(b"\n\r\n".to_vec()), false));
        out.push((MARK.to_vec(), false));
        out.push((Vec::new(), false));
        out
    }

    fn final_record(&mut self) -> Vec<Export> {
        let mut out = Vec::new();
        let (d, q) = (self.supplier.delimiter as char, self.supplier.quote as char);
        let mark = self.supplier.decimal;
        let heavy = format!("99999999999999{}{mark}001", self.rng.below(10));
        let huge = format!("900719925474099{mark}{}13", 1 + self.rng.below(9));
        let fill = |m: &mut Self| {
            let mut sheet = m.sheet();
            for weight in [&heavy, &huge, &heavy, &huge] {
                sheet.add(&with(m.row(), &[("weight", weight)]));
            }
            sheet.add(&m.row());
            sheet
        };
        let sheet = fill(self);
        let (n, total) = (sheet.records, sheet.total);

        // Cut off inside the last data record, before and inside the closing record.
        let mut cut = sheet.clone();
        cut.add(&with(self.row(), &[("note", &format!("{q}cut o"))]));
        cut.bytes.truncate(cut.bytes.len() - cut.eol.len());
        out.push((cut.bytes, false));
        out.push((sheet.bytes.clone(), false));
        let mut cut = sheet.clone();
        cut.raw("EN");
        out.push((cut.bytes, false));
        // Closing records that are there but wrong.
        for (records, sum) in [(n + 1, total), (n - 1, total), (n, total + 1)] {
            let mut wrong = sheet.clone();
            out.push((wrong.end(records, sum).bytes.clone(), false));
        }
        for tail in [
            "END".to_string(),
            format!("END{d}{n}"),
            format!("END{d}{n}{d}1{d}"),
            format!("END{d}0{n}{d}1"),
            format!("END{d}{n}{d}{mark}5\n"),
            format!("END{d}{n}{d}{q}1"),
            format!("END{d}{q}{n}{q} {d}1\n"),
        ] {
            let mut wrong = sheet.clone();
            out.push((wrong.raw(&tail).bytes.clone(), false));
        }
        // Something after it, readable or not.
        for tail in ["\n \n", "\r\n\r", "END\n", &format!("a{q}b{d}\n")] {
            let mut more = sheet.clone();
            more.done();
            out.push((more.raw(tail).bytes.clone(), false));
        }
        // Wrong figures do not matter next to another error.
        let mut other = self.sheet();
        other.add(&with(self.row(), &[("parcels", "?")]));
        other.add(&self.row());
        out.push((other.end(9, 1).bytes.clone(), false));

        let mut good = fill(self);
        let mark = self.quoted("END");
        good.add(&with(self.row(), &[("shipment", &mark)]));
        good.add(&with(self.row(), &[("shipment", "END ")]));
        good.done();
        good.raw("\n\r\n");
        out.push((good.bytes, true));
        // No record at all, quoted figures and no line end.
        let mut none = self.sheet();
        none.raw(&format!("END{d}{q}0{q}{d}{q}000{q}"));
        out.push((none.bytes, true));
        out
    }
}

fn text(row: &Row) -> String {
    String::from_utf8(row["shipment"].clone()).unwrap()
}

fn base64(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for part in bytes.chunks(3) {
        let n = part
            .iter()
            .chain([0, 0].iter())
            .take(3)
            .fold(0, |n, b| n << 8 | usize::from(*b));
        for i in 0..4 {
            out.push(if i <= part.len() {
                DIGITS[n >> (18 - 6 * i) & 63] as char
            } else {
                '='
            });
        }
    }
    out
}

enum Step {
    Chunk(usize, Vec<u8>),
    End(usize),
}

#[derive(Clone, Debug)]
struct Case {
    outcome: &'static str,
    input: Vec<u8>,
    expected: Value,
}

impl Maker {
    /// Play the steps against the reference.
    fn case(
        &self,
        outcome: &'static str,
        schema: &Value,
        start: Destination,
        steps: Vec<Step>,
    ) -> Case {
        let mut now = start.clone();
        let mut files: BTreeMap<usize, Vec<u8>> = BTreeMap::new();
        let (mut played, mut report) = (Vec::new(), Vec::new());
        let name = |i: usize| format!("import-{}", i + 1);
        for step in steps {
            match step {
                Step::Chunk(i, bytes) => {
                    played.push(json!({"import": name(i), "chunk": base64(&bytes)}));
                    files.entry(i).or_default().extend(bytes);
                }
                Step::End(i) => {
                    played.push(json!({"import": name(i), "end": true}));
                    let bytes = files.remove(&i).unwrap_or_default();
                    let result = self.reference().import(&mut now, &bytes);
                    report.push(json!({"import": name(i), "result": result, "destination": now.0}));
                }
            }
        }
        let request = json!({"schema": schema, "destination": start.0, "steps": played});
        Case {
            outcome,
            input: request.to_string().into_bytes(),
            expected: report.into(),
        }
    }

    /// One import after the other, each in one chunk.
    fn plain(&mut self, outcome: &'static str, schema: &Value) -> Result<(Case, Vec<Export>)> {
        let old: Vec<_> = (0..3).map(|_| self.row()).collect();
        let start = self.stock(&old);
        let exports = self.exports(outcome, &old);
        let mut steps = Vec::new();
        for (i, (bytes, _)) in exports.iter().enumerate() {
            if !bytes.is_empty() {
                steps.push(Step::Chunk(i, bytes.clone()));
            }
            steps.push(Step::End(i));
        }
        let case = self.case(outcome, schema, start, steps);
        for (i, (_, good)) in exports.iter().enumerate() {
            let accepted = case.expected[i]["result"]["status"] == "accepted";
            ensure!(accepted == *good, "{outcome}: export {i} is not as meant");
        }
        Ok((case, exports))
    }

    /// Four imports that overlap in time, cut at every kind of awkward place.
    fn chunks(&mut self, schema: &Value) -> Result<Case> {
        let old: Vec<_> = (0..2).map(|_| self.row()).collect();
        let start = self.stock(&old);
        let (d, q) = (self.supplier.delimiter as char, self.supplier.quote as char);
        let note = format!("{q}\u{1f69a}{q}{q}\r\n\r{d}\u{4e2d}\n{q}");
        let note = self.quoted(&note);
        let (a, b) = (self.row(), self.row());

        let mut one = self.sheet();
        one.eol = "\r\n";
        one.bytes.splice(0..0, *b"\xef\xbb\xbf\r\n");
        one.add(&with(a.clone(), &[("note", &note)]));
        one.add(&with(b.clone(), &[("note", "\r\u{e9}\r")]));
        one.raw("\r\n");
        one.add(&with(self.row(), &[("note", &note)]));
        // Builds on what the first import adds, though it starts before that one ends.
        let mut two = self.sheet();
        two.add(&with(self.bare("amend", &a), &[("note", &note)]));
        two.add(&self.bare("void", &old[0]));
        two.add(&self.row());
        // Repeats an id that was still free when it started.
        let mut three = self.sheet();
        three.add(&with(self.row(), &[("shipment", &text(&b))]));
        three.add(&with(self.row(), &[("note", &note), ("parcels", "?")]));
        three.raw("\n");
        three.add(&with(self.row(), &[("note", &note), ("insured", "?")]));
        let mut four = self.sheet();
        four.add(&with(self.bare("amend", &b), &[("parcels", "12")]));
        four.add(&self.row());
        let files = [one.done(), two.done(), three.done(), four.done()];

        // The first file byte by byte, the others in pieces of any length.
        let mut queues: Vec<Vec<Step>> = Vec::new();
        for (i, bytes) in files.iter().enumerate() {
            let mut queue = Vec::new();
            let mut at = 0;
            while at < bytes.len() {
                let size = if i == 0 {
                    1
                } else {
                    self.rng.below(12) as usize
                };
                let next = (at + size).min(bytes.len());
                queue.push(Step::Chunk(i, bytes[at..next].to_vec()));
                at = next;
            }
            queue.reverse();
            queues.push(queue);
        }
        let mut steps = Vec::new();
        for queue in &mut queues {
            steps.extend(queue.pop());
        }
        while queues.iter().any(|q| !q.is_empty()) {
            let i = self.rng.below(4) as usize;
            steps.extend(queues[i].pop());
        }
        steps.extend((0..4).map(Step::End));
        let case = self.case("chunks", schema, start, steps);
        for (i, good) in [true, true, false, true].into_iter().enumerate() {
            let accepted = case.expected[i]["result"]["status"] == "accepted";
            ensure!(accepted == good, "chunks: export {i} is not as meant");
        }
        Ok(case)
    }
}

#[derive(Clone, Debug)]
pub struct ShipmentImport {
    seed: u64,
    manifest: Manifest,
    visible: Files,
    cases: Vec<Case>,
}

impl ShipmentImport {
    pub fn new(level: u8, seed: u64) -> Result<Self> {
        ensure!((1..=3).contains(&level), "C2 level must be 1, 2 or 3");
        let supplier = &SUPPLIERS[(seed % 3) as usize];
        let mut maker = Maker {
            level,
            supplier,
            columns: COLUMNS.to_vec(),
            rng: Draw(seed ^ (u64::from(level) << 60)),
            used: BTreeSet::new(),
        };
        maker.rng.shuffle(&mut maker.columns[1..]);
        let columns: Vec<_> = maker
            .columns
            .iter()
            .map(|c| json!({"name": c.name, "type": c.kind, "required": c.required}))
            .collect();
        let schema = json!({
            "dialect": {
                "delimiter": (supplier.delimiter as char).to_string(),
                "quote": (supplier.quote as char).to_string(),
                "decimal": supplier.decimal.to_string(),
                "date": supplier.date,
                "true": supplier.yes,
                "false": supplier.no,
            },
            "columns": columns,
        });
        let (sample, exports) = maker.plain("sample", &schema)?;
        let mut cases = Vec::new();
        for (outcome, ..) in outcomes(level) {
            cases.push(match *outcome {
                "chunks" => maker.chunks(&schema)?,
                outcome => maker.plain(outcome, &schema)?.0,
            });
        }
        let example = json!([{
            "files": ["examples/good.csv", "examples/bad.csv"],
            "input": serde_json::from_slice::<Value>(&sample.input)?,
            "output": sample.expected,
        }]);
        let mut visible = Files::from([
            (TASK_FILE.into(), task(level).into_bytes()),
            (DIALECT_FILE.into(), dialect(level, supplier).into_bytes()),
            (SCHEMA_FILE.into(), serde_json::to_vec_pretty(&schema)?),
            (EXAMPLES_FILE.into(), serde_json::to_vec_pretty(&example)?),
            (ENTRY.into(), MAIN.into()),
            ("app/store.js".into(), STORE.into()),
            (IMPORTER.into(), STARTER.into()),
        ]);
        for ((bytes, _), name) in exports.into_iter().zip(["good", "bad"]) {
            visible.insert(format!("examples/{name}.csv"), bytes);
        }
        let manifest = Manifest {
            v: 1,
            edition: catalog::EDITION.into(),
            panel: Panel::Public,
            batch: "c2".into(),
            seed_commit: digest(format!("roomia-modeltest:c2:v1:{level}:{seed}").as_bytes()),
            problem: PROBLEM_ID.into(),
            cluster: supplier.cluster.into(),
            category: Category::Build,
            family: Family::Code,
            level,
            skilled_minutes: [15, 55, 170][level as usize - 1],
            generator: "c2-shipment-import-gen@1".into(),
            checker: "c2-shipment-import-check@1".into(),
            input_sha256: input_hash(&visible)?,
            runtime: Some(Runtime {
                name: "node".into(),
                min: "18".into(),
            }),
            // Claims are metadata only. Never mount them or charge malformed claims to code.
            write: vec!["app/".into()],
            entry: Some(ENTRY.into()),
            limits: Limits {
                wall_ms: 10_000,
                cpu_ms: 5000,
                memory_mib: MEMORY_MIB,
                pids: 1,
                output_bytes: LIMIT,
            },
            essential: outcomes(level).map(|o| o.0.into()).collect(),
            optional: vec![],
        };
        manifest.validate()?;
        Ok(Self {
            seed,
            manifest,
            visible,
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
    pub fn case_count(&self) -> usize {
        self.cases.len()
    }
    pub fn grade_workspace(&self, root: &Path, run: Run) -> Result<Bundle> {
        grade(self, root, run, read_claims(root))
    }
}

impl Problem for ShipmentImport {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
    fn visible_files(&self) -> Files {
        self.visible.clone()
    }
    fn check(&self, session: &mut Session<'_>) -> Result<Outcomes> {
        let mut checks = Outcomes::new();
        for case in &self.cases {
            let run = session.run(&case.input, Scratch::Fresh)?;
            let ok = run.stop == Stop::Exited
                && run.code == Some(0)
                && serde_json::from_slice::<Value>(&run.stdout).is_ok_and(|v| v == case.expected);
            checks.insert(
                case.outcome.into(),
                if ok { Verdict::Pass } else { Verdict::Fail },
            );
        }
        Ok(checks)
    }
}
