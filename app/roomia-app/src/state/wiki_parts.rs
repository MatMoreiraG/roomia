//! The Memory tab's wiki parts screen: the listed parts, the checked rows and the agent pick.

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use roomia_core::vault::{
    garden::{ReviewAgent, cheap_reviewer},
    parts::{self, Listing},
};

mod words {
    use roomia_i18n::t;

    pub fn age_minutes(count: i64) -> String {
        t("wiki_parts.age_minutes", "{count}m").replace("{count}", &count.to_string())
    }
    pub fn age_hours(count: i64) -> String {
        t("wiki_parts.age_hours", "{count}h").replace("{count}", &count.to_string())
    }
    pub fn age_days(count: i64) -> String {
        t("wiki_parts.age_days", "{count}d").replace("{count}", &count.to_string())
    }
}

/// What one read of the screen found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WikiRead {
    /// The room has the wiki turned off, so nothing was listed.
    Off,
    On {
        listing: Listing,
        agents: Vec<ReviewAgent>,
    },
}

#[derive(Clone, Debug, Default)]
pub struct WikiParts {
    /// The last read; `None` while one runs.
    read: Option<Result<WikiRead, String>>,
    /// The checked rows, by part name.
    chosen: BTreeSet<String>,
    agent: Option<String>,
    /// Counts reads, so only the answer to the latest one is kept.
    request: u64,
}

impl WikiParts {
    /// Forgets the read and the picks: another room is shown.
    pub fn clear(&mut self) {
        *self = Self {
            request: self.request + 1,
            ..Self::default()
        };
    }

    /// Starts a read and returns its number for [`Self::finish`].
    pub fn start(&mut self) -> u64 {
        self.read = None;
        self.request += 1;
        self.request
    }

    /// Keeps the checked rows and the agent that are still listed. Without such an agent the
    /// cheap one is picked, as the note review does.
    pub fn finish(&mut self, request: u64, read: Result<WikiRead, String>) {
        if request != self.request {
            return;
        }
        if let Ok(WikiRead::On { listing, agents }) = &read {
            self.chosen
                .retain(|name| listing.parts.iter().any(|part| part.name == *name));
            if !agents
                .iter()
                .any(|agent| Some(&agent.agent) == self.agent.as_ref())
            {
                self.agent = cheap_reviewer(agents).map(|index| agents[index].agent.clone());
            }
        }
        self.read = Some(read);
    }

    pub fn read(&self) -> Option<&Result<WikiRead, String>> {
        self.read.as_ref()
    }

    pub fn is_chosen(&self, name: &str) -> bool {
        self.chosen.contains(name)
    }

    pub fn toggle(&mut self, name: &str) {
        if !self.chosen.remove(name) {
            self.chosen.insert(name.to_owned());
        }
    }

    pub fn agent(&self) -> Option<&str> {
        self.agent.as_deref()
    }

    pub fn pick_agent(&mut self, name: &str) {
        self.agent = Some(name.to_owned());
    }

    /// How many rows are checked and the sum of their estimates.
    pub fn total(&self) -> (usize, u64) {
        match &self.read {
            Some(Ok(WikiRead::On { listing, .. })) => (
                self.chosen.len(),
                parts::total(&listing.parts, &self.chosen),
            ),
            _ => (0, 0),
        }
    }
}

/// How long ago `since` was, in one short unit: minutes, then hours, then days.
pub fn age(since: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let minutes = (now - since).num_minutes().max(0);
    match minutes {
        0..60 => words::age_minutes(minutes),
        60..1440 => words::age_hours(minutes / 60),
        _ => words::age_days(minutes / 1440),
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeDelta;
    use roomia_core::vault::parts::{Part, State};

    use super::*;

    fn read(names: &[(&str, u64)], agents: &[&str]) -> Result<WikiRead, String> {
        Ok(WikiRead::On {
            listing: Listing {
                parts: names
                    .iter()
                    .map(|(name, tokens)| Part {
                        name: (*name).to_owned(),
                        tokens: *tokens,
                        state: State::NeverDone,
                    })
                    .collect(),
                head: None,
            },
            agents: agents
                .iter()
                .map(|name| ReviewAgent {
                    agent: (*name).to_owned(),
                    quota_left: true,
                    ..ReviewAgent::default()
                })
                .collect(),
        })
    }

    #[test]
    fn the_total_adds_the_checked_rows() {
        let mut wiki = WikiParts::default();
        let request = wiki.start();
        wiki.finish(request, read(&[("a", 10), ("b", 20)], &[]));
        assert_eq!(wiki.total(), (0, 0));
        wiki.toggle("a");
        wiki.toggle("b");
        assert_eq!(wiki.total(), (2, 30));
        wiki.toggle("a");
        assert_eq!(wiki.total(), (1, 20));
    }

    #[test]
    fn a_new_read_keeps_only_the_picks_still_listed() {
        let mut wiki = WikiParts::default();
        let request = wiki.start();
        wiki.finish(request, read(&[("a", 10), ("b", 20)], &["one", "two"]));
        assert_eq!(wiki.agent(), Some("one"));
        wiki.toggle("a");
        wiki.toggle("b");
        wiki.pick_agent("two");

        let request = wiki.start();
        wiki.finish(request, read(&[("b", 25)], &["one", "two"]));
        assert_eq!(wiki.total(), (1, 25));
        assert_eq!(wiki.agent(), Some("two"));
    }

    #[test]
    fn an_answer_for_an_earlier_read_is_dropped() {
        let mut wiki = WikiParts::default();
        let first = wiki.start();
        wiki.clear();
        wiki.finish(first, read(&[("a", 10)], &[]));
        assert!(wiki.read().is_none());
    }

    #[test]
    fn the_age_uses_one_short_unit() {
        let now = Utc::now();
        assert_eq!(age(now - TimeDelta::minutes(7), now), "7m");
        assert_eq!(age(now - TimeDelta::minutes(61), now), "1h");
        assert_eq!(age(now - TimeDelta::days(5), now), "5d");
        assert_eq!(age(now + TimeDelta::days(1), now), "0m");
    }
}
