use std::path::{Path, PathBuf};
use std::process::ExitCode;

use roomia_i18n::catalog;

const USAGE: &str = "\
Usage: catalog [--strict] [OUTPUT_PATH]

Scans the roomia source for translation calls and checks language files.

Arguments:
  OUTPUT_PATH    Write the English translation template to this path.

Options:
  --strict       Fail if any language file contains keys no longer in the source.
  -h, --help     Show this help message.";

fn main() -> ExitCode {
    let mut strict = false;
    let mut output: Option<PathBuf> = None;

    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            "--strict" => strict = true,
            flag if flag.starts_with('-') => {
                eprintln!("unknown option: {flag}\n\n{USAGE}");
                return ExitCode::from(2);
            }
            path => {
                if output.is_some() {
                    eprintln!("unexpected extra argument: {path}\n\n{USAGE}");
                    return ExitCode::from(2);
                }
                output = Some(PathBuf::from(path));
            }
        }
    }

    match run(strict, output.as_deref()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

fn run(strict: bool, output: Option<&Path>) -> Result<(), String> {
    let scan = catalog::scan_workspace()?;
    if !scan.conflicts.is_empty() {
        return Err(format!(
            "keys used with different English texts:\n{}",
            scan.conflicts.join("\n")
        ));
    }

    let checks = catalog::check_languages(&scan.entries)?;
    let mut failures = Vec::new();
    for check in &checks {
        eprintln!(
            "{}.toml: {} of {} keys missing",
            check.code, check.missing, check.total
        );
        if !check.stale.is_empty() {
            if strict {
                failures.push(format!(
                    "{}.toml has {} stale key(s) not found in source:\n  {}",
                    check.code,
                    check.stale.len(),
                    check.stale.join("\n  ")
                ));
            } else {
                eprintln!(
                    "warning: {}.toml has {} stale key(s) not found in source:\n  {}",
                    check.code,
                    check.stale.len(),
                    check.stale.join("\n  ")
                );
            }
        }
        if !check.problems.is_empty() {
            failures.push(format!(
                "{}.toml has {} problem(s):\n{}",
                check.code,
                check.problems.len(),
                check.problems.join("\n")
            ));
        }
    }

    if !failures.is_empty() {
        return Err(failures.join("\n"));
    }

    if let Some(path) = output {
        catalog::write_en_toml(path, &scan.entries)?;
        println!("Wrote {} keys to {}", scan.entries.len(), path.display());
    } else {
        println!("Checked {} keys", scan.entries.len());
    }
    Ok(())
}
