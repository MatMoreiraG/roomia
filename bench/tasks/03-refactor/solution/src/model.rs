//! The report data and the formatting of a single cell.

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

/// The text of a cell, or `None` for a missing cell.
pub fn format_cell(cell: &Cell, column: &Column) -> Option<String> {
    match cell {
        Cell::Text(text) => Some(text.clone()),
        Cell::Number(value) if value.is_nan() => Some("NaN".to_string()),
        Cell::Number(value) => Some(match column.precision {
            Some(precision) => {
                let text = format!("{value:.precision$}");
                // A value that rounds to zero prints without a sign.
                match text.strip_prefix('-') {
                    Some(rest) if rest.chars().all(|c| c == '0' || c == '.') => rest.to_string(),
                    _ => text,
                }
            }
            None => value.to_string(),
        }),
        Cell::Missing => None,
    }
}
