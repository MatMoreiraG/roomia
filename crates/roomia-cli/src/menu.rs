//! The menu of models: what a leader's call that names no model gets instead of a job.
//!
//! [`gather`] reads the accounts, marks, quota and test results. Everything else is a pure
//! function over those inputs. A menu is kept in the memory of the process for [`LIFETIME`] and
//! is bound to the call it answered, so a later call can pick one of its rows.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Mutex, PoisonError},
};

use anyhow::{Result, ensure};
use chrono::{DateTime, TimeDelta, Utc};
use roomia_core::{
    access::JobAccess,
    action_cost::Outlook,
    adapter::{Config, Effort},
    call_policy::{CallVerdict, direct_models, model_verdict},
    instances::Instance,
    jobs::Jobs,
    models::models_for,
    posture,
    quota::{Budgets, Quota},
    room::Room,
    route,
    scores::{self, Category, Configuration, Cost, Level, Observation},
    settings::{ModelPermission, Settings, SettingsFile},
    view::Mode,
};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{calls::refuse_model_above_plan, choices::Choices};

/// How long a menu can be picked from.
const LIFETIME: TimeDelta = TimeDelta::minutes(10);
const PAGE: usize = 5;

static MENUS: Mutex<Menus> = Mutex::new(Menus(Vec::new()));

/// What a leader's call says about the menu. Only `call_agent` of a leader and `roomia call` set
/// it, so roomia's own calls never get a menu.
#[derive(Clone, Debug, Default)]
pub struct Ask {
    pub category: Option<Category>,
    pub level: Option<Level>,
    pub score: Option<u8>,
    /// The id of the menu to pick from.
    pub menu: Option<String>,
    pub pick: Option<usize>,
    pub page: Option<usize>,
}

/// The kind of task a menu is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Kind {
    pub category: Category,
    pub level: Level,
    /// Minimum usable delivery score out of ten.
    pub score: u8,
    /// The call left out one of the two.
    pub guessed: bool,
}

impl Ask {
    /// The kind of task the call names; what it leaves out is guessed from `task`.
    pub fn kind(&self, task: &str) -> Kind {
        let (category, level) = guess(task);
        Kind {
            category: self.category.unwrap_or(category),
            level: self.level.unwrap_or(level),
            score: self.score.unwrap_or(0),
            guessed: self.category.is_none() || self.level.is_none(),
        }
    }
}

/// The call a menu answers. A pick must come from the same one.
#[derive(Clone, Debug, PartialEq)]
pub struct Scope {
    pub task: String,
    pub role: Option<String>,
    pub access: Option<JobAccess>,
    pub estimate: Option<f64>,
}

const BUILD: &[&str] = &[
    "add",
    "build",
    "change",
    "create",
    "fix",
    "implement",
    "make",
    "migrate",
    "port",
    "refactor",
    "remove",
    "rename",
    "replace",
    "rewrite",
    "update",
    "wire",
];
const ANALYZE: &[&str] = &[
    "analyse",
    "analyze",
    "audit",
    "check",
    "compare",
    "critique",
    "debug",
    "explain",
    "find",
    "investigate",
    "measure",
    "review",
    "why",
];
const DOCUMENT: &[&str] = &[
    "changelog",
    "docs",
    "document",
    "documentation",
    "guide",
    "readme",
    "translate",
];
const PLAN: &[&str] = &["design", "outline", "plan", "propose", "roadmap"];
const SHORT: &[&str] = &["bump", "quick", "rename", "small", "trivial", "typo"];
const LONG: &[&str] = &["migrate", "migration", "overhaul", "redesign", "rewrite"];

/// The kind of task its words suggest: the first listed word decides, and a build word with a
/// document one among the three words after it ("update the user guide") is a document. Build
/// level 2 when no word says otherwise.
pub fn guess(task: &str) -> (Category, Level) {
    let task = task.to_lowercase();
    let words: Vec<&str> = task
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    let category = words
        .iter()
        .enumerate()
        .find_map(|(at, word)| {
            if BUILD.contains(word) {
                let mut object = words[at + 1..].iter().take(3);
                Some(if object.any(|word| DOCUMENT.contains(word)) {
                    Category::Document
                } else {
                    Category::Build
                })
            } else if ANALYZE.contains(word) {
                Some(Category::Analyze)
            } else if DOCUMENT.contains(word) {
                Some(Category::Document)
            } else {
                PLAN.contains(word).then_some(Category::Plan)
            }
        })
        .unwrap_or(Category::Build);
    let any = |list: &[&str]| words.iter().any(|word| list.contains(word));
    let level = if any(LONG) {
        Level::Three
    } else if any(SHORT) {
        Level::One
    } else {
        Level::Two
    };
    (category, level)
}

/// One model and effort of an account that the call could use.
#[derive(Clone, Debug, PartialEq)]
pub struct Offer {
    pub agent: String,
    pub config: Configuration,
    /// The user must approve the model or effort.
    pub ask: bool,
    pub outlook: Outlook,
}

/// What a menu is built from.
#[derive(Clone, Debug, Default)]
pub struct Inputs {
    pub offers: Vec<Offer>,
    /// Agents that take no model, so they have no row.
    pub no_model: Vec<String>,
    pub observations: Vec<Observation>,
    pub edition: String,
}

/// Include catalog models even without a mark or test result. Explicitly marked and
/// tested efforts get their own rows. Leave an unspecified effort to the CLI.
fn configurations(
    settings: &Settings,
    account: &str,
    service: &str,
    observations: &[Observation],
    known: &BTreeSet<String>,
    usable: impl Fn(&str) -> bool,
    efforts: impl Fn(&str) -> Vec<Effort>,
) -> Vec<(String, Option<Effort>, bool)> {
    let mut found = Vec::new();
    let mut add = |model: &str, effort: Option<Effort>| {
        let ask = match model_verdict(settings, account, Some(model), effort.map(Effort::name)) {
            CallVerdict::Refuse { .. } => return,
            CallVerdict::Ask { .. } => true,
            CallVerdict::Direct => false,
        };
        let entry = (model.to_owned(), effort, ask);
        if !found.contains(&entry) && usable(model) {
            found.push(entry);
        }
    };
    let marks = settings.model_permissions.get(account);
    let mut models = known.clone();
    models.extend(direct_models(settings, account));
    if let Some(marks) = marks {
        models.extend(marks.models.keys().cloned());
    }
    for model in models {
        let mut direct = false;
        for effort in efforts(&model) {
            match settings.effort_mark(account, effort.name()) {
                ModelPermission::Direct => direct = true,
                ModelPermission::Ask
                    if marks.is_some_and(|m| m.efforts.contains_key(effort.name())) => {}
                _ => continue,
            }
            add(&model, Some(effort));
        }
        if !direct {
            add(&model, None);
        }
    }
    let tested: BTreeSet<(&str, Option<&str>)> = observations
        .iter()
        .map(|run| &run.config)
        .filter(|config| config.service == service)
        .map(|config| (config.model.as_str(), config.effort.as_deref()))
        .collect();
    for (model, effort) in tested {
        match effort.map(str::parse::<Effort>) {
            None => add(model, None),
            Some(Ok(effort)) if efforts(model).contains(&effort) => add(model, Some(effort)),
            Some(_) => {}
        }
    }
    found
}

/// The results of the newest edition in the store. Without a store there are none.
fn test_results() -> Option<(String, Vec<Observation>)> {
    let store = scores::Store::open().ok()?;
    let edition = store.newest_edition().ok()??;
    let loaded = store.load(&edition, &[]).ok()?;
    Some((edition, loaded.observations))
}

/// Where [`gather`] reads the settings of the call.
pub struct Source<'a> {
    pub room: &'a Room,
    pub routing: &'a route::Settings,
    pub settings: &'a Settings,
    /// The settings file, when there is one: the plans of the accounts are read from it.
    pub file: Option<&'a SettingsFile>,
    pub allow_unknown_model: bool,
    pub mode: Mode,
    pub strict: bool,
    pub estimate: Option<f64>,
}

/// Read models and per-provider quotas after refreshing the selected accounts.
pub fn gather(source: &Source, accounts: &[(Instance, Effort)], no_model: Vec<String>) -> Inputs {
    let Source {
        room,
        routing,
        settings,
        file,
        allow_unknown_model,
        mode,
        strict,
        estimate,
    } = *source;
    let (edition, observations) = test_results().unwrap_or_default();
    let budgets = Budgets::load(Some(room.path()));
    let history = Jobs::new(room).quota_history().unwrap_or_default();
    let now = Utc::now();
    let mut inputs = Inputs {
        no_model,
        edition,
        ..Inputs::default()
    };
    for (instance, max_effort) in accounts {
        let (agent, account) = (instance.name(), instance.account_name());
        let service = instance.adapter().name();
        let choices = Choices::load(instance, routing);
        let known: BTreeSet<String> = match choices.models() {
            Some(models) => models.into_iter().map(str::to_owned).collect(),
            None => models_for(service, "")
                .into_iter()
                .flat_map(|choice| {
                    if choice.effort_in_id {
                        choice.variants.into_iter().map(|(_, id)| id).collect()
                    } else {
                        vec![choice.id]
                    }
                })
                .collect(),
        };
        let found = configurations(
            settings,
            account,
            service,
            &observations,
            &known,
            |model| {
                choices
                    .model_warning(agent, Some(model), allow_unknown_model)
                    .is_ok()
                    && refuse_model_above_plan(file, instance, Some(model)).is_ok()
            },
            |model| choices.efforts(Some(model), *max_effort),
        );
        let mut quotas: BTreeMap<String, Quota> = BTreeMap::new();
        for (model, effort, ask) in found {
            let quota = quotas.entry(model.clone()).or_insert_with(|| {
                instance
                    .quota_for_call(room.path(), routing, &budgets, mode, Some(&model))
                    .for_model(Some(&model))
            });
            let mut config = Config {
                model: Some(model.clone()),
                effort,
                ..Config::default()
            };
            instance.configure(&mut config);
            let free = posture::is_free(service, quota.plan.as_deref(), Some(&model));
            let forecast = history.forecast(service, &config);
            let limits = if strict {
                crate::mcp::check_quota(quota)
            } else {
                quota.check_limited()
            };
            if limits.is_err()
                || quota.check_caps(forecast, now).is_err()
                || !quota.fits_call(forecast, estimate, now)
            {
                continue;
            }
            let outlook = forecast.outlook(quota, free, now);
            let effort = effort.map(Effort::name);
            inputs.offers.push(Offer {
                agent: agent.to_owned(),
                config: Configuration {
                    service: service.to_owned(),
                    cli: scores::latest_cli(&observations, service, &model, effort),
                    effort: effort.map(str::to_owned),
                    model,
                },
                ask,
                outlook,
            });
        }
    }
    inputs.observations = observations;
    inputs
}

/// One line of the menu, as `call_agent` returns it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Row {
    #[serde(rename = "n")]
    pub number: usize,
    pub agent: String,
    pub model: String,
    pub provider: String,
    pub cli: String,
    /// `None` is the effort the CLI uses by itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    pub score: String,
    pub cost: String,
    pub left: String,
    #[serde(rename = "rec", skip_serializing_if = "std::ops::Not::not")]
    pub recommended: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub ask: bool,
}

#[derive(Clone, Debug)]
pub struct Menu {
    pub scope: Scope,
    pub kind: Kind,
    pub rows: Vec<Row>,
    /// Whether any eligible row has a score in the category.
    tested: bool,
    no_model: Vec<String>,
}

/// `text` as one word of a POSIX shell command.
fn shell_word(text: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_./:#@".contains(c);
    if !text.is_empty() && text.chars().all(plain) {
        text.to_owned()
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

/// The `roomia call` command that starts this model for the call a menu answers. A task that
/// does not fit one line is left as `"TASK"`.
fn call_line(scope: &Scope, agent: &str, model: &str, effort: Option<&str>) -> String {
    let task = if scope.task.chars().count() <= 80 && !scope.task.contains(['\n', '\r']) {
        shell_word(&scope.task)
    } else {
        "\"TASK\"".to_owned()
    };
    let mut line = format!(
        "roomia call {} {task} --model {}",
        shell_word(agent),
        shell_word(model)
    );
    let mut flag = |flag: &str, value: &str| {
        line.push_str(&format!(" {flag} {}", shell_word(value)));
    };
    if let Some(effort) = effort {
        flag("--effort", effort);
    }
    if let Some(estimate) = scope.estimate {
        flag("--estimate", &estimate.to_string());
    }
    if let Some(role) = &scope.role {
        flag("--role", role);
    }
    if let Some(access) = &scope.access {
        for path in access.edit.iter().chain(&access.shared) {
            flag("--edit", path);
        }
        for path in &access.moved {
            flag("--move", path);
        }
        for path in &access.read {
            flag("--read", path);
        }
    }
    line
}

/// Points as the menu prints them: one decimal under ten, none above.
pub(crate) fn points(points: f64) -> String {
    if points > 0.0 && points < 0.1 {
        "<0.1%".to_owned()
    } else if points < 10.0 {
        let text = format!("{points:.1}");
        format!("{}%", text.strip_suffix(".0").unwrap_or(&text))
    } else {
        format!("{points:.0}%")
    }
}

fn cost_text(outlook: &Outlook) -> String {
    match (outlook.cost, &outlook.window) {
        (Cost::Free, _) => "free".to_owned(),
        (Cost::Points { predicted, .. }, Some(window)) => {
            format!("{} of {window}", points(predicted))
        }
        (Cost::Points { predicted, .. }, None) => points(predicted),
        (Cost::Unknown, _) => "unknown".to_owned(),
    }
}

fn left_text(outlook: &Outlook, now: DateTime<Utc>) -> Option<String> {
    let reset = outlook
        .resets_at
        .map(|reset| posture::reset_time(reset, now));
    let (left, window) = outlook.left.as_ref()?;
    let left = format!("{left:.0}% of {window}");
    Some(match reset {
        Some(reset) => format!("{left}, resets {reset}"),
        None => left,
    })
}

/// Rank eligible rated models before unrated ones. Within each group, prefer free
/// models, then the smallest predicted share of remaining quota. Unknown costs
/// come last. Break ties by headroom and name so a menu has a stable order.
pub fn build(scope: Scope, kind: Kind, inputs: &Inputs, now: DateTime<Utc>) -> Menu {
    let mut eligible = Vec::new();
    for offer in &inputs.offers {
        if offer.outlook.exhausted {
            continue;
        }
        let share = match offer.outlook.cost {
            Cost::Free => -1.0,
            Cost::Points {
                predicted,
                remaining,
            } if predicted <= remaining && remaining > 0.0 => predicted / remaining,
            Cost::Points { .. } => continue,
            Cost::Unknown => f64::INFINITY,
        };
        // Level still describes duration for routing. A category score uses all
        // measured levels, just like the category column of roomia scores.
        let note = scores::note(
            &inputs.observations,
            &inputs.edition,
            &offer.config,
            kind.category,
            None,
            None,
        );
        if note
            .percent
            .is_some_and(|p| p < f64::from(kind.score) * 10.0)
        {
            continue;
        }
        let left = offer.outlook.left.as_ref().map_or(-1.0, |(left, _)| *left);
        eligible.push((offer, note.percent, share, left));
    }
    eligible.sort_by(|(a, an, ac, al), (b, bn, bc, bl)| {
        bn.is_some()
            .cmp(&an.is_some())
            .then_with(|| ac.total_cmp(bc))
            .then_with(|| bl.total_cmp(al))
            .then_with(|| a.agent.cmp(&b.agent))
            .then_with(|| a.config.cmp(&b.config))
    });
    let tested = eligible
        .first()
        .is_some_and(|(_, percent, _, _)| percent.is_some());
    let rows = eligible
        .into_iter()
        .enumerate()
        .map(|(index, (offer, percent, _, _))| {
            let config = &offer.config;
            let provider = match config.service.as_str() {
                "opencode" => {
                    roomia_core::quota::model_provider(&config.model).unwrap_or("opencode")
                }
                "codex" => "openai",
                "claude" => "anthropic",
                "agy" => "google",
                "copilot" => "github",
                service => service,
            };
            Row {
                number: index + 1,
                agent: offer.agent.clone(),
                model: config.model.clone(),
                provider: provider.to_owned(),
                cli: config.service.clone(),
                effort: config.effort.clone(),
                score: percent
                    .map_or_else(|| "unrated".to_owned(), |p| format!("{:.1}/10", p / 10.0)),
                cost: cost_text(&offer.outlook),
                left: left_text(&offer.outlook, now).unwrap_or_else(|| "unknown".to_owned()),
                recommended: index == 0,
                ask: offer.ask,
            }
        })
        .collect();
    Menu {
        scope,
        kind,
        rows,
        tested,
        no_model: inputs.no_model.clone(),
    }
}

impl Menu {
    /// Whether the row still stands in this newer menu: listed, and its account has quota.
    pub fn still_offers(&self, picked: &Row) -> bool {
        self.rows.iter().any(|row| {
            row.agent == picked.agent && row.model == picked.model && row.effort == picked.effort
        })
    }

    /// The reply for one page. `mcp` tells the reader how to pick in the words of `call_agent`,
    /// else in those of `roomia call`. `why` says what became of an earlier menu.
    pub fn reply(&self, id: &str, page: usize, why: Option<&str>, mcp: bool) -> Value {
        let pages = self.rows.len().div_ceil(PAGE).max(1);
        let page = page.clamp(1, pages);
        let first = (page - 1) * PAGE;
        let shown = &self.rows[first..(first + PAGE).min(self.rows.len())];
        let hidden = self.rows.len() - shown.len();
        let mut more = Vec::new();
        if hidden > 0 {
            let other = if page < pages { page + 1 } else { 1 };
            let flag = if mcp { "menu_page" } else { "--menu-page" };
            let rows = if hidden == 1 { "row" } else { "rows" };
            more.push(format!("{hidden} more {rows}: {flag} {other}"));
        }
        if !self.no_model.is_empty() {
            more.push(format!(
                "{} takes no model: name it to call it",
                self.no_model.join(", ")
            ));
        }
        let mut commands = Vec::new();
        if !mcp {
            commands.extend(
                shown.iter().map(|row| {
                    call_line(&self.scope, &row.agent, &row.model, row.effort.as_deref())
                }),
            );
            if !commands.is_empty() && self.scope.access.is_none() {
                more.push(
                    "a junior or senior call also needs --edit, --move or --read PATH".to_owned(),
                );
            }
        }
        let mut next = if shown.is_empty() {
            "nobody to call for this score and quota".to_owned()
        } else if mcp {
            format!("same task with menu \"{id}\" and pick N, or name agent, model and effort")
        } else {
            "run one of the commands above".to_owned()
        };
        if shown.iter().any(|row| row.ask) {
            next.push_str("; ask rows need user approval");
        }
        if self.kind.guessed && mcp {
            next.push_str("; pass category and level to change the guess");
        }

        let level = u8::from(self.kind.level);
        let category = self.kind.category.name();
        let mut reply = json!({
            "menu": id,
            "category": category,
            "level": level,
            "score": self.kind.score,
            "guessed": self.kind.guessed,
            "rows": shown,
            "next": next,
        });
        if !more.is_empty() {
            reply["more"] = more.join(". ").into();
        }
        if !commands.is_empty() {
            reply["commands"] = commands.into();
        }
        if !self.tested && !self.rows.is_empty() {
            reply["note"] = format!("no rated choices for {category}").into();
        }
        if let Some(why) = why {
            reply["why"] = why.into();
        }
        reply
    }
}

/// Whether the reply of a call is a menu, so no job was started.
pub fn is_menu(reply: &Value) -> bool {
    reply.get("menu").is_some()
}

/// The reply as `roomia call` prints it.
pub fn table(reply: &Value) -> String {
    let text = |value: &Value| match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    };
    let mut lines = Vec::new();
    lines.extend(reply["why"].as_str().map(str::to_owned));
    let guessed = if reply["guessed"] == true {
        " (guessed; pass category and level to change)"
    } else {
        ""
    };
    lines.push(format!(
        "category {}, level {}{guessed}, minimum {}/10",
        text(&reply["category"]),
        text(&reply["level"]),
        text(&reply["score"])
    ));
    lines.extend(reply["note"].as_str().map(str::to_owned));

    let header = [
        "#", "account", "provider", "CLI", "model", "effort", "score", "cost", "left",
    ];
    let mut cells = vec![header.map(str::to_owned).to_vec()];
    for row in reply["rows"].as_array().into_iter().flatten() {
        let mut line: Vec<String> = [
            "n", "agent", "provider", "cli", "model", "effort", "score", "cost", "left",
        ]
        .iter()
        .map(|key| text(&row[*key]))
        .collect();
        if line[5].is_empty() {
            line[5] = "default".to_owned();
        }
        let mut marks = Vec::new();
        if row["rec"] == true {
            marks.push("(recommended)");
        }
        if row["ask"] == true {
            marks.push("needs user approval");
        } else {
            marks.push("direct");
        }
        line.push(marks.join(" "));
        cells.push(line);
    }
    if cells.len() > 1 {
        lines.extend(aligned(&cells));
    }
    for command in reply["commands"].as_array().into_iter().flatten() {
        lines.push(format!("  {}", text(command)));
    }
    lines.extend(reply["more"].as_str().map(str::to_owned));
    lines.push(text(&reply["next"]));
    lines.join("\n")
}

/// The rows as lines, their columns lined up.
pub fn aligned(cells: &[Vec<String>]) -> Vec<String> {
    let columns = cells.iter().map(Vec::len).max().unwrap_or_default();
    let width = |column: usize| {
        cells
            .iter()
            .filter_map(|line| line.get(column))
            .map(|cell| cell.chars().count())
            .max()
            .unwrap_or_default()
    };
    let widths: Vec<usize> = (0..columns).map(width).collect();
    cells
        .iter()
        .map(|line| {
            let padded: Vec<String> = line
                .iter()
                .zip(&widths)
                .map(|(cell, &width)| format!("{cell:<width$}"))
                .collect();
            padded.join("  ").trim_end().to_owned()
        })
        .collect()
}

struct Kept {
    id: String,
    at: DateTime<Utc>,
    menu: Menu,
}

/// The menus this process gave out in the last [`LIFETIME`].
#[derive(Default)]
pub struct Menus(Vec<Kept>);

impl Menus {
    fn expire(&mut self, now: DateTime<Utc>) {
        self.0.retain(|kept| now - kept.at < LIFETIME);
    }

    /// Keep `menu` and give it an id. The clock is in the id, so one from before a restart does
    /// not name a menu of this process.
    pub fn keep(&mut self, menu: Menu, now: DateTime<Utc>) -> String {
        self.expire(now);
        let mut seed = now.timestamp_millis() & 0xfff_ffff;
        while self.get(&format!("{seed:07x}"), now).is_some() {
            seed += 1;
        }
        let id = format!("{seed:07x}");
        self.0.push(Kept {
            id: id.clone(),
            at: now,
            menu,
        });
        id
    }

    fn get(&self, id: &str, now: DateTime<Utc>) -> Option<&Menu> {
        self.0
            .iter()
            .find(|kept| kept.id == id && now - kept.at < LIFETIME)
            .map(|kept| &kept.menu)
    }
}

/// Run `act` on the menus of this process.
pub fn with_menus<T>(act: impl FnOnce(&mut Menus) -> T) -> T {
    act(&mut MENUS.lock().unwrap_or_else(PoisonError::into_inner))
}

/// What a leader's call without a model does.
#[derive(Debug)]
pub enum Step {
    /// Build a menu. `why` is set when the call named one that cannot be used.
    New { why: Option<String> },
    /// Show another page of a kept menu.
    Page { id: String, menu: Menu },
    /// Start the call with this row.
    Start {
        kind: Kind,
        row: Row,
        estimate: Option<f64>,
    },
}

/// Decide the step of a call to `agent` (`auto` when it names none).
pub fn step(
    ask: &Ask,
    scope: &Scope,
    agent: &str,
    menus: &Menus,
    now: DateTime<Utc>,
) -> Result<Step> {
    let Some(id) = &ask.menu else {
        ensure!(
            ask.pick.is_none(),
            "pick needs menu, the id of the menu the row is in"
        );
        return Ok(Step::New { why: None });
    };
    let Some(menu) = menus.get(id, now) else {
        return Ok(Step::New {
            why: Some(format!(
                "menu {id} is unknown or older than {} minutes; this is a new one",
                LIFETIME.num_minutes()
            )),
        });
    };
    let changed: Vec<&str> = [
        ("task", scope.task != menu.scope.task),
        ("role", scope.role != menu.scope.role),
        ("access", scope.access != menu.scope.access),
        (
            "estimate",
            scope.estimate.is_some() && scope.estimate != menu.scope.estimate,
        ),
        (
            "category",
            ask.category
                .is_some_and(|category| category != menu.kind.category),
        ),
        (
            "level",
            ask.level.is_some_and(|level| level != menu.kind.level),
        ),
        (
            "score",
            ask.score.is_some_and(|score| score != menu.kind.score),
        ),
    ]
    .into_iter()
    .filter_map(|(name, changed)| changed.then_some(name))
    .collect();
    if !changed.is_empty() {
        return Ok(Step::New {
            why: Some(format!(
                "menu {id} was for another {}; this is a new one",
                changed.join(" and ")
            )),
        });
    }
    let Some(pick) = ask.pick else {
        return Ok(Step::Page {
            id: id.clone(),
            menu: menu.clone(),
        });
    };
    let row = menu.rows.iter().find(|row| row.number == pick);
    let Some(row) = row else {
        anyhow::bail!("menu {id} has {} rows, so no row {pick}", menu.rows.len());
    };
    ensure!(
        agent == "auto" || agent == row.agent,
        "row {pick} of menu {id} is {}, not {agent}; drop agent or pick another row",
        row.agent
    );
    Ok(Step::Start {
        kind: menu.kind,
        row: row.clone(),
        estimate: menu.scope.estimate,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use roomia_core::{
        scores::{Family, Panel, Source as RunSource, Status, VERSION},
        settings::AccountPermissions,
    };

    fn now() -> DateTime<Utc> {
        "2026-12-28T10:00:00Z".parse().unwrap()
    }

    fn scope(task: &str) -> Scope {
        Scope {
            task: task.to_owned(),
            role: None,
            access: None,
            estimate: None,
        }
    }

    fn kind(category: Category, level: Level) -> Kind {
        Kind {
            category,
            level,
            score: 0,
            guessed: false,
        }
    }

    const BUILD_TWO: Kind = Kind {
        category: Category::Build,
        level: Level::Two,
        score: 0,
        guessed: true,
    };

    fn offer(agent: &str, model: &str, predicted: f64, left: f64) -> Offer {
        Offer {
            agent: agent.to_owned(),
            config: Configuration {
                service: "claude".to_owned(),
                model: model.to_owned(),
                effort: Some("medium".to_owned()),
                cli: "2.1.0".to_owned(),
            },
            ask: false,
            outlook: Outlook {
                cost: Cost::Points {
                    predicted,
                    remaining: left,
                },
                window: Some("week".to_owned()),
                left: Some((left, "week".to_owned())),
                resets_at: Some(now() + TimeDelta::days(3)),
                exhausted: left <= 0.0,
            },
        }
    }

    fn runs(model: &str, effort: Option<&str>, usable: u32, n: u32) -> Vec<Observation> {
        (0..n)
            .map(|index| Observation {
                v: VERSION,
                edition: "2026.1".to_owned(),
                panel: Panel::Public,
                batch: "b1".to_owned(),
                problem: format!("p{index}"),
                cluster: format!("c{index}"),
                family: Family::Code,
                level: Level::Two,
                config: Configuration {
                    service: "claude".to_owned(),
                    model: model.to_owned(),
                    effort: effort.map(str::to_owned),
                    cli: "2.1.0".to_owned(),
                },
                answered_by: None,
                repeat: 0,
                status: Status::Finished,
                usable: Some(index < usable),
                coverage: None,
                false_done: 0,
                seconds: 60.0,
                source: RunSource::Local,
                at: now(),
                evidence_sha256: None,
            })
            .collect()
    }

    fn inputs(offers: Vec<Offer>, observations: Vec<Observation>) -> Inputs {
        Inputs {
            offers,
            observations,
            edition: "2026.1".to_owned(),
            ..Inputs::default()
        }
    }

    #[test]
    fn the_words_of_a_task_give_its_kind() {
        for (task, category, level) in [
            ("Add a --json flag to export", Category::Build, Level::Two),
            ("Make the parser faster", Category::Build, Level::Two),
            ("Fix the typo in the banner", Category::Build, Level::One),
            (
                "Review the merge queue and report bugs",
                Category::Analyze,
                Level::Two,
            ),
            ("Why does the build stall?", Category::Analyze, Level::Two),
            ("Update the user guide", Category::Document, Level::Two),
            (
                "Plan the migration of the store",
                Category::Plan,
                Level::Three,
            ),
            ("hold-agent", Category::Build, Level::Two),
        ] {
            assert_eq!(guess(task), (category, level), "{task}");
        }
    }

    #[test]
    fn a_kind_the_call_names_is_not_guessed() {
        let mut ask = Ask {
            category: Some(Category::Plan),
            ..Ask::default()
        };
        let half = ask.kind("Fix the typo");
        assert_eq!(
            (half.category, half.level, half.guessed),
            (Category::Plan, Level::One, true)
        );
        ask.level = Some(Level::Three);
        assert_eq!(ask.kind("Fix the typo"), kind(Category::Plan, Level::Three));
    }

    #[test]
    fn marks_and_tests_choose_the_rows_and_blocked_ones_never_show() {
        let mut settings = Settings::default();
        let mark = |entries: &[(&str, ModelPermission)]| {
            entries
                .iter()
                .map(|(name, mark)| ((*name).to_owned(), *mark))
                .collect::<BTreeMap<_, _>>()
        };
        settings.model_permissions.insert(
            "claude".to_owned(),
            AccountPermissions {
                models: mark(&[
                    ("claude-haiku-5-5", ModelPermission::Blocked),
                    ("listed", ModelPermission::Ask),
                    ("gone", ModelPermission::Direct),
                ]),
                efforts: mark(&[
                    ("medium", ModelPermission::Direct),
                    ("ultra", ModelPermission::Direct),
                    ("max", ModelPermission::Blocked),
                ]),
            },
        );
        let mut tests = runs("tested", Some("high"), 1, 1);
        tests.extend(runs("tested", Some("max"), 1, 1));
        tests.extend(runs("claude-haiku-5-5", Some("medium"), 1, 1));
        let found = configurations(
            &settings,
            "claude",
            "claude",
            &tests,
            &BTreeSet::from(["other".to_owned()]),
            |model| model != "gone",
            |_| Effort::ALL.to_vec(),
        );
        let medium = Some(Effort::Medium);
        assert_eq!(found.len(), 4, "{found:?}");
        assert!(found.contains(&("claude-sonnet-5-6".to_owned(), medium, false)));
        assert!(found.contains(&("listed".to_owned(), medium, true)));
        assert!(found.contains(&("tested".to_owned(), Some(Effort::High), true)));

        assert!(found.contains(&("other".to_owned(), medium, true)));
    }

    #[test]
    fn without_a_direct_effort_the_cli_chooses() {
        let found = configurations(
            &Settings::default(),
            "claude",
            "claude",
            &[],
            &BTreeSet::new(),
            |_| true,
            |_| Effort::ALL.to_vec(),
        );
        assert!(!found.is_empty());
        assert!(found.iter().all(|(_, level, ask)| level.is_none() && !ask));
    }

    #[test]
    fn unrated_models_compete_on_price_then_share_of_quota_left() {
        let mut offers = vec![
            offer("claude", "a", 2.0, 50.0),
            offer("claude2", "a", 1.0, 10.0),
            offer("claude3", "a", 1.0, 20.0),
        ];
        offers[2].outlook.cost = Cost::Free;
        let menu = build(scope("t"), BUILD_TWO, &inputs(offers, Vec::new()), now());
        assert_eq!(
            menu.rows
                .iter()
                .map(|r| r.agent.as_str())
                .collect::<Vec<_>>(),
            ["claude3", "claude", "claude2"]
        );
        assert!(menu.rows.iter().all(|row| row.score == "unrated"));
        let reply = menu.reply("m1", 1, None, true);
        assert_eq!(reply["rows"][0]["rec"], true);
        assert_eq!(reply["rows"][0]["provider"], "anthropic");
        assert_eq!(reply["rows"][0]["cli"], "claude");
        assert_eq!(table(&reply).matches("(recommended)").count(), 1);
    }

    #[test]
    fn score_is_inclusive_and_unrated_models_do_not_displace_qualified_ones() {
        let mut offers = vec![
            offer("claude", "a", 1.0, 50.0),
            offer("claude", "b", 2.0, 50.0),
            offer("claude2", "b", 1.0, 0.0),
            offer("claude3", "b", 2.0, 1.0),
            offer("claude", "c", 1.0, 50.0),
        ];
        offers[4].outlook.cost = Cost::Free;
        let mut tests = runs("a", Some("medium"), 7, 10);
        // A score below the minimum still counts when the task size differs.
        for run in &mut tests {
            run.level = Level::One;
        }
        tests.extend(runs("b", Some("medium"), 8, 10));
        let kind = Kind {
            score: 8,
            ..BUILD_TWO
        };
        let menu = build(scope("t"), kind, &inputs(offers, tests), now());
        assert_eq!(menu.rows.len(), 2);
        assert_eq!(menu.rows[0].model, "b");
        assert_eq!(menu.rows[0].score, "8.0/10");
        assert!(menu.rows[0].recommended);
        assert_eq!(menu.rows[1].score, "unrated");
        assert!(!menu.rows[1].recommended);
    }

    #[test]
    fn a_page_says_how_many_rows_it_hides_and_stays_short() {
        let mut offers: Vec<_> = (0..12)
            .map(|index| offer("claude2", &format!("claude-sonnet-5-{index}"), 1.5, 62.0))
            .collect();
        offers[0].ask = true;
        let inputs = inputs(offers, Vec::new());
        let menu = build(scope("t"), BUILD_TWO, &inputs, now());
        let first = menu.reply("1a2b3c4", 1, None, true);
        assert_eq!(first["rows"].as_array().unwrap().len(), 5);
        assert_eq!(first["more"], "7 more rows: menu_page 2");
        let text = first.to_string();
        assert!(text.chars().count() < 1500, "{} {text}", text.len());
        assert!(!text.contains("null"), "{text}");

        let last = menu.reply("1a2b3c4", 3, None, true);
        let numbers: Vec<_> = last["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["n"].as_u64().unwrap())
            .collect();
        assert_eq!(numbers, [11, 12]);
        let more = last["more"].as_str().unwrap();
        assert!(more.starts_with("10 more rows: menu_page 1"), "{more}");
        // A page past the end is the last one.
        assert_eq!(menu.reply("1a2b3c4", 9, None, true), last);
    }

    fn pick(menu: &str, pick: usize) -> Ask {
        Ask {
            menu: Some(menu.to_owned()),
            pick: Some(pick),
            ..Ask::default()
        }
    }

    fn why(step: Step) -> String {
        match step {
            Step::New { why } => why.expect("a reason"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_pick_takes_the_row_of_its_menu_for_ten_minutes() -> Result<()> {
        let offers = vec![
            offer("claude", "a", 1.0, 50.0),
            offer("claude2", "b", 2.0, 50.0),
        ];
        let mut request = scope("t");
        request.estimate = Some(25.0);
        let menu = build(request, BUILD_TWO, &inputs(offers, Vec::new()), now());
        assert!(table(&menu.reply("m", 1, None, false)).contains("--estimate 25"));
        let mut menus = Menus::default();
        let id = menus.keep(menu.clone(), now());
        assert_ne!(menus.keep(menu, now()), id);

        let later = now() + TimeDelta::minutes(9);
        let started = step(&pick(&id, 2), &scope("t"), "auto", &menus, later)?;
        assert!(
            matches!(&started, Step::Start { row, estimate, .. } if row.agent == "claude2" && row.model == "b" && *estimate == Some(25.0)),
            "{started:?}"
        );
        assert!(step(&pick(&id, 3), &scope("t"), "auto", &menus, later).is_err());
        assert!(step(&pick(&id, 2), &scope("t"), "claude", &menus, later).is_err());

        let other = step(&pick(&id, 2), &scope("other"), "auto", &menus, later)?;
        assert!(why(other).contains("another task"));
        let level = Ask {
            level: Some(Level::Three),
            ..pick(&id, 2)
        };
        assert!(why(step(&level, &scope("t"), "auto", &menus, later)?).contains("another level"));
        let score = Ask {
            score: Some(8),
            ..pick(&id, 2)
        };
        assert!(why(step(&score, &scope("t"), "auto", &menus, later)?).contains("another score"));
        let role = Scope {
            role: Some("senior".to_owned()),
            ..scope("t")
        };
        assert!(why(step(&pick(&id, 2), &role, "auto", &menus, later)?).contains("another role"));

        let page = Ask {
            menu: Some(id.clone()),
            page: Some(2),
            ..Ask::default()
        };
        let shown = step(&page, &scope("t"), "auto", &menus, later)?;
        assert!(matches!(shown, Step::Page { .. }));

        let expired = now() + LIFETIME;
        for (id, at) in [(id.as_str(), expired), ("nope", later)] {
            let step = step(&pick(id, 2), &scope("t"), "auto", &menus, at)?;
            assert!(why(step).contains("unknown or older than 10 minutes"));
        }
        let loose = Ask {
            pick: Some(1),
            ..Ask::default()
        };
        assert!(step(&loose, &scope("t"), "auto", &menus, later).is_err());
        Ok(())
    }

    #[test]
    fn a_row_without_quota_no_longer_stands() {
        let built = |left: f64| {
            let offers = vec![offer("claude", "a", 1.0, left)];
            build(scope("t"), BUILD_TWO, &inputs(offers, Vec::new()), now())
        };
        let picked = built(50.0).rows[0].clone();
        assert!(built(20.0).still_offers(&picked));
        assert!(!built(0.0).still_offers(&picked));
        let empty = build(scope("t"), BUILD_TWO, &Inputs::default(), now());
        assert!(!empty.still_offers(&picked));
    }

    #[test]
    fn an_empty_menu_offers_no_command() {
        let menu = build(scope("t"), BUILD_TWO, &Inputs::default(), now());
        for mcp in [false, true] {
            let reply = menu.reply("m1", 1, None, mcp);
            assert!(reply["next"].as_str().unwrap().contains("nobody to call"));
            assert!(reply.get("commands").is_none());
        }
    }
}
