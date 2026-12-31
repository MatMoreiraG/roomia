//! Queue a leader message on the exact OpenCode session owned by the live host.

use chrono::Utc;
use sha2::{Digest, Sha256};

use super::{Error, Outcome, Request, Store, Target};
use crate::{
    wake::{self, LEADER_RECIPIENT, Registry, Transport},
    wake_opencode::OpenCodeTransport,
};

/// The host supplies the loopback port and password together from the current launch.
/// Never send the password to an endpoint selected solely by the on-disk registry.
pub fn deliver(
    store: &Store,
    id: &str,
    current: &Target,
    port: u16,
    password: &str,
) -> Result<Request, Error> {
    deliver_with(store, id, current, port, password, |password| {
        OpenCodeTransport::with_password(password)
    })
}

fn deliver_with<T: Transport>(
    store: &Store,
    id: &str,
    current: &Target,
    port: u16,
    password: &str,
    transport: impl FnOnce(&str) -> T,
) -> Result<Request, Error> {
    let request = store.begin(id, current, Utc::now())?;
    let outcome = if password.trim().is_empty()
        || password.len() > 256
        || password.chars().any(char::is_control)
    {
        Outcome::Unavailable("invalid OpenCode server password".into())
    } else {
        attempt(store, &request, port, &transport(password))
    };
    store.finish(id, outcome, Utc::now())
}

fn attempt(store: &Store, request: &Request, port: u16, transport: &impl Transport) -> Outcome {
    let Ok(registry) = Registry::load(&store.room) else {
        return Outcome::Unavailable("cannot read the leader registration".into());
    };
    let target = &request.target;
    let Some(registration) = registry.active(LEADER_RECIPIENT).filter(|r| {
        r.room == store.room
            && r.recipient == LEADER_RECIPIENT
            && r.program == "opencode"
            && r.program == target.program
            && r.generation == target.generation
            && r.session_id.as_deref() == Some(target.session_id.as_str())
            && valid_session(&target.session_id)
            && port != 0
            && r.endpoint == format!("http://127.0.0.1:{port}")
    }) else {
        return Outcome::Unavailable("cannot verify the active OpenCode leader session".into());
    };

    // The transport strips punctuation from ids. Hash before handing it the id so
    // distinct caller ids stay distinct, even across retries on a resumed session.
    let key = serde_json::to_vec(&(&target.session_id, &request.id, request.created))
        .expect("strings and timestamps serialize to JSON");
    let delivery_id = format!("leader{:x}", Sha256::digest(key));
    match transport.deliver(registration, &delivery_id, &request.text) {
        Ok(_) => Outcome::Acknowledged,
        Err(wake::Error::Permanent(_)) => {
            Outcome::Unavailable("OpenCode rejected the message".into())
        }
        // Transient includes dropped connections and 5xx after a possible enqueue.
        Err(wake::Error::Transient(_) | wake::Error::Ambiguous(_)) => {
            Outcome::Ambiguous("OpenCode may have queued the message".into())
        }
    }
}

fn valid_session(id: &str) -> bool {
    id.strip_prefix("ses_").is_some_and(|suffix| {
        !suffix.is_empty()
            && suffix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        leader_input::State,
        wake::{Accepted, Registration},
    };
    use std::cell::RefCell;

    struct Fake<'a>(&'a RefCell<Vec<String>>);

    impl Transport for Fake<'_> {
        fn deliver(
            &self,
            registration: &Registration,
            id: &str,
            text: &str,
        ) -> Result<Accepted, wake::Error> {
            assert_eq!(registration.session_id.as_deref(), Some("ses_exact"));
            assert_eq!(registration.endpoint, "http://127.0.0.1:4321");
            assert!(id.bytes().all(|b| b.is_ascii_alphanumeric()));
            self.0.borrow_mut().push(id.into());
            match text {
                "one\ntwo" => Ok(Accepted),
                "timeout" => Err(wake::Error::Ambiguous("timeout".into())),
                "disconnect" => Err(wake::Error::Transient("lost response".into())),
                "rejected" => Err(wake::Error::Permanent("401".into())),
                _ => panic!("unexpected delivery"),
            }
        }
    }

    fn registered() -> anyhow::Result<(tempfile::TempDir, Store, Target)> {
        let room = tempfile::tempdir()?;
        let store = Store::new(room.path());
        let live = Target {
            program: "opencode".into(),
            session_id: "ses_exact".into(),
            generation: 2,
        };
        Registry::load(room.path())?.register(Registration::new(
            room.path(),
            LEADER_RECIPIENT,
            "opencode",
            Some(live.session_id.clone()),
            live.generation,
            "http://127.0.0.1:4321",
        ))?;
        Ok((room, store, live))
    }

    #[test]
    fn only_definite_rejection_allows_retry_with_the_same_id() -> anyhow::Result<()> {
        let (_room, store, live) = registered()?;
        let calls = RefCell::new(Vec::new());
        let send = |id| {
            deliver_with(&store, id, &live, 4321, "test", |password| {
                assert_eq!(password, "test");
                Fake(&calls)
            })
        };
        for (id, text) in [("a-b", "one\ntwo"), ("ab", "timeout"), ("c", "disconnect")] {
            store.submit(id, live.clone(), text, Utc::now())?;
            let sent = send(id)?;
            if id == "a-b" {
                assert_eq!(sent.state, State::Acknowledged);
            } else {
                assert!(matches!(sent.state, State::Ambiguous { .. }));
            }
            assert!(matches!(send(id), Err(Error::NotAllowed { .. })));
        }
        store.submit("d", live.clone(), "rejected", Utc::now())?;
        for _ in 0..2 {
            assert!(matches!(send("d")?.state, State::Unavailable { .. }));
        }
        let calls = calls.borrow();
        assert_eq!(calls.len(), 5);
        assert_ne!(calls[0], calls[1]);
        assert_eq!(calls[3], calls[4]);
        Ok(())
    }

    #[test]
    fn refuses_wrong_launch_session_port_or_credentials_before_sending() -> anyhow::Result<()> {
        let (_room, store, live) = registered()?;
        let calls = RefCell::new(Vec::new());
        for (index, (target, port, password)) in [
            (
                Target {
                    generation: 1,
                    ..live.clone()
                },
                4321,
                "test",
            ),
            (
                Target {
                    session_id: "ses_other".into(),
                    ..live.clone()
                },
                4321,
                "test",
            ),
            (live.clone(), 4322, "test"),
            (live.clone(), 4321, ""),
            (live.clone(), 4321, "bad\nconfig"),
        ]
        .into_iter()
        .enumerate()
        {
            let id = index.to_string();
            store.submit(&id, target.clone(), &id, Utc::now())?;
            let sent = deliver_with(&store, &id, &target, port, password, |_| Fake(&calls))?;
            assert!(matches!(sent.state, State::Unavailable { .. }));
        }
        assert!(calls.borrow().is_empty());
        assert!(!valid_session("ses_x/../ses_y"));
        assert!(!valid_session("ses_{a,b}"));
        Ok(())
    }
}
