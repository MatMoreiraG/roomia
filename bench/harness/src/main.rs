use roomia_bench::agent::Agent;
use roomia_bench::run::{self, Options};
use roomia_bench::{report, task};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const USAGE: &str = "\
usage:
  roomia-bench run --dry-run [--task ID]...
  roomia-bench run --agent NAME [--model MODEL] [--task ID]...
  roomia-bench run --label LABEL [--task ID]... -- COMMAND [ARG]...
  roomia-bench report [RESULTS.jsonl]...

run options:
  --task ID       a task id, its number, or `all` (default: all); repeatable
  --tasks DIR     task directory (default: bench/tasks)
  --out DIR       results and logs (default: bench/results)
  --work DIR      temporary copies (default: $BENCH_WORK_DIR, else /var/tmp/roomia-bench)
  --timeout SECS  agent time limit, overriding each task's
  --keep          keep the temporary copies

Agents: claude, codex, opencode, agy. A custom COMMAND gets the prompt as
its last argument and runs in the work copy.";

fn bench_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn default_work_root() -> PathBuf {
    if let Some(dir) = std::env::var_os("BENCH_WORK_DIR") {
        return PathBuf::from(dir);
    }
    let var_tmp = Path::new("/var/tmp");
    let base = if var_tmp.is_dir() {
        var_tmp.to_path_buf()
    } else {
        std::env::temp_dir()
    };
    base.join("roomia-bench")
}

#[derive(Debug, Default)]
struct RunArgs {
    dry_run: bool,
    agent: Option<String>,
    model: Option<String>,
    label: Option<String>,
    command: Vec<String>,
    tasks: Vec<String>,
    tasks_dir: Option<PathBuf>,
    out: Option<PathBuf>,
    work: Option<PathBuf>,
    timeout: Option<u64>,
    keep: bool,
}

fn parse_run(args: &[String]) -> Result<RunArgs, String> {
    let mut parsed = RunArgs::default();
    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        let mut value = || {
            i += 1;
            args.get(i)
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match flag {
            "--dry-run" => parsed.dry_run = true,
            "--keep" => parsed.keep = true,
            "--agent" => parsed.agent = Some(value()?),
            "--model" => parsed.model = Some(value()?),
            "--label" => parsed.label = Some(value()?),
            "--task" => parsed.tasks.push(value()?),
            "--tasks" => parsed.tasks_dir = Some(value()?.into()),
            "--out" => parsed.out = Some(value()?.into()),
            "--work" => parsed.work = Some(value()?.into()),
            "--timeout" => {
                let text = value()?;
                let secs = text
                    .parse()
                    .map_err(|_| format!("bad --timeout {text:?}"))?;
                parsed.timeout = Some(secs);
            }
            "--" => {
                parsed.command = args[i + 1..].to_vec();
                break;
            }
            other => return Err(format!("unknown option {other:?}")),
        }
        i += 1;
    }
    let modes = [
        parsed.dry_run,
        parsed.agent.is_some(),
        !parsed.command.is_empty(),
    ];
    if modes.iter().filter(|m| **m).count() != 1 {
        return Err("choose one of --dry-run, --agent NAME or -- COMMAND".to_string());
    }
    if parsed.model.is_some() && parsed.agent.is_none() {
        return Err("--model needs --agent".to_string());
    }
    if parsed.label.is_some() && parsed.command.is_empty() {
        return Err("--label is for a custom command".to_string());
    }
    Ok(parsed)
}

fn run(args: &[String]) -> Result<bool, String> {
    let args = parse_run(args)?;
    let tasks_dir = args
        .tasks_dir
        .clone()
        .unwrap_or_else(|| bench_dir().join("tasks"));
    let tasks = task::select(task::load_all(&tasks_dir)?, &args.tasks)?;
    if tasks.is_empty() {
        return Err(format!("no tasks in {}", tasks_dir.display()));
    }
    let out = args
        .out
        .clone()
        .unwrap_or_else(|| bench_dir().join("results"));
    let options = Options {
        work_root: args.work.clone().unwrap_or_else(default_work_root),
        out_dir: out.clone(),
        timeout: args.timeout,
        keep: args.keep,
    };

    if args.dry_run {
        let mut all_ok = true;
        println!("{:<20} {:<22} {:<22} result", "task", "start", "solution");
        for task in &tasks {
            let dry = run::dry_run(task, &options)?;
            let show = |g: &roomia_bench::check::Grade| {
                format!(
                    "{} {:.2} ({:.0} s)",
                    if g.pass { "pass" } else { "fail" },
                    g.score,
                    g.seconds
                )
            };
            let verdict = if dry.ok() {
                "ok".to_string()
            } else {
                dry.problems.join("; ")
            };
            println!(
                "{:<20} {:<22} {:<22} {verdict}",
                dry.task,
                show(&dry.start),
                show(&dry.solution)
            );
            all_ok &= dry.ok();
        }
        return Ok(all_ok);
    }

    let agent = match (&args.agent, args.command.is_empty()) {
        (Some(name), _) => Agent::builtin(name, args.model.clone())?,
        (None, false) => Agent::Custom {
            label: args.label.clone().unwrap_or_else(|| "custom".to_string()),
            argv: args.command.clone(),
        },
        (None, true) => unreachable!("checked in parse_run"),
    };
    let results = out.join("results.jsonl");
    for task in &tasks {
        let record = run::run_task(task, &agent, &options)?;
        run::append(&results, &record)?;
        println!(
            "{:<20} {} {:.2}  agent {:.0} s{}  check {:.0} s  {}",
            record.task,
            if record.pass { "PASS" } else { "FAIL" },
            record.score,
            record.agent_seconds,
            record
                .agent_error
                .as_deref()
                .map(|e| format!(" ({e})"))
                .unwrap_or_default(),
            record.check_seconds,
            record.notes,
        );
    }
    println!("results appended to {}", results.display());
    Ok(true)
}

fn report_command(args: &[String]) -> Result<bool, String> {
    if let Some(flag) = args.iter().find(|a| a.starts_with('-')) {
        return Err(format!("unknown option {flag:?}"));
    }
    let default = bench_dir().join("results").join("results.jsonl");
    let paths: Vec<PathBuf> = if args.is_empty() {
        vec![default]
    } else {
        args.iter().map(PathBuf::from).collect()
    };
    let refs: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
    let (records, bad) = report::load(&refs)?;
    print!("{}", report::render(&records));
    if bad > 0 {
        eprintln!("skipped {bad} unreadable lines");
    }
    Ok(true)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("run") => run(&args[1..]),
        Some("report") => report_command(&args[1..]),
        Some("-h" | "--help" | "help") => {
            println!("{USAGE}");
            Ok(true)
        }
        _ => Err(format!("expected a command\n\n{USAGE}")),
    };
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("roomia-bench: {error}");
            ExitCode::from(2)
        }
    }
}
