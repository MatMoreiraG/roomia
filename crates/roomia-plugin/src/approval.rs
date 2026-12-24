//! Trusted approval of dangerous calls during a broker session.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::Result;

const TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    AllowOnce,
    Deny,
    AllowForSession,
}

/// The broker invokes this on a worker and discards answers after its deadline.
pub trait Approver: Send + Sync + 'static {
    fn approve(&self, plugin_id: &str, permission: &str, summary: &str) -> Result<Decision>;
}

#[derive(Default)]
pub struct DenyAll;

impl Approver for DenyAll {
    fn approve(&self, _: &str, _: &str, _: &str) -> Result<Decision> {
        Ok(Decision::Deny)
    }
}

pub(crate) struct Approvals {
    verified: bool,
    approver: Option<Arc<dyn Approver>>,
    session_allows: BTreeMap<String, BTreeSet<&'static str>>,
    pending: Option<JoinHandle<()>>,
    timeout: Duration,
}

impl Approvals {
    pub(crate) fn new(verified: bool, approver: Option<Arc<dyn Approver>>) -> Self {
        Self {
            verified,
            approver,
            session_allows: BTreeMap::new(),
            pending: None,
            timeout: TIMEOUT,
        }
    }

    /// Take over what the pin says at a restart. The approvals of the session stay.
    pub(crate) fn set_verified(&mut self, verified: bool) {
        self.verified = verified;
    }

    /// None means the live grant is enough because the plugin is verified or already approved.
    pub(crate) fn decide(
        &mut self,
        plugin_id: &str,
        permission: &'static str,
        summary: &str,
    ) -> Option<Decision> {
        if self.verified
            || self
                .session_allows
                .get(plugin_id)
                .is_some_and(|permissions| permissions.contains(permission))
        {
            return None;
        }
        Some(self.ask(plugin_id, permission, summary))
    }

    pub(crate) fn allow_for_session(&mut self, plugin_id: &str, permission: &'static str) {
        self.session_allows
            .entry(plugin_id.to_owned())
            .or_default()
            .insert(permission);
    }

    fn ask(&mut self, plugin_id: &str, permission: &'static str, summary: &str) -> Decision {
        let _wait = roomia_plugin_host::frames::BrokerWait::start();
        let Some(approver) = self.approver.clone() else {
            return Decision::Deny;
        };
        // Keep at most one unanswered prompt. A late answer must never reach a new call.
        if self
            .pending
            .as_ref()
            .is_some_and(|worker| !worker.is_finished())
        {
            return Decision::Deny;
        }
        self.pending = None;

        let plugin_id = plugin_id.to_owned();
        let summary = summary.to_owned();
        let deadline = Instant::now() + self.timeout;
        let (send, receive) = mpsc::channel();
        let Ok(worker) = thread::Builder::new()
            .name("roomia-plugin-approval".into())
            .spawn(move || {
                let decision = approver.approve(&plugin_id, permission, &summary);
                let _ = send.send(decision);
            })
        else {
            return Decision::Deny;
        };

        match receive.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Ok(decision)) if Instant::now() < deadline => decision,
            Ok(_) | Err(mpsc::RecvTimeoutError::Disconnected) => Decision::Deny,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.pending = Some(worker);
                Decision::Deny
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn deny_all_and_missing_approver_deny() {
        assert_eq!(
            DenyAll.approve("hello", "net", "request").unwrap(),
            Decision::Deny
        );
        assert_eq!(
            Approvals::new(false, None).decide("hello", "net", "request"),
            Some(Decision::Deny)
        );
    }

    struct WaitForAnswer(Mutex<mpsc::Receiver<Decision>>);

    impl Approver for WaitForAnswer {
        fn approve(&self, _: &str, _: &str, _: &str) -> Result<Decision> {
            Ok(self.0.lock().unwrap().recv()?)
        }
    }

    #[test]
    fn timeout_denies_and_discards_the_late_answer() {
        let (send, receive) = mpsc::channel();
        let mut approvals =
            Approvals::new(false, Some(Arc::new(WaitForAnswer(Mutex::new(receive)))));
        approvals.timeout = Duration::from_millis(10);
        assert_eq!(
            approvals.decide("hello", "net", "first"),
            Some(Decision::Deny)
        );
        assert_eq!(
            approvals.decide("hello", "net", "second"),
            Some(Decision::Deny)
        );
        send.send(Decision::AllowForSession).unwrap();
        approvals.pending.take().unwrap().join().unwrap();

        approvals.timeout = TIMEOUT;
        send.send(Decision::AllowOnce).unwrap();
        assert_eq!(
            approvals.decide("hello", "net", "third"),
            Some(Decision::AllowOnce)
        );
    }

    #[test]
    fn closed_approval_channel_denies() {
        let (send, receive) = mpsc::channel();
        drop(send);
        let mut approvals =
            Approvals::new(false, Some(Arc::new(WaitForAnswer(Mutex::new(receive)))));
        assert_eq!(
            approvals.decide("hello", "net", "request"),
            Some(Decision::Deny)
        );
    }
}
