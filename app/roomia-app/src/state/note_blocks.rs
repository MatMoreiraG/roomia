//! The small Markdown subset used by the vault's note reader.

use std::{borrow::Cow, iter, mem};

#[derive(Debug, PartialEq, Eq)]
pub enum Block {
    Heading { level: u8, spans: Vec<Span> },
    Lead(Vec<Span>),
    Paragraph(Vec<Span>),
    Bullets(Vec<Vec<Span>>),
    Numbered { start: u64, items: Vec<Vec<Span>> },
    Code(String),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Span {
    Text(String),
    Code(String),
    Wikilink { target: String, label: String },
}

pub fn parse(body: &str) -> Vec<Block> {
    let mut raw_lines = body.lines();
    let mut in_comment = false;
    let mut lines = iter::from_fn(|| {
        for raw in raw_lines.by_ref() {
            let Some(line) = without_comments(raw, &mut in_comment) else {
                continue;
            };
            if let Some((marker, length, _)) = fence(&line) {
                let mut code = Vec::new();
                for raw in raw_lines.by_ref() {
                    if fence(raw).is_some_and(|(end, len, tail)| {
                        end == marker && len >= length && tail.is_empty()
                    }) {
                        break;
                    }
                    code.push(raw);
                }
                return Some(Line::Code(code.join("\n")));
            }
            return Some(Line::Text(line));
        }
        None
    })
    .peekable();

    let mut blocks = Vec::new();
    let mut prose = String::new();
    while let Some(line) = lines.next() {
        let line = match line {
            Line::Text(line) => line,
            Line::Code(code) => {
                flush_prose(&mut blocks, &mut prose);
                blocks.push(Block::Code(code));
                continue;
            }
        };
        let text = line.trim();
        if text.is_empty() {
            flush_prose(&mut blocks, &mut prose);
        } else if let Some((level, title)) = heading(text) {
            flush_prose(&mut blocks, &mut prose);
            blocks.push(Block::Heading {
                level,
                spans: inline(title),
            });
        } else if let Some((number, item)) = list_item(text) {
            flush_prose(&mut blocks, &mut prose);
            let mut item = item.to_owned();
            // Indented source lines continue the item. The renderer supplies the hanging indent.
            while let Some(Line::Text(next)) = lines.peek() {
                if next.trim().is_empty()
                    || !next.starts_with([' ', '\t'])
                    || heading(next.trim()).is_some()
                    || list_item(next.trim()).is_some()
                {
                    break;
                }
                join_line(&mut item, next.trim());
                lines.next();
            }
            let item = inline(&item);
            match (blocks.last_mut(), number) {
                (Some(Block::Bullets(items)), None)
                | (Some(Block::Numbered { items, .. }), Some(_)) => {
                    items.push(item);
                }
                (_, Some(start)) => blocks.push(Block::Numbered {
                    start,
                    items: vec![item],
                }),
                (_, None) => blocks.push(Block::Bullets(vec![item])),
            }
        } else {
            join_line(&mut prose, text);
        }
    }
    flush_prose(&mut blocks, &mut prose);
    blocks
}

enum Line<'a> {
    Text(Cow<'a, str>),
    Code(String),
}

fn join_line(text: &mut String, line: &str) {
    if !text.is_empty() {
        text.push(' ');
    }
    text.push_str(line);
}

fn flush_prose(blocks: &mut Vec<Block>, prose: &mut String) {
    if !prose.is_empty() {
        let spans = inline(prose);
        prose.clear();
        blocks.push(
            if matches!(blocks.as_slice(), [] | [Block::Heading { level: 1, .. }]) {
                Block::Lead(spans)
            } else {
                Block::Paragraph(spans)
            },
        );
    }
}

fn heading(text: &str) -> Option<(u8, &str)> {
    let level = text.bytes().take_while(|&byte| byte == b'#').count();
    let title = &text[level..];
    if !(1..=3).contains(&level) || !title.starts_with(char::is_whitespace) {
        return None;
    }
    let without_closing = title.trim_end_matches('#');
    let title = if without_closing.ends_with(char::is_whitespace) {
        without_closing
    } else {
        title
    };
    Some((level as u8, title.trim()))
}

fn fence(text: &str) -> Option<(u8, usize, &str)> {
    let text = text.trim();
    let marker = *text.as_bytes().first()?;
    if !matches!(marker, b'\x60' | b'~') {
        return None;
    }
    let length = text.bytes().take_while(|&byte| byte == marker).count();
    let tail = text[length..].trim();
    (length >= 3 && (marker != b'`' || !tail.contains('`'))).then_some((marker, length, tail))
}

fn list_item(text: &str) -> Option<(Option<u64>, &str)> {
    if let Some(item) = text.strip_prefix(['-', '*'])
        && item.starts_with(char::is_whitespace)
    {
        return Some((None, item.trim_start()));
    }
    let (number, item) = text.split_once('.')?;
    if !number.bytes().all(|byte| byte.is_ascii_digit()) || !item.starts_with(char::is_whitespace) {
        return None;
    }
    Some((Some(number.parse().ok()?), item.trim_start()))
}

/// The file and line of a code span like `src/lib.rs:12` or `src/lib.rs:12-20`, as the wiki cites
/// its evidence: a path from the project's root.
pub fn code_place(code: &str) -> Option<(&str, u32)> {
    let (path, lines) = code.rsplit_once(':')?;
    let first = lines.split(['-', '–']).next()?;
    let line = first.parse().ok().filter(|&line| line > 0)?;
    let is_path = path.contains(['.', '/']) && !path.starts_with('/') && !path.contains(':');
    is_path.then_some((path, line))
}

/// Closing delimiter of the same length as the opening one, allowing backticks inside code.
fn code_span(text: &str) -> Option<(&str, &str)> {
    let width = text.bytes().take_while(|&byte| byte == b'\x60').count();
    let mut tail = &text[width..];
    while let Some(start) = tail.find('`') {
        tail = &tail[start..];
        let run = tail.bytes().take_while(|&byte| byte == b'\x60').count();
        if run == width {
            let end = text.len() - tail.len();
            let code = &text[width..end];
            let code = code
                .strip_prefix(' ')
                .and_then(|code| code.strip_suffix(' '))
                .filter(|code| !code.trim().is_empty())
                .unwrap_or(code);
            return Some((code, &tail[run..]));
        }
        tail = &tail[run..];
    }
    None
}

fn without_comments<'a>(line: &'a str, in_comment: &mut bool) -> Option<Cow<'a, str>> {
    if !*in_comment && !line.contains("<!--") {
        return Some(Cow::Borrowed(line));
    }
    let mut visible = String::new();
    let mut tail = line;
    loop {
        if *in_comment {
            let Some((_, rest)) = tail.split_once("-->") else {
                break;
            };
            tail = rest;
            *in_comment = false;
        }
        let Some(start) = tail
            .find('`')
            .filter(|&tick| tail.find("<!--").is_some_and(|comment| tick < comment))
        else {
            if let Some((before, rest)) = tail.split_once("<!--") {
                visible.push_str(before);
                tail = rest;
                *in_comment = true;
                continue;
            }
            visible.push_str(tail);
            break;
        };
        let after = &tail[start..];
        let end = code_span(after).map_or_else(
            || start + after.bytes().take_while(|&byte| byte == b'\x60').count(),
            |(_, rest)| tail.len() - rest.len(),
        );
        visible.push_str(&tail[..end]);
        tail = &tail[end..];
    }
    // Ignore standalone comment lines while keeping list/paragraph continuations intact.
    (!visible.trim().is_empty()).then_some(Cow::Owned(visible))
}

fn inline(mut text: &str) -> Vec<Span> {
    let mut spans = Vec::new();
    let mut plain = String::new();
    while let Some(start) = text.find(['`', '[']) {
        plain.push_str(&text[..start]);
        text = &text[start..];
        let parsed = if text.starts_with('`') {
            code_span(text).map(|(code, rest)| (Span::Code(code.into()), rest))
        } else {
            text.strip_prefix("[[")
                .and_then(|tail| tail.split_once("]]"))
                .map(|(target, rest)| {
                    let label = target.split_once('|').map_or_else(
                        || target.split('#').next().unwrap_or(target),
                        |(_, label)| label,
                    );
                    (
                        Span::Wikilink {
                            target: target.into(),
                            label: label.into(),
                        },
                        rest,
                    )
                })
        };
        if let Some((span, rest)) = parsed {
            if !plain.is_empty() {
                spans.push(Span::Text(mem::take(&mut plain)));
            }
            spans.push(span);
            text = rest;
        } else {
            let literal = if text.starts_with('`') {
                text.bytes().take_while(|&byte| byte == b'\x60').count()
            } else {
                1
            };
            plain.push_str(&text[..literal]);
            text = &text[literal..];
        }
    }
    plain.push_str(text);
    if !plain.is_empty() {
        spans.push(Span::Text(plain));
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(prose: &str) -> Vec<Span> {
        vec![Span::Text(prose.into())]
    }

    #[test]
    fn a_code_place_is_a_project_path_and_a_line() {
        assert_eq!(code_place("src/lib.rs:12"), Some(("src/lib.rs", 12)));
        assert_eq!(code_place("build.rs:3-9"), Some(("build.rs", 3)));
        for other in [
            "src/lib.rs",
            "src/lib.rs:0",
            "src/lib.rs:x",
            "std::fs::read",
            "/etc/hosts:1",
            "http://a.b:80",
            "key:1",
        ] {
            assert_eq!(code_place(other), None, "{other}");
        }
    }

    #[test]
    fn parses_vault_blocks() {
        let cases = [
            ("\r\n<!-- only a comment\r\n\r\n# hidden\r\n-->\r\n", vec![]),
            (
                "\nA summary with a\nwrapped source line.\n\n\nSecond paragraph.\n",
                vec![
                    Block::Lead(text("A summary with a wrapped source line.")),
                    Block::Paragraph(text("Second paragraph.")),
                ],
            ),
            (
                "# First\n## Second ##\n### C#\n#hashtag\n",
                vec![
                    Block::Heading {
                        level: 1,
                        spans: text("First"),
                    },
                    Block::Heading {
                        level: 2,
                        spans: text("Second"),
                    },
                    Block::Heading {
                        level: 3,
                        spans: text("C#"),
                    },
                    Block::Paragraph(text("#hashtag")),
                ],
            ),
            (
                "# Title\n\nLead under the title.\n\nSecond paragraph.",
                vec![
                    Block::Heading {
                        level: 1,
                        spans: text("Title"),
                    },
                    Block::Lead(text("Lead under the title.")),
                    Block::Paragraph(text("Second paragraph.")),
                ],
            ),
            (
                "## Defines\n\n<!-- roomia:gen defines -->\n- `AgentIcon`\n\n* Another\n  definition\n<!-- roomia:end defines -->\n\n3. first\n9. second\n\nEnd.",
                vec![
                    Block::Heading {
                        level: 2,
                        spans: text("Defines"),
                    },
                    Block::Bullets(vec![
                        vec![Span::Code("AgentIcon".into())],
                        text("Another definition"),
                    ]),
                    Block::Numbered {
                        start: 3,
                        items: vec![text("first"), text("second")],
                    },
                    Block::Paragraph(text("End.")),
                ],
            ),
            (
                "````rust\r\n    let x = \"[[plain]]\";\r\n\r\n```\r\n<!-- literal -->\r\n````\r\n~~~txt\r\nfoo\r\n~~~\r\n```\r\nend",
                vec![
                    Block::Code("    let x = \"[[plain]]\";\n\n```\n<!-- literal -->".into()),
                    Block::Code("foo".into()),
                    Block::Code("end".into()),
                ],
            ),
            (
                "before<!-- comment\n- hidden\n--> after\n\n# [[Title#part|Section]]\n- [[note.md]]",
                vec![
                    Block::Lead(text("before after")),
                    Block::Heading {
                        level: 1,
                        spans: vec![Span::Wikilink {
                            target: "Title#part|Section".into(),
                            label: "Section".into(),
                        }],
                    },
                    Block::Bullets(vec![vec![Span::Wikilink {
                        target: "note.md".into(),
                        label: "note.md".into(),
                    }]]),
                ],
            ),
        ];
        for (source, blocks) in cases {
            assert_eq!(parse(source), blocks, "{source:?}");
        }
    }

    #[test]
    fn parses_inline_code_and_wikilinks() {
        let cases = [
            (
                "é [[a#section]] and `key`.",
                vec![
                    Span::Text("é ".into()),
                    Span::Wikilink {
                        target: "a#section".into(),
                        label: "a".into(),
                    },
                    Span::Text(" and ".into()),
                    Span::Code("key".into()),
                    Span::Text(".".into()),
                ],
            ),
            (
                "`` `[[literal]]` <!-- shown --> ``<!-- hidden -->",
                vec![Span::Code("`[[literal]]` <!-- shown -->".into())],
            ),
            (
                "Unclosed [[link and `code",
                text("Unclosed [[link and `code"),
            ),
            ("```literal```", vec![Span::Code("literal".into())]),
        ];
        for (source, spans) in cases {
            assert_eq!(parse(source), [Block::Lead(spans)], "{source:?}");
        }
    }
}
