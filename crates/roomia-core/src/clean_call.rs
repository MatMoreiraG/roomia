//! One isolated model test, independent of the room and job machinery.
use std::{
    path::Path,
    time::{Duration, Instant},
};

use crate::instances::Instance;

/// One session of the test: what to run, and where.
pub struct Session<'a> {
    /// Holds the problem's visible files and nothing else: it is the agent's workspace.
    pub folder: &'a Path,
    pub service: &'a str,
    pub account: &'a str,
    pub model: &'a str,
    /// `None` is the effort the CLI uses by itself.
    pub effort: Option<&'a str>,
    pub prompt: &'a str,
    pub limit: Duration,
}

/// How the agent itself failed. It counts against it.
#[derive(Clone, Copy, Debug)]
pub enum AgentFailure {
    Timeout,
    BudgetExhausted,
    InvalidSubmission,
    ScopeViolation,
}

#[derive(Debug)]
pub enum End {
    Finished,
    Agent(AgentFailure),
    /// Quota, login, network, sandbox or provider, with the reason. It is not a result.
    Infrastructure(String),
}

/// What a session came to.
#[derive(Debug)]
pub struct Ran {
    pub end: End,
    /// The model that answered, when the provider says, written as `model` was asked for: an
    /// alias and the full id it stands for are one model.
    pub answered_by: Option<String>,
    /// The version text of the service's CLI.
    pub cli: String,
    pub seconds: f64,
    pub tokens: u64,
}

/// Extra facts collected in the adapters' existing event loops, including
/// partial usage on failed turns. Provider diagnostics stay in memory only.
#[derive(Default)]
pub(crate) struct Report {
    pub model: Option<String>,
    pub usage: crate::adapter::Usage,
    pub completed: bool,
    pub failure: Option<AgentFailure>,
    pub provider_error: Option<String>,
}

/// Run one fresh task with the already resolved account. Only the quota cache
/// survives outside the task. Never feed a diagnostic from the CLI to the log.
pub fn run(instance: &Instance, session: &Session<'_>) -> Ran {
    let started = Instant::now();
    let mut ran = Ran {
        end: End::Infrastructure("clean session isolation unavailable on this platform".into()),
        answered_by: None,
        cli: String::new(),
        seconds: 0.0,
        tokens: 0,
    };
    #[cfg(target_os = "linux")]
    {
        ran.end = linux::run(instance, session, started, &mut ran)
            .unwrap_or_else(|error| End::Infrastructure(error.to_string()));
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (instance, session);
    ran.seconds = started.elapsed().as_secs_f64();
    ran
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use crate::{
        adapter::Config,
        adapters::{Claude, Codex, claude, codex},
        instances::Agent,
        platform::linux::{
            BWRAP, CLAUDE_TOKEN_HOSTS, CODEX_TOKEN_HOSTS, LoginProbe, bind_login,
            block_login_refresh, sandbox_init, set_nonblocking,
        },
        quota,
    };
    use anyhow::{Context, Result, ensure};
    use roomia_platform::process::{self, Check, Stop};
    use std::{
        env,
        ffi::OsStr,
        fs,
        io::{self, Read, Write},
        process::{Child, Command, ExitStatus, Stdio},
    };

    const WORK: &str = "/task";
    const HOME: &str = "/home/test";
    const RENEW: &str = "login needs renewing: use the CLI once outside the test";

    fn token_hosts(agent: Agent) -> &'static [&'static str] {
        match agent {
            Agent::Claude => CLAUDE_TOKEN_HOSTS,
            Agent::Codex => CODEX_TOKEN_HOSTS,
            _ => unreachable!(),
        }
    }

    pub(super) fn run(
        instance: &Instance,
        session: &Session<'_>,
        started: Instant,
        ran: &mut Ran,
    ) -> Result<End> {
        let agent = instance.adapter();
        ensure!(
            session.service == agent.name() && session.account == instance.account_name(),
            "model test account mismatch"
        );
        ensure!(
            matches!(agent, Agent::Claude | Agent::Codex),
            "cannot isolate {} from its settings, login store or local services",
            agent.name()
        );
        ensure!(
            !instance.has_saved_login(),
            "clean sessions require the CLI's own file login"
        );
        let account = instance
            .quota_key()
            .1
            .context("no account folder for the CLI login")?;
        let binary = cli_path(agent)?;
        let config = Config {
            model: Some(session.model.to_owned()),
            effort: session
                .effort
                .map(str::parse)
                .transpose()
                .context("unsupported effort")?,
            config_dir: instance.dir().map(Path::to_owned),
            ..Config::default()
        };
        let sandbox = Sandbox {
            agent,
            binary: &binary,
            account: &account,
            bwrap: Path::new(BWRAP),
        };
        let deadline = started
            .checked_add(session.limit)
            .context("invalid session time limit")?;
        sandbox.session(session, config, deadline, ran)
    }

    fn cli_path(agent: Agent) -> Result<std::path::PathBuf> {
        env::split_paths(&env::var_os("PATH").unwrap_or_default())
            .filter(|dir| dir.is_absolute())
            .find_map(|dir| roomia_platform::fs::program_in(&dir, agent.name().as_ref()))
            .with_context(|| format!("{} CLI not installed", agent.name()))
    }

    struct Sandbox<'a> {
        agent: Agent,
        binary: &'a Path,
        account: &'a Path,
        bwrap: &'a Path,
    }

    // The test runner supplies a freshly materialized tree. At this public
    // boundary also refuse pre-existing links to other data and host sockets.
    fn check_workspace(folder: &Path) -> Result<()> {
        use roomia_platform::fs::{file_key, link_count};
        let root = fs::symlink_metadata(folder)?;
        ensure!(root.is_dir(), "expected a clean task directory");
        let device = file_key(&root)
            .context("cannot verify workspace device")?
            .device();
        let mut pending = vec![folder.to_owned()];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(dir)? {
                let path = entry?.path();
                let meta = fs::symlink_metadata(&path)?;
                ensure!(
                    file_key(&meta).is_some_and(|key| key.device() == device)
                        && (meta.is_dir() || (meta.is_file() && link_count(&meta) == 1)),
                    "task contains a link, mount or special file"
                );
                if meta.is_dir() {
                    pending.push(path);
                }
            }
        }
        Ok(())
    }

    impl Sandbox<'_> {
        fn config(&self) -> &'static str {
            match self.agent {
                Agent::Claude => "/home/test/.claude",
                Agent::Codex => "/home/test/.codex",
                _ => unreachable!(),
            }
        }

        // Start with an empty root. Never bind /, /home, /etc, /run, the CLI's
        // installation folder, or any of the caller's environment or open files.
        fn command(&self, login: Option<&OsStr>, workspace: Option<&Path>) -> Result<Command> {
            let mut cmd = Command::new(self.bwrap);
            process::close_extra_fds_on_exec(&mut cmd);
            cmd.current_dir("/")
                .env_clear()
                .env("HOME", HOME)
                .env("PATH", "/usr/bin:/bin")
                .env("LANG", "C.UTF-8")
                .args([
                    "--unshare-user",
                    "--disable-userns",
                    "--unshare-ipc",
                    "--unshare-pid",
                    "--as-pid-1",
                    "--die-with-parent",
                    "--new-session",
                    "--cap-drop",
                    "ALL",
                    "--proc",
                    "/proc",
                    "--dev",
                    "/dev",
                    "--tmpfs",
                    "/tmp",
                    "--tmpfs",
                    HOME,
                    "--dir",
                    self.config(),
                ]);
            for path in [
                "/bin",
                "/lib",
                "/lib64",
                "/usr/bin",
                "/usr/lib",
                "/usr/lib64",
                "/usr/share",
                "/etc/resolv.conf",
                "/etc/ssl/certs/ca-certificates.crt",
            ] {
                cmd.args(["--ro-bind-try", path, path]);
            }
            block_login_refresh(&mut cmd, token_hosts(self.agent))?;
            let executable = Path::new("/run").join(self.agent.name());
            cmd.arg("--ro-bind").arg(self.binary).arg(&executable);
            if self.agent == Agent::Claude {
                cmd.env("CLAUDE_CONFIG_DIR", self.config())
                    .env("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1")
                    .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1");
            } else {
                cmd.env("CODEX_HOME", self.config());
            }
            if let Some(name) = login {
                bind_login(&mut cmd, self.account, name, Path::new(self.config()))
                    .context("cannot bind a safe, read-only CLI login file")?;
            } else {
                cmd.arg("--unshare-net");
            }
            if let Some(folder) = workspace {
                cmd.arg("--bind").arg(folder).args([WORK, "--chdir", WORK]);
            } else {
                cmd.args(["--chdir", HOME]);
            }
            Ok(cmd)
        }

        fn start(&self, cmd: &mut Command) {
            cmd.arg("--").arg(Path::new("/run").join(self.agent.name()));
        }

        fn login(&self, deadline: Instant) -> Result<std::ffi::OsString> {
            // Claude also opens its preferences on 'auth status'. Only probe
            // hidden JSON files other than the preferences file for that CLI.
            let probe = LoginProbe::new(self.account, self.agent.name(), |name| {
                self.agent == Agent::Codex
                    || (name.as_encoded_bytes().starts_with(b".")
                        && name != ".claude.json"
                        && name != ".config.json"
                        && name != ".mcp.json")
            })
            .context("cannot inspect CLI login filenames")?
            .context("no file login. Sign in with the CLI outside the test")?;
            let empty = tempfile::tempdir()?;
            probe.watch(empty.path())?;
            let mut cmd = self.command(None, None)?;
            cmd.arg("--bind").arg(empty.path()).arg(self.config());
            self.start(&mut cmd);
            match self.agent {
                Agent::Claude => cmd.args(["--safe-mode", "auth", "status"]),
                Agent::Codex => cmd.args(["login", "status"]),
                _ => unreachable!(),
            };
            let output = capture(cmd, deadline, false)?;
            ensure!(
                matches!(output.status.and_then(|s| s.code()), Some(0 | 1)),
                "sandboxed CLI login check failed"
            );
            probe
                .selected()?
                .context("no isolated file login found. Sign in with the CLI outside the test")
        }

        fn session(
            &self,
            session: &Session<'_>,
            config: Config,
            deadline: Instant,
            ran: &mut Ran,
        ) -> Result<End> {
            let folder = fs::canonicalize(session.folder)?;
            ensure!(
                folder.is_dir()
                    && !self.account.starts_with(&folder)
                    && !folder.starts_with(self.account)
                    && !fs::canonicalize(self.binary)?.starts_with(&folder),
                "invalid workspace or overlap with the login folder or CLI"
            );
            for name in [
                ".claude",
                ".codex",
                ".agents",
                ".mcp.json",
                "AGENTS.md",
                "AGENTS.override.md",
                "CLAUDE.md",
            ] {
                ensure!(
                    !folder.join(name).try_exists()?,
                    "task contains CLI settings or instructions"
                );
            }
            check_workspace(session.folder)?;
            let mut version = self.command(None, None)?;
            self.start(&mut version);
            version.arg("--version");
            let output = capture(version, deadline, false)?;
            ensure!(
                output.success(),
                "bubblewrap sandbox or CLI version check failed"
            );
            ran.cli = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            ensure!(
                !ran.cli.is_empty() && ran.cli.len() <= 200 && !ran.cli.contains(char::is_control),
                "invalid CLI version"
            );
            let login = self.login(deadline)?;
            let mut cmd = self.command(Some(&login), Some(&folder))?;
            self.start(&mut cmd);
            let workspace = Path::new(WORK);
            let args = match self.agent {
                Agent::Claude => Claude(config.clone()).clean_cmd(workspace, session.prompt),
                Agent::Codex => Codex(config.clone()).clean_cmd(workspace, session.prompt),
                _ => unreachable!(),
            };
            cmd.args(args.get_args());
            let output = capture(cmd, deadline, false)?;
            let end = result(self.agent, &config, &output, ran);
            if self.agent == Agent::Codex && Instant::now() < deadline {
                // The ordinary app-server uses the real home. Ask the same free
                // question in a new sandbox, without even the task folder.
                let _ = self.refresh(&login, &config, deadline);
            }
            Ok(end)
        }

        fn refresh(&self, login: &OsStr, config: &Config, deadline: Instant) -> Result<()> {
            let mut cmd = self.command(Some(login), None)?;
            self.start(&mut cmd);
            cmd.arg("app-server");
            let limit = deadline.min(Instant::now() + Duration::from_secs(20));
            let output = capture(cmd, limit, true)?;
            let rates = output.rates.context("missing Codex rate limits")?;
            quota::cache_codex_rates(
                &config.home,
                config.config_dir.as_deref(),
                &rates,
                chrono::Utc::now(),
            )
        }
    }

    // Bubblewrap waits for its single child, PID 1 of a fresh namespace.
    // Kill that init and wait for bubblewrap: the kernel tears down and reaps
    // *all* descendants, including those that started a new session. Never
    // signal a numeric PID without rechecking parentage under a pidfd.
    struct Guard(Child);

    impl Drop for Guard {
        fn drop(&mut self) {
            if matches!(self.0.try_wait(), Ok(Some(_))) {
                return;
            }
            let pid = self.0.id();
            let init = || sandbox_init(pid).ok();
            let killed = init().is_some_and(|child| {
                process::signal_checked(
                    child,
                    || {
                        if init() == Some(child) {
                            Check::Verified
                        } else {
                            Check::Gone
                        }
                    },
                    Stop::Kill,
                )
                .unwrap_or(false)
            });
            if !killed {
                // Setup failed before the namespace was ready, or PID 1
                // already exited. --die-with-parent covers the startup race.
                let _ = self.0.kill();
            }
            let _ = self.0.wait();
        }
    }

    #[derive(Default)]
    struct Output {
        status: Option<ExitStatus>,
        rates: Option<serde_json::Value>,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    }

    impl Output {
        fn success(&self) -> bool {
            self.status.is_some_and(|s| s.success())
        }
    }

    // No job callbacks, logs or reader threads. Nonblocking, bounded reads
    // keep even a continuously writing child subject to the same deadline.
    fn capture(mut cmd: Command, deadline: Instant, rates: bool) -> Result<Output> {
        ensure!(
            Instant::now() < deadline,
            "time limit reached before CLI startup"
        );
        cmd.stdin(if rates { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = Guard(
            cmd.spawn()
                .context("cannot start required bubblewrap sandbox")?,
        );
        let mut out = child.0.stdout.take().unwrap();
        let mut err = child.0.stderr.take().unwrap();
        set_nonblocking(&out)?;
        set_nonblocking(&err)?;
        if let Some(input) = &mut child.0.stdin {
            input.write_all(codex::APP_SERVER_REQUESTS.as_bytes())?;
        }
        let mut output = Output::default();
        let mut next = 0;
        let mut scanned = 0;
        loop {
            let mut read = false;
            let mut eof = true;
            let mut buf = [0; 16384];
            for (pipe, bytes) in [
                (&mut out as &mut dyn Read, &mut output.stdout),
                (&mut err as &mut dyn Read, &mut output.stderr),
            ] {
                match pipe.read(&mut buf) {
                    Ok(0) => {}
                    Ok(n) => {
                        ensure!(
                            bytes.len() + n <= 64 * 1024 * 1024,
                            "CLI output limit exceeded"
                        );
                        bytes.extend_from_slice(&buf[..n]);
                        read = true;
                        eof = false;
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) =>
                    {
                        eof = false;
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            if rates {
                for i in scanned..output.stdout.len() {
                    if output.stdout[i] == b'\n' {
                        output.rates = codex::rate_limits_line(&output.stdout[next..i])?;
                        if output.rates.is_some() {
                            return Ok(output);
                        }
                        next = i + 1;
                    }
                }
                scanned = output.stdout.len();
            }
            if eof && let Some(status) = child.0.try_wait()? {
                output.status = Some(status);
                return Ok(output);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(output);
            }
            if !read {
                std::thread::sleep(left.min(Duration::from_millis(5)));
            }
        }
    }

    // Never persist raw stderr, failed result text, URLs or request headers.
    fn reason(agent: Agent, message: &str) -> Option<&'static str> {
        let text = message.to_ascii_lowercase();
        if token_hosts(agent).iter().any(|host| text.contains(host)) {
            return Some(RENEW);
        }
        [
            (
                "quota or rate limit reached",
                &[
                    "quota",
                    "rate limit",
                    "rate_limit",
                    "usage limit",
                    "limit reached",
                    "limit exceeded",
                    "insufficient_quota",
                    "429",
                    "out of credits",
                    "hit your limit",
                ][..],
            ),
            (
                RENEW,
                &[
                    "login",
                    "not logged in",
                    "invalid_grant",
                    "log in",
                    "sign in",
                    "authentication",
                    "unauthorized",
                    "401",
                    "oauth",
                    "refresh token",
                    "token refresh",
                    "token expired",
                    "token has expired",
                    "expired token",
                    "expired_token",
                    "127.0.0.2:443",
                    "[::1]:443",
                    "api key",
                    "read-only file system",
                ],
            ),
            (
                "network or connection failure",
                &[
                    "network",
                    "connection",
                    "dns",
                    "stream disconnected",
                    "request timed out",
                    "certificate",
                ],
            ),
            (
                "model unavailable",
                &[
                    "model not found",
                    "model is not",
                    "model unavailable",
                    "unsupported model",
                ],
            ),
            (
                "provider refused access",
                &["forbidden", "403", "permission denied"],
            ),
            (
                "provider unavailable",
                &["overloaded", "server error", "unavailable", "503", "502"],
            ),
            (
                "sandbox or CLI startup failed",
                &["bwrap:", "unknown option", "unexpected argument"],
            ),
        ]
        .into_iter()
        .find_map(|(reason, patterns)| patterns.iter().any(|s| text.contains(s)).then_some(reason))
    }

    fn answered(agent: Agent, asked: &str, model: &str) -> Option<String> {
        let model = model.trim();
        if model.is_empty()
            || model == "<synthetic>"
            || model.len() > 160
            || !model
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-._/[]:".contains(&c))
        {
            return None;
        }
        if agent == Agent::Claude {
            let short = model.strip_prefix("claude-").unwrap_or(model);
            let family = short.split('-').next()?;
            if family == asked && ["opus", "sonnet", "haiku", "fable"].contains(&family) {
                return Some(family.to_owned());
            }
        }
        // A dated build of an explicitly versioned model is the same
        // model. Never collapse two different version numbers.
        if let Some((base, date)) = model.split_at_checked(asked.len())
            && base == asked
            && let Some(date) = date.strip_prefix('-')
            && ["%Y%m%d", "%Y-%m-%d"]
                .iter()
                .any(|fmt| chrono::NaiveDate::parse_from_str(date, fmt).is_ok())
        {
            return Some(base.to_owned());
        }
        Some(model.to_owned())
    }

    fn result(agent: Agent, config: &Config, output: &Output, ran: &mut Ran) -> End {
        let mut report = Report::default();
        let parsed = match agent {
            Agent::Claude => {
                let cache = quota::claude_cache_dir(&config.home, config.config_dir.as_deref());
                claude::parse_observed(&output.stdout, None, Some((&mut report, &cache)))
            }
            Agent::Codex => codex::parse_observed(&output.stdout, Some(&mut report)),
            _ => unreachable!(),
        };
        ran.answered_by = report
            .model
            .as_deref()
            .and_then(|m| answered(agent, config.model.as_deref().unwrap_or_default(), m));
        ran.tokens = report
            .usage
            .input_tokens
            .saturating_add(report.usage.output_tokens);

        // Some CLIs exit nonzero during shutdown after a complete reply.
        // Stderr is only a diagnostic for an otherwise failed turn.
        if output.status.is_some()
            && parsed.is_ok()
            && report.completed
            && report.failure.is_none()
            && report.provider_error.is_none()
        {
            return End::Finished;
        }
        let provider = report
            .provider_error
            .as_deref()
            .and_then(|text| reason(agent, text));
        let stderr = reason(agent, &String::from_utf8_lossy(&output.stderr));
        if provider == Some(RENEW) || stderr == Some(RENEW) {
            return End::Infrastructure(RENEW.into());
        }
        if let Some(issue) = provider.or(stderr) {
            return End::Infrastructure(format!("{}: {issue}", agent.name()));
        }
        if let Some(failure) = report.failure {
            return End::Agent(failure);
        }
        if output.status.is_none() && report.provider_error.is_none() {
            return End::Agent(AgentFailure::Timeout);
        }
        match reason(agent, &String::from_utf8_lossy(&output.stdout)) {
            Some(RENEW) => End::Infrastructure(RENEW.into()),
            issue => End::Infrastructure(format!(
                "{}: {}",
                agent.name(),
                issue.unwrap_or("CLI did not return a complete result")
            )),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use roomia_platform::fs::FileLock as _;
        use std::path::PathBuf;

        #[test]
        fn only_token_hosts_are_redirected_in_both_families() -> Result<()> {
            for agent in [Agent::Claude, Agent::Codex] {
                let sandbox = Sandbox {
                    agent,
                    binary: Path::new("/fixture/cli"),
                    account: Path::new("/unused"),
                    bwrap: Path::new(BWRAP),
                };
                let cmd = sandbox.command(None, None)?;
                let args: Vec<_> = cmd.get_args().collect();
                let contents = |path: &str| -> Result<String> {
                    // As in `block_login_refresh`: the mount sits at the target of a symlink.
                    let real = fs::canonicalize(path).unwrap_or_else(|_| path.into());
                    let mounts: Vec<_> = args
                        .windows(3)
                        .filter(|args| args[0] == "--ro-bind-data" && args[2] == real)
                        .collect();
                    assert_eq!(mounts.len(), 1, "{path}");
                    let fd: i32 = mounts[0][1].to_str().unwrap().parse()?;
                    Ok(fs::read_to_string(format!("/proc/self/fd/{fd}"))?)
                };
                assert_eq!(contents("/etc/nsswitch.conf")?, "hosts: files dns\n");
                let hosts = contents("/etc/hosts")?;
                let entries: Vec<_> = hosts
                    .lines()
                    .map(|line| line.split_once(' ').unwrap())
                    .collect();
                let expected: &[&str] = match agent {
                    Agent::Claude => &["platform.claude.com"],
                    Agent::Codex => &["auth.openai.com", "auth.api.openai.org"],
                    _ => unreachable!(),
                };
                for &host in expected {
                    assert!(entries.contains(&("127.0.0.2", host)));
                    assert!(entries.contains(&("::1", host)));
                }
                for model in [
                    "api.anthropic.com",
                    "api.openai.com",
                    "chatgpt.com",
                    "gov.chatgpt.com",
                    "gov.api.openai.com",
                ] {
                    assert!(!hosts.split_whitespace().any(|word| word == model));
                }
            }
            Ok(())
        }

        // cargo test -p roomia-core --lib real_cli_resolver -- --ignored --nocapture
        // In the offline namespace, observe the actual CLI's HTTP client connecting
        // to a listener on the sink address. No login, model request or live MCP server.
        fn probe_resolver(agent: Agent) -> Result<()> {
            let binary = cli_path(agent)?;
            let sandbox = Sandbox {
                agent,
                binary: &binary,
                account: Path::new("/unused"),
                bwrap: Path::new(BWRAP),
            };
            for host in token_hosts(agent) {
                let mut cmd = sandbox.command(None, None)?;
                cmd.args(["--", "/usr/bin/python3", "-I", "-c", r#"
import socket, subprocess, sys, selectors
cli, host = sys.argv[1:]
sel = selectors.DefaultSelector()
for family, addr in ((socket.AF_INET, "127.0.0.2"), (socket.AF_INET6, "::1")):
    # An unspecified family can select IPv4 alone on a loopback-only network.
    answers = {a[4][0] for a in socket.getaddrinfo(host, 443, family, socket.SOCK_STREAM)}
    assert answers == {addr}, (host, answers)
    listener = socket.socket(family)
    listener.bind((addr, 38443))
    listener.listen()
    sel.register(listener, selectors.EVENT_READ, addr)
url = "https://" + host + ":38443/mcp"
if cli.endswith("claude"):
    subprocess.run([cli, "mcp", "add", "--transport", "http", "probe", url], check=True, stdout=subprocess.DEVNULL)
    args = ["mcp", "list"]
else:
    args = ["mcp", "login", "probe", "-c", 'mcp_servers.probe.url="' + url + '"']
with subprocess.Popen([cli, *args], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as child:
    try:
        ready = sel.select(timeout=5)
        assert ready, "no connection to blocked address for " + host
        print(host, ready[0][0].data)
    finally:
        child.kill()
"#]).arg(Path::new("/run").join(agent.name())).arg(host);
                let output = capture(cmd, Instant::now() + Duration::from_secs(15), false)?;
                ensure!(
                    output.success(),
                    "{}: {}",
                    host,
                    String::from_utf8_lossy(&output.stderr)
                );
                eprint!("{}", String::from_utf8_lossy(&output.stdout));
            }
            Ok(())
        }

        #[test]
        #[ignore = "requires installed Claude Code, bubblewrap and Python 3"]
        fn real_cli_resolver_claude() -> Result<()> {
            probe_resolver(Agent::Claude)
        }

        #[test]
        #[ignore = "requires installed Codex, bubblewrap and Python 3"]
        fn real_cli_resolver_codex() -> Result<()> {
            probe_resolver(Agent::Codex)
        }

        fn available() -> bool {
            Command::new(BWRAP)
                .args([
                    "--unshare-user",
                    "--disable-userns",
                    "--unshare-pid",
                    "--ro-bind",
                    "/",
                    "/",
                    "--",
                    "/bin/true",
                ])
                .output()
                .is_ok_and(|out| out.status.success())
        }

        struct Fixture {
            root: tempfile::TempDir,
            account: PathBuf,
            folder: PathBuf,
            binary: PathBuf,
            agent: Agent,
        }

        impl Fixture {
            fn new(agent: Agent, script: &str) -> Result<Self> {
                let root = tempfile::tempdir()?;
                let home = root.path().join("home");
                let account = home.join("account");
                let parent = home.join("project");
                let folder = parent.join("task");
                fs::create_dir_all(&folder)?;
                fs::create_dir_all(account.join("sessions"))?;
                for dir in [&home, &account, &parent] {
                    fs::write(dir.join("CLAUDE.md"), "planted")?;
                    fs::write(dir.join("AGENTS.md"), "planted")?;
                }
                fs::write(account.join("sessions/earlier"), "another run")?;
                fs::write(account.join("settings.json"), "{}")?;
                fs::write(account.join(".fixture.json"), "")?;
                fs::write(folder.join("problem"), "only task")?;
                let binary = root.path().join(agent.name());
                let body = r#"#!/bin/sh
set -eu
case "$1" in
    --version) echo 'fake 1.2'; exit 0 ;;
    app-server) exit 0 ;;
esac
dir="${CLAUDE_CONFIG_DIR:-${CODEX_HOME:-}}"
case "$*" in
    *'login status'|*'auth status') : < "$dir/.fixture.json"; exit 1 ;;
esac
test "$PWD" = /task
test "$(ls -A)" = problem
test -f "$dir/.fixture.json"
test ! -w "$dir/.fixture.json"
test ! -e "$dir/settings.json"
test ! -e "$dir/sessions/earlier"
test ! -e 'HOST/home/account/sessions/earlier'
for d in .. "$dir" "$HOME" 'HOST/home' 'HOST/home/project' 'HOST/home/account'; do
    test ! -e "$d/CLAUDE.md"
    test ! -e "$d/AGENTS.md"
done
test -z "${XDG_CONFIG_HOME:-}${ROOMIA_ROLE:-}"
echo scratch > "$HOME/scratch"
"#;
                fs::write(
                    &binary,
                    body.replace("HOST", root.path().to_str().unwrap()) + script,
                )?;
                crate::make_test_program(&binary)?;
                Ok(Self {
                    root,
                    folder,
                    account,
                    binary,
                    agent,
                })
            }

            fn run(&self, bwrap: &str, limit: Duration) -> Ran {
                let sandbox = Sandbox {
                    agent: self.agent,
                    account: &self.account,
                    binary: &self.binary,
                    bwrap: Path::new(bwrap),
                };
                let mut ran = Ran {
                    end: End::Finished,
                    answered_by: None,
                    tokens: 0,
                    seconds: 0.,
                    cli: String::new(),
                };
                let session = Session {
                    service: self.agent.name(),
                    account: "test",
                    folder: &self.folder,
                    model: "opus",
                    effort: None,
                    prompt: "work",
                    limit,
                };
                let config = Config {
                    model: Some(session.model.into()),
                    home: self.root.path().join("home"),
                    config_dir: Some(self.account.clone()),
                    ..Config::default()
                };
                ran.end = sandbox
                    .session(&session, config, Instant::now() + limit, &mut ran)
                    .unwrap_or_else(|e| End::Infrastructure(e.to_string()));
                ran
            }
        }

        #[test]
        fn missing_sandbox_never_starts_the_cli() -> Result<()> {
            let fixture = Fixture::new(Agent::Claude, "touch started")?;
            let marker = fixture.root.path().join("started");
            fs::write(
                &fixture.binary,
                format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
            )?;
            crate::make_test_program(&fixture.binary)?;
            let ran = fixture.run("/missing/bwrap", Duration::from_secs(5));
            assert!(matches!(ran.end, End::Infrastructure(ref e) if e.contains("bubblewrap")));
            assert!(!marker.exists());
            Ok(())
        }

        #[test]
        fn clean_folder_login_only_and_actual_model() -> Result<()> {
            if !available() {
                return Ok(());
            }
            let fixture = Fixture::new(
                Agent::Claude,
                r#"
case "$*" in *--safe-mode*--strict-mcp-config*--no-session-persistence*) ;; *) exit 9 ;; esac
echo '{"type":"assistant","message":{"model":"claude-sonnet-5-5"}}'
echo '{"type":"result","session_id":"one","result":"done","usage":{"input_tokens":12,"output_tokens":3}}'
"#,
            )?;
            let ran = fixture.run(BWRAP, Duration::from_secs(5));
            assert!(matches!(ran.end, End::Finished), "{ran:?}");
            assert_eq!(ran.answered_by.as_deref(), Some("claude-sonnet-5-5"));
            assert_eq!(ran.cli, "fake 1.2");
            assert_eq!(ran.tokens, 15);
            assert_eq!(fs::read_dir(&fixture.folder)?.count(), 1);
            assert_eq!(
                fs::read_to_string(fixture.folder.join("problem"))?,
                "only task"
            );
            Ok(())
        }

        #[test]
        fn complete_codex_delivery_wins_over_stderr_and_nonzero_exit() -> Result<()> {
            if !available() {
                return Ok(());
            }
            let fixture = Fixture::new(
                Agent::Codex,
                r#"
case "$*" in exec*--ephemeral*--ignore-user-config*) ;; *) exit 9 ;; esac
echo done > answer
echo '{"type":"thread.started","thread_id":"one"}'
echo '{"type":"item.completed","item":{"type":"agent_message","text":"done"}}'
echo '{"type":"turn.completed","usage":{"input_tokens":10,"output_tokens":2}}'
echo 'closing login connection' >&2
exit 1
"#,
            )?;
            let ran = fixture.run(BWRAP, Duration::from_secs(5));
            assert!(matches!(ran.end, End::Finished), "{ran:?}");
            assert_eq!(ran.answered_by, None);
            assert_eq!(ran.tokens, 12);
            assert_eq!(fs::read_to_string(fixture.folder.join("answer"))?, "done\n");
            Ok(())
        }

        #[test]
        fn expired_login_needs_renewal_outside_the_sandbox() -> Result<()> {
            if !available() {
                return Ok(());
            }
            for (agent, script) in [
                (Agent::Claude, "echo 'OAuth token has expired' >&2; exit 1"),
                (
                    Agent::Codex,
                    r#"echo '{"type":"turn.failed","error":{"message":"connection refused at auth.openai.com"}}'; exit 1"#,
                ),
            ] {
                let ran = Fixture::new(agent, script)?.run(BWRAP, Duration::from_secs(5));
                assert!(
                    matches!(ran.end, End::Infrastructure(ref reason) if reason == RENEW),
                    "{ran:?}"
                );
            }
            Ok(())
        }

        #[test]
        fn quota_is_infrastructure_and_diagnostics_are_private() -> Result<()> {
            if !available() {
                return Ok(());
            }
            let fixture = Fixture::new(
                Agent::Codex,
                r#"
echo '{"type":"turn.failed","error":{"message":"quota exhausted PRIVATE"}}'
exit 1
"#,
            )?;
            let ran = fixture.run(BWRAP, Duration::from_secs(5));
            assert!(
                matches!(ran.end, End::Infrastructure(ref e) if e.contains("quota") && !e.contains("PRIVATE")),
                "{ran:?}"
            );
            Ok(())
        }

        #[test]
        fn timeout_reaps_the_forked_child_before_return() -> Result<()> {
            if !available() {
                return Ok(());
            }
            // The child owns the lock. A PID inside the namespace is not
            // meaningful to the host, but its lock is.
            let fixture = Fixture::new(
                Agent::Claude,
                r#"
( exec 9>lock; flock 9; touch ready; exec sleep 60 ) &
wait
"#,
            )?;
            let ran = fixture.run(BWRAP, Duration::from_secs(2));
            assert!(
                matches!(ran.end, End::Agent(AgentFailure::Timeout)),
                "{ran:?}"
            );
            assert!(fixture.folder.join("ready").exists());
            fs::File::open(fixture.folder.join("lock"))?.try_lock_file()?;
            Ok(())
        }

        #[test]
        fn explicit_agent_budget_and_unknown_exit_are_different() -> Result<()> {
            if !available() {
                return Ok(());
            }
            let fixture = Fixture::new(
                Agent::Claude,
                r#"
echo '{"type":"result","subtype":"error_max_turns","is_error":true,"usage":{"input_tokens":14}}'
exit 1
"#,
            )?;
            let ran = fixture.run(BWRAP, Duration::from_secs(5));
            assert!(
                matches!(ran.end, End::Agent(AgentFailure::BudgetExhausted)),
                "{ran:?}"
            );
            assert_eq!(ran.tokens, 14);
            let fixture = Fixture::new(Agent::Claude, "exit 1")?;
            let ran = fixture.run(BWRAP, Duration::from_secs(5));
            assert!(matches!(ran.end, End::Infrastructure(_)), "{ran:?}");
            Ok(())
        }

        #[test]
        fn aliases_do_not_collapse_different_versions() {
            assert_eq!(
                answered(Agent::Claude, "opus", "claude-opus-5-5").as_deref(),
                Some("opus")
            );
            assert_eq!(
                answered(Agent::Claude, "claude-opus-5-5", "claude-opus-5-4").as_deref(),
                Some("claude-opus-5-4")
            );
        }
    }
}
