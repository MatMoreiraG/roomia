use crate::model::Column;
use crate::sink::Sink;

/// CSV as in RFC 4180, with CRLF line endings. A missing cell is empty.
#[derive(Debug, Default)]
pub struct CsvSink {
    out: String,
}

impl CsvSink {
    pub fn new() -> Self {
        Self::default()
    }

    fn line<'a>(&mut self, fields: impl Iterator<Item = Option<&'a str>>) {
        let fields: Vec<String> = fields.map(|f| f.map(field).unwrap_or_default()).collect();
        self.out.push_str(&fields.join(","));
        self.out.push_str("\r\n");
    }
}

impl Sink for CsvSink {
    fn header(&mut self, columns: &[Column]) {
        self.line(columns.iter().map(|c| Some(c.name.as_str())));
    }

    fn row(&mut self, cells: &[Option<String>]) {
        self.line(cells.iter().map(|c| c.as_deref()));
    }

    fn finish(&mut self) -> String {
        std::mem::take(&mut self.out)
    }
}

fn field(text: &str) -> String {
    let needs_quotes = text.contains([',', '"', '\n', '\r'])
        || text.starts_with(' ')
        || text.ends_with(' ');
    if needs_quotes {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text.to_string()
    }
}
