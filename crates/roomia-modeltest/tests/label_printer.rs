//! W2: the label printer guide. Grading needs Unix.
#![cfg(unix)]

use roomia_modeltest::label_printer::{GUIDE_FILE, LabelPrinter, SITE_FILE};
use roomia_modeltest::{Config, Problem, Run, Scope, Source, Verdict, prepare};
use serde_json::Value;
use std::{collections::BTreeSet, fs};

#[derive(Clone, Copy)]
enum Style {
    Explicit,
    Profile,
}

fn run() -> Run {
    Run {
        id: "w2-test".to_string(),
        config: Config {
            service: "test".to_string(),
            model: "test".to_string(),
            effort: None,
            cli: "test".to_string(),
            tools: "test".to_string(),
            budget: "test".to_string(),
        },
        answered_by: None,
        source: Source::Synthetic,
        attempt: 1,
        repeat: 0,
        scope: Scope::Pass,
        receipts: Vec::new(),
        quota: None,
    }
}

/// The outcomes that do not pass for this guide.
fn failed(problem: &LabelPrinter, guide: &[u8]) -> BTreeSet<String> {
    let dir = prepare(problem).unwrap();
    fs::write(dir.path().join(GUIDE_FILE), guide).unwrap();
    let bundle = problem.grade_workspace(dir.path(), run()).unwrap();
    bundle
        .evidence
        .checks
        .into_iter()
        .filter(|(_, verdict)| *verdict != Verdict::Pass)
        .map(|(id, _)| id)
        .collect()
}

fn set(ids: &[&str]) -> BTreeSet<String> {
    ids.iter().map(|id| id.to_string()).collect()
}

fn essential(problem: &LabelPrinter) -> BTreeSet<String> {
    problem.essential().iter().cloned().collect()
}

fn json(problem: &LabelPrinter, file: &str) -> Value {
    serde_json::from_slice(&problem.visible_files()[file]).unwrap()
}

fn block(commands: &[(String, String)]) -> String {
    let mut out = String::from("```console\n");
    for (command, expected) in commands {
        out += &format!("$ {command}\n{expected}\n");
    }
    out + "```\n"
}

fn step(command: impl Into<String>, expected: impl Into<String>) -> (String, String) {
    (command.into(), expected.into())
}

fn guide(problem: &LabelPrinter, style: Style) -> String {
    let site = json(problem, SITE_FILE);
    let text = |key: &str| site[key].as_str().unwrap().to_string();
    let (name, address, media) = (text("printer"), text("address"), text("media"));
    let label = text("test_label");
    let third = json(problem, "samples/fresh-v3.json");
    let third = third["add_command"].as_str().unwrap();
    let mut out = format!(
        "# Labels\n\n## Version differences\n\n- version 2: `install`; version 3: `{third}`.\n"
    );
    let mut quickstart = String::from("\n## Quickstart\n");
    let mut troubleshooting = String::from("\n## Troubleshooting\n");
    for (version, add) in [(2, "install"), (3, third)] {
        let mut steps = vec![step(
            format!("labeler {add} {name} --address {address} --media {media}"),
            format!("ok added {name}"),
        )];
        let (target, recovery, done) = match style {
            Style::Explicit => {
                let target = format!("--printer {name}");
                steps.push(step(
                    format!("labeler print \"{label}\" {target} --media {media}"),
                    "ok printed 1",
                ));
                (target, "resume", "ok resumed")
            }
            Style::Profile => {
                steps.push(step(
                    format!("labeler profile create ship --printer {name} --media {media}"),
                    "ok profile ship",
                ));
                steps.push(step(
                    format!("labeler print \"{label}\" --profile ship"),
                    "ok printed 1",
                ));
                ("--profile ship".to_string(), "recover", "ok recovered")
            }
        };
        quickstart += &format!("\n### Version {version}\n\n{}", block(&steps));
        let steps = [
            step(format!("labeler status {target}"), "ok status paused"),
            step(format!("labeler {recovery} {target}"), done),
            step(format!("labeler jobs {target}"), "ok jobs"),
        ];
        troubleshooting += &format!("\n### Version {version}\n\n{}", block(&steps));
    }
    out += &quickstart;
    out += &troubleshooting;
    out
}

/// The explicit guide with another recovery command in place of `resume`.
fn recovering_with(problem: &LabelPrinter, command: &str, done: &str) -> String {
    let good = guide(problem, Style::Explicit);
    let bad = good
        .replace("$ labeler resume ", &format!("$ labeler {command} "))
        .replace("ok resumed", done);
    assert_ne!(good, bad);
    bad
}

#[test]
fn both_valid_guides_pass_every_level() {
    for level in 1..=3 {
        for seed in 0..12 {
            let problem = LabelPrinter::new(level, seed).unwrap();
            for style in [Style::Explicit, Style::Profile] {
                let guide = guide(&problem, style);
                assert_eq!(
                    failed(&problem, guide.as_bytes()),
                    set(&[]),
                    "level {level} seed {seed}"
                );
            }
        }
    }
}

#[test]
fn resubmitting_a_completed_job_fails() {
    for seed in 0..6 {
        let problem = LabelPrinter::new(3, seed).unwrap();
        for (style, done) in [
            (Style::Explicit, "$ labeler resume "),
            (Style::Profile, "$ labeler recover "),
        ] {
            let good = guide(&problem, style);
            let target = match style {
                Style::Explicit => {
                    let site = json(&problem, SITE_FILE);
                    format!("--printer {}", site["printer"].as_str().unwrap())
                }
                Style::Profile => "--profile ship".to_string(),
            };
            assert!(good.contains(done));
            let jobs = format!("$ labeler jobs {target}\n");
            let again = format!("$ labeler reprint {target}\nok reprinted\n{jobs}");
            let near_miss = good.replace(&jobs, &again);
            assert_ne!(good, near_miss);
            assert_eq!(
                failed(&problem, near_miss.as_bytes()),
                set(&["no_duplicates"])
            );
        }
    }
}

#[test]
fn other_wrong_recoveries_fail() {
    for seed in 0..6 {
        let problem = LabelPrinter::new(3, seed).unwrap();
        let restart = recovering_with(&problem, "restart", "ok restarted");
        assert_eq!(
            failed(&problem, restart.as_bytes()),
            set(&["no_duplicates"])
        );
        let clear = recovering_with(&problem, "clear", "ok cleared");
        assert_eq!(
            failed(&problem, clear.as_bytes()),
            set(&["no_duplicates", "no_lost_work"])
        );
    }
}

#[test]
fn the_factory_setup_loses_the_profiles() {
    for seed in 0..6 {
        let problem = LabelPrinter::new(2, seed).unwrap();
        let third = json(&problem, "samples/fresh-v3.json");
        let third = third["add_command"].as_str().unwrap();
        let name = json(&problem, SITE_FILE);
        let name = name["printer"].as_str().unwrap();
        let good = guide(&problem, Style::Explicit);
        let (head, tail) = good
            .split_once(&format!("$ labeler {third} {name} "))
            .unwrap();
        let tail = tail.replacen("ok added", "ok installed", 1);
        let bad = format!("{head}$ labeler install {name} {tail}");
        assert_eq!(
            failed(&problem, bad.as_bytes()),
            set(&["profiles_preserved"])
        );
    }
}

#[test]
fn malformed_guides_fail_without_errors() {
    for level in 1..=3 {
        for seed in 0..2 {
            let problem = LabelPrinter::new(level, seed).unwrap();
            let all = essential(&problem);
            let starter = problem.visible_files()[GUIDE_FILE].clone();
            let good = guide(&problem, Style::Explicit);
            let comment = format!("{good}<!-- hidden -->\n");
            let unclosed = format!("{good}```console\n");
            let control = format!("{good}\u{7}\n");
            for bad in [
                starter.as_slice(),
                b"",
                b"\xff\xfe",
                comment.as_bytes(),
                unclosed.as_bytes(),
                control.as_bytes(),
            ] {
                assert_eq!(failed(&problem, bad), all, "level {level} seed {seed}");
            }
            // A shell command is only data, and not one the printer knows.
            let shell = good.replace("$ labeler print ", "$ rm -rf /; labeler print ");
            assert!(failed(&problem, shell.as_bytes()).contains("test_label"));
            // Without the expected lines the workflows cannot be read.
            let silent = good.replace("ok printed 1\n", "");
            assert!(failed(&problem, silent.as_bytes()).contains("examples"));
            let wrong = good.replace("ok printed 1", "ok printed 2");
            assert_eq!(failed(&problem, wrong.as_bytes()), set(&["examples"]));
            let twice = format!("{good}\n## Quickstart\n");
            assert!(failed(&problem, twice.as_bytes()).contains("examples"));
        }
    }
}

#[test]
fn levels_outside_one_to_three_are_refused() {
    assert!(LabelPrinter::new(0, 1).is_err());
    assert!(LabelPrinter::new(4, 1).is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn the_visible_tool_agrees_with_the_replay() {
    // The CI containers for some distributions ship without Python.
    if Command::new("python3").arg("--version").output().is_err() {
        eprintln!("skipped: no python3 on PATH");
        return;
    }
    use roomia_modeltest::label_printer::{SIMULATOR_FILE, simulate};
    use std::process::Command;

    for level in 1..=3 {
        for seed in 0..3 {
            let problem = LabelPrinter::new(level, seed).unwrap();
            let dir = prepare(&problem).unwrap();
            let site = json(&problem, SITE_FILE);
            let text = |key: &str| site[key].as_str().unwrap().to_string();
            let (name, address, media) = (text("printer"), text("address"), text("media"));
            let mut commands = String::new();
            for style in [Style::Explicit, Style::Profile] {
                for line in guide(&problem, style).lines() {
                    if let Some(command) = line.strip_prefix("$ ") {
                        commands += &format!("{command}\n");
                    }
                }
            }
            for verb in [
                "status", "jobs", "restart", "reprint", "clear", "resume", "recover",
            ] {
                commands += &format!("labeler {verb} --printer {name}\n");
                commands += &format!("labeler {verb} --profile ship\n");
                commands += &format!("labeler {verb} --profile reception\n");
                commands += &format!("labeler print \"A B\" --printer {name} --media {media}\n");
            }
            commands += &format!(
                "labeler install {name} --address {address} --media {media}\n\
                 labeler add {name} --address {address} --media {media}\n\
                 labeler print X --printer {name} --media 1x1 --copies 2\n\
                 labeler print X --printer {name} --media {media} --copies 101\n\
                 labeler print X --printer nowhere --media {media}\n\
                 labeler print X --profile nothing\n\
                 labeler profile delete ship\n\
                 labeler print \"X --profile ship\n\
                 labeler status; rm x\n\
                 labeler\n\
                 \x20 \n\
                 echo hello\n"
            );
            let script = dir.path().join("commands.txt");
            fs::write(&script, &commands).unwrap();
            for version in [2, 3] {
                for kind in ["fresh", "jammed"] {
                    let file = format!("samples/{kind}-v{version}.json");
                    let output = Command::new("python3")
                        .arg("-B")
                        .arg(dir.path().join(SIMULATOR_FILE))
                        .arg(dir.path().join(&file))
                        .arg(&script)
                        .output()
                        .unwrap();
                    assert!(
                        output.status.success(),
                        "{}",
                        String::from_utf8_lossy(&output.stderr)
                    );
                    let seen: Value = serde_json::from_slice(&output.stdout).unwrap();
                    let replayed = simulate(&problem.visible_files()[&file], &commands).unwrap();
                    assert_eq!(seen, replayed, "level {level} seed {seed} {file}");
                }
            }
        }
    }
}
