//! The general settings (`settings.json`, read and written through `roomia_core::settings`): the
//! watcher that reloads them, the durations the views and reads take from them, and the room
//! remembered for `startup.room = "last"`.

use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

use roomia_core::settings::{Settings, SettingsFile};

use super::leader::LeadPick;
use crate::watch::FileWatch;

/// `settings.json` and its watcher. Polled from a background task.
#[derive(Debug)]
pub struct SettingsSource {
    watch: FileWatch,
}

impl SettingsSource {
    pub fn new(path: Option<PathBuf>) -> Self {
        Self {
            watch: FileWatch::new(path),
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.watch.path()
    }

    /// The file read again when it changed since the last call (always on the first call). An
    /// error names the file and the line or key; the app keeps the settings it had.
    pub fn poll(&mut self) -> Option<Result<SettingsFile, String>> {
        if !self.watch.changed() {
            return None;
        }
        let path = self.watch.path()?;
        Some(SettingsFile::load(path).map_err(|error| format!("{error:#}")))
    }
}

pub fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

/// A poll interval under the hardware level: `base_ms` times `scale` (never below 1), times
/// `UNFOCUSED_FACTOR` while the window is not active. Never shorter than `base_ms`.
/// The approvals poll and the crash heartbeat do not go through this.
/// A window that is not visible polls by [`hidden_interval`] instead.
pub fn effective_interval(base_ms: u64, scale: f64, focused: bool) -> Duration {
    let scale = if scale.is_finite() {
        scale.max(1.0)
    } else {
        1.0
    };
    let factor = if focused { 1.0 } else { UNFOCUSED_FACTOR };
    let value = (base_ms as f64 * scale * factor).round();
    Duration::from_millis((value as u64).max(base_ms))
}

const UNFOCUSED_FACTOR: f64 = 2.0;

/// How many times longer a poll waits while the window is not visible.
pub const HIDDEN_FACTOR: u32 = 10;

/// A poll interval while the window is not visible: [`HIDDEN_FACTOR`] times the focused one.
/// Focus adds nothing: a hidden window is not drawn, so what it last knew of focus is stale.
pub fn hidden_interval(base_ms: u64, scale: f64) -> Duration {
    effective_interval(base_ms, scale, true).saturating_mul(HIDDEN_FACTOR)
}

pub fn secs(value: u64) -> Duration {
    Duration::from_secs(value)
}

/// What a room read takes from the settings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RoomRead {
    pub progress_bytes: usize,
}

impl RoomRead {
    pub fn of(settings: &Settings) -> Self {
        Self {
            progress_bytes: usize::try_from(settings.jobs.progress_bytes).unwrap_or(usize::MAX),
        }
    }
}

impl Default for RoomRead {
    fn default() -> Self {
        Self::of(&Settings::default())
    }
}

/// The room to select at start: `--room` first, then `startup.room`.
pub fn startup_room(flag: Option<PathBuf>, settings: &Settings) -> Option<PathBuf> {
    flag.or_else(|| match settings.startup.room.as_str() {
        "none" => None,
        "last" => last_room(),
        path => Some(PathBuf::from(path)),
    })
}

/// A file of the app's own state, `$XDG_STATE_HOME/roomia/NAME` (default
/// `~/.local/state/roomia`).
fn state_file(name: &str) -> Option<PathBuf> {
    env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")))
        .map(|state| state.join("roomia").join(name))
}

/// Legacy files hold a path, and enrolled rooms also save their ID.
fn last_room_file() -> Option<PathBuf> {
    state_file("app-last-room")
}

/// The last model and effort picked for each Start button: by room folder, then account.
pub type LeadPicks = BTreeMap<PathBuf, BTreeMap<String, LeadPick>>;

const LEAD_PICKS_FILE: &str = "app-lead-picks.json";

/// Empty when nothing was saved or the file cannot be read.
pub fn lead_picks() -> LeadPicks {
    state_file(LEAD_PICKS_FILE)
        .map(|file| read_lead_picks(&file))
        .unwrap_or_default()
}

fn read_lead_picks(file: &Path) -> LeadPicks {
    fs::read_to_string(file)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// Saves one pick, keeping the others. Blocking; run off the UI thread.
pub fn remember_lead_pick(room: &Path, account: &str, pick: &LeadPick) -> Result<(), String> {
    static WRITING: Mutex<()> = Mutex::new(());
    let _writing = WRITING.lock().unwrap_or_else(|error| error.into_inner());
    let file = state_file(LEAD_PICKS_FILE).ok_or("HOME or XDG_STATE_HOME is required")?;
    let mut picks = read_lead_picks(&file);
    picks
        .entry(room.to_owned())
        .or_default()
        .insert(account.to_owned(), pick.clone());
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let text = serde_json::to_string(&picks).map_err(|error| error.to_string())?;
    roomia_core::room::atomic_write(&file, text.as_bytes()).map_err(|error| format!("{error:#}"))
}

fn last_room() -> Option<PathBuf> {
    let (saved, legacy) = stored_last_room()?;
    let paths = roomia_core::registry::RoomPaths::read();
    let location = match saved.id {
        Some(id) => Some(paths.locate(&id).ok()?),
        None if legacy || !saved.room.join("sessions.json").is_file() => {
            paths.saved(&saved.room).ok()?
        }
        None => None,
    };
    Some(location.map_or(saved.room, |location| location.room))
}

#[derive(PartialEq, serde::Serialize, serde::Deserialize)]
struct LastRoom {
    room: PathBuf,
    id: Option<roomia_core::room::RoomId>,
}

fn stored_last_room() -> Option<(LastRoom, bool)> {
    let text = fs::read_to_string(last_room_file()?).ok()?;
    let legacy = || {
        (
            LastRoom {
                room: PathBuf::from(text.trim_end_matches('\n')),
                id: None,
            },
            true,
        )
    };
    let (saved, legacy) = serde_json::from_str::<LastRoom>(&text)
        .map(|saved| (saved, false))
        .unwrap_or_else(|_| legacy());
    saved.room.is_absolute().then_some((saved, legacy))
}

/// Remembers the selected room for `startup.room = "last"`. Blocking; run off the UI thread.
pub fn remember_room(room: &Path) -> Result<(), String> {
    let file = last_room_file().ok_or("HOME or XDG_STATE_HOME is required")?;
    let saved = LastRoom {
        room: room.to_owned(),
        id: roomia_core::registry::RoomPaths::read()
            .current(room)
            .map(|location| location.id),
    };
    if stored_last_room().is_some_and(|(previous, legacy)| !legacy && previous == saved) {
        return Ok(());
    }
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let mut text = serde_json::to_string(&saved).map_err(|error| error.to_string())?;
    text.push('\n');
    roomia_core::room::atomic_write(&file, text.as_bytes()).map_err(|error| format!("{error:#}"))
}

/// Hides or shows a room in the sidebar: adds `key` (its id, or the folder of a room without one)
/// to `sidebar.hidden_rooms` in `settings.json`, or removes it, keeping the file's other keys.
/// Returns the list now saved. Blocking; run off the UI thread.
pub fn set_room_hidden(path: &Path, key: &str, hidden: bool) -> Result<Vec<String>, String> {
    use roomia_core::settings::HIDDEN_ROOMS_KEY;

    let mut file = SettingsFile::load(path).map_err(|error| format!("{error:#}"))?;
    let mut list = file.settings().sidebar.hidden_rooms.clone();
    let present = list.iter().any(|item| item == key);
    match (hidden, present) {
        (true, true) | (false, false) => return Ok(list),
        (true, false) => list.push(key.to_owned()),
        (false, true) => list.retain(|item| item != key),
    }
    if list.is_empty() {
        file.unset(HIDDEN_ROOMS_KEY)
    } else {
        file.set(HIDDEN_ROOMS_KEY, serde_json::json!(list))
    }
    .map_err(|error| error.to_string())?;
    Ok(list)
}

#[cfg(test)]
mod tests {
    #[test]
    fn hiding_a_room_keeps_the_other_settings_and_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(&path, "{\"poll\": {\"room_ms\": 400}}").unwrap();
        assert_eq!(set_room_hidden(&path, "id-a", true).unwrap(), ["id-a"]);
        assert_eq!(
            set_room_hidden(&path, "/w/b", true).unwrap(),
            ["id-a", "/w/b"]
        );
        assert_eq!(
            set_room_hidden(&path, "id-a", true).unwrap(),
            ["id-a", "/w/b"]
        );
        let file = SettingsFile::load(&path).unwrap();
        assert_eq!(file.settings().poll.room_ms, 400);
        assert_eq!(file.settings().sidebar.hidden_rooms, ["id-a", "/w/b"]);
        assert_eq!(set_room_hidden(&path, "id-a", false).unwrap(), ["/w/b"]);
        assert!(set_room_hidden(&path, "/w/b", false).unwrap().is_empty());
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("hidden_rooms"), "{text}");
        assert!(text.contains("room_ms"), "{text}");
    }

    #[test]
    fn effective_interval_scales_and_never_drops_below_base() {
        use super::effective_interval as e;
        assert_eq!(e(1000, 1.0, true).as_millis(), 1000);
        assert_eq!(e(1000, 2.0, true).as_millis(), 2000);
        assert_eq!(e(1000, 0.2, true).as_millis(), 1000);
        assert_eq!(e(1000, f64::NAN, true).as_millis(), 1000);
        assert_eq!(e(1000, 1.5, false).as_millis(), 3000);
        assert!(e(1000, 1.0, false) > e(1000, 1.0, true));
    }

    #[test]
    fn a_hidden_window_polls_ten_times_less_often() {
        use super::hidden_interval as h;
        assert_eq!(h(1000, 1.0).as_millis(), 10_000);
        assert_eq!(h(1000, 2.0).as_millis(), 20_000);
        assert_eq!(h(250, 0.2).as_millis(), 2_500);
    }

    use super::*;

    #[test]
    fn the_flag_wins_over_the_startup_setting() {
        let mut settings = Settings::default();
        assert_eq!(startup_room(None, &settings), None);
        settings.startup.room = "/rooms/a".into();
        assert_eq!(
            startup_room(None, &settings),
            Some(PathBuf::from("/rooms/a"))
        );
        assert_eq!(
            startup_room(Some("/b".into()), &settings),
            Some(PathBuf::from("/b"))
        );
    }

    #[test]
    fn the_source_reloads_on_change_and_reports_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let mut source = SettingsSource::new(Some(path.clone()));
        let first = source.poll().unwrap().unwrap();
        assert_eq!(first.settings(), &Settings::default());
        assert!(source.poll().is_none());
        fs::write(&path, "{\"poll\": {\"room_ms\": 400}}").unwrap();
        assert_eq!(source.poll().unwrap().unwrap().settings().poll.room_ms, 400);
        fs::write(&path, "{\"poll\": {\"room_ms\": 1}}").unwrap();
        let error = source.poll().unwrap().unwrap_err();
        assert!(error.contains("poll.room_ms"), "{error}");
    }

    #[test]
    fn room_read_takes_its_numbers_from_the_settings() {
        let mut settings = Settings::default();
        settings.jobs.progress_bytes = 4096;
        assert_eq!(
            RoomRead::of(&settings),
            RoomRead {
                progress_bytes: 4096
            }
        );
        assert_eq!(RoomRead::default().progress_bytes, 2048);
    }
}
