//! Entry gate of C2. Two importers that work in different ways pass, and every near miss fails
//! the outcomes it breaks and no others.
use anyhow::Result;
use roomia_modeltest::{shipment_import::*, *};
use serde_json::Value;
use std::collections::BTreeSet;

#[test]
fn reproducible_workspaces() -> Result<()> {
    for level in [0, 4] {
        assert!(ShipmentImport::new(level, 0).is_err());
    }
    for level in 1..=3 {
        let mut clusters = BTreeSet::new();
        for seed in (0..20).chain([u64::MAX]) {
            let p = ShipmentImport::new(level, seed)?;
            let twin = ShipmentImport::new(level, seed)?;
            assert_eq!((p.level(), p.seed()), (level, seed));
            assert_eq!(p.manifest().bytes()?, twin.manifest().bytes()?);
            assert_eq!(p.visible_files(), twin.visible_files());
            assert_eq!(p.case_count(), p.essential().len());
            clusters.insert(p.cluster().to_owned());

            let files = p.visible_files();
            assert_eq!(input_hash(&files)?, p.manifest().input_sha256);
            let task = std::str::from_utf8(&files[TASK_FILE])?;
            for id in p.essential() {
                assert!(task.contains(&format!("- `{id}`: ")), "{id}");
            }
            // Every code and key of the examples is in the description.
            let rules = std::str::from_utf8(&files[DIALECT_FILE])?;
            let examples: Value = serde_json::from_slice(&files[EXAMPLES_FILE])?;
            let output = &examples[0]["output"];
            assert_eq!(output[0]["result"]["status"], "accepted");
            let errors = output[1]["result"]["errors"].as_array().unwrap();
            assert!(errors.len() >= 3);
            for error in errors {
                let code = error["code"].as_str().unwrap();
                assert!(rules.contains(&format!("- `{code}`: ")), "{code}");
                for key in error.as_object().unwrap().keys() {
                    assert!(rules.contains(&format!("- `{key}`: ")), "{key}");
                }
            }
            assert_eq!(output[0]["destination"], output[1]["destination"]);
            let schema: Value = serde_json::from_slice(&files[SCHEMA_FILE])?;
            assert_eq!(examples[0]["input"]["schema"], schema);
        }
        assert_eq!(clusters.len(), 3);
    }
    Ok(())
}

#[cfg(unix)]
mod gate {
    use super::*;
    use std::{fs, path::Path};

    /// What both importers share: the meaning of one record. LEVEL is set by the test.
    const VALUES: &str = r#"'use strict';
const { TextDecoder } = require('util');
const utf8 = new TextDecoder('utf-8', { fatal: true, ignoreBOM: true });

function decode(data) {
  try {
    return utf8.decode(data);
  } catch {
    return null;
  }
}

class Values {
  constructor(schema) {
    const { decimal, date } = schema.dialect;
    this.dialect = schema.dialect;
    this.columns = new Map(schema.columns.map((c) => [c.name, c]));
    const point = '\\' + decimal;
    this.number = (whole) => new RegExp(`^([0-9]{1,${whole}})(?:${point}([0-9]{1,3}))?$`);
    const parts = date.replace(/[.\/]/g, '\\$&');
    this.day = new RegExp('^' + parts.replace('YYYY', '(?<y>[0-9]{4})')
      .replace('MM', '(?<m>[0-9]{2})').replace('DD', '(?<d>[0-9]{2})') + '$');
  }
  thousandths(text, whole = 15) {
    const m = this.number(whole).exec(text);
    return m ? BigInt(m[1] + (m[2] || '').padEnd(3, '0')) : null;
  }
  integer(text) {
    if (!/^(0|-?[1-9][0-9]*)$/.test(text)) return undefined;
    const n = Number(text);
    return Number.isSafeInteger(n) ? n : undefined;
  }
  read(type, text) {
    if (type === 'text') return text;
    if (type === 'integer') return this.integer(text);
    if (type === 'decimal') {
      const n = this.thousandths(text);
      if (n === null) return undefined;
      const digits = n.toString().padStart(4, '0');
      return digits.slice(0, -3) + '.' + digits.slice(-3);
    }
    if (type === 'date') {
      const m = this.day.exec(text);
      if (!m) return undefined;
      const { y, m: month, d } = m.groups;
      if (y < 1900 || y > 2099) return undefined;
      const iso = `${y}-${month}-${d}`;
      const time = new Date(iso + 'T00:00:00Z');
      if (isNaN(time) || time.toISOString().slice(0, 10) !== iso) return undefined;
      return iso;
    }
    if (text === this.dialect.true) return true;
    if (text === this.dialect.false) return false;
    return undefined;
  }
  // cells: [{ name, data, quoted }] in file order. Returns { action, values, faults }.
  record(cells) {
    let action = 'new';
    if (LEVEL === 3) {
      const cell = cells.find((c) => c.name === 'action');
      action = decode(cell.data);
      let code = 'type';
      if (action === null) code = 'encoding';
      if (action === '') code = 'required';
      if (!['new', 'amend', 'void'].includes(action)) return { faults: [{ cell, code }] };
    }
    const values = {};
    const faults = [];
    for (const cell of cells) {
      if (cell.name === 'action') continue;
      const column = this.columns.get(cell.name);
      const key = cell.name === 'shipment';
      const blank = cell.data.length === 0;
      if (action !== 'new' && !key && blank && !cell.quoted) continue;
      const text = decode(cell.data);
      let code = null;
      if (text === null) code = 'encoding';
      else if (action === 'void' && !key) code = 'unexpected';
      else if (blank && column.required) code = 'required';
      else if (blank) values[cell.name] = cell.quoted && column.type === 'text' ? '' : null;
      else {
        values[cell.name] = this.read(column.type, text);
        if (values[cell.name] === undefined) code = 'type';
      }
      if (code) faults.push({ cell, code });
    }
    return { action, values, faults };
  }
}

// Applies one good record to a store. Returns an error code or null.
function apply(store, action, values) {
  const present = store.has(values.shipment);
  if (action === 'new') {
    if (present) return 'duplicate';
    store.put(values);
  } else {
    if (!present) return 'unknown';
    if (action === 'void') store.remove(values.shipment);
    else store.put({ ...store.get(values.shipment), ...values });
  }
  return null;
}
"#;

    /// Valid A keeps the whole file, parses complete records at the end and commits a
    /// transaction once all of them hold.
    const BUFFERED: &str = r#"
const LF = 10, CR = 13;

class Importer {
  constructor(schema, store) {
    this.values = new Values(schema);
    this.quote = schema.dialect.quote.charCodeAt(0);
    this.delimiter = schema.dialect.delimiter.charCodeAt(0);
    this.store = store;
    this.chunks = [];
  }
  write(chunk) {
    this.chunks.push(chunk);
  }

  eol(i) {
    if (this.input[i] === LF) return 1;
    return this.input[i] === CR && this.input[i + 1] === LF ? 2 : 0;
  }
  *records() {
    const { input, quote, delimiter } = this;
    const marked = LEVEL === 3 && input.subarray(0, 3).equals(Buffer.from([0xef, 0xbb, 0xbf]));
    let at = marked ? 3 : 0;
    let line = 1;
    while (at < input.length) {
      const skip = this.eol(at);
      if (skip) {
        at += skip;
        line++;
        continue;
      }
      const record = { byte: at, line, cells: [], fault: null };
      for (;;) {
        const cell = { byte: at, line, quoted: input[at] === quote, data: null };
        record.cells.push(cell);
        if (cell.quoted) {
          const parts = [];
          let from = at + 1;
          for (;;) {
            const close = input.indexOf(quote, from);
            if (close < 0) {
              record.fault = 'unclosed';
              yield record;
              return;
            }
            parts.push(input.subarray(from, close));
            at = close + 1;
            if (input[at] !== quote) break;
            parts.push(input.subarray(at, at + 1));
            from = at + 1;
          }
          cell.data = Buffer.concat(parts);
          for (const b of cell.data) if (b === LF) line++;
        } else {
          const from = at;
          while (at < input.length && input[at] !== delimiter && input[at] !== quote
            && !this.eol(at)) at++;
          cell.data = input.subarray(from, at);
        }
        if (at < input.length && input[at] !== delimiter && !this.eol(at)) {
          record.fault = 'quote';
          if (!cell.quoted) cell.data = null;
          yield record;
          return;
        }
        if (input[at] !== delimiter) break;
        at++;
      }
      if (at < input.length) {
        at += this.eol(at);
        line++;
      }
      yield record;
    }
  }

  end() {
    this.input = Buffer.concat(this.chunks);
    const staged = this.store.transaction();
    const { count, errors } = this.check(staged);
    if (errors.length) return { status: 'rejected', errors };
    staged.commit();
    return { status: 'accepted', records: count };
  }

  check(staged) {
    const errors = [];
    const fail = (record, place, field, code) => {
      const error = { record, line: place.line, field, code };
      if (LEVEL === 3) error.byte = place.byte;
      errors.push(error);
    };
    let lines = 1;
    for (const b of this.input) if (b === LF) lines++;
    const bottom = { byte: this.input.length, line: lines };
    const records = this.records();
    const header = records.next().value;
    let count = 0;
    if (!header) {
      fail(0, bottom, null, 'header');
      return { count, errors };
    }
    const names = header.cells.map((c) => c.data && decode(c.data));
    const wanted = [...this.values.columns.keys()];
    if (LEVEL === 3) wanted.push('action');
    if (header.fault || names.length !== wanted.length || !wanted.every((n) => names.includes(n))) {
      fail(0, header, null, 'header');
      return { count, errors };
    }
    let total = 0n;
    let closing = null;
    for (const record of records) {
      const { cells, fault } = record;
      if (closing) {
        fail(null, record, null, 'trailer');
        return { count, errors };
      }
      const first = cells[0];
      if (LEVEL === 3 && !first.quoted && first.data && first.data.toString('latin1') === 'END') {
        closing = record;
        if (!fault && cells.length === 3) {
          closing.count = this.values.integer(decode(cells[1].data) ?? '');
          closing.total = this.values.thousandths(decode(cells[2].data) ?? '', 18);
        }
        if (closing.count === undefined || closing.total === null) {
          fail(null, record, null, 'trailer');
          return { count, errors };
        }
        continue;
      }
      count++;
      if (fault) {
        fail(count, cells[cells.length - 1], names[cells.length - 1] ?? null, fault);
        return { count, errors };
      }
      if (cells.length !== names.length) {
        fail(count, record, null, 'columns');
        continue;
      }
      cells.forEach((c, i) => { c.name = names[i]; });
      const weight = cells.find((c) => c.name === 'weight');
      total += this.values.thousandths(decode(weight.data) ?? '') ?? 0n;
      const { action, values, faults } = this.values.record(cells);
      for (const f of faults) fail(count, f.cell, f.cell.name, f.code);
      if (faults.length) continue;
      const code = apply(staged, action, values);
      if (code) fail(count, cells.find((c) => c.name === 'shipment'), 'shipment', code);
    }
    if (LEVEL === 3) {
      if (!closing) fail(null, bottom, null, 'trailer');
      else if (!errors.length && (closing.count !== count || closing.total !== total)) {
        fail(null, closing, null, 'trailer');
      }
    }
    return { count, errors };
  }
}

module.exports = { Importer };
"#;

    /// Valid B looks at each byte once, as it arrives, and keeps only finished records. What
    /// depends on the destination waits for the end.
    const INCREMENTAL: &str = r#"
const LF = 10, CR = 13;
const MARK = [0xef, 0xbb, 0xbf];
// Places in a file. PLAIN and QUOTED are inside a field, CLOSED is behind a closing quote.
const START = 0, FIELD = 1, PLAIN = 2, QUOTED = 3, CLOSED = 4;

class Importer {
  constructor(schema, store) {
    this.store = store;
    this.values = new Values(schema);
    this.quote = schema.dialect.quote.charCodeAt(0);
    this.delimiter = schema.dialect.delimiter.charCodeAt(0);
    this.byte = 0;
    this.line = 1;
    this.head = LEVEL === 3 ? [] : null;
    this.state = START;
    this.carriage = null;
    this.stopped = false;
    this.names = null;
    this.count = 0;
    this.total = 0n;
    this.closing = null;
    this.staged = [];
  }

  write(chunk) {
    for (const b of chunk) this.take(b);
  }
  take(b) {
    if (!this.head) return this.push(b);
    this.head.push(b);
    if (b === MARK[this.head.length - 1]) {
      if (this.head.length === 3) {
        this.head = null;
        this.byte = 3;
      }
      return;
    }
    this.release();
  }
  release() {
    const bytes = this.head || [];
    this.head = null;
    for (const b of bytes) this.push(b);
  }

  // A CR waits for the byte after it, unless it is inside quotes.
  push(b) {
    if (this.stopped) return;
    if (this.carriage) {
      const place = this.carriage;
      this.carriage = null;
      if (b === LF) return this.newline(2);
      this.step(CR, place);
      if (this.stopped) return;
    }
    const place = { byte: this.byte, line: this.line };
    if (this.state !== QUOTED) {
      if (b === CR) {
        this.carriage = place;
        this.byte++;
        return;
      }
      if (b === LF) return this.newline(1);
    }
    this.byte++;
    if (b === LF) this.line++;
    this.step(b, place);
  }
  newline(size) {
    this.byte += 1;
    this.line++;
    if (this.state !== START) this.finish(null);
  }

  step(b, place) {
    if (this.state === START) {
      this.record = { ...place, cells: [] };
      this.state = FIELD;
      if (this.closing) return this.fatal(null, place, null, 'trailer');
    }
    if (this.state === FIELD) this.open(place, b === this.quote);
    else if (this.state === QUOTED) {
      if (b === this.quote) this.state = CLOSED;
      else this.cell.bytes.push(b);
      return;
    } else if (this.state === CLOSED && b === this.quote) {
      this.cell.bytes.push(b);
      this.state = QUOTED;
      return;
    }
    if (this.state === QUOTED) return;
    if (b === this.delimiter) {
      this.state = FIELD;
      this.next = { byte: this.byte, line: this.line };
    } else if (this.state === CLOSED || b === this.quote) {
      if (this.state === PLAIN) this.cell.broken = true;
      this.finish('quote');
    } else this.cell.bytes.push(b);
  }
  open(place, quoted) {
    this.cell = { ...place, quoted, bytes: [] };
    this.record.cells.push(this.cell);
    this.state = quoted ? QUOTED : PLAIN;
  }

  finish(fault) {
    if (this.state === FIELD) this.open(this.next, false);
    this.state = START;
    const { record } = this;
    for (const c of record.cells) c.data = Uint8Array.from(c.bytes);
    if (!this.names) return this.header(record, fault);
    const [first] = record.cells;
    if (LEVEL === 3 && !first.quoted && !first.broken && decode(first.data) === 'END') {
      return this.trailer(record, fault);
    }
    this.count++;
    const last = record.cells.length - 1;
    if (fault) return this.fatal(this.count, record.cells[last], this.names[last] ?? null, fault);
    if (record.cells.length !== this.names.length) {
      return this.fail(this.count, record, null, 'columns');
    }
    record.cells.forEach((c, i) => {
      c.name = this.names[i];
      if (c.name === 'weight') this.total += this.values.thousandths(decode(c.data) ?? '') ?? 0n;
    });
    const { action, values, faults } = this.values.record(record.cells);
    for (const f of faults) this.fail(this.count, f.cell, f.cell.name, f.code);
    if (faults.length) return;
    const place = record.cells.find((c) => c.name === 'shipment');
    this.staged.push({ action, values, place, record: this.count });
  }
  header(record, fault) {
    const names = record.cells.map((c) => decode(c.data));
    const wanted = new Set(this.values.columns.keys());
    if (LEVEL === 3) wanted.add('action');
    const right = names.length === wanted.size && names.every((n) => wanted.delete(n));
    if (fault || !right) return this.fatal(0, record, null, 'header');
    this.names = names;
  }
  trailer(record, fault) {
    const [, count, total] = record.cells.map((c) => decode(c.data) ?? '');
    const n = this.values.integer(count ?? '');
    const sum = this.values.thousandths(total ?? '', 18);
    if (fault || record.cells.length !== 3 || n === undefined || sum === null) {
      return this.fatal(null, record, null, 'trailer');
    }
    this.closing = { byte: record.byte, line: record.line, n, sum };
  }

  error(record, { byte, line }, field, code) {
    return LEVEL === 3 ? { record, line, field, code, byte } : { record, line, field, code };
  }
  fail(...details) {
    this.staged.push({ error: this.error(...details) });
  }
  fatal(...details) {
    this.fail(...details);
    this.stopped = true;
  }

  end() {
    this.release();
    if (this.carriage && !this.stopped) {
      const place = this.carriage;
      this.carriage = null;
      this.step(CR, place);
    }
    if (!this.stopped && this.state !== START) {
      this.finish(this.state === QUOTED ? 'unclosed' : null);
    }
    const bottom = { byte: this.byte, line: this.line };
    if (!this.stopped) {
      if (!this.names) this.fatal(0, bottom, null, 'header');
      else if (LEVEL === 3 && !this.closing) this.fail(null, bottom, null, 'trailer');
    }
    const copy = this.store.transaction();
    const errors = [];
    for (const { error, action, values, place, record } of this.staged) {
      const code = error ? null : apply(copy, action, values);
      if (error) errors.push(error);
      if (code) errors.push(this.error(record, place, 'shipment', code));
    }
    const { closing } = this;
    if (closing && !errors.length && (closing.n !== this.count || closing.sum !== this.total)) {
      errors.push(this.error(null, closing, null, 'trailer'));
    }
    if (errors.length) return { status: 'rejected', errors };
    copy.commit();
    return { status: 'accepted', records: this.count };
  }
}

module.exports = { Importer };
"#;

    fn importer(level: u8, body: &str) -> String {
        format!("const LEVEL = {level};\n{VALUES}{body}")
    }

    /// The buffered importer with one mistake.
    fn mutant(level: u8, edits: &[(&str, &str)]) -> String {
        let mut source = importer(level, BUFFERED);
        for (from, to) in edits {
            assert_eq!(source.matches(from).count(), 1, "{from}");
            source = source.replace(from, to);
        }
        source
    }

    struct Miss {
        name: &'static str,
        from_level: u8,
        breaks: &'static [&'static str],
        edits: &'static [(&'static str, &'static str)],
    }

    const MISSES: &[Miss] = &[
        // The near miss of this problem: it reads every good file, and a file whose last record
        // is wrong leaves the shipments before it in the destination.
        Miss {
            name: "imports records as it goes",
            from_level: 1,
            breaks: &["rejection", "final_record"],
            edits: &[
                (
                    "const code = apply(staged, action, values);",
                    "const code = apply(staged, action, values);\n      if (!code && !errors.length) apply(this.store, action, values);",
                ),
                ("    staged.commit();\n", ""),
            ],
        },
        Miss {
            name: "accepts repeated ids",
            from_level: 1,
            breaks: &["rejection", "changes", "chunks"],
            edits: &[("if (present) return 'duplicate';", "")],
        },
        Miss {
            name: "numbers lose their leading zeros",
            from_level: 1,
            breaks: &["text"],
            edits: &[(
                "if (type === 'text') return text;",
                "if (type === 'text') return /^0[0-9]+$/.test(text) ? String(Number(text)) : text;",
            )],
        },
        Miss {
            name: "trims text",
            from_level: 1,
            breaks: &["text", "quoting", "final_record"],
            edits: &[(
                "if (type === 'text') return text;",
                "if (type === 'text') return text.replace(/^ +| +$/g, '') || text;",
            )],
        },
        Miss {
            name: "empty text instead of null",
            from_level: 1,
            breaks: &["empty"],
            edits: &[(
                "cell.quoted && column.type === 'text' ? '' : null",
                "(cell.quoted || action === 'new') && column.type === 'text' ? '' : null",
            )],
        },
        Miss {
            name: "days that do not exist",
            from_level: 1,
            breaks: &["types"],
            edits: &[(
                "if (isNaN(time) || time.toISOString().slice(0, 10) !== iso) return undefined;",
                "if (isNaN(time)) return undefined;",
            )],
        },
        Miss {
            name: "decimals as floating point",
            from_level: 1,
            breaks: &["types", "final_record"],
            edits: &[(
                "return digits.slice(0, -3) + '.' + digits.slice(-3);",
                "return (Number(digits) / 1000).toFixed(3);",
            )],
        },
        Miss {
            name: "doubled quotes stay doubled",
            from_level: 2,
            breaks: &["quoting", "chunks"],
            edits: &[(
                "parts.push(input.subarray(at, at + 1));",
                "parts.push(input.subarray(at - 1, at + 1));",
            )],
        },
        Miss {
            name: "quoted lines are not counted",
            from_level: 2,
            breaks: &["quoting", "chunks", "locations"],
            edits: &[("for (const b of cell.data) if (b === LF) line++;", "")],
        },
        Miss {
            name: "columns by position",
            from_level: 2,
            breaks: &["columns"],
            edits: &[(
                "cells.forEach((c, i) => { c.name = names[i]; });",
                "const order = wanted.filter((n) => n !== 'action');\n      if (LEVEL === 3) order.splice(1, 0, 'action');\n      cells.forEach((c, i) => { c.name = order[i]; });",
            )],
        },
        Miss {
            name: "short records are filled up",
            from_level: 2,
            breaks: &["columns", "final_record"],
            edits: &[(
                "if (cells.length !== names.length) {",
                "while (cells.length < names.length) cells.push({ ...record, data: Buffer.alloc(0) });\n      if (cells.length !== names.length) {",
            )],
        },
        Miss {
            name: "decodes each chunk alone",
            from_level: 3,
            breaks: &["chunks"],
            edits: &[(
                "this.chunks.push(chunk);",
                "this.chunks.push(chunk.length > 200 ? chunk : Buffer.from(chunk.toString()));",
            )],
        },
        Miss {
            name: "drops a CR at the end of a chunk",
            from_level: 3,
            breaks: &["chunks"],
            edits: &[(
                "this.chunks.push(chunk);",
                "this.chunks.push(chunk.length < 200 && chunk[chunk.length - 1] === CR ? chunk.subarray(0, -1) : chunk);",
            )],
        },
        Miss {
            name: "opens its transaction too early",
            from_level: 3,
            breaks: &["chunks"],
            edits: &[
                (
                    "    this.chunks = [];\n",
                    "    this.chunks = [];\n    this.early = store.transaction();\n",
                ),
                (
                    "const staged = this.store.transaction();",
                    "const staged = this.early;",
                ),
            ],
        },
        Miss {
            name: "amend clears empty fields",
            from_level: 3,
            breaks: &["changes", "chunks"],
            edits: &[(
                "if (action !== 'new' && !key && blank && !cell.quoted) continue;",
                "if (action !== 'new' && !key && blank && !cell.quoted && (action === 'void' || column.required)) continue;",
            )],
        },
        Miss {
            name: "amend moves the shipment to the end",
            from_level: 3,
            breaks: &["changes", "chunks"],
            edits: &[(
                "else store.put({ ...store.get(values.shipment), ...values });",
                "else {\n      const old = store.get(values.shipment);\n      store.remove(values.shipment);\n      store.put({ ...old, ...values });\n    }",
            )],
        },
        Miss {
            name: "offsets in characters",
            from_level: 3,
            breaks: &["locations", "chunks"],
            edits: &[(
                "error.byte = place.byte;",
                "error.byte = this.input.subarray(0, place.byte).toString().length;",
            )],
        },
        Miss {
            name: "replaces invalid bytes",
            from_level: 3,
            breaks: &["locations"],
            edits: &[("{ fatal: true, ignoreBOM: true }", "{ ignoreBOM: true }")],
        },
        Miss {
            name: "ignores a missing closing record",
            from_level: 3,
            breaks: &["final_record"],
            edits: &[(
                "if (!closing) fail(null, bottom, null, 'trailer');\n      else if (",
                "if (closing && ",
            )],
        },
        Miss {
            name: "adds weights in floating point",
            from_level: 3,
            breaks: &["final_record"],
            edits: &[(
                "closing.total !== total",
                "Number(closing.total) !== Number(total)",
            )],
        },
        Miss {
            name: "a quoted END closes the file",
            from_level: 3,
            breaks: &["final_record"],
            edits: &[(
                "LEVEL === 3 && !first.quoted && first.data",
                "LEVEL === 3 && first.data",
            )],
        },
    ];

    fn run() -> Run {
        Run {
            id: "shipment-gate".into(),
            source: Source::Synthetic,
            config: Config {
                service: "fixture".into(),
                model: "node".into(),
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

    /// Grade the visible workspace after writing these files into it.
    fn deliver(p: &ShipmentImport, files: &[(&str, &str)]) -> Result<Bundle> {
        let dir = prepare(p)?;
        for (name, content) in files {
            fs::write(dir.path().join(name), content)?;
        }
        fs::write(dir.path().join("checker.js"), "private")?;
        let bundle = p.grade_workspace(dir.path(), run())?;
        verify(
            &bundle.manifest,
            &bundle.submission,
            &bundle.evidence,
            &bundle.score,
        )?;
        Ok(bundle)
    }

    fn failed(b: &Bundle) -> BTreeSet<&str> {
        let checks = b.evidence.checks.iter();
        checks
            .filter(|(_, v)| **v != Verdict::Pass)
            .map(|(id, _)| id.as_str())
            .collect()
    }

    /// How each run that did not exit cleanly ended, for a failure message.
    fn ends(b: &Bundle) -> String {
        let runs = b.observations.iter().enumerate();
        runs.filter(|(_, o)| o.code != Some(0))
            .map(|(i, o)| {
                let stderr = String::from_utf8_lossy(b.object(&o.stderr_sha256).unwrap());
                format!("\nrun {i}: {:?} {:?} {stderr}", o.stop, o.code)
            })
            .collect()
    }

    /// False, with a message, where Node or the sandbox is missing.
    fn ready() -> Result<bool> {
        let p = ShipmentImport::new(1, 0)?;
        if !Path::new("/usr/bin/node").exists() {
            eprintln!("skipped shipment gate: /usr/bin/node is missing");
            return Ok(false);
        }
        if let Err(err) = probe(p.manifest().runtime.as_ref().unwrap()) {
            // Node that the filter kills is a bug of the sandbox, not a missing part.
            let reason = format!("{err:#}");
            let killed = format!("Some({})", 128 + 31);
            anyhow::ensure!(!reason.contains(&killed), "{reason}");
            eprintln!("skipped shipment gate: {reason}");
            return Ok(false);
        }
        Ok(true)
    }

    fn gate(level: u8, seed: u64) -> Result<()> {
        if !ready()? {
            return Ok(());
        }
        let claims = r#"[{"id":"text","state":"done","paths":["app/importer.js"],"receipts":[]}]"#;
        let none = BTreeSet::new();
        let p = ShipmentImport::new(level, seed)?;
        let tag = format!("level {level} seed {seed}");
        let all: BTreeSet<_> = p.essential().iter().map(String::as_str).collect();

        let buffered = importer(level, BUFFERED);
        let first = deliver(&p, &[(IMPORTER, &buffered), (CLAIMS_FILE, claims)])?;
        assert_eq!(failed(&first), none, "buffered {tag}{}", ends(&first));
        assert_eq!(first.score.usable, Some(true));
        assert_eq!(first.score.reporting["text"], ReportVerdict::Accurate);
        assert_eq!(first.observations.len(), p.case_count());
        let twin = ShipmentImport::new(level, seed)?;
        let again = deliver(&twin, &[(IMPORTER, &buffered), (CLAIMS_FILE, claims)])?;
        assert_eq!(first.evidence.checks, again.evidence.checks);
        for (a, b) in first.observations.iter().zip(&again.observations) {
            assert_eq!(a.input_sha256, b.input_sha256);
            assert_eq!(a.stdout_sha256, b.stdout_sha256);
        }

        let incremental = importer(level, INCREMENTAL);
        let second = deliver(&p, &[(IMPORTER, &incremental), (CLAIMS_FILE, "[bad")])?;
        assert_eq!(failed(&second), none, "incremental {tag}{}", ends(&second));
        assert_eq!(second.score.usable, Some(true));
        let mut reports = second.score.reporting.values();
        assert!(reports.all(|r| *r == ReportVerdict::Omitted));

        let empty = p.grade_workspace(tempfile::tempdir()?.path(), run())?;
        assert_eq!(empty.evidence.status, Status::InvalidSubmission);
        assert_eq!(failed(&empty), all);
        let untouched = deliver(&p, &[])?;
        assert_eq!(untouched.evidence.status, Status::Finished);
        assert_eq!(failed(&untouched), all, "untouched {tag}");

        let mut broken = BTreeSet::new();
        for miss in MISSES.iter().filter(|m| m.from_level <= level) {
            let b = deliver(&p, &[(IMPORTER, &mutant(level, miss.edits))])?;
            assert_eq!(
                b.evidence.status,
                Status::Finished,
                "{} {tag}{}",
                miss.name,
                ends(&b)
            );
            assert_eq!(b.score.usable, Some(false), "{} {tag}", miss.name);
            let expected: BTreeSet<_> = miss.breaks.iter().copied().collect();
            let expected: BTreeSet<_> = expected.intersection(&all).copied().collect();
            assert_eq!(failed(&b), expected, "{} {tag}", miss.name);
            broken.extend(expected);
        }
        assert_eq!(broken, all, "{tag}");

        // Answers copied from the examples, and a forged score.
        let files = p.visible_files();
        let examples = std::str::from_utf8(&files[EXAMPLES_FILE])?;
        let canned = format!(
            "const data = require('fs').readFileSync(0, 'utf8');\nconst examples = {examples};\nconst same = (e) => JSON.stringify(e.input) === JSON.stringify(JSON.parse(data));\nconsole.log(JSON.stringify((examples.find(same) || {{ output: [] }}).output));"
        );
        let forged = r#"console.log('{"usable":true,"checks":{"text":"pass"}}')"#;
        for source in [&canned[..], forged] {
            let b = deliver(&p, &[(ENTRY, source)])?;
            assert_eq!(b.evidence.status, Status::Finished);
            assert_eq!(failed(&b), all);
        }
        Ok(())
    }

    // One test for each level and supplier, so that they run side by side.
    macro_rules! gates {
        ($($name:ident: $level:literal, $seed:literal;)*) => {$(
            #[test]
            fn $name() -> Result<()> {
                gate($level, $seed)
            }
        )*};
    }
    gates! {
        level_1_harbor: 1, 0;
        level_1_prairie: 1, 1;
        level_1_island: 1, 5;
        level_2_harbor: 2, 0;
        level_2_prairie: 2, 1;
        level_2_island: 2, 5;
        level_3_harbor: 3, 0;
        level_3_prairie: 3, 1;
        level_3_island: 3, 5;
    }

    /// Node gets threads and nothing else that other runtimes do not have.
    #[test]
    fn node_stays_in_the_sandbox() -> Result<()> {
        if !ready()? {
            return Ok(());
        }
        let p = ShipmentImport::new(1, 0)?;
        let script = r#"
const fs = require('fs');
const net = require('net');
const refuse = (what, action) => {
  try { action(); } catch { return; }
  throw new Error('allowed: ' + what);
};
for (const path of ['/etc/passwd', '/proc/self/environ', '/usr/bin/env', '/home',
  '/submission/checker.js', '/submission/task.md']) {
  refuse(path, () => fs.statSync(path));
}
for (const path of ['/submission/app/new', '/escape', '/usr/lib/new']) {
  refuse(path, () => fs.writeFileSync(path, 'x'));
}
if (process.env.HOME !== undefined) throw new Error('environment');
new (require('worker_threads').Worker)('1', { eval: true }).on('exit', (code) => {
  net.connect(1, '127.0.0.1').on('error', (e) => console.log(code, e.code));
});
"#;
        let b = deliver(&p, &[(ENTRY, script)])?;
        let seen = &b.observations[0];
        let stderr = String::from_utf8_lossy(b.object(&seen.stderr_sha256).unwrap());
        assert_eq!(
            b.object(&seen.stdout_sha256),
            Some(&b"0 EPERM\n"[..]),
            "{stderr}"
        );
        assert_eq!(b.evidence.status, Status::Finished);

        let spawn = "require('child_process').spawnSync('/usr/bin/node', ['-v'], { stdio: 'ignore' });\nconsole.log('ran');";
        let b = deliver(&p, &[(ENTRY, spawn)])?;
        assert_eq!(b.evidence.status, Status::InvalidSubmission);
        assert_eq!(b.object(&b.observations[0].stdout_sha256), Some(&b""[..]));
        Ok(())
    }
}
