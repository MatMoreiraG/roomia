//! The Model test window: pick a model, see the plan and its cost, run it, and read the notes.
//! What may happen when is decided in `state::scores`; the test is `roomia scores test`, and a
//! result is sent, when the person wants it, with `roomia scores send`.

use std::{collections::BTreeMap, ops::Range, path::PathBuf, sync::Arc, time::Duration};

use gpui::{
    AnyElement, Bounds, Context, Div, FocusHandle, FontWeight, KeyDownEvent,
    ListHorizontalSizingBehavior, Stateful, Subscription, TitlebarOptions, UniformListScrollHandle,
    Window, WindowBackgroundAppearance, WindowBounds, WindowKind, WindowOptions, div, prelude::*,
    px, size, uniform_list,
};
use roomia_core::{
    scores::{Category, Family, Source},
    settings::Settings,
};

use super::{
    RoomiaApp,
    widgets::{Fonts, button, hsla, note, toggle},
};
use crate::{
    state::{
        line_input::{self, LineInput, Outcome},
        scores::{
            self, EffortPick, End, Event, Filter, LeftOut, LeftOutReason, Message, Offer,
            OfferPhase, Phase, Pick, Planned, Prepared, Price, PriceKind, Report, Row, Run, Runner,
            Sent, Session, Size, Test, Tested,
        },
        settings_models::{self, AccountCatalog},
        settings_view::room_folder,
    },
    theme::Theme,
};

/// How often a running test is asked for news.
const POLL: Duration = Duration::from_millis(200);
/// Sessions a Quick run covers (`QUICK` of `roomia scores test`); a bigger plan whose spend is
/// unknown is warned about next to the Run button.
const QUICK_SESSIONS: usize = 12;

/// User-facing strings of the Model test window, routed through `roomia_i18n::t`.
mod words {
    use roomia_i18n::t;

    pub fn window_title() -> &'static str {
        t("model_test.window_title", "Model test")
    }
    pub fn private() -> &'static str {
        t(
            "model_test.private",
            "The results stay on this computer unless you choose to send them. The sessions run on the agent's own service and use its quota, like any other call.",
        )
    }
    pub fn needs() -> &'static str {
        t(
            "model_test.needs",
            "Sessions need Linux with bubblewrap, and a Claude or Codex CLI signed in with its own file login.",
        )
    }
    pub fn agent() -> &'static str {
        t("model_test.agent", "Agent")
    }
    pub fn model() -> &'static str {
        t("model_test.model", "Model")
    }
    pub fn effort() -> &'static str {
        t("model_test.effort", "Effort")
    }
    pub fn effort_default() -> &'static str {
        t("model_test.effort_default", "The CLI's own")
    }
    pub fn size() -> &'static str {
        t("model_test.size", "How much")
    }
    pub fn size_whole() -> &'static str {
        t("model_test.size_whole", "The whole test")
    }
    pub fn size_category() -> &'static str {
        t("model_test.size_category", "One category")
    }
    pub fn size_quick() -> &'static str {
        t("model_test.size_quick", "Quick: 12 of one category")
    }
    pub fn size_resume() -> &'static str {
        t("model_test.size_resume", "Continue the last run")
    }
    pub fn category() -> &'static str {
        t("model_test.category", "Category")
    }
    pub fn category_build() -> &'static str {
        t("model_test.category_build", "Build")
    }
    pub fn category_analyze() -> &'static str {
        t("model_test.category_analyze", "Analyze")
    }
    pub fn category_document() -> &'static str {
        t("model_test.category_document", "Document")
    }
    pub fn category_plan() -> &'static str {
        t("model_test.category_plan", "Plan")
    }
    pub fn reading_models() -> &'static str {
        t("model_test.reading_models", "Reading models…")
    }
    pub fn pick_agent_first() -> &'static str {
        t("model_test.pick_agent_first", "Pick an agent first.")
    }
    pub fn no_models() -> &'static str {
        t(
            "model_test.no_models",
            "No models are known for this agent.",
        )
    }
    pub fn show_plan() -> &'static str {
        t("model_test.show_plan", "Show the plan (free)")
    }
    pub fn pick_missing(missing: &str) -> String {
        t("model_test.pick_missing", "Still to pick: {missing}").replace("{missing}", missing)
    }
    pub fn planning() -> &'static str {
        t("model_test.planning", "Making the plan…")
    }
    pub fn plan_of(service: &str, model: &str, effort: &str, edition: &str) -> String {
        t(
            "model_test.plan_of",
            "Plan: {service} {model}, effort {effort}, edition {edition}",
        )
        .replace("{service}", service)
        .replace("{model}", model)
        .replace("{effort}", effort)
        .replace("{edition}", edition)
    }
    pub fn plan_sessions(sessions: usize, done: usize, to_run: usize) -> String {
        t(
            "model_test.plan_sessions",
            "{sessions} sessions: {done} done, {to_run} to run",
        )
        .replace("{sessions}", &sessions.to_string())
        .replace("{done}", &done.to_string())
        .replace("{to_run}", &to_run.to_string())
    }
    pub fn cost(cost: &str) -> String {
        t("model_test.cost", "Predicted quota use: {cost}").replace("{cost}", cost)
    }
    pub fn cost_free() -> &'static str {
        t("model_test.cost_free", "free")
    }
    pub fn cost_unknown() -> &'static str {
        t(
            "model_test.cost_unknown",
            "unknown, no job of this model has been measured",
        )
    }
    pub fn spend_unknown(sessions: usize) -> String {
        t(
            "model_test.spend_unknown",
            "The size of the spend is unknown for {sessions} sessions: no job of this model has been measured. The Quick size runs fewer.",
        )
        .replace("{sessions}", &sessions.to_string())
    }
    pub fn cost_points(total: &str, session: &str) -> String {
        t(
            "model_test.cost_points",
            "about {total} ({session} a session)",
        )
        .replace("{total}", total)
        .replace("{session}", session)
    }
    pub fn cost_points_of(total: &str, window: &str, session: &str) -> String {
        t(
            "model_test.cost_points_of",
            "about {total} of the {window} window ({session} a session)",
        )
        .replace("{total}", total)
        .replace("{window}", window)
        .replace("{session}", session)
    }
    pub fn left(left: &str, window: &str) -> String {
        t("model_test.left", "Left now: {left} of {window}")
            .replace("{left}", left)
            .replace("{window}", window)
    }
    pub fn left_resets(left: &str, window: &str, time: &str) -> String {
        t(
            "model_test.left_resets",
            "Left now: {left} of {window}, resets {time}",
        )
        .replace("{left}", left)
        .replace("{window}", window)
        .replace("{time}", time)
    }
    pub fn cannot_run(problem: &str) -> String {
        t(
            "model_test.cannot_run",
            "This computer cannot run the sessions: {problem}",
        )
        .replace("{problem}", problem)
    }
    pub fn nothing_left() -> &'static str {
        t(
            "model_test.nothing_left",
            "Every session of this test already has a result.",
        )
    }
    pub fn start(count: usize) -> String {
        t("model_test.start", "Run {count} sessions and use quota")
            .replace("{count}", &count.to_string())
    }
    pub fn cancel() -> &'static str {
        t("model_test.cancel", "Cancel")
    }
    pub fn progress(done: usize, total: usize) -> String {
        t("model_test.progress", "{done} of {total} sessions done")
            .replace("{done}", &done.to_string())
            .replace("{total}", &total.to_string())
    }
    pub fn running_session(name: &str) -> String {
        t("model_test.running_session", "Running {name}…").replace("{name}", name)
    }
    pub fn preparing() -> &'static str {
        t("model_test.preparing", "Preparing…")
    }
    pub fn stop() -> &'static str {
        t("model_test.stop", "Stop")
    }
    pub fn stop_note() -> &'static str {
        t(
            "model_test.stop_note",
            "Stopping ends the session that is running, and what it used is lost. Finished sessions are kept.",
        )
    }
    pub fn stopping() -> &'static str {
        t("model_test.stopping", "Stopping…")
    }
    pub fn session_line(name: &str, result: &str, seconds: f64, tokens: u64) -> String {
        t(
            "model_test.session_line",
            "{name}: {result} ({seconds} s, {tokens} tokens)",
        )
        .replace("{name}", name)
        .replace("{result}", result)
        .replace("{seconds}", &format!("{seconds:.0}"))
        .replace("{tokens}", &tokens.to_string())
    }
    pub fn usable() -> &'static str {
        t("model_test.usable", "usable")
    }
    pub fn not_usable() -> &'static str {
        t("model_test.not_usable", "not usable")
    }
    pub fn other_model(model: &str) -> String {
        t(
            "model_test.other_model",
            "answered by {model}, so not counted",
        )
        .replace("{model}", model)
    }
    pub fn complete() -> &'static str {
        t("model_test.complete", "The test is complete.")
    }
    pub fn stopped() -> &'static str {
        t(
            "model_test.stopped",
            "You stopped the test. Finished sessions are kept.",
        )
    }
    pub fn resume() -> &'static str {
        t("model_test.resume", "Continue (shows the plan first)")
    }
    pub fn close_window() -> &'static str {
        t(
            "model_test.close_window",
            "A test is running. Closing this window stops it.",
        )
    }
    pub fn close_app() -> &'static str {
        t(
            "model_test.close_app",
            "A test is running. Stop it first, then close roomia.",
        )
    }
    pub fn stop_and_close() -> &'static str {
        t("model_test.stop_and_close", "Stop and close")
    }
    pub fn keep_running() -> &'static str {
        t("model_test.keep_running", "Keep running")
    }
    pub fn results() -> &'static str {
        t("model_test.results", "Results")
    }
    pub fn results_help() -> &'static str {
        t(
            "model_test.results_help",
            "A note says how many deliveries could be used as they came. \"?\" means few tests.",
        )
    }
    pub fn all() -> &'static str {
        t("model_test.all", "All")
    }
    pub fn level() -> &'static str {
        t("model_test.level", "Level")
    }
    pub fn edition() -> &'static str {
        t("model_test.edition", "Edition")
    }
    pub fn model_filter() -> &'static str {
        t("model_test.model_filter", "Part of a name, then Enter")
    }
    pub fn edition_filter() -> &'static str {
        t("model_test.edition_filter", "The newest one")
    }
    pub fn details() -> &'static str {
        t("model_test.details", "Details")
    }
    pub fn reading_results() -> &'static str {
        t("model_test.reading_results", "Reading results…")
    }
    pub fn no_results() -> &'static str {
        t("model_test.no_results", "No results to show.")
    }
    pub fn folder(folder: &str) -> String {
        t("model_test.folder", "Results are kept in {folder}").replace("{folder}", folder)
    }
    pub fn file(file: &str) -> String {
        t("model_test.file", "Results are kept in {file}").replace("{file}", file)
    }
    pub fn row_title(service: &str, model: &str, effort: &str) -> String {
        t("model_test.row_title", "{service} {model}, effort {effort}")
            .replace("{service}", service)
            .replace("{model}", model)
            .replace("{effort}", effort)
    }
    pub fn default_effort() -> &'static str {
        t("model_test.default_effort", "default")
    }
    pub fn note_of(percent: f64, count: u32) -> String {
        t("model_test.note_of", "{percent}% of {count}")
            .replace("{percent}", &format!("{percent:.0}"))
            .replace("{count}", &count.to_string())
    }
    pub fn not_tested() -> &'static str {
        t("model_test.not_tested", "not tested")
    }
    pub fn mixed_sources() -> &'static str {
        t(
            "model_test.mixed_sources",
            "A note adds together the runs of all its sources. Details lists them apart.",
        )
    }
    pub fn cli_version(cli: &str) -> String {
        t("model_test.cli_version", "CLI {cli}").replace("{cli}", cli)
    }
    pub fn no_runs() -> &'static str {
        t("model_test.no_runs", "No runs of what was asked")
    }
    pub fn source_shipped() -> &'static str {
        t("model_test.source_shipped", "Shipped with roomia")
    }
    pub fn source_local() -> &'static str {
        t("model_test.source_local", "This computer")
    }
    pub fn source_imported() -> &'static str {
        t("model_test.source_imported", "From the community")
    }
    pub fn send_choice() -> &'static str {
        t("model_test.send_choice", "What to do with this result?")
    }
    pub fn keep() -> &'static str {
        t("model_test.keep", "Keep on this computer")
    }
    pub fn kept() -> &'static str {
        t(
            "model_test.kept",
            "Kept on this computer. You can send it later from the results below.",
        )
    }
    pub fn send() -> &'static str {
        t(
            "model_test.send",
            "Send to roomia as well (shows the file first)",
        )
    }
    pub fn send_building() -> &'static str {
        t(
            "model_test.send_building",
            "Building the file. Nothing is sent…",
        )
    }
    pub fn send_title() -> &'static str {
        t("model_test.send_title", "This is exactly what will be sent")
    }
    pub fn send_summary(sessions: usize, bytes: usize) -> String {
        t(
            "model_test.send_summary",
            "The whole file: {sessions} sessions, {bytes} bytes",
        )
        .replace("{sessions}", &sessions.to_string())
        .replace("{bytes}", &bytes.to_string())
    }
    pub fn send_path(path: &str) -> String {
        t("model_test.send_path", "The file is saved in {path}").replace("{path}", path)
    }
    pub fn send_public() -> &'static str {
        t(
            "model_test.send_public",
            "Sending opens a pull request on github.com/MatMoreiraG/roomia with your own GitHub login (gh). Everybody can read it, and it is labelled \"from the community\".",
        )
    }
    pub fn send_left_out(session: &str, reason: &str) -> String {
        t(
            "model_test.send_left_out",
            "Not in the file: {session} {reason}",
        )
        .replace("{session}", session)
        .replace("{reason}", reason)
    }
    pub fn send_left_out_file(session: &str, file: &str, reason: &str) -> String {
        t(
            "model_test.send_left_out_file",
            "Not in the file: {session}, because {file} {reason}",
        )
        .replace("{session}", session)
        .replace("{file}", file)
        .replace("{reason}", reason)
    }
    pub fn send_why_home_folder() -> &'static str {
        t(
            "model_test.send_why_home_folder",
            "holds the path of a folder of yours",
        )
    }
    pub fn send_why_user_name() -> &'static str {
        t("model_test.send_why_user_name", "holds your user name")
    }
    pub fn send_why_host_name() -> &'static str {
        t(
            "model_test.send_why_host_name",
            "holds this computer's name",
        )
    }
    pub fn send_why_account_name() -> &'static str {
        t(
            "model_test.send_why_account_name",
            "holds the name of an account of yours",
        )
    }
    pub fn send_why_not_text() -> &'static str {
        t(
            "model_test.send_why_not_text",
            "is not text, so it cannot be checked",
        )
    }
    pub fn send_why_not_public() -> &'static str {
        t(
            "model_test.send_why_not_public",
            "is not of a public problem of this edition",
        )
    }
    pub fn send_why_unreadable() -> &'static str {
        t(
            "model_test.send_why_unreadable",
            "has saved records that are missing or changed",
        )
    }
    pub fn send_confirm() -> &'static str {
        t("model_test.send_confirm", "Send this file")
    }
    pub fn send_sending() -> &'static str {
        t("model_test.send_sending", "Opening the pull request…")
    }
    pub fn send_opened(url: &str) -> String {
        t("model_test.send_opened", "Sent. The pull request is {url}").replace("{url}", url)
    }
    pub fn send_open_request() -> &'static str {
        t("model_test.send_open_request", "Open the pull request")
    }
    pub fn send_saved(problem: &str) -> String {
        t(
            "model_test.send_saved",
            "No pull request was opened: {problem}. You can add the saved file yourself on the page that opened.",
        )
        .replace("{problem}", problem)
    }
    pub fn send_open_page() -> &'static str {
        t("model_test.send_open_page", "Open the page again")
    }
    pub fn send_close() -> &'static str {
        t("model_test.send_close", "Close")
    }
    pub fn close() -> &'static str {
        t("model_test.close", "Close")
    }
    pub fn source_line(source: &str, runs: u32, left_out: u32, first: &str, last: &str) -> String {
        t(
            "model_test.source_line",
            "{source}: {runs} counted, {left_out} not counted, from {first} to {last}",
        )
        .replace("{source}", source)
        .replace("{runs}", &runs.to_string())
        .replace("{left_out}", &left_out.to_string())
        .replace("{first}", first)
        .replace("{last}", last)
    }
    pub fn cell_line(level: u8, family: &str, usable: u32, total: u32) -> String {
        t(
            "model_test.cell_line",
            "Level {level}, {family}: {usable} of {total} usable",
        )
        .replace("{level}", &level.to_string())
        .replace("{family}", family)
        .replace("{usable}", &usable.to_string())
        .replace("{total}", &total.to_string())
    }
    pub fn interval(low: f64, high: f64) -> String {
        t("model_test.interval", "range {low}% to {high}%")
            .replace("{low}", &format!("{low:.0}"))
            .replace("{high}", &format!("{high:.0}"))
    }
    pub fn other_cli(cli: &str, runs: u32) -> String {
        t(
            "model_test.other_cli",
            "Not in the notes: {runs} of CLI {cli}",
        )
        .replace("{runs}", &runs.to_string())
        .replace("{cli}", cli)
    }
    pub fn bad_line(file: &str, line: usize, reason: &str) -> String {
        t(
            "model_test.bad_line",
            "Could not read {file}, line {line}: {reason}",
        )
        .replace("{file}", file)
        .replace("{line}", &line.to_string())
        .replace("{reason}", reason)
    }
    pub fn family_code() -> &'static str {
        t("model_test.family_code", "code")
    }
    pub fn family_operate() -> &'static str {
        t("model_test.family_operate", "operate")
    }
    pub fn family_data() -> &'static str {
        t("model_test.family_data", "data")
    }
    pub fn family_read() -> &'static str {
        t("model_test.family_read", "read")
    }
    pub fn family_review() -> &'static str {
        t("model_test.family_review", "review")
    }
    pub fn family_document() -> &'static str {
        t("model_test.family_document", "document")
    }
    pub fn family_plan() -> &'static str {
        t("model_test.family_plan", "plan")
    }
}

fn category_name(category: Category) -> &'static str {
    match category {
        Category::Build => words::category_build(),
        Category::Analyze => words::category_analyze(),
        Category::Document => words::category_document(),
        Category::Plan => words::category_plan(),
    }
}

fn family_name(family: Family) -> &'static str {
    match family {
        Family::Code => words::family_code(),
        Family::Operate => words::family_operate(),
        Family::Data => words::family_data(),
        Family::Read => words::family_read(),
        Family::Review => words::family_review(),
        Family::Document => words::family_document(),
        Family::Plan => words::family_plan(),
    }
}

fn source_name(source: Source) -> &'static str {
    match source {
        Source::Shipped => words::source_shipped(),
        Source::Local => words::source_local(),
        Source::Imported => words::source_imported(),
    }
}

fn left_out_text(left: &LeftOut) -> String {
    let reason = match left.reason {
        LeftOutReason::HomeFolder => words::send_why_home_folder(),
        LeftOutReason::UserName => words::send_why_user_name(),
        LeftOutReason::HostName => words::send_why_host_name(),
        LeftOutReason::AccountName => words::send_why_account_name(),
        LeftOutReason::NotText => words::send_why_not_text(),
        LeftOutReason::NotPublic => words::send_why_not_public(),
        LeftOutReason::Unreadable => words::send_why_unreadable(),
    };
    match &left.file {
        Some(file) => words::send_left_out_file(&left.session, file, reason),
        None => words::send_left_out(&left.session, reason),
    }
}

fn size_name(size: Size) -> &'static str {
    match size {
        Size::Whole => words::size_whole(),
        Size::OneCategory => words::size_category(),
        Size::Quick => words::size_quick(),
        Size::Resume => words::size_resume(),
    }
}

fn cost_text(cost: &Price) -> String {
    match (cost.kind, &cost.total, &cost.session, &cost.window) {
        (PriceKind::Free, ..) => words::cost_free().to_owned(),
        (PriceKind::Points, Some(total), Some(session), Some(window)) => {
            words::cost_points_of(total, window, session)
        }
        (PriceKind::Points, Some(total), Some(session), None) => {
            words::cost_points(total, session)
        }
        _ => words::cost_unknown().to_owned(),
    }
}

fn left_text(cost: &Price) -> Option<String> {
    let (left, window) = (cost.left.as_ref()?, cost.left_window.as_ref()?);
    Some(match &cost.resets {
        Some(time) => words::left_resets(left, window, time),
        None => words::left(left, window),
    })
}

fn session_text(session: &Session) -> String {
    let result = match &session.other_model {
        Some(model) => words::other_model(model),
        None if session.usable => words::usable().to_owned(),
        None => words::not_usable().to_owned(),
    };
    words::session_line(&session.name, &result, session.seconds, session.tokens)
}

fn note_text(note: &scores::Note) -> String {
    match note.percent {
        Some(percent) => {
            let few = if note.few() { " ?" } else { "" };
            format!("{}{few}", words::note_of(percent, note.n))
        }
        None => words::not_tested().to_owned(),
    }
}

/// The lines Details adds to a row.
fn detail_lines(row: &Row) -> Vec<String> {
    let mut lines = vec![words::cli_version(&row.cli)];
    if row.by_source.is_empty() {
        lines.push(words::no_runs().to_owned());
    }
    for from in &row.by_source {
        lines.push(words::source_line(
            source_name(from.source),
            from.runs,
            from.left_out,
            &from.first.format("%Y-%m-%d").to_string(),
            &from.last.format("%Y-%m-%d").to_string(),
        ));
        for cell in &from.results {
            let family = family_name(cell.family);
            let mut line = words::cell_line(cell.level, family, cell.usable, cell.total);
            if let Some(interval) = cell.interval {
                line.push_str(", ");
                line.push_str(&words::interval(interval.low, interval.high));
            }
            lines.push(line);
        }
    }
    lines.extend(
        row.other_cli
            .iter()
            .map(|(cli, &runs)| words::other_cli(cli, runs)),
    );
    lines
}

/// What was asked to close while a test runs.
#[derive(Clone, Copy, PartialEq, Eq)]
enum AskClose {
    Window,
    App,
}

/// The two filters that are typed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    Model,
    Edition,
}

impl RoomiaApp {
    pub(super) fn open_scores(&mut self, cx: &mut Context<Self>) {
        self.dropdown.close();
        cx.notify();
        let room = self.shell.selected().map(ToOwned::to_owned);
        let roomia = self.roomia.clone();
        let settings = self.settings.clone();
        if let Some(handle) = self.scores_window {
            let (room, roomia, settings) = (room.clone(), roomia.clone(), settings.clone());
            let shown = handle.update(cx, |scores, window, cx| {
                window.activate_window();
                scores.set_room(room, roomia, settings, cx);
            });
            if shown.is_ok() {
                return;
            }
        }
        let theme = self.theme.clone();
        let fonts = self.fonts.clone();
        let s = &theme.sizes;
        let bounds = Bounds::centered(
            None,
            size(px(s.plugins_window_width), px(s.plugins_window_height)),
            cx,
        );
        let min = size(
            px(s.plugins_window_min_width),
            px(s.plugins_window_min_height),
        );
        let opened = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(min),
                titlebar: Some(TitlebarOptions {
                    title: Some(words::window_title().into()),
                    ..Default::default()
                }),
                kind: WindowKind::Floating,
                app_id: Some("roomia-model-test".into()),
                ..Default::default()
            },
            move |window, cx| {
                let scores = cx.new(|cx| {
                    let mut scores = ScoresWindow::new(theme, fonts, roomia, settings, cx);
                    scores.room = room;
                    scores.read_models(cx);
                    scores.read_notes(cx);
                    scores
                });
                // Escape needs something focused to reach the window.
                let focus = scores.read(cx).focus.clone();
                focus.focus(window, cx);
                let weak = scores.downgrade();
                window.on_window_should_close(cx, move |_, cx| {
                    weak.update(cx, |scores, cx| scores.may_close(AskClose::Window, cx))
                        .unwrap_or(true)
                });
                scores
            },
        );
        self.scores_window = match opened {
            Ok(handle) => Some(handle),
            Err(error) => {
                eprintln!("could not open the Model test window: {error:#}");
                None
            }
        };
    }

    /// Whether a running model test keeps the app open. Its window then comes to the front and
    /// says so.
    pub(super) fn model_test_holds_close(&mut self, cx: &mut Context<Self>) -> bool {
        self.scores_window.is_some_and(|handle| {
            handle
                .update(cx, |scores, window, cx| {
                    let holds = !scores.may_close(AskClose::App, cx);
                    if holds {
                        window.activate_window();
                    }
                    holds
                })
                .unwrap_or(false)
        })
    }
}

pub(super) struct ScoresWindow {
    theme: Arc<Theme>,
    fonts: Fonts,
    applied_appearance: Option<WindowBackgroundAppearance>,
    /// The room selected in the main window when this one was last opened.
    room: Option<PathBuf>,
    roomia: Result<PathBuf, String>,
    settings: Arc<Settings>,
    /// The known models per account; `None` until the first read.
    catalogs: Option<BTreeMap<String, AccountCatalog>>,
    test: Test,
    /// The running test. Dropping it, with the window or the app, stops the test.
    runner: Option<Runner>,
    /// Whether a result is kept or sent too.
    offer: Offer,
    offer_scroll: UniformListScrollHandle,
    ask_close: Option<AskClose>,
    /// The window's root, focused when no field is.
    focus: FocusHandle,
    filter: Filter,
    model_input: LineInput,
    model_focus: FocusHandle,
    edition_input: LineInput,
    edition_focus: FocusHandle,
    /// `None` until the first read.
    report: Option<Result<Report, String>>,
    /// Counts reads of the notes; only the last one is shown.
    notes_asked: u64,
    _quit: Subscription,
}

impl ScoresWindow {
    fn new(
        theme: Arc<Theme>,
        fonts: Fonts,
        roomia: Result<PathBuf, String>,
        settings: Arc<Settings>,
        cx: &mut Context<Self>,
    ) -> Self {
        let quit = cx.on_app_quit(|scores, _| {
            scores.runner = None;
            async {}
        });
        Self {
            theme,
            fonts,
            applied_appearance: None,
            room: None,
            roomia,
            settings,
            catalogs: None,
            test: Test::default(),
            runner: None,
            offer: Offer::default(),
            offer_scroll: UniformListScrollHandle::new(),
            ask_close: None,
            focus: cx.focus_handle(),
            filter: Filter::default(),
            model_input: LineInput::default(),
            model_focus: cx.focus_handle(),
            edition_input: LineInput::default(),
            edition_focus: cx.focus_handle(),
            report: None,
            notes_asked: 0,
            _quit: quit,
        }
    }

    pub(super) fn sync_theme(&mut self, theme: Arc<Theme>, fonts: Fonts, cx: &mut Context<Self>) {
        self.theme = theme;
        self.fonts = fonts;
        cx.notify();
    }

    /// The window was opened again, maybe from another room. A running test keeps its own.
    fn set_room(
        &mut self,
        room: Option<PathBuf>,
        roomia: Result<PathBuf, String>,
        settings: Arc<Settings>,
        cx: &mut Context<Self>,
    ) {
        if self.test.is_running() {
            return;
        }
        if self.room != room || self.roomia != roomia {
            self.test.forget_plan();
        }
        self.room = room;
        self.roomia = roomia;
        self.settings = settings;
        self.read_models(cx);
        self.read_notes(cx);
        cx.notify();
    }

    fn read_models(&self, cx: &mut Context<Self>) {
        let room = self.room.as_deref().map(room_folder);
        let settings = self.settings.clone();
        cx.spawn(async move |this, cx| {
            let catalogs = cx
                .background_executor()
                .spawn(async move {
                    let mut catalogs =
                        settings_models::cached_catalogs(room.as_deref(), &settings);
                    catalogs.retain(|agent, _| scores::testable(room.as_deref(), agent));
                    catalogs
                })
                .await;
            let _ = this.update(cx, |scores, cx| {
                scores.catalogs = Some(catalogs);
                cx.notify();
            });
        })
        .detach();
    }

    fn read_notes(&mut self, cx: &mut Context<Self>) {
        self.notes_asked += 1;
        let asked = self.notes_asked;
        let (roomia, room) = (self.roomia.clone(), self.room.clone());
        let filter = self.filter.clone();
        cx.spawn(async move |this, cx| {
            let report = cx
                .background_executor()
                .spawn(async move { scores::notes(roomia, room.as_deref(), &filter) })
                .await;
            let _ = this.update(cx, |scores, cx| {
                if scores.notes_asked == asked {
                    scores.report = Some(report);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn pick(&mut self, pick: Pick, cx: &mut Context<Self>) {
        self.test.pick(pick);
        cx.notify();
    }

    fn make_plan(&mut self, cx: &mut Context<Self>) {
        let Some((asked, request)) = self.test.start_plan() else {
            return;
        };
        let (roomia, room) = (self.roomia.clone(), self.room.clone());
        cx.notify();
        cx.spawn(async move |this, cx| {
            let plan = cx
                .background_executor()
                .spawn(async move { scores::plan(roomia, room.as_deref(), request) })
                .await;
            let _ = this.update(cx, |scores, cx| {
                scores.test.finish_plan(asked, plan);
                cx.notify();
            });
        })
        .detach();
    }

    /// The person confirmed the plan: this is the only place where a test starts.
    fn start_run(&mut self, cx: &mut Context<Self>) {
        let Some(request) = self.test.confirm() else {
            return;
        };
        self.offer.reset();
        cx.notify();
        match Runner::start(self.roomia.clone(), self.room.as_deref(), &request) {
            Ok(runner) => self.runner = Some(runner),
            Err(error) => {
                self.test.on_message(Message::Ended(Err(error)));
                return;
            }
        }
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(POLL).await;
                let Ok(true) = this.update(cx, |scores, cx| scores.take_messages(cx)) else {
                    break;
                };
            }
        })
        .detach();
    }

    /// Applies what the test reported; whether it still runs.
    fn take_messages(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(runner) = &self.runner else {
            return false;
        };
        let messages = runner.messages();
        if messages.is_empty() {
            return true;
        }
        let new_results = messages.iter().any(|message| {
            matches!(
                message,
                Message::Ended(_) | Message::Event(Event::SessionEnded(_))
            )
        });
        for message in messages {
            self.test.on_message(message);
        }
        let running = self.test.is_running();
        if !running {
            self.runner = None;
            self.ask_close = None;
        }
        if new_results {
            self.read_notes(cx);
        }
        cx.notify();
        running
    }

    fn stop_run(&mut self, cx: &mut Context<Self>) {
        if let Some(runner) = &mut self.runner {
            runner.stop();
        }
        self.test.stopping();
        self.ask_close = None;
        cx.notify();
    }

    /// Plans the rest of the last run of this configuration.
    fn resume(&mut self, cx: &mut Context<Self>) {
        self.test.pick(Pick::Size(Size::Resume));
        self.make_plan(cx);
    }

    fn keep_result(&mut self, cx: &mut Context<Self>) {
        self.offer.keep();
        cx.notify();
    }

    /// Builds the file that would send a result and shows it. Nothing is sent.
    fn show_file(&mut self, tested: Tested, cx: &mut Context<Self>) {
        let Some(asked) = self.offer.build() else {
            return;
        };
        self.offer_scroll = UniformListScrollHandle::new();
        let (roomia, room) = (self.roomia.clone(), self.room.clone());
        cx.notify();
        cx.spawn(async move |this, cx| {
            let file = cx
                .background_executor()
                .spawn(async move { scores::build_file(roomia, room.as_deref(), &tested) })
                .await;
            let _ = this.update(cx, |scores, cx| {
                scores.offer.built(asked, file);
                cx.notify();
            });
        })
        .detach();
    }

    /// The person confirmed the file on screen: this is the only place where one is sent.
    fn send_file(&mut self, cx: &mut Context<Self>) {
        let Some(sha256) = self.offer.confirm() else {
            return;
        };
        let (roomia, room) = (self.roomia.clone(), self.room.clone());
        cx.notify();
        cx.spawn(async move |this, cx| {
            let sent = cx
                .background_executor()
                .spawn(async move { scores::send_file(roomia, room.as_deref(), &sha256) })
                .await;
            let _ = this.update(cx, |scores, cx| {
                if let Ok(Sent::Saved { page, .. }) = &sent {
                    cx.open_url(page);
                }
                scores.offer.sent(sent);
                cx.notify();
            });
        })
        .detach();
    }

    /// False, with the question on screen, while a test runs that nobody asked to stop.
    fn may_close(&mut self, ask: AskClose, cx: &mut Context<Self>) -> bool {
        if !self.test.holds_close() {
            return true;
        }
        self.ask_close = Some(ask);
        cx.notify();
        false
    }

    /// The window's own close, from its button or Escape: the same question as the window
    /// manager's close while a test runs, and a shown question is dropped first.
    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.ask_close.is_some() {
            self.ask_close = None;
            cx.notify();
            return;
        }
        if self.may_close(AskClose::Window, cx) {
            window.remove_window();
        }
    }

    fn filter_category(&mut self, category: Option<Category>, cx: &mut Context<Self>) {
        self.filter.category = category;
        self.read_notes(cx);
        cx.notify();
    }

    fn filter_level(&mut self, level: Option<u8>, cx: &mut Context<Self>) {
        self.filter.level = level;
        self.read_notes(cx);
        cx.notify();
    }

    fn field_key(
        &mut self,
        field: Field,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        let key = &event.keystroke;
        let typed = line_input::typed(
            key.key_char.as_deref(),
            key.modifiers.control,
            key.modifiers.platform,
        );
        let (input, filter) = match field {
            Field::Model => (&mut self.model_input, &mut self.filter.model),
            Field::Edition => (&mut self.edition_input, &mut self.filter.edition),
        };
        match input.key(&key.key, typed) {
            Outcome::Edited => {}
            Outcome::Submit => {
                *filter = input.text();
                self.read_notes(cx);
            }
            Outcome::Cancel => {
                *input = LineInput::new(filter);
                self.focus.focus(window, cx);
            }
        }
        cx.notify();
    }

    /// A line of the form: its name, and what it holds.
    fn form_row(&self, title: &'static str, content: impl IntoElement) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        div()
            .flex()
            .flex_col()
            .gap(px(s.small))
            .child(
                div()
                    .text_size(px(s.text_small))
                    .text_color(hsla(theme.colors.faint))
                    .child(title),
            )
            .child(content)
    }

    /// Buttons of which the picked one is filled.
    fn choices<T: Clone + 'static>(
        &self,
        id: &'static str,
        choices: Vec<(String, bool, T)>,
        enabled: bool,
        act: fn(&mut Self, T, &mut Context<Self>),
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = &self.theme;
        div()
            .flex()
            .flex_wrap()
            .gap(px(theme.sizes.small))
            .children(
                choices
                    .into_iter()
                    .enumerate()
                    .map(|(index, (label, on, choice))| {
                        button(theme, (id, index), label, on)
                            .when(!enabled, |el| {
                                el.cursor_default().opacity(theme.opacity.stopped)
                            })
                            .when(enabled, |el| {
                                el.on_click(cx.listener(move |this, _, _, cx| {
                                    act(this, choice.clone(), cx);
                                }))
                            })
                    }),
            )
    }

    fn picker(&self, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let picks = self.test.picks();
        let enabled = !self.test.is_running();
        let form = div().flex().flex_col().gap(px(theme.sizes.pad_small));
        let Some(catalogs) = &self.catalogs else {
            return form.child(note(theme, words::reading_models()));
        };
        let agents = catalogs
            .keys()
            .map(|agent| {
                let on = picks.agent.as_ref() == Some(agent);
                (agent.clone(), on, Pick::Agent(agent.clone()))
            })
            .collect();
        let agents = self.choices("test-agent", agents, enabled, Self::pick, cx);
        let form = form.child(self.form_row(words::agent(), agents));
        let Some(catalog) = picks.agent.as_ref().and_then(|agent| catalogs.get(agent)) else {
            return form.child(note(theme, words::pick_agent_first()));
        };
        if catalog.models.is_empty() {
            return form.child(note(theme, words::no_models()));
        }
        let models = catalog
            .models
            .iter()
            .map(|model| {
                let on = picks.model.as_ref() == Some(&model.id);
                (model.label.clone(), on, Pick::Model(model.id.clone()))
            })
            .collect();
        let default_effort = (words::effort_default().to_owned(), EffortPick::CliDefault);
        let named = scores::efforts(catalog)
            .map(|effort| (effort.clone(), EffortPick::Named(effort.clone())));
        let efforts = std::iter::once(default_effort)
            .chain(named)
            .map(|(label, effort)| {
                let on = picks.effort.as_ref() == Some(&effort);
                (label, on, Pick::Effort(effort))
            })
            .collect();
        let sizes = Size::ALL
            .into_iter()
            .map(|size| {
                let on = picks.size == Some(size);
                (size_name(size).to_owned(), on, Pick::Size(size))
            })
            .collect();
        let models = self.choices("test-model", models, enabled, Self::pick, cx);
        let efforts = self.choices("test-effort", efforts, enabled, Self::pick, cx);
        let sizes = self.choices("test-size", sizes, enabled, Self::pick, cx);
        let form = form
            .child(self.form_row(words::model(), models))
            .child(self.form_row(words::effort(), efforts))
            .child(self.form_row(words::size(), sizes));
        if !picks.size.is_some_and(Size::needs_category) {
            return form;
        }
        let categories = Category::ALL
            .into_iter()
            .map(|category| {
                let on = picks.category == Some(category);
                let label = category_name(category).to_owned();
                (label, on, Pick::Category(category))
            })
            .collect();
        let categories = self.choices("test-category", categories, enabled, Self::pick, cx);
        form.child(self.form_row(words::category(), categories))
    }

    /// A bordered box for the plan, the run or a row of results.
    fn panel(&self) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        div()
            .flex()
            .flex_col()
            .gap(px(s.small))
            .p(px(s.pad))
            .rounded(px(theme.radii.row))
            .border(px(s.card_border_width))
            .border_color(hsla(c.line))
            .bg(hsla(c.card_base))
    }

    fn title(&self, text: impl Into<gpui::SharedString>) -> Div {
        div()
            .font_weight(FontWeight::SEMIBOLD)
            .text_size(px(self.theme.sizes.text_title))
            .child(text.into())
    }

    /// What the plan still waits for, named as its rows are.
    fn missing_picks(&self) -> String {
        let picks = self.test.picks();
        let mut missing = Vec::new();
        if picks.agent.is_none() {
            missing.push(words::agent());
        }
        if picks.model.is_none() {
            missing.push(words::model());
        }
        if picks.effort.is_none() {
            missing.push(words::effort());
        }
        if picks.size.is_none() {
            missing.push(words::size());
        }
        if picks.size.is_some_and(Size::needs_category) && picks.category.is_none() {
            missing.push(words::category());
        }
        missing.join(", ")
    }

    fn plan_button(&self, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        let ready = self.test.picks().request().is_some();
        let missing = (!ready).then(|| self.missing_picks());
        div()
            .flex()
            .flex_col()
            .items_start()
            .gap(px(s.small))
            .child(
                button(theme, "test-show-plan", words::show_plan(), ready)
                    .when(!ready, |el| {
                        el.cursor_default().opacity(theme.opacity.stopped)
                    })
                    .when(ready, |el| {
                        el.on_click(cx.listener(|this, _, _, cx| this.make_plan(cx)))
                    }),
            )
            .when_some(missing, |el, missing| {
                el.child(note(theme, words::pick_missing(&missing)))
            })
    }

    fn state(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.theme;
        let c = &theme.colors;
        match self.test.phase() {
            Phase::Picking => self.plan_button(cx).into_any_element(),
            Phase::Planning => note(theme, words::planning()).into_any_element(),
            Phase::PlanFailed(error) => div()
                .flex()
                .flex_col()
                .gap(px(theme.sizes.pad_small))
                .child(div().text_color(hsla(c.bad)).child(error.clone()))
                .child(self.plan_button(cx))
                .into_any_element(),
            Phase::Planned(planned) => self.planned(planned, cx).into_any_element(),
            Phase::Running(run) => self.running(run, cx).into_any_element(),
            Phase::Ended(run, end) => self.ended(run, end, cx).into_any_element(),
        }
    }

    fn planned(&self, planned: &Planned, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let plan = &planned.plan;
        let effort = plan.effort.as_deref().unwrap_or(words::default_effort());
        let size = match (plan.quick, plan.category) {
            (true, Some(category)) => {
                format!("{} · {}", words::size_quick(), category_name(category))
            }
            (true, None) => words::size_quick().to_owned(),
            (false, Some(category)) => {
                format!("{} · {}", words::size_category(), category_name(category))
            }
            (false, None) => words::size_whole().to_owned(),
        };
        self.panel()
            .child(self.title(words::plan_of(
                &plan.service,
                &plan.model,
                effort,
                &plan.edition,
            )))
            .child(size)
            .child(words::plan_sessions(
                plan.sessions,
                plan.done.len(),
                plan.to_run,
            ))
            .when_some(plan.cost.as_ref(), |el, cost| {
                el.child(
                    div()
                        .text_color(hsla(c.warn))
                        .child(words::cost(&cost_text(cost))),
                )
                .children(left_text(cost))
            })
            .when(plan.to_run == 0, |el| el.child(words::nothing_left()))
            .when_some(planned.problem.as_ref(), |el, problem| {
                el.child(
                    div()
                        .text_color(hsla(c.bad))
                        .child(words::cannot_run(problem)),
                )
            })
            .child(
                div()
                    .text_color(hsla(c.muted))
                    .child(words::folder(&plan.folder)),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_end()
                    .gap(px(s.pad_small))
                    .when_some(self.unknown_spend(planned), |el, sessions| {
                        el.child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_color(hsla(c.warn))
                                .child(words::spend_unknown(sessions)),
                        )
                    })
                    .child(
                        button(theme, "test-cancel", words::cancel(), false).on_click(cx.listener(
                            |this, _, _, cx| {
                                this.test.forget_plan();
                                cx.notify();
                            },
                        )),
                    )
                    .when(planned.can_start(), |el| {
                        el.child(
                            button(theme, "test-start", words::start(plan.to_run), true)
                                .on_click(cx.listener(|this, _, _, cx| this.start_run(cx))),
                        )
                    }),
            )
    }

    /// The sessions to run when their spend cannot be sized: the cost is unknown and there are
    /// more than a Quick run's worth.
    fn unknown_spend(&self, planned: &Planned) -> Option<usize> {
        let unknown = planned
            .plan
            .cost
            .as_ref()
            .is_some_and(|cost| cost.kind == PriceKind::Unknown);
        (planned.can_start() && unknown && planned.plan.to_run > QUICK_SESSIONS)
            .then_some(planned.plan.to_run)
    }

    /// How far a run is, and its sessions with the newest first.
    fn sessions(&self, run: &Run) -> Div {
        let c = &self.theme.colors;
        self.panel()
            .child(self.title(words::progress(run.sessions.len(), run.total)))
            .when_some(run.current.as_ref(), |el, name| {
                el.child(words::running_session(name))
            })
            .children(run.sessions.iter().rev().map(|session| {
                div()
                    .text_color(hsla(c.muted))
                    .child(session_text(session))
            }))
    }

    fn running(&self, run: &Run, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let controls = if run.stopping {
            div().child(words::stopping())
        } else {
            div()
                .flex()
                .items_center()
                .gap(px(s.pad_small))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.muted))
                        .child(words::stop_note()),
                )
                .child(
                    button(theme, "test-stop", words::stop(), true)
                        .on_click(cx.listener(|this, _, _, cx| this.stop_run(cx))),
                )
        };
        let waiting = run.current.is_none() && run.sessions.is_empty() && !run.stopping;
        div()
            .flex()
            .flex_col()
            .gap(px(s.pad_small))
            .child(controls)
            .when(waiting, |el| el.child(note(theme, words::preparing())))
            .child(self.sessions(run))
    }

    fn ended(&self, run: &Run, end: &End, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let (text, color) = match end {
            End::Complete => (words::complete().to_owned(), c.good),
            End::Paused(reason) => (reason.clone(), c.warn),
            End::Stopped => (words::stopped().to_owned(), c.warn),
            End::Failed(error) => (error.clone(), c.bad),
        };
        div()
            .flex()
            .flex_col()
            .gap(px(s.pad_small))
            .child(div().text_color(hsla(color)).child(text))
            .when(*end != End::Complete, |el| {
                el.child(
                    div().flex().child(
                        button(theme, "test-resume", words::resume(), true)
                            .on_click(cx.listener(|this, _, _, cx| this.resume(cx))),
                    ),
                )
            })
            .children(self.choice(run, cx))
            .child(self.sessions(run))
    }

    /// Keep the result of a run, or send it too. Doing nothing keeps it.
    fn choice(&self, run: &Run, cx: &mut Context<Self>) -> Option<Div> {
        let theme = &self.theme;
        let tested = run.tested.clone()?;
        if run.sessions.is_empty() {
            return None;
        }
        match self.offer.phase() {
            OfferPhase::Idle => {}
            OfferPhase::Kept => return Some(note(theme, words::kept())),
            _ => return None,
        }
        Some(
            self.panel().child(words::send_choice()).child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(theme.sizes.pad_small))
                    .child(
                        button(theme, "test-keep-result", words::keep(), true)
                            .on_click(cx.listener(|this, _, _, cx| this.keep_result(cx))),
                    )
                    .child(
                        button(theme, "test-send-result", words::send(), false).on_click(
                            cx.listener(move |this, _, _, cx| this.show_file(tested.clone(), cx)),
                        ),
                    ),
            ),
        )
    }

    /// The file to send, and what came of it, in place of the rest of the window.
    fn offer(&self, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let page = div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .p(px(s.pad))
            .gap(px(s.pad_small));
        let buttons = div()
            .flex_none()
            .flex()
            .flex_wrap()
            .justify_end()
            .gap(px(s.pad_small));
        let close = button(theme, "offer-close", words::send_close(), false).on_click(cx.listener(
            |this, _, _, cx| {
                this.offer.close();
                cx.notify();
            },
        ));
        let keep = button(theme, "offer-keep", words::keep(), true)
            .on_click(cx.listener(|this, _, _, cx| this.keep_result(cx)));
        match self.offer.phase() {
            OfferPhase::Idle | OfferPhase::Kept | OfferPhase::Closed => page,
            OfferPhase::Building => page
                .child(note(theme, words::send_building()))
                .child(buttons.child(keep)),
            OfferPhase::Shown(file) => self.shown_file(page, file, cx).child(
                buttons.child(keep).child(
                    button(theme, "offer-send", words::send_confirm(), false)
                        .on_click(cx.listener(|this, _, _, cx| this.send_file(cx))),
                ),
            ),
            OfferPhase::Sending => page.child(note(theme, words::send_sending())),
            OfferPhase::Done(Sent::Opened { url }) => {
                let link = url.clone();
                page.child(
                    div()
                        .text_color(hsla(c.good))
                        .child(words::send_opened(url)),
                )
                .child(
                    buttons.child(close).child(
                        button(theme, "offer-request", words::send_open_request(), true)
                            .on_click(cx.listener(move |_, _, _, cx| cx.open_url(&link))),
                    ),
                )
            }
            OfferPhase::Done(Sent::Saved {
                path,
                page: address,
                problem,
            }) => {
                let link = address.clone();
                page.child(
                    div()
                        .text_color(hsla(c.warn))
                        .child(words::send_saved(problem)),
                )
                .child(words::send_path(path))
                .child(
                    buttons.child(close).child(
                        button(theme, "offer-page", words::send_open_page(), true)
                            .on_click(cx.listener(move |_, _, _, cx| cx.open_url(&link))),
                    ),
                )
            }
            OfferPhase::Failed(error) => page
                .child(div().text_color(hsla(c.bad)).child(error.clone()))
                .child(buttons.child(close)),
        }
    }

    /// Every byte of the file, what is not in it and why, and what sending does.
    fn shown_file(&self, page: Div, file: &Prepared, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        page.child(self.title(words::send_title()))
            .child(words::send_summary(file.sessions, file.bytes()))
            .child(
                div()
                    .text_color(hsla(c.muted))
                    .child(words::send_path(&file.path)),
            )
            .when(!file.left_out.is_empty(), |el| {
                el.child(
                    div()
                        .id("offer-left-out")
                        .flex_none()
                        .max_h(px(s.top_menu_max_height * 0.25))
                        .overflow_y_scroll()
                        .text_color(hsla(c.warn))
                        .children(
                            file.left_out
                                .iter()
                                .map(|left| div().child(left_out_text(left))),
                        ),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .p(px(s.pad_small))
                    .rounded(px(theme.radii.row))
                    .border(px(s.card_border_width))
                    .border_color(hsla(c.line))
                    .bg(hsla(c.card_base))
                    .font(self.fonts.mono.clone())
                    .text_size(px(s.text_small))
                    .child(
                        uniform_list(
                            "offer-file",
                            file.rows.len(),
                            cx.processor(|this, range: Range<usize>, _window: &mut Window, _| {
                                this.file_rows(range)
                            }),
                        )
                        .with_horizontal_sizing_behavior(
                            ListHorizontalSizingBehavior::Unconstrained,
                        )
                        .with_width_from_item(file.longest_row())
                        .track_scroll(&self.offer_scroll)
                        .flex_1()
                        .min_h_0(),
                    ),
            )
            .child(div().text_color(hsla(c.warn)).child(words::send_public()))
    }

    fn file_rows(&self, range: Range<usize>) -> Vec<AnyElement> {
        let OfferPhase::Shown(file) = self.offer.phase() else {
            return Vec::new();
        };
        let height = self.theme.sizes.text_small * 1.5;
        range
            .filter_map(|index| file.rows.get(index))
            .map(|row| {
                div()
                    .h(px(height))
                    .whitespace_nowrap()
                    .child(row.clone())
                    .into_any_element()
            })
            .collect()
    }

    fn field(
        &self,
        field: Field,
        placeholder: &'static str,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let (id, input, focus) = match field {
            Field::Model => ("results-model", &self.model_input, &self.model_focus),
            Field::Edition => ("results-edition", &self.edition_input, &self.edition_focus),
        };
        let (before, after) = input.split();
        let empty = before.is_empty() && after.is_empty();
        let focused = focus.is_focused(window);
        let on_click = focus.clone();
        div()
            .id(id)
            .h(px(s.button + s.small))
            .w(px(s.dialog_width * 0.5))
            .px(px(s.pad_small))
            .flex()
            .items_center()
            .overflow_hidden()
            .whitespace_nowrap()
            .rounded(px(theme.radii.button))
            .border(px(s.card_border_width))
            .border_color(hsla(if focused { c.accent } else { c.line }))
            .cursor_text()
            .track_focus(focus)
            .on_click(cx.listener(move |_, _, window, cx| {
                on_click.focus(window, cx);
                cx.notify();
            }))
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                this.field_key(field, event, window, cx);
            }))
            .child(before)
            .when(focused, |el| {
                el.child(
                    div()
                        .flex_none()
                        .w(px(s.card_border_width))
                        .h(px(s.text_small))
                        .bg(hsla(c.accent_2)),
                )
            })
            .child(after)
            .when(empty, |el| {
                el.child(div().text_color(hsla(c.faint)).child(placeholder))
            })
    }

    fn filters(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        let categories = std::iter::once(None)
            .chain(Category::ALL.map(Some))
            .map(|category| {
                let label = category.map_or(words::all(), category_name).to_owned();
                (label, self.filter.category == category, category)
            })
            .collect();
        let levels = [None, Some(1), Some(2), Some(3)]
            .map(|level: Option<u8>| {
                let label = level.map_or_else(|| words::all().to_owned(), |n| n.to_string());
                (label, self.filter.level == level, level)
            })
            .to_vec();
        let categories = self.choices(
            "results-category",
            categories,
            true,
            Self::filter_category,
            cx,
        );
        let levels = self.choices("results-level", levels, true, Self::filter_level, cx);
        let model = self.field(Field::Model, words::model_filter(), window, cx);
        let edition = self.field(Field::Edition, words::edition_filter(), window, cx);
        let details = toggle(theme, "results-details", self.filter.details).on_click(cx.listener(
            |this, _, _, cx| {
                this.filter.details = !this.filter.details;
                this.read_notes(cx);
                cx.notify();
            },
        ));
        div()
            .flex()
            .flex_wrap()
            .gap(px(s.pad))
            .child(self.form_row(words::category(), categories))
            .child(self.form_row(words::level(), levels))
            .child(self.form_row(words::model(), model))
            .child(self.form_row(words::edition(), edition))
            .child(self.form_row(words::details(), details))
    }

    fn results(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let section = div()
            .flex()
            .flex_col()
            .gap(px(s.pad_small))
            .child(self.title(words::results()))
            .child(note(theme, words::results_help()))
            .child(self.filters(window, cx));
        let report = match &self.report {
            None => return section.child(note(theme, words::reading_results())),
            Some(Err(error)) => {
                return section.child(div().text_color(hsla(c.bad)).child(error.clone()));
            }
            Some(Ok(report)) => report,
        };
        let kept = match &report.edition {
            Some(edition) => {
                let file = PathBuf::from(&report.folder).join(format!("{edition}.jsonl"));
                words::file(&file.display().to_string())
            }
            None => words::folder(&report.folder),
        };
        section
            .when(report.configurations.is_empty(), |el| {
                el.child(note(theme, words::no_results()))
            })
            .children(
                report
                    .configurations
                    .iter()
                    .enumerate()
                    .map(|(index, row)| self.row(index, row, cx)),
            )
            .when(report.mixes_sources(), |el| {
                el.child(note(theme, words::mixed_sources()))
            })
            .children(report.bad_lines.iter().map(|bad| {
                div().text_color(hsla(c.warn)).child(words::bad_line(
                    &bad.file,
                    bad.line,
                    &bad.reason,
                ))
            }))
            .child(div().text_color(hsla(c.muted)).child(kept))
    }

    fn row(&self, index: usize, row: &Row, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let effort = row.effort.as_deref().unwrap_or(words::default_effort());
        // A running test keeps the window, with its Stop button.
        let can_send = row.sources.contains(&Source::Local) && !self.test.is_running();
        let tested = Tested {
            service: row.service.clone(),
            model: row.model.clone(),
            effort: row.effort.clone(),
        };
        self.panel()
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(words::row_title(&row.service, &row.model, effort)),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(s.pad))
                    .children(row.notes.iter().map(|(&category, note)| {
                        let tested = note.percent.is_some();
                        div()
                            .text_color(hsla(if tested { c.text } else { c.faint }))
                            .child(format!("{}: {}", category_name(category), note_text(note)))
                    })),
            )
            .when(self.filter.details, |el| {
                el.children(detail_lines(row).into_iter().map(|line| {
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.muted))
                        .child(line)
                }))
            })
            .when(can_send, |el| {
                el.child(
                    div().flex().child(
                        button(theme, ("results-send", index), words::send(), false).on_click(
                            cx.listener(move |this, _, _, cx| this.show_file(tested.clone(), cx)),
                        ),
                    ),
                )
            })
    }

    /// The question shown when something is closed while a test runs.
    fn close_question(&self, ask: AskClose, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let (question, stop) = match ask {
            AskClose::Window => (words::close_window(), words::stop_and_close()),
            AskClose::App => (words::close_app(), words::stop()),
        };
        div()
            .flex_none()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(s.pad_small))
            .p(px(s.pad))
            .border_b(px(s.card_border_width))
            .border_color(hsla(c.line))
            .bg(hsla(c.raised))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_color(hsla(c.warn))
                    .child(question),
            )
            .child(
                button(theme, "test-keep", words::keep_running(), false).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.ask_close = None;
                        cx.notify();
                    },
                )),
            )
            .child(
                button(theme, "test-stop-close", stop, true).on_click(cx.listener(
                    move |this, _, window, cx| {
                        this.stop_run(cx);
                        if ask == AskClose::Window {
                            window.remove_window();
                        }
                    },
                )),
            )
    }
}

impl Render for ScoresWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme.clone();
        let appearance = if theme.transparency.enabled {
            WindowBackgroundAppearance::Transparent
        } else {
            WindowBackgroundAppearance::Opaque
        };
        if self.applied_appearance != Some(appearance) {
            window.set_background_appearance(appearance);
            self.applied_appearance = Some(appearance);
        }
        let s = &theme.sizes;
        let question = self.ask_close.map(|ask| self.close_question(ask, cx));
        // A tiling desktop shows no title bar, so the window carries its own close.
        let header = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(s.pad_small))
            .px(px(s.pad))
            .py(px(s.pad_small))
            .border_b_1()
            .border_color(hsla(theme.colors.line))
            .child(self.title(words::window_title()))
            .child(div().flex_1())
            .child(
                button(&theme, "test-close", words::close(), false)
                    .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
            );
        let body = if self.offer.is_open() {
            self.offer(cx).into_any_element()
        } else {
            let content = div()
                .flex()
                .flex_col()
                .p(px(s.pad))
                .gap(px(s.pad))
                .child(words::private())
                .child(note(&theme, words::needs()))
                .child(self.picker(cx))
                .child(self.state(cx))
                .child(self.results(window, cx));
            div()
                .id("model-test")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .child(content)
                .into_any_element()
        };
        div()
            .id("model-test-window")
            .size_full()
            .flex()
            .flex_col()
            .bg(hsla(theme.backdrop(theme.colors.base)))
            .font(self.fonts.ui.clone())
            .text_size(px(s.text))
            .text_color(hsla(theme.colors.text))
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    this.close(window, cx);
                    cx.stop_propagation();
                }
            }))
            .children(question)
            .child(header)
            .child(body)
    }
}
