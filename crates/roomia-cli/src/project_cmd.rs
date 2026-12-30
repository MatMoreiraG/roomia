//! Guarded Git and GitHub commands (`roomia project`) with structured JSON results.
//!
//! Every subcommand previews by default and requires an explicit flag to write (`--yes` for
//! `commit`, `push` and GitHub issue writes, `--fast-forward` for `fetch`). Writes are refused
//! when `ROOMIA_ROLE` is set unless the room's role permissions allow the action.

use std::{
    collections::BTreeSet,
    env,
    ffi::OsStr,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use clap::{Subcommand, ValueEnum};
use roomia_core::{
    github::{self, Github},
    project_git::{
        self, DiffText, FileStatus, PushPreview, WorkingChange, WorkingTreeChanges,
        commit::{self, CommitResult},
        commit_plan,
        sync::{self, SyncPreview},
        write_guard::WriteRequest,
    },
    roles,
    room::Room,
};
use serde::{Deserialize, Serialize};

#[derive(Subcommand)]
pub enum Action {
    /// Preview or commit selected files without staging unrelated changes.
    Commit {
        /// Commit message. Required when committing with --yes.
        #[arg(short, long, value_name = "TEXT")]
        message: Option<String>,
        /// Commit only the staged index version of the selected files.
        #[arg(long)]
        staged: bool,
        /// Execute the commit. Without --yes, only prepare and print the preview as JSON.
        #[arg(long)]
        yes: bool,
        /// Repository-relative paths to include in the commit.
        #[arg(required = true, value_name = "PATH")]
        files: Vec<PathBuf>,
    },
    /// Fetch the current branch's upstream and optionally fast-forward to it.
    Fetch {
        /// Fast-forward the current branch and worktree to the fetched upstream.
        #[arg(long)]
        fast_forward: bool,
    },
    /// Preview or publish the current branch to its remote destination (never forces).
    Push {
        /// Execute the push after verifying the preview. Without --yes, only print the preview.
        #[arg(long)]
        yes: bool,
    },
    /// Read, preview or write GitHub issues for the workspace repository.
    Issue {
        #[command(subcommand)]
        action: IssueAction,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum IssueStateArg {
    Open,
    Closed,
    #[default]
    All,
}

impl IssueStateArg {
    fn github(self) -> github::State {
        match self {
            Self::Open => github::State::Open,
            Self::Closed => github::State::Closed,
            Self::All => github::State::All,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
            Self::All => "all",
        }
    }
}

#[derive(Subcommand)]
pub enum IssueAction {
    /// List the repository's GitHub issues as JSON.
    List {
        /// Only show issues in this state.
        #[arg(long, value_enum, default_value = "all")]
        state: IssueStateArg,
    },
    /// Show one GitHub issue with its body and comments as JSON.
    Show {
        /// Issue number.
        number: u64,
    },
    /// Preview or create a GitHub issue.
    Create {
        /// Issue title.
        #[arg(long, value_name = "TEXT")]
        title: String,
        /// Issue body.
        #[arg(long, value_name = "TEXT")]
        body: Option<String>,
        /// Execute creation. Without --yes, only print the preview as JSON.
        #[arg(long)]
        yes: bool,
    },
    /// Preview or post a comment on a GitHub issue.
    Comment {
        /// Issue number.
        number: u64,
        /// Comment body.
        #[arg(long, value_name = "TEXT")]
        body: String,
        /// Post the comment. Without --yes, only print the preview as JSON.
        #[arg(long)]
        yes: bool,
    },
    /// Preview or close a GitHub issue.
    Close {
        /// Issue number.
        number: u64,
        /// Close the issue. Without --yes, only print the preview as JSON.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitOutput {
    pub committed: bool,
    pub tree_oid: String,
    pub paths: Vec<PathBuf>,
    pub diff: DiffText,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<CommitResult>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchOutput {
    pub fast_forwarded: bool,
    pub preview: SyncPreview,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head_oid: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushOutput {
    pub pushed: bool,
    pub preview: PushPreview,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueSummary {
    pub number: u64,
    pub title: String,
    pub state: String,
    pub labels: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    pub created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<String>,
    pub url: String,
}

impl From<github::Issue> for IssueSummary {
    fn from(issue: github::Issue) -> Self {
        Self {
            number: issue.number,
            title: issue.title,
            state: issue_state_label(&issue.state),
            labels: issue.labels.into_iter().map(|label| label.name).collect(),
            author: issue
                .author
                .map(|author| author.login)
                .filter(|login| !login.is_empty()),
            created_at: issue.created_at,
            closed_at: issue.closed_at,
            url: issue.url,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueComment {
    pub author: String,
    pub body: String,
    pub created_at: String,
    pub url: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueDetailOutput {
    #[serde(flatten)]
    pub summary: IssueSummary,
    pub body: String,
    pub comments: Vec<IssueComment>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueListOutput {
    pub repository: String,
    pub state: String,
    pub issues: Vec<IssueSummary>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueShowOutput {
    pub repository: String,
    pub issue: IssueDetailOutput,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueCreated {
    pub number: u64,
    pub url: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueCreateOutput {
    pub created: bool,
    pub repository: String,
    pub title: String,
    pub body: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<IssueCreated>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueCommentOutput {
    pub commented: bool,
    pub repository: String,
    pub number: u64,
    pub body: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueCloseOutput {
    pub closed: bool,
    pub repository: String,
    pub number: u64,
}

pub fn run(action: Action, room_path: &Path) -> Result<()> {
    let room = Room::open(room_path)?;
    let role_env = env::var_os("ROOMIA_ROLE");
    let value = execute(action, &room, role_env.as_deref())?;
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
}

fn execute(action: Action, room: &Room, role_env: Option<&OsStr>) -> Result<serde_json::Value> {
    match action {
        Action::Commit {
            message,
            staged,
            yes,
            files,
        } => {
            let output = commit_cmd(room, role_env, message.as_deref(), staged, yes, &files)?;
            Ok(serde_json::to_value(output)?)
        }
        Action::Fetch { fast_forward } => {
            let output = fetch_cmd(room, role_env, fast_forward)?;
            Ok(serde_json::to_value(output)?)
        }
        Action::Push { yes } => {
            let output = push_cmd(room, role_env, yes)?;
            Ok(serde_json::to_value(output)?)
        }
        Action::Issue { action } => issue_cmd(room, role_env, action),
    }
}

fn commit_cmd(
    room: &Room,
    role_env: Option<&OsStr>,
    message: Option<&str>,
    staged_only: bool,
    yes: bool,
    files: &[PathBuf],
) -> Result<CommitOutput> {
    if yes {
        check_write_permission(room, role_env, roles::Action::Commit)?;
        let msg = message.context("--message is required when committing with --yes")?;
        ensure!(!msg.trim().is_empty(), "empty commit message");
    }

    let requested = normalize_paths(files)?;
    let current = project_git::working_changes(&room.workspace())?;
    let selected = select_changes(&current, &requested, staged_only)?;
    let plan = commit_plan::prepare(room, &selected)?;

    let tree_oid = plan.tree_oid().to_owned();
    let paths = plan.paths().to_vec();
    let diff = plan.diff().clone();

    if !yes {
        return Ok(CommitOutput {
            committed: false,
            tree_oid,
            paths,
            diff,
            result: None,
        });
    }

    let message = message.context("--message is required when committing with --yes")?;
    let result = commit::execute(room, &plan, message)?;
    Ok(CommitOutput {
        committed: true,
        tree_oid,
        paths,
        diff,
        result: Some(result),
    })
}

fn fetch_cmd(room: &Room, role_env: Option<&OsStr>, fast_forward: bool) -> Result<FetchOutput> {
    if !fast_forward {
        let preview = sync::fetch(&room.workspace())?;
        return Ok(FetchOutput {
            fast_forwarded: false,
            preview,
            head_oid: None,
        });
    }

    check_write_permission(room, role_env, roles::Action::Commit)?;
    let request = WriteRequest::capture(room, &[])?;
    let preview = sync::fetch(&room.workspace())?;
    sync::fast_forward(room, &request, &preview)?;
    let head_oid = Some(preview.upstream_oid.clone());
    Ok(FetchOutput {
        fast_forwarded: true,
        preview,
        head_oid,
    })
}

fn push_cmd(room: &Room, role_env: Option<&OsStr>, yes: bool) -> Result<PushOutput> {
    if yes {
        check_write_permission(room, role_env, roles::Action::Push)?;
    }
    let workspace = room.workspace();
    let preview = project_git::preview_push(&workspace)?;
    if !yes {
        return Ok(PushOutput {
            pushed: false,
            preview,
        });
    }
    project_git::push(&workspace, &preview)?;
    Ok(PushOutput {
        pushed: true,
        preview,
    })
}

trait IssueApi {
    fn repo(&self) -> &str;
    fn list(&self, state: github::State) -> Result<Vec<github::Issue>>;
    fn show(&self, number: u64) -> Result<github::IssueDetail>;
    fn create(&self, title: &str, body: &str) -> Result<github::Created>;
    fn comment(&self, number: u64, body: &str) -> Result<()>;
    fn close(&self, number: u64) -> Result<()>;
}

impl IssueApi for Github {
    fn repo(&self) -> &str {
        Github::repository(self)
    }

    fn list(&self, state: github::State) -> Result<Vec<github::Issue>> {
        Github::list_issues(self, state)
    }

    fn show(&self, number: u64) -> Result<github::IssueDetail> {
        Github::view_issue(self, number)
    }

    fn create(&self, title: &str, body: &str) -> Result<github::Created> {
        Github::create_issue(self, title, body)
    }

    fn comment(&self, number: u64, body: &str) -> Result<()> {
        Github::comment_issue(self, number, body)
    }

    fn close(&self, number: u64) -> Result<()> {
        Github::close_issue(self, number)
    }
}

fn issue_cmd(
    room: &Room,
    role_env: Option<&OsStr>,
    action: IssueAction,
) -> Result<serde_json::Value> {
    if issue_yes(&action) {
        check_write_permission(room, role_env, roles::Action::Push)?;
    }
    validate_issue_action(&action)?;
    let github = resolve_github(&room.workspace())?;
    issue_operation(&github, action)
}

fn issue_yes(action: &IssueAction) -> bool {
    match action {
        IssueAction::Create { yes, .. }
        | IssueAction::Comment { yes, .. }
        | IssueAction::Close { yes, .. } => *yes,
        IssueAction::List { .. } | IssueAction::Show { .. } => false,
    }
}

fn validate_issue_action(action: &IssueAction) -> Result<()> {
    match action {
        IssueAction::List { .. } => {}
        IssueAction::Show { number } => ensure!(*number > 0, "issue number must be positive"),
        IssueAction::Create { title, .. } => ensure!(!title.trim().is_empty(), "empty issue title"),
        IssueAction::Comment { number, body, .. } => {
            ensure!(*number > 0, "issue number must be positive");
            ensure!(!body.trim().is_empty(), "empty comment body");
        }
        IssueAction::Close { number, .. } => ensure!(*number > 0, "issue number must be positive"),
    }
    Ok(())
}

fn issue_operation<A: IssueApi + ?Sized>(
    api: &A,
    action: IssueAction,
) -> Result<serde_json::Value> {
    match action {
        IssueAction::List { state } => {
            let mut issues: Vec<IssueSummary> = api
                .list(state.github())?
                .into_iter()
                .map(IssueSummary::from)
                .collect();
            issues.sort_by(|a, b| (&b.created_at, b.number).cmp(&(&a.created_at, a.number)));
            Ok(serde_json::to_value(IssueListOutput {
                repository: api.repo().to_owned(),
                state: state.as_str().to_owned(),
                issues,
            })?)
        }
        IssueAction::Show { number } => {
            let github::IssueDetail {
                issue,
                body,
                comments,
            } = api.show(number)?;
            let comments = comments
                .into_iter()
                .map(|comment| IssueComment {
                    author: comment
                        .author
                        .map(|author| author.login)
                        .filter(|login| !login.is_empty())
                        .unwrap_or_else(|| "unknown".to_owned()),
                    body: clean_issue_text(comment.body),
                    created_at: comment.created_at,
                    url: comment.url,
                })
                .collect();
            Ok(serde_json::to_value(IssueShowOutput {
                repository: api.repo().to_owned(),
                issue: IssueDetailOutput {
                    summary: IssueSummary::from(issue),
                    body: clean_issue_text(body),
                    comments,
                },
            })?)
        }
        IssueAction::Create {
            title,
            body,
            yes: true,
        } => {
            let (title, body) = create_fields(&title, body.as_deref());
            let created = api.create(&title, &body)?;
            Ok(serde_json::to_value(IssueCreateOutput {
                created: true,
                repository: api.repo().to_owned(),
                title,
                body,
                result: Some(IssueCreated {
                    number: created.number,
                    url: created.html_url,
                }),
            })?)
        }
        IssueAction::Create {
            title,
            body,
            yes: false,
        } => {
            let (title, body) = create_fields(&title, body.as_deref());
            Ok(serde_json::to_value(IssueCreateOutput {
                created: false,
                repository: api.repo().to_owned(),
                title,
                body,
                result: None,
            })?)
        }
        IssueAction::Comment {
            number,
            body,
            yes: true,
        } => {
            api.comment(number, &body)?;
            Ok(serde_json::to_value(IssueCommentOutput {
                commented: true,
                repository: api.repo().to_owned(),
                number,
                body,
            })?)
        }
        IssueAction::Comment {
            number,
            body,
            yes: false,
        } => Ok(serde_json::to_value(IssueCommentOutput {
            commented: false,
            repository: api.repo().to_owned(),
            number,
            body,
        })?),
        IssueAction::Close { number, yes } => {
            if yes {
                api.close(number)?;
            }
            Ok(serde_json::to_value(IssueCloseOutput {
                closed: yes,
                repository: api.repo().to_owned(),
                number,
            })?)
        }
    }
}

fn create_fields(title: &str, body: Option<&str>) -> (String, String) {
    (title.trim().to_owned(), body.unwrap_or_default().to_owned())
}

fn issue_state_label(state: &str) -> String {
    if state.eq_ignore_ascii_case("closed") {
        "closed".to_owned()
    } else {
        "open".to_owned()
    }
}

fn clean_issue_text(text: String) -> String {
    text.replace('\r', "").trim_end().to_owned()
}

const NOT_ON_GITHUB: &str = "This project is not on GitHub: it has no GitHub remote.";

#[derive(Clone, Debug, PartialEq, Eq)]
enum RemoteTarget {
    Repository(String),
    NeedsGh,
    CheckHosts(Vec<(String, String)>),
    NotOnGithub,
}

enum ParsedRemote {
    Direct(String),
    SshAlias,
    OtherHost { host: String, repository: String },
}

fn split_remote_url(url: &str) -> Option<(&str, &str, bool)> {
    if let Some((scheme, rest)) = url.split_once("://") {
        let scheme = scheme.to_ascii_lowercase();
        if scheme == "file" {
            return None;
        }
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        Some((authority, path, scheme.contains("ssh")))
    } else {
        // `user@host:path` is ssh; anything else, a drive letter included, is a local path.
        let (host, path) = url.split_once(':')?;
        if host.len() > 1 && !host.contains(['/', '\\']) {
            Some((host, path, true))
        } else {
            None
        }
    }
}

fn parse_remote_url(url: &str) -> Option<ParsedRemote> {
    let (authority, path, ssh) = split_remote_url(url)?;
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let host = host.split(':').next().unwrap_or(host).to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    // A dotless ssh host is an alias from the ssh config, which only `gh` resolves.
    if ssh && !host.contains('.') {
        return Some(ParsedRemote::SshAlias);
    }
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let (owner, repo) = path.split_once('/')?;
    if repo.contains('/') {
        return None;
    }
    let valid = |part: &str| {
        !part.is_empty()
            && !matches!(part, "." | "..")
            && !part.starts_with('-')
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    };
    if !valid(owner) || !valid(repo) {
        return None;
    }
    if matches!(
        host.as_str(),
        "github.com" | "ssh.github.com" | "www.github.com"
    ) {
        Some(ParsedRemote::Direct(format!("{owner}/{repo}")))
    } else if host.contains("github") || host.ends_with(".ghe.com") {
        Some(ParsedRemote::Direct(format!("{host}/{owner}/{repo}")))
    } else {
        let repository = format!("{host}/{owner}/{repo}");
        Some(ParsedRemote::OtherHost { host, repository })
    }
}

fn remote_target(remotes: &str) -> RemoteTarget {
    let mut best_direct: Option<(u8, String)> = None;
    let mut ssh_alias = false;
    let mut others: Vec<(u8, String, String)> = Vec::new();
    for line in remotes.lines() {
        let mut parts = line.split_whitespace();
        let (Some(name), Some(url)) = (parts.next(), parts.next()) else {
            continue;
        };
        let push_penalty = u8::from(parts.next() == Some("(push)"));
        let name_rank = if name == "origin" { 0 } else { 2 };
        let rank = name_rank + push_penalty;
        match parse_remote_url(url) {
            Some(ParsedRemote::Direct(repo)) => {
                if best_direct
                    .as_ref()
                    .is_none_or(|(best_rank, _)| rank < *best_rank)
                {
                    best_direct = Some((rank, repo));
                }
            }
            Some(ParsedRemote::SshAlias) => ssh_alias = true,
            Some(ParsedRemote::OtherHost { host, repository }) => {
                others.push((rank, host, repository));
            }
            None => {}
        }
    }
    if let Some((_, repo)) = best_direct {
        return RemoteTarget::Repository(repo);
    }
    if ssh_alias {
        return RemoteTarget::NeedsGh;
    }
    if others.is_empty() {
        return RemoteTarget::NotOnGithub;
    }
    others.sort_by_key(|(rank, _, _)| *rank);
    let mut candidates = Vec::new();
    for (_, host, repository) in others {
        let candidate = (host, repository);
        if !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    }
    RemoteTarget::CheckHosts(candidates)
}

fn git_remotes(workspace: &Path) -> Option<String> {
    let output = roomia_platform::programs::git()
        .current_dir(workspace)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["remote", "-v"])
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

fn resolve_github(workspace: &Path) -> Result<Github> {
    let Some(remotes) = git_remotes(workspace) else {
        return resolve_github_with_gh(workspace);
    };
    match remote_target(&remotes) {
        RemoteTarget::Repository(repo) => Github::new(&repo),
        RemoteTarget::NeedsGh => resolve_github_with_gh(workspace),
        RemoteTarget::CheckHosts(candidates) => {
            let mut checked = BTreeSet::new();
            for (host, repo) in candidates {
                if checked.insert(host.clone()) && Github::auth_status_host(&host) {
                    return Github::new(&repo);
                }
            }
            bail!(NOT_ON_GITHUB)
        }
        RemoteTarget::NotOnGithub => bail!(NOT_ON_GITHUB),
    }
}

fn resolve_github_with_gh(workspace: &Path) -> Result<Github> {
    let repo = Github::resolve_repository(workspace).with_context(
        || "could not resolve the GitHub repository; check the remote and run gh auth login",
    )?;
    Github::new(&repo)
}

fn check_write_permission(
    room: &Room,
    role_env: Option<&OsStr>,
    action: roles::Action,
) -> Result<()> {
    let Some(raw_role) = role_env else {
        return Ok(());
    };
    let role_name = raw_role
        .to_str()
        .context("ROOMIA_ROLE is not valid UTF-8; write refused")?;
    let policy = roles::Policy::load(room)?;
    let role: roles::Role = role_name.parse()?;
    ensure!(
        policy.enabled(role),
        "called agent role {role_name:?} is disabled in this room"
    );
    ensure!(
        policy.of(role).can.contains(&action),
        "called agent role {role_name:?} is not allowed to {} in this room",
        action_label(action)
    );
    Ok(())
}

fn action_label(action: roles::Action) -> &'static str {
    match action {
        roles::Action::Edit => "edit",
        roles::Action::Commit => "write local Git history",
        roles::Action::Push => "push",
    }
}

fn normalize_paths(files: &[PathBuf]) -> Result<BTreeSet<PathBuf>> {
    ensure!(!files.is_empty(), "select at least one file");
    let mut normalized = BTreeSet::new();
    for file in files {
        ensure!(!file.as_os_str().is_empty(), "path must not be empty");
        let mut clean = PathBuf::new();
        for component in file.components() {
            match component {
                Component::Normal(part) => clean.push(part),
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    bail!(
                        "path must be relative to the repository root: {}",
                        file.display()
                    );
                }
            }
        }
        ensure!(
            !clean.as_os_str().is_empty(),
            "select files, not the whole repository"
        );
        normalized.insert(clean);
    }
    Ok(normalized)
}

fn row_matches(row: &WorkingChange, requested: &BTreeSet<PathBuf>) -> bool {
    requested.contains(&row.path)
        || (row.status == FileStatus::Renamed
            && row
                .old_path
                .as_ref()
                .is_some_and(|old| requested.contains(old)))
}

fn select_changes(
    current: &WorkingTreeChanges,
    requested: &BTreeSet<PathBuf>,
    staged_only: bool,
) -> Result<WorkingTreeChanges> {
    for conflict in &current.conflicts {
        if row_matches(conflict, requested) {
            bail!("cannot commit conflicted path: {}", conflict.path.display());
        }
    }

    let staged: Vec<_> = current
        .staged
        .iter()
        .filter(|row| row_matches(row, requested))
        .cloned()
        .collect();
    let unstaged: Vec<_> = if staged_only {
        Vec::new()
    } else {
        current
            .unstaged
            .iter()
            .filter(|row| row_matches(row, requested))
            .cloned()
            .collect()
    };

    for path in requested {
        let matched = staged.iter().chain(unstaged.iter()).any(|row| {
            row.path == *path
                || (row.status == FileStatus::Renamed && row.old_path.as_deref() == Some(path))
        });
        ensure!(
            matched,
            "no {} change found for {}",
            if staged_only {
                "staged"
            } else {
                "working tree"
            },
            path.display()
        );
    }

    Ok(WorkingTreeChanges {
        staged,
        unstaged,
        conflicts: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, fs, process::Command};

    use clap::Parser;
    use roomia_core::TestStateHome;

    use super::*;

    #[derive(Parser)]
    struct TestCli {
        #[command(subcommand)]
        action: Action,
    }

    fn git(root: &Path, args: &[&str]) -> Result<String> {
        let output = Command::new(roomia_core::test_git_program())
            .current_dir(root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", roomia_platform::dirs::null_device())
            .args([
                "-c",
                "user.name=Ada",
                "-c",
                "user.email=ada@example.test",
                "-c",
                "commit.gpgSign=false",
            ])
            .args(args)
            .output()
            .context("run git")?;
        ensure!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    struct RepoFixture {
        _temp: tempfile::TempDir,
        _state: TestStateHome,
        project: PathBuf,
        other: PathBuf,
        room: Room,
    }

    impl RepoFixture {
        fn new() -> Result<Self> {
            let temp = tempfile::tempdir()?;
            let base = roomia_platform::fs::canonicalize(temp.path())?;
            let state = TestStateHome::set(base.join("state"));
            let other = base.join("other");
            let project = base.join("project");

            git(&base, &["init", "-q", "--bare", "-b", "main", "origin"])?;
            git(&base, &["clone", "-q", "origin", "other"])?;
            git(&other, &["symbolic-ref", "HEAD", "refs/heads/main"])?;
            fs::write(other.join("base.txt"), "base\n")?;
            git(&other, &["add", "base.txt"])?;
            git(&other, &["commit", "-qm", "initial"])?;
            git(&other, &["push", "-q", "origin", "main"])?;

            git(&base, &["clone", "-q", "origin", "project"])?;
            git(&project, &["config", "user.name", "Ada"])?;
            git(&project, &["config", "user.email", "ada@example.test"])?;
            git(&project, &["config", "commit.gpgSign", "false"])?;
            let room = Room::init_with_workspace(base.join("room"), Some(&project))?;
            Ok(Self {
                _temp: temp,
                _state: state,
                project,
                other,
                room,
            })
        }

        fn push_from_other(&self, file: &str, content: &str, msg: &str) -> Result<String> {
            fs::write(self.other.join(file), content)?;
            git(&self.other, &["add", file])?;
            git(&self.other, &["commit", "-qm", msg])?;
            git(&self.other, &["push", "-q", "origin", "main"])?;
            git(&self.other, &["rev-parse", "HEAD"])
        }
    }

    #[test]
    fn commit_preview_and_execute_selected_files_only() -> Result<()> {
        let fixture = RepoFixture::new()?;
        let initial_head = git(&fixture.project, &["rev-parse", "HEAD"])?;

        fs::write(fixture.project.join("chosen.txt"), "staged\n")?;
        fs::write(fixture.project.join("other.txt"), "leave out\n")?;
        git(&fixture.project, &["add", "chosen.txt"])?;
        fs::write(fixture.project.join("chosen.txt"), "working\n")?;

        // Preview without --yes leaves HEAD untouched and returns JSON diff.
        let preview_val = execute(
            Action::Commit {
                message: None,
                staged: true,
                yes: false,
                files: vec![PathBuf::from("./chosen.txt")],
            },
            &fixture.room,
            None,
        )?;
        let preview: CommitOutput = serde_json::from_value(preview_val)?;
        assert!(!preview.committed);
        assert!(preview.result.is_none());
        assert_eq!(preview.paths, vec![PathBuf::from("chosen.txt")]);
        assert!(preview.diff.text.contains("+staged"));
        assert!(!preview.diff.text.contains("working"));
        assert_eq!(git(&fixture.project, &["rev-parse", "HEAD"])?, initial_head);

        // --yes without --message is refused.
        assert!(
            execute(
                Action::Commit {
                    message: None,
                    staged: true,
                    yes: true,
                    files: vec![PathBuf::from("chosen.txt")],
                },
                &fixture.room,
                None,
            )
            .is_err()
        );

        // --yes with --staged commits only the staged version and keeps other.txt untouched.
        let commit_val = execute(
            Action::Commit {
                message: Some("add chosen".into()),
                staged: true,
                yes: true,
                files: vec![PathBuf::from("chosen.txt")],
            },
            &fixture.room,
            None,
        )?;
        let committed: CommitOutput = serde_json::from_value(commit_val)?;
        assert!(committed.committed);
        let result = committed.result.expect("commit result");
        assert_eq!(result.parent_oid.as_deref(), Some(initial_head.as_str()));
        assert_eq!(git(&fixture.project, &["rev-parse", "HEAD"])?, result.oid);
        assert_eq!(
            git(&fixture.project, &["show", "HEAD:chosen.txt"])?,
            "staged"
        );
        assert_eq!(
            fs::read_to_string(fixture.project.join("chosen.txt"))?,
            "working\n"
        );
        assert_eq!(
            fs::read_to_string(fixture.project.join("other.txt"))?,
            "leave out\n"
        );
        Ok(())
    }

    #[test]
    fn fetch_preview_and_explicit_fast_forward() -> Result<()> {
        let fixture = RepoFixture::new()?;
        let initial_head = git(&fixture.project, &["rev-parse", "HEAD"])?;
        let remote_head = fixture.push_from_other("base.txt", "updated\n", "remote update")?;

        // Plain fetch updates tracking ref only and does not move HEAD.
        let fetch_val = execute(
            Action::Fetch {
                fast_forward: false,
            },
            &fixture.room,
            None,
        )?;
        let fetched: FetchOutput = serde_json::from_value(fetch_val)?;
        assert!(!fetched.fast_forwarded);
        assert!(fetched.head_oid.is_none());
        assert_eq!(fetched.preview.ahead, 0);
        assert_eq!(fetched.preview.behind, 1);
        assert_eq!(fetched.preview.upstream_oid, remote_head);
        assert_eq!(git(&fixture.project, &["rev-parse", "HEAD"])?, initial_head);

        // Explicit --fast-forward moves HEAD to the fetched upstream.
        let ff_val = execute(Action::Fetch { fast_forward: true }, &fixture.room, None)?;
        let ff: FetchOutput = serde_json::from_value(ff_val)?;
        assert!(ff.fast_forwarded);
        assert_eq!(ff.head_oid.as_deref(), Some(remote_head.as_str()));
        assert_eq!(git(&fixture.project, &["rev-parse", "HEAD"])?, remote_head);
        assert_eq!(
            fs::read_to_string(fixture.project.join("base.txt"))?.replace("\r\n", "\n"),
            "updated\n"
        );
        Ok(())
    }

    #[test]
    fn push_preview_and_execute_without_force() -> Result<()> {
        let fixture = RepoFixture::new()?;
        let initial_head = git(&fixture.project, &["rev-parse", "HEAD"])?;
        fs::write(fixture.project.join("base.txt"), "local\n")?;
        git(&fixture.project, &["add", "base.txt"])?;
        git(&fixture.project, &["commit", "-qm", "local change"])?;
        let local_head = git(&fixture.project, &["rev-parse", "HEAD"])?;

        // Preview shows destination and commits without pushing.
        let preview_val = execute(Action::Push { yes: false }, &fixture.room, None)?;
        let preview: PushOutput = serde_json::from_value(preview_val)?;
        assert!(!preview.pushed);
        assert_eq!(preview.preview.branch, "main");
        assert_eq!(preview.preview.remote, "origin");
        assert_eq!(preview.preview.destination, "refs/heads/main");
        assert_eq!(preview.preview.commits.len(), 1);
        assert_eq!(preview.preview.commits[0].subject, "local change");
        assert_eq!(
            git(&fixture.other, &["ls-remote", "origin", "refs/heads/main"])?
                .split_whitespace()
                .next(),
            Some(initial_head.as_str())
        );

        // Execute with --yes pushes the previewed commit.
        let pushed_val = execute(Action::Push { yes: true }, &fixture.room, None)?;
        let pushed: PushOutput = serde_json::from_value(pushed_val)?;
        assert!(pushed.pushed);
        assert_eq!(pushed.preview.head, local_head);
        assert_eq!(
            git(&fixture.other, &["ls-remote", "origin", "refs/heads/main"])?
                .split_whitespace()
                .next(),
            Some(local_head.as_str())
        );

        // Force flags are not accepted by the CLI parser.
        assert!(TestCli::try_parse_from(["project", "push", "--force"]).is_err());
        assert!(TestCli::try_parse_from(["project", "push", "-f"]).is_err());
        Ok(())
    }

    #[test]
    fn called_agents_are_refused_writes_but_allowed_previews() -> Result<()> {
        let fixture = RepoFixture::new()?;
        let initial_head = git(&fixture.project, &["rev-parse", "HEAD"])?;
        let remote_head = fixture.push_from_other("remote.txt", "r\n", "remote")?;
        fs::write(fixture.project.join("local.txt"), "l\n")?;

        for role in ["intern", "junior", "senior", "unknown"] {
            let role_os = Some(OsStr::new(role));

            let err = execute(
                Action::Commit {
                    message: Some("blocked".into()),
                    staged: false,
                    yes: true,
                    files: vec![PathBuf::from("local.txt")],
                },
                &fixture.room,
                role_os,
            )
            .unwrap_err();
            assert!(
                err.to_string().contains("not allowed")
                    || err.to_string().contains("unknown called role")
                    || err.to_string().contains("disabled"),
                "unexpected commit error for {role}: {err:#}"
            );

            assert!(execute(Action::Fetch { fast_forward: true }, &fixture.room, role_os).is_err());
            assert!(execute(Action::Push { yes: true }, &fixture.room, role_os).is_err());
        }

        // Previews are still allowed for called agents.
        let senior = Some(OsStr::new("senior"));
        let commit_preview: CommitOutput = serde_json::from_value(execute(
            Action::Commit {
                message: None,
                staged: false,
                yes: false,
                files: vec![PathBuf::from("local.txt")],
            },
            &fixture.room,
            senior,
        )?)?;
        assert!(!commit_preview.committed);

        let fetch_preview: FetchOutput = serde_json::from_value(execute(
            Action::Fetch {
                fast_forward: false,
            },
            &fixture.room,
            senior,
        )?)?;
        assert!(!fetch_preview.fast_forwarded);
        assert_eq!(fetch_preview.preview.upstream_oid, remote_head);

        // HEAD never moved.
        assert_eq!(git(&fixture.project, &["rev-parse", "HEAD"])?, initial_head);
        Ok(())
    }

    fn parse_issue(args: &[&str]) -> IssueAction {
        let cli = TestCli::try_parse_from(args.iter().copied()).expect("parse issue command");
        match cli.action {
            Action::Issue { action } => action,
            _ => panic!("expected issue subcommand"),
        }
    }

    #[test]
    fn issue_commands_parse() {
        match parse_issue(&["project", "issue", "list"]) {
            IssueAction::List { state } => assert_eq!(state, IssueStateArg::All),
            _ => panic!("expected issue list"),
        }
        match parse_issue(&["project", "issue", "list", "--state", "closed"]) {
            IssueAction::List { state } => assert_eq!(state, IssueStateArg::Closed),
            _ => panic!("expected issue list"),
        }
        match parse_issue(&["project", "issue", "show", "42"]) {
            IssueAction::Show { number } => assert_eq!(number, 42),
            _ => panic!("expected issue show"),
        }
        match parse_issue(&[
            "project", "issue", "create", "--title", "Bug", "--body", "Details",
        ]) {
            IssueAction::Create { title, body, yes } => {
                assert_eq!(title, "Bug");
                assert_eq!(body.as_deref(), Some("Details"));
                assert!(!yes);
            }
            _ => panic!("expected issue create"),
        }
        match parse_issue(&["project", "issue", "create", "--title", "Bug", "--yes"]) {
            IssueAction::Create { title, body, yes } => {
                assert_eq!(title, "Bug");
                assert!(body.is_none());
                assert!(yes);
            }
            _ => panic!("expected issue create"),
        }
        match parse_issue(&[
            "project",
            "issue",
            "comment",
            "7",
            "--body",
            "Looks good",
            "--yes",
        ]) {
            IssueAction::Comment { number, body, yes } => {
                assert_eq!(number, 7);
                assert_eq!(body, "Looks good");
                assert!(yes);
            }
            _ => panic!("expected issue comment"),
        }
        match parse_issue(&["project", "issue", "close", "7", "--yes"]) {
            IssueAction::Close { number, yes } => {
                assert_eq!(number, 7);
                assert!(yes);
            }
            _ => panic!("expected issue close"),
        }
        assert!(
            TestCli::try_parse_from(["project", "issue", "list", "--state", "merged"]).is_err()
        );
        assert!(TestCli::try_parse_from(["project", "issue", "create", "--yes"]).is_err());
    }

    #[test]
    fn issue_remote_targets_are_resolved_without_gh_when_named() {
        for url in [
            "https://github.com/example/project.git",
            "https://token@github.com/example/project.git",
            "git@github.com:example/project.git",
            "ssh://git@ssh.github.com:443/example/project.git",
        ] {
            let remotes = format!("origin\t{url} (fetch)\norigin\t{url} (push)\n");
            assert_eq!(
                remote_target(&remotes),
                RemoteTarget::Repository("example/project".to_owned()),
                "{url}"
            );
        }
        assert_eq!(
            remote_target("origin\thttps://acme.ghe.com/example/project (fetch)\n"),
            RemoteTarget::Repository("acme.ghe.com/example/project".to_owned())
        );
        let multi = "upstream\thttps://github.com/org/main.git (fetch)\n\
                     origin\thttps://github.com/me/fork.git (fetch)\n";
        assert_eq!(
            remote_target(multi),
            RemoteTarget::Repository("me/fork".to_owned())
        );
        assert_eq!(
            remote_target("origin\tgit@work:example/project.git (fetch)\n"),
            RemoteTarget::NeedsGh
        );
        assert_eq!(
            remote_target("origin\thttps://gitlab.com/example/project.git (fetch)\n"),
            RemoteTarget::CheckHosts(vec![(
                "gitlab.com".to_owned(),
                "gitlab.com/example/project".to_owned()
            )])
        );
        assert_eq!(
            remote_target("origin\t/srv/project.git (fetch)\n"),
            RemoteTarget::NotOnGithub
        );
        assert_eq!(remote_target(""), RemoteTarget::NotOnGithub);
    }

    struct FakeIssueApi {
        repository: String,
        calls: RefCell<Vec<String>>,
        issues: RefCell<Vec<github::Issue>>,
        detail: RefCell<Option<github::IssueDetail>>,
        created: RefCell<Option<github::Created>>,
    }

    impl FakeIssueApi {
        fn new() -> Self {
            Self {
                repository: "example/project".to_owned(),
                calls: RefCell::new(Vec::new()),
                issues: RefCell::new(Vec::new()),
                detail: RefCell::new(None),
                created: RefCell::new(None),
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.borrow().clone()
        }
    }

    impl IssueApi for FakeIssueApi {
        fn repo(&self) -> &str {
            &self.repository
        }

        fn list(&self, state: github::State) -> Result<Vec<github::Issue>> {
            let state = match state {
                github::State::Open => "open",
                github::State::Closed => "closed",
                github::State::All => "all",
            };
            self.calls.borrow_mut().push(format!("list:{state}"));
            Ok(std::mem::take(&mut *self.issues.borrow_mut()))
        }

        fn show(&self, number: u64) -> Result<github::IssueDetail> {
            self.calls.borrow_mut().push(format!("show:{number}"));
            self.detail
                .borrow_mut()
                .take()
                .ok_or_else(|| anyhow::anyhow!("missing fake issue detail"))
        }

        fn create(&self, title: &str, body: &str) -> Result<github::Created> {
            self.calls
                .borrow_mut()
                .push(format!("create:{title}:{body}"));
            self.created
                .borrow_mut()
                .take()
                .ok_or_else(|| anyhow::anyhow!("missing fake created issue"))
        }

        fn comment(&self, number: u64, body: &str) -> Result<()> {
            self.calls
                .borrow_mut()
                .push(format!("comment:{number}:{body}"));
            Ok(())
        }

        fn close(&self, number: u64) -> Result<()> {
            self.calls.borrow_mut().push(format!("close:{number}"));
            Ok(())
        }
    }

    fn raw_issue(
        number: u64,
        title: &str,
        state: &str,
        created_at: &str,
        closed_at: Option<&str>,
        labels: &[&str],
        author: Option<&str>,
    ) -> github::Issue {
        github::Issue {
            number,
            title: title.to_owned(),
            state: state.to_owned(),
            labels: labels
                .iter()
                .map(|name| github::Label {
                    name: (*name).to_owned(),
                })
                .collect(),
            author: author.map(|login| github::Author {
                login: login.to_owned(),
            }),
            created_at: created_at.to_owned(),
            closed_at: closed_at.map(str::to_owned),
            url: format!("https://github.com/example/project/issues/{number}"),
        }
    }

    #[test]
    fn issue_list_and_show_use_typed_github_results() -> Result<()> {
        let api = FakeIssueApi::new();
        *api.issues.borrow_mut() = vec![
            raw_issue(
                3,
                "Older open bug",
                "OPEN",
                "2026-01-01T10:00:00Z",
                None,
                &["bug"],
                Some("ada"),
            ),
            raw_issue(
                9,
                "Newest closed",
                "CLOSED",
                "2026-03-01T10:00:00Z",
                Some("2026-03-02T10:00:00Z"),
                &["ui", "bug"],
                None,
            ),
        ];

        let list: IssueListOutput = serde_json::from_value(issue_operation(
            &api,
            IssueAction::List {
                state: IssueStateArg::All,
            },
        )?)?;
        assert_eq!(list.repository, "example/project");
        assert_eq!(list.state, "all");
        let numbers: Vec<u64> = list.issues.iter().map(|issue| issue.number).collect();
        assert_eq!(numbers, [9, 3]);
        assert_eq!(list.issues[0].state, "closed");
        assert_eq!(list.issues[0].labels, ["ui", "bug"]);
        assert_eq!(
            list.issues[0].closed_at.as_deref(),
            Some("2026-03-02T10:00:00Z")
        );
        assert_eq!(list.issues[1].labels, ["bug"]);
        assert_eq!(list.issues[1].author.as_deref(), Some("ada"));
        assert_eq!(api.calls(), ["list:all"]);

        let open: IssueListOutput = serde_json::from_value(issue_operation(
            &api,
            IssueAction::List {
                state: IssueStateArg::Open,
            },
        )?)?;
        assert_eq!(open.state, "open");
        assert!(open.issues.is_empty());

        *api.detail.borrow_mut() = Some(github::IssueDetail {
            issue: raw_issue(
                5,
                "Bug",
                "OPEN",
                "2026-02-01T10:00:00Z",
                None,
                &[],
                Some("ada"),
            ),
            body: "Line one\r\nLine two\r\n".to_owned(),
            comments: vec![
                github::Comment {
                    author: Some(github::Author {
                        login: "bob".to_owned(),
                    }),
                    body: "Seen\r\n".to_owned(),
                    created_at: "2026-02-02T00:00:00Z".to_owned(),
                    url: "https://github.com/example/project/issues/5#issuecomment-1".to_owned(),
                },
                github::Comment {
                    author: None,
                    body: "Gone".to_owned(),
                    created_at: "2026-02-03T00:00:00Z".to_owned(),
                    url: String::new(),
                },
            ],
        });
        let shown: IssueShowOutput =
            serde_json::from_value(issue_operation(&api, IssueAction::Show { number: 5 })?)?;
        assert_eq!(shown.repository, "example/project");
        assert_eq!(shown.issue.summary.number, 5);
        assert_eq!(shown.issue.summary.title, "Bug");
        assert_eq!(shown.issue.body, "Line one\nLine two");
        assert_eq!(shown.issue.comments.len(), 2);
        assert_eq!(shown.issue.comments[0].author, "bob");
        assert_eq!(shown.issue.comments[0].body, "Seen");
        assert_eq!(shown.issue.comments[1].author, "unknown");
        assert_eq!(api.calls(), ["list:all", "list:open", "show:5"]);
        Ok(())
    }

    #[test]
    fn issue_writes_preview_and_execute_only_with_yes() -> Result<()> {
        let api = FakeIssueApi::new();
        *api.created.borrow_mut() = Some(github::Created {
            number: 12,
            html_url: "https://github.com/example/project/issues/12".to_owned(),
        });

        let preview: IssueCreateOutput = serde_json::from_value(issue_operation(
            &api,
            IssueAction::Create {
                title: "  Bug  ".to_owned(),
                body: Some("Body".to_owned()),
                yes: false,
            },
        )?)?;
        assert!(!preview.created);
        assert_eq!(preview.repository, "example/project");
        assert_eq!(preview.title, "Bug");
        assert_eq!(preview.body, "Body");
        assert!(preview.result.is_none());
        assert!(api.calls().is_empty());

        let created: IssueCreateOutput = serde_json::from_value(issue_operation(
            &api,
            IssueAction::Create {
                title: "  Bug  ".to_owned(),
                body: Some("Body".to_owned()),
                yes: true,
            },
        )?)?;
        assert!(created.created);
        let result = created.result.expect("created issue");
        assert_eq!(result.number, 12);
        assert_eq!(result.url, "https://github.com/example/project/issues/12");
        assert_eq!(api.calls(), ["create:Bug:Body"]);

        let preview: IssueCommentOutput = serde_json::from_value(issue_operation(
            &api,
            IssueAction::Comment {
                number: 7,
                body: "Looks good".to_owned(),
                yes: false,
            },
        )?)?;
        assert!(!preview.commented);
        assert_eq!(preview.number, 7);
        assert_eq!(preview.body, "Looks good");
        assert_eq!(api.calls(), ["create:Bug:Body"]);

        let commented: IssueCommentOutput = serde_json::from_value(issue_operation(
            &api,
            IssueAction::Comment {
                number: 7,
                body: "Looks good".to_owned(),
                yes: true,
            },
        )?)?;
        assert!(commented.commented);
        assert_eq!(api.calls(), ["create:Bug:Body", "comment:7:Looks good"]);

        let preview: IssueCloseOutput = serde_json::from_value(issue_operation(
            &api,
            IssueAction::Close {
                number: 7,
                yes: false,
            },
        )?)?;
        assert!(!preview.closed);
        assert_eq!(preview.number, 7);
        assert_eq!(api.calls(), ["create:Bug:Body", "comment:7:Looks good"]);

        let closed: IssueCloseOutput = serde_json::from_value(issue_operation(
            &api,
            IssueAction::Close {
                number: 7,
                yes: true,
            },
        )?)?;
        assert!(closed.closed);
        assert_eq!(
            api.calls(),
            ["create:Bug:Body", "comment:7:Looks good", "close:7"]
        );
        Ok(())
    }

    #[test]
    fn issue_called_agents_are_refused_writes_but_allowed_previews() -> Result<()> {
        let fixture = RepoFixture::new()?;
        git(
            &fixture.project,
            &[
                "remote",
                "add",
                "github",
                "https://github.com/example/project.git",
            ],
        )?;

        for role in ["intern", "junior", "senior", "unknown"] {
            let role_os = Some(OsStr::new(role));
            for action in [
                IssueAction::Create {
                    title: "Bug".to_owned(),
                    body: None,
                    yes: true,
                },
                IssueAction::Comment {
                    number: 1,
                    body: "Hi".to_owned(),
                    yes: true,
                },
                IssueAction::Close {
                    number: 1,
                    yes: true,
                },
            ] {
                let err = execute(Action::Issue { action }, &fixture.room, role_os).unwrap_err();
                assert!(
                    err.to_string().contains("not allowed")
                        || err.to_string().contains("unknown called role")
                        || err.to_string().contains("disabled"),
                    "unexpected issue write error for {role}: {err:#}"
                );
            }
        }

        let preview: IssueCloseOutput = serde_json::from_value(execute(
            Action::Issue {
                action: IssueAction::Close {
                    number: 1,
                    yes: false,
                },
            },
            &fixture.room,
            Some(OsStr::new("senior")),
        )?)?;
        assert!(!preview.closed);
        assert_eq!(preview.repository, "example/project");
        assert_eq!(preview.number, 1);
        Ok(())
    }

    #[test]
    fn issue_previews_resolve_the_github_remote_without_writing() -> Result<()> {
        let fixture = RepoFixture::new()?;
        git(
            &fixture.project,
            &[
                "remote",
                "add",
                "github",
                "https://github.com/example/project.git",
            ],
        )?;
        let github = resolve_github(&fixture.room.workspace())?;
        assert_eq!(github.repository(), "example/project");

        let preview: IssueCreateOutput = serde_json::from_value(execute(
            Action::Issue {
                action: IssueAction::Create {
                    title: "  Bug report  ".to_owned(),
                    body: Some("Details".to_owned()),
                    yes: false,
                },
            },
            &fixture.room,
            Some(OsStr::new("senior")),
        )?)?;
        assert!(!preview.created);
        assert_eq!(preview.repository, "example/project");
        assert_eq!(preview.title, "Bug report");
        assert_eq!(preview.body, "Details");
        assert!(preview.result.is_none());
        Ok(())
    }

    #[test]
    fn issue_writes_validate_title_comment_body_and_number() -> Result<()> {
        let fixture = RepoFixture::new()?;
        let err = execute(
            Action::Issue {
                action: IssueAction::Create {
                    title: "   ".to_owned(),
                    body: None,
                    yes: false,
                },
            },
            &fixture.room,
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("empty issue title"));

        let err = execute(
            Action::Issue {
                action: IssueAction::Comment {
                    number: 1,
                    body: " \n ".to_owned(),
                    yes: false,
                },
            },
            &fixture.room,
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("empty comment body"));

        let err = execute(
            Action::Issue {
                action: IssueAction::Show { number: 0 },
            },
            &fixture.room,
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("positive"));
        Ok(())
    }
}
