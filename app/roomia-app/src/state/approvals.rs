//! Call approval requests (#94) that leaders' calls are waiting on, across the rooms the app
//! knows. Core files them and keeps their state (`roomia_core::call_approval`); this is the queue
//! the dialog shows, one request at a time, oldest first. The app is the only place they are
//! answered: with the window closed, each request expires after 60 s and its call takes the
//! card kind's `approvals.*` no-answer outcome (refused for the quota ask and role cards by
//! default, approved for the model card).

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use roomia_core::{
    call_approval::{self, Answer, Request},
    models::display_name,
    names::Names,
};

/// Who the request files record as having answered.
const ANSWERED_BY: &str = "app";

/// A pending request with the names the user knows its agent and account by.
#[derive(Clone, Debug, PartialEq)]
pub struct Pending {
    pub room: PathBuf,
    pub request: Request,
    pub agent: String,
    pub account: String,
}

impl Pending {
    /// `72%` when the request carries a reading.
    pub fn percent(&self) -> Option<String> {
        self.request.percent.map(|percent| format!("{percent:.0}%"))
    }

    /// The request's detail with its model ids by their short names. The file keeps the ids.
    pub fn detail(&self) -> String {
        self.request
            .detail
            .split(", ")
            .map(|part| {
                part.strip_prefix("model ")
                    .and_then(|rest| rest.strip_suffix(')')?.split_once(" (default "))
                    .map_or_else(
                        || part.to_owned(),
                        |(got, want)| {
                            format!(
                                "model {} (default {})",
                                display_name(got),
                                display_name(want)
                            )
                        },
                    )
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// The pending requests of `rooms`, oldest first. Reads only; runs off the UI thread.
pub fn read(rooms: &[PathBuf], now: DateTime<Utc>) -> Vec<Pending> {
    let names = Names::load();
    let mut found: Vec<Pending> = rooms
        .iter()
        .flat_map(|room| {
            call_approval::pending(room, now)
                .into_iter()
                .map(|request| Pending {
                    room: room.clone(),
                    agent: names.show(&request.agent).to_owned(),
                    account: names.show(&request.account).to_owned(),
                    request,
                })
        })
        .collect();
    found.sort_by_key(|pending| pending.request.created);
    found
}

/// Writes one answer to each target. Returns the problems, one line each. Runs off the UI thread.
pub fn answer(targets: &[(PathBuf, String)], answer: Answer) -> Vec<String> {
    targets
        .iter()
        .filter_map(|(room, id)| {
            call_approval::answer(room, id, answer, ANSWERED_BY)
                .err()
                .map(|error| format!("{}: {error:#}", room.display()))
        })
        .collect()
}

/// The queue the dialog shows.
#[derive(Clone, Debug, Default)]
pub struct Approvals {
    queue: Vec<Pending>,
    /// "Apply to all pending": the next answer goes to every request in the queue.
    pub apply_to_all: bool,
    /// Answered here but maybe not written yet: a read that started before the write still sees
    /// them pending and must not show them again.
    sent: Vec<(PathBuf, String)>,
}

impl Approvals {
    /// A new read. Returns whether the dialog changes: another request, or one more or fewer.
    pub fn set(&mut self, queue: Vec<Pending>) -> bool {
        // An answered request the read no longer lists is done; forget it.
        self.sent
            .retain(|sent| queue.iter().any(|pending| is(pending, sent)));
        let queue: Vec<_> = queue
            .into_iter()
            .filter(|pending| !self.sent.iter().any(|sent| is(pending, sent)))
            .collect();
        let changed = ids(&self.queue) != ids(&queue);
        self.queue = queue;
        if self.queue.len() < 2 {
            self.apply_to_all = false;
        }
        changed
    }

    /// The request the dialog shows.
    pub fn current(&self) -> Option<&Pending> {
        self.queue.first()
    }

    pub fn count(&self) -> usize {
        self.queue.len()
    }

    /// Where the next answer goes: the shown request, or every pending one with "apply to all".
    pub fn targets(&self) -> Vec<(PathBuf, String)> {
        let count = if self.apply_to_all {
            self.queue.len()
        } else {
            1
        };
        self.queue
            .iter()
            .take(count)
            .map(|pending| (pending.room.clone(), pending.request.id.clone()))
            .collect()
    }

    /// Drops answered requests at once, so the next one shows without waiting for a read.
    pub fn answered(&mut self, targets: &[(PathBuf, String)]) {
        self.queue
            .retain(|pending| !targets.iter().any(|sent| is(pending, sent)));
        self.sent.extend(targets.iter().cloned());
        if self.queue.len() < 2 {
            self.apply_to_all = false;
        }
    }

    /// Drops requests past their deadline between reads.
    pub fn expire(&mut self, now: DateTime<Utc>) -> bool {
        let before = self.queue.len();
        self.queue
            .retain(|pending| pending.request.state_at(now) == call_approval::State::Pending);
        before != self.queue.len()
    }
}

fn is(pending: &Pending, (room, id): &(PathBuf, String)) -> bool {
    &pending.room == room && &pending.request.id == id
}

fn ids(queue: &[Pending]) -> Vec<(&Path, &str)> {
    queue
        .iter()
        .map(|pending| (pending.room.as_path(), pending.request.id.as_str()))
        .collect()
}

#[cfg(test)]
mod tests {
    use chrono::TimeDelta;
    use roomia_core::call_approval::{Kind, New, State};

    use super::*;

    fn pending(room: &Path, created: DateTime<Utc>) -> Pending {
        let mut request = serde_json::from_value::<Request>(serde_json::json!({
            "id": "0".repeat(32),
            "kind": "quota-ask",
            "agent": "claude2",
            "account": "claude2",
            "detail": "reached: 5 h 72% (ask 70, cap 85)",
            "percent": 72.0,
            "created": created,
            "expires": created + call_approval::WAIT,
            "state": "pending",
        }))
        .unwrap();
        request.id = format!("{:032x}", created.timestamp_millis());
        Pending {
            room: room.to_owned(),
            agent: request.agent.clone(),
            account: request.account.clone(),
            request,
        }
    }

    #[test]
    fn one_answer_goes_to_the_shown_request_or_to_all_pending() {
        let now = Utc::now();
        let room = Path::new("/rooms/a");
        let first = pending(room, now - TimeDelta::seconds(20));
        let second = pending(room, now - TimeDelta::seconds(10));
        let mut approvals = Approvals::default();
        assert!(approvals.set(vec![first.clone(), second.clone()]));
        assert!(!approvals.set(vec![first.clone(), second.clone()]));
        assert_eq!(approvals.current(), Some(&first));
        assert_eq!(
            approvals.current().unwrap().percent().as_deref(),
            Some("72%")
        );
        let one = approvals.targets();
        assert_eq!(one, [(room.to_owned(), first.request.id.clone())]);
        approvals.apply_to_all = true;
        assert_eq!(approvals.targets().len(), 2);
        approvals.answered(&one);
        assert_eq!(approvals.current(), Some(&second));
        // One request left: the checkbox has nothing to apply to.
        assert!(!approvals.apply_to_all);
        // A read from before the answer was written does not bring it back.
        assert!(!approvals.set(vec![first.clone(), second.clone()]));
        assert_eq!(approvals.current(), Some(&second));
        assert_eq!(approvals.count(), 1);
    }

    #[test]
    fn a_request_past_its_deadline_leaves_the_queue() {
        let now = Utc::now();
        let mut approvals = Approvals::default();
        approvals.set(vec![pending(Path::new("/r"), now - TimeDelta::seconds(30))]);
        assert!(!approvals.expire(now));
        assert!(approvals.expire(now + call_approval::WAIT));
        assert_eq!(approvals.current(), None);
    }

    #[test]
    fn requests_filed_in_rooms_are_read_and_answered() {
        let dir = tempfile::tempdir().unwrap();
        let room = dir.path().to_owned();
        let request = call_approval::file(
            &room,
            New {
                kind: Kind::QuotaAsk,
                agent: "codex",
                account: "codex",
                detail: "reached: 5 h 72% (ask 70, cap 85)".into(),
                percent: Some(72.0),
                role: None,
                reason: None,
                task: "Fix it",
            },
        )
        .unwrap();
        let rooms = [room.clone(), dir.path().join("missing")];
        let found = read(&rooms, Utc::now());
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].request.id, request.id);
        let problems = answer(&[(room.clone(), request.id.clone())], Answer::Deny);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(
            call_approval::read(&room, &request.id)
                .unwrap()
                .unwrap()
                .state,
            State::Denied
        );
        assert!(read(&rooms, Utc::now()).is_empty());

        let override_req = call_approval::file(
            &room,
            New {
                kind: Kind::CallDefault,
                agent: "claude2",
                account: "claude2",
                detail: "model opus (default sonnet)".into(),
                percent: None,
                role: None,
                reason: Some("Needs deeper architectural reasoning."),
                task: "Design the queue",
            },
        )
        .unwrap();
        let found = read(&rooms, Utc::now());
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].request.id, override_req.id);
        assert_eq!(found[0].account, "claude2");
        assert_eq!(found[0].request.detail, "model opus (default sonnet)");
        assert_eq!(found[0].detail(), "model Opus (default Sonnet)");
        assert_eq!(
            found[0].request.reason.as_deref(),
            Some("Needs deeper architectural reasoning.")
        );
    }
}
