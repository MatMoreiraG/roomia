//! State of the Project tab's Issues sub-tab, pure: the JSON `gh` prints, the work state read
//! from commit messages, the filters and the one-line reasons for a failed `gh` call. The view
//! runs `gh` and git; nothing here does I/O and nothing is written back to GitHub.

use std::{
    collections::{BTreeSet, HashSet},
    time::Duration,
};

use serde::Deserialize;

/// How many issues one refresh asks `gh` for.
pub const LIMIT: usize = 300;

/// Data older than this is read again when the sub-tab is opened.
pub const MAX_AGE: Duration = Duration::from_secs(2 * 60);

/// The Project tab's six sub-tabs, in the order of the approved mockup.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProjectSub {
    #[default]
    Files,
    Changes,
    Issues,
    Prs,
    Ci,
    Commits,
}

impl ProjectSub {
    pub const ALL: [ProjectSub; 6] = [
        ProjectSub::Files,
        ProjectSub::Changes,
        ProjectSub::Issues,
        ProjectSub::Prs,
        ProjectSub::Ci,
        ProjectSub::Commits,
    ];
}

/// Whether opening the sub-tab reads again. `age` is `None` when nothing was read yet.
pub fn stale(age: Option<Duration>) -> bool {
    age.is_none_or(|age| age > MAX_AGE)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IssueState {
    Open,
    Closed,
}

impl IssueState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Issue {
    pub number: u64,
    pub title: String,
    pub state: IssueState,
    pub labels: Vec<String>,
    /// RFC 3339 in UTC, as `gh` prints it, so text order is time order.
    pub created_at: String,
    pub closed_at: Option<String>,
    pub url: String,
}

#[derive(Deserialize)]
struct RawLabel {
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawIssue {
    number: u64,
    title: String,
    state: String,
    #[serde(default)]
    labels: Vec<RawLabel>,
    created_at: String,
    closed_at: Option<String>,
    url: String,
}

/// `gh issue list --json number,title,state,labels,createdAt,closedAt,url`, newest first.
pub fn parse_issues(json: &[u8]) -> Result<Vec<Issue>, String> {
    let raw: Vec<RawIssue> = serde_json::from_slice(json)
        .map_err(|error| format!("Could not read gh's issue list: {error}"))?;
    let mut issues: Vec<Issue> = raw
        .into_iter()
        .map(|raw| Issue {
            number: raw.number,
            title: raw.title,
            state: if raw.state.eq_ignore_ascii_case("closed") {
                IssueState::Closed
            } else {
                IssueState::Open
            },
            labels: raw.labels.into_iter().map(|label| label.name).collect(),
            created_at: raw.created_at,
            closed_at: raw.closed_at,
            url: raw.url,
        })
        .collect();
    issues.sort_by(|a, b| (&b.created_at, b.number).cmp(&(&a.created_at, a.number)));
    Ok(issues)
}

/// The day of an RFC 3339 time.
pub fn day(time: &str) -> &str {
    time.get(..10).unwrap_or(time)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Comment {
    pub author: String,
    pub created_at: String,
    pub body: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Detail {
    pub body: String,
    pub comments: Vec<Comment>,
}

#[derive(Deserialize)]
struct RawAuthor {
    #[serde(default)]
    login: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawComment {
    author: Option<RawAuthor>,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    body: String,
}

#[derive(Deserialize)]
struct RawDetail {
    #[serde(default)]
    body: String,
    #[serde(default)]
    comments: Vec<RawComment>,
}

/// `gh issue view N --json body,comments`. Carriage returns are dropped.
pub fn parse_detail(json: &[u8]) -> Result<Detail, String> {
    let raw: RawDetail = serde_json::from_slice(json)
        .map_err(|error| format!("Could not read gh's issue: {error}"))?;
    let clean = |text: String| text.replace('\r', "").trim_end().to_owned();
    Ok(Detail {
        body: clean(raw.body),
        comments: raw
            .comments
            .into_iter()
            .map(|comment| Comment {
                author: comment
                    .author
                    .map(|author| author.login)
                    .filter(|login| !login.is_empty())
                    .unwrap_or_else(|| "unknown".to_owned()),
                created_at: comment.created_at,
                body: clean(comment.body),
            })
            .collect(),
    })
}

/// The issue numbers a commit message cites as `#N`. A `#N` glued to a word or a path
/// (`project#1`, `owner/repo#2`) names something else, and so does `#12ab`.
pub fn cited(message: &str) -> Vec<u64> {
    let glued = |ch: char| ch.is_alphanumeric() || matches!(ch, '_' | '-' | '/' | '#' | '&');
    message
        .match_indices('#')
        .filter(|(at, _)| !message[..*at].chars().next_back().is_some_and(glued))
        .filter_map(|(at, _)| {
            let rest = &message[at + 1..];
            let end = rest
                .find(|ch: char| !ch.is_ascii_digit())
                .unwrap_or(rest.len());
            let after = rest[end..].chars().next();
            if after.is_some_and(|ch| ch.is_alphanumeric() || ch == '_') {
                return None;
            }
            rest[..end].parse().ok()
        })
        .collect()
}

/// The issues cited by commits of the current branch.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Cited {
    branch: HashSet<u64>,
    /// Cited by a commit that main reaches too.
    main: HashSet<u64>,
}

impl Cited {
    /// `log` is `git log -z --format=%H%x09%B` of the current branch: one NUL-ended
    /// `sha<TAB>message` record per commit. `on_main` holds the hashes main reaches.
    pub fn read(log: &str, on_main: &HashSet<&str>) -> Self {
        let mut out = Self::default();
        for record in log.split('\0') {
            let Some((sha, message)) = record.split_once('\t') else {
                continue;
            };
            let numbers = cited(message);
            if on_main.contains(sha.trim()) {
                out.main.extend(&numbers);
            }
            out.branch.extend(numbers);
        }
        out
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Work {
    NoCommit,
    /// Open, cited on the current branch, not on main yet.
    Committed,
    /// Open, cited by a commit that main reaches.
    Landed,
    Closed,
}

impl Work {
    pub const ALL: [Work; 4] = [Self::NoCommit, Self::Committed, Self::Landed, Self::Closed];

    pub fn of(issue: &Issue, cited: &Cited) -> Self {
        if issue.state == IssueState::Closed {
            Self::Closed
        } else if cited.main.contains(&issue.number) {
            Self::Landed
        } else if cited.branch.contains(&issue.number) {
            Self::Committed
        } else {
            Self::NoCommit
        }
    }

    /// The word on an issue's row.
    pub fn label(self) -> &'static str {
        match self {
            Self::NoCommit => "no commit",
            Self::Committed => "committed",
            Self::Landed => "on main",
            Self::Closed => "closed",
        }
    }

    /// The choice in the Work filter.
    pub fn choice(self) -> &'static str {
        match self {
            Self::NoCommit => "Open, no commit yet",
            Self::Committed => "Open, committed",
            Self::Landed => "Landed on main",
            Self::Closed => "Closed",
        }
    }
}

/// The filter row. `None` means "all".
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Filters {
    pub state: Option<IssueState>,
    pub category: Option<String>,
    pub work: Option<Work>,
    /// Part of the title, in any case.
    pub text: String,
}

impl Filters {
    /// The positions of the issues that pass every filter, in the list's order.
    pub fn apply(&self, issues: &[Issue], cited: &Cited) -> Vec<usize> {
        let text = self.text.trim().to_lowercase();
        issues
            .iter()
            .enumerate()
            .filter(|(_, issue)| {
                self.state.is_none_or(|state| issue.state == state)
                    && self
                        .category
                        .as_ref()
                        .is_none_or(|wanted| issue.labels.contains(wanted))
                    && self.work.is_none_or(|work| Work::of(issue, cited) == work)
                    && (text.is_empty() || issue.title.to_lowercase().contains(&text))
            })
            .map(|(at, _)| at)
            .collect()
    }
}

/// Every label found, once each, in name order.
pub fn categories(issues: &[Issue]) -> Vec<String> {
    let set: BTreeSet<&String> = issues.iter().flat_map(|issue| &issue.labels).collect();
    set.into_iter().cloned().collect()
}

/// What to say when the repository has no remote on GitHub.
pub const NOT_ON_GITHUB: &str = "This project is not on GitHub: it has no GitHub remote.";

/// Reads `git remote -v`. `None` when some remote is, or may be, on GitHub; otherwise the
/// hosts of the other remotes, which `gh` may still know as GitHub Enterprise.
pub fn other_hosts(remotes: &str) -> Option<Vec<String>> {
    let mut hosts = BTreeSet::new();
    for url in remotes
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1))
    {
        let (authority, ssh) = if let Some((scheme, rest)) = url.split_once("://") {
            if scheme == "file" {
                continue;
            }
            (
                rest.split('/').next().unwrap_or(rest),
                scheme.contains("ssh"),
            )
        } else {
            // `user@host:path` is ssh; anything else, a drive letter included, is a local path.
            match url.split_once(':') {
                Some((host, _)) if host.len() > 1 && !host.contains(['/', '\\']) => (host, true),
                _ => continue,
            }
        };
        let host = authority.rsplit('@').next().unwrap_or(authority);
        let host = host.split(':').next().unwrap_or(host).to_lowercase();
        // A dotless ssh host is an alias from the ssh config, which only `gh` resolves.
        if host.contains("github") || host.ends_with(".ghe.com") || (ssh && !host.contains('.')) {
            return None;
        }
        hosts.insert(host);
    }
    Some(hosts.into_iter().collect())
}

/// Why a `gh` call that ran and failed did so, in one line. The order matters: the message
/// for a remote on another host also mentions `gh auth login`.
pub fn gh_reason(code: Option<i32>, stderr: &str) -> String {
    let text = stderr.to_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|needle| text.contains(needle));
    if has(&[
        "no git remotes found",
        "point to a known github host",
        "not a git repository",
    ]) {
        NOT_ON_GITHUB.to_owned()
    } else if has(&["has disabled issues"]) {
        "Issues are disabled for this repository.".to_owned()
    } else if has(&[
        "error connecting to",
        "check your internet connection",
        "dial tcp",
        "no such host",
        "network is unreachable",
        "connection refused",
        "i/o timeout",
        "tls handshake timeout",
    ]) {
        "Cannot reach GitHub. Check the network and press Refresh.".to_owned()
    } else if code == Some(4) || has(&["gh auth login", "http 401", "bad credentials"]) {
        "gh is not logged in. Run \"gh auth login\" in a terminal, then press Refresh.".to_owned()
    } else {
        let first = stderr
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("no message");
        format!("gh failed: {first}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = r#"[
        {"number":3,"title":"Older open bug","state":"OPEN","createdAt":"2026-01-01T10:00:00Z",
         "closedAt":null,"url":"https://github.com/example/repo/issues/3",
         "labels":[{"id":"a","name":"bug","description":"","color":"d73a4a"}]},
        {"number":9,"title":"Newest feature","state":"OPEN","createdAt":"2026-03-01T10:00:00Z",
         "closedAt":null,"url":"https://github.com/example/repo/issues/9",
         "labels":[{"name":"ui"},{"name":"bug"}]},
        {"number":5,"title":"Done thing","state":"CLOSED","createdAt":"2026-02-01T10:00:00Z",
         "closedAt":"2026-02-02T10:00:00Z","url":"https://github.com/example/repo/issues/5",
         "labels":[]},
        {"number":7,"title":"Half done","state":"OPEN","createdAt":"2026-02-15T10:00:00Z",
         "closedAt":null,"url":"https://github.com/example/repo/issues/7","labels":[]}
    ]"#;

    fn issues() -> Vec<Issue> {
        parse_issues(LIST.as_bytes()).unwrap()
    }

    /// Commit `a1` is on main; `b2` and `c3` are only on the branch.
    fn sample_cited() -> Cited {
        let log = "c3\tWork on the older bug (#3)\n\0\
                   b2\tPolish\n\nRefs #5.\n\0\
                   a1\tMerge the half done thing\n\nFixes #7\n\0";
        Cited::read(log, &HashSet::from(["a1", "zz"]))
    }

    fn numbers(issues: &[Issue], filters: &Filters) -> Vec<u64> {
        filters
            .apply(issues, &sample_cited())
            .into_iter()
            .map(|at| issues[at].number)
            .collect()
    }

    #[test]
    fn parses_the_list_newest_first() {
        let issues = issues();
        let order: Vec<_> = issues.iter().map(|issue| issue.number).collect();
        assert_eq!(order, [9, 7, 5, 3]);
        assert_eq!(issues[0].labels, ["ui", "bug"]);
        assert_eq!(issues[2].state, IssueState::Closed);
        assert_eq!(issues[2].closed_at.as_deref(), Some("2026-02-02T10:00:00Z"));
        assert_eq!(issues[3].closed_at, None);
        assert_eq!(day(&issues[3].created_at), "2026-01-01");
        assert_eq!(categories(&issues), ["bug", "ui"]);
        assert_eq!(parse_issues(b"[]"), Ok(Vec::new()));
        assert!(parse_issues(b"not json").is_err());
    }

    #[test]
    fn parses_the_body_and_comments_of_one_issue() {
        let json = br#"{"body":"Line one\r\nLine two\r\n","comments":[
            {"author":{"login":"someone"},"body":"Seen","createdAt":"2026-01-02T00:00:00Z"},
            {"author":null,"body":"Gone","createdAt":"2026-01-03T00:00:00Z"}]}"#;
        let detail = parse_detail(json).unwrap();
        assert_eq!(detail.body, "Line one\nLine two");
        assert_eq!(detail.comments[0].author, "someone");
        assert_eq!(detail.comments[1].author, "unknown");
        assert_eq!(
            parse_detail(br#"{"body":"","comments":[]}"#),
            Ok(Detail::default())
        );
        assert!(parse_detail(b"[").is_err());
    }

    #[test]
    fn a_commit_cites_only_whole_issue_numbers() {
        assert_eq!(cited("Fix (#92), refs #7.\n\nCloses #3"), [92, 7, 3]);
        assert_eq!(cited("#1 first"), [1]);
        assert_eq!(cited("é #4: ok"), [4]);
        assert!(cited("project#1 owner/repo#2 &#39; ##5 #12ab #6_x # 8 #").is_empty());
    }

    #[test]
    fn work_state_follows_the_branch_and_main() {
        let cited = sample_cited();
        let works: Vec<_> = issues()
            .iter()
            .map(|issue| (issue.number, Work::of(issue, &cited)))
            .collect();
        assert_eq!(
            works,
            [
                (9, Work::NoCommit),
                (7, Work::Landed),
                // A closed issue stays closed whatever cites it.
                (5, Work::Closed),
                (3, Work::Committed),
            ]
        );
        // Without a main branch nothing has landed.
        let log = "a1\tFixes #7\0";
        let unlanded = Cited::read(log, &HashSet::new());
        assert_eq!(Work::of(&issues()[1], &unlanded), Work::Committed);
    }

    #[test]
    fn filters_combine_and_keep_the_order() {
        let issues = issues();
        let all = Filters::default();
        assert_eq!(numbers(&issues, &all), [9, 7, 5, 3]);
        let open = Filters {
            state: Some(IssueState::Open),
            ..all.clone()
        };
        assert_eq!(numbers(&issues, &open), [9, 7, 3]);
        let closed = Filters {
            state: Some(IssueState::Closed),
            ..all.clone()
        };
        assert_eq!(numbers(&issues, &closed), [5]);
        let bug = Filters {
            category: Some("bug".into()),
            ..all.clone()
        };
        assert_eq!(numbers(&issues, &bug), [9, 3]);
        for (work, expected) in Work::ALL.into_iter().zip([9, 3, 7, 5]) {
            let filters = Filters {
                work: Some(work),
                ..all.clone()
            };
            assert_eq!(numbers(&issues, &filters), [expected], "{work:?}");
        }
        let text = Filters {
            text: " DONE ".into(),
            ..all.clone()
        };
        assert_eq!(numbers(&issues, &text), [7, 5]);
        let both = Filters {
            text: "done".into(),
            ..open
        };
        assert_eq!(numbers(&issues, &both), [7]);
    }

    #[test]
    fn opening_reads_again_after_two_minutes() {
        assert!(stale(None));
        assert!(!stale(Some(Duration::from_secs(120))));
        assert!(stale(Some(Duration::from_secs(121))));
    }

    #[test]
    fn only_remotes_off_github_are_named() {
        for url in [
            "https://github.com/example/repo.git",
            "git@github.com:example/repo.git",
            "ssh://git@ssh.github.com:443/example/repo.git",
            "git@work:example/repo.git",
            "https://acme.ghe.com/example/repo",
        ] {
            let remotes = format!("origin\t{url} (fetch)\n");
            assert_eq!(other_hosts(&remotes), None, "{url}");
        }
        assert_eq!(other_hosts(""), Some(Vec::new()));
        let remotes = "a\t/srv/repo.git (fetch)\n\
                       b\tfile:///srv/repo.git (fetch)\n\
                       c\tC:\\repo (fetch)\n\
                       d\thttps://user@GitLab.com:8443/example/repo (fetch)\n\
                       d\thttps://user@GitLab.com:8443/example/repo (push)\n";
        assert_eq!(other_hosts(remotes), Some(vec!["gitlab.com".to_owned()]));
    }

    #[test]
    fn failures_get_one_clear_line() {
        let remote = NOT_ON_GITHUB;
        assert_eq!(gh_reason(Some(1), "no git remotes found\n"), remote);
        assert_eq!(
            gh_reason(
                Some(1),
                "none of the git remotes configured for this repository point to a known GitHub \
                 host. To tell gh about a new GitHub host, please use `gh auth login`"
            ),
            remote
        );
        assert_eq!(
            gh_reason(Some(1), "failed to run git: fatal: not a git repository"),
            remote
        );
        for (code, stderr) in [
            (
                4,
                "To get started with GitHub CLI, please run:  gh auth login",
            ),
            (
                1,
                "HTTP 401: Bad credentials (https://api.github.com/graphql)",
            ),
        ] {
            assert!(gh_reason(Some(code), stderr).contains("not logged in"));
        }
        assert!(
            gh_reason(
                Some(1),
                "error connecting to api.github.com\ncheck your internet connection"
            )
            .starts_with("Cannot reach GitHub")
        );
        assert_eq!(
            gh_reason(Some(1), "the 'example/repo' repository has disabled issues"),
            "Issues are disabled for this repository."
        );
        assert_eq!(
            gh_reason(Some(1), "\nsomething odd\nmore"),
            "gh failed: something odd"
        );
        assert_eq!(gh_reason(None, ""), "gh failed: no message");
    }
}
