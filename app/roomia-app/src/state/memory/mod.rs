//! Memory tab data and pure note navigation, search and graph logic.

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeSet, HashMap, HashSet},
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use chrono::Utc;
use roomia_core::vault::{
    Listed,
    affects::Affects,
    garden::{
        GardenPlan, GardenRun, GardenSummary, ReviewAgent, ReviewPlan, ReviewSummary,
        cheap_reviewer, garden_summary, review_summary,
    },
    metrics::ReviewRecord,
    note::{Frontmatter, Note},
    schema::Ownership,
    stale::Staleness,
};

use gpui::SharedString;

mod words {
    use roomia_i18n::t;

    pub fn view_graph() -> &'static str {
        t("memory.view_graph", "Graph")
    }
    pub fn view_last_note() -> &'static str {
        t("memory_state.view_last_note", "Last note")
    }
    pub fn rebuild_pages() -> &'static str {
        t("memory_state.rebuild_pages", "Rebuild day and agent pages")
    }
    pub fn rebuilding() -> &'static str {
        t("memory_state.rebuilding", "Rebuilding...")
    }
    pub fn nothing_changed() -> &'static str {
        t("memory_state.nothing_changed", "Nothing changed")
    }
    pub fn rebuilt_pages(days: usize, agents: usize) -> String {
        t(
            "memory_state.rebuilt_pages",
            "Rebuilt {days} day pages and {agents} agent pages",
        )
        .replace("{days}", &days.to_string())
        .replace("{agents}", &agents.to_string())
    }
    pub fn refresh_notes() -> &'static str {
        t("memory_state.refresh_notes", "Refresh notes with AI")
    }
    pub fn refreshing() -> &'static str {
        t("memory_state.refreshing", "Refreshing...")
    }
    pub fn refreshed_notes(filed: &str, failed: &str) -> String {
        t(
            "memory_state.refreshed_notes",
            "Refreshed {filed} notes, {failed} failed",
        )
        .replace("{filed}", filed)
        .replace("{failed}", failed)
    }
    pub fn top_level() -> &'static str {
        t("memory_state.top_level", "(top level)")
    }
    pub fn review_notes() -> &'static str {
        t("memory_state.review_notes", "Review pending notes")
    }
    pub fn reviewing() -> &'static str {
        t("memory_state.reviewing", "Reviewing...")
    }
    pub fn reviewed_notes(reviewed: &str, failed: &str) -> String {
        t(
            "memory_state.reviewed_notes",
            "Reviewed {reviewed} notes, {failed} failed",
        )
        .replace("{reviewed}", reviewed)
        .replace("{failed}", failed)
    }
}

use super::finder::{
    self, Candidate, Hit, MISSING_CONCEPT_MIN_NOTES, MissingConcept, Recents, concept_suggestions,
    missing_concepts,
};
use super::frame_stats;
use super::graph_density::{AutoDensity, Budget, Density, budget};
use super::graph_filter::{GraphFilter, SessionAge};
use super::graph_importance::{Importance, WORLD_RADIUS, world_radius};
use super::graph_lens::Lens;
use super::graph_map::{
    BiomeMap, OCEAN, SUBREGION_MIN, assign_subregions, label_propagate, subdivide,
};
use super::graph_prepare::{
    BuiltGraph, Gate, GraphJob, PreparedGraph, PreviewJob, PreviewLayout, RebuildGate, link_lists,
};
use super::graph_sim::{Camera, Frame, GraphInput, Params, SimRunner, Vec2};
use super::hardware::Knobs;
use super::lands::{Lands, is_wiki};
use super::map_level::{
    Level, MAP_ZOOM, MapLevel, MapNote, assigned_slots, ghost_spot, region_members,
};
use super::memory_index::{Backlinks, Derived, ResolveIndex};
use super::note_body::{self, BodyCache, BodySearch, LoadedBody, SearchJob, SearchKey};
use super::note_tree;
use super::wiki_parts::WikiParts;

/// Vault folders in display order, covering both the new layout and legacy folders.
pub const FOLDERS: [&str; 16] = [
    "modules",
    "files",
    "commands",
    "settings",
    "screens",
    "programs",
    "agents",
    "concepts",
    "decisions",
    "problems",
    "sessions",
    "bulletin",
    "knowledge",
    "open",
    "log",
    "user",
];

/// The folders of the old vault layout (`roomia vault migrate` moves their notes): the graph
/// draws one only when it has notes.
pub const LEGACY_FOLDERS: [&str; 3] = ["knowledge", "open", "log"];

/// Entry map opened by default when present in the vault.
pub const START_NOTE: &str = "Start.md";

/// Whether `path` belongs to the chronological log/session/bulletin folders.
pub fn is_log_path(path: &str) -> bool {
    path.starts_with("log/") || path.starts_with("sessions/") || path.starts_with("bulletin/")
}

/// Whether `path` is a session or log note, hidden from the graph by default.
/// `bulletin/` is not included: it is always visible in the graph.
pub fn is_session_path(path: &str) -> bool {
    path.starts_with("log/") || path.starts_with("sessions/")
}

/// The layout seed: the same vault always opens to the same picture.
pub(super) const GRAPH_SEED: u64 = 0x5eed_9a7f;

mod graph;
mod note_refresh;
mod note_review;
mod notes;
mod page_rebuild;
mod region;
mod snapshot;
mod space;
mod tab;

#[cfg(test)]
mod graph_tests;
#[cfg(test)]
mod notes_tests;
#[cfg(test)]
mod region_tests;
#[cfg(test)]
mod snapshot_tests;
#[cfg(test)]
mod tab_tests;
#[cfg(test)]
pub(crate) mod tests;

pub use graph::*;
pub use note_refresh::*;
pub use note_review::*;
pub use notes::*;
pub(super) use notes::{folder_group, link_target, md_stem};
pub use page_rebuild::*;
pub use region::*;
pub use snapshot::*;
pub use space::*;
pub use tab::*;
