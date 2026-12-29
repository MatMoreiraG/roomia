use super::*;

// ---------------------------------------------------------------------------------------------
// Reviews (§8.3)
// ---------------------------------------------------------------------------------------------

/// A review score at or above this sets `verified_by`.
pub const REVIEW_VERIFIED: f64 = 7.0;
/// A review score below this puts the note back on the queue with the reviewer's sentence.
pub const REVIEW_REQUEUE: f64 = 5.0;
/// Notes outside `critical_paths` are reviewed one in this many.
pub const REVIEW_SAMPLE: u32 = 10;

/// The notes of `filed` (a batch's filed notes) to review: every note under a critical path
/// (a vault path prefix or the `source` folder a note covers) and a fixed one in
/// [`REVIEW_SAMPLE`] of the rest, chosen by the note path so a rerun picks the same ones.
pub(super) fn pick_review_targets(filed: &[String], critical: &[String]) -> Vec<String> {
    filed
        .iter()
        .filter(|note| {
            critical
                .iter()
                .any(|path| under(note, path.trim_end_matches('/')))
                || note.bytes().fold(0u32, |hash, byte| {
                    hash.wrapping_mul(31).wrapping_add(u32::from(byte))
                }) % REVIEW_SAMPLE
                    == 0
        })
        .cloned()
        .collect()
}

/// What a reviewer is told; the note follows.
const REVIEW_RULES: &str = "You review one vault note against the source it describes. Read the note and the files \
it names. Reply with exactly these lines and nothing else:\ncorrect: N\nclear: N\ncomplete: N\nsentence: ONE \
SENTENCE naming the biggest problem (or what is good)\nEach N is 0 to 10: correct (the note matches the code), \
clear (a newcomer follows it), complete (nothing important is missing).";

impl Vault {
    /// The notes of `filed` to review: those under `[vault] critical_paths` and a fixed sample
    /// of the rest (see [`REVIEW_SAMPLE`]).
    pub fn review_targets(&self, filed: &[String]) -> Vec<String> {
        pick_review_targets(filed, &self.critical_paths())
    }

    /// The prompt of one review job for `note`.
    pub fn review_packet(&self, note: &str) -> Result<String> {
        let text = fs::read_to_string(self.root.join(note))
            .with_context(|| format!("could not read {note}"))?;
        Ok(review_packet_text(note, &text))
    }
}

fn review_packet_text(note: &str, text: &str) -> String {
    format!("{REVIEW_RULES}\n\n=== {note} ===\n{text}\n")
}

/// A parsed review reply.
#[derive(Clone, Debug, PartialEq)]
pub struct Review {
    /// Mean of correct, clear and complete.
    pub score: f64,
    pub sentence: String,
}

/// Reads `correct: N`, `clear: N`, `complete: N` (0-10) and a `sentence: TEXT` line. `None`
/// when a score is missing or over 10.
pub fn parse_review(reply: &str) -> Option<Review> {
    let mut scores: [Option<f64>; 3] = [None; 3];
    let mut sentence = String::new();
    for line in reply.lines() {
        let line = line.trim().trim_start_matches(['-', '*', ' ']);
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim().trim_matches('*').to_ascii_lowercase();
        let value = value.trim();
        match key.as_str() {
            "correct" | "clear" | "complete" => {
                let number: f64 = value
                    .split(['/', ' '])
                    .next()?
                    .trim_matches('*')
                    .parse()
                    .ok()?;
                if !(0.0..=10.0).contains(&number) {
                    return None;
                }
                let slot = ["correct", "clear", "complete"]
                    .iter()
                    .position(|name| *name == key)?;
                scores[slot] = Some(number);
            }
            "sentence" if sentence.is_empty() => sentence = value.to_owned(),
            _ => {}
        }
    }
    let [Some(a), Some(b), Some(c)] = scores else {
        return None;
    };
    Some(Review {
        score: (a + b + c) / 3.0,
        sentence,
    })
}

/// `text` with `reviewer` added to `verified_by`.
pub(super) fn verified_text(text: &str, reviewer: &str) -> String {
    let mut note = Note::parse(text);
    let mut front = note.frontmatter.clone().unwrap_or_default();
    let mut list: Vec<String> = front
        .list("verified_by")
        .into_iter()
        .map(str::to_owned)
        .collect();
    if !list.iter().any(|name| name == reviewer) {
        list.push(reviewer.to_owned());
    }
    front.set("verified_by", Value::List(list));
    note.frontmatter = Some(front);
    note.render()
}

/// Who reviewed a note and who wrote it.
#[derive(Clone, Copy, Debug)]
pub struct ReviewAuthor<'a> {
    /// The reviewer's account: goes to `verified_by` and the commit author.
    pub reviewer: &'a str,
    /// The gardener's account and model, for `vault-reviews.jsonl`.
    pub author: &'a str,
    pub model: &'a str,
    pub job: Option<&'a str>,
    /// Tokens the review call spent, logged with the score; 0 when unknown.
    pub tokens: u64,
}

/// What [`Vault::garden_review`] did.
#[derive(Clone, Debug, PartialEq)]
pub struct Reviewed {
    pub score: f64,
    /// The score was [`REVIEW_VERIFIED`] or more and `verified_by` was set.
    pub verified: bool,
    /// The score was under [`REVIEW_REQUEUE`] and the note went back on the queue.
    pub requeued: bool,
}

impl Vault {
    /// Files a reviewer's reply for `note`: logs the score with author and model in
    /// `vault-reviews.jsonl`, sets `verified_by` for 7 or more (committed as the reviewer), and
    /// re-queues the note with the reviewer's sentence for under 5. `None` when the reply has no
    /// readable scores; nothing is written then.
    pub fn garden_review(
        &self,
        note: &str,
        reply: &str,
        by: &ReviewAuthor<'_>,
    ) -> Result<Option<Reviewed>> {
        let Some(review) = parse_review(reply) else {
            return Ok(None);
        };
        let _lock = self.lock()?;
        let file = self.root.join(note);
        let old = fs::read_to_string(&file).with_context(|| format!("could not read {note}"))?;
        let verified = review.score >= REVIEW_VERIFIED;
        if verified {
            let text = verified_text(&old, by.reviewer);
            if text != old {
                atomic_write(&file, text.as_bytes())?;
                let mut message = format!("Review {note}");
                if let Some(job) = by.job {
                    let _ = write!(message, " (job {job})");
                }
                self.commit_paths_kind(by.reviewer, &message, &[note], Some("garden"))?;
            }
        }
        // Logged after the `verified_by` commit, so the review is not older than the note.
        super::metrics::record_review(
            self.room_dir(),
            &super::metrics::ReviewRecord {
                note: note.to_owned(),
                author: by.author.to_owned(),
                model: by.model.to_owned(),
                score: review.score,
                sentence: review.sentence.clone(),
                at: Some(Local::now().fixed_offset()),
                tokens: by.tokens,
            },
        )?;
        let requeued = review.score < REVIEW_REQUEUE;
        if requeued {
            let at = Local::now().to_rfc3339();
            let reason = format!("review {:.1}/10: {}", review.score, review.sentence);
            queue_notes(
                self.room_dir(),
                &self.root,
                vec![entry(note, PRIORITY_STALE, reason, by.job, &at)],
            )?;
        }
        Ok(Some(Reviewed {
            score: review.score,
            verified,
            requeued,
        }))
    }
}

// ---------------------------------------------------------------------------------------------
// Review of pending notes (the Memory tab's "Review pending notes" card, `roomia vault review`)
// ---------------------------------------------------------------------------------------------

/// What a reviewer writes per note (four score lines), for the estimate before a call.
pub const REVIEW_OUTPUT_TOKENS: u64 = 150;
/// The standalone reason of a pending-note review job.
pub const PENDING_REVIEW_REASON_PREFIX: &str = "standalone: vault review of ";

/// Tokens one review call is expected to cost: [`Vault::review_packet`] at about four
/// characters per token, plus [`REVIEW_OUTPUT_TOKENS`].
pub fn review_estimate(packet_len: usize) -> u64 {
    (packet_len as u64).div_ceil(4) + REVIEW_OUTPUT_TOKENS
}

/// Where a written note stands with the reviewers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReviewState {
    /// Reviewed, and neither the note nor its source changed since.
    Current,
    /// No review in `vault-reviews.jsonl`.
    #[default]
    Never,
    /// The note or its anchored source changed after the last review.
    Changed,
}

impl ReviewState {
    /// Pending: never reviewed or changed since the last review.
    pub fn pending(self) -> bool {
        self != Self::Current
    }
}

/// The state of a note last committed at `written`, last reviewed at `reviewed` (`None`: never),
/// whose source last changed at `changed` (Unix seconds).
pub fn review_state(
    written: Option<i64>,
    reviewed: Option<i64>,
    changed: Option<i64>,
) -> ReviewState {
    match reviewed {
        None => ReviewState::Never,
        Some(at) if written.is_some_and(|written| written > at) => ReviewState::Changed,
        Some(at) if changed.is_some_and(|changed| changed > at) => ReviewState::Changed,
        Some(_) => ReviewState::Current,
    }
}

/// One note waiting for a review.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PendingReview {
    /// The note's path inside the vault.
    pub note: String,
    pub state: ReviewState,
    /// The account that last wrote it (`authors`, else `writer`), for `vault-reviews.jsonl`.
    pub author: String,
    /// [`review_estimate`] of its packet.
    pub tokens: u64,
}

/// An agent the room can call to review, for the card's reviewer pick.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReviewAgent {
    pub agent: String,
    /// `models` in routing.toml, or the agent's cached catalog when unlisted; empty when unknown.
    pub models: Vec<String>,
    /// The model to pass, set only for the local agent.
    pub model: Option<String>,
    /// Lists the `heavy` tier.
    pub heavy: bool,
    /// `weight` in routing.toml.
    pub weight: i64,
    /// Routing would call it now (quota not spent, caps not reached).
    pub quota_left: bool,
    /// The account the leader session runs on; never preselected ([`cheap_reviewer`]).
    pub leader: bool,
}

/// Sorts `agents` by heavy-tier eligibility and then by weight, both descending. Tied agents keep
/// their order.
pub fn rank_reviewers(agents: &mut [ReviewAgent]) {
    agents.sort_by(|a, b| b.heavy.cmp(&a.heavy).then(b.weight.cmp(&a.weight)));
}

/// The default reviewer of `agents` (ranked by [`rank_reviewers`]): the strongest with quota
/// left.
pub fn default_reviewer(agents: &[ReviewAgent]) -> Option<usize> {
    agents.iter().position(|agent| agent.quota_left)
}

/// The cheap default reviewer of `agents`: an agent with quota left that is not the leader's
/// account, preferring one without the `heavy` tier, then the highest weight. `None` when only
/// the leader's account (or nothing) has quota left, so the person must choose.
pub fn cheap_reviewer(agents: &[ReviewAgent]) -> Option<usize> {
    agents
        .iter()
        .enumerate()
        .filter(|(_, agent)| agent.quota_left && !agent.leader)
        .min_by_key(|(index, agent)| (agent.heavy, std::cmp::Reverse(agent.weight), *index))
        .map(|(index, _)| index)
}

/// The enabled, installed agents of `room` and the extra accounts it can call (such as
/// `claude2`) as [`ReviewAgent`]s, strongest first. An account routing.toml does not list is
/// ranked as its service's built-in agent. Quotas are read from disk only (no probe, no agent
/// call); the local model is never counted as having quota left, since checking it starts its
/// helper.
pub fn review_agents(room: &crate::room::Room) -> Result<Vec<ReviewAgent>> {
    use crate::{accounts, instances, route, view::Mode};
    let settings = route::Settings::load(room.path())?;
    let workspace = room.workspace();
    let mut installed = instances::all(room, &settings)?;
    for account in accounts::all() {
        if installed
            .iter()
            .any(|instance| instance.name() == account.name)
        {
            continue;
        }
        // An account this room cannot call, such as one not linked to it, is left out.
        if let Ok(instance) = instances::Instance::resolve(room, &settings, &account.name) {
            installed.push(instance);
        }
    }
    installed.retain(|instance| instance.installed_in_mode(&workspace, Mode::ReadOnly));
    installed.sort_by_cached_key(instances::preference_rank);
    let budgets = crate::quota::Budgets::load(Some(room.path()));
    // The routing.toml entry that ranks an instance.
    let entry = |instance: &instances::Instance| {
        if settings.ranking(instance.name()).is_some() {
            instance.name().to_owned()
        } else {
            instance.adapter().name().to_owned()
        }
    };
    let general = crate::settings::SettingsFile::load_default()
        .map(|file| file.settings().clone())
        .unwrap_or_default();
    let mut left: BTreeSet<String> = BTreeSet::new();
    // Routed one at a time: accounts ranked by the same entry keep their own quota.
    for instance in &installed {
        let mut quota = instance.quota_in(room.path(), &settings, &budgets, Mode::ReadOnly);
        quota.agent = entry(instance);
        let routed = route::Tier::ALL.into_iter().any(|tier| {
            route::route(
                "review one vault note",
                Some(tier),
                None,
                std::slice::from_ref(&quota),
                &settings,
                chrono::Utc::now(),
                || false,
            )
            .is_ok_and(|decision| !decision.ranked.is_empty())
        });
        if routed {
            left.insert(instance.name().to_owned());
        }
    }
    let mut agents: Vec<ReviewAgent> = installed
        .iter()
        .filter_map(|instance| {
            let name = instance.name();
            let (tiers, enabled, weight) = settings.ranking(&entry(instance))?;
            enabled.then(|| ReviewAgent {
                agent: name.to_owned(),
                models: review_models(instance, &settings),
                model: settings.default_model(name, &general).map(str::to_owned),
                heavy: tiers.contains(&route::Tier::Heavy),
                weight,
                quota_left: left.contains(name),
                leader: false,
            })
        })
        .collect();
    rank_reviewers(&mut agents);
    Ok(agents)
}

/// Models offered for `instance` in vault/wiki pickers: `models` from routing.toml when
/// configured, otherwise the agent's cached catalog on disk (never runs a CLI or network call).
fn review_models(
    instance: &crate::instances::Instance,
    settings: &crate::route::Settings,
) -> Vec<String> {
    let mut config = crate::adapter::Config::default();
    instance.configure(&mut config);
    review_models_with(instance, settings, &config, None)
}

pub(super) fn review_models_with(
    instance: &crate::instances::Instance,
    settings: &crate::route::Settings,
    config: &crate::adapter::Config,
    opencode_cache: Option<&Path>,
) -> Vec<String> {
    use crate::instances::Agent;
    if let Some(models) = settings.models(instance.name()) {
        return models.to_vec();
    }
    if cfg!(test) && opencode_cache.is_none() {
        return Vec::new();
    }
    match instance.adapter() {
        Agent::Opencode => match opencode_cache {
            Some(path) => crate::adapters::opencode::cached_models_at(path),
            None => crate::adapters::opencode::cached_models(config),
        }
        .unwrap_or_default(),
        Agent::Codex => {
            let catalog = crate::models::Catalog::cached("codex", config);
            let ids = catalog_callable_ids("codex", &catalog);
            if !ids.is_empty() {
                ids
            } else {
                instance
                    .quota_key()
                    .1
                    .as_deref()
                    .and_then(crate::adapters::codex::model_catalog)
                    .map(|models| models.into_iter().map(|model| model.slug).collect())
                    .unwrap_or_default()
            }
        }
        Agent::Agy | Agent::Cursor | Agent::Devin => {
            let program = instance.adapter().name();
            let catalog = crate::models::Catalog::cached(program, config);
            catalog_callable_ids(program, &catalog)
        }
        Agent::Claude | Agent::Copilot | Agent::Local => Vec::new(),
    }
}

fn catalog_callable_ids(program: &str, catalog: &crate::models::Catalog) -> Vec<String> {
    if catalog.is_empty() {
        return Vec::new();
    }
    catalog
        .choices(program, "")
        .into_iter()
        .flat_map(|choice| {
            if choice.effort_in_id {
                choice.variants.into_iter().map(|(_, id)| id).collect()
            } else {
                vec![choice.id]
            }
        })
        .collect()
}

/// The pending notes [`ReviewPlan::selected`] keeps; the default is both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReviewSelection {
    /// Notes never reviewed ([`ReviewState::Never`]).
    pub never: bool,
    /// Notes changed since their last review ([`ReviewState::Changed`]).
    pub changed: bool,
}

impl Default for ReviewSelection {
    fn default() -> Self {
        Self {
            never: true,
            changed: true,
        }
    }
}

/// Everything the review card needs, computed once off the UI thread; [`review_summary`] then
/// answers for any count without reading a file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReviewPlan {
    /// Notes never reviewed or changed since their last review, in [`order_notes`] order.
    pub pending: Vec<PendingReview>,
    /// Written notes reviewed and unchanged since.
    pub current: usize,
    pub never: usize,
    pub changed: usize,
    /// Tokens the garden and the reviews spent today.
    pub spent: u64,
    /// `[vault] garden_daily_tokens`.
    pub limit: u64,
    /// Agents the room can call, strongest first ([`review_agents`]); the caller fills it.
    pub agents: Vec<ReviewAgent>,
}

/// The review of the first `count` pending notes, as [`review_summary`] reports it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReviewSummary {
    /// Notes that would be reviewed: `count`, capped at the pending notes.
    pub notes: usize,
    /// Calls: one per note.
    pub batches: usize,
    pub tokens: u64,
    /// Today's budget left after these tokens; 0 when over.
    pub budget_left: u64,
    pub over_budget: bool,
}

impl ReviewPlan {
    pub fn notes(&self) -> usize {
        self.pending.len()
    }

    pub fn left_today(&self) -> u64 {
        self.limit.saturating_sub(self.spent)
    }

    /// The largest count whose estimate fits today's budget left.
    pub fn fitting_count(&self) -> usize {
        let left = self.left_today();
        let mut used = 0u64;
        self.pending
            .iter()
            .take_while(|note| {
                used = used.saturating_add(note.tokens);
                used <= left
            })
            .count()
    }

    /// This plan with only the pending notes `selection` takes, in the same order and with
    /// the same estimates; the `never` or `changed` count of a state left out is 0. Pure.
    pub fn selected(&self, selection: ReviewSelection) -> Self {
        let mut plan = self.clone();
        plan.pending.retain(|note| match note.state {
            ReviewState::Never => selection.never,
            ReviewState::Changed => selection.changed,
            ReviewState::Current => false,
        });
        if !selection.never {
            plan.never = 0;
        }
        if !selection.changed {
            plan.changed = 0;
        }
        plan
    }

    /// The first `count` pending notes, in order.
    pub fn take(&self, count: usize) -> &[PendingReview] {
        &self.pending[..count.min(self.pending.len())]
    }
}

/// The summary of reviewing the first `count` pending notes of `plan`. Pure.
pub fn review_summary(plan: &ReviewPlan, count: usize) -> ReviewSummary {
    let taken = plan.take(count);
    let tokens = taken.iter().map(|note| note.tokens).sum();
    let left = plan.left_today();
    ReviewSummary {
        notes: taken.len(),
        batches: taken.len(),
        tokens,
        budget_left: left.saturating_sub(tokens),
        over_budget: tokens > left,
    }
}

/// Tokens the reviews logged on `date` (`YYYY-MM-DD`, local).
pub fn review_spent_on(room: &Path, date: &str) -> u64 {
    super::metrics::reviews(room)
        .iter()
        .filter(|review| {
            review
                .at
                .is_some_and(|at| at.with_timezone(&Local).format("%Y-%m-%d").to_string() == date)
        })
        .map(|review| review.tokens)
        .sum()
}

/// The workspace file a written note is anchored to, as [`plan_batches`] finds it.
fn review_source(kind: Kind, note: &Note) -> Option<String> {
    let first_path = || {
        note.paths()
            .first()
            .map(|anchor| anchor_path(anchor).to_owned())
    };
    match kind {
        Kind::File | Kind::Module => note
            .field("path")
            .map(|path| path.trim_end_matches('/').to_owned())
            .or_else(first_path),
        Kind::Command | Kind::Screen => note.field("source").map(|s| anchor_path(s).to_owned()),
        Kind::Concept => note
            .list("sources")
            .first()
            .map(|anchor| anchor_path(anchor).to_owned())
            .or_else(first_path),
        _ => first_path(),
    }
}

/// One written note in this many is reviewed besides the decisions.
const REVIEW_SAMPLE_RATE: u64 = 10;

/// Whether the review samples the note at `rel`: every decision, and about one of
/// [`REVIEW_SAMPLE_RATE`] of the others, picked by a stable hash of the path so a rerun
/// picks the same notes.
pub fn in_review_sample(kind: Kind, rel: &str) -> bool {
    if kind == Kind::Decision {
        return true;
    }
    let digest = Sha256::digest(rel.as_bytes());
    let mut head = [0u8; 8];
    head.copy_from_slice(&digest[..8]);
    u64::from_be_bytes(head) % REVIEW_SAMPLE_RATE == 0
}

impl Vault {
    /// The review plan: every gardened, `written` note outside `user/` that
    /// [`in_review_sample`] takes, with its [`ReviewState`] (the counts cover the sample only),
    /// the pending ones in [`order_notes`] order with their estimate, and today's spending
    /// (garden and reviews) and limit. `agents` is left empty. Calls no agent.
    pub fn review_plan(&self) -> Result<ReviewPlan> {
        struct Written {
            note: String,
            source: Option<String>,
            author: String,
            packet: usize,
        }
        let mut written = Vec::new();
        for (rel, text) in self.note_texts() {
            let note = Note::parse(&text);
            let Some(kind) = note.kind() else {
                continue;
            };
            if !gardened(kind)
                || note.belongs_to_user()
                || rel.starts_with(&format!("{USER_FOLDER}/"))
                || !rel.starts_with(&format!("{}/", kind.folder()))
                || note.status() != Some("written")
            {
                continue;
            }
            if !in_review_sample(kind, &rel) {
                continue;
            }
            let author = note
                .list("authors")
                .last()
                .copied()
                .or_else(|| note.writer())
                .unwrap_or_default()
                .to_owned();
            written.push(Written {
                packet: review_packet_text(&rel, &text).len(),
                source: review_source(kind, &note),
                note: rel,
                author,
            });
        }
        let pairs: Vec<(String, Option<String>)> = written
            .iter()
            .map(|note| (note.note.clone(), note.source.clone()))
            .collect();
        let times = self.note_times(&pairs);
        let mut plan = ReviewPlan::default();
        let mut pending = Vec::new();
        let mut ages = Vec::new();
        for note in written {
            let state = review_state(
                times.written.get(&note.note).copied(),
                times.reviewed.get(&note.note).copied(),
                times.changed(note.source.as_deref()),
            );
            match state {
                ReviewState::Current => plan.current += 1,
                ReviewState::Never => plan.never += 1,
                ReviewState::Changed => plan.changed += 1,
            }
            if !state.pending() {
                continue;
            }
            ages.push(times.age(&note.note, note.source.as_deref()));
            pending.push(PendingReview {
                note: note.note,
                state,
                author: note.author,
                tokens: review_estimate(note.packet),
            });
        }
        plan.pending = order_notes(&ages)
            .into_iter()
            .map(|index| pending[index].clone())
            .collect();
        let date = Local::now().format("%Y-%m-%d").to_string();
        let room = self.room_dir();
        plan.spent = spent_on(room, &date).saturating_add(review_spent_on(room, &date));
        plan.limit = self.garden_daily_tokens();
        Ok(plan)
    }
}
