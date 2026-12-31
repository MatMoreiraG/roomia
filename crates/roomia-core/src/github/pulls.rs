use anyhow::{Result, ensure};
use serde::Deserialize;

use super::{Author, Comment, Created, Github, State};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Pull {
    pub number: u64,
    pub title: String,
    pub state: String,
    pub url: String,
    pub author: Option<Author>,
    pub is_draft: bool,
    pub base_ref_name: String,
    pub head_ref_name: String,
    pub head_ref_oid: String,
    pub updated_at: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullDetail {
    #[serde(flatten)]
    pub pull: Pull,
    pub body: String,
    pub mergeable: String,
    pub merge_state_status: String,
    pub review_decision: Option<String>,
    pub changed_files: u64,
    pub files: Vec<ChangedFile>,
    pub comments: Vec<Comment>,
    pub reviews: Vec<Review>,
    pub status_check_rollup: Vec<Check>,
}

#[derive(Debug, Deserialize)]
pub struct ChangedFile {
    pub path: String,
    pub additions: u64,
    pub deletions: u64,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "__typename", rename_all_fields = "camelCase")]
pub enum Check {
    CheckRun {
        name: String,
        status: String,
        conclusion: Option<String>,
        details_url: Option<String>,
        workflow_name: Option<String>,
    },
    StatusContext {
        context: String,
        state: String,
        target_url: Option<String>,
    },
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Review {
    pub author: Option<Author>,
    pub state: String,
    pub body: String,
    pub submitted_at: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ReviewComment {
    pub id: u64,
    pub in_reply_to_id: Option<u64>,
    pub user: Option<Author>,
    pub body: String,
    pub path: String,
    pub line: Option<u64>,
    pub created_at: String,
    pub html_url: String,
}

/// One review discussion: the comment that started it, then its replies, oldest first.
#[derive(Debug)]
pub struct ReviewThread {
    /// The id that [`Github::reply_to_review`] takes.
    pub root: u64,
    pub comments: Vec<ReviewComment>,
}

#[derive(Clone, Copy, Debug)]
pub enum MergeMethod {
    Merge,
    Squash,
}

#[derive(Debug, Deserialize)]
pub struct MergeOptions {
    pub allow_merge_commit: bool,
    pub allow_squash_merge: bool,
}

const FIELDS: &str =
    "number,title,state,url,author,isDraft,baseRefName,headRefName,headRefOid,updatedAt";

impl Github {
    pub fn list_pulls(&self, state: State) -> Result<Vec<Pull>> {
        self.list("pr", state, FIELDS)
    }

    pub fn view_pull(&self, number: u64) -> Result<PullDetail> {
        let fields = format!(
            "{FIELDS},body,mergeable,mergeStateStatus,reviewDecision,changedFiles,files,comments,reviews,statusCheckRollup"
        );
        self.json(
            "view pull request",
            self.gh(&["pr", "view", &number.to_string(), "--json", &fields]),
        )
    }

    pub fn pull_diff(&self, number: u64) -> Result<String> {
        let bytes = self.run(
            "read pull request diff",
            self.gh(&["pr", "diff", &number.to_string(), "--color", "never"]),
        )?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    pub fn review_comments(&self, number: u64) -> Result<Vec<ReviewComment>> {
        let mut cmd = self.api(
            "GET",
            &format!("/pulls/{number}/comments?per_page=100"),
            &[],
        );
        cmd.args(["--paginate", "--slurp"]);
        let pages: Vec<Vec<ReviewComment>> = self.json("read review comments", cmd)?;
        Ok(pages.into_iter().flatten().collect())
    }

    /// [`Github::review_comments`] grouped by discussion, oldest discussion first.
    pub fn review_threads(&self, number: u64) -> Result<Vec<ReviewThread>> {
        let mut comments = self.review_comments(number)?;
        comments.sort_by_key(|comment| comment.id);
        let mut threads: Vec<ReviewThread> = Vec::new();
        for comment in comments {
            let root = comment.in_reply_to_id.unwrap_or(comment.id);
            match threads.iter_mut().find(|thread| thread.root == root) {
                Some(thread) => thread.comments.push(comment),
                None => threads.push(ReviewThread {
                    root,
                    comments: vec![comment],
                }),
            }
        }
        Ok(threads)
    }

    /// Head must already be published. Creating a pull never pushes a local branch.
    pub fn create_pull(&self, base: &str, head: &str, title: &str, body: &str) -> Result<Created> {
        self.json(
            "create pull request",
            self.api(
                "POST",
                "/pulls",
                &[
                    ("base", base),
                    ("head", head),
                    ("title", title),
                    ("body", body),
                ],
            ),
        )
    }

    pub fn comment_pull(&self, number: u64, body: &str) -> Result<()> {
        self.comment(
            "comment on pull request",
            &format!("/issues/{number}/comments"),
            body,
        )
    }

    pub fn reply_to_review(&self, number: u64, root_comment: u64, body: &str) -> Result<()> {
        self.comment(
            "reply to review",
            &format!("/pulls/{number}/comments/{root_comment}/replies"),
            body,
        )
    }

    pub fn close_pull(&self, number: u64) -> Result<()> {
        self.run(
            "close pull request",
            self.api("PATCH", &format!("/pulls/{number}"), &[("state", "closed")]),
        )?;
        Ok(())
    }

    pub fn merge_options(&self) -> Result<MergeOptions> {
        self.json("read repository merge options", self.api("GET", "", &[]))
    }

    /// Return the merge commit SHA. Require the full head that the caller reviewed.
    pub fn merge_pull(
        &self,
        number: u64,
        expected_sha: &str,
        method: MergeMethod,
    ) -> Result<String> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Head {
            head_ref_oid: String,
        }
        #[derive(Deserialize)]
        struct Outcome {
            merged: bool,
            sha: Option<String>,
        }

        ensure!(
            expected_sha.len() == 40 && expected_sha.bytes().all(|b| b.is_ascii_hexdigit()),
            "merge requires a full GitHub head SHA"
        );
        let current: Head = self.json(
            "revalidate pull request head",
            self.gh(&["pr", "view", &number.to_string(), "--json", "headRefOid"]),
        )?;
        ensure!(
            current.head_ref_oid.eq_ignore_ascii_case(expected_sha),
            "pull request #{number} head SHA changed. Review the new diff before merging"
        );
        let method = match method {
            MergeMethod::Merge => "merge",
            MergeMethod::Squash => "squash",
        };
        // GitHub compares sha atomically, including a push between view and PUT.
        let result: Outcome = self.json(
            "merge pull request",
            self.api(
                "PUT",
                &format!("/pulls/{number}/merge"),
                &[("merge_method", method), ("sha", &current.head_ref_oid)],
            ),
        )?;
        ensure!(
            result.merged,
            "GitHub refused the merge. Check protected branch rules, checks and conflicts"
        );
        result.sha.filter(|sha| !sha.is_empty()).ok_or_else(|| {
            anyhow::anyhow!("merge succeeded without a commit SHA. Refresh the pull request")
        })
    }
}
