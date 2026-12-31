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
    scores::{
        self, Candidate, Category, Configuration, Cost, DEFAULT_FAILURE_COST, Level, Observation,
    },
    settings::{ModelPermission, Settings, SettingsFile},
    view::Mode,
};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{calls::refuse_model_above_plan, choices::Choices};

/// How long a menu can be picked from.
const LIFETIME: TimeDelta = TimeDelta::minutes(10);
const PAGE: usize = 5;
/// More agents than this with unmarked models are counted together.
const NAMED_AGENTS: usize = 3;

static MENUS: Mutex<Menus> = Mutex::new(Menus(Vec::new()));

/// What a leader's call says about the menu. Only `call_agent` of a leader and `roomia call` set
/// it, so roomia's own calls never get a menu.
#[derive(Clone, Debug, Default)]
pub struct Ask {
    pub category: Option<Category>,
    pub level: Option<Level>,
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
    /// Not marked direct, so the call needs a `model_reason`.
    pub ask: bool,
    pub outlook: Outlook,
}

/// What a menu is built from.
#[derive(Clone, Debug, Default)]
pub struct Inputs {
    pub offers: Vec<Offer>,
    /// Per agent, how many of its models have no mark and no test results.
    pub unmarked: Vec<(String, usize)>,
    /// Per agent, those of them a call can name: `roomia call` lists each with its command.
    pub others: Vec<(String, Vec<String>)>,
    /// Agents that take no model, so they have no row.
    pub no_model: Vec<String>,
    pub observations: Vec<Observation>,
    pub edition: String,
}

/// The models and efforts of `account` that get a row, with whether each needs a reason: the
/// models marked direct, those marked ask in the settings, and the tested configurations of its
/// `service`. A blocked model or effort never gets one. `None` is the effort the CLI uses itself.
fn configurations(
    settings: &Settings,
    account: &str,
    service: &str,
    observations: &[Observation],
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
    let asked = settings
        .model_permissions
        .get(account)
        .into_iter()
        .flat_map(|marks| &marks.models)
        .filter(|(_, mark)| **mark == ModelPermission::Ask)
        .map(|(model, _)| model.clone());
    for model in direct_models(settings, account).into_iter().chain(asked) {
        let direct: Vec<Effort> = efforts(&model)
            .into_iter()
            .filter(|effort| {
                settings.effort_mark(account, effort.name()) == ModelPermission::Direct
            })
            .collect();
        if direct.is_empty() {
            add(&model, None);
        }
        for effort in direct {
            add(&model, Some(effort));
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

/// The `known` models that have no mark and no row.
fn unmarked_models<'a>(
    settings: &Settings,
    account: &str,
    known: &'a BTreeSet<String>,
    found: &[(String, Option<Effort>, bool)],
) -> Vec<&'a String> {
    let marks = settings.model_permissions.get(account);
    known
        .iter()
        .filter(|model| {
            !marks.is_some_and(|marks| marks.models.contains_key(*model))
                && settings.model_mark(account, model) == ModelPermission::Ask
                && !found.iter().any(|(listed, _, _)| listed == *model)
        })
        .collect()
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
}

/// Read what the menu needs for `accounts`, each with the highest effort its role may use. Quota
/// comes from the cached readings: a refresh may run a provider's CLI.
pub fn gather(source: &Source, accounts: &[(Instance, Effort)], no_model: Vec<String>) -> Inputs {
    let Source {
        room,
        routing,
        settings,
        file,
        allow_unknown_model,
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
        let found = configurations(
            settings,
            account,
            service,
            &observations,
            |model| {
                choices
                    .model_warning(agent, Some(model), allow_unknown_model)
                    .is_ok()
                    && refuse_model_above_plan(file, instance, Some(model)).is_ok()
            },
            |model| choices.efforts(Some(model), *max_effort),
        );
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
        let unmarked = unmarked_models(settings, account, &known, &found);
        if !unmarked.is_empty() {
            inputs.unmarked.push((agent.to_owned(), unmarked.len()));
            let callable = unmarked
                .into_iter()
                .filter(|model| refuse_model_above_plan(file, instance, Some(model)).is_ok())
                .cloned()
                .collect();
            inputs.others.push((agent.to_owned(), callable));
        }
        let mut quotas: BTreeMap<String, Quota> = BTreeMap::new();
        for (model, effort, ask) in found {
            let quota = quotas.entry(model.clone()).or_insert_with(|| {
                instance
                    .quota_for_call(room.path(), routing, &budgets, Mode::ReadOnly, Some(&model))
                    .for_model(Some(&model))
            });
            let mut config = Config {
                model: Some(model.clone()),
                effort,
                ..Config::default()
            };
            instance.configure(&mut config);
            let free = posture::is_free(service, quota.plan.as_deref(), Some(&model));
            let outlook = history.forecast(service, &config).outlook(quota, free, now);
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
    /// `None` is the effort the CLI uses by itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    pub note: String,
    pub cost: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub left: Option<String>,
    #[serde(rename = "rec", skip_serializing_if = "std::ops::Not::not")]
    pub recommended: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub ask: bool,
    #[serde(skip)]
    pub exhausted: bool,
}

#[derive(Clone, Debug)]
pub struct Menu {
    pub scope: Scope,
    pub kind: Kind,
    pub rows: Vec<Row>,
    /// Whether any row has test results for the kind of task.
    tested: bool,
    /// What has no row, and why.
    unlisted: Vec<String>,
    /// [`Inputs::others`].
    others: Vec<(String, Vec<String>)>,
}

/// Most unmarked models of one agent that `roomia call` lists.
const MAX_COMMANDS: usize = 20;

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
fn call_line(
    scope: &Scope,
    agent: &str,
    model: &str,
    effort: Option<&str>,
    reason: bool,
) -> String {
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
    if reason {
        line.push_str(" --model-reason \"WHY\"");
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
    if outlook.exhausted {
        return Some(match reset {
            Some(reset) => format!("out of quota until {reset}"),
            None => "out of quota".to_owned(),
        });
    }
    let (left, window) = outlook.left.as_ref()?;
    let left = format!("{left:.0}% of {window}");
    Some(match reset {
        Some(reset) => format!("{left}, resets {reset}"),
        None => left,
    })
}

fn note_text(inputs: &Inputs, config: &Configuration, kind: Kind) -> String {
    scores::note(
        &inputs.observations,
        &inputs.edition,
        config,
        kind.category,
        Some(kind.level),
        None,
    )
    .words()
}

/// What the menu says about the models and agents that have no row.
fn unlisted(inputs: &Inputs) -> Vec<String> {
    let mut lines = Vec::new();
    match inputs.unmarked.as_slice() {
        [] => {}
        [(agent, 1)] => lines.push(format!(
            "1 more model of {agent} needs a reason; see agent_manual {agent}"
        )),
        [(agent, count)] => lines.push(format!(
            "{count} more models of {agent} need a reason; see agent_manual {agent}"
        )),
        agents if agents.len() <= NAMED_AGENTS => {
            let counts: Vec<String> = agents
                .iter()
                .map(|(agent, count)| format!("{count} of {agent}"))
                .collect();
            lines.push(format!(
                "more models need a reason: {}; see agent_manual",
                counts.join(", ")
            ));
        }
        agents => {
            let total: usize = agents.iter().map(|(_, count)| count).sum();
            lines.push(format!(
                "{total} more models of {} agents need a reason; see agent_manual",
                agents.len()
            ));
        }
    }
    if !inputs.no_model.is_empty() {
        lines.push(format!(
            "{} takes no model: name it to call it",
            inputs.no_model.join(", ")
        ));
    }
    lines
}

/// The rows for a kind of task: the recommended one first, then by expected spend, and those out
/// of quota last.
pub fn build(scope: Scope, kind: Kind, inputs: &Inputs, now: DateTime<Utc>) -> Menu {
    let candidates: Vec<Candidate> = inputs
        .offers
        .iter()
        .map(|offer| Candidate {
            config: offer.config.clone(),
            account: offer.agent.clone(),
            cost: offer.outlook.cost,
            exhausted: offer.outlook.exhausted,
        })
        .collect();
    let ranked = scores::recommend(
        &inputs.observations,
        &inputs.edition,
        kind.category,
        kind.level,
        &candidates,
        DEFAULT_FAILURE_COST,
    );
    let tested = ranked.rows.iter().any(|row| row.tested);
    let recommended = tested && ranked.winner().is_some();
    let mut rows: Vec<Row> = Vec::new();
    for place in &ranked.rows {
        let Some(offer) = inputs
            .offers
            .iter()
            .find(|offer| offer.agent == place.account && offer.config == place.config)
        else {
            continue;
        };
        rows.push(Row {
            number: rows.len() + 1,
            agent: offer.agent.clone(),
            model: offer.config.model.clone(),
            effort: offer.config.effort.clone(),
            note: note_text(inputs, &offer.config, kind),
            cost: cost_text(&offer.outlook),
            left: left_text(&offer.outlook, now),
            recommended: recommended && rows.is_empty(),
            ask: offer.ask,
            exhausted: place.exhausted,
        });
    }
    Menu {
        scope,
        kind,
        rows,
        tested,
        unlisted: unlisted(inputs),
        others: inputs.others.clone(),
    }
}

impl Menu {
    /// Whether the row still stands in this newer menu: listed, and its account has quota.
    pub fn still_offers(&self, picked: &Row) -> bool {
        self.rows.iter().any(|row| {
            !row.exhausted
                && row.agent == picked.agent
                && row.model == picked.model
                && row.effort == picked.effort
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
        // `agent_manual` is an MCP tool: the command line lists those models with `roomia agents --manual`.
        for line in &self.unlisted {
            if mcp {
                more.push(line.clone());
            } else if let Some(agent) = line.strip_prefix("1 more model of ").and_then(|s| s.strip_suffix(" needs a reason; see agent_manual")) {
                more.push(format!("1 more model of {agent} needs a reason; run `roomia agents --manual {agent}`"));
            } else if let Some(agent) = line.strip_prefix("more models need a reason: ").and_then(|s| s.strip_suffix("; see agent_manual")) {
                more.push(format!("more models need a reason: {agent}; run `roomia agents --manual AGENT`"));
            } else if let Some(rest) = line.strip_prefix("more models of ").and_then(|s| s.strip_suffix(" agents need a reason; see agent_manual")) {
                more.push(format!("{rest} agents need a reason; run `roomia agents --manual AGENT`"));
            } else if line.contains("agent_manual") {
                // Fallback: replace agent_manual with the CLI command
                more.push(line.replace("agent_manual", "`roomia agents --manual AGENT`"));
            } else {
                more.push(line.clone());
            }
        }

        let mut commands = Vec::new();
        if !mcp {
            commands.extend(shown.iter().map(|row| {
                let effort = row.effort.as_deref();
                call_line(&self.scope, &row.agent, &row.model, effort, row.ask)
            }));
            if page == 1 {
                for (agent, models) in &self.others {
                    commands.extend(
                        models
                            .iter()
                            .take(MAX_COMMANDS)
                            .map(|model| call_line(&self.scope, agent, model, None, true)),
                    );
                    let left = models.len().saturating_sub(MAX_COMMANDS);
                    if left > 0 {
                        more.push(format!(
                            "{left} more models of {agent} are not listed; --model takes any of \
                             them"
                        ));
                    }
                }
            }
            if !commands.is_empty() && self.scope.access.is_none() {
                more.push(
                    "a junior or senior call also needs --edit, --move or --read PATH".to_owned(),
                );
            }
        }

        let ask = shown.iter().any(|row| row.ask);
        let mut next = match (mcp, shown.is_empty()) {
            (true, true) => "name agent, model and effort, with model_reason".to_owned(),
            (true, false) => format!(
                "same task with menu \"{id}\" and pick N, or name agent, model and effort{}",
                if ask {
                    "; an ask row needs model_reason"
                } else {
                    ""
                }
            ),
            (false, true) => {
                // No rows shown - user needs to name agent/model or use roomia agents --manual
                if self.others.is_empty() {
                    "name the agent, --model and --effort, with --model-reason; run `roomia agents --manual AGENT` to list models".to_owned()
                } else {
                    let agents: Vec<String> = self.others.iter().map(|(a, _)| a.clone()).collect();
                    format!(
                        "name the agent, --model and --effort, with --model-reason; available models for {}: run `roomia agents --manual AGENT`",
                        agents.join(", ")
                    )
                }
            }
            (false, false) => "run one of the commands above".to_owned(),
        };
        if self.kind.guessed && mcp {
            next.push_str("; pass category and level to change the guess");
        }

        let level = u8::from(self.kind.level);
        let category = self.kind.category.name();
        let mut reply = json!({
            "menu": id,
            "category": category,
            "level": level,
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
        if !self.tested {
            reply["note"] = format!("no test results yet for {category} level {level}").into();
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
        "category {}, level {}{guessed}",
        text(&reply["category"]),
        text(&reply["level"])
    ));
    lines.extend(reply["note"].as_str().map(str::to_owned));

    let header = ["#", "account", "model", "effort", "note", "cost", "left"];
    let mut cells = vec![header.map(str::to_owned).to_vec()];
    for row in reply["rows"].as_array().into_iter().flatten() {
        let mut line: Vec<String> = ["n", "agent", "model", "effort", "note", "cost", "left"]
            .iter()
            .map(|key| text(&row[*key]))
            .collect();
        if line[3].is_empty() {
            line[3] = "default".to_owned();
        }
        if line[6].is_empty() {
            line[6] = "unknown".to_owned();
        }
        let mut marks = Vec::new();
        if row["rec"] == true {
            marks.push("(recommended)");
        }
        if row["ask"] == true {
            marks.push("needs a reason");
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
    lines.push(format!("To pick: {}", text(&reply["next"])));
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
    Start { kind: Kind, row: Row },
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
            "category",
            ask.category
                .is_some_and(|category| category != menu.kind.category),
        ),
        (
            "level",
            ask.level.is_some_and(|level| level != menu.kind.level),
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
        }
    }

    fn kind(category: Category, level: Level) -> Kind {
        Kind {
            category,
            level,
            guessed: false,
        }
    }

    const BUILD_TWO: Kind = Kind {
        category: Category::Build,
        level: Level::Two,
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
            |model| model != "gone",
            |_| Effort::ALL.to_vec(),
        );
        let medium = Some(Effort::Medium);
        assert_eq!(found.len(), 3, "{found:?}");
        assert!(found.contains(&("claude-sonnet-5-6".to_owned(), medium, false)));
        assert!(found.contains(&("listed".to_owned(), medium, true)));
        assert!(found.contains(&("tested".to_owned(), Some(Effort::High), true)));

        let known = ["claude-haiku-5-5", "listed", "tested", "other", "another"]
            .map(str::to_owned)
            .into();
        assert_eq!(
            unmarked_models(&settings, "claude", &known, &found).len(),
            2
        );
    }

    #[test]
    fn without_a_direct_effort_the_cli_chooses() {
        let found = configurations(
            &Settings::default(),
            "claude",
            "claude",
            &[],
            |_| true,
            |_| Effort::ALL.to_vec(),
        );
        assert!(!found.is_empty());
        assert!(found.iter().all(|(_, level, ask)| level.is_none() && !ask));
    }

    #[test]
    fn nothing_is_recommended_without_test_results() {
        let offers = vec![
            offer("claude", "a", 4.0, 50.0),
            offer("claude2", "a", 1.0, 50.0),
        ];
        let menu = build(scope("t"), BUILD_TWO, &inputs(offers, Vec::new()), now());
        assert_eq!(menu.rows[0].agent, "claude2");
        assert!(menu.rows.iter().all(|row| !row.recommended));
        assert!(menu.rows.iter().all(|row| row.note == "not tested"));
        let reply = menu.reply("m1", 1, None, true);
        assert_eq!(reply["note"], "no test results yet for build level 2");
        assert_eq!(reply["guessed"], true);
        assert!(reply["rows"][0].get("rec").is_none(), "{reply}");
        assert!(!table(&reply).contains("(recommended)"));
        assert!(
            table(&reply).starts_with(
                "category build, level 2 (guessed; pass category and level to change)"
            )
        );
    }

    #[test]
    fn test_results_recommend_the_first_row() {
        let offers = vec![
            offer("claude", "a", 1.0, 50.0),
            offer("claude", "b", 1.0, 50.0),
            offer("claude2", "b", 1.0, 0.0),
        ];
        let mut tests = runs("a", Some("medium"), 2, 9);
        tests.extend(runs("b", Some("medium"), 7, 9));
        let menu = build(scope("t"), BUILD_TWO, &inputs(offers, tests.clone()), now());
        let order: Vec<_> = menu
            .rows
            .iter()
            .map(|row| (row.agent.as_str(), row.model.as_str(), row.recommended))
            .collect();
        assert_eq!(
            order,
            [
                ("claude", "b", true),
                ("claude", "a", false),
                ("claude2", "b", false)
            ]
        );
        assert_eq!(menu.rows[0].note, "78% of 9 ?");
        assert_eq!(menu.rows[0].cost, "1% of week");
        let out = menu.rows[2].left.as_deref().unwrap();
        assert!(out.starts_with("out of quota until "), "{out}");
        let reply = menu.reply("m1", 1, None, false);
        assert!(reply.get("note").is_none());
        assert!(table(&reply).contains("(recommended)"));

        // Results for another level recommend nothing here.
        let offers = vec![offer("claude", "b", 1.0, 50.0)];
        let other = kind(Category::Build, Level::Three);
        let menu = build(scope("t"), other, &inputs(offers, tests), now());
        assert!(!menu.rows[0].recommended);
    }

    #[test]
    fn a_page_says_how_many_rows_it_hides_and_stays_short() {
        let mut offers: Vec<_> = (0..12)
            .map(|index| offer("claude2", &format!("claude-sonnet-5-{index}"), 1.5, 62.0))
            .collect();
        offers[0].ask = true;
        let mut inputs = inputs(offers, Vec::new());
        inputs.unmarked = vec![("opencode".to_owned(), 12)];
        let menu = build(scope("t"), BUILD_TWO, &inputs, now());
        let first = menu.reply("1a2b3c4", 1, None, true);
        assert_eq!(first["rows"].as_array().unwrap().len(), 5);
        assert_eq!(
            first["more"],
            "7 more rows: menu_page 2. 12 more models of opencode need a reason; see agent_manual \
             opencode"
        );
        let text = first.to_string();
        assert!(text.chars().count() < 1200, "{} {text}", text.len());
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

    #[test]
    fn many_agents_with_unmarked_models_share_one_line() {
        let mut inputs = Inputs {
            unmarked: vec![("codex".to_owned(), 3), ("agy".to_owned(), 4)],
            no_model: vec!["local".to_owned()],
            ..Inputs::default()
        };
        assert_eq!(
            unlisted(&inputs),
            [
                "more models need a reason: 3 of codex, 4 of agy; see agent_manual",
                "local takes no model: name it to call it"
            ]
        );
        inputs
            .unmarked
            .extend([("claude".to_owned(), 1), ("opencode".to_owned(), 12)]);
        assert_eq!(
            unlisted(&inputs)[0],
            "20 more models of 4 agents need a reason; see agent_manual"
        );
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
        let menu = build(scope("t"), BUILD_TWO, &inputs(offers, Vec::new()), now());
        let mut menus = Menus::default();
        let id = menus.keep(menu.clone(), now());
        assert_ne!(menus.keep(menu, now()), id);

        let later = now() + TimeDelta::minutes(9);
        let started = step(&pick(&id, 2), &scope("t"), "auto", &menus, later)?;
        assert!(
            matches!(&started, Step::Start { row, .. } if row.agent == "claude2" && row.model == "b"),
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
    fn cli_reply_shows_manual_command_not_mcp_tool() {
        // Build a menu with unmarked models and no rows (so commands is empty)
        let mut inputs = Inputs {
            unmarked: vec![("claude".to_owned(), 3), ("codex".to_owned(), 2)],
            no_model: vec!["local".to_owned()],
            ..Inputs::default()
        };
        let menu = build(scope("t"), BUILD_TWO, &inputs, now());

        // MCP reply should still mention agent_manual
        let mcp_reply = menu.reply("m1", 1, None, true);
        let mcp_more = mcp_reply["more"].as_str().unwrap();
        assert!(mcp_more.contains("agent_manual"), "MCP reply should mention agent_manual: {mcp_more}");

        // CLI reply should mention roomia agents --manual instead
        let cli_reply = menu.reply("m1", 1, None, false);
        let cli_more = cli_reply["more"].as_str().unwrap();
        assert!(!cli_more.contains("agent_manual"), "CLI reply should not mention agent_manual: {cli_more}");
        assert!(cli_more.contains("roomia agents --manual"), "CLI reply should mention roomia agents --manual: {cli_more}");

        // CLI next message should mention roomia agents --manual when commands is empty
        let cli_next = cli_reply["next"].as_str().unwrap();
        assert!(cli_next.contains("roomia agents --manual"), "CLI next should mention roomia agents --manual: {cli_next}");

        // MCP next message should not mention roomia agents --manual
        let mcp_next = mcp_reply["next"].as_str().unwrap();
        assert!(!mcp_next.contains("roomia agents --manual"), "MCP next should not mention roomia agents --manual: {mcp_next}");
    }

    #[test]
    fn cli_reply_with_others_shows_available_agents() {
        // Build a menu with others (unmarked models that can be called)
        let mut inputs = Inputs {
            unmarked: vec![("claude".to_owned(), 3)],
            others: vec![("claude".to_owned(), vec!["model1".to_owned(), "model2".to_owned()])],
            ..Inputs::default()
        };
        let menu = build(scope("t"), BUILD_TWO, &inputs, now());

        // CLI reply should list the agents in others
        let cli_reply = menu.reply("m1", 1, None, false);
        let cli_next = cli_reply["next"].as_str().unwrap();
        assert!(cli_next.contains("claude"), "CLI next should mention available agent: {cli_next}");
        assert!(cli_next.contains("roomia agents --manual"), "CLI next should mention roomia agents --manual: {cli_next}");
    }
}
