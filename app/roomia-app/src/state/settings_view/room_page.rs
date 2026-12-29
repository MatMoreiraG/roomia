use super::*;

/// The Room page's text input for "Save as profile" (not a setting).
pub const SAVE_AS: &str = "room.save_as";
/// The Room page's profile dropdown (not a setting).
pub const PROFILE_MENU: &str = "room.profile";

/// A Room page row from core's field list, the one the setup questionnaire and the new-room form
/// share.
pub fn room_row(field: &'static RoomField) -> Row {
    let kind = match field.kind {
        FieldKind::Bool => RowKind::Toggle,
        FieldKind::Integer { .. } => RowKind::Whole,
        FieldKind::Duration | FieldKind::Text => RowKind::Text,
        FieldKind::Choice(words) => RowKind::Choice(words),
        FieldKind::StringList => RowKind::List,
    };
    Row {
        key: field.key,
        label: field.label,
        kind,
        advanced: fields::is_advanced(field.key),
        default: "",
        restart: field.applies == Applies::Restart,
        help: field.help,
        unit: "",
    }
}

/// A room setting's value as the row shows it; empty when unset.
pub fn room_value(value: Option<&toml::Value>) -> String {
    value.map(toml_text).unwrap_or_default()
}

/// `(custom)` for a setting that differs from the profile's value.
pub fn marker(row: &RoomFieldValue) -> Option<&'static str> {
    match row.origin {
        FieldOrigin::Profile => None,
        FieldOrigin::Custom | FieldOrigin::Leader => Some(words::marker_custom()),
    }
}

/// The room folder (the one holding room.toml) for a room the sidebar selected: the folder
/// itself, or its `.roomia` when it is the project folder.
pub fn room_folder(selected: &Path) -> PathBuf {
    let inner = selected.join(".roomia");
    if !selected.join("room.toml").is_file() && inner.join("room.toml").is_file() {
        inner
    } else {
        selected.to_owned()
    }
}

/// The Room page: the selected room's settings, compared with its profile.
#[derive(Clone, Debug, PartialEq)]
pub struct RoomPage {
    /// The room folder.
    pub room: PathBuf,
    /// The room files as read; every write refuses when they changed on disk since.
    pub seen: Seen,
    /// The room's profile, `None` when room.toml names none or it cannot be read.
    pub profile: Option<String>,
    /// `profile X`, `profile X (custom)`, or why there is no profile to compare with.
    pub label: String,
    /// One per setting of core's field list, then the room's or profile's other settings
    /// (`limits.ACCOUNT.*`, `roles.ROLE.*`...).
    pub rows: Vec<RoomFieldValue>,
    /// The last logged change of each setting: when, by whom and why.
    pub last_change: BTreeMap<String, String>,
    /// Every profile with its validity and any reason the file cannot be used.
    pub profiles: Vec<profile::State>,
}

impl RoomPage {
    /// Reads the room at `room`. With `record`, as after a save, the room's difference file is
    /// brought up to date too.
    pub fn read(room: &Path, record: bool) -> Result<Self, String> {
        let text = |error: anyhow::Error| format!("{error:#}");
        let seen = Seen::read(room).map_err(text)?;
        let (profile, label) = match leader::room_profile_of(room) {
            Ok(Some(profile)) => {
                let difference = custom::compare(room, &profile, account_dir).map_err(text)?;
                if record {
                    custom::record(room, &difference).map_err(text)?;
                }
                (Some(profile), difference.label())
            }
            Ok(None) => (None, words::no_profile_named().to_owned()),
            Err(error) => (None, words::profile_cannot_be_used(&format!("{error:#}"))),
        };
        let rows = fields::for_room(room, profile.as_ref(), account_dir).map_err(text)?;
        let last_change = leader::history(room)
            .unwrap_or_default()
            .into_iter()
            .map(|change| {
                let when = change
                    .at
                    .with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M");
                let line = format!("{when}, {}: {}", change.by, change.reason);
                (change.setting, line)
            })
            .collect();
        let profiles = profile::states().unwrap_or_default();
        Ok(Self {
            room: room.to_owned(),
            seen,
            profile: profile.map(|profile| profile.name),
            label,
            rows,
            last_change,
            profiles,
        })
    }

    /// The rows the page draws, each with its place in `rows`. A status line or finish notice
    /// setting that General shows is left to General; room.toml still overrides it.
    pub fn shown_rows(&self) -> impl Iterator<Item = (usize, &RoomFieldValue)> {
        self.rows.iter().enumerate().filter(|(_, row)| {
            !((row.key.starts_with("statusline.") || row.key.starts_with("on_finish."))
                && settings::field(&row.key).is_some())
        })
    }

    /// Whether any setting differs from the profile.
    pub fn differs(&self) -> bool {
        self.rows.iter().any(|row| marker(row).is_some())
    }
}

/// One collapsible section of Room > Advanced settings.
pub struct RoomSection<'a> {
    pub id: String,
    pub label: String,
    pub rows: Vec<(usize, &'a RoomFieldValue)>,
    pub custom_count: usize,
}

/// Section id for a room setting: its fixed `RoomField::section`, or the first segment of a
/// dynamic key such as `limits.claude.weekly_cap`.
pub fn room_section_key(row: &RoomFieldValue) -> &str {
    row.field
        .map(|field| field.section)
        .unwrap_or_else(|| row.key.split('.').next().unwrap_or("other"))
}

/// Human-readable title for a room setting section.
pub fn room_section_label(section: &str) -> String {
    match section {
        "room" => words::section_room().to_owned(),
        "workspace" => words::section_workspace().to_owned(),
        "calls" => words::section_calls().to_owned(),
        "mcp" => words::section_mcp().to_owned(),
        "merge" => words::section_merge().to_owned(),
        "tests" => words::section_tests().to_owned(),
        "check" => words::section_check().to_owned(),
        "leader" | "posture" => words::section_leader().to_owned(),
        "accounts" => words::section_accounts().to_owned(),
        "lessons" => words::section_lessons().to_owned(),
        "vault" => words::section_vault().to_owned(),
        "admission" => words::section_admission().to_owned(),
        "sandbox" => words::section_sandbox().to_owned(),
        "protect" => words::section_protect().to_owned(),
        "limits" => words::section_limits().to_owned(),
        "roles" => words::section_roles().to_owned(),
        other => other.to_owned(),
    }
}

/// Whether `row` matches every whitespace-separated word of `query` (case-insensitive) against
/// its key, label, help text or section title.
pub fn room_row_matches_filter(row: &RoomFieldValue, section_label: &str, query: &str) -> bool {
    let words: Vec<String> = query
        .split_whitespace()
        .map(|word| word.to_lowercase())
        .collect();
    if words.is_empty() {
        return true;
    }
    let key = row.key.to_lowercase();
    let label = row
        .field
        .map(|field| field.label.to_lowercase())
        .unwrap_or_default();
    let help = row
        .field
        .map(|field| field.help.to_lowercase())
        .unwrap_or_default();
    let section = section_label.to_lowercase();
    words.iter().all(|word| {
        key.contains(word) || label.contains(word) || help.contains(word) || section.contains(word)
    })
}

/// Groups the Room > Advanced rows into ordered collapsible sections, filtered by `query`.
pub fn group_room_advanced<'a>(page: &'a RoomPage, query: &str) -> Vec<RoomSection<'a>> {
    let mut sections: Vec<RoomSection<'a>> = Vec::new();
    for (index, row) in page
        .shown_rows()
        .filter(|(_, row)| fields::is_advanced(&row.key))
    {
        let id = room_section_key(row);
        let label = room_section_label(id);
        if !room_row_matches_filter(row, &label, query) {
            continue;
        }
        let custom = usize::from(marker(row).is_some());
        if let Some(existing) = sections.iter_mut().find(|section| section.id == id) {
            existing.rows.push((index, row));
            existing.custom_count += custom;
        } else {
            sections.push(RoomSection {
                id: id.to_owned(),
                label,
                rows: vec![(index, row)],
                custom_count: custom,
            });
        }
    }
    sections
}

/// A change the Room page asks roomia-core for. Each is logged in the room's
/// `profile-changes.jsonl` as `user (app)`.
#[derive(Clone, Debug, PartialEq)]
pub enum RoomAction {
    Set(&'static str, toml::Value),
    /// One setting back to the profile's value.
    Reset(String),
    /// Every setting back to the profile's values.
    ResetAll,
    /// The room on another profile, keeping its values (they show as custom).
    Keep(String),
    /// The room on another profile, taking every one of its values.
    Apply(String),
    /// The room's settings saved as a new profile, which the room then follows.
    SaveAs(String),
}

impl RoomAction {
    /// What the action did, for the status line.
    pub fn label(&self) -> String {
        match self {
            RoomAction::Set(key, _) => match fields::room_field(key) {
                Some(field) => field.label.to_owned(),
                None => (*key).to_owned(),
            },
            RoomAction::Reset(key) => words::reset_one(key),
            RoomAction::ResetAll => words::reset_all().into(),
            RoomAction::Keep(name) => words::keep_profile(name),
            RoomAction::Apply(name) => words::apply_profile(name),
            RoomAction::SaveAs(name) => words::saved_as_profile(name),
        }
    }

    /// Runs the action on the room at `room`, whose files were read as `seen` (`None`: read them
    /// now, for Keep mine). `current` is the room's profile.
    pub fn run(
        &self,
        room: &Path,
        seen: Option<Seen>,
        current: Option<&str>,
    ) -> anyhow::Result<()> {
        let seen = match seen {
            Some(seen) => seen,
            None => Seen::read(room)?,
        };
        let by = custom::BY_APP;
        let followed = || -> anyhow::Result<Profile> {
            let name = current.context("this room has no profile to go back to")?;
            Profile::load(name)
        };
        match self {
            // Picking the unset entry, or clearing a text whose empty form is no value.
            RoomAction::Set(key, value)
                if (is_chooser(key) || matches!(*key, "leader.view" | "room.min_free_mem"))
                    && value.as_str() == Some("") =>
            {
                custom::unset_room(room, key, &seen, by)?;
            }
            RoomAction::Set(key, value) => {
                custom::set_one(room, key, value.clone(), &seen, by)?;
            }
            RoomAction::Reset(key) => {
                custom::reset_one(room, &followed()?, account_dir, key, &seen, by)?;
            }
            RoomAction::ResetAll => {
                seen.check(room)?;
                custom::reset(room, &followed()?, account_dir, by)?;
            }
            RoomAction::Keep(name) => {
                custom::link(room, &Profile::load(name)?, &seen, by)?;
            }
            RoomAction::Apply(name) => {
                seen.check(room)?;
                let profile = Profile::load(name)?;
                let workspace = Room::open(room)?.workspace();
                let rendered = profile.render(room, account_dir)?;
                let routing = route::Settings::parse_at(&rendered.routing, room)?;
                let problems = profile.missing_agents(room, &workspace, &routing, true);
                ensure!(problems.is_empty(), "{}", problems.join("\n"));
                custom::apply(room, &profile, account_dir, &seen, by)?;
            }
            RoomAction::SaveAs(name) => {
                let base = match followed() {
                    Ok(profile) => profile,
                    Err(_) => Profile::load(profile::STANDARD)?,
                };
                profile::save_as(room, &base, account_dir, name, None)?;
                custom::link(room, &Profile::load(name)?, &seen, by)?;
            }
        }
        Ok(())
    }
}
