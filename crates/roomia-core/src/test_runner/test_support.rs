use super::*;

pub(super) fn folders(entries: &[(&str, &str)]) -> BTreeMap<PathBuf, String> {
    entries
        .iter()
        .map(|(folder, command)| (PathBuf::from(folder), command.to_string()))
        .collect()
}

pub(super) fn opts(timeout: Duration, retry_failed: bool, tail_lines: usize) -> RunOpts {
    RunOpts {
        timeout,
        retry_failed,
        kill_pause: Duration::ZERO,
        env: BTreeMap::new(),
        tail_lines,
        admission: None,
        gate_test_threads: None,
    }
}

pub(super) fn cmd(folder: impl Into<PathBuf>, command: &str) -> TestCmd {
    TestCmd {
        folder: folder.into(),
        command: command.into(),
    }
}

pub(super) fn detected<'a>(entries: &'a [(PathBuf, String)], folder: &str) -> Option<&'a str> {
    let folder = PathBuf::from(folder);
    entries
        .iter()
        .find(|(candidate, _)| *candidate == folder)
        .map(|(_, command)| command.as_str())
}

/// A workspace of `crates/*` plus an excluded `app`. Each crate is `(name, path dependencies)`;
/// a dependency written as `dev:x` goes in `[dev-dependencies]`, `target:x` in a target table.
pub(super) fn fake_workspace(crates: &[(&str, &[&str])]) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    fs::write(
        dir.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/*\"]\nexclude = [\"app\"]\n",
    )?;
    fs::create_dir_all(dir.path().join("app"))?;
    fs::write(dir.path().join("app/Cargo.toml"), "[workspace]\n")?;
    for (name, deps) in crates {
        let mut manifest = format!("[package]\nname = \"{name}\"\n");
        for dep in *deps {
            let (table, dep) = match dep.split_once(':') {
                Some(("dev", dep)) => ("dev-dependencies", dep),
                Some(("target", dep)) => ("target.'cfg(unix)'.dependencies", dep),
                _ => ("dependencies", *dep),
            };
            manifest += &format!("[{table}]\n{dep} = {{ path = \"../{dep}\" }}\n");
        }
        let folder = dir.path().join("crates").join(name);
        fs::create_dir_all(&folder)?;
        fs::write(folder.join("Cargo.toml"), manifest)?;
    }
    Ok(dir)
}

/// A second Cargo workspace at `app/`, excluded from the root one. Each member is
/// `(name, path dependencies)`; a dependency is written the way this repository does, as
/// `dep.workspace = true` with the path in `[workspace.dependencies]`, so the test covers
/// resolving inherited paths across the workspace boundary.
pub(super) fn fake_app_workspace(
    dir: &tempfile::TempDir,
    members: &[(&str, &[(&str, &str)])],
) -> std::io::Result<()> {
    let mut manifest = String::from("[workspace]\nmembers = [");
    for (name, _) in members {
        manifest += &format!("\"{name}\", ");
    }
    manifest += "]\n\n[workspace.dependencies]\n";
    for (_, deps) in members {
        for (dep, path) in *deps {
            manifest += &format!("{dep} = {{ path = \"{path}\" }}\n");
        }
    }
    fs::write(dir.path().join("app/Cargo.toml"), manifest)?;
    for (name, deps) in members {
        let mut member = format!("[package]\nname = \"{name}\"\n[dependencies]\n");
        for (dep, _) in *deps {
            member += &format!("{dep}.workspace = true\n");
        }
        let folder = dir.path().join("app").join(name);
        fs::create_dir_all(&folder)?;
        fs::write(folder.join("Cargo.toml"), member)?;
    }
    Ok(())
}

pub(super) fn gate_in(room: &Path) -> RunOpts {
    RunOpts {
        admission: Some(admission::Gate {
            dir: room.join("admission"),
            policy: admission::Policy::default(),
            max_parallel: 0,
            yields: false,
        }),
        ..opts(Duration::from_secs(10), false, 40)
    }
}
