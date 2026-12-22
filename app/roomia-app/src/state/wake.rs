//! In-app host for `roomia_core::wake::Watcher`. No GPUI types.
//!
//! Owns one `Watcher` per room that has a live leader pane in this window, loads persisted state
//! with `Watcher::load`, registers a leader only once its `leaders::Record` carries an exact
//! provider session id (using `Registry::highest_generation + 1` as the monotonic launch
//! generation and an empty endpoint in slice A), revokes by generation on every exit/close path,
//! ticks with `EmptyTransports` (no client process started), and reconciles persisted
//! registrations against `leaders::running_for` on app start.

use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use anyhow::Result;
use chrono::{DateTime, Utc};
use roomia_core::{
    leader_mail,
    leaders::{self, Liveness, WakeClass},
    mailbox::Watermark,
    wake::{
        self, DeliveryRecord, DeliveryState, LEADER_RECIPIENT, Registration, RegistrationError,
        Registry, Transport, Transports, Watcher,
    },
};

use super::existing;

/// Empty wake transport table for slice A: no client adapter is wired yet, so `Watcher::tick`
/// never starts a client process.
#[derive(Clone, Copy, Debug, Default)]
pub struct EmptyTransports;

impl Transports for EmptyTransports {
    fn transport_for(&self, _program: &str) -> Option<&dyn Transport> {
        None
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
/// in `running` (same program and exact session id).
pub fn dead_generations(registry: &Registry, running: &[leaders::Found]) -> Vec<u64> {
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
                running.iter().any(|found| {
                    found.liveness != Liveness::Gone
                        && found.record.program == entry.registration.program
                        && found.record.session.as_deref() == Some(session_id)
                })
            });
        if !alive {
            dead.insert(entry.registration.generation);
        }
    }
    dead.into_iter().collect()
}

/// Launch generations of active registrations in `registry` matching `record` (same program and
/// exact session id).
pub fn matching_generations(registry: &Registry, record: &leaders::Record) -> Vec<u64> {
    let Some(session_id) = record
        .session
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    else {
        return Vec::new();
    };
    let mut matched = BTreeSet::new();
    for entry in registry.entries() {
        if !entry.revoked
            && entry.registration.program == record.program
            && entry.registration.session_id.as_deref() == Some(session_id)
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

/// Owns one `wake::Watcher` per room that has a live leader pane.
#[derive(Default)]
pub struct WakeHost {
    watchers: HashMap<PathBuf, Watcher>,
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

    /// Registers `record` for `room` once `record.session` carries an exact provider session id.
    /// Does not load or touch `<room>/wake/` while `record.session` is absent.
    pub fn register_from_record(
        &mut self,
        room: &Path,
        record: &leaders::Record,
        current_generation: Option<u64>,
    ) -> Result<Option<u64>> {
        if record
            .session
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty)
        {
            return Ok(current_generation);
        }
        let watcher = self.ensure_watcher(room)?;
        watcher.reload()?;
        match decide_registration(room, record, current_generation, watcher.registry()) {
            RegisterAction::WaitForSession | RegisterAction::Superseded => Ok(current_generation),
            RegisterAction::AlreadyRegistered { generation } => Ok(Some(generation)),
            RegisterAction::Register(registration) => {
                let generation = registration.generation;
                match watcher.register(registration) {
                    Ok(()) => Ok(Some(generation)),
                    Err(
                        RegistrationError::StaleGeneration { .. }
                        | RegistrationError::RevokedGeneration { .. },
                    ) => Ok(current_generation),
                    Err(error) => Err(error.into()),
                }
            }
        }
    }

    /// Looks up the live `leaders::Record` belonging to `pane_pid` in `room` and registers it if
    /// its exact provider session id is present.
    pub fn register_for_pane(
        &mut self,
        room: &Path,
        leaders_dir: &Path,
        pane_pid: u32,
        current_generation: Option<u64>,
    ) -> Result<Option<u64>> {
        let own = existing::own_processes(&[pane_pid]);
        let running = leaders::running_for(leaders_dir, room);
        let Some(record) = match_pane_record(&running, &own) else {
            return Ok(current_generation);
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
    }

    /// Runs one wake tick for `room` using `EmptyTransports`. Returns early before touching disk
    /// when `room` has no watchable registration or open delivery, and skips `Watcher::tick`
    /// when there is no unread mail and no open delivery.
    pub fn tick_room(&mut self, room: &Path, now: DateTime<Utc>) -> Result<Vec<DeliveryRecord>> {
        let Some(watcher) = self.watchers.get_mut(room) else {
            return Ok(Vec::new());
        };
        if !has_watchable_work(watcher) {
            return Ok(Vec::new());
        }
        let watermark = leader_mail::watermark(room)?;
        if !should_run_tick(watcher, watermark) {
            return Ok(Vec::new());
        }
        watcher.tick(now, watermark, &EmptyTransports)
    }

    /// Ticks each room in `rooms`, returning any per-room errors without stopping the others.
    pub fn tick_rooms(
        &mut self,
        rooms: &[PathBuf],
        now: DateTime<Utc>,
    ) -> Vec<(PathBuf, anyhow::Error)> {
        let mut errors = Vec::new();
        for room in rooms {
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
#[derive(Clone, Default)]
pub struct WakeHostHandle {
    inner: Arc<Mutex<WakeHost>>,
}

impl WakeHostHandle {
    fn with_host<T>(&self, f: impl FnOnce(&mut WakeHost) -> T) -> T {
        let mut host = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        f(&mut host)
    }

    pub fn register_for_pane(
        &self,
        room: &Path,
        leaders_dir: &Path,
        pane_pid: u32,
        current_generation: Option<u64>,
    ) -> Result<Option<u64>> {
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
    fn host_registers_skips_idle_ticks_revokes_and_reconciles_on_disk() -> Result<()> {
        let room = tempfile::tempdir()?;
        let leaders_dir = tempfile::tempdir()?;
        let mut host = WakeHost::default();

        // Reconciling a room with no wake/registry.json creates nothing on disk.
        assert!(
            host.reconcile_room(room.path(), leaders_dir.path())?
                .is_empty()
        );
        assert!(!wake::dir(room.path()).exists());

        // A record without a session id does not create wake/ or register.
        let no_session = sample_record(room.path(), "codex", 10, 9, None);
        assert_eq!(
            host.register_from_record(room.path(), &no_session, None)?,
            None
        );
        assert!(!wake::dir(room.path()).exists());
        assert!(host.tick_room(room.path(), sample_time())?.is_empty());

        // Claude registers when its record has a session id, yet has_watchable_work is false so
        // idle ticks do not touch mail/leader/ or create delivery records.
        let claude = sample_record(room.path(), "claude", 11, 9, Some("cl-1"));
        assert_eq!(
            host.register_from_record(room.path(), &claude, None)?,
            Some(1)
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
            Some(2)
        );
        assert!(has_watchable_work(host.watcher(room.path()).unwrap()));

        // Without unread mail, tick_room skips Watcher::tick and leaves deliveries.json absent.
        assert!(host.tick_room(room.path(), sample_time())?.is_empty());
        assert!(!wake::records_path(room.path()).exists());

        // With unread mail, tick_room runs Watcher::tick with EmptyTransports (no client process
        // started) and records the attempt in deliveries.json.
        leader_mail::open(room.path())?.deliver(Envelope::new("1 job finished"))?;
        let attempted = host.tick_room(room.path(), sample_time())?;
        assert_eq!(attempted.len(), 1);
        assert!(wake::records_path(room.path()).is_file());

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
}
