//! The Memory tab's wiki parts screen: the listed parts, the checked rows, the agent pick and
//! the run of Generate.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    process::ChildStdin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use chrono::{DateTime, Utc};
use roomia_core::vault::{
    garden::{ReviewAgent, cheap_reviewer},
    parts::{self, Listing, Part, State},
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
        /// `[vault] wiki_auto_update`: each landed job refreshes its parts.
        auto_update: bool,
        /// `[vault] wiki_agent`, the writer the user picked for this room.
        saved_agent: Option<String>,
        /// `[vault] wiki_model`, the model saved for that writer.
        saved_model: Option<String>,
    },
}

/// A wiki setting of the room that the screen writes to room.toml.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WikiChange {
    Wiki(bool),
    AutoUpdate(bool),
    Agent(String),
    /// The writer's model, saved with its writer; `None` leaves the CLI's default.
    Model {
        agent: String,
        model: Option<String>,
    },
}

/// What the app and the thread running `roomia vault explain` share.
#[derive(Debug, Default)]
pub struct RunControl {
    stopped: AtomicBool,
    /// The command's standard input; closing it stops the run.
    stdin: Mutex<Option<ChildStdin>>,
    /// The number of the call that is out and how many the run has.
    call: Mutex<Option<(usize, usize)>>,
}

impl RunControl {
    /// Keeps the command's standard input open until a stop.
    pub fn hold(&self, stdin: ChildStdin) {
        if let Ok(mut held) = self.stdin.lock()
            && !self.stopped()
        {
            *held = Some(stdin);
        }
    }

    /// Asks the run to end once the call that is out has its reply.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
        if let Ok(mut held) = self.stdin.lock() {
            held.take();
        }
    }

    pub fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Relaxed)
    }

    /// Reads a line the command printed.
    pub fn line(&self, line: &str) {
        if let Some(call) = call_of(line)
            && let Ok(mut held) = self.call.lock()
        {
            *held = Some(call);
        }
    }

    pub fn call(&self) -> Option<(usize, usize)> {
        self.call.lock().ok().and_then(|held| *held)
    }
}

/// `(K, N)` of `Explain call K of N: ...`.
fn call_of(line: &str) -> Option<(usize, usize)> {
    let rest = line.strip_prefix("Explain call ")?;
    let (number, rest) = rest.split_once(" of ")?;
    let (total, _) = rest.split_once(':')?;
    Some((number.parse().ok()?, total.parse().ok()?))
}

/// What Generate asks `roomia vault explain` for.
#[derive(Debug)]
pub struct ExplainRequest {
    pub agent: String,
    pub model: Option<String>,
    pub parts: Vec<String>,
    pub control: Arc<RunControl>,
}

/// How a run that ended without a failure went.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExplainDone {
    /// A stop or the wiki being turned off ended it early.
    pub stopped: bool,
    pub made: usize,
    pub left: usize,
    pub pages: usize,
    pub claims: usize,
}

#[derive(Clone, Debug, Default)]
pub struct WikiParts {
    /// Show generator controls in place of the section browser.
    pub managing: bool,
    /// The last read; `None` while one runs.
    read: Option<Result<WikiRead, String>>,
    /// The checked rows, by part name.
    chosen: BTreeSet<String>,
    agent: Option<String>,
    /// The model of `agent`; `None` leaves the CLI's default.
    model: Option<String>,
    /// Counts reads, so only the answer to the latest one is kept.
    request: u64,
    /// The room of the run that is going, and its control.
    run: Option<(PathBuf, Arc<RunControl>)>,
    /// How the last run of the shown room ended.
    ended: Option<Result<ExplainDone, String>>,
}

impl WikiParts {
    #[cfg(feature = "snapshots")]
    pub fn is_loaded(&self) -> bool {
        self.read.is_some()
    }

    /// Forgets the read and the picks: another room is shown. A run goes on.
    pub fn clear(&mut self) {
        *self = Self {
            request: self.request + 1,
            run: self.run.take(),
            ..Self::default()
        };
    }

    /// Starts Generate for `room`, the shown one: nothing while a run goes or without a checked
    /// part and an agent.
    pub fn start_run(&mut self, room: &Path) -> Option<ExplainRequest> {
        if self.run.is_some() || self.total().0 == 0 {
            return None;
        }
        let agent = self.agent.clone()?;
        let control = Arc::<RunControl>::default();
        self.run = Some((room.to_owned(), control.clone()));
        self.ended = None;
        Some(ExplainRequest {
            agent,
            model: self.model.clone(),
            parts: self.chosen.iter().cloned().collect(),
            control,
        })
    }

    /// The room of the run that is going, and its control.
    pub fn run(&self) -> Option<(&Path, &RunControl)> {
        self.run
            .as_ref()
            .map(|(room, control)| (room.as_path(), control.as_ref()))
    }

    pub fn stop_run(&self) {
        if let Some((_, control)) = &self.run {
            control.stop();
        }
    }

    /// Ends the run. Its outcome is kept, and true returned, only when its room is `shown`.
    pub fn finish_run(&mut self, ended: Result<ExplainDone, String>, shown: Option<&Path>) -> bool {
        let Some((room, _)) = self.run.take() else {
            return false;
        };
        let here = shown == Some(room.as_path());
        if here {
            self.ended = Some(ended);
        }
        here
    }

    pub fn ended(&self) -> Option<&Result<ExplainDone, String>> {
        self.ended.as_ref()
    }

    /// Starts a read and returns its number for [`Self::finish`].
    pub fn start(&mut self) -> u64 {
        self.read = None;
        self.request += 1;
        self.request
    }

    /// Keeps the checked rows that are still listed. The agent saved for the room wins; else
    /// the one picked stays while listed; else the cheap one, as the note review does.
    pub fn finish(&mut self, request: u64, read: Result<WikiRead, String>) {
        if request != self.request {
            return;
        }
        if let Ok(WikiRead::On {
            listing,
            agents,
            saved_agent,
            saved_model,
            ..
        }) = &read
        {
            self.chosen
                .retain(|name| listing.parts.iter().any(|part| part.name == *name));
            let listed =
                |name: &Option<String>| agents.iter().any(|a| Some(&a.agent) == name.as_ref());
            if listed(saved_agent) {
                self.agent.clone_from(saved_agent);
                self.model.clone_from(saved_model);
            } else if !listed(&self.agent) {
                self.agent = cheap_reviewer(agents).map(|index| agents[index].agent.clone());
                self.model = None;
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

    /// A change of agent clears the model.
    pub fn pick_agent(&mut self, name: &str) {
        if self.agent.as_deref() != Some(name) {
            self.agent = Some(name.to_owned());
            self.model = None;
        }
    }

    pub fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    /// Ignored without an agent.
    pub fn pick_model(&mut self, model: Option<String>) {
        if self.agent.is_some() {
            self.model = model;
        }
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

/// `(explained, eligible)` of the listed parts: parts with pages over every listed part. An
/// outdated part still has its pages, so it counts as explained; `NeverDone` does not.
pub fn coverage(parts: &[Part]) -> (usize, usize) {
    (
        parts
            .iter()
            .filter(|part| !matches!(part.state, State::NeverDone))
            .count(),
        parts.len(),
    )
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
            auto_update: false,
            saved_agent: None,
            saved_model: None,
        })
    }

    #[test]
    fn the_model_follows_its_agent() {
        let mut wiki = WikiParts::default();
        let mut saved = read(&[("a", 10)], &["one", "two"]);
        if let Ok(WikiRead::On {
            saved_agent,
            saved_model,
            ..
        }) = &mut saved
        {
            *saved_agent = Some("two".to_owned());
            *saved_model = Some("small".to_owned());
        }
        let request = wiki.start();
        wiki.finish(request, saved);
        wiki.toggle("a");
        wiki.pick_agent("two");
        assert_eq!(wiki.model(), Some("small"));
        let run = wiki.start_run(Path::new("/room")).expect("a run");
        assert_eq!(run.model.as_deref(), Some("small"));
        wiki.pick_agent("one");
        assert_eq!(wiki.model(), None);
    }

    #[test]
    fn the_saved_agent_of_the_room_is_picked() {
        let mut wiki = WikiParts::default();
        let mut saved = read(&[("a", 10)], &["one", "two"]);
        if let Ok(WikiRead::On { saved_agent, .. }) = &mut saved {
            *saved_agent = Some("two".to_owned());
        }
        let request = wiki.start();
        wiki.finish(request, saved);
        assert_eq!(wiki.agent(), Some("two"));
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
    fn one_run_at_a_time_and_it_outlives_a_change_of_room() {
        let mut wiki = WikiParts::default();
        let request = wiki.start();
        wiki.finish(request, read(&[("a", 10), ("b", 20)], &["one"]));
        assert!(wiki.start_run(Path::new("/first")).is_none());
        wiki.toggle("b");
        let run = wiki.start_run(Path::new("/first")).expect("a run");
        assert_eq!(
            (run.agent.as_str(), run.parts),
            ("one", vec!["b".to_owned()])
        );
        assert!(wiki.start_run(Path::new("/first")).is_none());

        run.control.line("Explain: 3 calls to make.");
        assert_eq!(run.control.call(), None);
        run.control.line("Explain call 2 of 3: 5 files");
        assert_eq!(run.control.call(), Some((2, 3)));

        wiki.clear();
        wiki.stop_run();
        assert!(run.control.stopped());
        assert_eq!(wiki.run().map(|(room, _)| room), Some(Path::new("/first")));
        let shown = Some(Path::new("/second"));
        assert!(!wiki.finish_run(Ok(ExplainDone::default()), shown));
        assert!(wiki.run().is_none() && wiki.ended().is_none());
    }

    #[test]
    fn coverage_counts_previously_explained_parts_over_all_listed() {
        let part = |name: &str, state: State| Part {
            name: name.to_owned(),
            tokens: 0,
            state,
        };
        let since = Utc::now();
        let mixed = [
            part("a", State::UpToDate),
            part("b", State::OutOfDate { since }),
            part("c", State::NeverDone),
            part("d", State::NeverDone),
        ];
        assert_eq!(coverage(&mixed), (2, 4));
        assert_eq!(coverage(&mixed[2..]), (0, 2));
        assert_eq!(coverage(&[]), (0, 0));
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
