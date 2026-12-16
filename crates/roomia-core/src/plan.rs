//! Goal planner (#74): split a goal over the files and folders the leader names into tasks that
//! do not touch the same paths, estimate each one and pick an agent for it, with no model call.
//!
//! The plan is advisory. It is saved under `<room>/plans/` so the leader can dispatch it later,
//! ask for another one, or ignore it and call agents by hand. A call that does not name a plan
//! task never reads it, so a missing, failed or poor plan never blocks such a call. A call that
//! names one (`plan_task`) is checked against it: it is refused when that task already has a job
//! or an earlier task it depends on has not landed. The vault also reads a job's plan paths.
//!
//! Splitting: each listed path is a piece; identical pieces are one. While there are more pieces
//! than `max_tasks`, the two groups whose folders share the deepest common folder are merged.
//! Two tasks overlap when a path of one equals or contains a path of the other; a task then runs
//! after every earlier task it overlaps (its stage is one past theirs), never at the same time.
//! Agents come from the route ranking: within a stage, each task goes to the ranked agent with the
//! fewest tasks of that stage so far (agents at their `chairs` cap last, then rank), so disjoint
//! tasks spread over the available accounts.

use roomia_platform::fs::FileLock as _;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::{
    jobs::{JobSummary, Status},
    room::{CostEntry, atomic_write},
};

/// The most paths one plan accepts.
pub const MAX_PATHS: usize = 200;
/// The most tasks one plan can split into.
pub const MAX_TASKS: usize = 32;
/// The longest goal text a plan accepts.
pub const MAX_GOAL_CHARS: usize = 20_000;
/// Entries visited per plan when sizing the paths; past it the size is a lower bound.
const SIZE_BUDGET: usize = 20_000;
/// Folders left out of the size: build output, dependencies, Git metadata.
const SKIPPED: [&str; 6] = [".git", "target", "node_modules", ".venv", "venv", "dist"];
/// Other parts named in a task prompt before the rest is counted.
const PROMPT_OTHERS: usize = 10;
const DIR: &str = "plans";

/// A workspace path as components below the workspace root; empty means the whole workspace.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Area(Vec<String>);

impl Area {
    /// Read a path relative to the workspace, or absolute inside it. `..` may not leave it.
    pub fn parse(workspace: &Path, raw: &str) -> Result<Self> {
        let raw = raw.trim();
        ensure!(!raw.is_empty(), "empty path");
        ensure!(!raw.contains('\0'), "path contains a NUL byte");
        let path = Path::new(raw);
        let relative = if path.is_absolute() {
            let canonical = roomia_platform::fs::canonicalize(workspace).ok();
            path.strip_prefix(workspace)
                .ok()
                .or_else(|| path.strip_prefix(canonical.as_deref()?).ok())
                .map(Path::to_path_buf)
                .with_context(|| format!("{raw} is outside the workspace"))?
        } else {
            path.to_path_buf()
        };
        let mut parts = Vec::new();
        for component in relative.components() {
            match component {
                Component::Normal(part) => parts.push(
                    part.to_str()
                        .with_context(|| format!("{raw} is not valid UTF-8"))?
                        .to_owned(),
                ),
                Component::CurDir => {}
                Component::ParentDir => {
                    ensure!(parts.pop().is_some(), "{raw} leaves the workspace");
                }
                Component::RootDir | Component::Prefix(_) => {
                    bail!("{raw} is outside the workspace")
                }
            }
        }
        Ok(Self(parts))
    }

    /// The same path, or one inside the other.
    pub fn overlaps(&self, other: &Self) -> bool {
        self.0.starts_with(&other.0) || other.0.starts_with(&self.0)
    }

    fn common(&self, other: &Self) -> usize {
        self.0
            .iter()
            .zip(&other.0)
            .take_while(|(a, b)| a == b)
            .count()
    }

    fn prefix(&self, depth: usize) -> Self {
        Self(self.0[..depth.min(self.0.len())].to_vec())
    }

    /// The path as written for people, with "." for the whole workspace.
    pub fn shown(&self) -> String {
        if self.0.is_empty() {
            ".".into()
        } else {
            self.0.join("/")
        }
    }

    /// The declared path's components below the workspace root; empty means all of it.
    pub(crate) fn parts(&self) -> &[String] {
        &self.0
    }

    fn on_disk(&self, workspace: &Path) -> PathBuf {
        self.0
            .iter()
            .fold(workspace.to_path_buf(), |path, part| path.join(part))
    }
}

/// One task of a split: its paths, its stage (1 runs first) and the earlier tasks it overlaps
/// (1-based numbers).
#[derive(Clone, Debug, PartialEq)]
pub struct Group {
    pub areas: Vec<Area>,
    pub stage: usize,
    pub after: Vec<usize>,
}

impl Group {
    fn folder(&self) -> Area {
        let first = &self.areas[0];
        let depth = self
            .areas
            .iter()
            .map(|area| first.common(area))
            .min()
            .unwrap_or(0);
        first.prefix(depth)
    }

    fn overlaps(&self, other: &Self) -> bool {
        self.areas
            .iter()
            .any(|area| other.areas.iter().any(|theirs| area.overlaps(theirs)))
    }
}

/// Split pieces into at most `max_tasks` groups by folder and order the overlapping ones.
pub fn split(areas: Vec<Area>, max_tasks: usize) -> Vec<Group> {
    let mut seen = BTreeSet::new();
    let mut groups: Vec<Group> = areas
        .into_iter()
        .filter(|area| seen.insert(area.clone()))
        .map(|area| Group {
            areas: vec![area],
            stage: 1,
            after: Vec::new(),
        })
        .collect();
    while groups.len() > max_tasks.max(1) {
        let folders: Vec<Area> = groups.iter().map(Group::folder).collect();
        let mut best = (0, 1, 0);
        for i in 0..groups.len() {
            for j in i + 1..groups.len() {
                let depth = folders[i].common(&folders[j]);
                if depth > best.2 {
                    best = (i, j, depth);
                }
            }
        }
        let (i, j, _) = best;
        let merged = groups.remove(j);
        groups[i].areas.extend(merged.areas);
    }
    for index in 0..groups.len() {
        let (earlier, rest) = groups.split_at_mut(index);
        let group = &mut rest[0];
        group.after = earlier
            .iter()
            .enumerate()
            .filter(|(_, other)| other.overlaps(group))
            .map(|(number, _)| number + 1)
            .collect();
        group.stage = group
            .after
            .iter()
            .map(|&number| earlier[number - 1].stage + 1)
            .max()
            .unwrap_or(1);
    }
    groups
}

/// An agent the route ranking offers, best first.
#[derive(Clone, Debug)]
pub struct Ranked {
    pub agent: String,
    pub model: Option<String>,
    /// The most tasks of one stage it should take (`chairs` in routing.toml).
    pub chairs: Option<usize>,
    /// Set when the ranking marks the agent as limited or out of its share, with what is
    /// wrong ("5-hour window full"). Such an agent only gets a task when no other agent can.
    pub quota_note: Option<String>,
    /// The agent's role ceiling is intern: it can read and write deliverables only, with no
    /// shell and no edits to the workspace (agy, local).
    pub intern_only: bool,
}

/// For each group, the index in `ranked` of its agent: within a stage, the ranked agent with the
/// fewest tasks so far, agents at their chairs cap last, agents the ranking marks as limited
/// or out of share after those, then by rank. A task that needs edits or a shell (`writes[i]`)
/// never goes to an agent whose role ceiling is intern; a read-only task may.
pub fn assign(groups: &[Group], ranked: &[Ranked], writes: &[bool]) -> Vec<Option<usize>> {
    let mut counts: BTreeMap<(usize, usize), usize> = BTreeMap::new();
    groups
        .iter()
        .enumerate()
        .map(|(index, group)| {
            let writes = writes.get(index).copied().unwrap_or(true);
            let pick = (0..ranked.len())
                .filter(|&rank| !(writes && ranked[rank].intern_only))
                .min_by_key(|&rank| {
                    let count = counts.get(&(group.stage, rank)).copied().unwrap_or(0);
                    let full = ranked[rank].chairs.is_some_and(|chairs| count >= chairs);
                    (ranked[rank].quota_note.is_some(), full, count, rank)
                })?;
            *counts.entry((group.stage, pick)).or_default() += 1;
            Some(pick)
        })
        .collect()
}

/// Words that mark work that only reads.
const READ_WORDS: [&str; 8] = [
    "read-only",
    "read only",
    "review",
    "audit",
    "explain",
    "summarize",
    "summarise",
    "investigate",
];
/// Words that mark work that edits files or runs a shell; they win over `READ_WORDS`.
const WRITE_WORDS: [&str; 17] = [
    "add ",
    "change",
    "create",
    "delete",
    "edit",
    "fix",
    "implement",
    "move",
    "refactor",
    "remove",
    "rename",
    "rewrite",
    "update",
    "cargo",
    "shell",
    "run ",
    "install",
];
/// Words in the goal or a path that make a task disruptive to the others.
const ORDERED_WORDS: [&str; 12] = [
    "rewrite history",
    "rewrite the history",
    "rebase",
    "filter-branch",
    "force push",
    "rename",
    "move file",
    "move the file",
    "git mv",
    "shared module",
    "shared crate",
    "shared code",
];
/// Folder names that mean a module other parts depend on.
const SHARED_FOLDERS: [&str; 2] = ["shared", "common"];

/// True when the task needs edits or a shell. Only text that reads as review, audit or
/// explanation, with no word that edits or runs anything, is read-only; `kind` review or
/// explain counts the same. When unsure the task is a writing one, the safe answer.
pub fn needs_write(text: &str, kind: Option<&str>) -> bool {
    let text = text.to_lowercase();
    // An explicit "read-only" or a review kind beats a stray word like "fix".
    if matches!(kind, Some("review" | "explain"))
        || text.contains("read-only")
        || text.contains("read only")
    {
        return false;
    }
    if WRITE_WORDS.iter().any(|word| text.contains(word)) {
        return true;
    }
    !READ_WORDS.iter().any(|word| text.contains(word))
}

/// Why a task must wait for the others in its plan, if it does: its goal text rewrites history,
/// renames or moves files, or changes a shared module, or one of its paths is inside a folder
/// named `shared` or `common`.
pub fn ordered_reason(goal: &str, areas: &[Area]) -> Option<&'static str> {
    let goal = goal.to_lowercase();
    if let Some(word) = ORDERED_WORDS.iter().find(|word| goal.contains(**word)) {
        return Some(word);
    }
    areas
        .iter()
        .any(|area| {
            area.parts()
                .iter()
                .any(|part| SHARED_FOLDERS.contains(&part.to_lowercase().as_str()))
        })
        .then_some("shared module path")
}

/// Order the tasks flagged in `ordered` after every other task in the plan. The flagged groups
/// move to the end (keeping their order) so each only waits on lower numbers, and each lists
/// all the unflagged ones in `after`. If every task is flagged nothing is reordered: there is
/// no one to wait for. Returns the flag for each group in the new order.
pub fn order_last(groups: Vec<Group>, ordered: &[bool]) -> (Vec<Group>, Vec<bool>) {
    if ordered.iter().all(|&flag| flag) || ordered.iter().all(|&flag| !flag) {
        let flags = ordered.to_vec();
        return (groups, flags);
    }
    let mut items: Vec<(Group, bool)> = groups.into_iter().zip(ordered.iter().copied()).collect();
    items.sort_by_key(|(_, flag)| *flag);
    let first_flagged = items.iter().take_while(|(_, flag)| !flag).count();
    let mut groups: Vec<Group> = items.iter().map(|(group, _)| group.clone()).collect();
    let flags: Vec<bool> = items.iter().map(|(_, flag)| *flag).collect();
    // The tasks moved, so numbers in `after` are rebuilt from the paths, then the rule is added.
    for (index, &flagged) in flags.iter().enumerate() {
        let (earlier, rest) = groups.split_at_mut(index);
        let group = &mut rest[0];
        let mut after: BTreeSet<usize> = earlier
            .iter()
            .enumerate()
            .filter(|(_, other)| other.overlaps(group))
            .map(|(number, _)| number + 1)
            .collect();
        if flagged {
            after.extend(1..=first_flagged);
        }
        group.after = after.into_iter().collect();
        group.stage = group
            .after
            .iter()
            .map(|&number| earlier[number - 1].stage + 1)
            .max()
            .unwrap_or(1);
    }
    (groups, flags)
}

/// Minutes a task is expected to take, from the number of paths it names and the length of its
/// prompt: 2 minutes, 1.5 per path and 1 per 400 characters, never under 3 or over 90. It does
/// not look at the agent's earlier jobs, so a one-line change is a few minutes whoever takes it.
pub fn estimate_minutes(paths: usize, prompt_chars: usize) -> f64 {
    (2.0 + 1.5 * paths as f64 + prompt_chars as f64 / 400.0).clamp(3.0, 90.0)
}

/// What a task is likely to take: the size of its paths and its agent's recent jobs here.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Estimate {
    pub files: usize,
    pub bytes: u64,
    /// The walk hit its budget; files and bytes are a lower bound.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub partial: bool,
    /// Median wall time of the agent's last ten finished jobs in this room.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minutes: Option<f64>,
    /// Median input plus output tokens of the agent's (else the room's) last jobs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    pub basis: String,
}

impl Estimate {
    /// One line for the plan summary: files, bytes, time, tokens and the basis.
    pub fn line(&self) -> String {
        let mut parts = vec![format!(
            "{}{} files, {}",
            if self.partial { ">" } else { "" },
            self.files,
            bytes(self.bytes)
        )];
        if let Some(minutes) = self.minutes {
            parts.push(format!("~{minutes:.0} min"));
        }
        if let Some(tokens) = self.tokens {
            parts.push(format!("~{}k tok", tokens.div_ceil(1000)));
        }
        parts.push(self.basis.clone());
        parts.join(", ")
    }
}

fn bytes(count: u64) -> String {
    if count < 1024 {
        format!("{count} B")
    } else if count < 1024 * 1024 {
        format!("{:.0} KiB", count as f64 / 1024.0)
    } else {
        format!("{:.1} MiB", count as f64 / (1024.0 * 1024.0))
    }
}

/// Files and bytes under the areas (symlinks and build folders skipped) within `budget` entries;
/// the bool is true when the budget ran out.
fn size(workspace: &Path, areas: &[Area], budget: &mut usize) -> (usize, u64, bool) {
    let (mut files, mut total) = (0, 0);
    let mut stack: Vec<PathBuf> = areas.iter().map(|area| area.on_disk(workspace)).collect();
    while let Some(path) = stack.pop() {
        if *budget == 0 {
            return (files, total, true);
        }
        *budget -= 1;
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_file() {
            files += 1;
            total += meta.len();
        } else if meta.is_dir() {
            let Ok(entries) = fs::read_dir(&path) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name();
                if !SKIPPED.iter().any(|skip| name == *skip) {
                    stack.push(entry.path());
                }
            }
        }
    }
    (files, total, false)
}

/// Median minutes of the agent's last ten finished jobs, and how many there were.
pub fn median_minutes(history: &[JobSummary], agent: &str) -> Option<(f64, usize)> {
    let mut minutes: Vec<f64> = history
        .iter()
        .filter(|job| job.agent == agent && job.status == Status::Done)
        .filter_map(|job| {
            let finished = job.finished.filter(|finished| *finished >= job.started)?;
            Some((finished - job.started).num_milliseconds() as f64 / 60_000.0)
        })
        .take(10)
        .collect();
    if minutes.is_empty() {
        return None;
    }
    minutes.sort_by(f64::total_cmp);
    let mid = minutes.len() / 2;
    Some((
        (minutes[(minutes.len() - 1) / 2] + minutes[mid]) / 2.0,
        minutes.len(),
    ))
}

/// The task text an agent gets: the goal, its part, the parts others hold and the rule to stay
/// inside its own.
pub fn prompt(goal: &str, mine: &[Area], others: &[String], after: &[usize]) -> String {
    let list = |areas: &[String]| areas.join(", ");
    let mine: Vec<String> = mine.iter().map(Area::shown).collect();
    let mut text = format!(
        "{}\n\nYour part of this goal: {}. Change only files under these paths.",
        goal.trim(),
        list(&mine)
    );
    if !others.is_empty() {
        let shown = &others[..others.len().min(PROMPT_OTHERS)];
        let more = others.len() - shown.len();
        text.push_str(&format!(
            " Other agents handle {}{} as part of the same goal; do not edit those.",
            list(shown),
            if more > 0 {
                format!(" and {more} more paths")
            } else {
                String::new()
            }
        ));
    }
    if !after.is_empty() {
        text.push_str(" Earlier parts of the plan have already landed on this branch.");
    }
    text.push_str(
        " If the goal needs a change outside your part, do not make it: say what and where in \
         your reply.",
    );
    text
}

/// Everything a plan is made from; the CLI gathers the routing and history.
pub struct Inputs<'a> {
    pub goal: &'a str,
    pub paths: &'a [String],
    pub workspace: &'a Path,
    pub max_tasks: usize,
    pub tier: Option<String>,
    pub kind: Option<String>,
    /// Route ranking, best first; empty with `route_error` when routing failed.
    pub ranked: Vec<Ranked>,
    pub route_error: Option<String>,
    /// Agents of the leader's own account; ranked after the others.
    pub avoid: Vec<String>,
    /// Agents the route left out right now, each with why ("weekly share used").
    pub skipped: Vec<(String, String)>,
    pub history: &'a [JobSummary],
    pub costs: &'a [CostEntry],
    pub now: DateTime<Utc>,
}

/// One task of a saved plan: its paths, order, chosen agent and prompt.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Task {
    pub n: usize,
    pub paths: Vec<String>,
    pub stage: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub after: Vec<usize>,
    /// The proposed agent id; `None` means auto routing at dispatch.
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub reason: String,
    pub estimate: Estimate,
    /// The task only reads, so an agent with an intern ceiling may take it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<String>,
    /// The agent the dispatch actually used, when it differs from the proposal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatched_agent: Option<String>,
    /// Why the last dispatch attempt did not start a job; cleared by a later success.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// A saved plan and the task number used by plan dispatch.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskRef {
    pub id: String,
    pub task: usize,
}

/// A saved split of a goal into ordered tasks.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub id: String,
    pub created: DateTime<Utc>,
    pub goal: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    pub tasks: Vec<Task>,
}

/// Build a plan. Only an empty goal or no usable path is an error; everything else (bad paths,
/// no eligible agent, no history) becomes a warning so the leader still gets a plan to judge.
pub fn propose(inputs: Inputs) -> Result<Plan> {
    let goal = inputs.goal.trim();
    ensure!(!goal.is_empty(), "the goal is empty");
    ensure!(
        goal.chars().count() <= MAX_GOAL_CHARS,
        "the goal is over {MAX_GOAL_CHARS} characters; put details in a file and name it"
    );
    ensure!(!inputs.paths.is_empty(), "name at least one file or folder");
    ensure!(
        inputs.paths.len() <= MAX_PATHS,
        "at most {MAX_PATHS} paths per plan"
    );
    ensure!(
        (1..=MAX_TASKS).contains(&inputs.max_tasks),
        "max_tasks must be from 1 to {MAX_TASKS}"
    );
    let mut warnings = Vec::new();
    let mut areas = Vec::new();
    for raw in inputs.paths {
        match Area::parse(inputs.workspace, raw) {
            Ok(area) => {
                if fs::symlink_metadata(area.on_disk(inputs.workspace)).is_err() {
                    warnings.push(format!("{} does not exist yet", area.shown()));
                }
                areas.push(area);
            }
            Err(error) => warnings.push(format!("skipped {raw:?}: {error}")),
        }
    }
    ensure!(!areas.is_empty(), "no usable path: {}", warnings.join("; "));
    let pieces = areas.len();
    let groups = split(areas, inputs.max_tasks);
    let ordered: Vec<bool> = groups
        .iter()
        .map(|group| ordered_reason(goal, &group.areas).is_some())
        .collect();
    let (groups, ordered) = order_last(groups, &ordered);
    if groups.len() < pieces {
        warnings.push(format!(
            "{pieces} paths grouped into {} tasks by folder (max_tasks {})",
            groups.len(),
            inputs.max_tasks
        ));
    }
    if groups.iter().any(|group| group.stage > 1) {
        warnings.push("overlapping paths: later tasks wait until the earlier ones land".into());
    }
    let late: Vec<String> = (1..=groups.len())
        .filter(|&n| ordered[n - 1] && ordered.iter().any(|&flag| !flag))
        .map(|n| n.to_string())
        .collect();
    if !late.is_empty() {
        warnings.push(format!(
            "task {} rewrites history, renames or moves files, or changes a shared module: it waits for the other tasks",
            late.join(", ")
        ));
    }
    if let Some(error) = &inputs.route_error {
        warnings.push(format!(
            "routing found no agent ({error}); tasks dispatch with auto routing or the agents you name"
        ));
    }
    // The leader's own account goes last: its quota is the one the plan should spare.
    let mut ranked = inputs.ranked;
    ranked.sort_by_key(|candidate| inputs.avoid.contains(&candidate.agent));
    let writes: Vec<bool> = groups
        .iter()
        .map(|group| {
            let paths: Vec<String> = group.areas.iter().map(Area::shown).collect();
            needs_write(
                &format!("{goal} {}", paths.join(" ")),
                inputs.kind.as_deref(),
            )
        })
        .collect();
    let picks = assign(&groups, &ranked, &writes);
    let mut budget = SIZE_BUDGET;
    for (index, pick) in picks.iter().enumerate() {
        if let Some(candidate) = pick.map(|rank| &ranked[rank])
            && let Some(note) = &candidate.quota_note
        {
            warnings.push(format!(
                "task {} went to {} on low quota ({note}); no agent with room was left",
                index + 1,
                candidate.agent
            ));
        }
    }
    let tasks = groups
        .iter()
        .zip(picks)
        .enumerate()
        .map(|(index, (group, pick))| {
            let others: Vec<String> = groups
                .iter()
                .enumerate()
                .filter(|(other, theirs)| *other != index && theirs.stage == group.stage)
                .flat_map(|(_, theirs)| theirs.areas.iter().map(Area::shown))
                .collect();
            let (files, bytes, partial) = size(inputs.workspace, &group.areas, &mut budget);
            let candidate = pick.map(|rank| (rank, &ranked[rank]));
            let agent = candidate.map(|(_, candidate)| candidate.agent.as_str());
            let prompt = prompt(goal, &group.areas, &others, &group.after);
            let minutes = estimate_minutes(group.areas.len(), prompt.chars().count());
            let basis = format!(
                "{} paths, {} prompt characters",
                group.areas.len(),
                prompt.chars().count()
            );
            let mut reason = match candidate {
                Some((rank, candidate)) => {
                    let mut reason = format!("pick {} of {}", rank + 1, ranked.len());
                    if inputs.avoid.contains(&candidate.agent) {
                        reason.push_str(", your own account, ranked last");
                    } else if rank > 0 {
                        reason.push_str(", spread over the accounts for this stage");
                    }
                    if let Some(note) = &candidate.quota_note {
                        reason.push_str(&format!(", low quota: {note}"));
                    }
                    reason
                }
                None => "no eligible agent; auto routing at dispatch".into(),
            };
            for (name, why) in &inputs.skipped {
                reason.push_str(&format!(", {name} skipped: {why}"));
            }
            if writes[index] {
                for rejected in ranked.iter().filter(|candidate| candidate.intern_only) {
                    reason.push_str(&format!(
                        ", {} skipped: role ceiling is intern, the task needs edits or a shell",
                        rejected.agent
                    ));
                }
            }
            if ordered[index] && ordered.iter().any(|&flag| !flag) {
                reason.push_str(", ordered after the other tasks");
            }
            Task {
                n: index + 1,
                paths: group.areas.iter().map(Area::shown).collect(),
                stage: group.stage,
                after: group.after.clone(),
                agent: agent.map(str::to_owned),
                model: candidate.and_then(|(_, candidate)| candidate.model.clone()),
                reason,
                estimate: Estimate {
                    files,
                    bytes,
                    partial,
                    minutes: Some(minutes),
                    tokens: None,
                    basis,
                },
                read_only: !writes[index],
                prompt,
                job: None,
                dispatched_agent: None,
                error: None,
            }
        })
        .collect();
    Ok(Plan {
        id: new_id(inputs.now),
        created: inputs.now,
        goal: goal.to_owned(),
        tier: inputs.tier,
        kind: inputs.kind,
        warnings,
        tasks,
    })
}

fn new_id(now: DateTime<Utc>) -> String {
    let salt = (now.timestamp_subsec_nanos() ^ std::process::id().rotate_left(16)) & 0xffff;
    format!("{}-{salt:04x}", now.format("%Y%m%d-%H%M%S"))
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 40
        && id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

impl Plan {
    /// The file a plan with this id is saved to, after checking the id.
    pub fn path(room: &Path, id: &str) -> Result<PathBuf> {
        ensure!(valid_id(id), "invalid plan id {id:?}");
        Ok(room.join(DIR).join(format!("{id}.json")))
    }

    /// Writes the plan under the room's plans folder and returns its path.
    pub fn save(&self, room: &Path) -> Result<PathBuf> {
        let path = Self::path(room, &self.id)?;
        fs::create_dir_all(room.join(DIR))?;
        atomic_write(&path, &serde_json::to_vec_pretty(self)?)?;
        Ok(path)
    }

    /// Reads a saved plan by id, with a clear error when it is missing.
    pub fn load(room: &Path, id: &str) -> Result<Self> {
        let path = Self::path(room, id)?;
        let bytes = fs::read(&path).with_context(|| format!("no plan {id} in this room"))?;
        serde_json::from_slice(&bytes).with_context(|| format!("reading {}", path.display()))
    }

    /// Serialize updates to saved plans within the room.
    pub fn lock(room: &Path) -> Result<File> {
        fs::create_dir_all(room.join(DIR))?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(room.join(DIR).join(".lock"))?;
        file.lock_file()?;
        Ok(file)
    }

    /// The saved plan that holds `job` on one of its tasks, if any.
    pub fn holding(room: &Path, job: &str) -> Option<Self> {
        let entries = fs::read_dir(room.join(DIR)).ok()?;
        entries
            .filter_map(|entry| {
                let path = entry.ok()?.path();
                (path.extension()? == "json").then_some(path)
            })
            .filter_map(|path| serde_json::from_slice::<Self>(&fs::read(path).ok()?).ok())
            .find(|plan| {
                plan.tasks
                    .iter()
                    .any(|task| task.job.as_deref() == Some(job))
            })
    }

    /// How many stages the plan's tasks are spread over.
    pub fn stages(&self) -> usize {
        self.tasks.iter().map(|task| task.stage).max().unwrap_or(0)
    }

    /// The proposal as the leader reads it, agents shown by `show`.
    pub fn text(&self, show: impl Fn(&str) -> String) -> String {
        let stages = self.stages();
        let mut text = format!(
            "Plan {}: {} task{} in {stages} stage{}, no model call. Advisory: dispatch it, ask \
             again, or call agents by hand.",
            self.id,
            self.tasks.len(),
            if self.tasks.len() == 1 { "" } else { "s" },
            if stages == 1 { "" } else { "s" },
        );
        for task in &self.tasks {
            let after = if task.after.is_empty() {
                String::new()
            } else {
                let after: Vec<String> = task.after.iter().map(usize::to_string).collect();
                format!(" (after {})", after.join(", "))
            };
            let agent = task.agent.as_deref().map_or("auto".into(), &show);
            let model = task
                .model
                .as_deref()
                .map_or(String::new(), |model| format!(" {model}"));
            text.push_str(&format!(
                "\n{}. {}{after} -> {agent}{model} ({}; {})",
                task.n,
                task.paths.join(", "),
                task.reason,
                task.estimate.line()
            ));
        }
        for warning in &self.warnings {
            text.push_str(&format!("\nNote: {warning}"));
        }
        text
    }
}

/// Where a dispatched task stands, from its job record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    Proposed,
    /// Its earlier overlapping tasks have not all landed.
    Waiting(Vec<usize>),
    Running(String),
    Landed,
    /// Finished without landing: failed, timed out, blocked in the merge queue, cancelled.
    NotLanded(String),
}

impl State {
    /// From a job's status (as `Jobs::status` writes it) and its merge state, if any. A job that
    /// finished without a merge record ran in the shared checkout, so its work is already there.
    pub fn of_job(status: &str, merge: Option<&str>, error: Option<&str>) -> Self {
        match (status, merge) {
            ("done", None | Some("accepted" | "accepted_unverified")) => Self::Landed,
            ("done", Some(merge)) => Self::NotLanded(format!("merge {merge}")),
            ("queued" | "running" | "waiting" | "handoff" | "merging", _) => {
                Self::Running(status.into())
            }
            (other, _) => Self::NotLanded(match error {
                Some(error) => format!("{other}: {}", error.chars().take(200).collect::<String>()),
                None => other.into(),
            }),
        }
    }

    /// Short text for this state, as shown beside a task.
    pub fn label(&self) -> String {
        match self {
            Self::Proposed => "proposed".into(),
            Self::Waiting(tasks) => {
                let tasks: Vec<String> = tasks.iter().map(usize::to_string).collect();
                format!("waiting for task {} to land", tasks.join(", "))
            }
            Self::Running(status) => status.clone(),
            Self::Landed => "landed".into(),
            Self::NotLanded(reason) => format!("did not land ({reason})"),
        }
    }
}

/// The states of a plan's tasks, given the states of their jobs: a task without a job waits for
/// earlier overlapping tasks that have not landed, else it is ready (proposed).
pub fn states(plan: &Plan, job: impl Fn(&str) -> State) -> Vec<State> {
    let mut states: Vec<State> = Vec::with_capacity(plan.tasks.len());
    for task in &plan.tasks {
        let state = match &task.job {
            Some(id) => job(id),
            None => {
                let pending: Vec<usize> = task
                    .after
                    .iter()
                    .copied()
                    .filter(|&n| states.get(n - 1) != Some(&State::Landed))
                    .collect();
                if pending.is_empty() {
                    State::Proposed
                } else {
                    State::Waiting(pending)
                }
            }
        };
        states.push(state);
    }
    states
}

/// The tasks to start by themselves now that `landed` has landed: ordered after it, ready (every
/// earlier overlapping task landed), with no job. A task that never listed `landed` is left
/// to the leader. A task an earlier try refused is tried again only when a task before it lands.
pub fn ready_after(plan: &Plan, states: &[State], landed: usize) -> Vec<usize> {
    plan.tasks
        .iter()
        .zip(states)
        .filter(|(task, state)| {
            **state == State::Proposed && task.job.is_none() && task.after.contains(&landed)
        })
        .map(|(task, _)| task.n)
        .collect()
}

/// One line on the whole plan: all landed, or how many are where.
pub fn summary(plan: &Plan, states: &[State]) -> String {
    let total = states.len();
    let count = |test: fn(&State) -> bool| states.iter().filter(|state| test(state)).count();
    let landed = count(|state| *state == State::Landed);
    if landed == total {
        return format!("Plan {}: all {total} tasks landed.", plan.id);
    }
    let mut parts = vec![format!("{landed} of {total} landed")];
    let running = count(|state| matches!(state, State::Running(_)));
    if running > 0 {
        parts.push(format!("{running} running"));
    }
    let not_landed: Vec<String> = states
        .iter()
        .zip(&plan.tasks)
        .filter(|(state, _)| matches!(state, State::NotLanded(_)))
        .map(|(_, task)| task.n.to_string())
        .collect();
    if !not_landed.is_empty() {
        parts.push(format!(
            "{} did not land (task {})",
            not_landed.len(),
            not_landed.join(", ")
        ));
    }
    let ready = count(|state| *state == State::Proposed);
    if ready > 0 {
        parts.push(format!("{ready} ready to dispatch"));
    }
    let waiting = count(|state| matches!(state, State::Waiting(_)));
    if waiting > 0 {
        parts.push(format!("{waiting} waiting for earlier tasks"));
    }
    format!("Plan {}: {}.", plan.id, parts.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(path: &str) -> Area {
        Area::parse(Path::new("/w"), path).unwrap()
    }

    fn areas(paths: &[&str]) -> Vec<Area> {
        paths.iter().map(|path| area(path)).collect()
    }

    fn shown(groups: &[Group]) -> Vec<(Vec<String>, usize, Vec<usize>)> {
        groups
            .iter()
            .map(|group| {
                (
                    group.areas.iter().map(Area::shown).collect(),
                    group.stage,
                    group.after.clone(),
                )
            })
            .collect()
    }

    fn ranked(names: &[&str]) -> Vec<Ranked> {
        names
            .iter()
            .map(|name| Ranked {
                agent: (*name).into(),
                model: None,
                chairs: None,
                quota_note: None,
                intern_only: false,
            })
            .collect()
    }

    fn now() -> DateTime<Utc> {
        "2026-12-05T12:00:00Z".parse().unwrap()
    }

    #[test]
    fn paths_are_read_relative_to_the_workspace() {
        assert_eq!(area("./src/a.rs/").shown(), "src/a.rs");
        assert_eq!(area("/w/src").shown(), "src");
        assert_eq!(area("src/../docs").shown(), "docs");
        assert_eq!(area(".").shown(), ".");
        assert!(Area::parse(Path::new("/w"), "/elsewhere/x").is_err());
        assert!(Area::parse(Path::new("/w"), "../x").is_err());
        assert!(Area::parse(Path::new("/w"), "  ").is_err());
    }

    #[test]
    fn overlap_is_by_component_not_by_text() {
        assert!(area("src").overlaps(&area("src/a.rs")));
        assert!(area("src/a.rs").overlaps(&area("src")));
        assert!(!area("src/a.rs").overlaps(&area("src/a.rs.bak")));
        assert!(!area("src").overlaps(&area("srcx")));
        assert!(area(".").overlaps(&area("docs")));
    }

    #[test]
    fn three_disjoint_pieces_become_three_parallel_tasks() {
        let groups = split(areas(&["crates/a", "crates/b/lib.rs", "docs"]), 4);
        assert_eq!(
            shown(&groups),
            [
                (vec!["crates/a".to_owned()], 1, vec![]),
                (vec!["crates/b/lib.rs".to_owned()], 1, vec![]),
                (vec!["docs".to_owned()], 1, vec![]),
            ]
        );
    }

    #[test]
    fn overlapping_pieces_are_ordered_and_duplicates_merged() {
        let groups = split(
            areas(&["src", "docs", "src/a.rs", "./docs", "src/a.rs/x"]),
            8,
        );
        assert_eq!(
            shown(&groups),
            [
                (vec!["src".to_owned()], 1, vec![]),
                (vec!["docs".to_owned()], 1, vec![]),
                (vec!["src/a.rs".to_owned()], 2, vec![1]),
                (vec!["src/a.rs/x".to_owned()], 3, vec![1, 3]),
            ]
        );
    }

    #[test]
    fn extra_pieces_merge_by_deepest_common_folder() {
        let groups = split(
            areas(&["a/x/1.rs", "b/2.rs", "a/x/3.rs", "a/y.rs", "b/4.rs"]),
            2,
        );
        assert_eq!(
            shown(&groups),
            [
                (
                    vec![
                        "a/x/1.rs".to_owned(),
                        "a/x/3.rs".to_owned(),
                        "a/y.rs".to_owned()
                    ],
                    1,
                    vec![]
                ),
                (vec!["b/2.rs".to_owned(), "b/4.rs".to_owned()], 1, vec![]),
            ]
        );
        assert_eq!(split(areas(&["a", "b", "c"]), 1).len(), 1);
    }

    #[test]
    fn agents_spread_within_a_stage_and_respect_chairs() {
        let groups = split(areas(&["a", "b", "c", "a/x"]), 8);
        let picks = assign(&groups, &ranked(&["opencode", "codex", "agy"]), &[true; 4]);
        // Three disjoint tasks on three agents; the later stage starts over at the best.
        assert_eq!(picks, [Some(0), Some(1), Some(2), Some(0)]);
        let mut capped = ranked(&["opencode", "codex"]);
        capped[1].chairs = Some(1);
        let picks = assign(&split(areas(&["a", "b", "c", "d"]), 8), &capped, &[true; 4]);
        assert_eq!(picks, [Some(0), Some(1), Some(0), Some(0)]);
        assert_eq!(assign(&groups, &[], &[true; 4]), [None, None, None, None]);
    }

    #[test]
    fn limited_agents_get_no_task_while_another_agent_is_free() {
        let mut list = ranked(&["codex", "opencode"]);
        list[0].quota_note = Some("5-hour window full".into());
        let picks = assign(&split(areas(&["a", "b", "c"]), 8), &list, &[true; 3]);
        assert_eq!(picks, [Some(1), Some(1), Some(1)]);

        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<String> = ["a", "b", "c"].map(str::to_owned).into();
        let plan = propose(inputs(dir.path(), &paths, list)).unwrap();
        assert!(
            plan.tasks
                .iter()
                .all(|task| task.agent.as_deref() == Some("opencode"))
        );
    }

    #[test]
    fn all_limited_still_plans_and_each_task_names_the_quota() {
        let mut list = ranked(&["codex", "opencode"]);
        list[0].quota_note = Some("5-hour window full".into());
        list[1].quota_note = Some("weekly share used up".into());
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<String> = ["a", "b"].map(str::to_owned).into();
        let plan = propose(inputs(dir.path(), &paths, list)).unwrap();
        assert_eq!(plan.tasks.len(), 2);
        for task in &plan.tasks {
            assert!(task.agent.is_some());
            assert!(
                task.reason.contains("low quota")
                    && (task.reason.contains("5-hour window full")
                        || task.reason.contains("weekly share used up")),
                "{}",
                task.reason
            );
        }
        assert!(plan.warnings.iter().any(|w| w.contains("low quota")));
    }

    #[test]
    fn prompt_names_its_part_and_the_others() {
        let text = prompt(
            " Rename the setting ",
            &areas(&["src/a.rs"]),
            &["docs".into()],
            &[],
        );
        assert!(text.starts_with("Rename the setting\n\nYour part of this goal: src/a.rs."));
        assert!(text.contains("Other agents handle docs"));
        assert!(text.contains("do not make it"));
        let others: Vec<String> = (0..12).map(|n| format!("p{n}")).collect();
        let text = prompt("goal", &areas(&["x"]), &others, &[1]);
        assert!(text.contains("p9 and 2 more paths"));
        assert!(text.contains("already landed"));
    }

    fn inputs<'a>(workspace: &'a Path, paths: &'a [String], ranked: Vec<Ranked>) -> Inputs<'a> {
        Inputs {
            goal: "Add logging",
            paths,
            workspace,
            max_tasks: 4,
            tier: None,
            kind: None,
            ranked,
            route_error: None,
            avoid: Vec::new(),
            skipped: Vec::new(),
            history: &[],
            costs: &[],
            now: now(),
        }
    }

    #[test]
    fn propose_sizes_tasks_and_warns_instead_of_failing() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::create_dir_all(dir.path().join("a/target"))?;
        fs::write(dir.path().join("a/one.rs"), "0123456789")?;
        fs::write(dir.path().join("a/target/big"), vec![0; 4096])?;
        fs::write(dir.path().join("b.rs"), "01234")?;
        let paths: Vec<String> = ["a", "b.rs", "new.rs", "/outside/x"]
            .map(str::to_owned)
            .into();
        let mut inputs = inputs(dir.path(), &paths, ranked(&["claude", "codex"]));
        inputs.avoid = vec!["claude".into()];
        let plan = propose(inputs)?;
        assert_eq!(plan.tasks.len(), 3);
        assert_eq!(
            (plan.tasks[0].estimate.files, plan.tasks[0].estimate.bytes),
            (1, 10)
        );
        assert_eq!(plan.tasks[1].estimate.bytes, 5);
        // The leader's own account is ranked last, so the first task goes elsewhere.
        assert_eq!(plan.tasks[0].agent.as_deref(), Some("codex"));
        assert_eq!(plan.tasks[1].agent.as_deref(), Some("claude"));
        assert!(plan.tasks[1].reason.contains("your own account"));
        assert!(
            plan.warnings
                .iter()
                .any(|w| w.contains("new.rs does not exist"))
        );
        assert!(
            plan.warnings
                .iter()
                .any(|w| w.contains("outside the workspace"))
        );
        assert!(
            plan.tasks[0]
                .prompt
                .contains("Other agents handle b.rs, new.rs")
        );
        let text = plan.text(str::to_owned);
        assert!(text.contains("3 tasks in 1 stage"), "{text}");
        assert!(text.contains("1. a -> codex"), "{text}");

        let paths = vec!["a".to_owned()];
        let mut failed = self::inputs(dir.path(), &paths, Vec::new());
        failed.route_error = Some("no eligible installed adapter".into());
        let plan = propose(failed)?;
        assert_eq!(plan.tasks[0].agent, None);
        assert!(plan.warnings[0].contains("auto routing"));

        let none = vec!["../x".to_owned()];
        assert!(propose(self::inputs(dir.path(), &none, Vec::new())).is_err());
        let mut empty = self::inputs(dir.path(), &paths, Vec::new());
        empty.goal = "  ";
        assert!(propose(empty).is_err());
        Ok(())
    }

    #[test]
    fn plans_round_trip_and_reject_bad_ids() -> Result<()> {
        let room = tempfile::tempdir()?;
        let workspace = tempfile::tempdir()?;
        let paths = vec!["a".to_owned(), "b".to_owned()];
        let plan = propose(inputs(workspace.path(), &paths, ranked(&["codex"])))?;
        assert!(valid_id(&plan.id), "{}", plan.id);
        plan.save(room.path())?;
        assert_eq!(Plan::load(room.path(), &plan.id)?, plan);
        assert!(Plan::load(room.path(), "../x").is_err());
        assert!(Plan::load(room.path(), "missing").is_err());
        drop(Plan::lock(room.path())?);
        Ok(())
    }

    #[test]
    fn states_wait_for_earlier_overlapping_tasks_and_summarize() -> Result<()> {
        let workspace = tempfile::tempdir()?;
        let paths: Vec<String> = ["a", "b", "a/x"].map(str::to_owned).into();
        let mut plan = propose(inputs(workspace.path(), &paths, ranked(&["codex"])))?;
        let job = |id: &str| match id {
            "j1" => State::of_job("merging", None, None),
            "j2" => State::of_job("done", Some("accepted"), None),
            _ => State::of_job("blocked", Some("conflict"), Some("conflict in a/x")),
        };
        let states = super::states(&plan, job);
        assert_eq!(
            states,
            [State::Proposed, State::Proposed, State::Waiting(vec![1])]
        );
        assert!(summary(&plan, &states).contains("2 ready to dispatch, 1 waiting"));
        plan.tasks[0].job = Some("j1".into());
        plan.tasks[1].job = Some("j2".into());
        let states = super::states(&plan, job);
        assert_eq!(states[0], State::Running("merging".into()));
        assert_eq!(states[2], State::Waiting(vec![1]));
        plan.tasks[0].job = Some("j2".into());
        plan.tasks[2].job = Some("j3".into());
        let states = super::states(&plan, job);
        assert_eq!(
            summary(&plan, &states),
            format!("Plan {}: 2 of 3 landed, 1 did not land (task 3).", plan.id)
        );
        plan.tasks[2].job = Some("j2".into());
        let states = super::states(&plan, job);
        assert_eq!(
            summary(&plan, &states),
            format!("Plan {}: all 3 tasks landed.", plan.id)
        );
        assert_eq!(
            State::of_job("done", None, None),
            State::Landed,
            "a shared-checkout job has nothing to merge"
        );
        assert_eq!(
            State::of_job("failed", None, Some("boom")).label(),
            "did not land (failed: boom)"
        );
        Ok(())
    }

    #[test]
    fn landing_makes_only_the_tasks_ordered_after_it_ready() -> Result<()> {
        let room = tempfile::tempdir()?;
        let workspace = tempfile::tempdir()?;
        let paths: Vec<String> = ["a", "b", "a/x"].map(str::to_owned).into();
        let mut plan = propose(inputs(workspace.path(), &paths, ranked(&["codex"])))?;
        let landed = |_: &str| State::Landed;
        // Task 1 has no job: task 3 waits, and tasks 1 and 2 never list a task before them.
        let states = super::states(&plan, landed);
        assert!(ready_after(&plan, &states, 1).is_empty());
        assert!(ready_after(&plan, &states, 2).is_empty());
        // Task 1 running: task 3 is not ready yet.
        plan.tasks[0].job = Some("j1".into());
        let running = |_: &str| State::Running("running".into());
        let states = super::states(&plan, running);
        assert!(ready_after(&plan, &states, 1).is_empty());
        // Landed: it is ready, once. A started task is left alone.
        let states = super::states(&plan, landed);
        assert_eq!(ready_after(&plan, &states, 1), [3]);
        // A refused try leaves it ready for the next landing.
        plan.tasks[2].error = Some("claude is limited".into());
        assert_eq!(ready_after(&plan, &states, 1), [3]);
        plan.tasks[2].job = Some("j3".into());
        let states = super::states(&plan, landed);
        assert!(ready_after(&plan, &states, 1).is_empty());
        // The plan is found by the job on one of its tasks.
        plan.save(room.path())?;
        let found = Plan::holding(room.path(), "j3").context("plan of j3")?;
        assert_eq!(found.id, plan.id);
        assert!(Plan::holding(room.path(), "other").is_none());
        Ok(())
    }
    #[test]
    fn skipped_agents_are_named_in_each_task() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let paths: Vec<String> = ["a", "b"].map(str::to_owned).into();
        let mut input = inputs(dir.path(), &paths, ranked(&["codex"]));
        input.skipped = vec![("claude2".into(), "weekly share used".into())];
        let plan = propose(input)?;
        for task in &plan.tasks {
            assert_eq!(task.agent.as_deref(), Some("codex"));
            assert!(
                task.reason.contains("claude2 skipped: weekly share used"),
                "{}",
                task.reason
            );
        }
        let text = plan.text(str::to_owned);
        assert!(
            text.contains("claude2 skipped: weekly share used"),
            "{text}"
        );
        Ok(())
    }

    #[test]
    fn intern_agents_only_take_read_only_tasks() -> Result<()> {
        let mut list = ranked(&["agy", "codex"]);
        list[0].intern_only = true;
        let groups = split(areas(&["a", "b"]), 8);
        assert_eq!(assign(&groups, &list, &[true, true]), [Some(1), Some(1)]);
        assert_eq!(assign(&groups, &list, &[false, true]), [Some(0), Some(1)]);
        // Only an intern agent exists: an editing task gets none, a review gets it.
        let only = vec![list[0].clone()];
        assert_eq!(assign(&groups, &only, &[true, false]), [None, Some(0)]);

        assert!(needs_write("Rename the setting", None));
        assert!(!needs_write("Run cargo test and fix it", Some("review")));
        assert!(!needs_write("Review the module and report", None));
        assert!(needs_write("Review it and fix the bugs", None));
        assert!(needs_write("Do the thing", None));

        let dir = tempfile::tempdir()?;
        let paths = vec!["a".to_owned()];
        let mut input = inputs(dir.path(), &paths, list.clone());
        input.kind = Some("review".into());
        let plan = propose(input)?;
        assert!(plan.tasks[0].read_only);
        assert_eq!(plan.tasks[0].agent.as_deref(), Some("agy"));
        let plan = propose(inputs(dir.path(), &paths, list))?;
        assert!(!plan.tasks[0].read_only);
        assert_eq!(plan.tasks[0].agent.as_deref(), Some("codex"));
        assert!(
            plan.tasks[0]
                .reason
                .contains("agy skipped: role ceiling is intern"),
            "{}",
            plan.tasks[0].reason
        );
        Ok(())
    }

    #[test]
    fn shared_module_tasks_wait_for_the_others() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let paths: Vec<String> = ["shared/util.rs", "a", "b"].map(str::to_owned).into();
        let plan = propose(inputs(dir.path(), &paths, ranked(&["codex"])))?;
        let order: Vec<&str> = plan.tasks.iter().map(|t| t.paths[0].as_str()).collect();
        assert_eq!(order, ["a", "b", "shared/util.rs"]);
        assert!(plan.tasks[0].after.is_empty() && plan.tasks[1].after.is_empty());
        assert_eq!(plan.tasks[2].after, [1, 2]);
        assert_eq!(plan.tasks[2].stage, 2);
        let states = super::states(&plan, |_| State::Landed);
        assert_eq!(states[2], State::Waiting(vec![1, 2]));

        let mut input = inputs(dir.path(), &paths, ranked(&["codex"]));
        input.goal = "Rename the setting and move the files";
        let plan = propose(input)?;
        assert!(plan.tasks.iter().all(|task| task.after.is_empty()));

        assert!(ordered_reason("Rewrite history of the branch", &[]).is_some());
        assert!(ordered_reason("Add logging", &areas(&["src"])).is_none());
        Ok(())
    }

    #[test]
    fn estimates_follow_the_task_size() -> Result<()> {
        assert_eq!(estimate_minutes(1, 40), 3.6);
        assert_eq!(estimate_minutes(0, 0), 3.0);
        assert_eq!(estimate_minutes(500, 1_000_000), 90.0);
        assert!(estimate_minutes(10, 2_000) > estimate_minutes(1, 100));
        let dir = tempfile::tempdir()?;
        let paths = vec!["a.rs".to_owned()];
        let plan = propose(inputs(dir.path(), &paths, ranked(&["codex"])))?;
        let estimate = &plan.tasks[0].estimate;
        assert!(estimate.minutes.is_some_and(|m| (3.0..=10.0).contains(&m)));
        assert_eq!(estimate.tokens, None);
        assert!(plan.text(str::to_owned).contains("min"));
        Ok(())
    }
}
