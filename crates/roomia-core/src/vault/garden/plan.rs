use super::*;

// ---------------------------------------------------------------------------------------------
// Plan summary (the Memory tab's "Refresh notes with AI" card)
// ---------------------------------------------------------------------------------------------

/// The notes [`Vault::garden_plan_selected`] takes; the default is both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GardenSelection {
    /// Empty notes: `stub`s, never written ([`BatchItem::refresh`] is false).
    pub empty: bool,
    /// Stale notes: written and queued again ([`BatchItem::refresh`] is true).
    pub stale: bool,
}

impl Default for GardenSelection {
    fn default() -> Self {
        Self {
            empty: true,
            stale: true,
        }
    }
}

/// The packet size of one batch, measured by [`Vault::garden_costs`], so the estimate for the
/// first `k` notes of it needs no new packet.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BatchCost {
    /// Characters of the packet's head ([`Vault::garden_packet`] before its notes line).
    pub head: usize,
    /// Characters each note adds, in batch order (its blank line included; for a refresh sent
    /// in chunks, every chunk's packet less the one head and notes line counted once).
    pub items: Vec<usize>,
    /// Note-writing calls each note makes: 1, or one per diff chunk of a chunked refresh.
    pub calls: Vec<usize>,
}

impl BatchCost {
    /// What [`estimate_tokens`] gives for the packet of the batch's first `notes` notes, the
    /// packet [`Batch::only`] of those notes builds. 0 for no notes: no call is made.
    pub fn estimate(&self, notes: usize) -> u64 {
        let notes = notes.min(self.items.len());
        if notes == 0 {
            return 0;
        }
        let len = self.head + notes_line(notes).len() + self.items[..notes].iter().sum::<usize>();
        let calls: usize = (0..notes)
            .map(|index| self.calls.get(index).copied().unwrap_or(1))
            .sum();
        estimate_from_len(len, calls)
    }

    /// [`Self::estimate`] for the batch's notes at `picked` (indexes into `items`), the packet
    /// [`Batch::only`] of those notes builds. 0 for none.
    pub fn estimate_of(&self, picked: &[usize]) -> u64 {
        let picked: Vec<usize> = picked
            .iter()
            .copied()
            .filter(|&index| index < self.items.len())
            .collect();
        if picked.is_empty() {
            return 0;
        }
        let len = self.head
            + notes_line(picked.len()).len()
            + picked.iter().map(|&index| self.items[index]).sum::<usize>();
        let calls: usize = picked
            .iter()
            .map(|&index| self.calls.get(index).copied().unwrap_or(1))
            .sum();
        estimate_from_len(len, calls)
    }
}

// ---------------------------------------------------------------------------------------------
// Order (refresh and review take notes in it)
// ---------------------------------------------------------------------------------------------

/// Where a note stands in the order refresh ([`take_notes`]) and review
/// ([`Vault::review_plan`]) take notes in; see [`order_notes`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NoteAge {
    /// The note's path inside the vault.
    pub note: String,
    /// Group 1: its anchored source changed after the note was last written or reviewed, or
    /// the note is under `[vault] critical_paths`.
    pub first: bool,
    /// Unix seconds of the last write or the last review, whichever is later; 0 when neither
    /// is known (the oldest).
    pub touched: i64,
}

/// The age of `note`: `written` is the last commit of the note in the vault, `reviewed` its
/// last review, `changed` the last commit of its `source` in the project (all Unix seconds).
/// `critical` are `[vault] critical_paths`: a vault path prefix, or a folder of the source.
pub fn note_age(
    note: &str,
    source: Option<&str>,
    written: Option<i64>,
    reviewed: Option<i64>,
    changed: Option<i64>,
    critical: &[String],
) -> NoteAge {
    let touched = written.max(reviewed).unwrap_or(0);
    let critical = critical.iter().any(|path| {
        let path = path.trim_end_matches('/');
        !path.is_empty() && (under(note, path) || source.is_some_and(|source| under(source, path)))
    });
    NoteAge {
        note: note.to_owned(),
        first: critical || changed.is_some_and(|changed| changed > touched),
        touched,
    }
}

/// The order both refresh and review take notes in, as indexes into `ages`: group 1 (source
/// changed since the last write or review, or critical) before group 2 (all others), the oldest
/// first inside each group; notes of the same group and age keep their order in `ages`. A count
/// N takes the first N of this list.
pub fn order_notes(ages: &[NoteAge]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..ages.len()).collect();
    // `sort_by_key` is stable: ties keep their order.
    order.sort_by_key(|&index| (!ages[index].first, ages[index].touched));
    order
}

/// The notes of `batches` in [`order_notes`] order as `(batch, item)` indexes. A note `ages`
/// does not name counts as group 2, newest, so it comes last in plan order.
pub fn plan_order(batches: &[Batch], ages: &[NoteAge]) -> Vec<(usize, usize)> {
    let known: BTreeMap<&str, &NoteAge> = ages.iter().map(|age| (age.note.as_str(), age)).collect();
    let mut places = Vec::new();
    let mut aligned = Vec::new();
    for (batch_index, batch) in batches.iter().enumerate() {
        for (item_index, item) in batch.items.iter().enumerate() {
            places.push((batch_index, item_index));
            aligned.push(known.get(item.note.as_str()).map_or_else(
                || NoteAge {
                    note: item.note.clone(),
                    first: false,
                    touched: i64::MAX,
                },
                |age| (*age).clone(),
            ));
        }
    }
    order_notes(&aligned)
        .into_iter()
        .map(|index| places[index])
        .collect()
}

/// The last commit time of each path in a `git log --format=%x01%ct --name-only` output (newest
/// commit first, so a path's first sighting is its last change).
pub(super) fn parse_last_commits(log: &str) -> BTreeMap<String, i64> {
    let mut out = BTreeMap::new();
    let mut at = None;
    for line in log.lines() {
        if let Some(time) = line.strip_prefix('\u{1}') {
            at = time.trim().parse::<i64>().ok();
        } else if let Some(at) = at
            && !line.trim().is_empty()
        {
            out.entry(line.to_owned()).or_insert(at);
        }
    }
    out
}

/// Source paths passed to `git log` as pathspecs; more and the whole history is read.
const LOG_PATHSPECS: usize = 500;

impl Vault {
    /// The [`NoteAge`] of each `(vault path, source)` in `notes`, in the same order: one `git
    /// log` in the vault, one in the project and `vault-reviews.jsonl`. Calls no agent.
    pub fn note_ages(&self, notes: &[(String, Option<String>)]) -> Vec<NoteAge> {
        let times = self.note_times(notes);
        notes
            .iter()
            .map(|(note, source)| times.age(note, source.as_deref()))
            .collect()
    }

    /// The commit and review times [`Vault::note_ages`] reads.
    pub(super) fn note_times(&self, notes: &[(String, Option<String>)]) -> NoteTimes {
        let written =
            output(
                self.vault_git()
                    .args(["log", "--relative", "--format=%x01%ct", "--name-only"]),
            )
            .map(|out| parse_last_commits(&String::from_utf8_lossy(&out)))
            .unwrap_or_default();
        let sources: BTreeSet<&str> = notes
            .iter()
            .filter_map(|(_, source)| source.as_deref())
            .collect();
        let mut project = project_git(&self.workspace);
        project.args(["log", "--relative", "--format=%x01%ct", "--name-only"]);
        if sources.len() <= LOG_PATHSPECS {
            project.arg("--").args(&sources);
        }
        let changed = if sources.is_empty() {
            BTreeMap::new()
        } else {
            output(&mut project)
                .map(|out| parse_last_commits(&String::from_utf8_lossy(&out)))
                .unwrap_or_default()
        };
        NoteTimes {
            written,
            changed,
            reviewed: last_reviews(self.room_dir()),
            critical: self.critical_paths(),
        }
    }

    /// The ages of every note of `batches`, for [`take_notes`] and [`GardenPlan::order`].
    pub fn plan_ages(&self, batches: &[Batch]) -> Vec<NoteAge> {
        let notes: Vec<(String, Option<String>)> = batches
            .iter()
            .flat_map(|batch| &batch.items)
            .map(|item| (item.note.clone(), item.source.clone()))
            .collect();
        self.note_ages(&notes)
    }
}

/// Last commit of each vault note and project file, last review of each note, and `[vault]
/// critical_paths`.
pub(super) struct NoteTimes {
    pub(super) written: BTreeMap<String, i64>,
    changed: BTreeMap<String, i64>,
    pub(super) reviewed: BTreeMap<String, i64>,
    critical: Vec<String>,
}

impl NoteTimes {
    pub(super) fn changed(&self, source: Option<&str>) -> Option<i64> {
        self.changed.get(source?).copied()
    }

    pub(super) fn age(&self, note: &str, source: Option<&str>) -> NoteAge {
        note_age(
            note,
            source,
            self.written.get(note).copied(),
            self.reviewed.get(note).copied(),
            self.changed(source),
            &self.critical,
        )
    }
}

/// The time of each reviewed note's last review in `room` (Unix seconds; 0 for a line without
/// time).
fn last_reviews(room: &Path) -> BTreeMap<String, i64> {
    let mut out: BTreeMap<String, i64> = BTreeMap::new();
    for review in super::metrics::reviews(room) {
        let at = review.at.map_or(0, |at| at.timestamp());
        let slot = out.entry(review.note).or_insert(at);
        *slot = (*slot).max(at);
    }
    out
}

/// Everything the refresh card needs, computed once off the UI thread; [`garden_summary`] then
/// answers for any count without reading a file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GardenPlan {
    /// One per batch of [`Vault::garden_plan`], in plan order.
    pub costs: Vec<BatchCost>,
    /// Tokens the garden spent today (`spent_on`).
    pub spent: u64,
    /// `[vault] garden_daily_tokens`.
    pub limit: u64,
    /// Enabled agents listing `routes = ["vault"]`.
    pub agents: Vec<String>,
    /// The notes as `(batch, item)` in the order a count takes them ([`plan_order`]); empty is
    /// plan order.
    pub order: Vec<(usize, usize)>,
    /// Notes of the plan already written and queued again; the others are stubs.
    pub refresh: usize,
}

/// The plan for the first `count` notes, as [`garden_summary`] reports it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GardenSummary {
    /// Notes that would be written: `count`, capped at the plan's notes.
    pub notes: usize,
    /// Calls (batches, the last one perhaps partial).
    pub batches: usize,
    /// Estimated tokens of those calls (first attempts; retries are not counted).
    pub tokens: u64,
    /// Today's budget left after these tokens; 0 when over.
    pub budget_left: u64,
    /// The estimate is above today's budget left.
    pub over_budget: bool,
    pub agents: Vec<String>,
}

impl GardenPlan {
    /// Notes the plan holds (every stub and queued note).
    pub fn notes(&self) -> usize {
        self.costs.iter().map(|cost| cost.items.len()).sum()
    }

    /// Today's budget not spent yet.
    pub fn left_today(&self) -> u64 {
        self.limit.saturating_sub(self.spent)
    }

    /// The notes as `(batch, item)` in the order a count takes them: [`Self::order`] when it
    /// names every note, plan order otherwise.
    pub fn ordered(&self) -> Vec<(usize, usize)> {
        if self.order.len() == self.notes() {
            return self.order.clone();
        }
        self.costs
            .iter()
            .enumerate()
            .flat_map(|(batch, cost)| (0..cost.items.len()).map(move |item| (batch, item)))
            .collect()
    }

    /// The largest count whose estimate fits today's budget left, never above [`Self::notes`].
    pub fn fitting_count(&self) -> usize {
        let left = self.left_today();
        let order = self.ordered();
        // Each note adds to the estimate, so the counts that fit are a prefix: search it.
        let (mut low, mut high) = (0, order.len());
        while low < high {
            let middle = (low + high).div_ceil(2);
            if order_tokens(&self.costs, &order[..middle]) <= left {
                low = middle;
            } else {
                high = middle - 1;
            }
        }
        low
    }
}

/// Tokens of the calls the notes at `picked` make: one call per batch they fall in.
fn order_tokens(costs: &[BatchCost], picked: &[(usize, usize)]) -> u64 {
    picked_by_batch(picked)
        .iter()
        .filter_map(|(batch, items)| Some(costs.get(*batch)?.estimate_of(items)))
        .sum()
}

/// `picked` grouped by batch, item indexes ascending.
fn picked_by_batch(picked: &[(usize, usize)]) -> BTreeMap<usize, Vec<usize>> {
    let mut out: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for &(batch, item) in picked {
        out.entry(batch).or_default().push(item);
    }
    for items in out.values_mut() {
        items.sort_unstable();
    }
    out
}

/// The summary of refreshing the first `count` notes of `plan` in [`GardenPlan::ordered`]
/// order, one call per batch they fall in. Pure: reads and prints nothing.
pub fn garden_summary(plan: &GardenPlan, count: usize) -> GardenSummary {
    let order = plan.ordered();
    let picked = &order[..count.min(order.len())];
    let tokens = order_tokens(&plan.costs, picked);
    let left = plan.left_today();
    GardenSummary {
        notes: picked.len(),
        batches: picked_by_batch(picked).len(),
        tokens,
        budget_left: left.saturating_sub(tokens),
        over_budget: tokens > left,
        agents: plan.agents.clone(),
    }
}

/// The enabled agents listing `routes = ["vault"]` in the room's routing.toml, the ones a
/// garden call may route to.
pub fn gardeners(settings: &crate::route::Settings) -> Vec<String> {
    settings
        .agents()
        .filter(|agent| {
            settings.routes(agent).iter().any(|kind| kind == ROUTE_KIND)
                && settings
                    .ranking(agent)
                    .is_some_and(|(_, enabled, _)| enabled)
        })
        .map(str::to_owned)
        .collect()
}

/// Batches that start by themselves: for each source folder with [`AUTO_BATCH_NOTES`] or more
/// queued file or module notes, the folder's first batch holding a queued note. At most
/// `parallel` (`garden.max_parallel`) and `free_chairs` batches start, and their `estimate`s fit
/// in `tokens_left` of the day's budget ([`DEFAULT_DAILY_TOKENS`] unless set). Stubs nobody
/// queued do not count.
pub fn auto_batches(
    batches: &[Batch],
    parallel: usize,
    free_chairs: usize,
    tokens_left: u64,
    estimate: &dyn Fn(&Batch) -> u64,
) -> Vec<Batch> {
    // Queued file and module notes per source folder, over all batches of that folder.
    let mut queued: BTreeMap<&str, usize> = BTreeMap::new();
    for batch in batches {
        for item in &batch.items {
            if matches!(item.kind, Kind::File | Kind::Module) && item.priority <= PRIORITY_STUB {
                *queued.entry(batch.group.as_str()).or_default() += 1;
            }
        }
    }
    let mut seats = parallel.min(free_chairs);
    let mut left = tokens_left;
    let mut started = Vec::new();
    for (group, count) in queued {
        if count < AUTO_BATCH_NOTES || seats == 0 {
            continue;
        }
        let Some(batch) = batches.iter().find(|batch| {
            batch.group == group
                && batch
                    .items
                    .iter()
                    .any(|item| item.priority <= PRIORITY_STUB)
        }) else {
            continue;
        };
        let cost = estimate(batch);
        if cost > left {
            continue;
        }
        left -= cost;
        seats -= 1;
        started.push(batch.clone());
    }
    started
}

/// The first `count` notes of `batches` in [`order_notes`] order (by `ages`; with no ages, plan
/// order), so exactly `count` notes are sent (fewer when the plan holds fewer). Each batch keeps
/// the taken notes in its own order and its id ([`Batch::only`] when part of it is taken); the
/// batches come in the order of their first taken note.
pub fn take_notes(batches: &[Batch], ages: &[NoteAge], count: usize) -> Vec<Batch> {
    let order = plan_order(batches, ages);
    let picked = &order[..count.min(order.len())];
    let mut firsts: Vec<usize> = Vec::new();
    for &(batch, _) in picked {
        if !firsts.contains(&batch) {
            firsts.push(batch);
        }
    }
    let by_batch = picked_by_batch(picked);
    firsts
        .into_iter()
        .map(|index| {
            let batch = &batches[index];
            let items = &by_batch[&index];
            if items.len() == batch.items.len() {
                return batch.clone();
            }
            let notes: Vec<String> = items
                .iter()
                .map(|&item| batch.items[item].note.clone())
                .collect();
            let mut part = batch.only(&notes);
            part.id = batch.id.clone();
            part
        })
        .collect()
}
