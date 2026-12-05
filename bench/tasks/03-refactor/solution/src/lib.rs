//! Renders tabular reports as CSV, TSV or Markdown.
//!
//! A report is turned into text by [`sink::render`], which formats each cell
//! once and hands the text to a [`sink::Sink`]. The built-in formats live in
//! [`formats`]; a caller can add another by implementing `Sink`.

pub mod formats;
pub mod model;
pub mod sink;

pub use model::{Cell, Column, Report, ReportError};

use formats::{CsvSink, MarkdownSink, TsvSink};

/// CSV as in RFC 4180, with CRLF line endings.
pub fn to_csv(report: &Report) -> String {
    sink::render(report, &mut CsvSink::new())
}

/// Tab-separated values with backslash escapes; a missing cell is `\N`.
pub fn to_tsv(report: &Report) -> String {
    sink::render(report, &mut TsvSink::new())
}

/// A Markdown table with padded columns. Numeric columns are right-aligned.
/// A missing cell is `n/a`.
pub fn to_markdown(report: &Report) -> String {
    sink::render(report, &mut MarkdownSink::new())
}
