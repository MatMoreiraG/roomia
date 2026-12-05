//! Task definitions read from `tasks/NN-name/task.toml`.

use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckSpec {
    /// Files copied back from the starting repository before checking, so
    /// the agent cannot change them (manifests, given tests, inputs).
    #[serde(default)]
    pub restore: Vec<String>,
    /// Seconds allowed for all check commands together.
    pub timeout: u64,
    /// Commands run in the check copy. The check passes when all exit 0.
    pub commands: Vec<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskFile {
    title: String,
    kind: String,
    timeout: u64,
    check: CheckSpec,
}

#[derive(Debug, Clone)]
pub struct Task {
    /// The directory name, such as `01-small-fix`.
    pub id: String,
    pub dir: PathBuf,
    pub title: String,
    pub kind: String,
    /// Seconds the agent gets.
    pub timeout: u64,
    pub check: CheckSpec,
}

impl Task {
    pub fn load(dir: &Path) -> Result<Task, String> {
        let id = dir
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| format!("bad task directory {}", dir.display()))?
            .to_string();
        let path = dir.join("task.toml");
        let text = fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let file: TaskFile =
            toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        if file.check.commands.is_empty() || file.check.commands.iter().any(|c| c.is_empty()) {
            return Err(format!(
                "{}: every check command needs a program",
                path.display()
            ));
        }
        for required in ["prompt.md", "repo", "hidden", "solution"] {
            if !dir.join(required).exists() {
                return Err(format!("{id}: missing {required}"));
            }
        }
        Ok(Task {
            id,
            dir: dir.to_path_buf(),
            title: file.title,
            kind: file.kind,
            timeout: file.timeout,
            check: file.check,
        })
    }

    pub fn prompt(&self) -> Result<String, String> {
        let path = self.dir.join("prompt.md");
        fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn repo(&self) -> PathBuf {
        self.dir.join("repo")
    }

    pub fn hidden(&self) -> PathBuf {
        self.dir.join("hidden")
    }

    pub fn solution(&self) -> PathBuf {
        self.dir.join("solution")
    }
}

/// Loads every task under `tasks_dir`, in name order.
pub fn load_all(tasks_dir: &Path) -> Result<Vec<Task>, String> {
    let entries = fs::read_dir(tasks_dir).map_err(|e| format!("{}: {e}", tasks_dir.display()))?;
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.join("task.toml").is_file())
        .collect();
    dirs.sort();
    dirs.iter().map(|d| Task::load(d)).collect()
}

/// Picks tasks by id or by number prefix (`3`, `03` or `03-refactor`).
/// No selectors, or `all`, picks every task.
pub fn select(tasks: Vec<Task>, selectors: &[String]) -> Result<Vec<Task>, String> {
    if selectors.is_empty() || selectors.iter().any(|s| s == "all") {
        return Ok(tasks);
    }
    let mut picked = Vec::new();
    for selector in selectors {
        let found = tasks.iter().find(|t| {
            let number = t.id.split('-').next().and_then(|n| n.parse::<u32>().ok());
            t.id == *selector || (number.is_some() && number == selector.parse::<u32>().ok())
        });
        match found {
            Some(task) if !picked.iter().any(|p: &Task| p.id == task.id) => {
                picked.push(task.clone())
            }
            Some(_) => {}
            None => return Err(format!("no task matches {selector:?}")),
        }
    }
    Ok(picked)
}
