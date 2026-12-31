//! Command check requests and leader-reported results.
//!
//! Guests never run commands and Roomia runs nothing automatically. A guest records a
//! [`EventKind::CheckRequest`], and only the leader records the attributable
//! [`EventKind::CheckResult`] with bounded output and an optional exit code. Call the
//! mutating methods inside [`Meeting::update`].

use std::collections::HashSet;

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};

use super::{
    Actor, Meeting, Speaker,
    events::{Event, EventKind},
};

/// Maximum byte length of a requested command.
pub const MAX_COMMAND_BYTES: usize = 4 * 1024;
/// Maximum byte length stored for a check result's output.
pub const MAX_OUTPUT_BYTES: usize = 8 * 1024;

const TRUNCATED: &str = "\n[truncated]";

/// A command request recorded on a meeting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckRequest {
    pub id: String,
    pub sequence: u64,
    pub at: DateTime<Utc>,
    pub round: u32,
    pub speaker: Speaker,
    pub command: String,
}

/// The leader's reported outcome for a [`CheckRequest`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckResult {
    pub id: String,
    pub sequence: u64,
    pub at: DateTime<Utc>,
    pub round: u32,
    pub request_id: String,
    pub output: String,
    pub exit_code: Option<i32>,
}

/// Truncate command output to at most [`MAX_OUTPUT_BYTES`] on a UTF-8 boundary, marking the cut.
pub fn bound_output(output: &str) -> String {
    if output.len() <= MAX_OUTPUT_BYTES {
        return output.to_owned();
    }
    let limit = MAX_OUTPUT_BYTES.saturating_sub(TRUNCATED.len());
    let end = (0..=limit)
        .rev()
        .find(|&end| output.is_char_boundary(end))
        .unwrap_or(0);
    format!("{}{TRUNCATED}", &output[..end])
}

fn as_request(event: &Event) -> Option<CheckRequest> {
    let EventKind::CheckRequest { speaker, command } = &event.kind else {
        return None;
    };
    Some(CheckRequest {
        id: event.id.clone(),
        sequence: event.sequence,
        at: event.at,
        round: event.round,
        speaker: *speaker,
        command: command.clone(),
    })
}

fn as_result(event: &Event) -> Option<CheckResult> {
    let EventKind::CheckResult {
        request_id,
        output,
        exit_code,
    } = &event.kind
    else {
        return None;
    };
    Some(CheckResult {
        id: event.id.clone(),
        sequence: event.sequence,
        at: event.at,
        round: event.round,
        request_id: request_id.clone(),
        output: output.clone(),
        exit_code: *exit_code,
    })
}

impl Meeting {
    /// Every command request recorded in this meeting, in sequence order.
    pub fn check_requests(&self) -> Vec<CheckRequest> {
        self.events.iter().filter_map(as_request).collect()
    }

    /// Every check result recorded in this meeting, in sequence order.
    pub fn check_results(&self) -> Vec<CheckResult> {
        self.events.iter().filter_map(as_result).collect()
    }

    /// The recorded result attributed to check request `request_id`, if any.
    pub fn check_result_for(&self, request_id: &str) -> Option<CheckResult> {
        self.events
            .iter()
            .filter_map(as_result)
            .find(|result| result.request_id == request_id)
    }

    /// Command requests that do not yet have a recorded result, in sequence order.
    pub fn pending_checks(&self) -> Vec<CheckRequest> {
        let answered: HashSet<&str> = self
            .events
            .iter()
            .filter_map(|event| match &event.kind {
                EventKind::CheckResult { request_id, .. } => Some(request_id.as_str()),
                _ => None,
            })
            .collect();
        self.events
            .iter()
            .filter_map(as_request)
            .filter(|request| !answered.contains(request.id.as_str()))
            .collect()
    }

    /// The oldest unanswered command request, if any.
    pub fn next_pending_check(&self) -> Option<CheckRequest> {
        self.pending_checks().into_iter().next()
    }

    /// Whether any command request still awaits a leader result.
    pub fn has_pending_checks(&self) -> bool {
        self.next_pending_check().is_some()
    }

    /// Record a guest's request for a command and return the event sequence. A retry with the
    /// same `id` and command adds nothing. This executes nothing.
    pub fn request_check(
        &mut self,
        id: &str,
        seat: u8,
        command: &str,
        now: DateTime<Utc>,
    ) -> Result<u64> {
        let command = command.trim();
        let kind = EventKind::CheckRequest {
            speaker: Speaker::Guest(seat),
            command: command.to_owned(),
        };
        self.record_once(id, kind, now, |meeting| {
            ensure!(
                meeting.setup.guests.iter().any(|guest| guest.seat == seat),
                "no guest {seat}"
            );
            ensure!(!command.is_empty(), "a check request needs a command");
            ensure!(
                command.len() <= MAX_COMMAND_BYTES,
                "the requested command exceeds {MAX_COMMAND_BYTES} bytes"
            );
            Ok(())
        })
    }

    /// Record the leader's reported result for check request `request_id` and return the event
    /// sequence. Output is bounded to [`MAX_OUTPUT_BYTES`]. Only the leader may record a result,
    /// and each request takes at most one result. A retry with the same `id` adds nothing.
    pub fn record_check_result(
        &mut self,
        actor: Actor,
        id: &str,
        request_id: &str,
        output: &str,
        exit_code: Option<i32>,
        now: DateTime<Utc>,
    ) -> Result<u64> {
        ensure!(
            actor == Actor::Leader,
            "only the leader records a check result"
        );
        let request_id = request_id.trim();
        ensure!(!request_id.is_empty(), "missing check request ID");
        let output = bound_output(output);
        let kind = EventKind::CheckResult {
            request_id: request_id.to_owned(),
            output: output.clone(),
            exit_code,
        };
        self.record_once(id, kind, now, |meeting| {
            let request = meeting
                .event(request_id)
                .filter(|event| matches!(event.kind, EventKind::CheckRequest { .. }))
                .with_context(|| format!("no check request {request_id:?}"))?;
            ensure!(
                meeting.check_result_for(&request.id).is_none(),
                "check request {:?} already has a result",
                request.id
            );
            ensure!(
                exit_code.is_some() || !output.trim().is_empty(),
                "a check result without an exit code needs output or a reason"
            );
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meeting::{Guest, NewTurn, Seat, Setup, TurnKind};

    fn now() -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000, 0).unwrap()
    }

    fn running() -> Result<Meeting> {
        let seat = |account: &str| Seat {
            account: account.into(),
            model: None,
            effort: None,
        };
        let guest = |number| Guest {
            seat: number,
            runs_on: seat("codex"),
            role: format!("Role {number}"),
            instructions: String::new(),
            can_edit: false,
        };
        let mut meeting = Meeting::draft("m".into(), "Atlas", "Lock order", now());
        meeting.set_leader(seat("claude"))?;
        meeting.set_setup(Setup {
            guests: vec![guest(1), guest(2)],
            ..Setup::default()
        })?;
        meeting.start(Actor::Person, now())?;
        Ok(meeting)
    }

    #[test]
    fn guest_check_requests_validate_and_are_idempotent() -> Result<()> {
        let mut meeting = running()?;
        assert!(meeting.request_check("c1", 3, "git status", now()).is_err());
        assert!(meeting.request_check("c1", 1, "   ", now()).is_err());
        let too_long = "x".repeat(MAX_COMMAND_BYTES + 1);
        assert!(meeting.request_check("c1", 1, &too_long, now()).is_err());

        let seq = meeting.request_check("c1", 1, "  git status  ", now())?;
        assert_eq!(meeting.request_check("c1", 1, "git status", now())?, seq);
        assert!(meeting.request_check("c1", 1, "pwd", now()).is_err());

        let pending = meeting.pending_checks();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, "c1");
        assert_eq!(pending[0].speaker, Speaker::Guest(1));
        assert_eq!(pending[0].command, "git status");
        assert!(meeting.has_pending_checks());
        Ok(())
    }

    #[test]
    fn only_leader_records_attributable_result_once() -> Result<()> {
        let mut meeting = running()?;
        let turn = NewTurn {
            speaker: Speaker::Leader,
            kind: TurnKind::Message,
            text: "Open.".into(),
            job: None,
            edited: false,
        };
        meeting.speak("l1", turn, now())?;
        meeting.request_check("c1", 1, "cargo check", now())?;

        // Non-leader is refused.
        assert!(
            meeting
                .record_check_result(Actor::Person, "r1", "c1", "ok", Some(0), now())
                .is_err()
        );
        // Unknown or non-check event ID is refused.
        assert!(
            meeting
                .record_check_result(Actor::Leader, "r1", "missing", "ok", Some(0), now())
                .is_err()
        );
        assert!(
            meeting
                .record_check_result(Actor::Leader, "r1", "l1", "ok", Some(0), now())
                .is_err()
        );
        // Missing exit code requires output or a reason.
        assert!(
            meeting
                .record_check_result(Actor::Leader, "r1", "c1", "  ", None, now())
                .is_err()
        );

        // Empty output with exit code is valid.
        let seq = meeting.record_check_result(Actor::Leader, "r1", "c1", "", Some(0), now())?;
        assert_eq!(
            meeting.record_check_result(Actor::Leader, "r1", "c1", "", Some(0), now())?,
            seq
        );
        // A second result for the same request is refused.
        assert!(
            meeting
                .record_check_result(Actor::Leader, "r2", "c1", "again", Some(1), now())
                .is_err()
        );
        assert!(!meeting.has_pending_checks());
        let recorded = meeting.check_result_for("c1").context("missing result")?;
        assert_eq!(recorded.id, "r1");
        assert_eq!(recorded.request_id, "c1");
        assert_eq!(recorded.output, "");
        assert_eq!(recorded.exit_code, Some(0));
        Ok(())
    }

    #[test]
    fn output_is_bounded_on_utf8_boundaries_and_multiple_checks_queue_in_order() -> Result<()> {
        let mut meeting = running()?;
        meeting.request_check("c1", 1, "first", now())?;
        meeting.request_check("c2", 2, "second", now())?;
        assert_eq!(
            meeting
                .pending_checks()
                .iter()
                .map(|c| c.id.as_str())
                .collect::<Vec<_>>(),
            vec!["c1", "c2"]
        );

        let huge = "é".repeat(MAX_OUTPUT_BYTES);
        let seq = meeting.record_check_result(Actor::Leader, "r1", "c1", &huge, Some(1), now())?;
        // Retry with the same huge output stays idempotent.
        assert_eq!(
            meeting.record_check_result(Actor::Leader, "r1", "c1", &huge, Some(1), now())?,
            seq
        );
        let recorded = meeting.check_result_for("c1").context("missing result")?;
        assert!(recorded.output.len() <= MAX_OUTPUT_BYTES);
        assert!(recorded.output.ends_with(TRUNCATED));
        assert_eq!(recorded.exit_code, Some(1));

        // Second check remains pending and can be answered without an exit code (e.g. declined).
        assert_eq!(
            meeting.next_pending_check().map(|c| c.id),
            Some("c2".into())
        );
        meeting.record_check_result(
            Actor::Leader,
            "r2",
            "c2",
            "Declined: not needed.",
            None,
            now(),
        )?;
        assert!(!meeting.has_pending_checks());
        assert_eq!(meeting.check_results().len(), 2);
        Ok(())
    }
}
