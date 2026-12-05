//! The built-in output formats.

mod csv;
mod markdown;
mod tsv;

pub use csv::CsvSink;
pub use markdown::MarkdownSink;
pub use tsv::TsvSink;
