use super::*;

/// Up to `max_lines` trailing lines of `text`, then at most [`EXCERPT_CHARS`] trailing
/// characters. The flag says whether anything was cut.
pub fn excerpt(text: &str, max_lines: usize) -> (String, bool) {
    let lines: Vec<&str> = text.trim_end().lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    let mut out = lines[start..].join("\n");
    let mut truncated = start > 0;
    let chars = out.chars().count();
    if chars > EXCERPT_CHARS {
        let cut = out
            .char_indices()
            .nth(chars - EXCERPT_CHARS)
            .map_or(out.len(), |(index, _)| index);
        out.drain(..cut);
        truncated = true;
    }
    (out, truncated)
}

pub(super) fn state_name(state: TestState) -> &'static str {
    match state {
        TestState::Passed => "passed",
        TestState::PassedOnRetry => "passed_on_retry",
        TestState::Failed => "failed",
        TestState::TimedOut => "timed_out",
        TestState::Skipped => "skipped",
        TestState::Unverified => "unverified",
    }
}

pub(super) fn describe(candidate: &Candidate) -> String {
    match candidate {
        Candidate::UpToDate => "up to date".into(),
        Candidate::FastForward(sha) => format!("fast-forward to {sha}"),
        Candidate::Merge(sha) => format!("merge commit {sha}"),
        Candidate::Conflict(paths) => format!("conflict in {}", paths.join(", ")),
    }
}

pub(super) fn testing_phase(cmd: &TestCmd) -> String {
    let detail = if cmd.folder.as_os_str().is_empty() || cmd.folder == Path::new(".") {
        std::borrow::Cow::Borrowed(cmd.command.as_str())
    } else {
        cmd.folder.to_string_lossy()
    };
    let detail: String = detail
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| !c.is_control())
        .take(80)
        .collect();
    if detail.is_empty() {
        "testing".into()
    } else {
        format!("testing {detail}")
    }
}

pub(super) fn display_folder(folder: &Path) -> String {
    if folder.as_os_str().is_empty() {
        ".".into()
    } else {
        folder.display().to_string()
    }
}

pub(super) fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Job ids as `Jobs` accepts them, so an id never escapes the queue or jobs directory.
pub(super) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 100
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// Cancellation of the job whose entry is being handled: the job record says cancelled
/// (`Jobs::cancel` on a merging job), or, for the process's own job, the runner got the stop
/// signal. For an adopted entry (`own` is false) it is also the leader closing or dismissing the
/// job (#343); a process's own job can read as done because a recovery landed it.
pub(super) struct Cancel<'a> {
    pub(super) room: &'a Path,
    pub(super) id: &'a str,
    pub(super) own: bool,
}

impl Cancel<'_> {
    pub(super) fn requested(&self) -> bool {
        (self.own && jobs::cancellable() && jobs::check_cancelled().is_err())
            || jobs::cancelled_record(self.room, self.id)
            || (!self.own && jobs::closed_record(self.room, self.id))
    }
}

/// `jobs/<id>.merge.log` in the job's room: every step, and the output of each test command.
pub(super) struct MergeLog {
    pub(super) path: PathBuf,
}

impl MergeLog {
    pub(super) fn new(room: &Room, id: &str) -> Self {
        let name = if valid_id(id) { id } else { "invalid-id" };
        Self {
            path: room.path().join("jobs").join(format!("{name}.merge.log")),
        }
    }

    pub(super) fn line(&self, text: impl AsRef<str>) {
        let stamp = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
        self.raw(&format!("{stamp} {}\n", text.as_ref()));
    }

    pub(super) fn raw(&self, text: &str) {
        if text.is_empty() {
            return;
        }
        let _ = (|| -> io::Result<()> {
            if let Some(parent) = self.path.parent() {
                roomia_platform::fs::create_private_dir(parent)?;
            }
            let mut file = roomia_platform::fs::open_private_append(&self.path, true)?;
            file.write_all(text.as_bytes())?;
            if !text.ends_with('\n') {
                file.write_all(b"\n")?;
            }
            Ok(())
        })();
    }
}
