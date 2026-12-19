//! The Memory tab's Finder: Ctrl+F over the whole vault. No GPUI types and no file reads; the
//! caller hands in what it knows of each note.
//!
//! Matching is case and accent insensitive. A word of the query matches a field when the field
//! contains it, when its letters appear in order in a short field (a subsequence), or, for a word
//! of [`TYPO_MIN_CHARS`] or more characters, when a word of the field is one edit away (a missing,
//! extra or wrong letter, or two letters swapped). A query of several words needs every word to
//! match somewhere in the note, not always in the same field.
//!
//! Every hit lists the reasons it matched, strongest first (see [`Reason`]). Hits are ordered by
//! one weighted score, see [`score`]: match strength first, then notes the person opened or wrote,
//! then the most recent, with the number of mentions as a minor term. Equal scores go to the path.

mod words {
    use roomia_i18n::t;

    pub fn reason_title() -> &'static str {
        t("finder.reason.title", "title")
    }
    pub fn reason_alias() -> &'static str {
        t("finder.reason.alias", "alias")
    }
    pub fn reason_author() -> &'static str {
        t("finder.reason.author", "author")
    }
    pub fn reason_tag() -> &'static str {
        t("finder.reason.tag", "tag")
    }
    pub fn reason_heading() -> &'static str {
        t("finder.reason.heading", "heading")
    }
    pub fn reason_link() -> &'static str {
        t("finder.reason.link", "link")
    }
    pub fn reason_text() -> &'static str {
        t("finder.reason.text", "text")
    }
    pub fn text_match(reason: &str, line: usize, count: usize) -> String {
        t(
            "finder.reason.text_match",
            "{reason} · line {line} · {count}x",
        )
        .replace("{reason}", reason)
        .replace("{line}", &line.to_string())
        .replace("{count}", &count.to_string())
    }
}

/// Notes the recent list keeps.
pub const RECENT_LIMIT: usize = 8;

/// Characters of a hit's one-line summary.
const SUMMARY_CHARS: usize = 110;

/// A query word of at least this many characters tolerates one typo.
pub const TYPO_MIN_CHARS: usize = 4;

/// What the Finder knows of one note. `body` may be empty (the Memory snapshot keeps stubs).
#[derive(Clone, Copy, Debug)]
pub struct Candidate<'a> {
    pub path: &'a str,
    pub title: &'a str,
    pub aliases: &'a [&'a str],
    /// The name a wikilink to this note uses (the file stem).
    pub link_target: &'a str,
    /// The `[[wikilinks]]` the note makes.
    pub links: &'a [String],
    pub author: Option<&'a str>,
    pub tags: &'a [&'a str],
    pub summary: Option<&'a str>,
    pub body: &'a str,
    /// The note's date, `YYYY-MM-DD` at the start (the `created` field). Newer ranks higher.
    pub date: Option<&'a str>,
    /// The person wrote this note (it has no `writer`).
    pub written: bool,
}

/// Why a note matched. The order is the strength: the first one is the strongest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reason {
    Title,
    Alias,
    Author,
    Tag,
    Heading,
    Link,
    Text,
}

impl Reason {
    /// The word the row's tag shows.
    pub fn label(self) -> &'static str {
        match self {
            Self::Title => words::reason_title(),
            Self::Alias => words::reason_alias(),
            Self::Author => words::reason_author(),
            Self::Tag => words::reason_tag(),
            Self::Heading => words::reason_heading(),
            Self::Link => words::reason_link(),
            Self::Text => words::reason_text(),
        }
    }

    /// Points of match strength. The gaps are wider than any [`Quality`] bonus.
    fn weight(self) -> u64 {
        match self {
            Self::Title => 140,
            Self::Alias => 120,
            Self::Author => 100,
            Self::Tag => 80,
            Self::Heading => 60,
            Self::Link => 40,
            Self::Text => 20,
        }
    }
}

/// Where the first text match is and how often the query shows up. `line` counts from 1 in the
/// note body (the frontmatter is not counted).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextMatch {
    pub line: usize,
    pub count: usize,
}

/// One result row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    pub path: String,
    pub title: String,
    /// Strongest first. Empty when there is no query (the note is in the recent list).
    pub reasons: Vec<Reason>,
    /// Set when `reasons` has [`Reason::Text`].
    pub text: Option<TextMatch>,
    /// One line: the note's summary, else its first line of text, else the title.
    pub summary: String,
    pub score: u64,
}

impl Hit {
    /// The strongest reason, which gives the row's tag and its colour.
    pub fn strongest(&self) -> Option<Reason> {
        self.reasons.first().copied()
    }
}

/// The labels for a result row, strongest first.
pub fn reason_labels(hit: &Hit) -> impl Iterator<Item = String> + '_ {
    hit.reasons
        .iter()
        .map(move |&reason| reason_label(reason, hit.text))
}

/// The text reason includes where it first matched and how many times it matched.
fn reason_label(reason: Reason, text: Option<TextMatch>) -> String {
    match (reason, text) {
        (Reason::Text, Some(found)) => {
            words::text_match(reason.label(), found.line, found.count)
        }
        _ => reason.label().to_owned(),
    }
}

/// Notes opened lately, newest first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Recents {
    paths: Vec<String>,
}

impl Recents {
    /// Records that `path` was opened: it moves to the front.
    pub fn touch(&mut self, path: &str) {
        self.paths.retain(|known| known != path);
        self.paths.insert(0, path.to_owned());
        self.paths.truncate(RECENT_LIMIT);
    }

    pub fn paths(&self) -> &[String] {
        &self.paths
    }

    /// How recent `path` is: 0 is the newest. `None` if it is not in the list.
    fn rank(&self, path: &str) -> Option<usize> {
        self.paths.iter().position(|known| known == path)
    }
}

/// How well one word matched one field: higher is better.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Quality {
    Typo,
    Subsequence,
    Substring,
    Prefix,
    Exact,
}

impl Quality {
    fn bonus(self) -> u64 {
        match self {
            Self::Typo => 1,
            Self::Subsequence => 3,
            Self::Substring => 6,
            Self::Prefix => 8,
            Self::Exact => 10,
        }
    }
}

/// One letter without its case and accent.
fn fold(c: char) -> char {
    let c = c.to_lowercase().next().unwrap_or(c);
    match c {
        'á' | 'à' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => 'a',
        'ç' | 'ć' | 'č' => 'c',
        'ď' => 'd',
        'é' | 'è' | 'ê' | 'ë' | 'ē' | 'ę' | 'ě' => 'e',
        'í' | 'ì' | 'î' | 'ï' | 'ī' => 'i',
        'ł' => 'l',
        'ñ' | 'ń' | 'ň' => 'n',
        'ó' | 'ò' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ő' => 'o',
        'ř' => 'r',
        'š' | 'ś' => 's',
        'ť' => 't',
        'ú' | 'ù' | 'û' | 'ü' | 'ū' | 'ů' | 'ű' => 'u',
        'ý' | 'ÿ' => 'y',
        'ž' | 'ź' | 'ż' => 'z',
        other => other,
    }
}

/// `text` lowercase and without accents. One letter in, at most one out, so a position in the
/// result is a position in the text.
fn normalize(text: &str) -> String {
    text.chars()
        .filter(|c| !('\u{300}'..='\u{36f}').contains(c))
        .map(fold)
        .collect()
}

fn split_words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
}

/// Whether the letters of `needle` appear in `text` in order.
fn is_subsequence(needle: &str, text: &str) -> bool {
    let mut letters = text.chars();
    needle.chars().all(|n| letters.any(|c| c == n))
}

/// Whether `a` and `b` are at most one edit apart: one letter more, less or different, or two
/// neighbours swapped.
fn within_one_edit(a: &str, b: &str) -> bool {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let (short, long) = if a.len() <= b.len() {
        (&a, &b)
    } else {
        (&b, &a)
    };
    if long.len() - short.len() > 1 {
        return false;
    }
    if short.len() == long.len() {
        let wrong: Vec<usize> = (0..a.len()).filter(|&i| a[i] != b[i]).collect();
        return match wrong.as_slice() {
            [] | [_] => true,
            [i, j] => *j == i + 1 && a[*i] == b[*j] && a[*j] == b[*i],
            _ => false,
        };
    }
    let start = (0..short.len())
        .find(|&i| short[i] != long[i])
        .unwrap_or(short.len());
    short[start..] == long[start + 1..]
}

/// Whether some word of `text` is one edit from `term` (or from its start, so a half-typed
/// word with a typo still matches). Only for a `term` long enough to tolerate a typo.
fn typo_match(term: &str, text: &str) -> bool {
    let size = term.chars().count();
    size >= TYPO_MIN_CHARS
        && split_words(text).any(|word| {
            within_one_edit(word, term) || {
                let start: String = word.chars().take(size).collect();
                start.chars().count() == size && within_one_edit(&start, term)
            }
        })
}

/// How well `term` matches the normalized `text`. `loose` also allows a subsequence, which only
/// suits short fields.
fn quality(text: &str, term: &str, loose: bool) -> Option<Quality> {
    if text == term {
        Some(Quality::Exact)
    } else if text.starts_with(term) {
        Some(Quality::Prefix)
    } else if text.contains(term) {
        Some(Quality::Substring)
    } else if loose && is_subsequence(term, text) {
        Some(Quality::Subsequence)
    } else if typo_match(term, text) {
        Some(Quality::Typo)
    } else {
        None
    }
}

/// The best quality among `texts`.
fn best<'a>(
    texts: impl IntoIterator<Item = &'a String>,
    term: &str,
    loose: bool,
) -> Option<Quality> {
    texts
        .into_iter()
        .filter_map(|text| quality(text, term, loose))
        .max()
}

/// The text of the Markdown headings in `body`.
fn headings(body: &str) -> impl Iterator<Item = &str> {
    body.lines()
        .map(str::trim_start)
        .filter(|line| line.starts_with('#'))
        .map(|line| line.trim_start_matches('#').trim())
        .filter(|text| !text.is_empty())
}

/// A note's searchable text, normalized once per search.
struct Folded {
    title: String,
    aliases: Vec<String>,
    author: Vec<String>,
    tags: Vec<String>,
    headings: Vec<String>,
    links: Vec<String>,
    lines: Vec<String>,
}

impl Folded {
    fn new(note: &Candidate) -> Self {
        Self {
            title: normalize(note.title),
            aliases: note.aliases.iter().map(|alias| normalize(alias)).collect(),
            author: note.author.map(normalize).into_iter().collect(),
            tags: note
                .tags
                .iter()
                .map(|tag| normalize(tag.trim_start_matches('#')))
                .collect(),
            headings: headings(note.body).map(normalize).collect(),
            links: std::iter::once(note.link_target)
                .chain(note.links.iter().map(String::as_str))
                .map(normalize)
                .collect(),
            lines: note.body.lines().map(normalize).collect(),
        }
    }

    /// How `term` matches each place but the text, strongest place first.
    fn field_matches(&self, term: &str) -> Vec<(Reason, Quality)> {
        let title = quality(&self.title, term, true);
        let found = [
            (Reason::Title, title),
            (Reason::Alias, best(&self.aliases, term, true)),
            (Reason::Author, best(&self.author, term, true)),
            (Reason::Tag, best(&self.tags, term, true)),
            (Reason::Heading, best(&self.headings, term, true)),
            (Reason::Link, best(&self.links, term, true)),
        ];
        found
            .into_iter()
            .filter_map(|(reason, found)| Some((reason, found?)))
            .collect()
    }

    /// Where `term` first shows in the text and how many times. A word one typo away counts when
    /// the term is not there exactly.
    fn text_matches(&self, term: &str) -> Option<(TextMatch, Quality)> {
        let exact: Vec<usize> = self
            .lines
            .iter()
            .map(|line| line.matches(term).count())
            .collect();
        let (counts, quality) = if exact.iter().any(|&n| n > 0) {
            (exact, Quality::Substring)
        } else if term.chars().count() >= TYPO_MIN_CHARS {
            let size = term.chars().count();
            let fuzzy: Vec<usize> = self
                .lines
                .iter()
                .map(|line| {
                    split_words(line)
                        .filter(|word| {
                            within_one_edit(word, term)
                                || (word.chars().count() > size && typo_match(term, word))
                        })
                        .count()
                })
                .collect();
            (fuzzy, Quality::Typo)
        } else {
            return None;
        };
        let line = counts.iter().position(|&n| n > 0)?;
        Some((
            TextMatch {
                line: line + 1,
                count: counts.iter().sum(),
            },
            quality,
        ))
    }
}

/// What a note matched: the reasons, the weakest word's strength, the text match.
struct Found {
    reasons: Vec<Reason>,
    strength: u64,
    text: Option<TextMatch>,
}

/// Matches every word of `terms` (all must match somewhere) against `note`.
fn locate(note: &Candidate, terms: &[String]) -> Option<Found> {
    let folded = Folded::new(note);
    let mut reasons = Vec::new();
    let mut strength = u64::MAX;
    let mut text: Option<TextMatch> = None;
    for term in terms {
        let mut best_points = 0;
        for (reason, quality) in folded.field_matches(term) {
            reasons.push(reason);
            best_points = best_points.max(reason.weight() + quality.bonus());
        }
        if let Some((found, quality)) = folded.text_matches(term) {
            reasons.push(Reason::Text);
            best_points = best_points.max(Reason::Text.weight() + quality.bonus());
            text = Some(match text {
                Some(before) => TextMatch {
                    line: before.line.min(found.line),
                    count: before.count + found.count,
                },
                None => found,
            });
        }
        if best_points == 0 {
            return None;
        }
        strength = strength.min(best_points);
    }
    reasons.sort();
    reasons.dedup();
    Some(Found {
        reasons,
        strength,
        text,
    })
}

/// The leading `YYYY-MM-DD` of a date as one number that grows with time; 0 when there is none.
fn date_key(date: Option<&str>) -> u64 {
    let digits: String = date
        .unwrap_or_default()
        .chars()
        .take(10)
        .filter(char::is_ascii_digit)
        .collect();
    digits.parse().unwrap_or(0)
}

/// The one score that orders hits, highest first. Its terms never overlap, so each only breaks
/// ties of the one before: match strength (title and alias above author and tag, above heading,
/// above link, above text), then notes opened lately (the newer the more) and notes the person
/// wrote, then the newest note, then the mentions (at most 99).
fn score(found: &Found, note: &Candidate, recents: &Recents) -> u64 {
    let opened = recents
        .rank(note.path)
        .map_or(0, |rank| RECENT_LIMIT.saturating_sub(rank) as u64 * 2);
    let touched = opened + u64::from(note.written);
    let mentions = found.text.map_or(0, |text| text.count.min(99) as u64);
    found.strength * 1_000_000_000_000
        + touched * 10_000_000_000
        + date_key(note.date) * 100
        + mentions
}

/// The one-line summary of `note`.
fn summarize(note: &Candidate) -> String {
    let line = note
        .summary
        .map(str::trim)
        .filter(|summary| !summary.is_empty())
        .or_else(|| {
            note.body
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty() && !line.starts_with('#'))
        })
        .unwrap_or(note.title);
    let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= SUMMARY_CHARS {
        return line;
    }
    let mut cut: String = line.chars().take(SUMMARY_CHARS - 1).collect();
    cut.push('…');
    cut
}

fn hit(note: &Candidate, found: Option<(Found, u64)>) -> Hit {
    let (reasons, text, score) = match found {
        Some((found, score)) => (found.reasons, found.text, score),
        None => (Vec::new(), None, 0),
    };
    Hit {
        path: note.path.to_owned(),
        title: note.title.to_owned(),
        reasons,
        text,
        summary: summarize(note),
        score,
    }
}

/// The Finder's rows for `query`: at most `limit`. An empty (or blank) query gives the recent
/// notes that still exist, newest first.
pub fn search(query: &str, notes: &[Candidate], recents: &Recents, limit: usize) -> Vec<Hit> {
    let terms: Vec<String> = query.split_whitespace().map(normalize).collect();
    if terms.is_empty() {
        return recents
            .paths()
            .iter()
            .filter_map(|path| notes.iter().find(|note| note.path == path.as_str()))
            .take(limit)
            .map(|note| hit(note, None))
            .collect();
    }
    let mut found: Vec<(u64, &Candidate, Found)> = notes
        .iter()
        .filter_map(|note| {
            let found = locate(note, &terms)?;
            Some((score(&found, note, recents), note, found))
        })
        .collect();
    found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.path.cmp(b.1.path)));
    found
        .into_iter()
        .take(limit)
        .map(|(score, note, found)| hit(note, Some((found, score))))
        .collect()
}

/// A wikilink target this many different notes use, with no note explaining it, is a missing concept.
pub const MISSING_CONCEPT_MIN_NOTES: usize = 3;

/// A wikilink target that several notes link to and no note explains.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MissingConcept {
    /// The first spelling seen.
    pub term: String,
    /// How many different notes link to it.
    pub notes: usize,
}

/// A link's target: the alias after `|` and the heading after `#` dropped, trimmed.
fn link_term(link: &str) -> &str {
    let target = link.split('|').next().unwrap_or("");
    target.split('#').next().unwrap_or("").trim()
}

/// The wikilink targets at least `min_notes` different notes link to that no note explains (no
/// note has it, case-insensitively, as title, alias or file stem). Most linked first, then by term.
pub fn missing_concepts(notes: &[Candidate], min_notes: usize) -> Vec<MissingConcept> {
    let explained: std::collections::HashSet<String> = notes
        .iter()
        .flat_map(|note| {
            std::iter::once(note.title)
                .chain(note.aliases.iter().copied())
                .chain(std::iter::once(note.link_target))
        })
        .map(|name| name.trim().to_lowercase())
        .collect();
    // lowercase term -> (first spelling, notes)
    let mut counts: std::collections::HashMap<String, (String, usize)> = Default::default();
    for note in notes {
        let mut seen = std::collections::HashSet::new();
        for link in note.links {
            let term = link_term(link);
            if term.is_empty() {
                continue;
            }
            let key = term.to_lowercase();
            if explained.contains(&key) || !seen.insert(key.clone()) {
                continue;
            }
            counts.entry(key).or_insert_with(|| (term.to_owned(), 0)).1 += 1;
        }
    }
    let mut missing: Vec<MissingConcept> = counts
        .into_values()
        .filter(|(_, count)| *count >= min_notes)
        .map(|(term, notes)| MissingConcept { term, notes })
        .collect();
    missing.sort_by(|a, b| b.notes.cmp(&a.notes).then_with(|| a.term.cmp(&b.term)));
    missing
}

/// Up to `limit` missing concepts for the Finder box text: the first ones when it is empty,
/// otherwise the terms containing it (case-insensitively), prefix matches first.
pub fn concept_suggestions<'a>(
    query: &str,
    missing: &'a [MissingConcept],
    limit: usize,
) -> Vec<&'a MissingConcept> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return missing.iter().take(limit).collect();
    }
    let (prefix, inside): (Vec<_>, Vec<_>) = missing
        .iter()
        .filter(|concept| concept.term.to_lowercase().contains(&query))
        .partition(|concept| concept.term.to_lowercase().starts_with(&query));
    prefix.into_iter().chain(inside).take(limit).collect()
}

/// The row after `current` moving by `step` (`1` down, `-1` up) in a list of `len` rows, wrapping
/// around. `0` for an empty list.
pub fn step(current: usize, step: isize, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    (current as isize + step).rem_euclid(len as isize) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note<'a>(path: &'a str, title: &'a str) -> Candidate<'a> {
        Candidate {
            path,
            title,
            aliases: &[],
            link_target: path,
            links: &[],
            author: None,
            tags: &[],
            summary: None,
            body: "",
            date: None,
            written: false,
        }
    }

    fn paths(hits: &[Hit]) -> Vec<&str> {
        hits.iter().map(|hit| hit.path.as_str()).collect()
    }

    fn find(query: &str, notes: &[Candidate]) -> Vec<Hit> {
        search(query, notes, &Recents::default(), 10)
    }

    #[test]
    fn title_and_alias_beat_heading_beats_link_beats_text() {
        let aliases = ["graph"];
        let notes = [
            Candidate {
                body: "text about the graph",
                ..note("body", "Plain")
            },
            Candidate {
                body: "# The graph\nfiller",
                ..note("heading", "Other")
            },
            Candidate {
                link_target: "graph-notes",
                ..note("target", "Third")
            },
            Candidate {
                aliases: &aliases,
                ..note("alias", "Fourth")
            },
            note("title", "Graph view"),
        ];
        let hits = find("graph", &notes);
        assert_eq!(
            paths(&hits),
            ["title", "alias", "heading", "target", "body"]
        );
        assert_eq!(hits[0].strongest(), Some(Reason::Title));
        assert_eq!(hits[4].strongest(), Some(Reason::Text));
    }

    #[test]
    fn exact_beats_prefix_beats_substring_in_one_place() {
        let notes = [
            note("c", "The vault"),
            note("b", "Vault tour"),
            note("a", "Vault"),
        ];
        assert_eq!(paths(&find("VAULT", &notes)), ["a", "b", "c"]);
    }

    #[test]
    fn reasons_come_strongest_first() {
        let tags = ["graph"];
        let links = ["graph".to_owned()];
        let aliases = ["The graph"];
        let all = Candidate {
            aliases: &aliases,
            author: Some("graph bot"),
            tags: &tags,
            links: &links,
            body: "# Graph\nthe graph is here",
            ..note("n", "Graph")
        };
        let hits = find("graph", &[all]);
        assert_eq!(
            hits[0].reasons,
            [
                Reason::Title,
                Reason::Alias,
                Reason::Author,
                Reason::Tag,
                Reason::Heading,
                Reason::Link,
                Reason::Text
            ]
        );
        assert_eq!(
            reason_labels(&hits[0]).collect::<Vec<_>>(),
            [
                "title",
                "alias",
                "author",
                "tag",
                "heading",
                "link",
                "text · line 1 · 2x"
            ]
        );
        let author_and_text = Candidate {
            author: Some("Ana"),
            body: "ana wrote this",
            ..note("m", "Zed")
        };
        let hits = find("ana", &[author_and_text]);
        assert_eq!(hits[0].reasons, [Reason::Author, Reason::Text]);
        assert_eq!(
            reason_labels(&hits[0]).collect::<Vec<_>>(),
            ["author", "text · line 1 · 1x"]
        );
    }

    #[test]
    fn text_match_keeps_first_line_and_mentions() {
        let body = "intro\n\nthe Vault is big\nnothing\nvault, vault and VAULT";
        let hits = find(
            "vault",
            &[Candidate {
                body,
                ..note("a", "Other")
            }],
        );
        assert_eq!(hits[0].reasons, [Reason::Text]);
        assert_eq!(hits[0].text, Some(TextMatch { line: 3, count: 4 }));
        assert_eq!(
            reason_labels(&hits[0]).collect::<Vec<_>>(),
            ["text · line 3 · 4x"]
        );
        let title = find("other", &[note("b", "Other")]);
        assert_eq!(title[0].text, None);
        assert_eq!(reason_labels(&title[0]).collect::<Vec<_>>(), ["title"]);
    }

    #[test]
    fn ignores_case_and_accents_both_ways() {
        let notes = [
            Candidate {
                body: "o açúcar e o café",
                ..note("a", "Receitas")
            },
            note("b", "Cafe Müller"),
        ];
        assert_eq!(paths(&find("ACUCAR", &notes)), ["a"]);
        assert_eq!(paths(&find("café", &notes)), ["b", "a"]);
        assert_eq!(paths(&find("muller", &notes)), ["b"]);
        assert_eq!(normalize("Ação"), "acao");
        assert_eq!(normalize("e\u{301}"), "e");
    }

    #[test]
    fn subsequence_matches_short_fields() {
        let notes = [note("a", "Memory finder"), note("b", "Other")];
        assert_eq!(paths(&find("mfndr", &notes)), ["a"]);
    }

    #[test]
    fn one_typo_is_ok_from_four_characters() {
        let notes = [
            Candidate {
                body: "the finder works",
                ..note("a", "Plain")
            },
            note("b", "Graph view"),
        ];
        // wrong, missing, extra letter and a swap
        assert_eq!(paths(&find("fonder", &notes)), ["a"]);
        assert_eq!(paths(&find("grph", &notes)), ["b"]);
        assert_eq!(paths(&find("graaph", &notes)), ["b"]);
        assert_eq!(paths(&find("grpah", &notes)), ["b"]);
        // two edits do not match, and a short word has no tolerance
        assert!(find("gxxph", &notes).is_empty());
        assert!(find("gaph", &[note("c", "Grxxh")]).is_empty());
        assert!(find("gx", &[note("c", "go")]).is_empty());
        assert!(find("vie", &[note("c", "vXe")]).is_empty());
        let typo = find("fnder", &notes);
        assert_eq!(typo[0].text, Some(TextMatch { line: 1, count: 1 }));
    }

    #[test]
    fn every_word_must_match_somewhere_in_the_note() {
        let tags = ["memory"];
        let notes = [
            Candidate {
                tags: &tags,
                body: "about the finder",
                ..note("both", "Notes")
            },
            Candidate {
                body: "only the finder",
                ..note("one", "Notes")
            },
            note("title", "Finder memory"),
        ];
        let hits = find("memory finder", &notes);
        assert_eq!(paths(&hits), ["title", "both"]);
        assert_eq!(hits[1].reasons, [Reason::Tag, Reason::Text]);
        // a weak word holds the whole note down
        let weak = Candidate {
            body: "memory",
            ..note("w", "Finder")
        };
        let strong = note("s", "Finder memory");
        assert_eq!(paths(&find("finder memory", &[weak, strong])), ["s", "w"]);
    }

    #[test]
    fn opened_and_written_notes_win_ties_then_newer_then_mentions() {
        let notes = [
            note("a", "Alpha"),
            note("b", "Alpha"),
            note("c", "Alpha"),
            Candidate {
                written: true,
                ..note("w", "Alpha")
            },
        ];
        let mut recents = Recents::default();
        recents.touch("c");
        recents.touch("b");
        let hits = search("alpha", &notes, &recents, 10);
        assert_eq!(paths(&hits), ["b", "c", "w", "a"]);

        let old = Candidate {
            date: Some("2026-01-02"),
            ..note("old", "Beta")
        };
        let new = Candidate {
            date: Some("2026-11-30T10:00"),
            ..note("new", "Beta")
        };
        assert_eq!(paths(&find("beta", &[old, new])), ["new", "old"]);

        let few = Candidate {
            body: "beta",
            ..note("few", "Zeta")
        };
        let many = Candidate {
            body: "beta beta\nbeta",
            ..note("many", "Zeta")
        };
        assert_eq!(paths(&find("beta", &[few, many])), ["many", "few"]);
    }

    #[test]
    fn strength_beats_opened_and_opened_beats_newer() {
        let mut recents = Recents::default();
        recents.touch("text");
        let notes = [
            Candidate {
                body: "alpha",
                ..note("text", "Zed")
            },
            note("title", "Alpha"),
        ];
        assert_eq!(
            paths(&search("alpha", &notes, &recents, 10)),
            ["title", "text"]
        );
        let notes = [
            Candidate {
                date: Some("2026-12-30"),
                ..note("new", "Alpha")
            },
            note("opened", "Alpha"),
        ];
        let mut recents = Recents::default();
        recents.touch("opened");
        assert_eq!(
            paths(&search("alpha", &notes, &recents, 10)),
            ["opened", "new"]
        );
    }

    #[test]
    fn empty_query_returns_the_recents_newest_first() {
        let notes = [note("a", "A"), note("b", "B"), note("c", "C")];
        let mut recents = Recents::default();
        recents.touch("a");
        recents.touch("c");
        recents.touch("gone");
        let hits = search("  ", &notes, &recents, 10);
        assert_eq!(paths(&hits), ["c", "a"]);
        assert!(hits.iter().all(|hit| hit.reasons.is_empty()));
        assert!(reason_labels(&hits[0]).next().is_none());
        assert!(search("", &notes, &Recents::default(), 10).is_empty());
    }

    #[test]
    fn touch_moves_to_front_and_keeps_a_short_list() {
        let mut recents = Recents::default();
        for index in 0..RECENT_LIMIT + 3 {
            recents.touch(&format!("n{index}"));
        }
        assert_eq!(recents.paths().len(), RECENT_LIMIT);
        recents.touch("n5");
        assert_eq!(recents.paths()[0], "n5");
        assert_eq!(recents.paths().len(), RECENT_LIMIT);
    }

    #[test]
    fn limit_cuts_the_list() {
        let notes = [note("a", "x"), note("b", "x"), note("c", "x")];
        assert_eq!(search("x", &notes, &Recents::default(), 2).len(), 2);
    }

    #[test]
    fn summary_is_one_short_line() {
        let long = "word ".repeat(60);
        let with_summary = Candidate {
            summary: Some("  First\nsecond  "),
            ..note("a", "T")
        };
        assert_eq!(summarize(&with_summary), "First second");
        let from_body = Candidate {
            body: "# Heading\n\nFirst line.\nSecond.",
            ..note("b", "T")
        };
        assert_eq!(summarize(&from_body), "First line.");
        assert_eq!(summarize(&note("c", "Only title")), "Only title");
        let big = Candidate {
            summary: Some(&long),
            ..note("d", "T")
        };
        let line = summarize(&big);
        assert_eq!(line.chars().count(), SUMMARY_CHARS);
        assert!(line.ends_with('…'));
    }

    #[test]
    fn step_wraps() {
        assert_eq!(step(0, -1, 3), 2);
        assert_eq!(step(2, 1, 3), 0);
        assert_eq!(step(1, 1, 3), 2);
        assert_eq!(step(0, 1, 0), 0);
    }

    fn linking<'a>(path: &'a str, links: &'a [String]) -> Candidate<'a> {
        Candidate {
            links,
            ..note(path, path)
        }
    }

    fn links(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    fn mc(term: &str, notes: usize) -> MissingConcept {
        MissingConcept {
            term: term.to_owned(),
            notes,
        }
    }

    #[test]
    fn missing_concepts_count_distinct_notes_with_normalised_links() {
        let a = links(&["Idea", "idea", "Idea#Part"]);
        let b = links(&["idea|shown", " IDEA ", ""]);
        let c = links(&["Idea#x|y"]);
        let notes = [linking("a", &a), linking("b", &b), linking("c", &c)];
        assert_eq!(missing_concepts(&notes, 3), vec![mc("Idea", 3)]);
        assert!(missing_concepts(&notes, 4).is_empty());
    }

    #[test]
    fn explained_targets_are_not_missing() {
        let l = links(&["Graph View", "Maps", "stem-note", "Nothing"]);
        let aliases = ["maps"];
        let mut titled = note("stem-note", "graph view");
        titled.aliases = &aliases;
        let notes = [linking("a", &l), linking("b", &l), linking("c", &l), titled];
        assert_eq!(missing_concepts(&notes, 3), vec![mc("Nothing", 3)]);
    }

    #[test]
    fn a_self_link_does_not_count() {
        let own = links(&["Me"]);
        let mut me = note("me", "Me");
        me.links = &own;
        let other = links(&["Ghost"]);
        let ghost = links(&["Ghost", "Me"]);
        let notes = [me, linking("a", &other), linking("b", &ghost)];
        assert!(missing_concepts(&notes, 1).iter().all(|c| c.term != "Me"));
        assert_eq!(missing_concepts(&notes, 2), vec![mc("Ghost", 2)]);
    }

    #[test]
    fn missing_concepts_sort_by_count_then_term() {
        let a = links(&["beta", "alpha", "gamma"]);
        let b = links(&["beta", "alpha"]);
        let c = links(&["beta"]);
        let notes = [linking("a", &a), linking("b", &b), linking("c", &c)];
        assert_eq!(
            missing_concepts(&notes, 2),
            vec![mc("beta", 3), mc("alpha", 2)]
        );
    }

    #[test]
    fn concept_suggestions_filter_by_query() {
        let missing = [mc("Rust", 5), mc("Trust", 4), mc("Rustc", 3), mc("Zed", 2)];
        let terms = |query, limit| -> Vec<&str> {
            concept_suggestions(query, &missing, limit)
                .into_iter()
                .map(|c| c.term.as_str())
                .collect()
        };
        assert_eq!(terms("", 2), ["Rust", "Trust"]);
        assert_eq!(terms("RUS", 5), ["Rust", "Rustc", "Trust"]);
        assert_eq!(terms("rus", 1), ["Rust"]);
        assert!(terms("nope", 5).is_empty());
    }
}
