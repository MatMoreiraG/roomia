//! In-app host for `roomia_core::wake::Watcher`. No GPUI types.
//!
//! Owns one `Watcher` per room that has a live leader pane in this window, loads persisted state
//! with `Watcher::load`, registers a leader only once its `leaders::Record` carries an exact
//! provider session id (using `Registry::highest_generation + 1` as the monotonic launch
//! generation, the app-owned OpenCode endpoint and a Codex leader's `CODEX_HOME`), revokes by
//! generation on every exit/close path, ticks with the app's Codex and OpenCode transports, and
//! reconciles persisted registrations against `leaders::running_for` on app start.
//!
//! A Codex leader has no session id at launch: `roomia lead` cannot pick one for a new session.
//! Its thread UUID appears in the `session_meta` line of its rollout under the account's Codex
//! sessions folder only after the first turn, so the pane stays [`BindState::Pending`] until
//! [`wake_codex::find_thread`] binds the rollout whose working directory and start time match
//! this launch — never the newest rollout on disk, and never a job's. It stays pending when the
//! leader's thread cannot be told apart, as after a resume from Codex's own list.
//!
//! A wake that was given up on is kept as the room's [`WakeHost::failure`] for the pane to show.

use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::Instant,
};

use anyhow::Result;
use chrono::{DateTime, Utc};
use roomia_core::{
    jobs, leader_mail,
    leaders::{self, Liveness, WakeClass},
    mailbox::Watermark,
    wake::{
        self, DeliveryRecord, DeliveryState, LEADER_RECIPIENT, Registration, RegistrationError,
        Registry, Transport, Transports, Watcher,
    },
    wake_codex::{self, CodexTransport},
    wake_opencode::OpenCodeTransport,
};

use super::{existing, leader::OpenCodeWake};

/// Empty wake transport table kept for tests: no client process is started.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default)]
pub struct EmptyTransports;

#[cfg(test)]
impl Transports for EmptyTransports {
    fn transport_for(&self, _program: &str) -> Option<&dyn Transport> {
        None
    }
}

/// The OpenCode server of each room's leader, as of its last launch from this window. The passwords
/// exist only here and in the environments of the leader's own processes. It has a lock of its
/// own, held only for a lookup, so the UI thread never waits for a delivery (which holds the
/// host's lock) and a late revocation of the former leader cannot drop the next one's entry.
#[derive(Clone, Default)]
struct OpenCodeServers(Arc<Mutex<HashMap<PathBuf, OpenCodeWake>>>);

impl OpenCodeServers {
    fn lock(&self) -> MutexGuard<'_, HashMap<PathBuf, OpenCodeWake>> {
        self.0.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    fn get(&self, room: &Path) -> Option<OpenCodeWake> {
        self.lock().get(room).cloned()
    }

    fn set(&self, room: &Path, server: Option<OpenCodeWake>) {
        match server {
            Some(server) => self.lock().insert(room.to_path_buf(), server),
            None => self.lock().remove(room),
        };
    }

    /// Whether the leader of `room` still waits for its session id or runs without the server;
    /// `None` when this window started no OpenCode leader there.
    fn wait_state(&self, room: &Path) -> Option<BindState> {
        let server = self.get(room)?;
        Some(match std::fs::read_to_string(&server.status) {
            Ok(reason) if !reason.trim().is_empty() => {
                BindState::Unavailable(reason.trim().to_owned())
            }
            Ok(_) => BindState::Pending,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => BindState::Pending,
            Err(error) => BindState::Unavailable(format!(
                "OpenCode wake unavailable: could not read the server status: {error}"
            )),
        })
    }
}

/// Posts to the server the registered leader was started with, and to no other endpoint.
struct AppOpenCodeTransport(OpenCodeServers);

impl Transport for AppOpenCodeTransport {
    fn deliver(
        &self,
        registration: &Registration,
        delivery_id: &str,
        text: &str,
    ) -> std::result::Result<wake::Accepted, wake::Error> {
        let server = self
            .0
            .get(&registration.room)
            .filter(|server| server.endpoint == registration.endpoint)
            .ok_or_else(|| {
                wake::Error::Permanent("the leader's OpenCode server was not started here".into())
            })?;
        OpenCodeTransport::with_password(server.password).deliver(registration, delivery_id, text)
    }
}

/// The app's wake transport set: Codex deliveries run `codex queue`; OpenCode deliveries post to
/// the launch's private loopback server with its in-memory password.
pub struct AppTransports {
    codex: CodexTransport,
    opencode: AppOpenCodeTransport,
}

impl Transports for AppTransports {
    fn transport_for(&self, program: &str) -> Option<&dyn Transport> {
        match program {
            "codex" => Some(&self.codex),
            "opencode" => Some(&self.opencode),
            _ => None,
        }
    }
}

/// Next monotonic launch generation for a room's wake registry (`highest_generation + 1`,
/// starting at `1` when the registry has no recorded generations yet).
pub fn next_generation(registry: &Registry) -> u64 {
    registry
        .highest_generation()
        .map_or(1, |highest| highest.saturating_add(1))
}

/// Outcome of deciding whether and how to register a live leader pane's `leaders::Record`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegisterAction {
    /// The record does not have an exact provider session id yet; wait and never guess.
    WaitForSession,
    /// The registry already holds an active registration matching this pane's generation,
    /// program and exact session id.
    AlreadyRegistered { generation: u64 },
    /// This pane's generation was already revoked or superseded by a newer launch.
    Superseded,
    /// Register (or update the exact session id of) this leader in the registry.
    Register(Registration),
}

/// Pure decision for registering `record` in `room` given the pane's `current_generation` and
/// current `registry` state.
pub fn decide_registration(
    room: &Path,
    record: &leaders::Record,
    current_generation: Option<u64>,
    registry: &Registry,
) -> RegisterAction {
    let Some(session_id) = record
        .session
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    else {
        return RegisterAction::WaitForSession;
    };

    match current_generation {
        Some(generation) => match registry.active(LEADER_RECIPIENT) {
            Some(active) if active.generation == generation => {
                if active.program == record.program
                    && active.session_id.as_deref() == Some(session_id)
                {
                    RegisterAction::AlreadyRegistered { generation }
                } else {
                    RegisterAction::Register(Registration::new(
                        room,
                        LEADER_RECIPIENT,
                        &record.program,
                        Some(session_id.to_owned()),
                        generation,
                        "",
                    ))
                }
            }
            _ => RegisterAction::Superseded,
        },
        None => {
            let generation = next_generation(registry);
            RegisterAction::Register(Registration::new(
                room,
                LEADER_RECIPIENT,
                &record.program,
                Some(session_id.to_owned()),
                generation,
                "",
            ))
        }
    }
}

/// Outcome of one leader-pane registration attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BindState {
    /// Keep the pane's current generation: nothing registered and nothing pending (no matching
    /// record, a superseded generation, or a program whose session id is simply absent).
    Keep,
    /// The provider session id is not bound yet; keep polling. A Codex leader learns its thread
    /// id only after its first turn, so this is a visible pending state, not a silent skip.
    Pending,
    /// This launch cannot be watched. The pane shows the reason through the normal wake failure
    /// state while the leader continues without the private server.
    Unavailable(String),
    /// The pane is registered at this launch generation (newly or already present).
    Bound(u64),
}

/// The exact provider session id `record` is bound to: its recorded `session`, or for Codex —
/// whose record never learns the id of a new session — the thread id found in this launch's
/// rollout (`wake_codex::find_thread` under the leader's sessions folder, matched by the
/// leader's working directory and a start not before the launch, and not one of the room's jobs).
/// `None` for a session picked in Codex's own list: its rollout is older than this launch, so a
/// newer one is some other session.
fn bound_session_id(record: &leaders::Record) -> Option<String> {
    if let Some(session) = record
        .session
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        return Some(session.to_owned());
    }
    if record.program != "codex" || record.picked {
        return None;
    }
    let home = wake_codex::codex_home(record).ok()?;
    let sessions = wake_codex::sessions_dir(home.as_deref())?;
    wake_codex::find_thread(&sessions, &record.workspace, record.started, || {
        jobs::session_ids(&record.room)
    })
}

/// Returns the live leader record belonging to a terminal whose session owns `own_pids`.
pub fn match_pane_record<'a>(
    running: &'a [leaders::Found],
    own_pids: &BTreeSet<u32>,
) -> Option<&'a leaders::Record> {
    if own_pids.is_empty() {
        return None;
    }
    running
        .iter()
        .rev()
        .find(|found| {
            found.liveness != Liveness::Gone
                && (own_pids.contains(&found.record.pid)
                    || own_pids.contains(&found.record.wrapper))
        })
        .map(|found| &found.record)
}

/// Launch generations of active registrations in `registry` that have no matching live leader
/// in `running` (same program and exact session id; a Codex record matches through the thread
/// id bound from its rollout, resolved once per record).
pub fn dead_generations(registry: &Registry, running: &[leaders::Found]) -> Vec<u64> {
    let sessions: Vec<Option<String>> = running
        .iter()
        .map(|found| bound_session_id(&found.record))
        .collect();
    let mut dead = BTreeSet::new();
    for entry in registry.entries() {
        if entry.revoked {
            continue;
        }
        let alive = entry
            .registration
            .session_id
            .as_deref()
            .is_some_and(|session_id| {
                running.iter().zip(&sessions).any(|(found, session)| {
                    found.liveness != Liveness::Gone
                        && found.record.program == entry.registration.program
                        && session.as_deref() == Some(session_id)
                })
            });
        if !alive {
            dead.insert(entry.registration.generation);
        }
    }
    dead.into_iter().collect()
}

/// Launch generations of active registrations in `registry` matching `record` (same program and
/// exact session id, resolved through [`bound_session_id`] for Codex).
pub fn matching_generations(registry: &Registry, record: &leaders::Record) -> Vec<u64> {
    let Some(session_id) = bound_session_id(record) else {
        return Vec::new();
    };
    let mut matched = BTreeSet::new();
    for entry in registry.entries() {
        if !entry.revoked
            && entry.registration.program == record.program
            && entry.registration.session_id.as_deref() == Some(session_id.as_str())
        {
            matched.insert(entry.registration.generation);
        }
    }
    matched.into_iter().collect()
}

/// Whether `watcher` has an active registration eligible for wake delivery (`WakeClass::Persistent`
/// and not channel-owned) or any open (`Pending`/`Accepted`) delivery records needing watermark
/// reconciliation. Returns `false` before touching disk when nothing can be woken.
pub fn has_watchable_work(watcher: &Watcher) -> bool {
    let active_eligible = watcher.registry().entries().any(|entry| {
        !entry.revoked
            && entry.registration.class == WakeClass::Persistent
            && !wake::is_channel_owned(&entry.registration.program)
    });
    active_eligible || has_open_deliveries(watcher)
}

fn has_open_deliveries(watcher: &Watcher) -> bool {
    watcher.records().values().any(|record| {
        matches!(
            record.state,
            DeliveryState::Pending | DeliveryState::Accepted
        )
    })
}

/// Whether calling `Watcher::tick` can make progress given the already-read mailbox `watermark`.
/// Skipping `tick` when no mail is unread and no delivery is `Pending`/`Accepted` avoids
/// reloading and parsing `wake/registry.json` on idle polls.
pub fn should_run_tick(watcher: &Watcher, watermark: Watermark) -> bool {
    let has_unread = watermark
        .unread
        .is_some_and(|seq| seq > watermark.acknowledged);
    has_unread || has_open_deliveries(watcher)
}

/// Whether `room`'s leader has mail to read and is not waiting for it in `awaitmail` or
/// `roomia mail await`. Mail that only announces a provisional result does not count. Reads the
/// mailbox, so never call it on the UI thread.
pub fn mail_waiting(room: &Path) -> bool {
    leader_mail::gates_calls(room) && !leader_mail::listening(room)
}

/// How far the newest wake of a room's leader got, as its delivery record tells it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliveryStage {
    /// Recorded, with no attempt made yet (held while the leader listens for mail, or while an
    /// older wake is in flight).
    Queued,
    /// Attempted, but the client has not confirmed it.
    Requested,
    /// The client accepted the notice.
    Confirmed,
    /// The leader read the mail.
    Consumed,
    /// Given up on.
    Failed,
}

fn delivery_stage(record: &DeliveryRecord) -> DeliveryStage {
    match record.state {
        DeliveryState::Pending if record.attempts == 0 => DeliveryStage::Queued,
        DeliveryState::Pending => DeliveryStage::Requested,
        DeliveryState::Accepted => DeliveryStage::Confirmed,
        DeliveryState::Consumed => DeliveryStage::Consumed,
        DeliveryState::Failed => DeliveryStage::Failed,
    }
}

/// Owns one `wake::Watcher` per room that has a live leader pane.
pub struct WakeHost {
    watchers: HashMap<PathBuf, Watcher>,
    /// Why the last wake of a room was given up on, while its mail is unread.
    failures: HashMap<PathBuf, String>,
    /// Transport set used by `tick_room`; tests swap in [`EmptyTransports`].
    transports: Box<dyn Transports + Send>,
    opencode: OpenCodeServers,
}

impl Default for WakeHost {
    fn default() -> Self {
        let opencode = OpenCodeServers::default();
        Self {
            watchers: HashMap::new(),
            failures: HashMap::new(),
            transports: Box::new(AppTransports {
                codex: CodexTransport::default(),
                opencode: AppOpenCodeTransport(opencode.clone()),
            }),
            opencode,
        }
    }
}

impl WakeHost {
    #[cfg(test)]
    pub fn watcher(&self, room: &Path) -> Option<&Watcher> {
        self.watchers.get(room)
    }

    fn ensure_watcher(&mut self, room: &Path) -> Result<&mut Watcher> {
        if !self.watchers.contains_key(room) {
            let watcher = Watcher::load(room)?;
            self.watchers.insert(room.to_path_buf(), watcher);
        }
        Ok(self.watchers.get_mut(room).expect("watcher just inserted"))
    }

    /// Registers `record` for `room` once its exact provider session id is known: recorded on
    /// the record, or bound for Codex from this launch's rollout. Returns [`BindState::Pending`]
    /// while a Codex launch has no rollout yet (nothing is registered and nothing is delivered),
    /// and does not load or touch `<room>/wake/` in that case.
    pub fn register_from_record(
        &mut self,
        room: &Path,
        record: &leaders::Record,
        current_generation: Option<u64>,
    ) -> Result<BindState> {
        if record.program == "opencode"
            && let Some(BindState::Unavailable(reason)) = self.opencode.wait_state(room)
        {
            return Ok(BindState::Unavailable(reason));
        }
        let has_session = record
            .session
            .as_deref()
            .map(str::trim)
            .is_some_and(|id| !id.is_empty());
        let bound;
        let record = if has_session {
            record
        } else if record.program == "codex" {
            // A launch already bound keeps its generation without rescanning the sessions
            // folder: the rollout binding never changes for one launch.
            if let Some(generation) = current_generation
                && let Some(watcher) = self.watchers.get_mut(room)
            {
                watcher.reload()?;
                let bound = watcher
                    .registry()
                    .active(LEADER_RECIPIENT)
                    .is_some_and(|active| {
                        active.generation == generation
                            && active.program == record.program
                            && active.session_id.is_some()
                    });
                if bound {
                    return Ok(BindState::Bound(generation));
                }
            }
            let Some(thread) = bound_session_id(record) else {
                return Ok(BindState::Pending);
            };
            bound = leaders::Record {
                session: Some(thread),
                ..record.clone()
            };
            &bound
        } else if record.program == "opencode" && self.opencode.get(room).is_some() {
            return Ok(BindState::Pending);
        } else {
            return Ok(BindState::Keep);
        };
        let opencode = self
            .opencode
            .get(room)
            .filter(|_| record.program == "opencode");
        if record.program == "opencode" && opencode.is_none() {
            return Ok(BindState::Keep);
        }
        let watcher = self.ensure_watcher(room)?;
        watcher.reload()?;
        match decide_registration(room, record, current_generation, watcher.registry()) {
            RegisterAction::WaitForSession | RegisterAction::Superseded => Ok(BindState::Keep),
            RegisterAction::AlreadyRegistered { generation } => Ok(BindState::Bound(generation)),
            RegisterAction::Register(mut registration) => {
                if registration.program == "codex" {
                    registration.codex_home = wake_codex::codex_home(record)?;
                } else if let Some(server) = opencode {
                    registration.endpoint = server.endpoint;
                }
                let generation = registration.generation;
                match watcher.register(registration) {
                    Ok(()) => Ok(BindState::Bound(generation)),
                    Err(
                        RegistrationError::StaleGeneration { .. }
                        | RegistrationError::RevokedGeneration { .. },
                    ) => Ok(BindState::Keep),
                    Err(error) => Err(error.into()),
                }
            }
        }
    }

    /// Looks up the live `leaders::Record` belonging to `pane_pid` in `room` and registers it.
    /// A Codex record without a session id binds its thread id from this launch's rollout and
    /// reports [`BindState::Pending`] until the first turn creates it.
    pub fn register_for_pane(
        &mut self,
        room: &Path,
        leaders_dir: &Path,
        pane_pid: u32,
        current_generation: Option<u64>,
    ) -> Result<BindState> {
        let own = existing::own_processes(&[pane_pid]);
        let running = leaders::running_for(leaders_dir, room);
        let Some(record) = match_pane_record(&running, &own) else {
            return Ok(self.opencode.wait_state(room).unwrap_or(BindState::Keep));
        };
        self.register_from_record(room, record, current_generation)
    }

    /// Revokes `generation` in `room` without dropping a newer live pane's watcher.
    pub fn revoke(&mut self, room: &Path, generation: u64) -> Result<bool> {
        if let Some(watcher) = self.watchers.get_mut(room) {
            return watcher.revoke(generation);
        }
        let mut watcher = Watcher::load(room)?;
        watcher.revoke(generation)
    }

    /// Revokes `generation` (if assigned) and removes `room`'s cached `Watcher`.
    pub fn revoke_and_remove(&mut self, room: &Path, generation: Option<u64>) -> Result<bool> {
        self.failures.remove(room);
        let existing = self.watchers.remove(room);
        let Some(generation) = generation else {
            return Ok(false);
        };
        match existing {
            Some(mut watcher) => watcher.revoke(generation),
            None => {
                let mut watcher = Watcher::load(room)?;
                watcher.revoke(generation)
            }
        }
    }

    /// Revokes every supplied `(room, generation)` pair and clears all cached watchers.
    pub fn revoke_all(&mut self, rooms: &[(PathBuf, Option<u64>)]) {
        for (room, generation) in rooms {
            if let Err(error) = self.revoke_and_remove(room, *generation) {
                eprintln!("wake revoke {}: {error:#}", room.display());
            }
        }
        self.watchers.clear();
        self.opencode.lock().clear();
    }

    /// Why the last wake of `room`'s leader was given up on, as of the last [`Self::tick_room`].
    /// `None` once the mail is read, newer mail is being tried or the leader ended.
    pub fn failure(&self, room: &Path) -> Option<&str> {
        self.failures.get(room).map(String::as_str)
    }

    /// Stage of the newest wake of `room`'s registered leader session; `None` before its first
    /// wake and without a registration.
    pub fn delivery(&self, room: &Path) -> Option<DeliveryStage> {
        let watcher = self.watchers.get(room)?;
        let active = watcher.registry().active(LEADER_RECIPIENT)?;
        watcher
            .records()
            .values()
            .filter(|record| {
                record.key.recipient == active.recipient
                    && record.key.program == active.program
                    && record.key.session_id == active.session_id
            })
            .max_by_key(|record| record.key.watermark)
            .map(delivery_stage)
    }

    /// Runs one wake tick for `room` with the host's transport set. Returns early before
    /// touching disk when `room` has no watchable registration or open delivery, and skips
    /// `Watcher::tick` when there is no unread mail and no open delivery. Updates
    /// [`Self::failure`].
    pub fn tick_room(&mut self, room: &Path, now: DateTime<Utc>) -> Result<Vec<DeliveryRecord>> {
        let Some(watcher) = self
            .watchers
            .get_mut(room)
            .filter(|watcher| has_watchable_work(watcher))
        else {
            self.failures.remove(room);
            return Ok(Vec::new());
        };
        // Seen on every poll, also without unread mail: a listener ends as the mail arrives.
        watcher.held_by_listener(now);
        let watermark = leader_mail::watermark(room)?;
        let attempted = if should_run_tick(watcher, watermark) {
            watcher.tick(now, watermark, self.transports.as_ref())?
        } else {
            Vec::new()
        };
        match watcher.failure(watermark) {
            Some(failed) => {
                let reason = failed.last_error.clone().unwrap_or_default();
                self.failures.insert(room.to_path_buf(), reason);
            }
            None => {
                self.failures.remove(room);
            }
        }
        Ok(attempted)
    }

    /// Ticks each room in `rooms`, returning any per-room errors without stopping the others.
    pub fn tick_rooms(
        &mut self,
        rooms: &[PathBuf],
        now: DateTime<Utc>,
    ) -> Vec<(PathBuf, anyhow::Error)> {
        let mut errors = Vec::new();
        let started = Instant::now();
        for room in rooms {
            // A slow delivery in one room must not date the next room's attempt too early.
            let now = now + started.elapsed();
            if let Err(error) = self.tick_room(room, now) {
                errors.push((room.clone(), error));
            }
        }
        errors
    }

    /// Reconciles persisted registrations in `room` against `leaders::running_for`, revoking any
    /// dead registrations. Skips rooms with no persisted `wake/registry.json`.
    pub fn reconcile_room(&mut self, room: &Path, leaders_dir: &Path) -> Result<Vec<u64>> {
        if !self.watchers.contains_key(room) && !wake::registry_path(room).is_file() {
            return Ok(Vec::new());
        }
        if let Some(watcher) = self.watchers.get_mut(room) {
            watcher.reload()?;
            return reconcile_watcher(watcher, leaders_dir);
        }
        let mut watcher = Watcher::load(room)?;
        reconcile_watcher(&mut watcher, leaders_dir)
    }

    /// Reconciles every unique room in `rooms`, logging errors to stderr.
    pub fn reconcile_rooms(&mut self, rooms: &[PathBuf], leaders_dir: &Path) {
        let unique: BTreeSet<&Path> = rooms.iter().map(PathBuf::as_path).collect();
        for room in unique {
            if let Err(error) = self.reconcile_room(room, leaders_dir) {
                eprintln!("wake reconcile {}: {error:#}", room.display());
            }
        }
    }
}

fn reconcile_watcher(watcher: &mut Watcher, leaders_dir: &Path) -> Result<Vec<u64>> {
    if !watcher.registry().entries().any(|entry| !entry.revoked) {
        return Ok(Vec::new());
    }
    let running = leaders::running_for(leaders_dir, watcher.room());
    let dead = dead_generations(watcher.registry(), &running);
    for generation in &dead {
        watcher.revoke(*generation)?;
    }
    Ok(dead)
}

/// Shared handle to `WakeHost` for background tasks and exit hooks.
#[derive(Clone)]
pub struct WakeHostHandle {
    inner: Arc<Mutex<WakeHost>>,
    opencode: OpenCodeServers,
}

impl Default for WakeHostHandle {
    fn default() -> Self {
        let host = WakeHost::default();
        Self {
            opencode: host.opencode.clone(),
            inner: Arc::new(Mutex::new(host)),
        }
    }
}

impl WakeHostHandle {
    fn with_host<T>(&self, f: impl FnOnce(&mut WakeHost) -> T) -> T {
        let mut host = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        f(&mut host)
    }

    /// Sets the OpenCode server of the leader just started in `room`, or clears it when that
    /// leader ended or another program leads. Never waits for a delivery.
    pub fn set_opencode(&self, room: &Path, server: Option<OpenCodeWake>) {
        self.opencode.set(room, server);
    }

    pub fn register_for_pane(
        &self,
        room: &Path,
        leaders_dir: &Path,
        pane_pid: u32,
        current_generation: Option<u64>,
    ) -> Result<BindState> {
        self.with_host(|host| {
            host.register_for_pane(room, leaders_dir, pane_pid, current_generation)
        })
    }

    pub fn revoke(&self, room: &Path, generation: u64) {
        if let Err(error) = self.with_host(|host| host.revoke(room, generation)) {
            eprintln!("wake revoke {}: {error:#}", room.display());
        }
    }

    pub fn revoke_and_remove(&self, room: &Path, generation: Option<u64>) {
        if let Err(error) = self.with_host(|host| host.revoke_and_remove(room, generation)) {
            eprintln!("wake revoke {}: {error:#}", room.display());
        }
    }

    pub fn revoke_all(&self, rooms: &[(PathBuf, Option<u64>)]) {
        self.with_host(|host| host.revoke_all(rooms));
    }

    pub fn tick_rooms(
        &self,
        rooms: &[PathBuf],
        now: DateTime<Utc>,
    ) -> Vec<(PathBuf, anyhow::Error)> {
        self.with_host(|host| host.tick_rooms(rooms, now))
    }

    /// [`WakeHost::failure`] of each room in `rooms` that has one.
    pub fn failures(&self, rooms: &[PathBuf]) -> HashMap<PathBuf, String> {
        self.with_host(|host| {
            rooms
                .iter()
                .filter_map(|room| Some((room.clone(), host.failure(room)?.to_owned())))
                .collect()
        })
    }

    /// [`WakeHost::delivery`] of each room in `rooms` that has one.
    pub fn deliveries(&self, rooms: &[PathBuf]) -> HashMap<PathBuf, DeliveryStage> {
        self.with_host(|host| {
            rooms
                .iter()
                .filter_map(|room| Some((room.clone(), host.delivery(room)?)))
                .collect()
        })
    }

    pub fn reconcile_rooms(&self, rooms: &[PathBuf], leaders_dir: &Path) {
        self.with_host(|host| host.reconcile_rooms(rooms, leaders_dir));
    }
}

/// Revokes any persisted active registration in `room` matching `record`. Used by stateless
/// leader-ending helpers such as `state::leader::end_room_session` and `end_for_switch`.
pub fn revoke_record_on_disk(room: &Path, record: &leaders::Record) {
    if !wake::registry_path(room).is_file() {
        return;
    }
    let result = Registry::load(room).and_then(|mut registry| {
        for generation in matching_generations(&registry, record) {
            registry.revoke(generation)?;
        }
        Ok(())
    });
    if let Err(error) = result {
        eprintln!("wake revoke {}: {error:#}", room.display());
    }
}

/// Reconciles `room`'s persisted wake registry against `leaders::running_for` on disk, revoking
/// any dead registrations. Skips rooms with no persisted `wake/registry.json`.
pub fn reconcile_room_on_disk(room: &Path) {
    if !wake::registry_path(room).is_file() {
        return;
    }
    let Ok(leaders_dir) = leaders::directory() else {
        return;
    };
    let result =
        Watcher::load(room).and_then(|mut watcher| reconcile_watcher(&mut watcher, &leaders_dir));
    if let Err(error) = result {
        eprintln!("wake reconcile {}: {error:#}", room.display());
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use roomia_core::mailbox::Envelope;

    use super::*;

    fn sample_time() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 21, 18, 0, 0)
            .single()
            .expect("valid timestamp")
    }

    fn sample_record(
        room: &Path,
        program: &str,
        pid: u32,
        wrapper: u32,
        session: Option<&str>,
    ) -> leaders::Record {
        leaders::Record {
            room: room.to_path_buf(),
            account: program.to_owned(),
            program: program.to_owned(),
            pid,
            birth: Some(12345),
            wrapper,
            run: format!("run-{pid}"),
            session: session.map(str::to_owned),
            transcript: None,
            workspace: room.to_path_buf(),
            started: sample_time(),
            resumed: None,
            fork: false,
            picked: false,
            room_id: None,
        }
    }

    fn found(record: leaders::Record, liveness: Liveness) -> leaders::Found {
        leaders::Found {
            path: PathBuf::from("/tmp/fake.json"),
            record,
            liveness,
        }
    }

    #[test]
    fn decide_registration_waits_without_exact_session_and_uses_next_generation() {
        let room = Path::new("/rooms/alpha");
        let mut registry = Registry::in_memory(room);

        // No session id (or blank): never register and never guess.
        let none = sample_record(room, "codex", 10, 9, None);
        assert_eq!(
            decide_registration(room, &none, None, &registry),
            RegisterAction::WaitForSession
        );
        let blank = sample_record(room, "codex", 10, 9, Some("   "));
        assert_eq!(
            decide_registration(room, &blank, None, &registry),
            RegisterAction::WaitForSession
        );

        // First registration starts at generation 1 with empty endpoint and derived class.
        let with_session = sample_record(room, "codex", 10, 9, Some("thread-1"));
        let expected = Registration::new(
            room,
            LEADER_RECIPIENT,
            "codex",
            Some("thread-1".to_owned()),
            1,
            "",
        );
        assert_eq!(
            decide_registration(room, &with_session, None, &registry),
            RegisterAction::Register(expected.clone())
        );
        registry.register(expected).unwrap();

        // Same generation, program and session id: no rewrite needed.
        assert_eq!(
            decide_registration(room, &with_session, Some(1), &registry),
            RegisterAction::AlreadyRegistered { generation: 1 }
        );

        // Exact session id changed on the same live pane (e.g. /clear or /resume): updates in
        // place at the same generation.
        let updated = sample_record(room, "codex", 10, 9, Some("thread-2"));
        assert_eq!(
            decide_registration(room, &updated, Some(1), &registry),
            RegisterAction::Register(Registration::new(
                room,
                LEADER_RECIPIENT,
                "codex",
                Some("thread-2".to_owned()),
                1,
                "",
            ))
        );

        // Revoking generation 1 marks that pane superseded; a fresh launch gets generation 2.
        registry.revoke(1).unwrap();
        assert_eq!(
            decide_registration(room, &with_session, Some(1), &registry),
            RegisterAction::Superseded
        );
        assert_eq!(
            decide_registration(room, &with_session, None, &registry),
            RegisterAction::Register(Registration::new(
                room,
                LEADER_RECIPIENT,
                "codex",
                Some("thread-1".to_owned()),
                2,
                "",
            ))
        );
    }

    #[test]
    fn dead_generations_keeps_live_matching_sessions_and_revokes_dead_or_mismatched_ones() {
        let room = Path::new("/rooms/beta");
        let mut registry = Registry::in_memory(room);

        // Empty registry has nothing to revoke.
        assert!(dead_generations(&registry, &[]).is_empty());

        // Active registration with no live leaders is dead.
        registry
            .register(Registration::new(
                room,
                LEADER_RECIPIENT,
                "codex",
                Some("sess-a".to_owned()),
                3,
                "",
            ))
            .unwrap();
        assert_eq!(dead_generations(&registry, &[]), vec![3]);

        // A live leader with a different session id or different program does not keep it alive.
        let wrong_session = found(
            sample_record(room, "codex", 20, 19, Some("sess-b")),
            Liveness::Running,
        );
        let wrong_program = found(
            sample_record(room, "opencode", 21, 19, Some("sess-a")),
            Liveness::Running,
        );
        let gone_match = found(
            sample_record(room, "codex", 22, 19, Some("sess-a")),
            Liveness::Gone,
        );
        assert_eq!(
            dead_generations(&registry, &[wrong_session, wrong_program, gone_match]),
            vec![3]
        );

        // Exact matching live leader (Running or Unverified) keeps generation 3 alive.
        let live_match = found(
            sample_record(room, "codex", 23, 19, Some("sess-a")),
            Liveness::Running,
        );
        assert!(dead_generations(&registry, &[live_match]).is_empty());
        let unverified_match = found(
            sample_record(room, "codex", 24, 19, Some("sess-a")),
            Liveness::Unverified("no proc".into()),
        );
        assert!(dead_generations(&registry, &[unverified_match]).is_empty());

        // Already-revoked entry is not reported again.
        registry.revoke(3).unwrap();
        assert!(dead_generations(&registry, &[]).is_empty());

        // A persisted registration with session_id: None cannot match any session and is revoked.
        registry
            .register(Registration::new(
                room,
                LEADER_RECIPIENT,
                "codex",
                None,
                4,
                "",
            ))
            .unwrap();
        let no_session_leader = found(
            sample_record(room, "codex", 25, 19, None),
            Liveness::Running,
        );
        assert_eq!(dead_generations(&registry, &[no_session_leader]), vec![4]);
    }

    #[test]
    fn match_pane_record_matches_own_pid_or_wrapper_and_skips_gone_records() {
        let room = Path::new("/rooms/gamma");
        let unrelated = found(
            sample_record(room, "claude", 100, 99, Some("s-other")),
            Liveness::Running,
        );
        let gone = found(
            sample_record(room, "codex", 201, 200, Some("s-gone")),
            Liveness::Gone,
        );
        let by_wrapper = found(
            sample_record(room, "codex", 305, 200, Some("s-live")),
            Liveness::Running,
        );
        let own = BTreeSet::from([200, 201]);

        let running = [unrelated, gone, by_wrapper];
        let matched = match_pane_record(&running, &own).unwrap();
        assert_eq!(matched.session.as_deref(), Some("s-live"));
        assert!(match_pane_record(&[], &own).is_none());
        assert!(match_pane_record(&[], &BTreeSet::new()).is_none());
    }

    #[test]
    fn matching_generations_only_selects_active_entries_for_that_exact_record() {
        let room = Path::new("/rooms/delta");
        let mut registry = Registry::in_memory(room);
        registry
            .register(Registration::new(
                room,
                LEADER_RECIPIENT,
                "opencode",
                Some("ses_123".to_owned()),
                7,
                "",
            ))
            .unwrap();

        let exact = sample_record(room, "opencode", 50, 49, Some("ses_123"));
        let different = sample_record(room, "opencode", 51, 49, Some("ses_999"));
        let missing = sample_record(room, "opencode", 52, 49, None);
        assert_eq!(matching_generations(&registry, &exact), vec![7]);
        assert!(matching_generations(&registry, &different).is_empty());
        assert!(matching_generations(&registry, &missing).is_empty());

        registry.revoke(7).unwrap();
        assert!(matching_generations(&registry, &exact).is_empty());
    }

    #[test]
    fn mail_waits_until_it_is_read() -> Result<()> {
        let room = tempfile::tempdir()?;
        assert!(!mail_waiting(room.path()));
        leader_mail::open(room.path())?.deliver(Envelope::new("1 job finished"))?;
        assert!(mail_waiting(room.path()));
        leader_mail::read_text(room.path())?;
        assert!(!mail_waiting(room.path()));
        Ok(())
    }

    #[test]
    fn mail_waiting_is_false_while_a_waiter_holds_the_listener_lock() -> Result<()> {
        use roomia_platform::fs::FileLock as _;
        use std::fs::OpenOptions;

        let room = tempfile::tempdir()?;
        leader_mail::open(room.path())?.deliver(Envelope::new("1 job finished"))?;
        assert!(mail_waiting(room.path()));

        // A `roomia mail await` or awaitmail waiter holds listening.lock; the idle notice and
        // the wake stay quiet even though the mail is still unread.
        let lock = OpenOptions::new()
            .create(true)
            .write(true)
            .open(leader_mail::dir(room.path()).join("listening.lock"))?;
        lock.lock_file()?;
        assert!(!mail_waiting(room.path()));
        lock.unlock_file()?;
        assert!(mail_waiting(room.path()));
        Ok(())
    }

    #[test]
    fn tick_runs_only_with_unread_mail_or_an_open_delivery() -> Result<()> {
        struct Busy;
        impl Transport for Busy {
            fn deliver(
                &self,
                _: &Registration,
                _: &str,
                _: &str,
            ) -> std::result::Result<wake::Accepted, wake::Error> {
                Err(wake::Error::Transient("try later".to_owned()))
            }
        }

        let room = tempfile::tempdir()?;
        let mut watcher = Watcher::in_memory(room.path());
        let watermark = |unread: Option<u64>, acknowledged: u64| Watermark {
            unread,
            acknowledged,
        };

        assert!(!should_run_tick(&watcher, watermark(None, 0)));
        assert!(should_run_tick(&watcher, watermark(Some(1), 0)));

        watcher.register(Registration::new(
            room.path(),
            LEADER_RECIPIENT,
            "codex",
            Some("thread-1".to_owned()),
            1,
            "endpoint",
        ))?;
        let attempted = watcher.tick(sample_time(), watermark(Some(1), 0), &Busy)?;
        assert_eq!(attempted.len(), 1);

        // The transient failure keeps the delivery open: ticks continue after the mail is read.
        assert!(should_run_tick(&watcher, watermark(None, 1)));
        Ok(())
    }

    #[test]
    fn host_registers_skips_idle_ticks_revokes_and_reconciles_on_disk() -> Result<()> {
        let room = tempfile::tempdir()?;
        let leaders_dir = tempfile::tempdir()?;
        let mut host = WakeHost {
            transports: Box::new(EmptyTransports),
            ..WakeHost::default()
        };

        // Reconciling a room with no wake/registry.json creates nothing on disk.
        assert!(
            host.reconcile_room(room.path(), leaders_dir.path())?
                .is_empty()
        );
        assert!(!wake::dir(room.path()).exists());

        // A record without a session id does not create wake/ or register. A Codex record
        // reports Pending (its thread id is still undiscovered); other programs keep waiting.
        let no_session = sample_record(room.path(), "codex", 10, 9, None);
        assert_eq!(
            host.register_from_record(room.path(), &no_session, None)?,
            BindState::Pending
        );
        assert!(!wake::dir(room.path()).exists());
        assert!(host.tick_room(room.path(), sample_time())?.is_empty());
        let other_pending = sample_record(room.path(), "opencode", 10, 9, None);
        assert_eq!(
            host.register_from_record(room.path(), &other_pending, None)?,
            BindState::Keep
        );

        // Claude registers when its record has a session id, yet has_watchable_work is false so
        // idle ticks do not touch mail/leader/ or create delivery records.
        let claude = sample_record(room.path(), "claude", 11, 9, Some("cl-1"));
        assert_eq!(
            host.register_from_record(room.path(), &claude, None)?,
            BindState::Bound(1)
        );
        assert!(!has_watchable_work(host.watcher(room.path()).unwrap()));
        assert!(host.tick_room(room.path(), sample_time())?.is_empty());
        assert!(!leader_mail::dir(room.path()).exists());

        // Revoking generation 1 drops the watcher and persists revocation; the next registration
        // advances to generation 2.
        assert!(host.revoke_and_remove(room.path(), Some(1))?);
        assert!(host.watcher(room.path()).is_none());

        let codex = sample_record(room.path(), "codex", 12, 9, Some("cx-1"));
        assert_eq!(
            host.register_from_record(room.path(), &codex, None)?,
            BindState::Bound(2)
        );
        assert!(has_watchable_work(host.watcher(room.path()).unwrap()));

        // Without unread mail, tick_room skips Watcher::tick and leaves deliveries.json absent.
        assert!(host.tick_room(room.path(), sample_time())?.is_empty());
        assert!(!wake::records_path(room.path()).exists());

        // With unread mail, tick_room runs Watcher::tick with the host's transports (here
        // EmptyTransports, so no client process is started) and records the attempt.
        leader_mail::open(room.path())?.deliver(Envelope::new("1 job finished"))?;
        let attempted = host.tick_room(room.path(), sample_time())?;
        assert_eq!(attempted.len(), 1);
        assert!(wake::records_path(room.path()).is_file());

        // The wake was given up on: the reason stays reported on idle polls until the leader
        // reads the mail.
        for _ in 0..2 {
            assert!(host.tick_room(room.path(), sample_time())?.is_empty());
            let reason = host.failure(room.path()).expect("the failure is reported");
            assert!(reason.contains("no wake transport"), "{reason}");
        }
        leader_mail::read_text(room.path())?;
        assert!(host.tick_room(room.path(), sample_time())?.is_empty());
        assert_eq!(host.failure(room.path()), None);

        // Simulating app restart: a fresh host reconciles persisted generation 2 against an empty
        // leaders directory and revokes it.
        let mut restarted = WakeHost::default();
        assert_eq!(
            restarted.reconcile_room(room.path(), leaders_dir.path())?,
            vec![2]
        );
        let persisted = Registry::load(room.path())?;
        assert!(persisted.active(LEADER_RECIPIENT).is_none());
        assert_eq!(persisted.highest_generation(), Some(2));
        Ok(())
    }

    #[test]
    fn delivery_stage_follows_the_newest_record_of_the_registered_session() -> Result<()> {
        struct Accepting;
        impl Transport for Accepting {
            fn deliver(
                &self,
                _: &Registration,
                _: &str,
                _: &str,
            ) -> std::result::Result<wake::Accepted, wake::Error> {
                Ok(wake::Accepted)
            }
        }

        let room = tempfile::tempdir()?;
        let mut host = WakeHost {
            transports: Box::new(Accepting),
            ..WakeHost::default()
        };
        assert_eq!(host.delivery(room.path()), None);
        let codex = sample_record(room.path(), "codex", 12, 9, Some("cx-1"));
        host.register_from_record(room.path(), &codex, None)?;
        assert_eq!(host.delivery(room.path()), None);

        leader_mail::open(room.path())?.deliver(Envelope::new("1 job finished"))?;
        host.tick_room(room.path(), sample_time())?;
        assert_eq!(host.delivery(room.path()), Some(DeliveryStage::Confirmed));

        leader_mail::read_text(room.path())?;
        host.tick_room(room.path(), sample_time())?;
        assert_eq!(host.delivery(room.path()), Some(DeliveryStage::Consumed));

        // Another session of the same pane has had no wake of its own.
        let other = sample_record(room.path(), "codex", 12, 9, Some("cx-2"));
        host.register_from_record(room.path(), &other, Some(1))?;
        assert_eq!(host.delivery(room.path()), None);
        Ok(())
    }

    #[test]
    fn delivery_stage_tells_a_queued_wake_from_a_requested_one() {
        let registration = Registration::new("/rooms/e", LEADER_RECIPIENT, "codex", None, 1, "");
        let key = wake::DeliveryKey::for_registration(&registration, 1);
        let mut record = DeliveryRecord::new_pending(key);
        assert_eq!(delivery_stage(&record), DeliveryStage::Queued);
        record.attempts = 1;
        assert_eq!(delivery_stage(&record), DeliveryStage::Requested);
        record.state = DeliveryState::Failed;
        assert_eq!(delivery_stage(&record), DeliveryStage::Failed);
    }

    #[test]
    fn opencode_binds_only_the_app_launch_target_and_never_persists_its_password() -> Result<()> {
        let room = tempfile::tempdir()?;
        let status = room.path().join("private-status");
        let password = "only-in-memory-password";
        let endpoint = "http://127.0.0.1:43123";
        let mut host = WakeHost {
            transports: Box::new(EmptyTransports),
            ..WakeHost::default()
        };
        let server = OpenCodeWake {
            endpoint: endpoint.into(),
            password: password.into(),
            status: status.clone(),
        };
        host.opencode.set(room.path(), Some(server.clone()));

        let pending = sample_record(room.path(), "opencode", 20, 19, None);
        assert_eq!(
            host.register_from_record(room.path(), &pending, None)?,
            BindState::Pending
        );
        assert!(!wake::dir(room.path()).exists());

        let bound = sample_record(room.path(), "opencode", 20, 19, Some("ses_this_launch"));
        assert_eq!(
            host.register_from_record(room.path(), &bound, None)?,
            BindState::Bound(1)
        );
        let registration = host
            .watcher(room.path())
            .and_then(|watcher| watcher.registry().active(LEADER_RECIPIENT))
            .expect("active registration");
        assert_eq!(registration.session_id.as_deref(), Some("ses_this_launch"));
        assert_eq!(registration.endpoint, endpoint);
        let persisted = std::fs::read_to_string(wake::registry_path(room.path()))?;
        assert!(!persisted.contains(password));

        // A registration of another launch never gets this launch's password.
        let transport = AppOpenCodeTransport(host.opencode.clone());
        let mut other = registration.clone();
        other.endpoint = "http://127.0.0.1:1".into();
        assert!(matches!(
            transport.deliver(&other, "d", "text"),
            Err(wake::Error::Permanent(_))
        ));

        // The former leader's revocation may run after the next launch, whose server stays.
        host.revoke_and_remove(room.path(), Some(1))?;
        assert!(host.opencode.get(room.path()).is_some());
        host.revoke_all(&[]);
        assert!(host.opencode.get(room.path()).is_none());

        let mut failed = WakeHost::default();
        failed.opencode.set(room.path(), Some(server));
        std::fs::write(&status, "OpenCode wake unavailable: server stopped")?;
        assert_eq!(
            failed.register_from_record(room.path(), &pending, None)?,
            BindState::Unavailable("OpenCode wake unavailable: server stopped".into())
        );
        Ok(())
    }

    #[test]
    fn codex_leader_stays_pending_until_its_rollout_binds_the_thread() -> Result<()> {
        // Core reads `ROOMIA_PRIMARY_CODEX_DIR` from the process environment, so the body runs
        // in a child of this test binary: tests running in parallel never see the variable.
        const CHILD: &str = "ROOMIA_WAKE_CODEX_TEST";
        const HOME: &str = "ROOMIA_PRIMARY_CODEX_DIR";
        if std::env::var_os(CHILD).is_none() {
            let codex_home = tempfile::tempdir()?;
            let output = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "state::wake::tests::codex_leader_stays_pending_until_its_rollout_binds_the_thread",
                    "--nocapture",
                ])
                .env_clear()
                .env("HOME", codex_home.path())
                .env(CHILD, "1")
                .env(HOME, codex_home.path())
                .output()?;
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return Ok(());
        }
        let room = tempfile::tempdir()?;
        // The built-in codex account's sessions folder, pointed at the fake home.
        let codex_home = PathBuf::from(std::env::var_os(HOME).expect("set by the parent test"));
        let sessions = codex_home.join("sessions");

        let mut host = WakeHost {
            transports: Box::new(EmptyTransports),
            ..WakeHost::default()
        };
        let mut record = sample_record(room.path(), "codex", 10, 9, None);
        record.started = Utc::now() - chrono::Duration::minutes(10);

        let write_rollout = |id: &str, cwd: &Path, started: DateTime<Utc>, source: &str| {
            let dir = sessions.join("2026/12/21");
            std::fs::create_dir_all(&dir)?;
            std::fs::write(
                dir.join(format!(
                    "rollout-{}-{id}.jsonl",
                    started.format("%Y-%m-%dT%H-%M-%S")
                )),
                format!(
                    "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\",\"timestamp\":\"{}\",\"cwd\":{},\"source\":\"{source}\"}}}}\n",
                    started.to_rfc3339(),
                    serde_json::Value::from(cwd.to_string_lossy())
                ),
            )?;
            Ok::<(), anyhow::Error>(())
        };

        // Rollouts that cannot be this launch: another working directory, and one started
        // before the launch. Neither can a job in the leader's folder, marked by Codex or known
        // from its record. The pane stays pending and wake/ is never touched.
        write_rollout(
            "other-cwd",
            &room.path().join("elsewhere"),
            Utc::now(),
            "cli",
        )?;
        write_rollout(
            "too-early",
            room.path(),
            record.started - chrono::Duration::hours(1),
            "cli",
        )?;
        write_rollout("exec-job", room.path(), Utc::now(), "exec")?;
        write_rollout("recorded-job", room.path(), Utc::now(), "cli")?;
        std::fs::create_dir_all(room.path().join("jobs"))?;
        std::fs::write(
            room.path().join("jobs/j1.json"),
            r#"{"id":"j1","session":"recorded-job"}"#,
        )?;
        assert_eq!(
            host.register_from_record(room.path(), &record, None)?,
            BindState::Pending
        );
        assert!(!wake::dir(room.path()).exists());
        assert_eq!(
            host.register_from_record(room.path(), &record, None)?,
            BindState::Pending
        );

        // The first turn's rollout binds this launch's thread id, matched by working directory
        // and start time — not merely the newest rollout.
        write_rollout(
            "11111111-2222-3333-4444-555555555555",
            room.path(),
            Utc::now(),
            "cli",
        )?;
        // A leader resumed from Codex's own list runs an older thread, not this one.
        let picked = leaders::Record {
            picked: true,
            ..record.clone()
        };
        assert_eq!(
            host.register_from_record(room.path(), &picked, None)?,
            BindState::Pending
        );
        assert_eq!(
            host.register_from_record(room.path(), &record, None)?,
            BindState::Bound(1)
        );
        let watcher = host.watcher(room.path()).expect("watcher registered");
        let active = watcher.registry().active(LEADER_RECIPIENT).unwrap();
        assert_eq!(
            active.session_id.as_deref(),
            Some("11111111-2222-3333-4444-555555555555")
        );
        // Deliveries run in the main login's moved folder, where that thread exists.
        assert_eq!(active.codex_home.as_deref(), Some(codex_home.as_path()));

        // The record still has no session id, yet generation matching and liveness resolve
        // through the bound thread id: the live leader keeps its registration and the end
        // paths can revoke it.
        assert_eq!(matching_generations(watcher.registry(), &record), vec![1]);
        let live = found(record.clone(), Liveness::Running);
        assert!(dead_generations(watcher.registry(), &[live]).is_empty());
        assert_eq!(
            host.register_from_record(room.path(), &record, Some(1))?,
            BindState::Bound(1)
        );
        Ok(())
    }
}
