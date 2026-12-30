//! Trimmed gh JSON fixtures. No child process or login required.
use super::*;

fn fake(execute: fn(Command) -> Result<Vec<u8>>) -> Github {
    let mut github = Github::new("example/project").unwrap();
    github.execute = execute;
    github
}

fn args(cmd: &Command) -> Vec<&str> {
    cmd.get_args().map(|arg| arg.to_str().unwrap()).collect()
}

#[test]
fn issue_list_and_detail() -> Result<()> {
    let github = fake(|cmd| {
        let args = args(&cmd);
        assert!(args.ends_with(&["--repo", "example/project"]));
        assert!(
            cmd.get_envs()
                .any(|(key, value)| key == "GH_PROMPT_DISABLED" && value == Some("1".as_ref()))
        );
        let issue = r#"{"number":5,"title":"Done thing","state":"CLOSED","createdAt":"2026-02-01T10:00:00Z",
         "closedAt":"2026-02-02T10:00:00Z","url":"https://github.com/example/project/issues/5",
         "labels":[{"name":"bug"}],"author":null,"body":"Details","comments":[
         {"author":null,"body":"Gone","createdAt":"2026-01-03T00:00:00Z","url":"https://github.com/example/project/issues/5#issuecomment-1"}]}"#;
        match args[..] {
            ["issue", "list", "--state", "all", ..] => Ok(format!("[{issue}]").into_bytes()),
            ["issue", "view", "5", ..] => Ok(issue.into()),
            _ => panic!("unexpected issue command"),
        }
    });
    assert_eq!(github.list_issues(State::All)?[0].labels[0].name, "bug");
    let detail = github.view_issue(5)?;
    assert_eq!(detail.issue.number, 5);
    assert!(detail.comments[0].author.is_none());
    Ok(())
}

#[test]
fn explicit_repo_and_literal_fields() -> Result<()> {
    for invalid in [
        "",
        "owner",
        "../repo",
        "owner/..",
        "x/y/z",
        "https://host/r",
        "owner/repo?x",
        "--help/x",
    ] {
        assert!(Github::new(invalid).is_err());
    }
    let github = fake(|cmd| {
        assert_eq!(
            args(&cmd),
            [
                "api",
                "--hostname",
                "github.com",
                "--method",
                "POST",
                "repos/example/project/pulls",
                "--raw-field",
                "base=main",
                "--raw-field",
                "head=feature",
                "--raw-field",
                "title=--admin",
                "--raw-field",
                "body=@file\n--force"
            ]
        );
        Ok(br#"{"number":8,"html_url":"https://github.com/example/project/pull/8"}"#.to_vec())
    });
    assert_eq!(
        github
            .create_pull("main", "feature", "--admin", "@file\n--force")?
            .number,
        8
    );
    Ok(())
}

#[test]
fn enterprise_host_and_resolved_ssh_alias() -> Result<()> {
    let mut ghe = Github::new("acme.ghe.com/example/project")?;
    ghe.execute = |cmd| {
        assert_eq!(
            args(&cmd),
            [
                "issue",
                "list",
                "--state",
                "all",
                "--limit",
                "300",
                "--json",
                ISSUE_FIELDS,
                "--repo",
                "acme.ghe.com/example/project",
            ]
        );
        assert!(
            cmd.get_envs()
                .any(|(key, value)| key == "GH_HOST" && value == Some("acme.ghe.com".as_ref()))
        );
        Ok(b"[]".to_vec())
    };
    assert_eq!(ghe.repository(), "acme.ghe.com/example/project");
    assert!(ghe.list_issues(State::All)?.is_empty());

    let github_target = Github::resolve_repository_with(Path::new("."), |cmd| {
        assert_eq!(args(&cmd), ["repo", "view", "--json", "url"]);
        Ok(br#"{"url":"https://github.com/example/project"}"#.to_vec())
    })?;
    assert_eq!(github_target, "example/project");

    let ghe_target = Github::resolve_repository_with(Path::new("."), |_| {
        Ok(br#"{"url":"https://acme.ghe.com/example/project"}"#.to_vec())
    })?;
    assert_eq!(ghe_target, "acme.ghe.com/example/project");
    Ok(())
}

#[test]
fn pull_checks_and_discussion() -> Result<()> {
    let github = fake(|cmd| {
        match args(&cmd)[..] {
        ["pr","view","8",..]=> Ok(br#"{
          "number":8,"title":"Update","state":"OPEN","url":"https://github.com/example/project/pull/8",
          "isDraft":false,"baseRefName":"main","headRefName":"feature","headRefOid":"0123456789012345678901234567890123456789",
          "updatedAt":"2026-01-01T00:00:00Z","body":"details","mergeable":"MERGEABLE","mergeStateStatus":"BLOCKED",
          "changedFiles":1,"files":[{"path":"lib.rs","additions":1,"deletions":0}],"comments":[],
          "reviews":[{"author":{"login":"reviewer"},"body":"fix","state":"CHANGES_REQUESTED"}],
          "statusCheckRollup":[{"__typename":"CheckRun","status":"IN_PROGRESS","conclusion":"","name":"build"},
          {"__typename":"StatusContext","context":"legacy","state":"SUCCESS","targetUrl":null}]
        }"#.to_vec()),
        ["api",..,"repos/example/project/pulls/8/comments?per_page=100","--paginate","--slurp"]=>Ok(br#"[[{"id":2,"path":"lib.rs","line":null,"body":"fix","user":null,"created_at":"2026-01-01T00:00:00Z","html_url":"https://github.com/example/project/pull/8#discussion_r2"}]]"#.to_vec()),
        _=>panic!("unexpected pull command"),
    }
    });
    let pull = github.view_pull(8)?;
    assert_eq!(pull.files[0].path, "lib.rs");
    assert_eq!(pull.reviews[0].state, "CHANGES_REQUESTED");
    assert!(matches!(
        pull.status_check_rollup[..],
        [Check::CheckRun { .. }, Check::StatusContext { .. }]
    ));
    assert_eq!(github.review_comments(8)?[0].id, 2);
    Ok(())
}

const SHA: &str = "0123456789012345678901234567890123456789";

#[test]
fn changed_head_stops_before_put() {
    let github = fake(|cmd| {
        assert_eq!(
            args(&cmd),
            [
                "pr",
                "view",
                "8",
                "--json",
                "headRefOid",
                "--repo",
                "example/project"
            ]
        );
        Ok(br#"{"headRefOid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#.to_vec())
    });
    assert!(
        github
            .merge_pull(8, SHA, MergeMethod::Merge)
            .unwrap_err()
            .to_string()
            .contains("changed")
    );
}

#[test]
fn merge_is_conditional_and_never_bypasses_rules() -> Result<()> {
    let github = fake(|cmd| match args(&cmd)[..] {
        ["pr", "view", "8", ..] => Ok(format!(r#"{{"headRefOid":"{SHA}"}}"#).into_bytes()),
        [
            "api",
            "--hostname",
            "github.com",
            "--method",
            "PUT",
            "repos/example/project/pulls/8/merge",
            "--raw-field",
            method,
            "--raw-field",
            "sha=0123456789012345678901234567890123456789",
        ] => match method {
            "merge_method=squash" => Ok(br#"{"merged":true,"sha":"abc"}"#.to_vec()),
            "merge_method=merge" => Ok(br#"{"merged":false,"message":"blocked"}"#.to_vec()),
            _ => panic!("unexpected merge method"),
        },
        _ => panic!("unexpected merge command"),
    });
    assert_eq!(github.merge_pull(8, SHA, MergeMethod::Squash)?, "abc");
    assert!(github.merge_pull(8, SHA, MergeMethod::Merge).is_err());
    Ok(())
}

#[test]
fn workflow_jobs_log_and_rerun_scope() -> Result<()> {
    let github = fake(|cmd| {
        match args(&cmd)[..] {
        ["run","list",..]=>Ok(br#"[{"databaseId":42,"number":5,"attempt":1,"displayTitle":"Update","workflowName":"CI","event":"push","headBranch":"main","headSha":"abc","status":"completed","conclusion":"failure","createdAt":"2026-01-01T00:00:00Z","updatedAt":"2026-01-01T00:01:00Z","url":"https://github.com/example/project/actions/runs/42"}]"#.to_vec()),
        ["run","view","42","--json","jobs",..]=>Ok(br#"{"jobs":[{"databaseId":99,"name":"build","status":"completed","conclusion":"failure","steps":[{"name":"compile","number":1,"status":"completed","conclusion":"failure"}],"url":"https://github.com/example/project/actions/runs/42/job/99"}]}"#.to_vec()),
        ["run","view","--job","99","--log-failed",..]=>Ok("error★".into()),
        ["run","rerun","42","--repo","example/project","--failed"]=>Ok(vec![]),
        ["run","rerun","42","--repo","example/project"]=>bail!("all requested"),
        _=>panic!("unexpected workflow command"),
    }
    });
    let run = &github.list_runs()?[0];
    let job = &github.run_jobs(run.database_id)?[0];
    assert_eq!(job.steps[0].name, "compile");
    let log = github.failed_job_log(job.database_id, 6)?;
    assert!(log.truncated);
    assert_eq!(log.text, "error");
    github.rerun(42, Rerun::Failed)?;
    assert!(
        github
            .rerun(42, Rerun::All)
            .unwrap_err()
            .to_string()
            .contains("all requested")
    );
    Ok(())
}

#[test]
fn review_threads_group_replies_and_reply_targets_the_root() -> Result<()> {
    let github = fake(|cmd| match args(&cmd)[..] {
        [
            "api",
            ..,
            "repos/example/project/pulls/8/comments?per_page=100",
            "--paginate",
            "--slurp",
        ] => {
            let comment = |id: u64, reply_to: &str| {
                format!(
                    r#"{{"id":{id},"in_reply_to_id":{reply_to},"path":"lib.rs","line":3,"body":"note","user":null,"created_at":"2026-01-01T00:00:00Z","html_url":"https://github.com/example/project/pull/8"}}"#
                )
            };
            Ok(format!(
                "[[{},{}],[{}]]",
                comment(1, "null"),
                comment(2, "null"),
                comment(3, "1")
            )
            .into_bytes())
        }
        [
            "api",
            "--hostname",
            "github.com",
            "--method",
            "POST",
            "repos/example/project/pulls/8/comments/1/replies",
            "--raw-field",
            "body=@done",
        ] => Ok(b"{}".to_vec()),
        _ => panic!("unexpected review command"),
    });
    let threads = github.review_threads(8)?;
    let ids: Vec<(u64, Vec<u64>)> = threads
        .iter()
        .map(|thread| (thread.root, thread.comments.iter().map(|c| c.id).collect()))
        .collect();
    assert_eq!(ids, [(1, vec![1, 3]), (2, vec![2])]);
    github.reply_to_review(8, threads[0].root, "@done")
}

#[test]
fn diagnostics_do_not_echo_responses() {
    for (message, reason) in [
        ("gh auth login", "not logged"),
        ("no git remotes", "remote"),
        ("protected branch", "protected"),
        ("HTTP 409", "head SHA"),
    ] {
        let detail = failure(Some(1), format!("{message} private").as_bytes());
        assert!(detail.contains(reason));
        assert!(!detail.contains("private"));
    }
    assert!(
        !parse::<u64>("view", br#""private""#)
            .unwrap_err()
            .to_string()
            .contains("private")
    );
}
