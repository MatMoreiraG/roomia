use crate::model::Column;
use crate::sink::Sink;

/// A Markdown table with padded columns. Numeric columns are right-aligned.
/// A missing cell is `n/a`. Rows are kept until `finish`, which knows the
/// column widths.
#[derive(Debug, Default)]
pub struct MarkdownSink {
    header: Vec<String>,
    right: Vec<bool>,
    body: Vec<Vec<String>>,
}

impl MarkdownSink {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Sink for MarkdownSink {
    fn header(&mut self, columns: &[Column]) {
        self.header = columns.iter().map(|c| field(&c.name)).collect();
        self.right = columns.iter().map(|c| c.precision.is_some()).collect();
    }

    fn row(&mut self, cells: &[Option<String>]) {
        let fields = cells
            .iter()
            .map(|c| c.as_deref().map_or_else(|| "n/a".to_string(), field))
            .collect();
        self.body.push(fields);
    }

    fn finish(&mut self) -> String {
        let header = std::mem::take(&mut self.header);
        let right = std::mem::take(&mut self.right);
        let body = std::mem::take(&mut self.body);
        let mut widths: Vec<usize> = header.iter().map(|h| h.chars().count().max(3)).collect();
        for fields in &body {
            for (width, field) in widths.iter_mut().zip(fields) {
                *width = (*width).max(field.chars().count());
            }
        }
        let mut out = line(&header, &widths, &right);
        let rule: Vec<String> = widths
            .iter()
            .zip(&right)
            .map(|(&width, &right)| match right {
                true => format!("{}:", "-".repeat(width - 1)),
                false => "-".repeat(width),
            })
            .collect();
        out.push_str(&format!("| {} |\n", rule.join(" | ")));
        for fields in &body {
            out.push_str(&line(fields, &widths, &right));
        }
        out
    }
}

fn line(fields: &[String], widths: &[usize], right: &[bool]) -> String {
    let padded: Vec<String> = fields
        .iter()
        .zip(widths)
        .zip(right)
        .map(|((field, width), right)| {
            let pad = " ".repeat(width - field.chars().count());
            match right {
                true => format!("{pad}{field}"),
                false => format!("{field}{pad}"),
            }
        })
        .collect();
    format!("| {} |\n", padded.join(" | "))
}

fn field(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('|', "\\|")
        .replace("\r\n", "<br>")
        .replace('\n', "<br>")
}
