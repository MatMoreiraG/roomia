use super::Github;
use anyhow::Result;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowRun {
    pub database_id: u64,
    pub display_title: String,
    pub workflow_name: String,
    pub number: u64,
    pub attempt: u64,
    pub head_branch: Option<String>,
    pub head_sha: String,
    pub event: String,
    pub created_at: String,
    pub updated_at: String,
    pub status: String,
    pub conclusion: Option<String>,
    pub url: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Job {
    pub database_id: u64,
    pub name: String,
    pub status: String,
    pub conclusion: Option<String>,
    #[serde(default)]
    pub started_at: Option<String>,
    #[serde(default)]
    pub completed_at: Option<String>,
    pub url: String,
    pub steps: Vec<Step>,
}

#[derive(Debug, Deserialize)]
pub struct Step {
    pub name: String,
    pub number: u64,
    pub status: String,
    pub conclusion: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rerun {
    Failed,
    All,
}

/// Plain text for display only. Avoid logging or forwarding CI output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobLog {
    pub text: String,
    pub truncated: bool,
}

impl JobLog {
    fn from_bytes(bytes: &[u8], limit: usize) -> Self {
        let limit = limit.min(1024 * 1024);
        let mut text = String::from_utf8_lossy(&bytes[..limit.min(bytes.len())]).into_owned();
        let truncated = bytes.len() > limit || text.len() > limit;
        while text.len() > limit {
            text.pop();
        }
        Self { text, truncated }
    }
}

impl Github {
    /// Fetch jobs separately for the selected run to avoid one call per list row.
    pub fn list_runs(&self) -> Result<Vec<WorkflowRun>> {
        self.json("list workflow runs",self.gh(&["run","list","--limit","100","--json","databaseId,displayTitle,workflowName,number,attempt,headBranch,headSha,event,createdAt,updatedAt,status,conclusion,url"]))
    }

    pub fn run_jobs(&self, run_id: u64) -> Result<Vec<Job>> {
        #[derive(Deserialize)]
        struct Jobs {
            jobs: Vec<Job>,
        }
        let run: Jobs = self.json(
            "list workflow jobs",
            self.gh(&["run", "view", &run_id.to_string(), "--json", "jobs"]),
        )?;
        Ok(run.jobs)
    }

    /// Failed steps only. Return at most min(max_bytes, 1 MiB). The process
    /// capture limit also applies and rejects excessively large responses.
    pub fn failed_job_log(&self, job_id: u64, max_bytes: usize) -> Result<JobLog> {
        let bytes = self.run(
            "read failed job log",
            self.gh(&["run", "view", "--job", &job_id.to_string(), "--log-failed"]),
        )?;
        Ok(JobLog::from_bytes(&bytes, max_bytes))
    }

    pub fn rerun(&self, run_id: u64, scope: Rerun) -> Result<()> {
        let mut cmd = self.gh(&["run", "rerun", &run_id.to_string()]);
        if matches!(scope, Rerun::Failed) {
            cmd.arg("--failed");
        }
        self.run("rerun workflow", cmd)?;
        Ok(())
    }
}
