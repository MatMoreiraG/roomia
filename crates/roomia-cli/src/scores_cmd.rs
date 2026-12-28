//! `roomia scores`: the notes of the tested models. It reads the result files in roomia's config
//! folder and nothing else: no agent runs, no quota is spent and nothing goes on the network.
//! `roomia scores test`, which does run agents, is in [`crate::scores_test`], and
//! `roomia scores send`, which does use the network, in [`crate::scores_send`].

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use roomia_core::{
    adapter::Effort,
    scores::{
        self, Category, Configuration, Family, Interval, Level, Loaded, Note, Observation, Source,
        Store,
    },
};
use serde::Serialize;

use crate::{menu, scores_send, scores_test};

#[derive(clap::Subcommand)]
enum Command {
    /// Run the model test for one configuration; without --yes it only prints the plan.
    Test(scores_test::Args),
    /// Show the file that would send one result to roomia; it goes only after you confirm.
    Send(scores_send::Args),
}

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    command: Option<Command>,
    /// Show only this category.
    #[arg(long, value_parser = ["build", "analyze", "document", "plan"])]
    category: Option<String>,
    /// Count only the runs of this level.
    #[arg(long, value_parser = clap::value_parser!(u8).range(1..=3))]
    level: Option<u8>,
    /// Show only the models whose name holds TEXT.
    #[arg(long, value_name = "TEXT")]
    model: Option<String>,
    /// The edition of the test; the newest one when omitted.
    #[arg(long, value_name = "NAME")]
    edition: Option<String>,
    /// Add each level and family, the CLI version, the dates and where the runs came from.
    #[arg(long)]
    details: bool,
    /// Print the same data as one JSON object.
    #[arg(long)]
    json: bool,
}

#[derive(Serialize)]
struct Report {
    edition: Option<String>,
    /// Where the result files are kept.
    folder: String,
    level: Option<Level>,
    configurations: Vec<Row>,
    bad_lines: Vec<Bad>,
    /// Whether the edition has any result, shown or not.
    #[serde(skip)]
    any: bool,
}

#[derive(Serialize)]
struct Row {
    service: String,
    model: String,
    effort: Option<String>,
    /// The CLI version the notes are of: the latest tested, as in the menu.
    cli: String,
    notes: BTreeMap<Category, Words>,
    /// The sources whose runs the notes add together.
    sources: Vec<Source>,
    #[serde(flatten)]
    details: Option<Details>,
}

#[derive(Serialize)]
struct Words {
    text: String,
    #[serde(flatten)]
    note: Note,
}

#[derive(Serialize)]
struct Details {
    by_source: Vec<FromSource>,
    /// Runs per other CLI version, which are in no note.
    other_cli: BTreeMap<String, u32>,
}

#[derive(Serialize)]
struct FromSource {
    source: Source,
    /// Runs that count.
    runs: u32,
    /// Runs without a verdict, repeated or answered by another model.
    left_out: u32,
    first: DateTime<Utc>,
    last: DateTime<Utc>,
    results: Vec<Cell>,
}

#[derive(Serialize)]
struct Cell {
    level: Level,
    family: Family,
    usable: u32,
    total: u32,
    interval: Option<Interval>,
}

#[derive(Serialize)]
struct Bad {
    file: String,
    line: usize,
    reason: String,
}

/// What `roomia scores --model MODEL --edition EDITION` prints.
pub fn notes(store: &Store, edition: &str, model: &str) -> Result<String> {
    let args = Args {
        command: None,
        category: None,
        level: None,
        model: Some(model.to_owned()),
        edition: Some(edition.to_owned()),
        details: false,
        json: false,
    };
    Ok(text(&report(store, &args)?, &args))
}

pub fn run(args: &Args, room: &Path) -> Result<()> {
    match &args.command {
        Some(Command::Test(test)) => return scores_test::run(test, room),
        Some(Command::Send(send)) => return scores_send::run(send),
        None => {}
    }
    let report = report(&Store::open()?, args)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("{}", text(&report, args));
    }
    Ok(())
}

fn report(store: &Store, args: &Args) -> Result<Report> {
    let edition = match &args.edition {
        Some(edition) => Some(edition.clone()),
        None => store
            .newest_edition()
            .with_context(|| format!("reading {}", store.dir().display()))?,
    };
    let loaded = match &edition {
        Some(edition) => store.load(edition, &[])?,
        None => Loaded::default(),
    };
    let level = args
        .level
        .map(Level::try_from)
        .transpose()
        .map_err(anyhow::Error::msg)?;
    let categories: Vec<Category> = Category::ALL
        .into_iter()
        .filter(|category| {
            args.category
                .as_deref()
                .is_none_or(|name| name == category.name())
        })
        .collect();

    let name = edition.as_deref().unwrap_or_default();
    let wanted = args.model.as_deref().map(str::to_lowercase);
    let tested: BTreeSet<(&str, &str, Option<&str>)> = loaded
        .observations
        .iter()
        .map(|run| &run.config)
        .filter(|config| {
            wanted
                .as_deref()
                .is_none_or(|text| config.model.to_lowercase().contains(text))
        })
        .map(|config| {
            let effort = config.effort.as_deref();
            (config.service.as_str(), config.model.as_str(), effort)
        })
        .collect();
    let mut tested: Vec<_> = tested.into_iter().collect();
    // Efforts from low to high, not by their names.
    tested.sort_by_key(|&(service, model, effort)| {
        let rank = effort.and_then(|effort| effort.parse::<Effort>().ok());
        (service, model, rank, effort)
    });

    let configurations = tested
        .into_iter()
        .map(|(service, model, effort)| {
            let config = Configuration {
                service: service.to_owned(),
                model: model.to_owned(),
                effort: effort.map(str::to_owned),
                cli: scores::latest_cli(&loaded.observations, service, model, effort),
            };
            row(
                &loaded.observations,
                name,
                config,
                &categories,
                level,
                args.details,
            )
        })
        .collect();

    let file = store.dir().join(format!("{name}.jsonl"));
    let bad_lines = loaded
        .bad_lines
        .into_iter()
        .map(|bad| Bad {
            file: file.display().to_string(),
            line: bad.line,
            reason: bad.reason,
        })
        .collect();
    Ok(Report {
        any: !loaded.observations.is_empty(),
        edition,
        folder: store.dir().display().to_string(),
        level,
        configurations,
        bad_lines,
    })
}

fn row(
    observations: &[Observation],
    edition: &str,
    config: Configuration,
    categories: &[Category],
    level: Option<Level>,
    details: bool,
) -> Row {
    let notes = categories
        .iter()
        .map(|&category| {
            let note = scores::note(observations, edition, &config, category, level, None);
            let text = note.words();
            (category, Words { text, note })
        })
        .collect();

    let asked = |run: &&Observation| {
        level.is_none_or(|level| run.level == level) && categories.contains(&run.family.category())
    };
    let by_source: Vec<FromSource> = [Source::Shipped, Source::Local, Source::Imported]
        .into_iter()
        .filter_map(|source| {
            let own: Vec<Observation> = observations
                .iter()
                .filter(|run| run.source == source && run.config == config)
                .filter(asked)
                .cloned()
                .collect();
            from_source(&own, edition, &config, categories, source)
        })
        .collect();
    let sources = by_source
        .iter()
        .filter(|from| from.runs > 0)
        .map(|from| from.source)
        .collect();

    let details = details.then(|| {
        let mut other_cli = BTreeMap::new();
        let same_but_cli = |run: &&Observation| {
            run.config.service == config.service
                && run.config.model == config.model
                && run.config.effort == config.effort
                && run.config.cli != config.cli
        };
        for run in observations.iter().filter(same_but_cli).filter(asked) {
            *other_cli.entry(run.config.cli.clone()).or_insert(0) += 1;
        }
        Details {
            by_source,
            other_cli,
        }
    });

    Row {
        service: config.service,
        model: config.model,
        effort: config.effort,
        cli: config.cli,
        notes,
        sources,
        details,
    }
}

/// What the runs of one source show; `None` without any.
fn from_source(
    runs: &[Observation],
    edition: &str,
    config: &Configuration,
    categories: &[Category],
    source: Source,
) -> Option<FromSource> {
    let first = runs.iter().map(|run| run.at).min()?;
    let last = runs.iter().map(|run| run.at).max()?;
    let mut from = FromSource {
        source,
        runs: 0,
        left_out: 0,
        first,
        last,
        results: Vec::new(),
    };
    for level in Level::ALL {
        for &category in categories {
            for &family in category.families() {
                let note = scores::note(runs, edition, config, category, Some(level), Some(family));
                let out = note.left_out;
                from.left_out += out.no_verdict + out.repeated + out.other_model;
                if note.n > 0 {
                    from.runs += note.n;
                    from.results.push(Cell {
                        level,
                        family,
                        usable: note.usable,
                        total: note.n,
                        interval: note.interval,
                    });
                }
            }
        }
    }
    Some(from)
}

fn source_name(source: Source) -> &'static str {
    match source {
        Source::Shipped => "shipped",
        Source::Local => "this computer",
        Source::Imported => "from the community",
    }
}

fn family_name(family: Family) -> &'static str {
    match family {
        Family::Code => "code",
        Family::Operate => "operate",
        Family::Data => "data",
        Family::Read => "read",
        Family::Review => "review",
        Family::Document => "document",
        Family::Plan => "plan",
    }
}

fn count_of_runs(count: u32) -> String {
    let runs = if count == 1 { "run" } else { "runs" };
    format!("{count} {runs}")
}

fn text(report: &Report, args: &Args) -> String {
    let mut lines = Vec::new();
    let of_edition = args
        .edition
        .as_ref()
        .map(|edition| format!(" of edition {edition}"))
        .unwrap_or_default();
    if !report.any {
        lines.push(format!(
            "There are no test results{of_edition} yet; they will be kept in {}.",
            report.folder
        ));
    } else if report.configurations.is_empty() {
        lines.push(format!(
            "No test results{of_edition} are of a model whose name holds {:?}.",
            args.model.as_deref().unwrap_or_default()
        ));
    } else {
        table(report, &mut lines);
        if args.details {
            for row in &report.configurations {
                details(report, row, &mut lines);
            }
        }
    }
    if !report.bad_lines.is_empty() {
        lines.push(String::new());
        lines.extend(report.bad_lines.iter().map(|bad| {
            format!(
                "Could not read {}, line {}: {}",
                bad.file, bad.line, bad.reason
            )
        }));
    }
    lines.join("\n")
}

fn table(report: &Report, lines: &mut Vec<String>) {
    let levels = report.level.map_or_else(
        || "all levels".to_owned(),
        |level| format!("level {}", u8::from(level)),
    );
    let edition = report.edition.as_deref().unwrap_or_default();
    lines.push(format!("edition {edition}, {levels}"));

    let mut header = ["service", "model", "effort"].map(str::to_owned).to_vec();
    if let Some(row) = report.configurations.first() {
        header.extend(row.notes.keys().map(|category| category.name().to_owned()));
    }
    let mut cells = vec![header];
    for row in &report.configurations {
        let effort = row.effort.as_deref().unwrap_or("default");
        let mut line = vec![row.service.clone(), row.model.clone(), effort.to_owned()];
        line.extend(row.notes.values().map(|words| words.text.clone()));
        cells.push(line);
    }
    lines.extend(menu::aligned(&cells));

    let added: Vec<&str> = [Source::Shipped, Source::Local, Source::Imported]
        .into_iter()
        .filter(|source| {
            report
                .configurations
                .iter()
                .any(|row| row.sources.contains(source))
        })
        .map(source_name)
        .collect();
    let mixed = report
        .configurations
        .iter()
        .any(|row| row.sources.len() > 1);
    if mixed {
        lines.push(format!(
            "A note adds together the runs of all its sources ({}); --details lists them apart.",
            added.join(", ")
        ));
    }
}

fn details(report: &Report, row: &Row, lines: &mut Vec<String>) {
    let Some(details) = &row.details else {
        return;
    };
    let effort = row.effort.as_deref().unwrap_or("default");
    lines.push(String::new());
    lines.push(format!("{} {}, effort {effort}", row.service, row.model));
    let edition = report.edition.as_deref().unwrap_or_default();
    lines.push(format!("  CLI {}, edition {edition}", row.cli));
    if details.by_source.is_empty() {
        lines.push("  no runs of what was asked".to_owned());
    }
    for from in &details.by_source {
        let left_out = if from.left_out > 0 {
            format!(", {} more not counted", count_of_runs(from.left_out))
        } else {
            String::new()
        };
        lines.push(format!(
            "  {}: {}{left_out}, from {} to {}",
            source_name(from.source),
            count_of_runs(from.runs),
            from.first.format("%Y-%m-%d"),
            from.last.format("%Y-%m-%d"),
        ));
        for cell in &from.results {
            let interval = cell.interval.map_or_else(String::new, |interval| {
                format!(", interval {:.0}% to {:.0}%", interval.low, interval.high)
            });
            lines.push(format!(
                "    level {} {}: {}/{} usable{interval}",
                u8::from(cell.level),
                family_name(cell.family),
                cell.usable,
                cell.total,
            ));
        }
    }
    for (cli, &count) in &details.other_cli {
        lines.push(format!(
            "  not in the notes: {} of CLI {cli}",
            count_of_runs(count)
        ));
    }
}
