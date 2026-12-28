//! The app's crash reports on disk (`docs/crash-report.md`): where they are, and reading them for
//! the app's notice and for `roomia crash`. Reads only; the app writes them.

use std::{
    path::{Path, PathBuf},
    time::SystemTime,
};

use anyhow::{Context, Result};

/// The state folder the app writes its run marker, heartbeat and crash reports to.
pub fn state_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir).join("roomia"));
    }
    match std::env::var_os("HOME") {
        Some(home) => Some(PathBuf::from(home).join(".local/state/roomia")),
        // Windows usually has no HOME.
        None => roomia_platform::dirs::state_root(),
    }
}

/// The folder holding the crash reports.
pub fn reports_dir() -> Option<PathBuf> {
    state_dir().map(|dir| dir.join("crashes"))
}

/// `*SUFFIX` files under `dir`, oldest first.
pub fn report_files(dir: &Path, suffix: &str) -> Vec<(PathBuf, SystemTime)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<(PathBuf, SystemTime)> = entries
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(suffix))
        .filter_map(|entry| {
            let time = entry.metadata().ok()?.modified().ok()?;
            Some((entry.path(), time))
        })
        .collect();
    files.sort_by_key(|(_, time)| *time);
    files
}

/// One report file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReportFile {
    /// The file name, as `roomia crash show` takes it.
    pub name: String,
    pub path: PathBuf,
    /// The last part of the name: `panic`, `stale`, `signal`, `exit` or `end`.
    pub kind: String,
    pub modified: SystemTime,
}

/// The reports in `dir`, newest first. Empty files are not reports: the signal handler's file can
/// exist without a signal.
pub fn list(dir: &Path) -> Vec<ReportFile> {
    report_files(dir, ".md")
        .into_iter()
        .rev()
        .filter(|(path, _)| std::fs::metadata(path).is_ok_and(|meta| meta.len() > 0))
        .filter_map(|(path, modified)| {
            let name = path.file_name()?.to_str()?.to_owned();
            let kind = name
                .strip_suffix(".md")?
                .rsplit('-')
                .next()
                .unwrap_or_default()
                .to_owned();
            Some(ReportFile {
                name,
                path,
                kind,
                modified,
            })
        })
        .collect()
}

/// The report called `name` (the newest without one) and its text. Only a listed name is read, so
/// a name cannot reach outside the folder.
pub fn read(dir: &Path, name: Option<&str>) -> Result<(ReportFile, String)> {
    let report = list(dir)
        .into_iter()
        .find(|report| name.is_none_or(|name| report.name == name))
        .with_context(|| match name {
            Some(name) => format!("no crash report {name}; `roomia crash list` shows them"),
            None => "there are no crash reports".to_owned(),
        })?;
    let bytes = std::fs::read(&report.path)
        .with_context(|| format!("could not read {}", report.path.display()))?;
    Ok((report, String::from_utf8_lossy(&bytes).into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_reports_and_reads_only_listed_names() {
        let dir = tempfile::tempdir().unwrap();
        let reports = dir.path().join("crashes");
        std::fs::create_dir(&reports).unwrap();
        std::fs::write(reports.join("20261201-100000-000-panic.md"), "boom").unwrap();
        std::fs::write(reports.join("20261201-100000-000-signal.md"), "").unwrap();
        std::fs::write(reports.join("notes.txt"), "no").unwrap();
        std::fs::write(dir.path().join("outside.md"), "secret").unwrap();

        let found = list(&reports);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].kind, "panic");
        assert_eq!(read(&reports, None).unwrap().1, "boom");
        assert_eq!(read(&reports, Some(&found[0].name)).unwrap().1, "boom");
        assert!(read(&reports, Some("../outside.md")).is_err());
        assert!(read(&dir.path().join("missing"), None).is_err());
    }
}
