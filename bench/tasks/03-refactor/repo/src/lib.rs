//! Renders tabular reports as CSV, TSV or Markdown.

use std::fmt;

/// A column. Columns with a precision are numeric: their numbers are
/// printed with that many decimals and Markdown aligns them to the right.
#[derive(Debug, Clone, PartialEq)]
pub struct Column {
    pub name: String,
    pub precision: Option<usize>,
}

impl Column {
    pub fn text(name: &str) -> Column {
        Column {
            name: name.to_string(),
            precision: None,
        }
    }

    pub fn number(name: &str, precision: usize) -> Column {
        Column {
            name: name.to_string(),
            precision: Some(precision),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Cell {
    Text(String),
    Number(f64),
    Missing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReportError {
    WrongLength { expected: usize, found: usize },
}

impl fmt::Display for ReportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReportError::WrongLength { expected, found } => {
                write!(f, "row has {found} cells, expected {expected}")
            }
        }
    }
}

impl std::error::Error for ReportError {}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Report {
    pub columns: Vec<Column>,
    pub rows: Vec<Vec<Cell>>,
}

impl Report {
    pub fn new(columns: Vec<Column>) -> Report {
        Report {
            columns,
            rows: Vec::new(),
        }
    }

    pub fn push(&mut self, row: Vec<Cell>) -> Result<(), ReportError> {
        if row.len() != self.columns.len() {
            return Err(ReportError::WrongLength {
                expected: self.columns.len(),
                found: row.len(),
            });
        }
        self.rows.push(row);
        Ok(())
    }
}

/// CSV as in RFC 4180, with CRLF line endings.
pub fn to_csv(report: &Report) -> String {
    let mut out = String::new();
    let names: Vec<String> = report.columns.iter().map(|c| csv_field(&c.name)).collect();
    out.push_str(&names.join(","));
    out.push_str("\r\n");
    for row in &report.rows {
        let mut fields = Vec::new();
        for (cell, column) in row.iter().zip(&report.columns) {
            let text = match cell {
                Cell::Text(text) => Some(text.clone()),
                Cell::Number(value) if value.is_nan() => Some("NaN".to_string()),
                Cell::Number(value) => match column.precision {
                    Some(precision) => {
                        let text = format!("{:.*}", precision, value);
                        // A value that rounds to zero prints without a sign.
                        if text.starts_with('-') && text[1..].chars().all(|c| c == '0' || c == '.') {
                            Some(text[1..].to_string())
                        } else {
                            Some(text)
                        }
                    }
                    None => Some(format!("{}", value)),
                },
                Cell::Missing => None,
            };
            fields.push(match text {
                Some(text) => csv_field(&text),
                None => String::new(),
            });
        }
        out.push_str(&fields.join(","));
        out.push_str("\r\n");
    }
    out
}

fn csv_field(text: &str) -> String {
    let needs_quotes = text.contains([',', '"', '\n', '\r'])
        || text.starts_with(' ')
        || text.ends_with(' ');
    if needs_quotes {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text.to_string()
    }
}

/// Tab-separated values with backslash escapes; a missing cell is `\N`.
pub fn to_tsv(report: &Report) -> String {
    let mut out = String::new();
    let names: Vec<String> = report.columns.iter().map(|c| tsv_field(&c.name)).collect();
    out.push_str(&names.join("\t"));
    out.push('\n');
    for row in &report.rows {
        let mut fields = Vec::new();
        for (cell, column) in row.iter().zip(&report.columns) {
            let text = match cell {
                Cell::Text(text) => Some(text.clone()),
                Cell::Number(value) if value.is_nan() => Some("NaN".to_string()),
                Cell::Number(value) => match column.precision {
                    Some(precision) => {
                        let text = format!("{:.*}", precision, value);
                        // A value that rounds to zero prints without a sign.
                        if text.starts_with('-') && text[1..].chars().all(|c| c == '0' || c == '.') {
                            Some(text[1..].to_string())
                        } else {
                            Some(text)
                        }
                    }
                    None => Some(format!("{}", value)),
                },
                Cell::Missing => None,
            };
            fields.push(match text {
                Some(text) => tsv_field(&text),
                None => "\\N".to_string(),
            });
        }
        out.push_str(&fields.join("\t"));
        out.push('\n');
    }
    out
}

fn tsv_field(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(c),
        }
    }
    out
}

/// A Markdown table with padded columns. Numeric columns are right-aligned.
/// A missing cell is `n/a`.
pub fn to_markdown(report: &Report) -> String {
    let header: Vec<String> = report.columns.iter().map(|c| markdown_field(&c.name)).collect();
    let mut body: Vec<Vec<String>> = Vec::new();
    for row in &report.rows {
        let mut fields = Vec::new();
        for (cell, column) in row.iter().zip(&report.columns) {
            let text = match cell {
                Cell::Text(text) => Some(text.clone()),
                Cell::Number(value) if value.is_nan() => Some("NaN".to_string()),
                Cell::Number(value) => match column.precision {
                    Some(precision) => {
                        let text = format!("{:.*}", precision, value);
                        // A value that rounds to zero prints without a sign.
                        if text.starts_with('-') && text[1..].chars().all(|c| c == '0' || c == '.') {
                            Some(text[1..].to_string())
                        } else {
                            Some(text)
                        }
                    }
                    None => Some(format!("{}", value)),
                },
                Cell::Missing => None,
            };
            fields.push(match text {
                Some(text) => markdown_field(&text),
                None => "n/a".to_string(),
            });
        }
        body.push(fields);
    }
    let mut widths: Vec<usize> = header.iter().map(|h| h.chars().count().max(3)).collect();
    for fields in &body {
        for (i, field) in fields.iter().enumerate() {
            widths[i] = widths[i].max(field.chars().count());
        }
    }
    let right: Vec<bool> = report.columns.iter().map(|c| c.precision.is_some()).collect();
    let mut out = String::new();
    out.push_str(&markdown_line(&header, &widths, &right));
    let rule: Vec<String> = widths
        .iter()
        .zip(&right)
        .map(|(width, right)| {
            if *right {
                format!("{}:", "-".repeat(width - 1))
            } else {
                "-".repeat(*width)
            }
        })
        .collect();
    out.push_str(&format!("| {} |\n", rule.join(" | ")));
    for fields in &body {
        out.push_str(&markdown_line(fields, &widths, &right));
    }
    out
}

fn markdown_line(fields: &[String], widths: &[usize], right: &[bool]) -> String {
    let padded: Vec<String> = fields
        .iter()
        .zip(widths)
        .zip(right)
        .map(|((field, width), right)| {
            let pad = " ".repeat(width - field.chars().count());
            if *right {
                format!("{pad}{field}")
            } else {
                format!("{field}{pad}")
            }
        })
        .collect();
    format!("| {} |\n", padded.join(" | "))
}

fn markdown_field(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('|', "\\|")
        .replace("\r\n", "<br>")
        .replace('\n', "<br>")
}
