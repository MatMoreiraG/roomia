//! The Merge queue card with no GPUI types: the workspace queue as the selected room sees it, as
//! one line and as the dropdown's entries. Built from core's read-only `RoomView`: the queue's
//! length and head, the room's parked merges, and the room's jobs in the queue (status merging).

use std::path::Path;

use roomia_core::{
    jobs::Status,
    view::{JobView, MergeQueueView},
};
use serde_json::Value;

use super::jobs::title;
use crate::theme::{Color, Theme};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueueState {
    /// First in the queue: its candidate is being tested.
    Testing,
    Waiting,
    /// Landing is not possible right now; the reason.
    Parked(String),
}

impl QueueState {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Testing => "merging",
            Self::Waiting => "waiting",
            Self::Parked(_) => "parked",
        }
    }

    /// The merging and queued colours of the Chairs card; parked as a stopped result.
    pub fn color(&self, theme: &Theme) -> Color {
        let c = &theme.colors;
        match self {
            Self::Testing => c.accent_3,
            Self::Waiting => c.muted,
            Self::Parked(_) => c.warn,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct MergeEntry {
    pub id: String,
    pub title: String,
    /// Empty when the job's record was not in the room's snapshot.
    pub agent: String,
    pub state: QueueState,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MergeSummary {
    /// This room's jobs in the queue (the one under test first), then its parked merges.
    pub entries: Vec<MergeEntry>,
    /// Entries of the workspace queue that belong to other rooms.
    pub other_rooms: usize,
    /// The entry under test belongs to another room.
    pub testing_elsewhere: bool,
    /// The queue could not be read.
    pub error: Option<String>,
}

impl MergeSummary {
    pub fn build(queue: &Result<MergeQueueView, String>, room: &Path, jobs: &[JobView]) -> Self {
        let queue = match queue {
            Ok(queue) => queue,
            Err(error) => {
                return Self {
                    error: Some(title(error)),
                    ..Self::default()
                };
            }
        };
        let testing_here = queue
            .testing
            .as_ref()
            .filter(|head| head.room.as_path() == room)
            .map(|head| head.id.as_str());
        let agent = |job: &JobView| job.account.clone().unwrap_or_else(|| job.agent.clone());
        let mut entries: Vec<MergeEntry> = jobs
            .iter()
            .filter(|job| job.status == Status::Merging)
            .map(|job| MergeEntry {
                id: job.id.clone(),
                title: title(&job.full_task),
                agent: agent(job),
                state: if testing_here == Some(job.id.as_str()) {
                    QueueState::Testing
                } else {
                    QueueState::Waiting
                },
            })
            .collect();
        // Stable: the rest keep the snapshot's order.
        entries.sort_by_key(|entry| entry.state != QueueState::Testing);
        let queued_here = entries.len();
        entries.extend(queue.parked.iter().map(|parked| {
            let job = jobs.iter().find(|job| job.id == parked.id);
            MergeEntry {
                id: parked.id.clone(),
                title: job.map_or_else(|| parked.id.clone(), |job| title(&job.full_task)),
                agent: job.map(agent).unwrap_or_default(),
                state: QueueState::Parked(reason(&parked.reason)),
            }
        }));
        Self {
            entries,
            other_rooms: queue.length.saturating_sub(queued_here),
            testing_elsewhere: queue.testing.is_some() && testing_here.is_none(),
            error: None,
        }
    }

    fn count(&self, test: impl Fn(&QueueState) -> bool) -> usize {
        self.entries
            .iter()
            .filter(|entry| test(&entry.state))
            .count()
    }

    pub fn testing(&self) -> Option<&MergeEntry> {
        self.entries
            .iter()
            .find(|entry| entry.state == QueueState::Testing)
    }

    /// Entries waiting for their turn, this room's and the others'.
    pub fn waiting(&self) -> usize {
        let here = self.count(|state| *state == QueueState::Waiting);
        let others = self
            .other_rooms
            .saturating_sub(usize::from(self.testing_elsewhere));
        here + others
    }

    pub fn parked(&self) -> usize {
        self.count(|state| matches!(state, QueueState::Parked(_)))
    }

    /// Whether the dropdown has anything to list.
    pub fn has_items(&self) -> bool {
        !self.entries.is_empty() || self.other_rooms > 0
    }

    /// The dropdown's closing line about entries that belong to other rooms, when there are any.
    pub fn other_rooms_line(&self) -> Option<String> {
        let what = match self.other_rooms {
            0 => return None,
            1 => "1 entry of another room".to_owned(),
            n => format!("{n} entries of other rooms"),
        };
        Some(if self.testing_elsewhere {
            format!("{what}, one being merged")
        } else {
            what
        })
    }

    /// The card's closed line: `merging Fix the panel · 2 waiting · 1 parked`, or `empty`.
    pub fn line(&self) -> String {
        if let Some(error) = &self.error {
            return format!("unreadable: {error}");
        }
        let mut parts = Vec::new();
        if let Some(entry) = self.testing() {
            parts.push(format!("merging {}", entry.title));
        } else if self.testing_elsewhere {
            parts.push("merging a job of another room".to_owned());
        }
        let waiting = self.waiting();
        if waiting > 0 {
            parts.push(format!("{waiting} waiting"));
        }
        let parked = self.parked();
        if parked > 0 {
            parts.push(format!("{parked} parked"));
        }
        if parts.is_empty() {
            "empty".into()
        } else {
            parts.join(" · ")
        }
    }
}

/// A parked merge's reason as text: core stores it as a string, older records as an object.
fn reason(value: &Value) -> String {
    match value {
        Value::String(text) => title(text),
        Value::Null => "no reason recorded".into(),
        Value::Object(map) => match map.get("reason") {
            Some(Value::String(text)) => title(text),
            _ => value.to_string(),
        },
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use roomia_core::view::{ParkedMerge, QueueHead};
    use serde_json::json;

    use super::*;

    fn job(id: &str, status: Status) -> JobView {
        JobView {
            id: id.into(),
            chair: None,
            label: String::new(),
            agent: "codex2".into(),
            account: Some("work".into()),
            model: None,
            effort: None,
            role: None,
            status,
            waiting_on: None,
            task: String::new(),
            full_task: format!("Task {id}\nmore"),
            checkout: None,
            started: Utc::now(),
            finished: None,
            merge_started: None,
            estimate_minutes: None,
            handoff: false,
            unread: false,
            stale: false,
            progress: None,
            error: None,
            quota_attempts: Vec::new(),
        }
    }

    fn queue(
        length: usize,
        testing: Option<(&str, &str)>,
        parked: &[(&str, Value)],
    ) -> MergeQueueView {
        MergeQueueView {
            length,
            testing: testing.map(|(id, room)| QueueHead {
                id: id.into(),
                room: room.into(),
            }),
            parked: parked
                .iter()
                .map(|(id, reason)| ParkedMerge {
                    id: (*id).into(),
                    reason: reason.clone(),
                })
                .collect(),
        }
    }

    #[test]
    fn an_empty_queue_reads_empty_and_opens_nothing() {
        let summary = MergeSummary::build(&Ok(queue(0, None, &[])), Path::new("/r"), &[]);
        assert_eq!(summary.line(), "empty");
        assert!(!summary.has_items());
        assert_eq!(summary.other_rooms_line(), None);
        let failed = MergeSummary::build(&Err("no state\nfolder".into()), Path::new("/r"), &[]);
        assert_eq!(failed.line(), "unreadable: no state");
        assert!(!failed.has_items());
    }

    #[test]
    fn the_head_comes_first_and_parked_merges_follow() {
        let jobs = [
            job("b", Status::Merging),
            job("a", Status::Merging),
            job("run", Status::Running),
            job("p", Status::Blocked),
        ];
        let summary = MergeSummary::build(
            &Ok(queue(
                3,
                Some(("a", "/r")),
                &[("p", json!("dirty checkout")), ("gone", Value::Null)],
            )),
            Path::new("/r"),
            &jobs,
        );
        let shown: Vec<_> = summary
            .entries
            .iter()
            .map(|entry| (entry.id.as_str(), entry.state.label()))
            .collect();
        assert_eq!(
            shown,
            [
                ("a", "merging"),
                ("b", "waiting"),
                ("p", "parked"),
                ("gone", "parked")
            ]
        );
        assert_eq!(summary.entries[0].title, "Task a");
        assert_eq!(summary.entries[0].agent, "work");
        assert_eq!(
            summary.entries[2].state,
            QueueState::Parked("dirty checkout".into())
        );
        assert_eq!(summary.entries[3].title, "gone");
        assert_eq!(summary.entries[3].agent, "");
        // One queue entry is another room's.
        assert_eq!(summary.other_rooms, 1);
        assert_eq!(summary.waiting(), 2);
        assert_eq!(summary.line(), "merging Task a · 2 waiting · 2 parked");
        assert_eq!(
            summary.other_rooms_line().as_deref(),
            Some("1 entry of another room")
        );
        assert!(summary.has_items());
    }

    #[test]
    fn another_rooms_head_is_named_without_its_title() {
        let jobs = [job("mine", Status::Merging)];
        let summary = MergeSummary::build(
            &Ok(queue(2, Some(("theirs", "/other")), &[])),
            Path::new("/r"),
            &jobs,
        );
        assert!(summary.testing_elsewhere);
        assert_eq!(summary.waiting(), 1);
        assert_eq!(summary.line(), "merging a job of another room · 1 waiting");
        assert_eq!(
            summary.other_rooms_line().as_deref(),
            Some("1 entry of another room, one being merged")
        );
        assert_eq!(reason(&json!({"reason": "branch moved"})), "branch moved");
        assert_eq!(reason(&json!(3)), "3");
    }
}
