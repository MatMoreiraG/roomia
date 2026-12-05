use std::path::Path;
use tabular::formats::{CsvSink, MarkdownSink, TsvSink};
use tabular::model::format_cell;
use tabular::sink::{render, Sink};
use tabular::{to_csv, to_markdown, to_tsv, Cell, Column, Report};

fn tricky() -> Report {
    let mut report = Report::new(vec![
        Column::text("name"),
        Column::number("score, pts", 2),
        Column::number("ratio", 0),
        Column::text("note|x"),
        Column::text("raw"),
    ]);
    let t = |s: &str| Cell::Text(s.to_string());
    report.push(vec![t("Zoë ñ"), Cell::Number(-0.001), Cell::Number(-0.4), t("a|b"), Cell::Number(0.1 + 0.2)]).unwrap();
    report.push(vec![t(" lead"), Cell::Number(f64::NAN), Cell::Number(1e21), t("say \"hi\""), Cell::Number(-0.0)]).unwrap();
    report.push(vec![t("line\nbreak"), Cell::Number(f64::INFINITY), Cell::Number(2.5), t("crlf\r\nend"), Cell::Missing]).unwrap();
    report.push(vec![t("tab\there"), Cell::Missing, Cell::Number(-7.5), t("back\\slash"), t("12")]).unwrap();
    report.push(vec![Cell::Missing, Cell::Number(1234.565), t("txt"), Cell::Missing, Cell::Number(1e-7)]).unwrap();
    report
}

const TRICKY_CSV: &str = "name,\"score, pts\",ratio,note|x,raw\r\nZoë ñ,0.00,0,a|b,0.30000000000000004\r\n\" lead\",NaN,1000000000000000000000,\"say \"\"hi\"\"\",-0\r\n\"line\nbreak\",inf,2,\"crlf\r\nend\",\r\ntab\there,,-8,back\\slash,12\r\n,1234.57,txt,,0.0000001\r\n";
const TRICKY_TSV: &str = "name\tscore, pts\tratio\tnote|x\traw\nZoë ñ\t0.00\t0\ta|b\t0.30000000000000004\n lead\tNaN\t1000000000000000000000\tsay \"hi\"\t-0\nline\\nbreak\tinf\t2\tcrlf\\r\\nend\t\\N\ntab\\there\t\\N\t-8\tback\\\\slash\t12\n\\N\t1234.57\ttxt\t\\N\t0.0000001\n";
const TRICKY_MD: &str = "| name          | score, pts |                  ratio | note\\|x     | raw                 |\n| ------------- | ---------: | ---------------------: | ----------- | ------------------- |\n| Zoë ñ         |       0.00 |                      0 | a\\|b        | 0.30000000000000004 |\n|  lead         |        NaN | 1000000000000000000000 | say \"hi\"    | -0                  |\n| line<br>break |        inf |                      2 | crlf<br>end | n/a                 |\n| tab\there      |        n/a |                     -8 | back\\\\slash | 12                  |\n| n/a           |    1234.57 |                    txt | n/a         | 0.0000001           |\n";

#[test]
fn root_functions_keep_their_output() {
    let report = tricky();
    assert_eq!(to_csv(&report), TRICKY_CSV);
    assert_eq!(to_tsv(&report), TRICKY_TSV);
    assert_eq!(to_markdown(&report), TRICKY_MD);
    let empty = Report::new(vec![Column::text("only")]);
    assert_eq!(to_csv(&empty), "only\r\n");
    assert_eq!(to_tsv(&empty), "only\n");
    assert_eq!(to_markdown(&empty), "| only |\n| ---- |\n");
    let none = Report::default();
    assert_eq!(to_csv(&none), "\r\n");
    assert_eq!(to_tsv(&none), "\n");
    assert_eq!(to_markdown(&none), "|  |\n|  |\n");
}

#[test]
fn sinks_render_the_same_and_can_be_reused() {
    let report = tricky();
    let mut csv = CsvSink::new();
    let mut tsv = TsvSink::default();
    let mut md = MarkdownSink::new();
    for _ in 0..2 {
        assert_eq!(render(&report, &mut csv), TRICKY_CSV);
        assert_eq!(render(&report, &mut tsv), TRICKY_TSV);
        assert_eq!(render(&report, &mut md), TRICKY_MD);
    }
    let small = Report::new(vec![Column::number("n", 1)]);
    assert_eq!(render(&small, &mut md), "|   n |\n| --: |\n");
    assert_eq!(render(&small, &mut csv), "n\r\n");
}

#[test]
fn format_cell_is_the_shared_formatter() {
    let two = Column::number("x", 2);
    let text = Column::text("x");
    assert_eq!(format_cell(&Cell::Number(-0.001), &two).as_deref(), Some("0.00"));
    assert_eq!(format_cell(&Cell::Number(-0.006), &two).as_deref(), Some("-0.01"));
    assert_eq!(format_cell(&Cell::Number(f64::NAN), &two).as_deref(), Some("NaN"));
    assert_eq!(format_cell(&Cell::Number(f64::NEG_INFINITY), &two).as_deref(), Some("-inf"));
    assert_eq!(format_cell(&Cell::Number(-0.0), &text).as_deref(), Some("-0"));
    assert_eq!(format_cell(&Cell::Number(2.0), &text).as_deref(), Some("2"));
    assert_eq!(format_cell(&Cell::Text("a,b".into()), &two).as_deref(), Some("a,b"));
    assert_eq!(format_cell(&Cell::Missing, &two), None);
}

#[derive(Default)]
struct Recorder {
    events: Vec<String>,
}

impl Sink for Recorder {
    fn header(&mut self, columns: &[Column]) {
        let names: Vec<&str> = columns.iter().map(|c| c.name.as_str()).collect();
        self.events.push(format!("header {}", names.join("/")));
    }

    fn row(&mut self, cells: &[Option<String>]) {
        let cells: Vec<String> = cells.iter().map(|c| c.clone().unwrap_or_else(|| "<none>".into())).collect();
        self.events.push(format!("row {}", cells.join("/")));
    }

    fn finish(&mut self) -> String {
        let out = self.events.join("\n");
        self.events.clear();
        out
    }
}

#[test]
fn a_caller_can_add_a_format() {
    let mut report = Report::new(vec![Column::text("a"), Column::number("b", 1)]);
    report.push(vec![Cell::Text("x".into()), Cell::Number(-0.04)]).unwrap();
    report.push(vec![Cell::Missing, Cell::Number(2.25)]).unwrap();
    let mut recorder = Recorder::default();
    let out = render(&report, &mut recorder);
    assert_eq!(out, "header a/b\nrow x/0.0\nrow <none>/2.2");
    assert_eq!(render(&Report::default(), &mut recorder), "header ");
}

fn source(path: &str) -> String {
    let full = Path::new(env!("CARGO_MANIFEST_DIR")).join(path);
    std::fs::read_to_string(&full).unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn rust_files(dir: &Path, found: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, found);
        } else if path.extension().is_some_and(|e| e == "rs") {
            found.push(path);
        }
    }
}

#[test]
fn layout() {
    for path in ["src/lib.rs", "src/model.rs", "src/sink.rs", "src/formats/mod.rs", "src/formats/csv.rs", "src/formats/tsv.rs", "src/formats/markdown.rs"] {
        source(path);
    }
    let mut files = Vec::new();
    rust_files(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut files);
    for file in files {
        let lines = std::fs::read_to_string(&file).unwrap().lines().count();
        assert!(lines <= 120, "{} has {lines} lines", file.display());
    }
    for path in ["src/lib.rs", "src/formats/csv.rs", "src/formats/tsv.rs", "src/formats/markdown.rs"] {
        let text = source(path);
        assert!(!text.contains("is_nan") && !text.contains("NaN"), "{path} formats numbers");
        assert!(!text.contains("Cell::Number"), "{path} formats numbers");
    }
    let lib = source("src/lib.rs");
    assert!(!lib.contains("push_str") && !lib.contains(".replace("), "lib.rs still renders");
}
