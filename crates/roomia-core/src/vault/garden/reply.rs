use super::*;

// ---------------------------------------------------------------------------------------------
// Reply parser
// ---------------------------------------------------------------------------------------------

/// One `=== note: TITLE ===` block of a reply.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReplyNote {
    pub title: String,
    /// The `summary:` line.
    pub summary: Option<String>,
    /// Text after the summary and before the first section (a summary over one line).
    pub lead: String,
    /// `(heading, text)` in reply order.
    pub sections: Vec<(String, String)>,
}

/// What a concept batch may answer instead of a note.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    NotAConcept,
    /// The term is another name of this note.
    AliasOf(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplyVerdict {
    pub title: String,
    pub verdict: Verdict,
}

/// A parsed gardener reply.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reply {
    pub notes: Vec<ReplyNote>,
    pub verdicts: Vec<ReplyVerdict>,
    /// `===` lines the parser could not read.
    pub unreadable: Vec<String>,
}

pub(super) fn is_fence(line: &str) -> bool {
    let line = line.trim_start();
    line.starts_with("```") || line.starts_with("~~~")
}

/// The inside of a `=== ... ===` line.
fn block_header(line: &str) -> Option<&str> {
    let line = line.trim();
    let inner = line.strip_prefix("===")?.strip_suffix("===")?;
    let inner = inner.trim_matches('=').trim();
    (!inner.is_empty()).then_some(inner)
}

/// `rest` after `prefix`, without case.
fn strip_prefix_nocase<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &text[prefix.len()..])
}

fn clean_name(text: &str) -> String {
    text.trim()
        .trim_matches(['`', '*', '"', '\'', '[', ']'])
        .trim()
        .to_owned()
}

fn parse_verdict(inner: &str) -> Option<ReplyVerdict> {
    let (title, verdict) = inner.split_once('|')?;
    let verdict = verdict.trim();
    let verdict = if let Some(target) = strip_prefix_nocase(verdict, "alias-of:")
        .or_else(|| strip_prefix_nocase(verdict, "alias of:"))
    {
        let target = clean_name(target);
        (!target.is_empty()).then_some(Verdict::AliasOf(target))?
    } else if verdict
        .trim_end_matches('.')
        .eq_ignore_ascii_case("not a concept")
    {
        Verdict::NotAConcept
    } else {
        return None;
    };
    let title = clean_name(title);
    (!title.is_empty()).then_some(ReplyVerdict { title, verdict })
}

/// A `## ` heading line, outside code; `###` and deeper are text.
fn section_heading(line: &str) -> Option<String> {
    let rest = line.strip_prefix("## ")?;
    let name = rest
        .trim()
        .trim_end_matches('#')
        .trim()
        .trim_matches(['*', '_'])
        .trim();
    (!name.is_empty()).then(|| name.to_owned())
}

/// A `summary:` line, tolerating bold and a bullet.
fn summary_line(line: &str) -> Option<String> {
    let line = line.trim().trim_start_matches(['-', '*', ' ']).trim_start();
    let rest = strip_prefix_nocase(line, "summary:")
        .or_else(|| strip_prefix_nocase(line, "summary**:"))
        .or_else(|| strip_prefix_nocase(line, "summary:**"))?;
    Some(rest.trim().trim_matches('*').trim().to_owned())
}

/// Text with a dangling closing fence (a reply wrapped in one fence) dropped, trimmed.
fn finish_text(text: &str) -> String {
    let fences = text.lines().filter(|line| is_fence(line)).count();
    let mut text = text.trim_end().to_owned();
    if fences % 2 == 1
        && let Some(last) = text.lines().last()
        && is_fence(last)
    {
        let cut = text.len() - last.len();
        text.truncate(cut);
    }
    text.trim().to_owned()
}

/// Reads a gardener reply (see the module docs). Text outside blocks is ignored; a block runs
/// to the next `===` line or the end.
pub fn parse_reply(reply: &str) -> Reply {
    let mut parsed = Reply::default();
    let mut current: Option<ReplyNote> = None;
    let mut section: Option<(String, String)> = None;
    let mut fenced = false;
    let close = |current: &mut Option<ReplyNote>,
                 section: &mut Option<(String, String)>,
                 notes: &mut Vec<ReplyNote>| {
        if let Some(mut note) = current.take() {
            if let Some((name, text)) = section.take() {
                note.sections.push((name, finish_text(&text)));
            }
            note.lead = finish_text(&note.lead);
            notes.push(note);
        }
        *section = None;
    };
    for line in reply.lines() {
        if !fenced && let Some(inner) = block_header(line) {
            close(&mut current, &mut section, &mut parsed.notes);
            if let Some(title) = strip_prefix_nocase(inner, "note:") {
                current = Some(ReplyNote {
                    title: clean_name(title),
                    ..ReplyNote::default()
                });
            } else if let Some(rest) = strip_prefix_nocase(inner, "verdict:") {
                match parse_verdict(rest) {
                    Some(verdict) => parsed.verdicts.push(verdict),
                    None => parsed.unreadable.push(line.trim().to_owned()),
                }
            } else if !inner.eq_ignore_ascii_case("end") {
                parsed.unreadable.push(line.trim().to_owned());
            }
            continue;
        }
        let Some(note) = current.as_mut() else {
            continue;
        };
        if is_fence(line) {
            fenced = !fenced;
        }
        if !fenced
            && !is_fence(line)
            && let Some(name) = section_heading(line)
        {
            if let Some((name, text)) = section.take() {
                note.sections.push((name, finish_text(&text)));
            }
            section = Some((name, String::new()));
            continue;
        }
        match section.as_mut() {
            Some((_, text)) => {
                text.push_str(line);
                text.push('\n');
            }
            None if note.summary.is_none() && note.lead.trim().is_empty() => {
                if let Some(summary) = summary_line(line) {
                    note.summary = Some(summary);
                } else if !line.trim().is_empty() {
                    note.lead.push_str(line);
                    note.lead.push('\n');
                }
            }
            None => {
                note.lead.push_str(line);
                note.lead.push('\n');
            }
        }
    }
    close(&mut current, &mut section, &mut parsed.notes);
    parsed
}

// ---------------------------------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------------------------------

/// Words of prose outside fenced code.
fn count_words(text: &str) -> usize {
    let mut fenced = false;
    let mut words = 0;
    for line in text.lines() {
        if is_fence(line) {
            fenced = !fenced;
            continue;
        }
        if !fenced {
            words += line
                .split_whitespace()
                .filter(|word| word.chars().any(char::is_alphanumeric))
                .count();
        }
    }
    words
}

fn normalized(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// The reasons a reply note cannot be filed for `item`; empty when it passes. `probe` answers
/// whether a name the inventory does not know is still in the workspace (`git grep -F -q`).
pub fn validate(
    item: &BatchItem,
    note: &ReplyNote,
    inventory: &Inventory,
    probe: &dyn Fn(&str) -> bool,
) -> Vec<String> {
    let mut reasons = Vec::new();
    match note.summary.as_deref().map(str::trim) {
        None | Some("") => reasons.push("no summary line".to_owned()),
        Some(summary) => {
            let chars = summary.chars().count();
            if chars > SUMMARY_CHARS {
                reasons.push(format!(
                    "the summary is {chars} characters (at most {SUMMARY_CHARS})"
                ));
            }
            let name = normalized(&item.title);
            let short = normalized(item.title.rsplit('.').next_back().unwrap_or(&item.title));
            let said = normalized(summary);
            if said == name || said == short || summary.ends_with("not described yet") {
                reasons.push("the summary only repeats the name".to_owned());
            } else if count_words(summary) < 3 {
                reasons.push("the summary is too short to say what it does".to_owned());
            }
        }
    }
    if !note.lead.trim().is_empty() {
        reasons.push("the summary is more than one line".to_owned());
    }

    let schema = item.kind.sections();
    let mut seen = BTreeSet::new();
    let mut words = 0;
    for (name, text) in &note.sections {
        let Some(section) = schema.iter().find(|s| s.name.eq_ignore_ascii_case(name)) else {
            reasons.push(format!("unknown section {name}"));
            continue;
        };
        if section.generated {
            reasons.push(format!("writes the generated section {}", section.name));
            continue;
        }
        if !seen.insert(section.name) {
            reasons.push(format!("section {} twice", section.name));
            continue;
        }
        if section.name == RELATED {
            continue;
        }
        let count = count_words(text);
        if count > SECTION_WORDS {
            reasons.push(format!(
                "section {} has {count} words (at most {SECTION_WORDS})",
                section.name
            ));
        }
        words += count;
    }
    for required in required_sections(item.kind) {
        match note
            .sections
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(required))
        {
            None => reasons.push(format!("missing section {required}")),
            Some((_, text)) if text.trim().is_empty() => {
                reasons.push(format!("empty section {required}"))
            }
            Some(_) => {}
        }
    }
    if let Some((min, max)) = word_bounds(item.kind, item.lines)
        && !(min..=max).contains(&words)
    {
        reasons.push(format!("{words} words (expected {min}-{max})"));
    }

    let prose = prose_text(note);
    for issue in fact_check_with(&prose, inventory, probe) {
        reasons.push(match issue.kind {
            FactKind::MissingIdentifier => format!("mentions missing `{}`", issue.token),
            FactKind::MissingSection => format!("mentions missing section `{}`", issue.token),
        });
    }
    let secrets: BTreeSet<&str> = scan_secrets(&prose)
        .iter()
        .map(|finding| finding.kind.name())
        .collect();
    for kind in secrets {
        reasons.push(format!("contains a likely secret ({kind})"));
    }
    reasons
}

/// The summary and sections of a reply note as one markdown text.
fn prose_text(note: &ReplyNote) -> String {
    let mut text = format!("{}\n", note.summary.as_deref().unwrap_or(""));
    if !note.lead.is_empty() {
        let _ = writeln!(text, "{}", note.lead);
    }
    for (name, body) in &note.sections {
        let _ = write!(text, "\n## {name}\n\n{body}\n");
    }
    text
}
