use super::*;

/// The General page's rows: every key of settings.json, common and advanced.
pub fn general_rows() -> Vec<Row> {
    settings::FIELDS
        .iter()
        // The theme file and the graphics card are settings.json keys owned by another page
        // (Appearance and Performance), so General leaves them out.
        .filter(|field| field.key != THEME_FILE_KEY && field.key != GPU_KEY)
        .map(|field| {
            let (kind, unit) = match field.kind {
                Kind::Bool => (RowKind::Toggle, ""),
                Kind::Number { unit, .. } => (RowKind::Whole, unit),
                Kind::Choice(words) => (RowKind::Choice(words), ""),
                Kind::Text => (RowKind::Text, ""),
            };
            Row {
                key: field.key,
                label: field.label,
                kind,
                advanced: field.advanced,
                default: "",
                restart: field.applies == Applies::Restart,
                help: field.help,
                unit,
            }
        })
        .chain(DECIMAL_ROWS.iter().copied())
        .collect()
}

/// What the Agent icons row shows when the agents differ.
pub const MIXED_ICONS: &str = "mixed";

/// The style every listed agent has in `theme`: `cli` or `ai`, `mixed` when they differ, empty
/// when none is set (the icon job's default, `state::agent_icon`, applies).
fn icons_value(theme: &Theme) -> String {
    let styles: Vec<_> = ICON_AGENTS
        .iter()
        .map(|agent| theme.icons.get(*agent).map(|style| style.key()))
        .collect();
    match styles.first().copied().flatten() {
        Some(first) if styles.iter().all(|style| *style == Some(first)) => first.to_owned(),
        None if styles.iter().all(Option::is_none) => String::new(),
        _ => MIXED_ICONS.to_owned(),
    }
}

/// Whether the file sets the style of any listed agent.
pub fn icons_explicit(file: &TomlFile) -> bool {
    ICON_AGENTS
        .iter()
        .any(|agent| file.get(&format!("icons.{agent}")).is_some())
}

/// Writes `style` (`cli` or `ai`) on every listed agent's `icons.AGENT` key, or with `None`
/// removes those keys, in one save. Other keys of `[icons]` stay.
pub fn write_icons(
    file: &mut TomlFile,
    style: Option<&str>,
    check: impl Fn(&str) -> Result<(), String>,
) -> Result<(), SaveError> {
    if let Some(style) = style
        && !ICON_STYLES.contains(&style)
    {
        return Err(SaveError::Invalid(words::agent_icons_must_be(
            &ICON_STYLES.join(", "),
        )));
    }
    file.edit(
        |document| {
            let Some(style) = style else {
                if let Some(table) = document
                    .get_mut("icons")
                    .and_then(|item| item.as_table_like_mut())
                {
                    for agent in ICON_AGENTS {
                        table.remove(agent);
                    }
                    if table.is_empty() {
                        document.remove("icons");
                    }
                }
                return Ok(());
            };
            let item = document.entry("icons").or_insert_with(toml_edit::table);
            let table = item
                .as_table_like_mut()
                .ok_or_else(|| "icons must be a table".to_owned())?;
            for agent in ICON_AGENTS {
                table.insert(agent, toml_edit::value(style));
            }
            Ok(())
        },
        check,
    )
}

/// The Graphics card row's settings.json key. The renderer reads it at start, so it stays a
/// settings.json key even though the row sits on the Performance page.
pub const GPU_KEY: &str = "render.gpu";

/// The Graphics card row, taken from the same `settings::FIELDS` entry the General page would
/// show; the Performance page owns it (the renderer reads it at start). `auto` is the default.
pub fn gpu_row() -> Row {
    let field = settings::field(GPU_KEY).expect("render.gpu is a settings::FIELDS entry");
    let (kind, unit) = match field.kind {
        Kind::Bool => (RowKind::Toggle, ""),
        Kind::Number { unit, .. } => (RowKind::Whole, unit),
        Kind::Choice(words) => (RowKind::Choice(words), ""),
        Kind::Text => (RowKind::Text, ""),
    };
    Row {
        key: field.key,
        label: field.label,
        kind,
        advanced: false,
        default: "auto",
        restart: field.applies == Applies::Restart,
        help: field.help,
        unit,
    }
}

/// The Graphics card value in `settings`, as the row shows it.
pub fn gpu_value(settings: &Settings) -> String {
    settings.render.gpu.clone()
}

/// The Appearance page's rows of the theme file.
pub fn appearance_rows() -> Vec<Row> {
    APPEARANCE.to_vec()
}

/// The Performance page's rows for hardware.toml, with the Graphics card row (a settings.json key)
/// after the level and before the other rows.
pub fn performance_rows() -> Vec<Row> {
    let mut rows = PERFORMANCE.to_vec();
    rows.insert(1.min(rows.len()), gpu_row());
    rows
}

/// A Performance row's value as the config in use shows it.
pub fn performance_value(config: &hardware::HardwareConfig, key: &str) -> String {
    if key == "level" {
        return match config.level {
            hardware::HardwareLevel::Auto => "auto",
            hardware::HardwareLevel::Light => "light",
            hardware::HardwareLevel::Medium => "medium",
            hardware::HardwareLevel::High => "high",
            hardware::HardwareLevel::Max => "max",
        }
        .to_owned();
    }
    let knobs = &config.knobs;
    let preset = |preset| match preset {
        hardware::Preset::Light => "light",
        hardware::Preset::Medium => "medium",
        hardware::Preset::High => "high",
        hardware::Preset::Max => "max",
    };
    match key.strip_prefix("custom.").unwrap_or(key) {
        "auto.floor" => preset(config.auto.floor).to_owned(),
        "auto.ceiling" => preset(config.auto.ceiling).to_owned(),
        "graph.label_limit" => knobs.graph_label_limit.to_string(),
        "graph.shadow_limit" => knobs.graph_shadow_limit.to_string(),
        "motion.animations" => knobs.animations.to_string(),
        "effects.shadows" => match knobs.shadows {
            hardware::ShadowStyle::Flat => "flat",
            hardware::ShadowStyle::Soft => "soft",
            hardware::ShadowStyle::Full => "full",
        }
        .to_owned(),
        "live.poll_scale" => knobs.poll_scale.to_string(),
        "terminal.scrollback" => knobs.terminal_scrollback.to_string(),
        "memory.body_cache" => knobs.memory_body_cache.to_string(),
        _ => String::new(),
    }
}

/// A value for a row, before it becomes JSON or TOML.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Bool(bool),
    Whole(u64),
    Decimal(f64),
    Text(String),
    List(Vec<String>),
}

impl Value {
    /// The value typed into a row's input.
    pub fn parse(kind: RowKind, text: &str) -> Result<Self, String> {
        let text = text.trim();
        let parsed = settings::parse_row_text(kind, text).map_err(|error| match error {
            settings::TextError::Whole => words::not_whole_number(&format!("{text:?}")),
            settings::TextError::Decimal => words::not_number(&format!("{text:?}")),
            settings::TextError::Toggle => words::use_true_or_false_lower().into(),
        })?;
        Ok(match parsed {
            serde_json::Value::Bool(flag) => Value::Bool(flag),
            serde_json::Value::Number(number) => match number.as_u64() {
                Some(whole) if kind == RowKind::Whole => Value::Whole(whole),
                _ => Value::Decimal(number.as_f64().unwrap_or_default()),
            },
            serde_json::Value::Array(items) => Value::List(
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_owned))
                    .collect(),
            ),
            _ => Value::Text(text.to_owned()),
        })
    }

    pub fn to_json(&self) -> serde_json::Value {
        match self {
            Value::Bool(flag) => (*flag).into(),
            Value::Whole(number) => (*number).into(),
            Value::Decimal(number) => (*number).into(),
            Value::Text(text) => text.clone().into(),
            Value::List(items) => items.clone().into(),
        }
    }

    pub fn to_toml(&self) -> toml_edit::Value {
        match self {
            Value::Bool(flag) => (*flag).into(),
            Value::Whole(number) => i64::try_from(*number).unwrap_or(i64::MAX).into(),
            Value::Decimal(number) => (*number).into(),
            Value::Text(text) => text.as_str().into(),
            Value::List(items) => items
                .iter()
                .map(String::as_str)
                .collect::<toml_edit::Array>()
                .into(),
        }
    }

    /// The value as a room setting.
    pub fn to_toml_value(&self) -> toml::Value {
        match self {
            Value::Bool(flag) => toml::Value::Boolean(*flag),
            Value::Whole(number) => {
                toml::Value::Integer(i64::try_from(*number).unwrap_or(i64::MAX))
            }
            Value::Decimal(number) => toml::Value::Float(*number),
            Value::Text(text) => toml::Value::String(text.clone()),
            Value::List(items) => {
                toml::Value::Array(items.iter().cloned().map(toml::Value::String).collect())
            }
        }
    }
}

/// A row's value as the app uses it now, as text for the row (a toggle reads `true`/`false`).
pub fn general_value(settings: &Settings, key: &str) -> String {
    settings
        .value(key)
        .map(|value| json_text(&value))
        .unwrap_or_default()
}

/// The same for a theme key, from the theme in use.
pub fn appearance_value(theme: &Theme, key: &str) -> String {
    if key == ICONS_KEY {
        return icons_value(theme);
    }
    let Ok(toml::Value::Table(root)) = toml::Value::try_from(theme) else {
        return String::new();
    };
    let mut value = &toml::Value::Table(root.clone());
    for part in key.split('.') {
        match value.get(part) {
            Some(inner) => value = inner,
            None => return String::new(),
        }
    }
    toml_text(value)
}

fn json_text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Array(items) => {
            items.iter().map(json_text).collect::<Vec<_>>().join(", ")
        }
        other => other.to_string(),
    }
}

pub(super) fn toml_text(value: &toml::Value) -> String {
    match value {
        toml::Value::String(text) => text.clone(),
        toml::Value::Array(items) => items.iter().map(toml_text).collect::<Vec<_>>().join(", "),
        toml::Value::Float(number) => {
            // f32 values widen with noise (0.88 reads 0.8799999952316284).
            let short = format!("{:.4}", number);
            short.trim_end_matches('0').trim_end_matches('.').to_owned()
        }
        other => other.to_string(),
    }
}

/// A change to save: a new value, or the key removed so the default applies.
#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    Set(Value),
    Reset,
}

/// What the last save or reload did, shown in the page's file header.
#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Saved(&'static str),
    /// A Room page change that went through, described.
    Done(String),
    /// The file changed on disk since it was read; the change waits for Reload or Keep mine.
    Conflict {
        page: Page,
        key: &'static str,
        change: Change,
    },
    /// The same for a Room page change: room.toml or routing.toml changed on disk.
    RoomConflict(RoomAction),
    MiscConflict(MiscAction),
    ModelsConflict(ModelAction),
    Problem(String),
    Reloaded,
}
