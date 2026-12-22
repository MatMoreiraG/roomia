//! Who wrote each line of a file: `git blame --incremental`, parsed as it streams.
//!
//! - [`BlameRequest`] builds the command: `git -c core.quotePath=false -c blame.showRoot=false
//!   blame --incremental -M -C [-L a,b] --ignore-revs-file= [--ignore-revs-file
//!   .git-blame-ignore-revs] [REV] -- PATH`. The options are the same on every machine (a moved
//!   or copied line keeps its original writer): the empty `--ignore-revs-file=` drops any file
//!   the user's `blame.ignoreRevsFile` named, and the repository's file is passed only when it
//!   exists. With no `REV` git blames the working file, so uncommitted lines come back with the
//!   all-zero sha ([`BlameCommit::is_uncommitted`]).
//! - [`BlameParser`] reads the output in chunks cut at any byte. Each hunk arrives as a header
//!   `sha orig final count`, then key/value lines, and ends with `filename`. Git writes the
//!   commit's details (`author`, `summary`, `boundary`, …) only the first time it names the
//!   commit, so the parser emits a [`BlameEvent::Commit`] before that commit's first
//!   [`BlameEvent::Hunk`]. `previous` and `filename` come on every hunk and stay on the hunk.
//!   File names C-quoted by git (a `"`, a tab, a backslash) are unquoted, and kept as raw bytes.
//! - [`BlameSource`] runs a request and streams events. [`GitBlame`] shells out to git; a
//!   library such as gitoxide could replace it later. [`BlameCancel`] kills the child.
//! - [`BlameMap`] collects events into something a view can look lines up in.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ffi::OsString,
    io::Read,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::workspace;

/// The ignore file Git hosts honour; passed to git only when it exists in the repository.
pub const IGNORE_REVS_FILE: &str = ".git-blame-ignore-revs";
/// Bytes read from git per call.
const CHUNK: usize = 64 * 1024;
/// How long a cancelled blame can go unnoticed while git is silent.
const CANCEL_POLL: Duration = Duration::from_millis(10);
/// The most of git's stderr kept for an error message.
const STDERR_KEPT: u64 = 16 * 1024;

/// Details of one commit, as git printed them the first time it named the commit.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlameCommit {
    pub sha: String,
    pub author: String,
    pub author_mail: String,
    /// Seconds since the epoch.
    pub author_time: i64,
    pub summary: String,
    /// The commit is the edge of the history this clone has: a shallow clone's cut, where older
    /// history is missing. [`BlameParser`] gives git's own `boundary` flag, which a root commit
    /// also carries; [`GitBlame`] keeps it only for commits listed in the repository's `shallow`
    /// file, so a root commit of a full clone is never "older history".
    pub boundary: bool,
}

/// The `previous <sha> <path>` line of a hunk: the commit before the hunk's commit, and the
/// path the lines had there.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Previous {
    pub sha: String,
    pub path: PathBuf,
}

impl BlameCommit {
    /// The all-zero sha: the line is in the working file and not committed yet.
    pub fn is_uncommitted(&self) -> bool {
        is_zero_sha(&self.sha)
    }
}

/// Whether `sha` is the all-zero id git gives to uncommitted lines.
pub fn is_zero_sha(sha: &str) -> bool {
    !sha.is_empty() && sha.bytes().all(|byte| byte == b'0')
}

/// A run of lines that one commit wrote (or moved in from `filename`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlameHunk {
    pub sha: String,
    /// First line in the commit's version of the file, 1-based.
    pub orig_line: u32,
    /// First line in the blamed file, 1-based.
    pub final_line: u32,
    pub count: u32,
    /// The path the lines had in that commit (differs after a rename or a `-C` copy), unquoted
    /// and byte for byte as git gave it.
    pub filename: PathBuf,
    /// Where the hunk's commit got these lines from; `None` when the commit added them.
    pub previous: Option<Previous>,
}

impl BlameHunk {
    /// The last line of the hunk in the blamed file.
    pub fn last_line(&self) -> u32 {
        self.final_line + self.count.saturating_sub(1)
    }
}

/// One thing the parser learned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlameEvent {
    /// A commit named for the first time; comes before its first hunk.
    Commit(BlameCommit),
    Hunk(BlameHunk),
}

struct Header {
    sha: String,
    orig_line: u32,
    final_line: u32,
    count: u32,
    previous: Option<Previous>,
}

/// Parses `git blame --incremental` output fed in pieces of any size.
#[derive(Default)]
pub struct BlameParser {
    /// Bytes of the line not finished yet.
    partial: Vec<u8>,
    header: Option<Header>,
    pending: BlameCommit,
    seen: HashSet<String>,
}

impl BlameParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds `bytes`, and returns the events of every line they completed.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<Vec<BlameEvent>> {
        let mut events = Vec::new();
        let mut rest = bytes;
        while let Some(end) = rest.iter().position(|&byte| byte == b'\n') {
            let (line, tail) = rest.split_at(end);
            rest = &tail[1..];
            if self.partial.is_empty() {
                self.line(line, &mut events)?;
            } else {
                self.partial.extend_from_slice(line);
                let whole = std::mem::take(&mut self.partial);
                self.line(&whole, &mut events)?;
            }
        }
        self.partial.extend_from_slice(rest);
        Ok(events)
    }

    /// Ends the input. A hunk that never got its `filename` line is an error: git was cut off.
    pub fn finish(&mut self) -> Result<Vec<BlameEvent>> {
        let mut events = Vec::new();
        if !self.partial.is_empty() {
            let whole = std::mem::take(&mut self.partial);
            self.line(&whole, &mut events)?;
        }
        ensure!(
            self.header.is_none(),
            "git blame output ended in the middle of a hunk"
        );
        Ok(events)
    }

    fn line(&mut self, raw: &[u8], events: &mut Vec<BlameEvent>) -> Result<()> {
        let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
        let Some(header) = &mut self.header else {
            if raw.is_empty() {
                return Ok(());
            }
            let header = parse_header(&String::from_utf8_lossy(raw))?;
            self.pending = BlameCommit {
                sha: header.sha.clone(),
                ..BlameCommit::default()
            };
            self.header = Some(header);
            return Ok(());
        };
        let (key, value) = match raw.iter().position(|&byte| byte == b' ') {
            Some(at) => (&raw[..at], &raw[at + 1..]),
            None => (raw, &b""[..]),
        };
        let text = || String::from_utf8_lossy(value).into_owned();
        let pending = &mut self.pending;
        match key {
            b"author" => pending.author = text(),
            b"author-mail" => pending.author_mail = text(),
            b"author-time" => pending.author_time = text().trim().parse().unwrap_or_default(),
            b"summary" => pending.summary = text(),
            b"boundary" => pending.boundary = true,
            b"previous" => {
                header.previous = value
                    .iter()
                    .position(|&byte| byte == b' ')
                    .map(|at| Previous {
                        sha: String::from_utf8_lossy(&value[..at]).into_owned(),
                        path: path_of(&unquote(&value[at + 1..])),
                    });
            }
            b"filename" => {
                let hunk = BlameHunk {
                    sha: header.sha.clone(),
                    orig_line: header.orig_line,
                    final_line: header.final_line,
                    count: header.count,
                    filename: path_of(&unquote(value)),
                    previous: header.previous.take(),
                };
                if self.seen.insert(hunk.sha.clone()) {
                    events.push(BlameEvent::Commit(std::mem::take(&mut self.pending)));
                }
                events.push(BlameEvent::Hunk(hunk));
                self.header = None;
            }
            _ => {}
        }
        Ok(())
    }
}

fn parse_header(line: &str) -> Result<Header> {
    let malformed = || anyhow::anyhow!("malformed git blame header: {line:?}");
    let mut parts = line.split(' ');
    let sha = parts.next().unwrap_or_default();
    ensure!(
        matches!(sha.len(), 40 | 64) && sha.bytes().all(|byte| byte.is_ascii_hexdigit()),
        malformed()
    );
    let mut number = || -> Result<u32> {
        parts
            .next()
            .and_then(|text| text.parse().ok())
            .ok_or_else(malformed)
    };
    let (orig_line, final_line, count) = (number()?, number()?, number()?);
    ensure!(parts.next().is_none(), malformed());
    Ok(Header {
        sha: sha.to_ascii_lowercase(),
        orig_line,
        final_line,
        count,
        previous: None,
    })
}

/// Undoes git's C-style quoting of a path (`"a\"b\tc"`, octal `\303\244`); a value that is not
/// quoted is returned as it is.
fn unquote(value: &[u8]) -> Vec<u8> {
    let Some(inner) = value
        .strip_prefix(b"\"")
        .and_then(|rest| rest.strip_suffix(b"\""))
    else {
        return value.to_vec();
    };
    let mut out = Vec::with_capacity(inner.len());
    let mut bytes = inner.iter().copied().peekable();
    while let Some(byte) = bytes.next() {
        if byte != b'\\' {
            out.push(byte);
            continue;
        }
        let Some(escape) = bytes.next() else {
            out.push(b'\\');
            break;
        };
        out.push(match escape {
            b'a' => 0x07,
            b'b' => 0x08,
            b't' => b'\t',
            b'n' => b'\n',
            b'v' => 0x0b,
            b'f' => 0x0c,
            b'r' => b'\r',
            b'0'..=b'7' => {
                let mut code = u32::from(escape - b'0');
                for _ in 0..2 {
                    match bytes.peek() {
                        Some(&digit @ b'0'..=b'7') => {
                            code = code * 8 + u32::from(digit - b'0');
                            bytes.next();
                        }
                        _ => break,
                    }
                }
                // Three octal digits can reach 0o777; git writes only bytes.
                (code & 0xff) as u8
            }
            other => other,
        });
    }
    out
}

/// A path from git's raw bytes: exact on Unix, even when not UTF-8.
fn path_of(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        PathBuf::from(OsString::from_vec(bytes.to_vec()))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
    }
}

/// The events of a blame, gathered for lookup by line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlameMap {
    pub commits: HashMap<String, BlameCommit>,
    pub hunks: Vec<BlameHunk>,
    /// First line of each hunk → index in `hunks`. Hunks never overlap.
    starts: BTreeMap<u32, usize>,
}

impl BlameMap {
    pub fn apply(&mut self, event: BlameEvent) {
        match event {
            BlameEvent::Commit(commit) => {
                self.commits.insert(commit.sha.clone(), commit);
            }
            BlameEvent::Hunk(hunk) => {
                self.starts.insert(hunk.final_line, self.hunks.len());
                self.hunks.push(hunk);
            }
        }
    }

    /// The hunk holding `line` (1-based) and its commit, once git has reported them.
    pub fn line(&self, line: u32) -> Option<(&BlameHunk, &BlameCommit)> {
        let (_, &index) = self.starts.range(..=line).next_back()?;
        let hunk = &self.hunks[index];
        (line <= hunk.last_line())
            .then(|| self.commits.get(&hunk.sha).map(|commit| (hunk, commit)))
            .flatten()
    }
}

/// A blame to run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlameRequest {
    /// The working directory git runs in: the workspace root.
    pub repo: PathBuf,
    /// The file, relative to `repo`.
    pub path: PathBuf,
    /// Blame this revision; `None` blames the working file (uncommitted lines included).
    pub rev: Option<String>,
    /// Only these lines, 1-based and inclusive: for files too big to blame whole.
    pub lines: Option<(u32, u32)>,
}

impl BlameRequest {
    pub fn new(repo: impl Into<PathBuf>, path: impl Into<PathBuf>) -> Self {
        Self {
            repo: repo.into(),
            path: path.into(),
            rev: None,
            lines: None,
        }
    }

    /// The arguments after `git`, given whether the ignore file exists.
    pub fn args(&self, ignore_revs: bool) -> Result<Vec<OsString>> {
        if let Some(rev) = &self.rev {
            ensure!(
                !rev.is_empty() && !rev.starts_with('-'),
                "not a revision: {rev:?}"
            );
        }
        let mut args: Vec<OsString> = [
            "-c",
            "core.quotePath=false",
            "-c",
            "blame.showRoot=false",
            "blame",
            "--incremental",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        args.extend(["-M", "-C"].map(OsString::from));
        if let Some((start, end)) = self.lines {
            ensure!(start >= 1 && end >= start, "bad line range {start},{end}");
            args.extend(["-L".into(), format!("{start},{end}").into()]);
        }
        // An empty name clears the list, including a file from the user's blame.ignoreRevsFile.
        args.push("--ignore-revs-file=".into());
        if ignore_revs {
            args.extend(["--ignore-revs-file".into(), IGNORE_REVS_FILE.into()]);
        }
        args.extend(self.rev.iter().map(OsString::from));
        args.extend(["--".into(), self.path.clone().into_os_string()]);
        Ok(args)
    }

    /// The git command, with the ignore file added only if `repo` has one.
    pub fn command(&self) -> Result<Command> {
        let ignore_revs = self.repo.join(IGNORE_REVS_FILE).is_file();
        let mut command = workspace::git_command(&self.repo);
        command.args(self.args(ignore_revs)?);
        Ok(command)
    }
}

/// Stops a blame from another thread. Clones share the flag.
#[derive(Clone, Debug, Default)]
pub struct BlameCancel(Arc<AtomicBool>);

impl BlameCancel {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// How a blame ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlameOutcome {
    Finished,
    /// [`BlameCancel::cancel`] was called; the child is dead and the events so far are partial.
    Cancelled,
}

/// Something that can blame a file and stream the result.
pub trait BlameSource: Send + Sync {
    /// Runs `request`, calling `on_events` with each batch as it is parsed. Blocks until the
    /// blame ends or `cancel` is set.
    fn blame(
        &self,
        request: &BlameRequest,
        cancel: &BlameCancel,
        on_events: &mut dyn FnMut(Vec<BlameEvent>),
    ) -> Result<BlameOutcome>;
}

/// Blame by shelling out to `git`.
#[derive(Clone, Copy, Debug, Default)]
pub struct GitBlame;

impl BlameSource for GitBlame {
    fn blame(
        &self,
        request: &BlameRequest,
        cancel: &BlameCancel,
        on_events: &mut dyn FnMut(Vec<BlameEvent>),
    ) -> Result<BlameOutcome> {
        let command = request.command()?;
        let shallow = shallow_commits(&request.repo);
        let mut keep_shallow_edge = |mut events: Vec<BlameEvent>| {
            for event in &mut events {
                if let BlameEvent::Commit(commit) = event {
                    commit.boundary &= shallow.contains(&commit.sha);
                }
            }
            on_events(events);
        };
        stream_command(command, cancel, &mut keep_shallow_edge, |_| {})
    }
}

/// The commits listed in the repository's `shallow` file (`git rev-parse --git-path shallow`):
/// the cut of a shallow clone. Empty for a full clone, or when git cannot say, so no line is
/// then called "older history".
fn shallow_commits(repo: &std::path::Path) -> HashSet<String> {
    let Ok(output) = workspace::git_command(repo)
        .args(["rev-parse", "--git-path", "shallow"])
        .output()
    else {
        return HashSet::new();
    };
    if !output.status.success() {
        return HashSet::new();
    }
    let path = path_of(output.stdout.trim_ascii_end());
    std::fs::read_to_string(repo.join(path))
        .map(|text| {
            text.lines()
                .map(|line| line.trim().to_ascii_lowercase())
                .filter(|line| !line.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// Runs a blame to the end, or until cancelled, into one map.
pub fn blame_map(
    source: &dyn BlameSource,
    request: &BlameRequest,
    cancel: &BlameCancel,
) -> Result<(BlameMap, BlameOutcome)> {
    let mut map = BlameMap::default();
    let outcome = source.blame(request, cancel, &mut |events| {
        events.into_iter().for_each(|event| map.apply(event));
    })?;
    Ok((map, outcome))
}

/// Kills and reaps the child when dropped, so no path out leaves git running.
struct Guard(Child);

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Spawns `command` and parses its stdout as blame output. A reader thread owns the pipe, so
/// the loop here can notice `cancel` while git is silent. `on_spawn` gets the child's pid.
fn stream_command(
    mut command: Command,
    cancel: &BlameCancel,
    on_events: &mut dyn FnMut(Vec<BlameEvent>),
    on_spawn: impl FnOnce(u32),
) -> Result<BlameOutcome> {
    if cancel.is_cancelled() {
        return Ok(BlameOutcome::Cancelled);
    }
    let mut child = Guard(
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("could not run git")?,
    );
    on_spawn(child.0.id());
    let mut stdout = child.0.stdout.take().context("git has no stdout")?;
    let stderr = child.0.stderr.take().context("git has no stderr")?;
    let (sender, receiver) = mpsc::sync_channel::<std::io::Result<Vec<u8>>>(16);
    thread::spawn(move || {
        loop {
            let mut chunk = vec![0; CHUNK];
            let message = match stdout.read(&mut chunk) {
                Ok(0) => return,
                Ok(len) => {
                    chunk.truncate(len);
                    Ok(chunk)
                }
                Err(error) => Err(error),
            };
            let failed = message.is_err();
            if sender.send(message).is_err() || failed {
                return;
            }
        }
    });
    let errors = thread::spawn(move || {
        let mut kept = Vec::new();
        let mut stderr = stderr;
        let _ = (&mut stderr).take(STDERR_KEPT).read_to_end(&mut kept);
        let _ = std::io::copy(&mut stderr, &mut std::io::sink());
        String::from_utf8_lossy(&kept).trim().to_owned()
    });
    let mut parser = BlameParser::new();
    loop {
        if cancel.is_cancelled() {
            return Ok(BlameOutcome::Cancelled);
        }
        match receiver.recv_timeout(CANCEL_POLL) {
            Ok(chunk) => {
                let events = parser.feed(&chunk.context("could not read git output")?)?;
                if !events.is_empty() {
                    on_events(events);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    let status = child.0.wait().context("could not wait for git")?;
    if !status.success() {
        let message = errors.join().unwrap_or_default();
        bail!("git blame failed ({status}): {message}");
    }
    let events = parser.finish()?;
    if !events.is_empty() {
        on_events(events);
    }
    Ok(BlameOutcome::Finished)
}

/// Whether `path` names an existing process (Linux); used to prove a cancelled child is gone.
#[cfg(all(test, target_os = "linux"))]
fn process_exists(pid: u32) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).exists()
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    use std::time::Instant;
    use std::{fs, path::Path};

    use super::*;

    const A: &str = "1111111111111111111111111111111111111111";
    const B: &str = "2222222222222222222222222222222222222222";
    const ZERO: &str = "0000000000000000000000000000000000000000";

    /// Hunks: A (with `previous`), B (a boundary, non-ASCII), A again (no details), uncommitted.
    fn sample() -> String {
        format!(
            "{A} 3 1 2\n\
             author Ana Müller\n\
             author-mail <ana@example.invalid>\n\
             author-time 1700000000\n\
             author-tz +0100\n\
             committer Ana Müller\n\
             committer-mail <ana@example.invalid>\n\
             committer-time 1700000000\n\
             committer-tz +0100\n\
             summary Move the parser: «split» it\n\
             previous {B} old name.rs\n\
             filename src/new name.rs\n\
             {B} 1 3 4\n\
             author Root\n\
             author-mail <root@example.invalid>\n\
             author-time 1600000000\n\
             author-tz +0000\n\
             summary Start\n\
             boundary\n\
             filename src/new name.rs\n\
             {A} 9 7 1\n\
             filename src/new name.rs\n\
             {ZERO} 8 8 2\n\
             author Not Committed Yet\n\
             author-mail <not.committed.yet>\n\
             author-time 1800000000\n\
             summary Version of src/new name.rs from src/new name.rs\n\
             filename src/new name.rs\n"
        )
    }

    fn parse_chunks(chunks: &[&[u8]]) -> Result<Vec<BlameEvent>> {
        let mut parser = BlameParser::new();
        let mut events = Vec::new();
        for chunk in chunks {
            events.extend(parser.feed(chunk)?);
        }
        events.extend(parser.finish()?);
        Ok(events)
    }

    #[test]
    fn parses_hunks_commits_boundary_previous_and_zero_sha() -> Result<()> {
        let sample = sample();
        let events = parse_chunks(&[sample.as_bytes()])?;
        assert_eq!(events.len(), 7);
        let BlameEvent::Commit(first) = &events[0] else {
            panic!("a commit comes first: {events:?}");
        };
        assert_eq!(first.author, "Ana Müller");
        assert_eq!(first.author_time, 1_700_000_000);
        assert_eq!(first.summary, "Move the parser: «split» it");
        assert!(!first.boundary && !first.is_uncommitted());
        assert_eq!(
            events[1],
            BlameEvent::Hunk(BlameHunk {
                sha: A.into(),
                orig_line: 3,
                final_line: 1,
                count: 2,
                filename: "src/new name.rs".into(),
                previous: Some(Previous {
                    sha: B.into(),
                    path: "old name.rs".into()
                }),
            })
        );
        let BlameEvent::Commit(root) = &events[2] else {
            panic!("{events:?}");
        };
        // The parser gives git's flag; GitBlame keeps it only at a shallow cut.
        assert!(root.boundary);
        assert!(matches!(&events[3], BlameEvent::Hunk(hunk) if hunk.previous.is_none()));
        // A repeated commit has no details and no second Commit event.
        assert!(matches!(&events[4], BlameEvent::Hunk(hunk) if hunk.sha == A));
        let BlameEvent::Commit(dirty) = &events[5] else {
            panic!("{events:?}");
        };
        assert!(dirty.is_uncommitted());

        let mut map = BlameMap::default();
        events.into_iter().for_each(|event| map.apply(event));
        assert_eq!(
            map.line(2).map(|(_, commit)| &commit.sha[..4]),
            Some("1111")
        );
        assert_eq!(
            map.line(5).map(|(_, commit)| &commit.sha[..4]),
            Some("2222")
        );
        assert_eq!(map.line(7).map(|(hunk, _)| hunk.orig_line), Some(9));
        assert!(
            map.line(9)
                .is_some_and(|(_, commit)| commit.is_uncommitted())
        );
        assert!(map.line(10).is_none() && map.line(0).is_none());
        Ok(())
    }

    #[test]
    fn every_split_point_gives_the_same_events() -> Result<()> {
        let sample = sample();
        let bytes = sample.as_bytes();
        let whole = parse_chunks(&[bytes])?;
        for cut in 0..=bytes.len() {
            let (head, tail) = bytes.split_at(cut);
            assert_eq!(parse_chunks(&[head, tail])?, whole, "cut at byte {cut}");
        }
        let singles: Vec<&[u8]> = bytes.chunks(1).collect();
        assert_eq!(parse_chunks(&singles)?, whole, "one byte at a time");
        Ok(())
    }

    #[test]
    fn a_last_line_without_newline_and_crlf_still_parse() -> Result<()> {
        let sample = sample().replace('\n', "\r\n");
        let whole = parse_chunks(&[sample.as_bytes()])?;
        let trimmed = sample.trim_end();
        assert_eq!(parse_chunks(&[trimmed.as_bytes()])?, whole);
        assert_eq!(whole.len(), 7);
        Ok(())
    }

    #[test]
    fn bad_input_is_an_error() {
        assert!(parse_chunks(&[b"not a header\n"]).is_err());
        assert!(parse_chunks(&[format!("{A} 1 1\n").as_bytes()]).is_err());
        // Cut off before `filename`.
        let cut = format!("{A} 1 1 1\nauthor X\n");
        assert!(parse_chunks(&[cut.as_bytes()]).is_err());
        assert!(parse_chunks(&[b""]).is_ok());
    }

    #[test]
    fn command_flags_follow_the_plan() -> Result<()> {
        let mut request = BlameRequest::new("/repo", "src/a.rs");
        let args = |request: &BlameRequest, ignore| -> Result<Vec<String>> {
            Ok(request
                .args(ignore)?
                .into_iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect())
        };
        assert_eq!(
            args(&request, false)?.join(" "),
            "-c core.quotePath=false -c blame.showRoot=false blame --incremental -M -C \
             --ignore-revs-file= -- src/a.rs"
        );
        request.rev = Some("HEAD~1".into());
        request.lines = Some((1, 10_000));
        assert_eq!(
            args(&request, true)?.join(" "),
            "-c core.quotePath=false -c blame.showRoot=false blame --incremental -M -C \
             -L 1,10000 --ignore-revs-file= --ignore-revs-file .git-blame-ignore-revs HEAD~1 \
             -- src/a.rs"
        );
        request.rev = Some("--output=x".into());
        assert!(request.args(false).is_err());
        request.rev = None;
        request.lines = Some((5, 4));
        assert!(request.args(false).is_err());
        Ok(())
    }

    /// A temp repository with helpers to commit as a named author.
    struct Repo {
        _dir: tempfile::TempDir,
        path: PathBuf,
    }

    impl Repo {
        fn new() -> Result<Self> {
            let dir = tempfile::tempdir()?;
            let path = roomia_platform::fs::canonicalize(dir.path())?.join("repo");
            fs::create_dir_all(&path)?;
            let repo = Self { _dir: dir, path };
            repo.git(&["init", "-q", "-b", "main"])?;
            Ok(repo)
        }

        fn git(&self, args: &[&str]) -> Result<String> {
            git_in(&self.path, args)
        }

        fn write(&self, file: &str, content: &str) -> Result<()> {
            fs::write(self.path.join(file), content)?;
            Ok(())
        }

        /// Stages everything and commits; returns the sha.
        fn commit(&self, message: &str) -> Result<String> {
            self.git(&["add", "-A"])?;
            self.git(&["commit", "-q", "-m", message])?;
            self.git(&["rev-parse", "HEAD"])
        }

        fn blame(&self, file: &str) -> Result<BlameMap> {
            let request = BlameRequest::new(&self.path, file);
            let (map, outcome) = blame_map(&GitBlame, &request, &BlameCancel::new())?;
            assert_eq!(outcome, BlameOutcome::Finished);
            Ok(map)
        }
    }

    fn git_in(dir: &Path, args: &[&str]) -> Result<String> {
        let output = workspace::git_command(dir)
            .env("GIT_AUTHOR_NAME", "Pat")
            .env("GIT_AUTHOR_EMAIL", "pat@example.invalid")
            .env("GIT_COMMITTER_NAME", "Pat")
            .env("GIT_COMMITTER_EMAIL", "pat@example.invalid")
            .args(args)
            .output()?;
        ensure!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }

    fn sha_of(map: &BlameMap, line: u32) -> String {
        map.line(line)
            .unwrap_or_else(|| panic!("line {line} has no blame"))
            .1
            .sha
            .clone()
    }

    fn block(prefix: &str) -> String {
        (1..=6)
            .map(|n| format!("let {prefix}_value_number_{n} = compute_{prefix}({n});\n"))
            .collect()
    }

    #[test]
    fn a_block_moved_inside_the_file_keeps_its_first_commit() -> Result<()> {
        let repo = Repo::new()?;
        repo.write("a.rs", &format!("{}{}", block("alpha"), block("beta")))?;
        let first = repo.commit("first")?;
        // Swap the blocks, so each moves; add a line so the commit changes more than order.
        repo.write(
            "a.rs",
            &format!("{}// tail\n{}", block("beta"), block("alpha")),
        )?;
        let second = repo.commit("move")?;
        let map = repo.blame("a.rs")?;
        // beta (lines 1..=6) or alpha (8..=13) may be the one git sees as moved, but the moved
        // block must be credited to the first commit and only the comment to the second.
        assert_eq!(sha_of(&map, 7), second);
        let moved = (1..=13)
            .filter(|&line| line != 7)
            .filter(|&line| sha_of(&map, line) == first)
            .count();
        assert_eq!(
            moved, 12,
            "all twelve moved lines belong to the first commit"
        );

        // Without -M the mover would be credited, which is what the flag prevents.
        let plain = git_in(&repo.path, &["blame", "--incremental", "--", "a.rs"])?;
        let mut parser = BlameParser::new();
        let mut plain_map = BlameMap::default();
        let events = parser.feed(format!("{plain}\n").as_bytes())?;
        events.into_iter().for_each(|event| plain_map.apply(event));
        assert!((1..=13).any(|line| sha_of(&plain_map, line) == second && line != 7));
        Ok(())
    }

    #[test]
    fn lines_copied_from_a_file_changed_in_the_same_commit_keep_their_first_commit() -> Result<()> {
        let repo = Repo::new()?;
        let moved = block("gamma");
        repo.write("a.rs", &format!("{moved}fn keep() {{}}\n"))?;
        let first = repo.commit("first")?;
        // The block leaves a.rs (changed) and appears in the new b.rs.
        repo.write("a.rs", "fn keep() {}\nfn extra() {}\n")?;
        repo.write("b.rs", &format!("{moved}fn other() {{}}\n"))?;
        let second = repo.commit("split")?;
        let map = repo.blame("b.rs")?;
        for line in 1..=6 {
            assert_eq!(sha_of(&map, line), first, "line {line}");
        }
        assert_eq!(sha_of(&map, 7), second);
        let (hunk, _) = map.line(1).context("line 1")?;
        assert_eq!(hunk.filename, Path::new("a.rs"), "the copy source is named");

        let plain = git_in(&repo.path, &["blame", "--incremental", "-M", "--", "b.rs"])?;
        let mut plain_map = BlameMap::default();
        BlameParser::new()
            .feed(format!("{plain}\n").as_bytes())?
            .into_iter()
            .for_each(|event| plain_map.apply(event));
        assert_eq!(
            sha_of(&plain_map, 1),
            second,
            "-M alone would credit the copier"
        );
        Ok(())
    }

    #[test]
    fn a_dirty_line_has_the_zero_sha() -> Result<()> {
        let repo = Repo::new()?;
        repo.write("a.txt", "one\ntwo\nthree\n")?;
        let first = repo.commit("first")?;
        repo.write("a.txt", "one\nTWO changed\nthree\n")?;
        let map = repo.blame("a.txt")?;
        assert_eq!(sha_of(&map, 1), first);
        let (_, dirty) = map.line(2).context("line 2")?;
        assert!(dirty.is_uncommitted() && is_zero_sha(&dirty.sha));
        assert_eq!(sha_of(&map, 3), first);
        Ok(())
    }

    #[test]
    fn a_shallow_clone_marks_boundary_commits() -> Result<()> {
        let repo = Repo::new()?;
        repo.write("a.txt", "one\ntwo\n")?;
        repo.commit("first")?;
        repo.write("a.txt", "one\ntwo\nthree\n")?;
        repo.commit("second")?;
        let url = format!("file://{}", repo.path.display());
        let clone = repo.path.with_file_name("shallow");
        git_in(
            repo.path.parent().context("parent")?,
            &["clone", "-q", "--depth", "1", &url, "shallow"],
        )?;
        assert_eq!(
            git_in(&clone, &["rev-parse", "--is-shallow-repository"])?,
            "true"
        );
        let request = BlameRequest::new(&clone, "a.txt");
        let (map, _) = blame_map(&GitBlame, &request, &BlameCancel::new())?;
        for line in 1..=3 {
            let (_, commit) = map.line(line).context("line")?;
            assert!(commit.boundary, "line {line} is blamed to the shallow edge");
        }
        // The full history has no shallow edge, not even at its root commit.
        let full = repo.blame("a.txt")?;
        assert!(map.commits.values().all(|commit| commit.boundary));
        assert!(full.commits.values().all(|commit| !commit.boundary));
        Ok(())
    }

    #[test]
    fn the_ignore_file_is_used_only_when_it_exists() -> Result<()> {
        let repo = Repo::new()?;
        repo.write("a.txt", "one\ntwo\n")?;
        let first = repo.commit("first")?;
        repo.write("a.txt", "one\ntwo \n")?;
        let reformat = repo.commit("reformat")?;
        assert_eq!(sha_of(&repo.blame("a.txt")?, 2), reformat);
        repo.write(IGNORE_REVS_FILE, &format!("{reformat}\n"))?;
        assert_eq!(sha_of(&repo.blame("a.txt")?, 2), first);
        Ok(())
    }

    /// The root commit of a full clone is not the shallow edge, whatever git calls it.
    #[test]
    fn a_root_commit_is_not_the_shallow_edge() -> Result<()> {
        let repo = Repo::new()?;
        repo.write("a.txt", "one\n")?;
        let root = repo.commit("root")?;
        let map = repo.blame("a.txt")?;
        let (_, commit) = map.line(1).context("line 1")?;
        assert_eq!(commit.sha, root);
        assert!(!commit.boundary, "a root commit is not 'older history'");
        Ok(())
    }

    /// The user's `blame.ignoreRevsFile` and `blame.showRoot` do not change the answer.
    #[test]
    fn user_blame_config_does_not_change_the_answer() -> Result<()> {
        let repo = Repo::new()?;
        repo.write("a.txt", "one\ntwo\n")?;
        repo.commit("first")?;
        repo.write("a.txt", "one\ntwo \n")?;
        let reformat = repo.commit("reformat")?;
        repo.write("mine.revs", &format!("{reformat}\n"))?;
        repo.git(&["config", "blame.ignoreRevsFile", "mine.revs"])?;
        repo.git(&["config", "blame.showRoot", "true"])?;
        assert_eq!(sha_of(&repo.blame("a.txt")?, 2), reformat);

        // A shallow clone with showRoot on still marks its edge.
        let url = format!("file://{}", repo.path.display());
        let clone = repo.path.with_file_name("shallow-root");
        git_in(
            repo.path.parent().context("parent")?,
            &["clone", "-q", "--depth", "1", &url, "shallow-root"],
        )?;
        git_in(&clone, &["config", "blame.showRoot", "true"])?;
        let request = BlameRequest::new(&clone, "a.txt");
        let (map, _) = blame_map(&GitBlame, &request, &BlameCancel::new())?;
        let (_, commit) = map.line(1).context("line 1")?;
        assert!(commit.boundary, "the shallow edge is marked");
        Ok(())
    }

    /// Git writes `previous` on every hunk; the second hunk of a commit has its own.
    #[test]
    fn each_hunk_keeps_its_own_previous() -> Result<()> {
        let text = format!(
            "{A} 1 1 1\n\
             author X\n\
             summary s\n\
             previous {B} a.rs\n\
             filename a.rs\n\
             {A} 1 2 1\n\
             previous {ZERO} old-b.rs\n\
             filename b.rs\n"
        );
        let events = parse_chunks(&[text.as_bytes()])?;
        let previous: Vec<Option<Previous>> = events
            .iter()
            .filter_map(|event| match event {
                BlameEvent::Hunk(hunk) => Some(hunk.previous.clone()),
                BlameEvent::Commit(_) => None,
            })
            .collect();
        assert_eq!(
            previous,
            [
                Some(Previous {
                    sha: B.into(),
                    path: "a.rs".into()
                }),
                Some(Previous {
                    sha: ZERO.into(),
                    path: "old-b.rs".into()
                }),
            ]
        );
        Ok(())
    }

    /// A file name that is not UTF-8 comes back byte for byte, so it can be passed to git again.
    #[cfg(unix)]
    #[test]
    fn a_non_utf8_file_name_keeps_its_bytes() -> Result<()> {
        use std::os::unix::ffi::OsStrExt;
        let mut text = format!("{A} 1 1 1\nauthor X\nfilename ").into_bytes();
        text.extend_from_slice(b"caf\xe9.rs\n");
        let events = parse_chunks(&[&text])?;
        let Some(BlameEvent::Hunk(hunk)) = events.last() else {
            panic!("{events:?}");
        };
        assert_eq!(hunk.filename.as_os_str().as_bytes(), b"caf\xe9.rs");
        // Git's octal quoting of the same bytes gives the same name.
        assert_eq!(unquote(br#""caf\351.rs""#), b"caf\xe9.rs");
        Ok(())
    }

    /// C-style quoted names (a quote, a tab, a backslash) come back unquoted.
    #[test]
    #[cfg_attr(windows, ignore = "Windows file names cannot hold quotes or tabs")]
    fn quoted_file_names_are_unquoted() -> Result<()> {
        let text = format!(
            "{A} 1 1 1\n\
             author X\n\
             previous {B} \"old\\tname.rs\"\n\
             filename \"a\\\"b\\\\c.rs\"\n\
             {A} 2 2 1\n\
             filename \"\\303\\244.rs\"\n"
        );
        let events = parse_chunks(&[text.as_bytes()])?;
        let hunks: Vec<&BlameHunk> = events
            .iter()
            .filter_map(|event| match event {
                BlameEvent::Hunk(hunk) => Some(hunk),
                BlameEvent::Commit(_) => None,
            })
            .collect();
        assert_eq!(hunks[0].filename, Path::new("a\"b\\c.rs"));
        assert_eq!(hunks[1].filename, Path::new("ä.rs"));
        assert_eq!(
            hunks[0]
                .previous
                .as_ref()
                .map(|previous| previous.path.as_path()),
            Some(Path::new("old\tname.rs"))
        );

        let repo = Repo::new()?;
        repo.write("a\"b\tc.rs", "one\n")?;
        repo.commit("odd name")?;
        let map = repo.blame("a\"b\tc.rs")?;
        let (hunk, _) = map.line(1).context("line 1")?;
        assert_eq!(hunk.filename, Path::new("a\"b\tc.rs"));
        Ok(())
    }

    #[test]
    fn a_failing_git_reports_its_message() -> Result<()> {
        let repo = Repo::new()?;
        let error = blame_map(
            &GitBlame,
            &BlameRequest::new(&repo.path, "missing.txt"),
            &BlameCancel::new(),
        )
        .expect_err("no such file");
        assert!(error.to_string().contains("git blame failed"), "{error:#}");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cancel_kills_the_child_and_returns_promptly() -> Result<()> {
        let mut command = Command::new("sleep");
        command.arg("30");
        let cancel = BlameCancel::new();
        let canceller = cancel.clone();
        let (pid_sender, pid_receiver) = mpsc::channel();
        let killer = thread::spawn(move || {
            let pid: u32 = pid_receiver.recv().expect("pid");
            thread::sleep(Duration::from_millis(100));
            canceller.cancel();
            pid
        });
        let started = Instant::now();
        let outcome = stream_command(command, &cancel, &mut |_| {}, |pid| {
            pid_sender.send(pid).expect("send pid");
        })?;
        let took = started.elapsed();
        let pid = killer.join().expect("killer thread");
        assert_eq!(outcome, BlameOutcome::Cancelled);
        assert!(took < Duration::from_secs(5), "returned after {took:?}");
        assert!(!process_exists(pid), "child {pid} is still there");
        Ok(())
    }

    #[test]
    fn a_blame_cancelled_before_it_starts_runs_nothing() -> Result<()> {
        let cancel = BlameCancel::new();
        cancel.cancel();
        let request = BlameRequest::new("/nonexistent-repo", "a.txt");
        let outcome = GitBlame.blame(&request, &cancel, &mut |_| panic!("no events"))?;
        assert_eq!(outcome, BlameOutcome::Cancelled);
        Ok(())
    }
}
