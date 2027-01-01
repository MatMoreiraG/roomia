//! The Project tab's Commits sub-tab: the paginated local history as one virtualized row per
//! commit (agent mark, subject, unpublished marker, short SHA and age), with selection by mouse
//! and keys and full attribution/author in the row tooltip. The list is full width until a commit
//! is activated (click or Enter), which opens its detail beside it. Git runs on background
//! threads; the rows come from [`ProjectCommitsState`], which drops replies for requests it has
//! since replaced.

use std::{collections::HashMap, ops::Range, path::Path, path::PathBuf};

use chrono::Utc;
use gpui::Keystroke;
use roomia_core::{
    attribution::{Attributor, JobFactsCache, Origin},
    project_git::{self, CommitDetail, CommitPage, DiffText, RepoState},
};

use super::{
    commit_detail::CommitDetailPane,
    revert::{RevertDialog, revert_button},
    *,
};
use crate::{
    state::{
        icon_style,
        project_commits::{
            CommitAttribution, CommitRow, DEFAULT_PAGE_SIZE, DetailState, ListStatus,
            ProjectCommitsState, PublishStatus,
        },
    },
    theme::Theme,
    views::widgets::{agent_icon, no_ligatures, wrapped_tip},
};

/// Rows moved by Page Up and Page Down.
const PAGE_STEP: usize = 10;
/// The next page loads once the selection is this many rows from the end.
const LOAD_AHEAD: usize = 5;
/// Height of a row's Revert button, which sets the height of the row.
const ROW_BUTTON_HEIGHT: f32 = 34.;

/// What one read of the repository gives: its state, and the first page of commits.
type HeadRead = (Result<RepoState, String>, Result<CommitPage, String>);

mod labels {
    use roomia_i18n::t;

    pub fn badge_unpushed() -> &'static str {
        t("commits.badge_unpushed", "not pushed")
    }
    // The row's short ages are the wiki parts screen's, under its keys.
    pub fn age_minutes(count: i64) -> String {
        t("wiki_parts.age_minutes", "{count}m").replace("{count}", &count.to_string())
    }
    pub fn age_hours(count: i64) -> String {
        t("wiki_parts.age_hours", "{count}h").replace("{count}", &count.to_string())
    }
    pub fn age_days(count: i64) -> String {
        t("wiki_parts.age_days", "{count}d").replace("{count}", &count.to_string())
    }
    pub fn badge_local() -> &'static str {
        t("commits.badge_local", "local")
    }
    pub fn badge_job(id: &str) -> String {
        t("commits.badge_job", "job {id}").replace("{id}", id)
    }
    pub fn badge_leader(account: &str) -> String {
        t("commits.badge_leader", "leader ({account})").replace("{account}", account)
    }
    pub fn loading() -> &'static str {
        t("commits.loading", "Loading commits…")
    }
    pub fn loading_more() -> &'static str {
        t("commits.loading_more", "Loading more commits…")
    }
    pub fn empty() -> &'static str {
        t("commits.empty", "This repository has no commits yet.")
    }
}

/// The Commits sub-tab: the history state, its scroll position, and the reads in flight.
pub(super) struct ProjectCommits {
    /// The room's workspace the history is read from.
    pub(super) root: Option<PathBuf>,
    /// The sub-tab is on screen, so the next sync is not an opening.
    pub(super) shown: bool,
    pub(super) state: ProjectCommitsState,
    /// Why the repository could not be read.
    error: Option<String>,
    scroll: UniformListScrollHandle,
    /// A read is running. Dropping the task keeps its result from being applied.
    pub(super) list_task: Option<Task<()>>,
    /// Attribution for the loaded commits. A newer run replaces an older one, and it covers
    /// every loaded commit, so nothing is lost by the replacement.
    attribution_task: Option<Task<()>>,
    /// The selected commit's changed files and bounded diff pane.
    detail: CommitDetailPane,
    /// The revert confirmation, while one is open.
    pub(super) revert: Option<RevertDialog>,
}

impl Default for ProjectCommits {
    fn default() -> Self {
        Self {
            root: None,
            shown: false,
            state: ProjectCommitsState::new(DEFAULT_PAGE_SIZE),
            error: None,
            scroll: UniformListScrollHandle::new(),
            list_task: None,
            attribution_task: None,
            detail: CommitDetailPane::default(),
            revert: None,
        }
    }
}

impl ProjectCommits {
    #[cfg(feature = "snapshots")]
    pub(super) fn is_ready(&self) -> bool {
        self.list_task.is_none() && self.attribution_task.is_none() && !self.state.is_loading()
    }

    /// `root` is the room's workspace once known, `shown` whether the sub-tab is on screen.
    /// Opening the sub-tab reads the history again; another workspace starts over.
    pub(super) fn sync(&mut self, root: Option<&Path>, shown: bool, cx: &mut Context<ProjectView>) {
        let changed = self.root.as_deref() != root;
        if changed {
            self.root = root.map(Path::to_owned);
            self.state.reset();
            self.error = None;
            self.list_task = None;
            self.attribution_task = None;
            self.detail.reset();
            self.revert = None;
        }
        let on_screen = shown && root.is_some();
        let opened = on_screen && (changed || !self.shown);
        self.shown = on_screen;
        if !on_screen {
            // Dropping the reads keeps them from publishing while the sub-tab is away.
            self.list_task = None;
            self.attribution_task = None;
            self.detail.cancel_tasks();
            // A running revert stays, to report what it did.
            self.close_revert(cx);
        } else if opened {
            self.refresh(cx);
        }
    }

    /// Reads the repository state and the first page off-thread. Skipped while a read runs.
    pub(super) fn refresh(&mut self, cx: &mut Context<ProjectView>) {
        let Some(root) = self.root.clone() else {
            return;
        };
        if self.list_task.is_some() {
            return;
        }
        let limit = self.state.page_size();
        self.list_task = Some(cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_spawn({
                    let root = root.clone();
                    async move { read_head(&root, limit) }
                })
                .await;
            this.update(cx, |view, cx| {
                view.commits.list_task = None;
                let room = view.room_dir(&root);
                view.commits.first_page_loaded(loaded, room, cx);
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// Applies the repository state and the first page. The history is read whole, so the page
    /// is applied as a refresh; the selection stays when its commit is still listed.
    fn first_page_loaded(
        &mut self,
        loaded: HeadRead,
        room: PathBuf,
        cx: &mut Context<ProjectView>,
    ) {
        let (repo, page) = loaded;
        match repo {
            Err(error) => {
                self.state.sync_repo_state(None);
                self.error = Some(error);
            }
            Ok(repo) => {
                self.error = None;
                self.state.sync_repo_state(Some(repo));
                let request = self.state.begin_refresh();
                self.state.apply_page(request.generation, page);
                self.attribute(room, cx);
                self.ensure_detail_loaded(cx);
            }
        }
    }

    /// Loads the next page when more commits exist and no read is running.
    fn load_more(&mut self, cx: &mut Context<ProjectView>) {
        let Some(root) = self.root.clone() else {
            return;
        };
        if self.list_task.is_some() {
            return;
        }
        let Some(request) = self.state.begin_load_more() else {
            return;
        };
        self.list_task = Some(cx.spawn(async move |this, cx| {
            let page = cx
                .background_spawn({
                    let root = root.clone();
                    async move { list_page(&root, request.skip, request.limit) }
                })
                .await;
            this.update(cx, |view, cx| {
                view.commits.list_task = None;
                let room = view.room_dir(&root);
                view.commits.page_loaded(request.generation, page, room, cx);
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn page_loaded(
        &mut self,
        generation: u64,
        page: Result<CommitPage, String>,
        room: PathBuf,
        cx: &mut Context<ProjectView>,
    ) {
        if self.state.apply_page(generation, page) {
            self.attribute(room, cx);
            self.ensure_detail_loaded(cx);
        }
    }

    /// Loads the open detail when nothing is loaded or in flight for it yet.
    fn ensure_detail_loaded(&mut self, cx: &mut Context<ProjectView>) {
        if !self.state.detail_open() {
            self.detail.reset();
            return;
        }
        let needs_detail = matches!(self.state.detail(), DetailState::Idle)
            || (matches!(self.state.detail(), DetailState::Loading { .. })
                && !self.detail.has_detail_task());
        if needs_detail {
            self.detail
                .load_selected(self.root.as_deref(), &mut self.state, cx);
        } else if let Some(path) = self.state.selected_file().cloned()
            && self.detail.needs_file_diff(&self.state)
        {
            self.detail
                .load_file_diff(self.root.as_deref(), &self.state, path, cx);
        }
    }

    pub(super) fn detail_loaded(
        &mut self,
        generation: u64,
        sha: &str,
        result: Result<CommitDetail, String>,
    ) {
        self.detail
            .apply_loaded(&mut self.state, generation, sha, result);
    }

    pub(super) fn select_file(&mut self, path: Option<PathBuf>, cx: &mut Context<ProjectView>) {
        self.detail
            .select_file(self.root.as_deref(), &mut self.state, path, cx);
        cx.notify();
    }

    pub(super) fn file_diff_loaded(
        &mut self,
        generation: u64,
        sha: &str,
        path: &Path,
        result: Result<DiffText, String>,
    ) {
        self.detail
            .apply_file_diff(&self.state, generation, sha, path, result);
    }

    pub(super) fn clear_selection(&mut self, cx: &mut Context<ProjectView>) {
        if self.state.clear_selection() {
            self.detail.reset();
            cx.notify();
        }
    }

    pub(super) fn diff_rows(
        &self,
        theme: &Theme,
        code: &Code,
        range: Range<usize>,
    ) -> Vec<AnyElement> {
        self.detail.diff_rows(theme, code, &self.state, range)
    }

    /// Resolves merge ancestry, room job facts, and outside-AI marks for every loaded commit
    /// off-thread, then applies them to the rows that are still current.
    fn attribute(&mut self, room: PathBuf, cx: &mut Context<ProjectView>) {
        let Some(root) = self.root.clone() else {
            return;
        };
        let shas: Vec<String> = self
            .state
            .commits()
            .iter()
            .map(|row| row.sha().to_owned())
            .collect();
        if shas.is_empty() {
            return;
        }
        let generation = self.state.list_gen();
        self.attribution_task = Some(cx.spawn(async move |this, cx| {
            let attributions = cx
                .background_spawn(async move { origins_of(&root, &room, &shas) })
                .await;
            this.update(cx, |view, cx| {
                view.commits.attribution_task = None;
                if let Some(attributions) = attributions {
                    view.commits
                        .state
                        .apply_attributions(generation, attributions);
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Up and Down move the selection, Home and End go to the ends, Page Up and Page Down move
    /// by a page, Enter opens the selected commit's detail and Escape clears the selection and
    /// closes it. Returns whether the key was taken.
    pub(super) fn key(&mut self, stroke: &Keystroke, cx: &mut Context<ProjectView>) -> bool {
        if stroke.modifiers.modified() {
            return false;
        }
        // The confirmation holds the keys; the list behind it does not move.
        if self.revert.is_some() {
            if stroke.key == "escape" {
                self.close_revert(cx);
            }
            return true;
        }
        let changed = match stroke.key.as_str() {
            "up" => self.state.select_prev(),
            "down" => self.state.select_next(),
            "home" => self.state.select_first(),
            "end" => self.state.select_last(),
            "pageup" => self.state.select_page_up(PAGE_STEP),
            "pagedown" => self.state.select_page_down(PAGE_STEP),
            "enter" => self.state.activate_selected(),
            "escape" => self.state.clear_selection(),
            _ => return false,
        };
        if changed {
            if self.state.detail_open() {
                self.detail
                    .load_selected(self.root.as_deref(), &mut self.state, cx);
            } else {
                self.detail.reset();
            }
        }
        self.reveal_selection(cx);
        cx.notify();
        true
    }

    fn activate_row(&mut self, index: usize, cx: &mut Context<ProjectView>) {
        if self.state.activate_index(index) {
            self.detail
                .load_selected(self.root.as_deref(), &mut self.state, cx);
        }
        self.reveal_selection(cx);
        cx.notify();
    }

    /// Scrolls the selected row into view and loads the next page when it nears the end.
    fn reveal_selection(&mut self, cx: &mut Context<ProjectView>) {
        let Some(index) = self.state.selected_index() else {
            return;
        };
        self.scroll.scroll_to_item(index, ScrollStrategy::Nearest);
        if index + LOAD_AHEAD >= self.state.commits().len() {
            self.load_more(cx);
        }
    }

    // ---- drawing ----

    /// The sub-tab's list (and the activated commit's detail pane beside it), or the message that
    /// stands in for it.
    pub(super) fn render_list(
        &self,
        theme: &Arc<Theme>,
        code: &Code,
        source: &ProjectSource,
        cx: &mut Context<ProjectView>,
    ) -> Div {
        let s = &theme.sizes;
        let c = &theme.colors;
        let message = |text: SharedString| {
            div()
                .flex_none()
                .px(px(s.pad))
                .py(px(s.pad_small))
                .text_color(hsla(c.faint))
                .child(text)
        };
        let pane = div()
            .relative()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .font_features(no_ligatures());
        match source {
            ProjectSource::NoRoom => return pane.child(message(words::select_room().into())),
            ProjectSource::Loading => return pane.child(message(words::reading_room().into())),
            ProjectSource::Unavailable => {
                return pane.child(message(words::unavailable().into()));
            }
            ProjectSource::Workspace(_) => {}
        }
        let warning = |text: String| message(text.into()).text_color(hsla(c.warn));
        let commits = self.state.commits();
        let error = self
            .error
            .clone()
            .or_else(|| match self.state.list_status() {
                ListStatus::Failed(error) => Some(error.clone()),
                _ => None,
            });
        let list = if !commits.is_empty() {
            let theme = theme.clone();
            uniform_list(
                "project-commits",
                commits.len(),
                cx.processor(move |view, range, _, cx| {
                    view.commits.rows(&theme, &view.code.font, range, cx)
                }),
            )
            .track_scroll(&self.scroll)
            .flex_1()
            .min_h_0()
            .w_full()
            .into_any_element()
        } else if self.list_task.is_some() {
            message(labels::loading().into()).into_any_element()
        } else if let Some(error) = error {
            warning(error).into_any_element()
        } else if self.state.repo_state().is_some() {
            message(labels::empty().into()).into_any_element()
        } else {
            div().into_any_element()
        };
        let detail_pane = self.detail.render(theme, code, &self.state, cx);
        let list_pane = div()
            .min_h_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .map(|el| {
                if detail_pane.is_some() {
                    el.flex_none()
                        .w(relative(0.42))
                        .min_w(px(s.project_list_width))
                        .max_w(px(720.0))
                } else {
                    el.flex_1().min_w_0()
                }
            })
            .children(
                self.state
                    .list_error()
                    .map(|error| warning(error.to_owned())),
            )
            .child(list)
            .children(
                self.state
                    .is_loading_more()
                    .then(|| message(labels::loading_more().into())),
            );
        pane.child(
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .child(list_pane)
                .children(detail_pane),
        )
        .children(self.render_revert(theme, cx))
    }

    /// The rows in `range`, one per commit, for the uniform list.
    fn rows(
        &self,
        theme: &Arc<Theme>,
        font: &Font,
        range: Range<usize>,
        cx: &mut Context<ProjectView>,
    ) -> Vec<AnyElement> {
        let s = &theme.sizes;
        let c = &theme.colors;
        let now = Utc::now().timestamp();
        let selected = self.state.selected_index();
        let commits = self.state.commits();
        let features = no_ligatures();
        let mut tooltip_font = font.clone();
        tooltip_font.features = features.clone();
        range
            .filter_map(|ix| commits.get(ix).map(|row| (ix, row)))
            .map(|(ix, row)| {
                let is_selected = selected == Some(ix);
                let seconds = (now - row.author_time()).max(0);
                let age = relative_age(seconds);
                let mark = if let Some(agent) = row_agent(&row.attribution) {
                    let program = blame::program(agent);
                    agent_icon(
                        icon_style::icon(theme, agent, &program),
                        16.,
                        theme.tint(&program),
                    )
                    .into_any_element()
                } else {
                    div()
                        .font_weight(FontWeight::BOLD)
                        .text_color(hsla(c.muted))
                        .child(owner_initial(row.author_name()))
                        .into_any_element()
                };
                crate::views::project::list_row(
                    div().id(("project-commit", ix)),
                    theme,
                    is_selected,
                )
                .items_center()
                .gap(px(s.gap))
                .py(px(11.))
                .whitespace_nowrap()
                .text_size(px(s.project_list_text))
                .font_features(features.clone())
                .child(
                    div()
                        .flex_none()
                        .w(px(16.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(mark),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(hsla(c.text))
                        .child(row.subject().to_owned()),
                )
                .children(publish_label(row.publish).map(|label| {
                    div()
                        .flex_none()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.warn))
                        .child(label)
                }))
                .child(
                    div()
                        .flex_none()
                        .font(font.clone())
                        .text_size(px(s.time))
                        .text_color(hsla(c.faint))
                        .child(row.short_sha().to_owned()),
                )
                .child(
                    div()
                        .flex_none()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.faint))
                        .child(short_age(seconds)),
                )
                .child(
                    revert_button(theme, ("project-commit-revert", ix), row.sha(), cx)
                        .h(px(ROW_BUTTON_HEIGHT)),
                )
                .tooltip(wrapped_tip(
                    commit_tooltip(row, &age).into(),
                    theme.clone(),
                    tooltip_font.clone(),
                    s.project_list_width,
                ))
                .on_click(cx.listener(move |view, _, window, cx| {
                    view.focus(window, cx);
                    view.commits.activate_row(ix, cx);
                }))
                .into_any_element()
            })
            .collect()
    }
}

/// The agent or tool behind a commit, when it was not written directly by the owner.
fn row_agent(attribution: &CommitAttribution) -> Option<&str> {
    attribution
        .agent
        .as_deref()
        .filter(|s| !s.is_empty())
        .or(match &attribution.origin {
            Origin::Leader { account } if !account.is_empty() => Some(account.as_str()),
            Origin::OutsideAi { tool } if !tool.is_empty() => Some(tool.as_str()),
            _ => None,
        })
}

/// The age at the end of a row, in whole minutes, hours or days.
fn short_age(seconds: i64) -> String {
    match seconds {
        ..3_600 => labels::age_minutes(seconds / 60),
        3_600..86_400 => labels::age_hours(seconds / 3_600),
        _ => labels::age_days(seconds / 86_400),
    }
}

fn owner_initial(author: &str) -> String {
    author
        .trim()
        .chars()
        .next()
        .unwrap_or('?')
        .to_uppercase()
        .to_string()
}

fn commit_tooltip(row: &CommitRow, age: &str) -> String {
    let mut meta = Vec::new();
    if let Some(attribution) = attribution_label(&row.attribution) {
        meta.push(attribution);
    }
    let author = row.author_name().trim();
    if !author.is_empty() {
        meta.push(author.to_owned());
    }
    meta.push(row.short_sha().to_owned());
    meta.push(age.to_owned());
    if row.has_resolved_subject() {
        format!(
            "{}\n{}\n{}",
            row.subject(),
            row.original_subject(),
            meta.join(" · ")
        )
    } else {
        format!("{}\n{}", row.subject(), meta.join(" · "))
    }
}

/// Reads the repository state, then the first page. An empty repository has no page to read.
fn read_head(root: &Path, limit: usize) -> HeadRead {
    let repo = project_git::repo_state(root).map_err(|error| format!("{error:#}"));
    let page = match &repo {
        Ok(state) if state.empty => Ok(CommitPage {
            commits: Vec::new(),
            skip: 0,
            limit,
            has_more: false,
        }),
        Ok(_) => list_page(root, 0, limit),
        Err(error) => Err(error.clone()),
    };
    (repo, page)
}

fn list_page(root: &Path, skip: usize, limit: usize) -> Result<CommitPage, String> {
    project_git::list_commits(root, skip, limit).map_err(|error| format!("{error:#}"))
}

/// Attribution of each commit in `shas`, or `None` when the repository cannot be read.
fn origins_of(
    root: &Path,
    room: &Path,
    shas: &[String],
) -> Option<HashMap<String, CommitAttribution>> {
    let mut attributor = Attributor::new(root).ok()?;
    let refs: Vec<&str> = shas.iter().map(String::as_str).collect();
    let origins = attributor.origins(&refs).ok()?;
    let mut jobs = JobFactsCache::new(room);
    Some(
        origins
            .into_iter()
            .map(|(sha, origin)| {
                let facts = origin.job_id().map(|id| jobs.get(id));
                let attribution = CommitAttribution::from_job_facts(origin, facts.as_ref());
                (sha, attribution)
            })
            .collect(),
    )
}

/// The unpublished marker of a row, translated when the row is drawn.
pub(super) fn publish_label(publish: PublishStatus) -> Option<String> {
    match publish {
        PublishStatus::Unpublished => Some(labels::badge_unpushed().to_owned()),
        PublishStatus::LocalOnly => Some(labels::badge_local().to_owned()),
        PublishStatus::Unknown | PublishStatus::Published => None,
    }
}

/// The attribution badge of a row, translated when the row is drawn.
pub(super) fn attribution_label(attribution: &CommitAttribution) -> Option<String> {
    match &attribution.origin {
        Origin::Job { id, .. } => Some(match attribution.agent.as_deref() {
            Some(agent) if !agent.is_empty() => format!("{agent} · {id}"),
            _ => labels::badge_job(id),
        }),
        Origin::Leader { account } => Some(labels::badge_leader(account)),
        Origin::OutsideAi { tool } => Some(tool.clone()),
        Origin::Unmarked { .. } | Origin::NotCommitted => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roomia_core::{
        attribution::{FactsSource, JobFacts, JobMark},
        project_git::CommitSummary,
    };

    fn make_row(subject: &str, origin: Origin, facts: Option<&JobFacts>) -> CommitRow {
        CommitRow {
            summary: CommitSummary {
                sha: "1234567890abcdef1234567890abcdef12345678".into(),
                parents: vec![],
                author_name: "Roomia".into(),
                author_email: "roomia@localhost".into(),
                author_time: 1_000,
                subject: subject.into(),
                trailers: vec![],
            },
            attribution: CommitAttribution::from_job_facts(origin, facts),
            publish: PublishStatus::Published,
        }
    }

    #[test]
    fn short_age_changes_unit_at_the_hour_and_the_day() {
        assert_eq!(short_age(59), "0m");
        assert_eq!(short_age(3_599), "59m");
        assert_eq!(short_age(3_600), "1h");
        assert_eq!(short_age(86_399), "23h");
        assert_eq!(short_age(86_400), "1d");
    }

    #[test]
    fn commit_tooltip_surfaces_original_subject_only_when_resolved() {
        let verified_facts = JobFacts {
            id: "ab12c".into(),
            room: PathBuf::from("/room"),
            source: FactsSource::Record {
                path: PathBuf::from("/room/jobs/ab12c.json"),
            },
            agent: Some("claude2".into()),
            account: None,
            model: Some("opus".into()),
            effort: None,
            role: None,
            task: Some("Fix the parser.".into()),
            status: Some("done".into()),
            started: None,
            finished: None,
        };
        let missing_facts = JobFacts {
            id: "xy98z".into(),
            room: PathBuf::from("/room"),
            source: FactsSource::Missing,
            agent: None,
            account: None,
            model: None,
            effort: None,
            role: None,
            task: None,
            status: None,
            started: None,
            finished: None,
        };

        let resolved = make_row(
            "Roomia chair job ab12c",
            Origin::Job {
                id: "ab12c".into(),
                mark: JobMark::Subject,
                merge: false,
                merged_by: None,
                agent: None,
                model: None,
            },
            Some(&verified_facts),
        );
        // The row shows the provider mark of the job's agent.
        assert_eq!(row_agent(&resolved.attribution), Some("claude2"));
        assert_eq!(
            commit_tooltip(&resolved, "5 minutes ago"),
            "Fix the parser.\nRoomia chair job ab12c\nclaude2 · ab12c · Roomia · 1234567 · 5 minutes ago"
        );

        let genuine = make_row(
            "Fix the lexer",
            Origin::Job {
                id: "ab12c".into(),
                mark: JobMark::Trailer,
                merge: false,
                merged_by: None,
                agent: None,
                model: None,
            },
            Some(&verified_facts),
        );
        assert_eq!(
            commit_tooltip(&genuine, "5 minutes ago"),
            "Fix the lexer\nclaude2 · ab12c · Roomia · 1234567 · 5 minutes ago"
        );

        let unknown = make_row(
            "Roomia chair job xy98z",
            Origin::Job {
                id: "xy98z".into(),
                mark: JobMark::Subject,
                merge: false,
                merged_by: None,
                agent: None,
                model: None,
            },
            Some(&missing_facts),
        );
        // An unknown agent keeps the letter.
        assert_eq!(row_agent(&unknown.attribution), None);
        assert_eq!(
            commit_tooltip(&unknown, "5 minutes ago"),
            "Roomia chair job xy98z\njob xy98z · Roomia · 1234567 · 5 minutes ago"
        );
    }
}
