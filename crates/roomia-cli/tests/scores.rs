//! `roomia scores`: the notes of the tested models, from a store in a temporary config folder.

use std::{fs, io::Write, path::PathBuf, process::Command};

use anyhow::Result;
use roomia_core::scores::{
    Configuration, Family, Level, Observation, Panel, Source, Status, Store, VERSION,
};
use serde_json::{Value, json};

struct Fixture {
    root: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Result<Self> {
        Ok(Self {
            root: roomia_core::canonical_tempdir()?,
        })
    }

    fn folder(&self) -> PathBuf {
        self.root
            .path()
            .join("config")
            .join("roomia")
            .join("scores")
    }

    fn add(&self, runs: &[Observation]) -> Result<()> {
        let store = Store::at(self.folder());
        for run in runs {
            store.append(run)?;
        }
        Ok(())
    }

    /// Run `roomia scores` and return what it prints.
    fn scores(&self, args: &[&str]) -> Result<String> {
        let home = self.root.path();
        let output = Command::new(env!("CARGO_BIN_EXE_roomia"))
            .arg("scores")
            .args(args)
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("APPDATA", home.join("appdata"))
            .env("LOCALAPPDATA", home.join("localappdata"))
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("XDG_DATA_HOME", home.join("data"))
            .env("XDG_CACHE_HOME", home.join("cache"))
            .env("XDG_STATE_HOME", home.join("state"))
            .current_dir(home)
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?)
    }

    fn json(&self, args: &[&str]) -> Result<Value> {
        let args: Vec<&str> = args.iter().copied().chain(["--json"]).collect();
        Ok(serde_json::from_str(&self.scores(&args)?)?)
    }
}

/// `n` runs of `model` at one level, the first `usable` of them usable.
fn runs(edition: &str, model: &str, level: Level, usable: u32, n: u32) -> Vec<Observation> {
    (0..n)
        .map(|index| Observation {
            v: VERSION,
            edition: edition.to_owned(),
            panel: Panel::Public,
            batch: "b1".to_owned(),
            problem: format!("{model}-{}-{index}", u8::from(level)),
            cluster: format!("{model}-{}-{index}", u8::from(level)),
            family: Family::Code,
            level,
            config: Configuration {
                service: "claude".to_owned(),
                model: model.to_owned(),
                effort: Some("medium".to_owned()),
                cli: "2.1.0".to_owned(),
            },
            answered_by: None,
            repeat: 0,
            status: Status::Finished,
            usable: Some(index < usable),
            coverage: None,
            false_done: 0,
            seconds: 60.0,
            source: Source::Local,
            at: "2026-12-20T10:00:00Z".parse().unwrap(),
            evidence_sha256: None,
        })
        .collect()
}

/// The words of the line that names `model`.
fn line_of<'a>(out: &'a str, model: &str) -> Vec<&'a str> {
    let line = out.lines().find(|line| line.contains(model));
    line.unwrap_or_else(|| panic!("no {model} in:\n{out}"))
        .split_whitespace()
        .collect()
}

#[test]
fn an_empty_store_says_where_results_will_be_kept() -> Result<()> {
    let fixture = Fixture::new()?;
    let folder = fixture.folder().display().to_string();
    assert_eq!(
        fixture.scores(&[])?.trim_end(),
        format!("There are no test results yet; they will be kept in {folder}.")
    );
    let report = fixture.json(&[])?;
    assert_eq!(report["edition"], Value::Null);
    assert_eq!(report["configurations"], json!([]));
    assert_eq!(report["folder"], folder.as_str());
    assert!(!fixture.folder().exists());
    Ok(())
}

#[test]
fn the_newest_edition_is_used_unless_one_is_named() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.add(&runs("2026.9", "older", Level::Two, 1, 1))?;
    fixture.add(&runs("2026.10", "newer", Level::Two, 1, 1))?;

    let out = fixture.scores(&[])?;
    assert!(out.starts_with("edition 2026.10, all levels"), "{out}");
    assert!(out.contains("newer") && !out.contains("older"), "{out}");

    let out = fixture.scores(&["--edition", "2026.9"])?;
    assert!(out.contains("older") && !out.contains("newer"), "{out}");

    let out = fixture.scores(&["--edition", "2000.1"])?;
    assert!(
        out.starts_with("There are no test results of edition 2000.1 yet"),
        "{out}"
    );
    let out = fixture.scores(&["--model", "nobody"])?;
    assert!(out.starts_with("No test results"), "{out}");
    Ok(())
}

#[test]
fn level_category_and_model_narrow_the_notes() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.add(&runs("2026.1", "alpha", Level::One, 3, 3))?;
    fixture.add(&runs("2026.1", "alpha", Level::Two, 0, 1))?;
    fixture.add(&runs("2026.1", "beta", Level::Two, 30, 30))?;

    let out = fixture.scores(&[])?;
    assert_eq!(
        line_of(&out, "alpha").join(" "),
        "claude alpha medium 50% of 4 ? not tested not tested not tested"
    );
    // Thirty runs are not few.
    assert_eq!(
        line_of(&out, "beta").join(" "),
        "claude beta medium 100% of 30 not tested not tested not tested"
    );
    assert!(out.find("alpha") < out.find("beta"), "{out}");

    let out = fixture.scores(&["--level", "1", "--category", "build"])?;
    assert_eq!(
        line_of(&out, "alpha").join(" "),
        "claude alpha medium 100% of 3 ?"
    );
    assert_eq!(
        line_of(&out, "beta").join(" "),
        "claude beta medium not tested"
    );
    assert!(!out.contains("analyze"), "{out}");

    let out = fixture.scores(&["--model", "BET"])?;
    assert!(out.contains("beta") && !out.contains("alpha"), "{out}");
    Ok(())
}

#[test]
fn details_keep_the_sources_apart() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut all = runs("2026.1", "alpha", Level::Two, 1, 2);
    let mut community = runs("2026.1", "alpha", Level::One, 1, 1);
    community[0].source = Source::Imported;
    community[0].at = "2026-11-02T10:00:00Z".parse()?;
    all.extend(community);
    let mut older = runs("2026.1", "alpha", Level::Three, 1, 1);
    older[0].config.cli = "1.0.0".to_owned();
    older[0].at = "2026-10-01T10:00:00Z".parse()?;
    all.extend(older);
    fixture.add(&all)?;

    let out = fixture.scores(&["--details"])?;
    for expected in [
        "A note adds together the runs of all its sources (this computer, from the community)",
        "CLI 2.1.0, edition 2026.1",
        "  this computer: 2 runs, from 2026-12-20 to 2026-12-20",
        "    level 2 code: 1/2 usable, interval ",
        "  from the community: 1 run, from 2026-11-02 to 2026-11-02",
        "    level 1 code: 1/1 usable, interval ",
        "  not in the notes: 1 run of CLI 1.0.0",
    ] {
        assert!(out.contains(expected), "no {expected:?} in:\n{out}");
    }
    assert!(
        !out.contains("shipped") && !out.contains("level 3"),
        "{out}"
    );

    let report = fixture.json(&["--details"])?;
    let row = &report["configurations"][0];
    assert_eq!(row["sources"], json!(["local", "imported"]));
    assert_eq!(row["by_source"][0]["source"], "local");
    assert_eq!(row["by_source"][0]["runs"], 2);
    assert_eq!(row["by_source"][1]["results"][0]["total"], 1);
    assert_eq!(row["other_cli"], json!({"1.0.0": 1}));
    Ok(())
}

#[test]
fn a_broken_line_is_named_after_the_rest() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.add(&runs("2026.1", "alpha", Level::Two, 1, 1))?;
    let file = fixture.folder().join("2026.1.jsonl");
    writeln!(fs::OpenOptions::new().append(true).open(&file)?, "broken")?;

    let out = fixture.scores(&[])?;
    assert!(out.contains("100% of 1 ?"), "{out}");
    let last = out.trim_end().lines().last().unwrap_or_default();
    let expected = format!("Could not read {}, line 2: ", file.display());
    assert!(last.starts_with(&expected), "{out}");

    let report = fixture.json(&[])?;
    assert_eq!(report["bad_lines"][0]["line"], 2);
    assert_eq!(report["bad_lines"][0]["file"], file.display().to_string());
    Ok(())
}

#[test]
fn json_has_the_data_of_the_table() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.add(&runs("2026.1", "alpha", Level::Two, 7, 9))?;
    let report = fixture.json(&["--level", "2"])?;
    assert_eq!(report["edition"], "2026.1");
    assert_eq!(report["level"], 2);
    let row = &report["configurations"][0];
    assert_eq!(
        (&row["service"], &row["model"], &row["effort"], &row["cli"]),
        (
            &json!("claude"),
            &json!("alpha"),
            &json!("medium"),
            &json!("2.1.0")
        )
    );
    assert_eq!(row["notes"]["build"]["text"], "78% of 9 ?");
    assert_eq!(row["notes"]["build"]["n"], 9);
    assert_eq!(row["notes"]["plan"]["text"], "not tested");
    assert!(row.get("by_source").is_none(), "{row}");
    Ok(())
}
