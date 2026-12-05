use tabular::{to_csv, to_markdown, to_tsv, Cell, Column, Report};

fn report() -> Report {
    let mut report = Report::new(vec![Column::text("city"), Column::number("temp", 1)]);
    report.push(vec![Cell::Text("Oslo".into()), Cell::Number(-3.25)]).unwrap();
    report.push(vec![Cell::Text("Rio, RJ".into()), Cell::Missing]).unwrap();
    report
}

#[test]
fn csv() {
    assert_eq!(to_csv(&report()), "city,temp\r\nOslo,-3.2\r\n\"Rio, RJ\",\r\n");
}

#[test]
fn tsv() {
    assert_eq!(to_tsv(&report()), "city\ttemp\nOslo\t-3.2\nRio, RJ\t\\N\n");
}

#[test]
fn markdown() {
    assert_eq!(
        to_markdown(&report()),
        "| city    | temp |\n| ------- | ---: |\n| Oslo    | -3.2 |\n| Rio, RJ |  n/a |\n"
    );
}

#[test]
fn rejects_short_rows() {
    let mut report = report();
    assert!(report.push(vec![Cell::Missing]).is_err());
}
