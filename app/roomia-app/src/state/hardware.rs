//! Hardware presets: pure configuration plus the file watcher; knobs take effect in later
//! slices. Built-in Light/Medium/High/Max knobs are embedded `hardware.default.toml`. A user
//! `hardware.toml` may pick a `level` (or `auto`, bounded by `[auto]`), override level tables,
//! and pin knobs under `[custom]`. Parsing is lenient: a bad value keeps its default, numbers
//! clamp to a safe range, and each problem becomes a warning naming the key rather than
//! rejecting the file.

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use crate::watch::FileWatch;

const DEFAULT_TOML: &str = include_str!("hardware.default.toml");

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum HardwareLevel {
    #[default]
    Auto,
    Light,
    Medium,
    High,
    Max,
}

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum Preset {
    Light,
    Medium,
    High,
    Max,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ShadowStyle {
    Flat,
    Soft,
    Full,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum VaultLive {
    Poll,
    Signal,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Knobs {
    pub graph_max_nodes: usize,
    pub graph_label_limit: usize,
    pub graph_curved_edge_limit: usize,
    /// Edges drawn per Region frame; lit ones first, then by endpoint importance.
    pub graph_edge_limit: usize,
    pub graph_shadow_limit: usize,
    pub graph_sim_ticks_per_second: u32,
    pub graph_sim_node_cap: usize,
    pub graph_map_dots_per_region: usize,
    pub animations: bool,
    pub shadows: ShadowStyle,
    pub transparency: bool,
    pub poll_scale: f64,
    pub vault_live: VaultLive,
    pub terminal_scrollback: usize,
    pub memory_body_cache: usize,
    pub project_file_cap: usize,
    pub project_last_change_commits: usize,
    pub project_max_file_mb: usize,
    pub project_highlight_max_lines: usize,
    pub project_blame_auto_max_lines: usize,
    pub project_blame_jobs: u32,
    pub project_blame_mem_files: usize,
    pub project_blame_disk_mb: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AutoBounds {
    pub floor: Preset,
    pub ceiling: Preset,
}

impl Default for AutoBounds {
    fn default() -> Self {
        Self {
            floor: Preset::Light,
            ceiling: Preset::High,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct HardwareConfig {
    pub level: HardwareLevel,
    pub auto: AutoBounds,
    pub knobs: Knobs,
    /// Canonical dotted keys pinned under `[custom]`, e.g. `graph.label_limit`.
    pub pinned: BTreeSet<String>,
    pub warnings: Vec<String>,
}

impl Default for HardwareConfig {
    /// `Auto` with the default bounds, resolving to the High preset's knobs.
    fn default() -> Self {
        Self {
            level: HardwareLevel::Auto,
            auto: AutoBounds::default(),
            knobs: builtin(Preset::High),
            pinned: BTreeSet::new(),
            warnings: Vec::new(),
        }
    }
}

/// The level as the Settings Performance page names it: `Light`, `Medium`, `High`, `Max`, or
/// `Auto → High` with the preset Auto's graph dial stands at. The FPS overlay shows the same.
pub fn level_label(level: HardwareLevel, auto_graph: Preset) -> String {
    match level {
        HardwareLevel::Auto => format!("Auto → {}", preset_label(auto_graph)),
        HardwareLevel::Light => preset_label(Preset::Light).to_owned(),
        HardwareLevel::Medium => preset_label(Preset::Medium).to_owned(),
        HardwareLevel::High => preset_label(Preset::High).to_owned(),
        HardwareLevel::Max => preset_label(Preset::Max).to_owned(),
    }
}

fn preset_label(preset: Preset) -> &'static str {
    match preset {
        Preset::Light => "Light",
        Preset::Medium => "Medium",
        Preset::High => "High",
        Preset::Max => "Max",
    }
}

impl HardwareConfig {
    /// The level the file's knobs are in effect for: the configured level, or the auto
    /// ceiling for Auto.
    pub fn effective_level(&self) -> HardwareLevel {
        match self.level {
            HardwareLevel::Auto => match_level(self.auto.ceiling),
            level => level,
        }
    }
}

/// The built-in knobs for `preset`, as listed in `hardware.default.toml`. Used as the base
/// the embedded file is read onto, so a missing key keeps a sane value instead of panicking.
fn builtin(preset: Preset) -> Knobs {
    match preset {
        Preset::Light => Knobs {
            graph_max_nodes: 600,
            graph_label_limit: 60,
            graph_curved_edge_limit: 0,
            graph_edge_limit: 1500,
            graph_shadow_limit: 0,
            graph_sim_ticks_per_second: 20,
            graph_sim_node_cap: 3000,
            graph_map_dots_per_region: 20,
            animations: false,
            shadows: ShadowStyle::Flat,
            transparency: false,
            poll_scale: 2.0,
            vault_live: VaultLive::Poll,
            terminal_scrollback: 2000,
            memory_body_cache: 100,
            project_file_cap: 200000,
            project_last_change_commits: 0,
            project_max_file_mb: 2,
            project_highlight_max_lines: 20000,
            project_blame_auto_max_lines: 0,
            project_blame_jobs: 1,
            project_blame_mem_files: 8,
            project_blame_disk_mb: 32,
        },
        Preset::Medium => Knobs {
            graph_max_nodes: 1500,
            graph_label_limit: 150,
            graph_curved_edge_limit: 500,
            graph_edge_limit: 4000,
            graph_shadow_limit: 200,
            graph_sim_ticks_per_second: 30,
            graph_sim_node_cap: 10000,
            graph_map_dots_per_region: 60,
            animations: true,
            shadows: ShadowStyle::Soft,
            transparency: false,
            poll_scale: 1.5,
            vault_live: VaultLive::Signal,
            terminal_scrollback: 5000,
            memory_body_cache: 300,
            project_file_cap: 500000,
            project_last_change_commits: 300,
            project_max_file_mb: 8,
            project_highlight_max_lines: 100000,
            project_blame_auto_max_lines: 5000,
            project_blame_jobs: 1,
            project_blame_mem_files: 32,
            project_blame_disk_mb: 64,
        },
        Preset::High => Knobs {
            graph_max_nodes: 4000,
            graph_label_limit: 300,
            graph_curved_edge_limit: 1500,
            graph_edge_limit: 12000,
            graph_shadow_limit: 800,
            graph_sim_ticks_per_second: 60,
            // ~1.1 us/node/step: 20k settles in ~7 s on desktop (~14 s laptop); 50k at Max pinned a core ~33 s.
            graph_sim_node_cap: 20000,
            graph_map_dots_per_region: 150,
            animations: true,
            shadows: ShadowStyle::Full,
            transparency: true,
            poll_scale: 1.0,
            vault_live: VaultLive::Signal,
            terminal_scrollback: 10000,
            memory_body_cache: 1000,
            project_file_cap: 1000000,
            project_last_change_commits: 2000,
            project_max_file_mb: 32,
            project_highlight_max_lines: 500000,
            project_blame_auto_max_lines: 20000,
            project_blame_jobs: 2,
            project_blame_mem_files: 128,
            project_blame_disk_mb: 256,
        },
        Preset::Max => Knobs {
            graph_max_nodes: 10000,
            graph_label_limit: 600,
            graph_curved_edge_limit: 4000,
            graph_edge_limit: 20000,
            graph_shadow_limit: 2000,
            graph_sim_ticks_per_second: 60,
            graph_sim_node_cap: 30000,
            graph_map_dots_per_region: 400,
            animations: true,
            shadows: ShadowStyle::Full,
            transparency: true,
            poll_scale: 1.0,
            vault_live: VaultLive::Signal,
            terminal_scrollback: 20000,
            memory_body_cache: 4000,
            project_file_cap: 2000000,
            project_last_change_commits: 10000,
            project_max_file_mb: 64,
            project_highlight_max_lines: 100000000,
            project_blame_auto_max_lines: 100000000,
            project_blame_jobs: 2,
            project_blame_mem_files: 512,
            project_blame_disk_mb: 512,
        },
    }
}

/// The built-in Light/Medium/High/Max knobs, read from the embedded
/// `hardware.default.toml`.
pub fn presets() -> [(Preset, Knobs); 4] {
    let order = [Preset::Light, Preset::Medium, Preset::High, Preset::Max];
    let mut list = order.map(|preset| (preset, builtin(preset)));
    if let Ok(table) = toml::from_str::<toml::Table>(DEFAULT_TOML) {
        for (preset, knobs) in &mut list {
            if let Some(sub) = table
                .get(preset_name(*preset))
                .and_then(toml::Value::as_table)
            {
                let mut warnings = Vec::new();
                let mut pinned: Option<&mut BTreeSet<String>> = None;
                apply_table(sub, knobs, preset_name(*preset), &mut warnings, &mut pinned);
            }
        }
    }
    list
}

/// The hardware file the app reads: `hardware.toml` in the roomia config folder
/// (`$XDG_CONFIG_HOME/roomia`, default `~/.config/roomia`), as in `theme::default_path`.
pub fn default_path() -> Option<PathBuf> {
    crate::theme::config_file("hardware.toml")
}

/// Parses `text` leniently. A TOML syntax error returns all defaults plus one warning
/// naming the line; every other problem warns and keeps the affected default.
pub fn parse(text: &str) -> HardwareConfig {
    let table = match toml::from_str::<toml::Table>(text) {
        Ok(table) => table,
        Err(error) => {
            let mut config = HardwareConfig::default();
            config.warnings.push(format!(
                "{}; file ignored, using the built-in defaults",
                syntax_warning(text, &error)
            ));
            return config;
        }
    };
    let mut warnings = Vec::new();
    for key in table.keys() {
        if !matches!(
            key.as_str(),
            "level" | "auto" | "custom" | "light" | "medium" | "high" | "max"
        ) {
            warnings.push(format!("unknown key {key:?}"));
        }
    }

    let mut level = HardwareLevel::Auto;
    if let Some(value) = table.get("level") {
        match string_value(value, "level", &mut warnings).and_then(parse_level_name) {
            Some(parsed) => level = parsed,
            None if value.as_str().is_some() => {
                warnings.push(format!(
                    "level: {:?} is not one of auto, light, medium, high, max",
                    value.as_str().unwrap_or_default()
                ));
            }
            None => {}
        }
    }

    let mut auto = AutoBounds::default();
    if let Some(value) = table.get("auto") {
        match value.as_table() {
            Some(sub) => {
                for key in sub.keys() {
                    if !matches!(key.as_str(), "floor" | "ceiling") {
                        warnings.push(format!("unknown key \"auto.{key}\""));
                    }
                }
                if let Some(floor) = sub.get("floor") {
                    auto.floor = preset_value(floor, "auto.floor", auto.floor, &mut warnings);
                }
                if let Some(ceiling) = sub.get("ceiling") {
                    auto.ceiling =
                        preset_value(ceiling, "auto.ceiling", auto.ceiling, &mut warnings);
                }
            }
            None => warnings.push("auto: expected a table, keeping the defaults".into()),
        }
        if auto.floor > auto.ceiling {
            warnings.push(format!(
                "auto.floor ({}) is above auto.ceiling ({}); swapping them",
                preset_name(auto.floor),
                preset_name(auto.ceiling)
            ));
            std::mem::swap(&mut auto.floor, &mut auto.ceiling);
        }
    }

    // Optional per-level overrides sit on top of the embedded presets.
    let mut list = presets();
    for preset in [Preset::Light, Preset::Medium, Preset::High, Preset::Max] {
        let name = preset_name(preset);
        let Some(value) = table.get(name) else {
            continue;
        };
        match value.as_table() {
            Some(sub) => {
                let mut knobs = knobs_of(&list, preset);
                let mut pinned: Option<&mut BTreeSet<String>> = None;
                apply_table(sub, &mut knobs, name, &mut warnings, &mut pinned);
                for entry in &mut list {
                    if entry.0 == preset {
                        entry.1 = knobs;
                    }
                }
            }
            None => warnings.push(format!("{name}: expected a table, keeping the defaults")),
        }
    }

    // Auto starts at its ceiling (High by default), matching graph_density.
    let effective = match level {
        HardwareLevel::Auto => auto.ceiling,
        HardwareLevel::Light => Preset::Light,
        HardwareLevel::Medium => Preset::Medium,
        HardwareLevel::High => Preset::High,
        HardwareLevel::Max => Preset::Max,
    };
    let mut knobs = knobs_of(&list, effective);
    let mut pinned = BTreeSet::new();
    if let Some(value) = table.get("custom") {
        match value.as_table() {
            Some(sub) => {
                let mut pin_slot = Some(&mut pinned);
                apply_table(sub, &mut knobs, "custom", &mut warnings, &mut pin_slot);
            }
            None => warnings.push("custom: expected a table, keeping the defaults".into()),
        }
    }

    HardwareConfig {
        level,
        auto,
        knobs,
        pinned,
        warnings,
    }
}

/// Loads the file at `path`. A missing file returns the defaults with no warnings; any
/// other read error returns the defaults plus one warning. Every warning names the file.
pub fn load(path: &Path) -> HardwareConfig {
    match fs::read_to_string(path) {
        Ok(text) => {
            let mut config = parse(&text);
            for warning in &mut config.warnings {
                *warning = format!("{}: {warning}", path.display());
            }
            config
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => HardwareConfig::default(),
        Err(error) => {
            let mut config = HardwareConfig::default();
            config.warnings.push(format!("{}: {error}", path.display()));
            config
        }
    }
}

/// The hardware file and its watcher (see [`FileWatch`]). Polled from a background task.
#[derive(Debug)]
pub struct HardwareSource {
    watch: FileWatch,
}

impl HardwareSource {
    pub fn new(path: Option<PathBuf>) -> Self {
        Self {
            watch: FileWatch::new(path),
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.watch.path()
    }

    /// The file's config again when it changed since the last call (always on the first call).
    /// Parsing is lenient: a bad file reloads as defaults plus warnings, never an error.
    pub fn poll(&mut self) -> Option<HardwareConfig> {
        if !self.watch.changed() {
            return None;
        }
        Some(self.watch.path().map_or_else(HardwareConfig::default, load))
    }
}

/// One line naming the offending line, in the style of `theme::Theme::parse`.
fn syntax_warning(text: &str, error: &toml::de::Error) -> String {
    let message = error
        .message()
        .split('\n')
        .next()
        .unwrap_or_default()
        .to_owned();
    match error.span() {
        Some(span) => {
            let line = text[..span.start.min(text.len())].matches('\n').count() + 1;
            format!("line {line}: {message}")
        }
        None => format!("line 1: {message}"),
    }
}

fn preset_name(preset: Preset) -> &'static str {
    match preset {
        Preset::Light => "light",
        Preset::Medium => "medium",
        Preset::High => "high",
        Preset::Max => "max",
    }
}

fn parse_level_name(text: &str) -> Option<HardwareLevel> {
    let trimmed = text.trim();
    if trimmed.eq_ignore_ascii_case("auto") {
        Some(HardwareLevel::Auto)
    } else {
        parse_preset_name(trimmed).map(match_level)
    }
}

fn match_level(preset: Preset) -> HardwareLevel {
    match preset {
        Preset::Light => HardwareLevel::Light,
        Preset::Medium => HardwareLevel::Medium,
        Preset::High => HardwareLevel::High,
        Preset::Max => HardwareLevel::Max,
    }
}

fn parse_preset_name(text: &str) -> Option<Preset> {
    let trimmed = text.trim();
    if trimmed.eq_ignore_ascii_case("light") {
        Some(Preset::Light)
    } else if trimmed.eq_ignore_ascii_case("medium") {
        Some(Preset::Medium)
    } else if trimmed.eq_ignore_ascii_case("high") {
        Some(Preset::High)
    } else if trimmed.eq_ignore_ascii_case("max") {
        Some(Preset::Max)
    } else {
        None
    }
}

fn preset_value(
    value: &toml::Value,
    key: &str,
    fallback: Preset,
    warnings: &mut Vec<String>,
) -> Preset {
    match string_value(value, key, warnings).and_then(parse_preset_name) {
        Some(preset) => preset,
        None => {
            if let Some(text) = value.as_str() {
                let shown = text.trim();
                warnings.push(format!(
                    "{key}: {shown:?} is not one of light, medium, high, max"
                ));
            }
            fallback
        }
    }
}

fn knobs_of(list: &[(Preset, Knobs); 4], preset: Preset) -> Knobs {
    list.iter()
        .find(|entry| entry.0 == preset)
        .map_or_else(|| builtin(preset), |entry| entry.1)
}

fn kind_of(value: &toml::Value) -> &'static str {
    match value {
        toml::Value::String(_) => "a string",
        toml::Value::Integer(_) => "an integer",
        toml::Value::Float(_) => "a float",
        toml::Value::Boolean(_) => "a boolean",
        toml::Value::Datetime(_) => "a datetime",
        toml::Value::Array(_) => "an array",
        toml::Value::Table(_) => "a table",
    }
}

fn string_value<'a>(
    value: &'a toml::Value,
    key: &str,
    warnings: &mut Vec<String>,
) -> Option<&'a str> {
    match value.as_str() {
        Some(text) => Some(text),
        None => {
            warnings.push(format!(
                "{key}: expected a string, got {}; keeping the default",
                kind_of(value)
            ));
            None
        }
    }
}

fn int_value(
    value: &toml::Value,
    key: &str,
    min: i64,
    max: i64,
    warnings: &mut Vec<String>,
) -> Option<i64> {
    match value {
        toml::Value::Integer(number) => {
            let clamped = (*number).clamp(min, max);
            if clamped != *number {
                warnings.push(format!("{key}: {number} clamped to {clamped}"));
            }
            Some(clamped)
        }
        _ => {
            warnings.push(format!(
                "{key}: expected an integer, got {}; keeping the default",
                kind_of(value)
            ));
            None
        }
    }
}

fn float_value(
    value: &toml::Value,
    key: &str,
    min: f64,
    max: f64,
    warnings: &mut Vec<String>,
) -> Option<f64> {
    let number = match value {
        toml::Value::Integer(number) => *number as f64,
        toml::Value::Float(number) if number.is_finite() => *number,
        _ => {
            warnings.push(format!(
                "{key}: expected a number, got {}; keeping the default",
                kind_of(value)
            ));
            return None;
        }
    };
    let clamped = number.clamp(min, max);
    if clamped != number {
        warnings.push(format!("{key}: {number} clamped to {clamped}"));
    }
    Some(clamped)
}

fn bool_value(value: &toml::Value, key: &str, warnings: &mut Vec<String>) -> Option<bool> {
    match value.as_bool() {
        Some(flag) => Some(flag),
        None => {
            warnings.push(format!(
                "{key}: expected true or false, got {}; keeping the default",
                kind_of(value)
            ));
            None
        }
    }
}

fn insert_pin(pinned: &mut Option<&mut BTreeSet<String>>, key: &str) {
    if let Some(set) = pinned.as_deref_mut() {
        let canonical = key.strip_prefix("custom.").unwrap_or(key);
        set.insert(canonical.to_owned());
    }
}

/// Applies one preset-shaped table (`[light]`, `[custom]`, ...) onto `knobs`. Dotted keys
/// and nested tables arrive identically from TOML, so both spellings work.
fn apply_table(
    table: &toml::Table,
    knobs: &mut Knobs,
    prefix: &str,
    warnings: &mut Vec<String>,
    pinned: &mut Option<&mut BTreeSet<String>>,
) {
    for (group, value) in table {
        let group_key = format!("{prefix}.{group}");
        if !matches!(
            group.as_str(),
            "graph" | "motion" | "effects" | "live" | "terminal" | "memory" | "project" | "build"
        ) {
            warnings.push(format!("unknown key {group_key:?}"));
            continue;
        }
        let Some(sub) = value.as_table() else {
            warnings.push(format!(
                "{group_key}: expected a table, got {}; keeping the defaults",
                kind_of(value)
            ));
            continue;
        };
        for (leaf, leaf_value) in sub {
            let key = format!("{group_key}.{leaf}");
            apply_leaf(group, leaf, leaf_value, knobs, &key, warnings, pinned);
        }
    }
}

fn apply_leaf(
    group: &str,
    leaf: &str,
    value: &toml::Value,
    knobs: &mut Knobs,
    key: &str,
    warnings: &mut Vec<String>,
    pinned: &mut Option<&mut BTreeSet<String>>,
) {
    match (group, leaf) {
        ("graph", "max_nodes") => {
            if let Some(v) = int_value(value, key, 0, 1_000_000, warnings) {
                knobs.graph_max_nodes = v as usize;
                insert_pin(pinned, key);
            }
        }
        ("graph", "label_limit") => {
            if let Some(v) = int_value(value, key, 0, 1_000_000, warnings) {
                knobs.graph_label_limit = v as usize;
                insert_pin(pinned, key);
            }
        }
        ("graph", "edge_limit") => {
            if let Some(v) = int_value(value, key, 0, 1_000_000, warnings) {
                knobs.graph_edge_limit = v as usize;
                insert_pin(pinned, key);
            }
        }
        ("graph", "curved_edge_limit") => {
            if let Some(v) = int_value(value, key, 0, 1_000_000, warnings) {
                knobs.graph_curved_edge_limit = v as usize;
                insert_pin(pinned, key);
            }
        }
        ("graph", "shadow_limit") => {
            if let Some(v) = int_value(value, key, 0, 1_000_000, warnings) {
                knobs.graph_shadow_limit = v as usize;
                insert_pin(pinned, key);
            }
        }
        ("graph", "sim_ticks_per_second") => {
            if let Some(v) = int_value(value, key, 0, 1_000, warnings) {
                knobs.graph_sim_ticks_per_second = v as u32;
                insert_pin(pinned, key);
            }
        }
        ("graph", "sim_node_cap") => {
            if let Some(v) = int_value(value, key, 0, 10_000_000, warnings) {
                knobs.graph_sim_node_cap = v as usize;
                insert_pin(pinned, key);
            }
        }
        ("graph", "map_dots_per_region") => {
            if let Some(v) = int_value(value, key, 0, 1_000_000, warnings) {
                knobs.graph_map_dots_per_region = v as usize;
                insert_pin(pinned, key);
            }
        }
        ("motion", "animations") => {
            if let Some(v) = bool_value(value, key, warnings) {
                knobs.animations = v;
                insert_pin(pinned, key);
            }
        }
        ("effects", "shadows") => {
            let parsed = string_value(value, key, warnings).and_then(|text| {
                let trimmed = text.trim();
                if trimmed.eq_ignore_ascii_case("flat") {
                    Some(ShadowStyle::Flat)
                } else if trimmed.eq_ignore_ascii_case("soft") {
                    Some(ShadowStyle::Soft)
                } else if trimmed.eq_ignore_ascii_case("full") {
                    Some(ShadowStyle::Full)
                } else {
                    None
                }
            });
            match parsed {
                Some(v) => {
                    knobs.shadows = v;
                    insert_pin(pinned, key);
                }
                None => {
                    if let Some(text) = value.as_str() {
                        warnings.push(format!(
                            "{key}: {:?} is not one of flat, soft, full",
                            text.trim()
                        ));
                    }
                }
            }
        }
        ("effects", "transparency") => {
            if let Some(v) = bool_value(value, key, warnings) {
                knobs.transparency = v;
                insert_pin(pinned, key);
            }
        }
        ("live", "poll_scale") => {
            if let Some(v) = float_value(value, key, 0.1, 10.0, warnings) {
                knobs.poll_scale = v;
                insert_pin(pinned, key);
            }
        }
        ("live", "vault") => {
            let parsed = string_value(value, key, warnings).and_then(|text| {
                let trimmed = text.trim();
                if trimmed.eq_ignore_ascii_case("poll") {
                    Some(VaultLive::Poll)
                } else if trimmed.eq_ignore_ascii_case("signal") {
                    Some(VaultLive::Signal)
                } else {
                    None
                }
            });
            match parsed {
                Some(v) => {
                    knobs.vault_live = v;
                    insert_pin(pinned, key);
                }
                None => {
                    if let Some(text) = value.as_str() {
                        warnings.push(format!(
                            "{key}: {:?} is not one of poll, signal",
                            text.trim()
                        ));
                    }
                }
            }
        }
        ("terminal", "scrollback") => {
            if let Some(v) = int_value(value, key, 0, 10_000_000, warnings) {
                knobs.terminal_scrollback = v as usize;
                insert_pin(pinned, key);
            }
        }
        ("memory", "body_cache") => {
            if let Some(v) = int_value(value, key, 0, 1_000_000, warnings) {
                knobs.memory_body_cache = v as usize;
                insert_pin(pinned, key);
            }
        }
        ("project", "file_cap") => {
            if let Some(v) = int_value(value, key, 0, 10000000, warnings) {
                knobs.project_file_cap = v as usize;
                insert_pin(pinned, key);
            }
        }
        ("project", "last_change_commits") => {
            if let Some(v) = int_value(value, key, 0, 1000000, warnings) {
                knobs.project_last_change_commits = v as usize;
                insert_pin(pinned, key);
            }
        }
        ("project", "max_file_mb") => {
            if let Some(v) = int_value(value, key, 0, 4096, warnings) {
                knobs.project_max_file_mb = v as usize;
                insert_pin(pinned, key);
            }
        }
        ("project", "highlight_max_lines") => {
            if let Some(v) = int_value(value, key, 0, 100000000, warnings) {
                knobs.project_highlight_max_lines = v as usize;
                insert_pin(pinned, key);
            }
        }
        ("project", "blame_auto_max_lines") => {
            if let Some(v) = int_value(value, key, 0, 100000000, warnings) {
                knobs.project_blame_auto_max_lines = v as usize;
                insert_pin(pinned, key);
            }
        }
        ("project", "blame_jobs") => {
            if let Some(v) = int_value(value, key, 0, 16, warnings) {
                knobs.project_blame_jobs = v as u32;
                insert_pin(pinned, key);
            }
        }
        ("project", "blame_mem_files") => {
            if let Some(v) = int_value(value, key, 0, 100000, warnings) {
                knobs.project_blame_mem_files = v as usize;
                insert_pin(pinned, key);
            }
        }
        ("project", "blame_disk_mb") => {
            if let Some(v) = int_value(value, key, 0, 1000000, warnings) {
                knobs.project_blame_disk_mb = v as usize;
                insert_pin(pinned, key);
            }
        }
        // Read by the job sandbox in roomia-core, not a window knob.
        ("build", "scratch" | "scratch_ram_mb") => {}
        _ => warnings.push(format!("unknown key {key:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_level_label_names_the_level_and_what_auto_stands_at() {
        assert_eq!(level_label(HardwareLevel::Light, Preset::Max), "Light");
        assert_eq!(level_label(HardwareLevel::Medium, Preset::Max), "Medium");
        assert_eq!(level_label(HardwareLevel::High, Preset::Light), "High");
        assert_eq!(level_label(HardwareLevel::Max, Preset::Light), "Max");
        assert_eq!(
            level_label(HardwareLevel::Auto, Preset::Medium),
            "Auto → Medium"
        );
    }

    #[test]
    fn the_build_group_is_read_by_the_sandbox_and_is_not_an_unknown_key() {
        let config = parse("[custom.build]\nscratch = \"ram\"\nscratch_ram_mb = 2048\n");
        assert!(config.warnings.is_empty(), "{:?}", config.warnings);
        let config = parse("[custom.build]\nspeed = 1\n");
        assert!(
            config
                .warnings
                .iter()
                .any(|w| w.contains("custom.build.speed"))
        );
    }

    const KNOB_KEYS: [(&str, &str); 23] = [
        ("graph", "max_nodes"),
        ("graph", "label_limit"),
        ("graph", "curved_edge_limit"),
        ("graph", "edge_limit"),
        ("graph", "shadow_limit"),
        ("graph", "sim_ticks_per_second"),
        ("graph", "sim_node_cap"),
        ("graph", "map_dots_per_region"),
        ("motion", "animations"),
        ("effects", "shadows"),
        ("effects", "transparency"),
        ("live", "poll_scale"),
        ("live", "vault"),
        ("terminal", "scrollback"),
        ("memory", "body_cache"),
        ("project", "file_cap"),
        ("project", "last_change_commits"),
        ("project", "max_file_mb"),
        ("project", "highlight_max_lines"),
        ("project", "blame_auto_max_lines"),
        ("project", "blame_jobs"),
        ("project", "blame_mem_files"),
        ("project", "blame_disk_mb"),
    ];

    #[test]
    fn embedded_defaults_parse_clean_cover_every_key_and_grow_monotonically() {
        let config = parse(DEFAULT_TOML);
        assert_eq!(config.warnings, Vec::<String>::new());
        assert_eq!(config.level, HardwareLevel::Auto);
        assert_eq!(
            config.auto,
            AutoBounds {
                floor: Preset::Light,
                ceiling: Preset::High,
            }
        );
        assert_eq!(config.knobs, builtin(Preset::High));

        // Every level table in the file lists every knob.
        let table = toml::from_str::<toml::Table>(DEFAULT_TOML).unwrap();
        for preset in [Preset::Light, Preset::Medium, Preset::High, Preset::Max] {
            let name = preset_name(preset);
            let level = table
                .get(name)
                .and_then(toml::Value::as_table)
                .unwrap_or_else(|| panic!("{name} table missing"));
            for (group, leaf) in KNOB_KEYS {
                let present = level
                    .get(group)
                    .and_then(toml::Value::as_table)
                    .and_then(|sub| sub.get(leaf))
                    .is_some();
                assert!(present, "{name}.{group}.{leaf} missing from the defaults");
            }
        }

        let list = presets();
        assert_eq!(
            list.iter().map(|entry| entry.0).collect::<Vec<_>>(),
            vec![Preset::Light, Preset::Medium, Preset::High, Preset::Max]
        );
        for pair in list.windows(2) {
            let (lo, hi) = (pair[0].1, pair[1].1);
            assert!(lo.graph_max_nodes <= hi.graph_max_nodes);
            assert!(lo.graph_label_limit <= hi.graph_label_limit);
            assert!(lo.graph_curved_edge_limit <= hi.graph_curved_edge_limit);
            assert!(lo.graph_edge_limit <= hi.graph_edge_limit);
            assert!(lo.graph_shadow_limit <= hi.graph_shadow_limit);
            assert!(lo.graph_sim_ticks_per_second <= hi.graph_sim_ticks_per_second);
            assert!(lo.graph_sim_node_cap <= hi.graph_sim_node_cap);
            assert!(lo.graph_map_dots_per_region <= hi.graph_map_dots_per_region);
            assert!(!lo.animations || hi.animations);
            assert!(lo.shadows <= hi.shadows);
            assert!(!lo.transparency || hi.transparency);
            assert!(lo.poll_scale >= hi.poll_scale);
            assert!(lo.vault_live <= hi.vault_live);
            assert!(lo.terminal_scrollback <= hi.terminal_scrollback);
            assert!(lo.memory_body_cache <= hi.memory_body_cache);
            assert!(lo.project_file_cap <= hi.project_file_cap);
            assert!(lo.project_last_change_commits <= hi.project_last_change_commits);
            assert!(lo.project_max_file_mb <= hi.project_max_file_mb);
            assert!(lo.project_highlight_max_lines <= hi.project_highlight_max_lines);
            assert!(lo.project_blame_auto_max_lines <= hi.project_blame_auto_max_lines);
            assert!(lo.project_blame_jobs <= hi.project_blame_jobs);
            assert!(lo.project_blame_mem_files <= hi.project_blame_mem_files);
            assert!(lo.project_blame_disk_mb <= hi.project_blame_disk_mb);
        }
    }

    #[test]
    fn presets_carry_the_planned_values() {
        assert_eq!(
            presets(),
            [
                (
                    Preset::Light,
                    Knobs {
                        graph_max_nodes: 600,
                        graph_label_limit: 60,
                        graph_curved_edge_limit: 0,
                        graph_edge_limit: 1500,
                        graph_shadow_limit: 0,
                        graph_sim_ticks_per_second: 20,
                        graph_sim_node_cap: 3000,
                        graph_map_dots_per_region: 20,
                        animations: false,
                        shadows: ShadowStyle::Flat,
                        transparency: false,
                        poll_scale: 2.0,
                        vault_live: VaultLive::Poll,
                        terminal_scrollback: 2000,
                        memory_body_cache: 100,
                        project_file_cap: 200000,
                        project_last_change_commits: 0,
                        project_max_file_mb: 2,
                        project_highlight_max_lines: 20000,
                        project_blame_auto_max_lines: 0,
                        project_blame_jobs: 1,
                        project_blame_mem_files: 8,
                        project_blame_disk_mb: 32,
                    },
                ),
                (
                    Preset::Medium,
                    Knobs {
                        graph_max_nodes: 1500,
                        graph_label_limit: 150,
                        graph_curved_edge_limit: 500,
                        graph_edge_limit: 4000,
                        graph_shadow_limit: 200,
                        graph_sim_ticks_per_second: 30,
                        graph_sim_node_cap: 10000,
                        graph_map_dots_per_region: 60,
                        animations: true,
                        shadows: ShadowStyle::Soft,
                        transparency: false,
                        poll_scale: 1.5,
                        vault_live: VaultLive::Signal,
                        terminal_scrollback: 5000,
                        memory_body_cache: 300,
                        project_file_cap: 500000,
                        project_last_change_commits: 300,
                        project_max_file_mb: 8,
                        project_highlight_max_lines: 100000,
                        project_blame_auto_max_lines: 5000,
                        project_blame_jobs: 1,
                        project_blame_mem_files: 32,
                        project_blame_disk_mb: 64,
                    },
                ),
                (
                    Preset::High,
                    Knobs {
                        graph_max_nodes: 4000,
                        graph_label_limit: 300,
                        graph_curved_edge_limit: 1500,
                        graph_edge_limit: 12000,
                        graph_shadow_limit: 800,
                        graph_sim_ticks_per_second: 60,
                        graph_sim_node_cap: 20000,
                        graph_map_dots_per_region: 150,
                        animations: true,
                        shadows: ShadowStyle::Full,
                        transparency: true,
                        poll_scale: 1.0,
                        vault_live: VaultLive::Signal,
                        terminal_scrollback: 10000,
                        memory_body_cache: 1000,
                        project_file_cap: 1000000,
                        project_last_change_commits: 2000,
                        project_max_file_mb: 32,
                        project_highlight_max_lines: 500000,
                        project_blame_auto_max_lines: 20000,
                        project_blame_jobs: 2,
                        project_blame_mem_files: 128,
                        project_blame_disk_mb: 256,
                    },
                ),
                (
                    Preset::Max,
                    Knobs {
                        graph_max_nodes: 10000,
                        graph_label_limit: 600,
                        graph_curved_edge_limit: 4000,
                        graph_edge_limit: 20000,
                        graph_shadow_limit: 2000,
                        graph_sim_ticks_per_second: 60,
                        graph_sim_node_cap: 30000,
                        graph_map_dots_per_region: 400,
                        animations: true,
                        shadows: ShadowStyle::Full,
                        transparency: true,
                        poll_scale: 1.0,
                        vault_live: VaultLive::Signal,
                        terminal_scrollback: 20000,
                        memory_body_cache: 4000,
                        project_file_cap: 2000000,
                        project_last_change_commits: 10000,
                        project_max_file_mb: 64,
                        project_highlight_max_lines: 100000000,
                        project_blame_auto_max_lines: 100000000,
                        project_blame_jobs: 2,
                        project_blame_mem_files: 512,
                        project_blame_disk_mb: 512,
                    },
                ),
            ]
        );
    }

    #[test]
    fn bad_values_fall_back_to_the_default_with_a_warning() {
        let config = parse("level = \"high\"\n[custom]\ngraph.label_limit = \"many\"\n");
        assert_eq!(config.knobs.graph_label_limit, 300);
        assert!(config.pinned.is_empty());
        assert!(
            config
                .warnings
                .iter()
                .any(|w| w.contains("graph.label_limit")),
            "{:?}",
            config.warnings
        );

        let config = parse("level = \"ultra\"\n");
        assert_eq!(config.level, HardwareLevel::Auto);
        assert!(
            config.warnings.iter().any(|w| w.contains("level")),
            "{:?}",
            config.warnings
        );
    }

    #[test]
    fn project_knobs_bad_values_default_and_custom_overrides() {
        let config = parse(
            "level = \"high\"\n[custom.project]\nblame_disk_mb = \"lots\"\nhighlight_max_lines = false\n",
        );
        assert_eq!(config.knobs.project_blame_disk_mb, 256);
        assert_eq!(config.knobs.project_highlight_max_lines, 500_000);
        assert!(config.pinned.is_empty());
        for key in ["project.blame_disk_mb", "project.highlight_max_lines"] {
            assert!(
                config.warnings.iter().any(|w| w.contains(key)),
                "{:?}",
                config.warnings
            );
        }
        let config = parse(
            "level = \"light\"\n[custom.project]\nfile_cap = 123\nlast_change_commits = 50\n\
             blame_mem_files = 9\nblame_jobs = 99\n",
        );
        assert_eq!(config.knobs.project_file_cap, 123);
        assert_eq!(config.knobs.project_last_change_commits, 50);
        assert_eq!(config.knobs.project_blame_mem_files, 9);
        assert_eq!(config.knobs.project_blame_jobs, 16);
        assert!(config.pinned.contains("project.file_cap"));
        assert_eq!(config.knobs.project_max_file_mb, 2);
    }

    #[test]
    fn an_old_file_without_edge_limit_loads_with_the_preset_default() {
        for (name, expected) in [
            ("light", 1500),
            ("medium", 4000),
            ("high", 12000),
            ("max", 20000),
        ] {
            let config = parse(&format!(
                "level = \"{name}\"\n[custom]\ngraph.curved_edge_limit = 7\n"
            ));
            assert_eq!(config.knobs.graph_edge_limit, expected, "{name}");
            assert!(config.warnings.is_empty(), "{:?}", config.warnings);
            assert!(!config.pinned.contains("graph.edge_limit"));
        }
        let config = parse("level = \"max\"\n[custom]\ngraph.edge_limit = 99\n");
        assert_eq!(config.knobs.graph_edge_limit, 99);
        assert!(config.pinned.contains("graph.edge_limit"));
    }

    #[test]
    fn unknown_keys_warn_and_are_ignored() {
        let config = parse("bogus = 1\n[custom]\ngraph.nope = 3\n");
        assert_eq!(config.knobs, HardwareConfig::default().knobs);
        assert!(
            config.warnings.iter().any(|w| w.contains("bogus")),
            "{:?}",
            config.warnings
        );
        assert!(
            config.warnings.iter().any(|w| w.contains("graph.nope")),
            "{:?}",
            config.warnings
        );
    }

    #[test]
    fn a_syntax_error_returns_all_defaults_and_names_the_line() {
        let config = parse("level = \"light\"\nlevel = \"high\"\n");
        assert_eq!(config.warnings.len(), 1, "{:?}", config.warnings);
        assert!(
            config.warnings[0].contains("line 2"),
            "{:?}",
            config.warnings
        );
        let expected = HardwareConfig {
            warnings: config.warnings.clone(),
            ..Default::default()
        };
        assert_eq!(config, expected);
    }

    #[test]
    fn a_broken_file_is_the_defaults_and_the_warning_names_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hardware.toml");
        fs::write(&path, "level = [broken\n").unwrap();
        let config = load(&path);
        assert_eq!(config.warnings.len(), 1, "{:?}", config.warnings);
        assert!(
            config.warnings[0].starts_with(&format!("{}: line 1: ", path.display()))
                && config.warnings[0].contains("file ignored"),
            "{:?}",
            config.warnings
        );
        let expected = HardwareConfig {
            warnings: config.warnings.clone(),
            ..Default::default()
        };
        assert_eq!(config, expected);
    }

    #[test]
    fn a_missing_file_is_the_defaults_with_no_warnings() {
        let dir = tempfile::tempdir().unwrap();
        let config = load(&dir.path().join("hardware.toml"));
        assert_eq!(config, HardwareConfig::default());
        assert!(config.warnings.is_empty());

        let path = dir.path().join("hardware.toml");
        fs::write(&path, "level = \"light\"\n").unwrap();
        let config = load(&path);
        assert_eq!(config.level, HardwareLevel::Light);
        assert_eq!(config.knobs, builtin(Preset::Light));
        assert!(config.warnings.is_empty(), "{:?}", config.warnings);
    }

    #[test]
    fn out_of_range_values_clamp_with_a_warning() {
        let config = parse(
            "[custom.graph]\nmax_nodes = -5\n[custom.live]\npoll_scale = 999.0\n\
             [custom.terminal]\nscrollback = 9999999999\n",
        );
        assert_eq!(config.knobs.graph_max_nodes, 0);
        assert_eq!(config.knobs.poll_scale, 10.0);
        assert_eq!(config.knobs.terminal_scrollback, 10_000_000);
        assert_eq!(
            config
                .warnings
                .iter()
                .filter(|w| w.contains("clamped"))
                .count(),
            3,
            "{:?}",
            config.warnings
        );
        assert!(config.pinned.contains("graph.max_nodes"));
    }

    #[test]
    fn custom_pins_override_the_level_and_record_the_key() {
        let config = parse(
            "level = \"light\"\n[custom]\ngraph.label_limit = 42\n\
             effects.transparency = true\n",
        );
        assert_eq!(config.knobs.graph_label_limit, 42);
        assert!(config.knobs.transparency);
        assert_eq!(config.knobs.graph_max_nodes, 600);
        assert!(
            config.pinned.contains("graph.label_limit"),
            "{:?}",
            config.pinned
        );
        assert!(config.pinned.contains("effects.transparency"));

        let config = parse(
            "level = \"light\"\n[custom.graph]\nlabel_limit = 43\n\
             [custom.effects]\nshadows = \"soft\"\n",
        );
        assert_eq!(config.knobs.graph_label_limit, 43);
        assert_eq!(config.knobs.shadows, ShadowStyle::Soft);
        assert!(config.pinned.contains("graph.label_limit"));
        assert!(config.pinned.contains("effects.shadows"));
    }

    #[test]
    fn level_overrides_apply_without_pinning() {
        let config = parse("level = \"medium\"\n[medium.graph]\nlabel_limit = 999\n");
        assert_eq!(config.level, HardwareLevel::Medium);
        assert_eq!(config.knobs.graph_label_limit, 999);
        assert_eq!(config.knobs.graph_max_nodes, 1500);
        assert!(config.pinned.is_empty());
        assert!(config.warnings.is_empty(), "{:?}", config.warnings);
    }

    #[test]
    fn auto_bounds_swap_when_the_floor_is_above_the_ceiling() {
        let config = parse("[auto]\nfloor = \"high\"\nceiling = \"light\"\n");
        assert_eq!(
            config.auto,
            AutoBounds {
                floor: Preset::Light,
                ceiling: Preset::High,
            }
        );
        assert_eq!(config.knobs, builtin(Preset::High));
        assert!(
            config.warnings.iter().any(|w| w.contains("auto.floor")),
            "{:?}",
            config.warnings
        );
    }
}
