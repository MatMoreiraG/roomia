# `roomia-core/src/plan.rs` – Maintainer Overview

## Purpose
The *planner* splits a high‑level goal into a set of independent **tasks** that can be dispatched to agents. It groups file/folder paths, orders overlapping tasks, estimates effort, and produces a persistent `Plan` JSON file.

## Main Flow
1. **Validate inputs** – `propose` checks goal length, number of paths (`MAX_PATHS`), and `max_tasks`.
2. **Parse paths** – each raw path is turned into an `Area` (`Area::parse`). Invalid or outside‑workspace paths become warnings.
3. **Group pieces** – `split` creates `Group`s, merging the deepest common folders until the number of groups ≤ `max_tasks`.
4. **Determine ordering** – `ordered_reason` marks tasks that must run after others (e.g., rewrite history, shared module paths). `order_last` moves such tasks to the end and updates `after`/`stage`.
5. **Assign agents** – `assign` picks a ranked agent for each group respecting:
   * write vs. read‑only (`needs_write`).
   * `chairs` limits, quota notes, and intern‑only ceilings.
6. **Size estimation** – `size` walks each group's paths (budgeted by `SIZE_BUDGET`) to count files/bytes and detect budget overflow.
7. **Build `Task`s** – for each group we compute:
   * `paths` (human‑readable), `stage`, `after`.
   * `agent`/`model` from the chosen `Ranked`.
   * `estimate` via `estimate_minutes` and `size` results.
   * `prompt` via `prompt` (includes other agents’ paths and ordering notes).
   * `read_only` flag from `needs_write`.
   * `reason` string describing the assignment and any skips.
8. **Create `Plan`** – includes `id`, timestamps, warnings, and the list of `Task`s.
9. **Persistence** – `Plan::save` writes the JSON to `<room>/plans/<id>.json`; `Plan::load`, `Plan::lock`, `Plan::holding`, `Plan::stages`, `Plan::text` provide read‑only utilities.
10. **Runtime helpers** – `states`, `ready_after`, `summary` compute the current state of a plan given job outcomes.

## Important Types & Functions
- Constants: `MAX_PATHS`, `MAX_TASKS`, `MAX_GOAL_CHARS`, `SIZE_BUDGET`, `DIR`.
- `struct Area` – normalized workspace path components; methods `parse`, `overlaps`, `shown`, `parts`, `on_disk`.
- `struct Group` – a set of `Area`s with `stage` and `after` dependencies.
- Functions:
  - `fn split(areas: Vec<Area>, max_tasks: usize) -> Vec<Group>`
  - `fn assign(groups: &[Group], ranked: &[Ranked], writes: &[bool]) -> Vec<Option<usize>>`
  - `fn needs_write(text: &str, kind: Option<&str>) -> bool`
  - `fn ordered_reason(goal: &str, areas: &[Area]) -> Option<&'static str>`
  - `fn order_last(groups: Vec<Group>, ordered: &[bool]) -> (Vec<Group>, Vec<bool>)`
  - `fn estimate_minutes(paths: usize, prompt_chars: usize) -> f64`
- `struct Estimate` – size and timing estimate for a task.
- `struct Ranked` – a candidate agent from routing (fields `agent`, `model`, `chairs`, `quota_note`, `intern_only`).
- `struct Task` – the persisted unit of work (fields `n`, `paths`, `stage`, `after`, `agent`, `model`, `reason`, `estimate`, `read_only`, `prompt`, `job`, `dispatched_agent`, `error`).
- `struct Plan` – the full plan (fields `id`, `created`, `goal`, `tier`, `kind`, `warnings`, `tasks`).
- `impl Plan`
  - `fn path(room: &Path, id: &str) -> Result<PathBuf>`
  - `fn save(&self, room: &Path) -> Result<PathBuf>`
  - `fn load(room: &Path, id: &str) -> Result<Self>`
  - `fn lock(room: &Path) -> Result<File>`
  - `fn holding(room: &Path, job: &str) -> Option<Self>`
  - `fn stages(&self) -> usize`
  - `fn text(&self, show: impl Fn(&str) -> String) -> String`
- Runtime helpers:
  - `fn states(plan: &Plan, job: impl Fn(&str) -> State) -> Vec<State>`
  - `fn ready_after(plan: &Plan, states: &[State], landed: usize) -> Vec<usize>`
  - `fn summary(plan: &Plan, states: &[State]) -> String`

## What It Refuses & Why
- **Empty goal**: `propose` fails when the goal is empty after trimming.
- **No paths, or more than `MAX_PATHS`**: at least one file or folder is needed to split the work.
- **Invalid `max_tasks`**: it must be between 1 and `MAX_TASKS`.
- **Unusable paths**: a path outside the workspace becomes a warning. If no usable path is left, `propose` fails and lists the warnings.
- **Invalid plan id**: rejected before it is used as a file name.

When `assign` finds no agent for a group, the plan is still made and that task has no `agent`.

## Example Caller
```rust
fn plan_logging(room: &Path, workspace: &Path, ranked: Vec<Ranked>) -> Result<()> {
    let paths = vec!["src/lib.rs".to_owned(), "src/util.rs".to_owned()];
    let plan = propose(Inputs {
        goal: "Add logging to both modules",
        paths: &paths,
        workspace,
        max_tasks: 2,
        tier: None,
        kind: None,
        ranked,
        route_error: None,
        avoid: vec![],
        skipped: vec![],
        history: &[],
        costs: &[],
        now: Utc::now(),
    })?;
    plan.save(room)?;
    println!("{}", plan.text(|agent| agent.to_owned()));
    Ok(())
}
```
