//! The Memory tab's Finder: live search over the vault's notes and the short list of notes opened
//! lately. No GPUI types and no file reads; the caller hands in what it knows of each note.
//!
//! A note matches in the first of these places that contains the query, best first: title, alias,
//! link target (the name a `[[wikilink]]` uses), heading, body. Inside one place an exact match
//! beats a prefix and a prefix beats a substring. Equal hits go to the note opened most recently,
//! then to the path.

/// Notes the recent list keeps.
pub const RECENT_LIMIT: usize = 8;

/// Characters of a hit's one-line summary.
const SUMMARY_CHARS: usize = 110;

/// What the Finder knows of one note. `body` may be empty (the Memory snapshot keeps stubs).
#[derive(Clone, Copy, Debug)]
pub struct Candidate<'a> {
    pub path: &'a str,
    pub title: &'a str,
    pub aliases: &'a [&'a str],
    /// The name a wikilink to this note uses (the file stem).
    pub link_target: &'a str,
    pub summary: Option<&'a str>,
    pub body: &'a str,
}

/// Where a query was found. The order is the ranking.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Place {
    Title,
    Alias,
    LinkTarget,
    Heading,
    Body,
    /// No query: the note is in the recent list.
    Recent,
}

/// One result row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    pub path: String,
    pub title: String,
    pub place: Place,
    /// One line: the note's summary, else its first line of text, else the title.
    pub summary: String,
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

/// How well one text matches the query (both lowercase): lower is better.
fn quality(text: &str, query: &str) -> Option<u8> {
    let text = text.to_lowercase();
    if text == query {
        Some(0)
    } else if text.starts_with(query) {
        Some(1)
    } else if text.contains(query) {
        Some(2)
    } else {
        None
    }
}

/// The best (smallest) quality among `texts`.
fn best<'a>(texts: impl IntoIterator<Item = &'a str>, query: &str) -> Option<u8> {
    texts
        .into_iter()
        .filter_map(|text| quality(text, query))
        .min()
}

/// The text of the Markdown headings in `body`.
fn headings(body: &str) -> impl Iterator<Item = &str> {
    body.lines()
        .map(str::trim_start)
        .filter(|line| line.starts_with('#'))
        .map(|line| line.trim_start_matches('#').trim())
        .filter(|text| !text.is_empty())
}

/// The first place the query is found in `note`, with how well.
fn locate(note: &Candidate, query: &str) -> Option<(Place, u8)> {
    if let Some(found) = quality(note.title, query) {
        return Some((Place::Title, found));
    }
    if let Some(found) = best(note.aliases.iter().copied(), query) {
        return Some((Place::Alias, found));
    }
    if let Some(found) = quality(note.link_target, query) {
        return Some((Place::LinkTarget, found));
    }
    if let Some(found) = best(headings(note.body), query) {
        return Some((Place::Heading, found));
    }
    note.body
        .to_lowercase()
        .contains(query)
        .then_some((Place::Body, 2))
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

fn hit(note: &Candidate, place: Place) -> Hit {
    Hit {
        path: note.path.to_owned(),
        title: note.title.to_owned(),
        place,
        summary: summarize(note),
    }
}

/// The Finder's rows for `query`: at most `limit`. An empty (or blank) query gives the recent
/// notes that still exist, newest first.
pub fn search(query: &str, notes: &[Candidate], recents: &Recents, limit: usize) -> Vec<Hit> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return recents
            .paths()
            .iter()
            .filter_map(|path| notes.iter().find(|note| note.path == path.as_str()))
            .take(limit)
            .map(|note| hit(note, Place::Recent))
            .collect();
    }
    let mut found: Vec<(Place, u8, usize, &Candidate)> = notes
        .iter()
        .filter_map(|note| {
            let (place, quality) = locate(note, &query)?;
            let rank = recents.rank(note.path).unwrap_or(usize::MAX);
            Some((place, quality, rank, note))
        })
        .collect();
    found.sort_by(|a, b| {
        (a.0, a.1, a.2)
            .cmp(&(b.0, b.1, b.2))
            .then_with(|| a.3.path.cmp(b.3.path))
    });
    found
        .into_iter()
        .take(limit)
        .map(|(place, _, _, note)| hit(note, place))
        .collect()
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
            summary: None,
            body: "",
        }
    }

    fn paths(hits: &[Hit]) -> Vec<&str> {
        hits.iter().map(|hit| hit.path.as_str()).collect()
    }

    #[test]
    fn title_beats_alias_beats_link_target_beats_heading_beats_body() {
        let aliases = ["graph"];
        let notes = [
            Candidate {
                body: "text about the graph",
                ..note("body", "Plain")
            },
            Candidate {
                body: "# The graph\ntext",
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
        let hits = search("graph", &notes, &Recents::default(), 10);
        assert_eq!(
            paths(&hits),
            ["title", "alias", "target", "heading", "body"]
        );
        assert_eq!(hits[0].place, Place::Title);
        assert_eq!(hits[4].place, Place::Body);
    }

    #[test]
    fn exact_beats_prefix_beats_substring_in_one_place() {
        let notes = [
            note("c", "The vault"),
            note("b", "Vault tour"),
            note("a", "Vault"),
        ];
        let hits = search("VAULT", &notes, &Recents::default(), 10);
        assert_eq!(paths(&hits), ["a", "b", "c"]);
    }

    #[test]
    fn ties_go_to_the_most_recent_then_the_path() {
        let notes = [note("a", "Alpha"), note("b", "Alpha"), note("c", "Alpha")];
        let mut recents = Recents::default();
        recents.touch("c");
        recents.touch("b");
        let hits = search("alpha", &notes, &recents, 10);
        assert_eq!(paths(&hits), ["b", "c", "a"]);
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
        assert!(hits.iter().all(|hit| hit.place == Place::Recent));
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
}
