//! In-process approval requests from broker workers to the Plugins window.

use std::{
    sync::mpsc::{self, Receiver, SyncSender},
    time::{Duration, Instant},
};

use anyhow::Result;
use roomia_plugin::approval::{Approver, Decision};

const QUEUE_LIMIT: usize = 4;
const TIMEOUT: Duration = Duration::from_secs(60);

pub type ApprovalSender = SyncSender<Request>;

pub fn channel() -> (ApprovalSender, Receiver<Request>) {
    // The dialog owns the active request. The channel holds only requests waiting to be shown.
    mpsc::sync_channel(QUEUE_LIMIT)
}

pub struct AppApprover {
    requests: ApprovalSender,
    plugin_id: String,
    plugin_name: String,
    timeout: Duration,
}

impl AppApprover {
    pub fn new(requests: ApprovalSender, plugin_id: String, plugin_name: String) -> Self {
        Self {
            requests,
            plugin_id,
            plugin_name,
            timeout: TIMEOUT,
        }
    }

    fn enqueue(
        &self,
        plugin_id: &str,
        permission: &str,
        summary: &str,
    ) -> Option<(Instant, Receiver<Answer>)> {
        if plugin_id != self.plugin_id {
            return None;
        }
        let deadline = Instant::now() + self.timeout;
        let (answer, reply) = mpsc::sync_channel(1);
        let request = Request {
            plugin_id: plugin_id.to_owned(),
            plugin_name: self.plugin_name.clone(),
            permission: permission.to_owned(),
            summary: summary.to_owned(),
            deadline,
            answer,
        };
        self.requests.try_send(request).ok()?;
        Some((deadline, reply))
    }
}

impl Approver for AppApprover {
    fn approve(&self, plugin_id: &str, permission: &str, summary: &str) -> Result<Decision> {
        let Some((deadline, reply)) = self.enqueue(plugin_id, permission, summary) else {
            return Ok(Decision::Deny);
        };
        Ok(
            match reply.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(answer) if Instant::now() < deadline => answer.decision(),
                _ => Decision::Deny,
            },
        )
    }
}

#[derive(Clone, Copy)]
pub enum Answer {
    AllowOnce,
    Deny,
    AllowForSession,
}

impl Answer {
    fn decision(self) -> Decision {
        match self {
            Self::AllowOnce => Decision::AllowOnce,
            Self::Deny => Decision::Deny,
            Self::AllowForSession => Decision::AllowForSession,
        }
    }
}

pub struct Request {
    pub plugin_id: String,
    pub plugin_name: String,
    pub permission: String,
    pub summary: String,
    deadline: Instant,
    answer: SyncSender<Answer>,
}

impl Request {
    pub fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    pub fn answer(self, answer: Answer) {
        if !self.remaining().is_zero() {
            let _ = self.answer.try_send(answer);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    fn setup() -> (AppApprover, Receiver<Request>) {
        let (send, receive) = channel();
        (
            AppApprover::new(send, "fixture".into(), "Fixture".into()),
            receive,
        )
    }

    fn ask(approver: &AppApprover) -> Decision {
        approver.approve("fixture", "net", "POST summary").unwrap()
    }

    #[test]
    fn dropped_ui_denies() {
        let (approver, ui) = setup();
        drop(ui);
        assert_eq!(ask(&approver), Decision::Deny);
    }

    #[test]
    fn dropped_dialog_denies() {
        let (approver, ui) = setup();
        thread::scope(|scope| {
            let waiting = scope.spawn(|| ask(&approver));
            drop(ui.recv().unwrap());
            assert_eq!(waiting.join().unwrap(), Decision::Deny);
        });
    }

    #[test]
    fn fifth_queued_request_is_denied() {
        let (approver, ui) = setup();
        let (_, active) = approver.enqueue("fixture", "net", "active").unwrap();
        let dialog = ui.recv().unwrap();
        let waiting: Vec<_> = (0..4)
            .map(|_| approver.enqueue("fixture", "net", "waiting").unwrap())
            .collect();
        assert_eq!(ask(&approver), Decision::Deny);
        drop(ui);
        drop(dialog);
        assert!(active.recv().is_err());
        assert!(waiting.into_iter().all(|(_, reply)| reply.recv().is_err()));
    }

    #[test]
    fn each_answer_reaches_its_worker() {
        let (approver, ui) = setup();
        for (answer, expected) in [
            (Answer::AllowOnce, Decision::AllowOnce),
            (Answer::Deny, Decision::Deny),
            (Answer::AllowForSession, Decision::AllowForSession),
        ] {
            thread::scope(|scope| {
                let waiting = scope.spawn(|| ask(&approver));
                ui.recv().unwrap().answer(answer);
                assert_eq!(waiting.join().unwrap(), expected);
            });
        }
    }

    #[test]
    fn unanswered_request_times_out() {
        let (mut approver, ui) = setup();
        approver.timeout = Duration::ZERO;
        assert_eq!(ask(&approver), Decision::Deny);
        assert!(ui.recv().unwrap().remaining().is_zero());
    }
}
