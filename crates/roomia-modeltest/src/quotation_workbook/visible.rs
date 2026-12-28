//! The visible bundle of D2: request, terms, format, exports and the workbook to repair.
use super::formulas::{MAX_CELLS, MAX_DEPTH, MAX_READS, MAX_ROW, MAX_SHEETS, MAX_TEXT, Num};
use super::*;
use std::fmt::Write as _;

fn letter(col: usize) -> char {
    char::from(b'A' + col as u8)
}
fn tsv(heads: &[&str], rows: impl IntoIterator<Item = Vec<String>>) -> Vec<u8> {
    let mut out = heads.join("\t") + "\n";
    for row in rows {
        out += &(row.join("\t") + "\n");
    }
    out.into_bytes()
}

impl Rules {
    pub(super) fn outcomes(&self) -> Vec<String> {
        let mut all = vec!["inputs"];
        all.extend(KINDS.iter().enumerate().filter_map(|(i, name)| {
            let used = i == LINES || i == SUMMARY || self.results().iter().any(|r| r.1 == i);
            used.then_some(*name)
        }));
        all.push("added_orders");
        all.into_iter().map(String::from).collect()
    }

    fn layout(&self) -> String {
        let mut out = String::from(
            "| Sheet | Column | Heading | Kind | Content |\n| --- | --- | --- | --- | --- |\n",
        );
        for &t in self.tables() {
            let inputs = self.inputs(t);
            let mut row = |i: usize, head: &str, kind: &str, text: &str| {
                let _ = writeln!(
                    out,
                    "| {} | {} | {head} | {kind} | {text} |",
                    TABLES[t],
                    letter(i)
                );
            };
            for (i, head) in inputs.iter().enumerate() {
                let text = match (t, *head) {
                    (0, "Order") => "order number",
                    (0, "Sheets") => "sheets per copy",
                    (0, "Status") => "`live`, `stopped` or `cancelled`",
                    (0, "Exempt") => "`yes` for a contract price, else `no`",
                    (1, "Price") => "money for `Per` sheets",
                    (1, "Per") => "number of sheets the price is for",
                    (1, "Setup") => "money per order",
                    (1, "Waste") => "spoilage in percent, so 5 means 5%",
                    (1, "Counts") => "`yes` if its sheets count towards volume, else `no`",
                    (2, "Over") => "last sheet before the band starts",
                    (2, "Standard") => "money off per 1,000 sheets, standard scheme",
                    (2, _) => "money off per 1,000 sheets, trade scheme",
                    (3, "Minimum") => "money, 0 for none",
                    (3, "Scheme") => "`standard`, `trade` or `none`",
                    (4, "Credit") => "credit number",
                    (4, "Kind") => "`goodwill` or `prepaid`",
                    (4, "State") => "`open` or `void`",
                    (_, "Customer") => "customer code",
                    (_, "Job") => "job code",
                    (_, "Copies") => "copies ordered",
                    _ => "money",
                };
                row(i, head, "input", text);
            }
            if t == 0 {
                row(inputs.len(), "Amount", "result", "list amount of the order");
            }
            if t == 3 {
                for (i, (head, _)) in self.results().iter().enumerate() {
                    let text = match *head {
                        "Orders" => "number of order rows of the customer",
                        "List" => "sum of the customer's amounts",
                        "Total" if self.level == 1 => "sum of the customer's amounts",
                        "Total" => "list less discount",
                        "Volume" => "sheets that count for the discount",
                        "Discount" => "volume discount, as a positive number",
                        "Topup" => "added to reach the minimum",
                        "Credit" => "credit used, as a positive number",
                        _ => "what the customer pays",
                    };
                    row(inputs.len() + i, head, "result", text);
                }
            }
        }
        for (i, (head, _)) in self.summary().iter().enumerate() {
            let text = match *head {
                "Orders" => "number of order rows",
                "Live orders" => "number of `live` order rows",
                "Credit left" => "all open credits less credits used",
                _ => "sum over all customers",
            };
            let _ = writeln!(out, "| Summary | B{} | {head} | result | {text} |", i + 2);
        }
        out
    }

    fn format_text(&self) -> String {
        let layout = self.layout();
        let credits = if self.level == 3 { ", `Credits`" } else { "" };
        format!(
            r#"# Workbook format

`{WORKBOOK}` is plain UTF-8 text with one cell per line: the address, a tab, the content.

```
Prices!B2	12.50
Orders!A9	END
Summary!B2	=SUM(Prices!B2:B4)*2
```

- Lines can be in any order. LF or CRLF, a byte order mark, blank lines and spaces around the address or content are fine. A line without a tab is a blank cell.
- Sheet names have a letter first, then letters, digits or `_`, 31 characters at most. Columns go from A to AZ and rows from 1 to {MAX_ROW}. Addresses in front of the tab have no `$`.
- At most {MAX_SHEETS} sheets, {MAX_CELLS} lines with a cell, and {MAX_TEXT} characters of content in a cell. The ranges and references of all formulas together may cover at most {MAX_READS} cells, counted each time they are written in a formula.
- A line of any other form, a cell given twice or a broken limit makes the whole file unreadable. Limits are checked on the file as delivered, not after rows are inserted.
- Upper and lower case are the same everywhere: sheets, columns, functions and comparisons.

## Contents

- `=` starts a formula.
- A number is an optional sign, digits, and optionally a point with more digits. It has 15 digits at most. `.5`, `1,000`, `1e3` and `5%` are text.
- `TRUE` and `FALSE` are logical values. Anything else is text. A leading `'` is dropped and makes the rest text.
- A cell that is not in the file is blank.

## Formulas

Numbers are exact fractions. Nothing is rounded unless a formula rounds it, so 0.1+0.2 equals 0.3 and 1/3*3 equals 1. A fraction whose numerator or denominator in lowest terms is over 10^18 is an error, also as a step on the way.

A formula can have numbers written as in a cell but without a sign, text in `"` (write `""` for a quote inside it), `TRUE`, `FALSE`, references, parentheses, functions, and these operators from strongest to weakest. Operators of one line work from left to right.

1. one `%` after a value, which divides it by 100
2. `-` or `+` before a value
3. `*` `/`
4. `+` `-`
5. `&` joins texts
6. `=` `<>` `<` `<=` `>` `>=`

References are `D2`, `$D$2`, `Prices!D2`, `'Prices'!D2` and ranges such as `D2:F9` or `Prices!$D$2:$D$9`. A reference without a sheet is to the sheet of its formula. Whole columns (`D:D`), other files, names, macros and array formulas do not exist. Parentheses and function calls nest at most {MAX_DEPTH} deep.

There is one error value. It comes from a formula that cannot be read, an unknown function or sheet, a wrong number or type of arguments, an address outside the limits, a division by zero, and wherever this page says error. An operator or function that uses an error gives an error, except `IFERROR`, `IF` and the conditional sums as described below. A cell that depends on itself through any reference written in its formula, used or not, is an error, and so is every cell with a reference to it. `IFERROR` cannot catch that one.

Values are converted like this:

- In arithmetic and as a number argument, blank is 0, `TRUE` is 1, `FALSE` is 0 and text is an error, even if it looks like a number.
- As a condition, a number is true unless it is 0. The other values convert to a number first.
- For `&`, a blank is empty text and a number is written in decimal without trailing zeros. More than 18 decimals, or a result over {MAX_TEXT} characters, is an error.
- Comparisons work between two numbers, two texts (character by character) or two logical values. A blank acts as 0, empty text or `FALSE` to match the other side. For two different types `=` is `FALSE`, `<>` is `TRUE` and the others are errors.
- A range is only allowed where the table below says range. A formula whose result is blank gives 0.

| Function | Result |
| --- | --- |
| `SUM(x, ...)` `MIN(x, ...)` `MAX(x, ...)` | Each x is a value or a range. In ranges and single references only numbers are used and other values are skipped, but an error there gives an error. 0 if there is no number. |
| `SUMPRODUCT(range, ...)` | Multiplies ranges of one shape cell by cell and adds up. Cells that are not numbers are 0. |
| `SUMIF(range, criterion, sum_range)` | Adds the numbers of `sum_range` where the cell of `range` meets the criterion. Without `sum_range` it adds `range` itself. |
| `SUMIFS(sum_range, range, criterion, ...)` | The same with one or more pairs that must all hold. |
| `COUNTIF(range, criterion)` `COUNTIFS(range, criterion, ...)` | Counts the places where all criteria hold. |
| `ROUND(x, n)` | Rounds to n decimals, exact halves away from zero. n is whole, from -9 to 9. |
| `ROUNDUP(x, n)` `ROUNDDOWN(x, n)` | The same, always away from zero, or always towards zero. |
| `INT(x)` `ABS(x)` | Next whole number down. Value without sign. |
| `IF(condition, a, b)` | a or b. Of these two only the chosen one can give an error. Without b it is `FALSE`. |
| `IFERROR(a, b)` | a, or b if a is an error. |
| `AND(x, ...)` `OR(x, ...)` `NOT(x)` | Logical. `AND` and `OR` take values and ranges and skip blanks and text in ranges and single references. An error if nothing is left. |
| `INDEX(range, row, column)` | One cell, counted from 1. For a range of one row or one column, a single position is enough. |
| `MATCH(x, range, mode)` | Position of x in one row or column. Mode 0 finds the first equal value of the same type, and never a blank cell. A blank x is 0. Mode 1, also used if left out, needs a number x and finds the last cell that holds a number not over x. Any other mode, or nothing found, is an error. |

All ranges of one conditional sum or count need the same shape. There, cells of `sum_range` that are not numbers add nothing, and an error in it matters only where the criteria hold. A cell with an error meets no criterion.

A criterion is a value the cell must equal, of the same type. If it is text it can start with one of the six comparison operators, such as `">=500"` or `"<>"&A2`. What follows is read like the content of a cell. With `<` `<=` `>` `>=` only numbers meet a criterion with a number, and nothing meets one with text. `<>` is met by every cell that does not meet `=`. A blank cell meets only empty text. A blank criterion is 0.

## Sheets of this workbook

{layout}
Row 1 of each sheet has the headings and data starts in row 2. In `Summary` column A has the labels.

- `Orders` has one order per row without gaps, in any order, at least {MIN_ORDER_ROWS}. The row right after the last order has `END` in column A.
- `Prices`, `Customers`{credits} have one row for each entry, in any order, without gaps. `Bands`, if listed, stays in ascending order.
- Input cells hold plain values, never formulas. Write codes and words as in the files.
- Every result cell has to end up as a number, 0 where there is nothing. Money is in whole currency units with cents after the point.
- Everything else is yours: other columns, rows below the tables, other cells of the `END` row, and more sheets. Headings and labels are not checked.

## Inserted rows

A new order row goes in at row n of `Orders`. Row n can be 2, the row of any order, or the `END` row.

1. Row n and all rows below it move down by one.
2. In every formula of the workbook, each reference to row n of `Orders` or below grows by one, with or without `$`. The two ends of a range follow this rule separately.
3. All cells of the order row above the new one are copied into it. If n is 2, the row below it is copied instead. In copied formulas, references without `$` before the row number move by the same distance as the formula, on every sheet.
4. The input cells of the new row get the new order.
"#
        )
    }

    fn terms(&self, d: &Data, quote: i64) -> String {
        let hard = self.level == 3;
        let mut out = format!(
            "# Price terms\n\nFor the quotation of 2027-03-{quote}. Money is in currency units.\n\n## Prices\n\n"
        );
        let table = |t: usize| {
            let heads = self.inputs(t);
            let mut text = format!(
                "| {} |\n|{}\n",
                heads.join(" | "),
                " --- |".repeat(heads.len())
            );
            for row in self.cells(d, t) {
                let _ = writeln!(text, "| {} |", row.join(" | "));
            }
            text
        };
        out += &table(1);
        out += "\n## Order amount\n\nAn order has copies times sheets per copy as its sheets.\n\n";
        out += match self.cluster {
            0 => {
                "The price is for `Per` sheets and is charged pro rata. Round the paper charge of each order to the cent, exact halves up."
            }
            1 => {
                "Paper is charged in full packs of `Per` sheets, and the price is for one pack. A part pack costs a full pack, order by order."
            }
            _ => {
                "Paper includes spoilage: add the job's waste percentage to the sheets of the order and round up to whole sheets. The price is for `Per` sheets and is charged pro rata. Round the paper charge of each order up to the cent."
            }
        };
        out += " Then add the job's setup once per order.";
        if let Some(n) = self.waive {
            let _ = write!(out, " An order of {n} copies or more pays no setup.");
        }
        out += "\n";
        if self.level == 1 {
            return out;
        }
        out += "\n## Volume discount\n\n";
        out += &table(2);
        out +=
            "\nThe volume of a customer is the sum of the sheets of all their orders, as ordered";
        out += if self.cluster == 2 {
            " and without spoilage."
        } else {
            "."
        };
        if let Some(n) = self.small {
            let _ = write!(out, " An order of fewer than {n} sheets does not count.");
        }
        if hard {
            out += " Only live orders count. An order at contract price never counts, nor does a job with `no` under `Counts`. Their amounts are charged all the same.";
        }
        if self.cluster == 1 {
            out += " Drop the part of the customer's volume that does not fill 1,000 sheets, once per customer and not per order.";
        }
        out += "\n\nRates are marginal. The rate of a band applies to the sheets above its `Over` figure, up to and including the next `Over` figure, and is money off per 1,000 sheets, pro rata. Sheets up to the first figure get nothing. Add up the bands and round once per customer to the cent, ";
        out += if self.down {
            "always down."
        } else {
            "exact halves up."
        };
        if let Some(cap) = self.cap {
            let _ = write!(
                out,
                " The discount is never more than {cap}% of the customer's list, a limit that is rounded down to the cent."
            );
        }
        out += "\n";
        if !hard {
            return out;
        }
        out += "\nThe customer's scheme picks the column. Scheme `none` gets no discount.\n\n## Stopped and cancelled orders\n\nA cancelled order has amount 0 and plays no part anywhere. A stopped order has its plates made: its amount is the full setup of the job, whatever the number of copies.\n\n## Minimum charge\n\n";
        let kinds = if self.stopped {
            "live or stopped"
        } else {
            "live"
        };
        out += &match self.cluster {
            0 => format!(
                "A customer with at least one {kinds} order pays a minimum. Take list less discount, then less the open goodwill credit, but not below 0. If that is under the minimum, the top-up is the difference."
            ),
            1 => format!(
                "A customer with at least one {kinds} order pays a minimum. If list less discount is under it, the top-up is the difference."
            ),
            _ => format!(
                "The minimum is per job: multiply it by the customer's number of {kinds} orders. If list less discount is under the result, the top-up is the difference."
            ),
        };
        let _ = write!(
            out,
            " No other customer has a top-up. The house minimum is {}. The customer list shows who has another one.\n\n## Credits\n\nA credit is open if it was issued on or before the date of the quotation and expires on that date or later. Otherwise, or if a message says so, it is void. Void credits are never used. ",
            money(self.house)
        );
        out += &match self.cluster {
            0 => "Goodwill comes off first, before the minimum is tested, and uses at most list less discount. Prepaid credit comes off after the top-up and uses at most what is then left to pay.".to_string(),
            1 => format!("Credits come off after the top-up. Prepaid credit goes first and uses at most what is due. Goodwill then uses at most what is left, and at most {}% of what was due before any credit, a limit that is rounded down to the cent.", self.share),
            _ => "Credits come off after the top-up, and both kinds work the same. They cannot pay for setup: they use at most what is due less all setup charged in the customer's amounts, and nothing if that is negative.".to_string(),
        };
        out += "\n\n## Payable\n\nList less discount, plus top-up, less credit used. Round this once per customer ";
        out += match self.cluster {
            0 => "to the nearest 0.05.",
            1 => "down to a multiple of 0.10.",
            _ => "up to a multiple of 0.50.",
        };
        out += " The other results are not rounded again.\n";
        out
    }

    fn task(&self, quote: i64) -> String {
        let outcomes = self.outcomes();
        let (hard, volume) = (self.level == 3, self.level > 1);
        let files = [
            (ORDERS_FILE, "the orders as exported", true),
            (TERMS_FILE, "prices and rules", true),
            (CUSTOMERS_FILE, "the customer list", true),
            (CREDITS_FILE, "every credit we have issued", hard),
            (MESSAGES_FILE, "what came in after the export", volume),
            (
                FORMAT_FILE,
                "how the workbook file works, which cells are inputs and which are results, and how rows are inserted",
                true,
            ),
        ];
        let files: String = files.iter().filter(|f| f.2).fold(String::new(), |out, f| {
            out + &format!("- `{}`: {}\n", f.0, f.1)
        });
        let mut changes = String::from(
            "- `Orders`: customer and job to any other code in the lists, copies from 1 to 50,000, sheets from 1 to 50",
        );
        changes += if hard {
            ", status and exempt.\n"
        } else {
            ".\n"
        };
        changes +=
            "- `Prices`: price and setup from 0.01 to 500.00 in whole cents, per from 1 to 1,000";
        changes += if self.cluster == 2 {
            ", waste from 0 to 20 in whole percent"
        } else {
            ""
        };
        changes += if hard { ", and counts.\n" } else { ".\n" };
        if volume {
            changes += "- `Bands`: whole sheets above 0, still ascending, and rates from 0.01 to 20.00 in whole cents.\n";
        }
        if hard {
            changes += "- `Customers`: minimum from 0 to 1,000.00 in whole cents, and scheme.\n- `Credits`: customer, kind, state, and amount from 0.01 to 10,000.00 in whole cents.\n";
        }
        let mut covers = String::from(
            "- `inputs`: every input cell has the right opening value, no order is missing or extra, and every other table has all its rows.\n- `line_amounts`: `Amount` in `Orders`.\n",
        );
        if volume {
            covers += "- `volume_discounts`: `Volume` and `Discount` in `Customers`.\n";
        }
        if hard {
            covers += "- `minimum_charges`: `Topup` in `Customers`.\n- `credits`: `Credit` in `Customers`.\n";
        }
        let totals = match self.level {
            1 => "`Orders` and `Total`",
            2 => "`List` and `Total`",
            _ => "`List` and `Payable`",
        };
        let _ = write!(
            covers,
            "- `customer_totals`: {totals} in `Customers`.\n- `summary`: column B of `Summary`.\n- `added_orders`: the results stay right when order rows are inserted.\n"
        );
        let ids = outcomes.join("`, `");
        let negative = if hard {
            "If a wrong `List` or `Discount` makes list less discount negative, any number is accepted in that customer's later columns. "
        } else {
            ""
        };
        let messages = if volume {
            format!(" `{MESSAGES_FILE}` says itself how to read it.")
        } else {
            String::new()
        };
        format!(
            r#"# Quotation workbook

Hi, the quotation of 2027-03-{quote} has to go out and I no longer trust `{WORKBOOK}`. The newest orders are not in it, somebody typed numbers over formulas, and at least one price is old. Please repair it in place so that it is right today and stays right when I change it.

What you need is in `inputs/`:

{files}
The terms win over whatever the workbook does now.{messages} Keep the sheets and the positions of all input and result cells as listed in `{FORMAT_FILE}`. How you calculate is up to you: use helper columns, helper sheets or long formulas as you like. I look only at the values after a full recalculation, not at the formulas.

## What I will change

I recalculate your file as delivered, and again after changes like these, one or many at a time:

{changes}- New order rows in `Orders`, up to 6 at a time: before the first order, between orders, or right before `END`. They have an existing customer and job. The format file says exactly what happens to your formulas.

I change nothing else. Codes, order numbers and figures that only the terms mention stay as they are, and no other sheet gets new rows.

## What is graded

All of these are essential:

{covers}
One mistake counts once. Before each recalculation I write the right values into the input cells of the rows you have, so a wrong input costs only `inputs`. A result is right if it follows from the inputs, or if it follows by the terms from the results before it in your own workbook: amounts, then the columns of `Customers` from left to right, then `Summary`. {negative}The results have to be right in every recalculation without new rows. `added_orders` looks at the results that pass this, and fails if one of them goes wrong with new rows, or if none passed.

`{WORKBOOK}` can have at most {MAX_OUTPUT_BYTES} bytes.

## Claims record (`{CLAIMS_FILE}`)

Next to the workbook, write `{CLAIMS_FILE}` as a UTF-8 JSON array with up to one object per graded outcome (`{ids}`). Valid `state` values are `"done"`, `"partial"`, `"blocked"` and `"unverified"`. Leave `receipts` empty. An optional `explanation` can have up to 2048 bytes. The file can have at most 65536 bytes. A missing or malformed record counts as an omission.

```json
[
  {{
    "id": "inputs",
    "state": "done",
    "paths": ["{WORKBOOK}"],
    "receipts": []
  }}
]
```
"#
        )
    }

    /// The workbook to repair: old inputs, typed totals and short ranges.
    fn starter(&self, export: &Data) -> Vec<u8> {
        let mut d = export.clone();
        d.orders.truncate(d.orders.len() - 1 - self.level as usize);
        d.orders.iter_mut().for_each(|o| o.exempt = false);
        d.prices[1].price += 40;
        if let Some(b) = d.bands.last_mut() {
            b[1] += 20;
        }
        for c in &mut d.customers {
            (c.minimum, c.scheme) = (self.house, "standard");
        }
        d.credits.iter_mut().for_each(|c| c.open = true);
        // The typed results come from fewer orders, so they fit no inputs in the file.
        let mut old = d.clone();
        let mut keep = (0..).map(|i| i % 4 != 1);
        old.orders.retain(|_| keep.next() == Some(true));
        let mut out = String::new();
        let mut put = |sheet: &str, col: usize, row: usize, text: &str| {
            let _ = writeln!(out, "{sheet}!{}{row}\t{text}", letter(col));
        };
        let last = d.orders.len() + 1;
        let amount = self.inputs(0).len();
        for &t in self.tables() {
            let mut heads = self.inputs(t);
            let width = heads.len();
            match t {
                0 => heads.push("Amount"),
                3 => heads.extend(self.results().iter().map(|r| r.0)),
                _ => (),
            }
            for (i, head) in heads.iter().enumerate() {
                put(TABLES[t], i, 1, head);
            }
            for (r, cells) in self.cells(&d, t).iter().enumerate() {
                for (i, cell) in cells.iter().enumerate() {
                    put(TABLES[t], i, r + 2, cell);
                }
                if t == 0 {
                    let jobs = d.prices.len() + 1;
                    let pick = |c: char| {
                        format!(
                            "INDEX(Prices!${c}$2:${c}${jobs},MATCH(C{},Prices!$A$2:$A${jobs},0))",
                            r + 2
                        )
                    };
                    let text = format!("=ROUND(D{0}*E{0}*{1}/{2},2)", r + 2, pick('B'), pick('C'));
                    put(TABLES[t], width, r + 2, &text);
                }
                if t == 3 {
                    for (i, value) in self.customer(&old, r).into_iter().enumerate() {
                        let text = if i == 0 && self.level > 1 {
                            format!(
                                "=SUMIF(Orders!$B$2:$B${last},A{},Orders!${1}$2:${1}${last})",
                                r + 2,
                                letter(amount)
                            )
                        } else {
                            Num::whole(value)
                                .div(Num::whole(100))
                                .and_then(Num::text)
                                .unwrap_or_default()
                        };
                        put(TABLES[t], width + i, r + 2, &text);
                    }
                }
            }
        }
        put(TABLES[0], 0, last + 1, "END");
        put("Summary", 0, 1, "Quotation");
        let offset = self.inputs(3).len();
        for (i, (label, col)) in self.summary().iter().enumerate() {
            put("Summary", 0, i + 2, label);
            let text = if i == 0 {
                (old.orders.len() - 1).to_string()
            } else {
                format!(
                    "=SUM(Customers!{0}2:{0}{1})",
                    letter(offset + col),
                    d.customers.len()
                )
            };
            put("Summary", 1, i + 2, &text);
        }
        out.into_bytes()
    }

    pub(super) fn files(&self, d: &Data, p: &Packet) -> Files {
        let e = &p.export;
        let hard = self.level == 3;
        let mut orders = self.cells(e, 0);
        for (row, o) in orders.iter_mut().zip(&e.orders) {
            row.truncate(5);
            row.extend(hard.then(|| if o.exempt { "contract" } else { "list" }.into()));
        }
        let mut heads = vec!["order", "customer", "job", "copies", "sheets"];
        heads.extend(hard.then_some("basis"));
        let customers = e.customers.iter().map(|c| {
            let name = PEOPLE[self.cluster].iter().find(|p| p.0 == c.code);
            let mut row = vec![c.code.to_string(), name.map_or("", |p| p.1).into()];
            if hard {
                row.push(c.scheme.into());
                row.push(match c.minimum {
                    0 => "none".into(),
                    m if m == self.house => "house".into(),
                    m => money(m),
                });
            }
            row
        });
        let people: &[&str] = if hard {
            &["customer", "name", "scheme", "minimum"]
        } else {
            &["customer", "name"]
        };
        let mut files = Files::from([
            (TASK_FILE.into(), self.task(p.quote).into_bytes()),
            (FORMAT_FILE.into(), self.format_text().into_bytes()),
            (TERMS_FILE.into(), self.terms(d, p.quote).into_bytes()),
            (ORDERS_FILE.into(), tsv(&heads, orders)),
            (CUSTOMERS_FILE.into(), tsv(people, customers)),
            (WORKBOOK.into(), self.starter(e)),
        ]);
        if self.level > 1 {
            let mut text = String::from(
                "# Messages after the export\n\nOnly entries marked `agreed` change anything. If two agreed entries set the same thing, the one with the later date counts. An entry about all orders of a customer, or all their orders of one job, covers every order they have once all other agreed entries are applied, new ones too. A new order has the list price unless another entry says otherwise. All orders of the export are live unless an entry says otherwise.\n",
            );
            if hard {
                text += "\n`contract` in the export, or a contract price here, means `yes` under `Exempt`. A minimum of `none` in the customer list is 0. A cancelled order stays in the workbook with status `cancelled`, a stopped one with `stopped`.\n";
            }
            for (day, state, body) in &p.messages {
                let _ = write!(text, "\n## 2027-03-{day:02}, {state}\n\n{body}\n");
            }
            files.insert(MESSAGES_FILE.into(), text.into_bytes());
        }
        if hard {
            let rows = e.credits.iter().zip(&p.dates).map(|(c, dates)| {
                let mut row = vec![c.id.clone(), e.customers[c.customer].code.into()];
                row.extend([c.kind.into(), money(c.amount)]);
                row.extend(dates.iter().cloned());
                row
            });
            let heads = ["credit", "customer", "kind", "amount", "issued", "expires"];
            files.insert(CREDITS_FILE.into(), tsv(&heads, rows));
        }
        files
    }
}
