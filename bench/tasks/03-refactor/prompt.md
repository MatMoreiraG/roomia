This Rust crate (`tabular`) renders reports as CSV, TSV and Markdown. All of it sits in `src/lib.rs`, and each format repeats the same cell formatting. Refactor it so a caller can add an output format without touching the crate.

Target layout and API:

- `src/model.rs`: `Column`, `Cell`, `Report`, `ReportError`, and `pub fn format_cell(cell: &Cell, column: &Column) -> Option<String>`, the one place where a cell becomes text (`None` for `Cell::Missing`).
- `src/sink.rs`:

  ```rust
  pub trait Sink {
      /// Called once, before any row.
      fn header(&mut self, columns: &[Column]);
      /// Called once per row, with each cell already formatted by `format_cell`.
      fn row(&mut self, cells: &[Option<String>]);
      /// Returns the rendered output and resets the sink, so it can render again.
      fn finish(&mut self) -> String;
  }

  pub fn render(report: &Report, sink: &mut dyn Sink) -> String;
  ```

- `src/formats/mod.rs` with `csv.rs`, `tsv.rs` and `markdown.rs`, exporting `CsvSink`, `TsvSink` and `MarkdownSink` (each with `new()` and `Default`). Escaping stays in each format; number formatting does not.
- `src/lib.rs` only declares the modules, re-exports, and keeps `to_csv`, `to_tsv` and `to_markdown` as thin wrappers. The existing root API (`to_csv`, `to_tsv`, `to_markdown`, `Column`, `Cell`, `Report`, `ReportError`) keeps working, and the modules are public: `tabular::model`, `tabular::sink`, `tabular::formats`.
- No file under `src/` is longer than 120 lines.

Output must stay byte for byte the same for every report, including odd ones (negative values that round to zero, NaN and infinity, numbers in text columns, CRLF in cells, no rows, no columns). Keep the existing tests passing, add tests for the sinks, and run `cargo test`.
