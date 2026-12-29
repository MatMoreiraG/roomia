//! Blocking GitHub operations for a selected github.com repository. Run off the UI
//! thread. After an ambiguous write failure, refresh before offering a retry.
//! Only gh handles authentication. Never log commands, response bodies or stderr.

mod actions;
mod pulls;
#[cfg(test)]
mod tests;

pub use actions::*;
pub use pulls::*;

use std::{process::Command, time::Duration};

use anyhow::{Result, bail, ensure};
use serde::{Deserialize, de::DeserializeOwned};

use crate::adapter;

#[derive(Clone)]
pub struct Github {
    repo: String,
    execute: fn(Command) -> Result<Vec<u8>>,
}

fn execute(cmd: Command) -> Result<Vec<u8>> {
    // Shared capture closes stdin, disables job logging and stops the process
    // above 16 MiB combined stdout/stderr, even for a single unterminated line.
    let output = adapter::capture_model_catalog(cmd, Duration::from_secs(45))?;
    if !output.status.success() {
        bail!("{}", failure(output.status.code(), &output.stderr));
    }
    Ok(output.stdout)
}

fn failure(code: Option<i32>, stderr: &[u8]) -> &'static str {
    let message = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    let mentions = |patterns: &[&str]| patterns.iter().any(|s| message.contains(s));
    if code == Some(4)
        || mentions(&[
            "gh auth login",
            "not logged",
            "http 401",
            "bad credentials",
            "authentication required",
        ])
    {
        "gh is not logged in or authentication expired. Run gh auth login"
    } else if mentions(&[
        "no git remotes",
        "no remote",
        "none of the git remotes",
        "not a git repository",
    ]) {
        "no GitHub remote. Select an owner/repository"
    } else if mentions(&["head branch was modified", "head sha", "http 409"]) {
        "GitHub conflict. Refresh and verify the head SHA"
    } else if mentions(&[
        "protected",
        "branch policy",
        "branch rules",
        "required status",
        "review is required",
        "http 405",
    ]) {
        "GitHub blocked the operation. Check protected branch rules, reviews and checks"
    } else if mentions(&["http 404", "could not resolve to a repository"]) {
        "repository or resource missing or inaccessible"
    } else if mentions(&["rate limit"]) {
        "GitHub rate limit exceeded"
    } else if mentions(&["http 403", "permission denied"]) {
        "GitHub denied access. Check permissions and protected branch rules"
    } else if mentions(&["http 422", "validation failed"]) {
        "GitHub rejected the supplied fields"
    } else if mentions(&["connect", "timeout", "timed out"]) {
        "could not reach GitHub"
    } else {
        "gh failed. Check repository access and network connectivity"
    }
}

fn parse<T: DeserializeOwned>(action: &str, bytes: &[u8]) -> Result<T> {
    serde_json::from_slice(bytes).map_err(|e| {
        anyhow::anyhow!(
            "{action}: unexpected gh JSON at line {}, column {}",
            e.line(),
            e.column()
        )
    })
}

#[derive(Clone, Copy, Debug)]
pub enum State {
    Open,
    Closed,
    All,
}

#[derive(Debug, Deserialize)]
pub struct Author {
    pub login: String,
}

#[derive(Debug, Deserialize)]
pub struct Label {
    pub name: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Issue {
    pub number: u64,
    pub title: String,
    pub state: String,
    pub labels: Vec<Label>,
    pub author: Option<Author>,
    pub created_at: String,
    pub closed_at: Option<String>,
    pub url: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Comment {
    pub author: Option<Author>,
    pub body: String,
    pub created_at: String,
    pub url: String,
}

#[derive(Debug, Deserialize)]
pub struct IssueDetail {
    #[serde(flatten)]
    pub issue: Issue,
    pub body: String,
    pub comments: Vec<Comment>,
}

#[derive(Debug, Deserialize)]
pub struct Created {
    pub number: u64,
    pub html_url: String,
}

const ISSUE_FIELDS: &str = "number,title,state,labels,author,createdAt,closedAt,url";

impl Github {
    /// Accept a selected owner/name only. Never infer a target from cwd or parse
    /// a remote URL that might contain credentials.
    pub fn new(repo: &str) -> Result<Self> {
        let Some((owner, name)) = repo.split_once('/') else {
            bail!("no GitHub remote selected. Supply owner/repository");
        };
        for part in [owner, name] {
            ensure!(
                !part.is_empty()
                    && !matches!(part, "." | "..")
                    && !part.starts_with('-')
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
                "invalid GitHub owner/repository"
            );
        }
        Ok(Self {
            repo: repo.into(),
            execute,
        })
    }

    pub fn repository(&self) -> &str {
        &self.repo
    }

    fn command(&self) -> Command {
        let mut cmd = roomia_platform::cli::command("gh");
        cmd.env("GH_PROMPT_DISABLED", "1")
            .env("GH_NO_UPDATE_NOTIFIER", "1")
            .env("GH_NO_EXTENSION_UPDATE_NOTIFIER", "1")
            .env("GH_HOST", "github.com")
            .env("GH_REPO", &self.repo)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("NO_COLOR", "1")
            .env_remove("GH_DEBUG")
            .env_remove("DEBUG")
            .env_remove("GH_FORCE_TTY");
        cmd
    }

    fn gh(&self, args: &[&str]) -> Command {
        let mut cmd = self.command();
        cmd.args(args).args(["--repo", &self.repo]);
        cmd
    }

    // Raw fields keep @file, placeholders and flag-looking user text literal.
    fn api(&self, method: &str, path: &str, fields: &[(&str, &str)]) -> Command {
        let mut cmd = self.command();
        cmd.args(["api", "--hostname", "github.com", "--method", method])
            .arg(format!("repos/{}{}", self.repo, path));
        for (key, value) in fields {
            cmd.arg("--raw-field").arg(format!("{key}={value}"));
        }
        cmd
    }

    fn run(&self, action: &str, cmd: Command) -> Result<Vec<u8>> {
        (self.execute)(cmd).map_err(|e| anyhow::anyhow!("{action} in {}: {e:#}", self.repo))
    }

    fn json<T: DeserializeOwned>(&self, action: &str, cmd: Command) -> Result<T> {
        parse(action, &self.run(action, cmd)?)
    }

    fn list<T: DeserializeOwned>(&self, kind: &str, state: State, fields: &str) -> Result<Vec<T>> {
        let state = match state {
            State::Open => "open",
            State::Closed => "closed",
            State::All => "all",
        };
        self.json(
            &format!("list {kind}"),
            self.gh(&[
                kind, "list", "--state", state, "--limit", "300", "--json", fields,
            ]),
        )
    }

    pub fn list_issues(&self, state: State) -> Result<Vec<Issue>> {
        self.list("issue", state, ISSUE_FIELDS)
    }

    pub fn view_issue(&self, number: u64) -> Result<IssueDetail> {
        self.json(
            "view issue",
            self.gh(&[
                "issue",
                "view",
                &number.to_string(),
                "--json",
                &format!("{ISSUE_FIELDS},body,comments"),
            ]),
        )
    }

    pub fn create_issue(&self, title: &str, body: &str) -> Result<Created> {
        self.json(
            "create issue",
            self.api("POST", "/issues", &[("title", title), ("body", body)]),
        )
    }

    // GitHub uses the same conversation endpoint for issues and pulls.
    fn comment(&self, action: &str, path: &str, body: &str) -> Result<()> {
        self.run(action, self.api("POST", path, &[("body", body)]))?;
        Ok(())
    }

    pub fn comment_issue(&self, number: u64, body: &str) -> Result<()> {
        self.comment(
            "comment on issue",
            &format!("/issues/{number}/comments"),
            body,
        )
    }

    pub fn close_issue(&self, number: u64) -> Result<()> {
        self.run(
            "close issue",
            self.api(
                "PATCH",
                &format!("/issues/{number}"),
                &[("state", "closed")],
            ),
        )?;
        Ok(())
    }
}
