use crate::model::Column;
use crate::sink::Sink;

/// Tab-separated values with backslash escapes; a missing cell is `\N`.
#[derive(Debug, Default)]
pub struct TsvSink {
    out: String,
}

impl TsvSink {
    pub fn new() -> Self {
        Self::default()
    }

    fn line<'a>(&mut self, fields: impl Iterator<Item = Option<&'a str>>) {
        let fields: Vec<String> = fields
            .map(|f| f.map_or_else(|| "\\N".to_string(), field))
            .collect();
        self.out.push_str(&fields.join("\t"));
        self.out.push('\n');
    }
}

impl Sink for TsvSink {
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
