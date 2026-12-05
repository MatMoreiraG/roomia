//! The interface between a report and an output format.

use crate::model::{format_cell, Column, Report};

pub trait Sink {
    /// Called once, before any row.
    fn header(&mut self, columns: &[Column]);
    /// Called once per row, with each cell already formatted by `format_cell`.
    fn row(&mut self, cells: &[Option<String>]);
    /// Returns the rendered output and resets the sink, so it can render again.
    fn finish(&mut self) -> String;
}

/// Feeds `report` through `sink` and returns what the sink produced.
pub fn render(report: &Report, sink: &mut dyn Sink) -> String {
    sink.header(&report.columns);
    for row in &report.rows {
        let cells: Vec<Option<String>> = row
            .iter()
            .zip(&report.columns)
            .map(|(cell, column)| format_cell(cell, column))
            .collect();
        sink.row(&cells);
    }
    sink.finish()
}
