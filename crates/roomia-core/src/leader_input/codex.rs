//! Deliver a leader message through Codex's exact-thread queue.

use chrono::Utc;

use super::{Error, Outcome, Request, Store, Target};
use crate::{
    wake::{self, LEADER_RECIPIENT, Registry, Transport},
    wake_codex::CodexTransport,
};

/// Claim and finish one request for the caller's live leader. Only an active registration
/// matching this launch can supply the thread and Codex home.
pub fn deliver(store: &Store, id: &str, current: &Target) -> Result<Request, Error> {
    deliver_with(store, id, current, &CodexTransport::new())
}

fn deliver_with(
    store: &Store,
    id: &str,
    current: &Target,
    transport: &impl Transport,
) -> Result<Request, Error> {
    let request = store.begin(id, current, Utc::now())?;
    let outcome = attempt(store, &request, transport);
    store.finish(id, outcome, Utc::now())
}

fn attempt(store: &Store, request: &Request, transport: &impl Transport) -> Outcome {
    let Ok(registry) = Registry::load(&store.room) else {
        return Outcome::Unavailable("cannot read the leader registration".into());
    };
    let target = &request.target;
    let Some(registration) = registry.active(LEADER_RECIPIENT).filter(|r| {
        r.room == store.room
            && r.recipient == LEADER_RECIPIENT
            && r.program == "codex"
            && target.program == r.program
            && r.generation == target.generation
            && r.session_id.as_deref() == Some(target.session_id.as_str())
            && !target.session_id.trim().is_empty()
    }) else {
        return Outcome::Unavailable("cannot verify the active Codex leader session".into());
    };

    // Keep CLI diagnostics out of the persisted reason. They may echo the message.
    match transport.deliver(registration, &request.id, &request.text) {
        Ok(_) => Outcome::Acknowledged,
        Err(wake::Error::Ambiguous(_)) => {
            Outcome::Ambiguous("Codex may have queued the message".into())
        }
        Err(wake::Error::Transient(_) | wake::Error::Permanent(_)) => {
            Outcome::Unavailable("Codex could not queue the message".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        leader_input::State,
        wake::{Accepted, Registration},
    };

    struct Fake;

    impl Transport for Fake {
        fn deliver(
            &self,
            registration: &Registration,
            id: &str,
            text: &str,
        ) -> Result<Accepted, wake::Error> {
            assert_eq!(registration.session_id.as_deref(), Some("thread"));
            assert_eq!(
                registration.codex_home,
                Some(registration.room.join("home"))
            );
            assert_eq!(text, "one\ntwo");
            match id {
                "confirmed" => Ok(Accepted),
                "timeout" => Err(wake::Error::Ambiguous("timeout".into())),
                _ => panic!("unexpected delivery"),
            }
        }
    }

    fn registered() -> anyhow::Result<(tempfile::TempDir, Store, Target)> {
        let room = tempfile::tempdir()?;
        let store = Store::new(room.path());
        let live = Target {
            program: "codex".into(),
            session_id: "thread".into(),
            generation: 2,
        };
        let mut registration = Registration::new(
            room.path(),
            LEADER_RECIPIENT,
            "codex",
            Some(live.session_id.clone()),
            2,
            "endpoint",
        );
        registration.codex_home = Some(room.path().join("home"));
        Registry::load(room.path())?.register(registration)?;

        Ok((room, store, live))
    }

    #[test]
    fn only_the_registered_launch_can_receive_input() -> anyhow::Result<()> {
        let (room, store, live) = registered()?;
        for (index, target) in [
            Target {
                generation: 1,
                ..live.clone()
            },
            Target {
                session_id: "other".into(),
                ..live.clone()
            },
            Target {
                program: "claude".into(),
                ..live.clone()
            },
        ]
        .into_iter()
        .enumerate()
        {
            let id = index.to_string();
            store.submit(&id, target.clone(), "unverified", Utc::now())?;
            assert!(matches!(
                deliver_with(&store, &id, &target, &Fake)?.state,
                State::Unavailable { .. }
            ));
        }

        Registry::load(room.path())?.revoke(live.generation)?;
        assert!(matches!(
            store.submit("revoked", live.clone(), "after revocation", Utc::now())?,
            crate::leader_input::Submitted::New(_)
        ));
        assert!(matches!(
            deliver_with(&store, "revoked", &live, &Fake)?.state,
            State::Unavailable { .. }
        ));
        Ok(())
    }

    #[test]
    fn confirmation_and_timeout_both_prevent_resending() -> anyhow::Result<()> {
        let (_room, store, live) = registered()?;
        for id in ["confirmed", "timeout"] {
            store.submit(id, live.clone(), "one\ntwo", Utc::now())?;
            let sent = deliver_with(&store, id, &live, &Fake)?;
            match id {
                "confirmed" => assert_eq!(sent.state, State::Acknowledged),
                _ => assert!(matches!(sent.state, State::Ambiguous { .. })),
            }
            assert!(matches!(
                deliver_with(&store, id, &live, &Fake),
                Err(Error::NotAllowed { .. })
            ));
        }
        Ok(())
    }
}
