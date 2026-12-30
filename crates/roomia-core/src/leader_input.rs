//! Session-bound message requests to a running leader, under `<room state>/leader_input/`.
//!
//! A [`Request`] binds one message to one exact leader session ([`Target`]). A sender
//! calls [`Store::begin`], which persists [`State::Sending`] before it touches the session, then reports an
//! [`Outcome`] with [`Store::finish`]. A request is acknowledged, unavailable (definitely not sent, so it may be
//! tried again) or ambiguous (it may have reached the session, so it is never sent again). A sender that died is
//! turned ambiguous by [`Store::expire`].
//!
//! Duplicate protection: the caller's id names one request, and a message identical to one the same session has not
//! yet acknowledged, and that was not dismissed, returns that request instead of making another.

pub mod codex;
pub mod opencode;

use std::{
    fmt, fs, io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use roomia_platform::fs::FileLock as _;
use serde::{Deserialize, Serialize};

use crate::{room::atomic_write_private, state::UnlockOnDrop};

/// Largest message text a request may carry, in bytes.
pub const MAX_TEXT_BYTES: usize = 64 * 1024;

/// Largest caller-chosen request id, in bytes.
pub const MAX_ID_BYTES: usize = 128;

/// How long a request may stay [`State::Sending`] before [`Store::expire`] calls it ambiguous.
pub const SEND_TIMEOUT_SECONDS: u64 = 120;

/// How many acknowledged or dismissed requests are kept. An older one is removed, and its id is
/// free again.
pub const MAX_CLOSED: usize = 200;

const SCHEMA_VERSION: u32 = 1;
const REQUESTS_FILE: &str = "requests.json";

/// Folder under `<room state>` holding the leader input requests.
pub fn dir(room: &Path) -> PathBuf {
    room.join("leader_input")
}

/// The verified way to hand a running leader a message. It says nothing about reading that
/// leader's conversation or choosing its model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivery {
    /// Typed into the leader's own terminal by the program that hosts it.
    Terminal,
    /// [`codex::deliver`].
    CodexQueue,
    /// [`opencode::deliver`].
    OpenCodeQueue,
}

impl Delivery {
    /// `None` when `program` has no verified way.
    pub fn of(program: &str) -> Option<Self> {
        match program {
            "claude" => Some(Self::Terminal),
            "codex" => Some(Self::CodexQueue),
            "opencode" => Some(Self::OpenCodeQueue),
            _ => None,
        }
    }
}

/// The exact leader session a request is for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    /// Client program name (`"claude"`, `"codex"`, `"opencode"`, ...).
    pub program: String,
    /// Exact provider session id. Never a guess at the newest session.
    pub session_id: String,
    /// Monotonic launch generation of the leader that runs the session.
    pub generation: u64,
}

impl Target {
    /// True when both name the same provider session, whatever its launch.
    pub fn same_session(&self, other: &Target) -> bool {
        self.program == other.program && self.session_id == other.session_id
    }
}

/// Where a request stands.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum State {
    /// Stored and never attempted.
    Queued,
    /// An attempt started and has not reported its outcome.
    Sending,
    /// The session confirmed that it received the message.
    Acknowledged,
    /// The message was not sent.
    Unavailable { reason: String },
    /// The message may or may not have reached the session.
    Ambiguous { reason: String },
}

/// What an attempt learned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Acknowledged,
    /// Definitely not sent.
    Unavailable(String),
    /// Possibly sent, for example a timeout after writing.
    Ambiguous(String),
}

/// Where a request stands for the leader session that runs now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reach {
    /// Definitely not sent, to this session or another.
    Unsent,
    /// An attempt on this session is in flight.
    Busy,
    /// This session confirmed it.
    Acknowledged,
    /// This session may have it, so it is never sent again.
    Ambiguous,
    /// Another session has it or may have it.
    Replaced,
}

/// One persisted message request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub id: String,
    pub target: Target,
    pub text: String,
    pub state: State,
    /// Set by [`Store::dismiss`]: it is never sent again and no longer counts as a duplicate.
    #[serde(default)]
    pub dismissed: bool,
    pub created: DateTime<Utc>,
    pub updated: DateTime<Utc>,
}

impl Request {
    /// Ignores [`Request::dismissed`], which callers check themselves.
    pub fn reach(&self, live: &Target) -> Reach {
        match self.state {
            State::Queued | State::Unavailable { .. } => Reach::Unsent,
            _ if !self.target.same_session(live) => Reach::Replaced,
            State::Sending => Reach::Busy,
            State::Acknowledged => Reach::Acknowledged,
            State::Ambiguous { .. } => Reach::Ambiguous,
        }
    }

    fn closed(&self) -> bool {
        self.dismissed || self.state == State::Acknowledged
    }
}

/// What [`Store::submit`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Submitted {
    /// A new [`State::Queued`] request.
    New(Request),
    /// The request already stored under this id, or for this message; nothing was added.
    Duplicate(Request),
}

/// Why a [`Store`] operation was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The id, target or text cannot be stored.
    Invalid(&'static str),
    /// The id already names a different message or session.
    Conflict {
        id: String,
    },
    Unknown {
        id: String,
    },
    /// The request's state does not allow the operation.
    NotAllowed {
        id: String,
        state: State,
        dismissed: bool,
    },
    /// The session named is not the one the request is bound to.
    SessionChanged {
        id: String,
    },
    /// Reading or writing the store failed.
    Persist(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(reason) => write!(f, "invalid leader input request: {reason}"),
            Self::Conflict { id } => {
                write!(f, "leader input id {id} already names another request")
            }
            Self::Unknown { id } => write!(f, "no leader input request {id}"),
            Self::NotAllowed {
                id,
                state,
                dismissed,
            } => write!(
                f,
                "leader input request {id} does not allow this while {state:?}{}",
                if *dismissed { " and dismissed" } else { "" }
            ),
            Self::SessionChanged { id } => write!(
                f,
                "leader input request {id} is bound to another leader session"
            ),
            Self::Persist(reason) => write!(f, "failed to persist leader input: {reason}"),
        }
    }
}

impl std::error::Error for Error {}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Persisted {
    version: u32,
    /// In the order submitted.
    requests: Vec<Request>,
}

impl Persisted {
    fn find(&mut self, id: &str) -> std::result::Result<&mut Request, Error> {
        self.requests
            .iter_mut()
            .find(|request| request.id == id)
            .ok_or_else(|| Error::Unknown { id: id.to_owned() })
    }

    fn prune(&mut self) {
        let closed = self.requests.iter().filter(|r| r.closed()).count();
        let mut excess = closed.saturating_sub(MAX_CLOSED);
        self.requests.retain(|request| {
            let remove = excess > 0 && request.closed();
            excess -= usize::from(remove);
            !remove
        });
    }
}

fn refused(request: &Request) -> Error {
    Error::NotAllowed {
        id: request.id.clone(),
        state: request.state.clone(),
        dismissed: request.dismissed,
    }
}

/// The requests of one room. Every change locks the folder and reads the file again, so several
/// processes may share it.
#[derive(Clone, Debug)]
pub struct Store {
    room: PathBuf,
}

impl Store {
    /// Creates nothing on disk until the first change.
    pub fn new(room: impl Into<PathBuf>) -> Self {
        Self { room: room.into() }
    }

    /// Stores a [`State::Queued`] request under the caller's `id`, unless it is a duplicate.
    pub fn submit(
        &self,
        id: &str,
        target: Target,
        text: &str,
        now: DateTime<Utc>,
    ) -> std::result::Result<Submitted, Error> {
        if id.is_empty() || id.len() > MAX_ID_BYTES {
            return Err(Error::Invalid("the id is empty or too long"));
        }
        if target.program.is_empty() || target.session_id.is_empty() {
            return Err(Error::Invalid("the program or session id is empty"));
        }
        if text.trim().is_empty() {
            return Err(Error::Invalid("the message is empty"));
        }
        if text.len() > MAX_TEXT_BYTES {
            return Err(Error::Invalid("the message is too long"));
        }
        self.change(|data| {
            if let Some(stored) = data.requests.iter().find(|r| r.id == id) {
                return if stored.target.same_session(&target) && stored.text == text {
                    Ok(Submitted::Duplicate(stored.clone()))
                } else {
                    Err(Error::Conflict { id: id.to_owned() })
                };
            }
            if let Some(open) = data
                .requests
                .iter()
                .find(|r| !r.closed() && r.target.same_session(&target) && r.text == text)
            {
                return Ok(Submitted::Duplicate(open.clone()));
            }
            let request = Request {
                id: id.to_owned(),
                target,
                text: text.to_owned(),
                state: State::Queued,
                dismissed: false,
                created: now,
                updated: now,
            };
            data.requests.push(request.clone());
            Ok(Submitted::New(request))
        })
    }

    /// Claims a queued or unavailable request for one attempt on the live session `current`; only
    /// one caller gets it. Send only when this returns `Ok`. When `current` is another session or
    /// an older launch, the request becomes unavailable and [`Error::SessionChanged`] is returned.
    pub fn begin(
        &self,
        id: &str,
        current: &Target,
        now: DateTime<Utc>,
    ) -> std::result::Result<Request, Error> {
        self.change(|data| {
            let request = data.find(id)?;
            if request.dismissed
                || !matches!(request.state, State::Queued | State::Unavailable { .. })
            {
                return Err(refused(request));
            }
            request.updated = now;
            if !request.target.same_session(current)
                || current.generation < request.target.generation
            {
                request.state = State::Unavailable {
                    reason: "the leader session changed".to_owned(),
                };
                return Ok(None);
            }
            request.target.generation = current.generation;
            request.state = State::Sending;
            Ok(Some(request.clone()))
        })?
        .ok_or_else(|| Error::SessionChanged { id: id.to_owned() })
    }

    /// Records the outcome of an attempt on a sending request, or a later, better answer for an
    /// ambiguous one. An acknowledged request stays acknowledged.
    pub fn finish(
        &self,
        id: &str,
        outcome: Outcome,
        now: DateTime<Utc>,
    ) -> std::result::Result<Request, Error> {
        self.change(|data| {
            let request = data.find(id)?;
            match request.state {
                State::Acknowledged => return Ok(request.clone()),
                State::Sending | State::Ambiguous { .. } => {}
                _ => return Err(refused(request)),
            }
            request.state = match outcome {
                Outcome::Acknowledged => State::Acknowledged,
                Outcome::Unavailable(reason) => State::Unavailable { reason },
                Outcome::Ambiguous(reason) => State::Ambiguous { reason },
            };
            request.updated = now;
            Ok(request.clone())
        })
    }

    /// Records that the session `from` reports it received a sending or ambiguous request.
    pub fn acknowledge(
        &self,
        id: &str,
        from: &Target,
        now: DateTime<Utc>,
    ) -> std::result::Result<Request, Error> {
        self.change(|data| {
            let request = data.find(id)?;
            if !request.target.same_session(from) {
                return Err(Error::SessionChanged { id: id.to_owned() });
            }
            match request.state {
                State::Acknowledged => return Ok(request.clone()),
                State::Sending | State::Ambiguous { .. } => {}
                _ => return Err(refused(request)),
            }
            request.state = State::Acknowledged;
            request.updated = now;
            Ok(request.clone())
        })
    }

    /// The person gives up on a request that is not being sent. Submitting the same message again
    /// under a new id then makes a new request, even after an ambiguous attempt.
    pub fn dismiss(&self, id: &str, now: DateTime<Utc>) -> std::result::Result<Request, Error> {
        self.change(|data| {
            let request = data.find(id)?;
            if request.state == State::Sending {
                return Err(refused(request));
            }
            if !request.dismissed {
                request.dismissed = true;
                request.updated = now;
            }
            Ok(request.clone())
        })
    }

    /// Turns requests sending for [`SEND_TIMEOUT_SECONDS`] or longer into ambiguous ones, as after
    /// a sender or the app stopped, and returns them.
    pub fn expire(&self, now: DateTime<Utc>) -> std::result::Result<Vec<Request>, Error> {
        let limit = TimeDelta::seconds(SEND_TIMEOUT_SECONDS as i64);
        self.change(|data| {
            let mut expired = Vec::new();
            for request in &mut data.requests {
                if request.state == State::Sending
                    && now.signed_duration_since(request.updated) >= limit
                {
                    request.state = State::Ambiguous {
                        reason: "the send did not report an outcome".to_owned(),
                    };
                    request.updated = now;
                    expired.push(request.clone());
                }
            }
            Ok(expired)
        })
    }

    /// The kept requests in the order submitted.
    pub fn requests(&self) -> std::result::Result<Vec<Request>, Error> {
        Ok(self.read().map_err(persist)?.requests)
    }

    fn path(&self) -> PathBuf {
        dir(&self.room).join(REQUESTS_FILE)
    }

    fn read(&self) -> Result<Persisted> {
        let path = self.path();
        match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("parsing {}", path.display())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Persisted::default()),
            Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
        }
    }

    fn lock(&self) -> Result<UnlockOnDrop> {
        let dir = dir(&self.room);
        roomia_platform::fs::create_private_dir(&dir)
            .with_context(|| format!("creating {}", dir.display()))?;
        let lock = roomia_platform::fs::open_dir_lock(&dir)
            .with_context(|| format!("opening lock for {}", dir.display()))?;
        lock.lock_file()
            .with_context(|| format!("locking {}", dir.display()))?;
        Ok(UnlockOnDrop(lock))
    }

    fn write(&self, data: &Persisted) -> Result<()> {
        let path = self.path();
        let bytes = serde_json::to_vec_pretty(data)?;
        atomic_write_private(&path, &bytes).with_context(|| format!("writing {}", path.display()))
    }

    /// Runs `apply` on the stored requests under the lock and writes them when it succeeds.
    fn change<T>(
        &self,
        apply: impl FnOnce(&mut Persisted) -> std::result::Result<T, Error>,
    ) -> std::result::Result<T, Error> {
        let _lock = self.lock().map_err(persist)?;
        let mut data = self.read().map_err(persist)?;
        let value = apply(&mut data)?;
        data.version = SCHEMA_VERSION;
        data.prune();
        self.write(&data).map_err(persist)?;
        Ok(value)
    }
}

fn persist(error: anyhow::Error) -> Error {
    Error::Persist(format!("{error:#}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(session: &str, generation: u64) -> Target {
        Target {
            program: "codex".to_owned(),
            session_id: session.to_owned(),
            generation,
        }
    }

    fn at(seconds: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_000_000 + seconds, 0).unwrap()
    }

    fn queued(store: &Store, id: &str, text: &str) -> Result<Request> {
        match store.submit(id, target("s", 1), text, at(0))? {
            Submitted::New(request) => Ok(request),
            Submitted::Duplicate(request) => anyhow::bail!("duplicate of {}", request.id),
        }
    }

    #[test]
    fn only_programs_with_a_transport_can_be_sent_to() {
        assert_eq!(Delivery::of("claude"), Some(Delivery::Terminal));
        assert_eq!(Delivery::of("codex"), Some(Delivery::CodexQueue));
        assert_eq!(Delivery::of("opencode"), Some(Delivery::OpenCodeQueue));
        assert_eq!(Delivery::of("gemini"), None);
    }

    #[test]
    fn reach_separates_unsent_busy_ambiguous_and_replaced() -> Result<()> {
        let room = tempfile::tempdir()?;
        let store = Store::new(room.path());
        let (live, other) = (target("s", 1), target("t", 2));
        let request = queued(&store, "a", "hello")?;
        assert_eq!(request.reach(&other), Reach::Unsent);

        let sending = store.begin("a", &live, at(1))?;
        assert_eq!(sending.reach(&live), Reach::Busy);
        assert_eq!(sending.reach(&other), Reach::Replaced);
        let ambiguous = store.finish("a", Outcome::Ambiguous("timeout".into()), at(2))?;
        assert_eq!(ambiguous.reach(&target("s", 2)), Reach::Ambiguous);
        assert_eq!(ambiguous.reach(&other), Reach::Replaced);
        let done = store.finish("a", Outcome::Acknowledged, at(3))?;
        assert_eq!(done.reach(&live), Reach::Acknowledged);
        Ok(())
    }

    #[test]
    fn requests_persist_and_are_acknowledged_by_their_session() -> Result<()> {
        let room = tempfile::tempdir()?;
        let store = Store::new(room.path());
        assert!(store.requests()?.is_empty());
        assert!(!dir(room.path()).exists());

        queued(&store, "a", "hello")?;
        assert_eq!(
            store.begin("a", &target("s", 2), at(1))?.state,
            State::Sending
        );
        assert!(matches!(
            store.acknowledge("a", &target("other", 2), at(2)),
            Err(Error::SessionChanged { .. })
        ));
        store.acknowledge("a", &target("s", 2), at(2))?;
        store.finish("a", Outcome::Ambiguous("late".into()), at(3))?;

        let stored = Store::new(room.path()).requests()?;
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].state, State::Acknowledged);
        assert_eq!(stored[0].target.generation, 2);
        Ok(())
    }

    #[test]
    fn duplicates_return_the_open_request() -> Result<()> {
        let room = tempfile::tempdir()?;
        let store = Store::new(room.path());
        let first = queued(&store, "a", "hello")?;

        for id in ["a", "b"] {
            assert_eq!(
                store.submit(id, target("s", 2), "hello", at(1))?,
                Submitted::Duplicate(first.clone())
            );
        }
        assert!(matches!(
            store.submit("a", target("s", 1), "other", at(1)),
            Err(Error::Conflict { .. })
        ));
        assert!(matches!(
            store.submit("c", target("t", 1), "hello", at(1))?,
            Submitted::New(_)
        ));

        store.begin("a", &target("s", 1), at(2))?;
        assert!(matches!(
            store.begin("a", &target("s", 1), at(2)),
            Err(Error::NotAllowed { .. })
        ));
        store.finish("a", Outcome::Acknowledged, at(3))?;
        queued(&store, "b", "hello")?;
        Ok(())
    }

    #[test]
    fn unavailable_is_retried_and_ambiguous_is_not() -> Result<()> {
        let room = tempfile::tempdir()?;
        let store = Store::new(room.path());
        let live = target("s", 1);
        queued(&store, "a", "hello")?;

        store.begin("a", &live, at(1))?;
        store.finish("a", Outcome::Unavailable("busy".into()), at(2))?;
        store.begin("a", &live, at(3))?;
        store.finish("a", Outcome::Ambiguous("timeout".into()), at(4))?;
        assert!(matches!(
            store.begin("a", &live, at(5)),
            Err(Error::NotAllowed { .. })
        ));
        assert!(matches!(
            store.submit("b", live.clone(), "hello", at(5))?,
            Submitted::Duplicate(_)
        ));

        store.dismiss("a", at(6))?;
        assert!(matches!(
            store.begin("a", &live, at(7)),
            Err(Error::NotAllowed { .. })
        ));
        queued(&store, "b", "hello")?;
        Ok(())
    }

    #[test]
    fn an_abandoned_send_becomes_ambiguous() -> Result<()> {
        let room = tempfile::tempdir()?;
        let store = Store::new(room.path());
        queued(&store, "a", "hello")?;
        store.begin("a", &target("s", 1), at(0))?;
        assert!(matches!(
            store.dismiss("a", at(1)),
            Err(Error::NotAllowed { .. })
        ));

        let timeout = SEND_TIMEOUT_SECONDS as i64;
        assert!(store.expire(at(timeout - 1))?.is_empty());
        let expired = Store::new(room.path()).expire(at(timeout))?;
        assert!(matches!(expired[0].state, State::Ambiguous { .. }));
        Ok(())
    }

    #[test]
    fn a_changed_session_is_never_sent_to() -> Result<()> {
        let room = tempfile::tempdir()?;
        let store = Store::new(room.path());
        queued(&store, "a", "hello")?;

        for current in [target("new", 2), target("s", 0)] {
            assert!(matches!(
                store.begin("a", &current, at(1)),
                Err(Error::SessionChanged { .. })
            ));
        }
        assert!(matches!(
            store.requests()?[0].state,
            State::Unavailable { .. }
        ));
        Ok(())
    }

    #[test]
    fn invalid_requests_are_refused_and_old_closed_ones_removed() -> Result<()> {
        let room = tempfile::tempdir()?;
        let store = Store::new(room.path());
        let long = "x".repeat(MAX_TEXT_BYTES + 1);
        for (id, session, text) in [
            ("", "s", "hello"),
            ("a", "", "hello"),
            ("a", "s", "  "),
            ("a", "s", long.as_str()),
        ] {
            assert!(matches!(
                store.submit(id, target(session, 1), text, at(0)),
                Err(Error::Invalid(_))
            ));
        }

        queued(&store, "open", "kept")?;
        for number in 0..=MAX_CLOSED {
            let id = number.to_string();
            queued(&store, &id, &id)?;
            store.dismiss(&id, at(1))?;
        }
        let ids: Vec<String> = store.requests()?.into_iter().map(|r| r.id).collect();
        assert_eq!(ids.len(), MAX_CLOSED + 1);
        assert_eq!(&ids[..2], ["open", "1"]);
        Ok(())
    }
}
