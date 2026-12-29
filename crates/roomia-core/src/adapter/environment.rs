use crate::quota;
use std::env;
use std::path::PathBuf;
use std::process::Command;

/// Sign-in variables per service that another account's session may carry.
const AUTH_VARS: &[(&str, &[&str])] = &[
    (
        "claude",
        &[
            "CLAUDE_CODE_OAUTH_TOKEN",
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_CUSTOM_HEADERS",
            "ANTHROPIC_BASE_URL",
        ],
    ),
    (
        "codex",
        &["OPENAI_API_KEY", "CODEX_API_KEY", "OPENAI_BASE_URL"],
    ),
];

/// The built-in `claude` and `codex` always run on the primary login. When roomia was started from
/// a session of another account (its `CLAUDE_CONFIG_DIR` or `CODEX_HOME` points elsewhere), the
/// child must not inherit that directory nor the session's sign-in variables.
pub(super) fn primary_env(cmd: &mut Command, adapter: &str, session: Option<PathBuf>) {
    let Some(variable) = quota::dir_variable(adapter) else {
        return;
    };
    let primary = quota::primary_dir(adapter);
    if session.is_none() || session == primary {
        return;
    }
    match quota::primary_override(adapter) {
        Some(primary) => cmd.env(variable, primary),
        None => cmd.env_remove(variable),
    };
    for (service, names) in AUTH_VARS {
        if *service == adapter {
            for name in *names {
                cmd.env_remove(name);
            }
        }
    }
}

/// Variables every spawned process may inherit: lookup paths, locale, terminal, proxy and CA.
const BASE_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LANGUAGE",
    "LC_ALL",
    "LC_CTYPE",
    "TERM",
    "COLORTERM",
    "NO_COLOR",
    "TZ",
    "TMPDIR",
    "TEMP",
    "TMP",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "CURL_CA_BUNDLE",
    "REQUESTS_CA_BUNDLE",
    "NODE_EXTRA_CA_CERTS",
    "SYSTEMROOT",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "PATHEXT",
    "COMSPEC",
    // Where Windows and its programs find the system and the shared program folders; none of
    // them holds a secret.
    "WINDIR",
    "SYSTEMDRIVE",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "PROGRAMW6432",
    "COMMONPROGRAMFILES",
    "COMMONPROGRAMFILES(X86)",
    "COMMONPROGRAMW6432",
    "ALLUSERSPROFILE",
    "PUBLIC",
    // Python's `getpass.getuser()` fails on Windows without it; the home's path names the user
    // anyway.
    "USERNAME",
    "OS",
    "PROCESSOR_ARCHITECTURE",
    "PROCESSOR_IDENTIFIER",
    "NUMBER_OF_PROCESSORS",
];

/// The roomia variables that a called agent, its Git hooks or roomia inside the sandbox read,
/// by name: a prefix would also pass an unrelated `ROOMIA_TOKEN`.
pub(crate) const ROOMIA_VARS: &[&str] = &[
    "ROOMIA_CALLS_RUNNER",
    "ROOMIA_CAN",
    "ROOMIA_CHANNEL_ROOM",
    "ROOMIA_DELEGATE",
    "ROOMIA_GIT_SCOPE",
    "ROOMIA_JOB",
    "ROOMIA_JOB_DRAFT",
    "ROOMIA_JOB_ROOM",
    "ROOMIA_LEADER_RUN",
    "ROOMIA_LOCAL_CTL",
    "ROOMIA_PRIMARY_CLAUDE_DIR",
    "ROOMIA_PRIMARY_CODEX_DIR",
    "ROOMIA_ROLE",
    "ROOMIA_ROOM_WRITES",
];

/// What an adapter's own CLI reads besides [`BASE_ENV`]: the prefixes of its provider's own
/// namespace, and single names where a prefix would reach other services' secrets
/// (`GITHUB_APP_PRIVATE_KEY`, `GOOGLE_CLIENT_SECRET`). None of them passes a login: roomia never
/// hands a CLI a key or token from the caller's environment ([`names_a_login`]). Each CLI signs in
/// with its own login, or an older account's saved token or key ([`Config::env`]); a new API key is
/// used through OpenCode, which keeps it itself.
pub(crate) fn adapter_env_allow(
    adapter: &str,
) -> (&'static [&'static str], &'static [&'static str]) {
    match adapter {
        "claude" => (&["CLAUDE_", "ANTHROPIC_"], &[]),
        "codex" => (&["CODEX_", "OPENAI_"], &[]),
        "agy" => (&["GEMINI_"], &[]),
        // Its login can live in the desktop keyring, reached over the session bus.
        "copilot" => (
            &["COPILOT_"],
            &["GH_HOST", "DBUS_SESSION_BUS_ADDRESS", "XDG_RUNTIME_DIR"],
        ),
        "opencode" => (&["OPENCODE_"], &[]),
        "local" => (
            &[],
            &[
                "OPENCODE_CONFIG",
                "OPENCODE_CONFIG_DIR",
                "OPENCODE_CONFIG_CONTENT",
            ],
        ),
        "cursor" => (&["CURSOR_"], &[]),
        "devin" => (&["DEVIN_", "WINDSURF_"], &[]),
        _ => (&[], &[]),
    }
}

/// Variables that hold one URL roomia passes on for everyone (proxies, Rust's download mirrors),
/// which may carry a user name and password. Any other `*_URL` or `*_HOST` that passes, such as
/// Copilot's `GH_HOST`, is checked the same way, and also dropped when it has a query, which can
/// carry a key.
const URL_VARS: &[&str] = &[
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "RUSTUP_DIST_SERVER",
    "RUSTUP_UPDATE_ROOT",
];

/// `url` without the user name and password before its host, or `None` when it has none.
fn without_userinfo(url: &str) -> Option<String> {
    // Only a real scheme ends at `://`; a password may hold one too.
    let scheme_end = url.find("://").filter(|&at| {
        let mut chars = url[..at].chars();
        chars.next().is_some_and(|c| c.is_ascii_alphabetic())
            && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
    });
    let (scheme, rest) = match scheme_end {
        Some(at) => url.split_at(at + 3),
        None => ("", url),
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let at = rest[..end].rfind('@')?;
    Some(format!("{scheme}{}{}", &rest[at + 1..end], &rest[end..]))
}

/// What a passed variable's value becomes. One of [`URL_VARS`] loses the user name and password
/// before its host, and is dropped (`None`) when an `@` is still left (a password with an
/// unencoded `/`, `?` or `#`) or it isn't text. `Some(None)` keeps the value as it is.
pub(super) fn passed_value(
    key: &std::ffi::OsStr,
    value: &std::ffi::OsStr,
) -> Option<Option<String>> {
    let upper = key.to_string_lossy().to_ascii_uppercase();
    let address = upper.ends_with("_URL") || upper.ends_with("_HOST");
    if !URL_VARS.contains(&upper.as_str()) && !address {
        return Some(None);
    }
    let text = value.to_str()?;
    if address && !URL_VARS.contains(&upper.as_str()) && text.contains('?') {
        return None;
    }
    match without_userinfo(text) {
        Some(clean) if !clean.contains('@') => Some(Some(clean)),
        None if !text.contains('@') => Some(None),
        _ => None,
    }
}

/// Restrict the inherited environment of `cmd` to `BASE_ENV`, the variables starting with one of
/// `prefixes` and those named in `names`. Variables already set (or removed) on `cmd` stay, but a
/// proxy or mirror URL, inherited or set, keeps its host and loses any user name and password,
/// see [`passed_value`]. Call it after everything else is set on `cmd`.
///
/// The variables kept by a prefix or a name are set on `cmd` explicitly, so a sandbox that wraps
/// it (which passes on only `BASE_ENV` and what the command sets) hands them on too.
pub(crate) fn restrict_env(cmd: &mut Command, prefixes: &[&str], names: &[&str]) {
    let windows = cfg!(windows);
    let explicit: Vec<std::ffi::OsString> = cmd.get_envs().map(|(key, _)| key.to_owned()).collect();
    // Removing (not `env_clear`) keeps each removal visible in `get_envs`, which `wrap` copies.
    for (key, value) in env::vars_os() {
        if explicit.iter().any(|name| same_var(&key, name, windows)) {
            continue;
        }
        let base = env_allowed(&key, &[], &[], &[], windows);
        if !base && !env_allowed(&key, prefixes, names, &[], windows) {
            cmd.env_remove(key);
            continue;
        }
        match passed_value(&key, &value) {
            None => {
                cmd.env_remove(key);
            }
            Some(Some(clean)) => {
                cmd.env(key, clean);
            }
            Some(None) if !base => {
                cmd.env(key, value);
            }
            Some(None) => {}
        }
    }
    // A value set on the command is kept, but a proxy in it loses its login like an inherited one.
    let set: Vec<_> = cmd
        .get_envs()
        .filter_map(|(key, value)| Some((key.to_owned(), value?.to_owned())))
        .collect();
    for (key, value) in set {
        match passed_value(&key, &value) {
            None => {
                cmd.env_remove(key);
            }
            Some(Some(clean)) => {
                cmd.env(key, clean);
            }
            Some(None) => {}
        }
    }
}

/// Restricts `cmd` to what `adapter`'s own CLI reads, for a command roomia runs outside an agent
/// call (a quota or catalog check), as [`Config::env_args`] does for a call.
pub(crate) fn restrict_for(cmd: &mut Command, adapter: &str) {
    let (prefixes, names) = adapter_env_allow(adapter);
    restrict_env(cmd, prefixes, names);
    cmd.env_remove(crate::wake_opencode::PASSWORD_ENV);
}

/// Whether `a` and `b` name the same variable. Windows ignores case in variable names (its own
/// are spelled `Path` and `SystemRoot`), so there removing `Path` would remove an explicit `PATH`.
fn same_var(a: &std::ffi::OsStr, b: &std::ffi::OsStr, windows: bool) -> bool {
    if windows {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

/// Whether a variable may hold a login or point a CLI at another way to sign in. Its name holds
/// one of [`LOGIN_WORDS`] anywhere (`ANTHROPIC_APIKEY` and `OPENAI_BEARER` as much as
/// `ANTHROPIC_API_KEY`), or it is one of [`LOGIN_SETTINGS`]: a gateway, Bedrock, Vertex or
/// Foundry setup is an API key's world, which roomia leaves to OpenCode. The few settings in
/// [`SETTINGS_WITH_LOGIN_WORDS`] pass all the same.
fn names_a_login(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    if SETTINGS_WITH_LOGIN_WORDS.contains(&upper.as_str()) {
        return false;
    }
    // `PATH` is a file's place, never a login (`CLAUDE_CODE_GIT_BASH_PATH`).
    let words = upper.replace("PATH", "_");
    LOGIN_WORDS.iter().any(|word| words.contains(word)) || LOGIN_SETTINGS.contains(&upper.as_str())
}

/// Parts of a variable name that mark a login.
const LOGIN_WORDS: &[&str] = &[
    "KEY", "TOKEN", "SECRET", "PASS", "AUTH", "BEARER", "CRED", "COOKIE", "SESSION", "PRIVATE",
    "HEADER", "PAT",
];

/// Settings that send a CLI to an API gateway or a cloud account instead of its own login.
const LOGIN_SETTINGS: &[&str] = &[
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_BEDROCK_BASE_URL",
    "ANTHROPIC_VERTEX_BASE_URL",
    "ANTHROPIC_VERTEX_PROJECT_ID",
    "ANTHROPIC_FOUNDRY_BASE_URL",
    "ANTHROPIC_FOUNDRY_RESOURCE",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "OPENAI_BASE_URL",
    "OPENAI_ORGANIZATION",
    "OPENAI_PROJECT",
    "GOOGLE_GENAI_USE_VERTEXAI",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_LOCATION",
];

/// Plain settings whose names happen to hold a login word.
const SETTINGS_WITH_LOGIN_WORDS: &[&str] = &[
    "CLAUDE_CODE_MAX_OUTPUT_TOKENS",
    "CLAUDE_CODE_FILE_READ_MAX_OUTPUT_TOKENS",
    // Where the desktop keyring's bus is, not a login.
    "DBUS_SESSION_BUS_ADDRESS",
];

/// Whether the inherited variable `key` may stay: it is on `BASE_ENV`, starts with one of
/// `prefixes` (an empty one matches nothing) or is one of `names`, and does not hold a login
/// ([`names_a_login`]), or was set on the command. On Windows names compare without case.
pub(super) fn env_allowed(
    key: &std::ffi::OsStr,
    prefixes: &[&str],
    names: &[&str],
    explicit: &[std::ffi::OsString],
    windows: bool,
) -> bool {
    BASE_ENV
        .iter()
        .any(|name| same_var(key, std::ffi::OsStr::new(name), windows))
        || key.to_str().is_some_and(|key| {
            !names_a_login(key)
                && (prefixes
                    .iter()
                    .filter(|prefix| !prefix.is_empty())
                    .any(|prefix| {
                        if windows {
                            key.get(..prefix.len())
                                .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
                        } else {
                            key.starts_with(prefix)
                        }
                    })
                    || names
                        .iter()
                        .any(|name| same_var(key.as_ref(), std::ffi::OsStr::new(name), windows)))
        })
        || explicit.iter().any(|name| same_var(key, name, windows))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::{Config, login_check_command};

    #[test]
    fn no_login_passes_from_the_callers_environment() {
        let allowed = |key: &str, adapter: &str| {
            let (prefixes, names) = adapter_env_allow(adapter);
            env_allowed(std::ffi::OsStr::new(key), prefixes, names, &[], false)
        };
        for (key, adapter) in [
            ("ANTHROPIC_API_KEY", "claude"),
            ("ANTHROPIC_AUTH_TOKEN", "claude"),
            ("ANTHROPIC_CUSTOM_HEADERS", "claude"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "claude"),
            ("OPENAI_API_KEY", "codex"),
            ("CODEX_API_KEY", "codex"),
            ("GEMINI_API_KEY", "agy"),
            ("GOOGLE_API_KEY", "agy"),
            ("GOOGLE_APPLICATION_CREDENTIALS", "agy"),
            ("GH_TOKEN", "copilot"),
            ("GITHUB_TOKEN", "copilot"),
            ("COPILOT_GITHUB_TOKEN", "copilot"),
            ("CURSOR_API_KEY", "cursor"),
            ("DEVIN_API_KEY", "devin"),
            ("ANTHROPIC_APIKEY", "claude"),
            ("CLAUDE_CODE_OAUTHTOKEN", "claude"),
            ("ANTHROPIC_BASE_URL", "claude"),
            ("CLAUDE_CODE_USE_BEDROCK", "claude"),
            ("OPENAI_BEARER", "codex"),
            ("OPENAI_ACCESSKEY", "codex"),
            ("CODEX_KEY2", "codex"),
            ("OPENAI_BASE_URL", "codex"),
            ("GEMINI_PRIVATE", "agy"),
            ("GOOGLE_GENAI_USE_VERTEXAI", "agy"),
            ("COPILOT_GH_SESSION", "copilot"),
            ("CURSOR_SESSION", "cursor"),
            ("DEVIN_PASS", "devin"),
        ] {
            assert!(!allowed(key, adapter), "{key} reached {adapter}");
        }
        for (key, adapter) in [
            ("CLAUDE_CODE_MAX_OUTPUT_TOKENS", "claude"),
            ("ANTHROPIC_MODEL", "claude"),
            ("CODEX_HOME", "codex"),
            ("GEMINI_MODEL", "agy"),
            ("CLAUDE_CODE_GIT_BASH_PATH", "claude"),
            ("GH_HOST", "copilot"),
        ] {
            assert!(allowed(key, adapter), "{key} was dropped for {adapter}");
        }
        let value = |key: &str, value: &str| {
            passed_value(std::ffi::OsStr::new(key), std::ffi::OsStr::new(value))
        };
        assert_eq!(value("GH_HOST", "github.example"), Some(None));
        assert_eq!(
            value("GH_HOST", "https://u:sk@github.example"),
            Some(Some("https://github.example".into()))
        );
        assert_eq!(value("CODEX_PROXY_URL", "https://gw.example/?key=sk"), None);
    }

    #[test]
    fn windows_variable_names_compare_without_case() {
        let os = |name: &str| std::ffi::OsString::from(name);
        let prefixes = ["CLAUDE_"];
        let explicit = [os("PATH")];
        for (key, windows, allowed) in [
            ("Path", true, true),
            ("SystemRoot", true, true),
            ("ComSpec", true, true),
            ("claude_config_dir", true, true),
            ("path", true, true),
            ("GH_TOKEN", true, false),
            ("Gh_Token", true, false),
            ("SystemRoot", false, false),
            ("claude_config_dir", false, false),
            ("path", false, false),
            ("PATH", false, true),
        ] {
            assert_eq!(
                env_allowed(
                    std::ffi::OsStr::new(key),
                    &prefixes,
                    &[],
                    &explicit,
                    windows
                ),
                allowed,
                "{key} on windows={windows}"
            );
        }
        // An empty prefix matches nothing.
        assert!(!env_allowed(
            std::ffi::OsStr::new("GH_TOKEN"),
            &[""],
            &[],
            &[],
            false
        ));
        // Names match whole, never as a start.
        for (key, allowed) in [("ROOMIA_ROLE", true), ("ROOMIA_ROLE_TOKEN", false)] {
            assert_eq!(
                env_allowed(std::ffi::OsStr::new(key), &[], &["ROOMIA_ROLE"], &[], false),
                allowed,
                "{key}"
            );
        }
    }

    /// cargo sets `CARGO_PKG_NAME` for every test: kept by a prefix, it must be set on the
    /// command explicitly, so a sandbox wrapping it (which keeps only what is set) passes it on.
    #[test]
    fn variables_kept_by_a_prefix_are_set_explicitly() {
        let inherited = std::env::var_os("CARGO_PKG_NAME").unwrap();
        let mut cmd = Command::new("true");
        restrict_env(&mut cmd, &["CARGO_PKG_"], &[]);
        let envs: std::collections::BTreeMap<_, _> = cmd.get_envs().collect();
        assert_eq!(
            envs[std::ffi::OsStr::new("CARGO_PKG_NAME")],
            Some(inherited.as_os_str())
        );
        assert_eq!(envs[std::ffi::OsStr::new("CARGO_MANIFEST_DIR")], None);
        // A value the caller set wins over the inherited one.
        let mut cmd = Command::new("true");
        cmd.env("CARGO_PKG_NAME", "mine");
        restrict_env(&mut cmd, &["CARGO_PKG_"], &[]);
        let envs: std::collections::BTreeMap<_, _> = cmd.get_envs().collect();
        assert_eq!(
            envs[std::ffi::OsStr::new("CARGO_PKG_NAME")],
            Some(std::ffi::OsStr::new("mine"))
        );
    }

    /// On Windows the system's own variables (spelled `Path`, `SystemRoot`) must survive, or
    /// nothing the agent starts finds a program or the network stack.
    #[cfg(windows)]
    #[test]
    fn restrict_env_keeps_the_windows_system_variables_in_any_case() {
        let mut cmd = Command::new("cmd.exe");
        restrict_env(&mut cmd, &[], &[]);
        for (key, value) in cmd.get_envs() {
            let key = key.to_string_lossy().to_ascii_uppercase();
            assert!(
                value.is_some() || !["PATH", "SYSTEMROOT", "COMSPEC", "WINDIR"].contains(&&*key),
                "{key} was removed"
            );
        }
        let output = cmd
            .args(["/d", "/c", "echo %SystemRoot%;%Path%"])
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&output.stdout);
        assert!(
            !out.contains("%SystemRoot%") && !out.contains("%Path%"),
            "{out}"
        );
    }

    #[test]
    fn proxy_urls_lose_their_user_name_and_password() {
        for (url, clean) in [
            ("http://user:pass@proxy:8080", Some("http://proxy:8080")),
            (
                "http://user:p%40ss@proxy:8080/x?y#z",
                Some("http://proxy:8080/x?y#z"),
            ),
            ("user:pass@proxy:3128", Some("proxy:3128")),
            ("socks5://a@b@proxy", Some("socks5://proxy")),
            ("http://proxy:8080", None),
            ("http://proxy/path@x", None),
            ("http://u:p@[::1]:8080", Some("http://[::1]:8080")),
        ] {
            assert_eq!(without_userinfo(url).as_deref(), clean, "{url}");
        }
        let os = std::ffi::OsStr::new;
        for (key, value, passed) in [
            (
                "HTTPS_PROXY",
                "user:pass@proxy:3128",
                Some(Some("proxy:3128")),
            ),
            ("http_proxy", "http://bob:s3/cr@proxy:8080", None),
            ("ALL_PROXY", "socks5://bob:s#cr@proxy:1080", None),
            (
                "RUSTUP_DIST_SERVER",
                "https://u:p@mirror.invalid",
                Some(Some("https://mirror.invalid")),
            ),
            ("RUSTUP_DIST_SERVER", "https://mirror.invalid", Some(None)),
            // A password holding `://` is no scheme.
            ("https_proxy", "user:pw://x@proxy.invalid:3128", None),
            // Any address loses its user name and password too, and one with a query is dropped.
            (
                "ANTHROPIC_BASE_URL",
                "https://u:p@litellm.invalid/v1",
                Some(Some("https://litellm.invalid/v1")),
            ),
            ("OPENAI_BASE_URL", "https://gw.invalid/v1?key=secret", None),
            (
                "OPENCODE_CONFIG_CONTENT",
                r#"{"npm":"@ai-sdk/openai-compatible","options":{"baseURL":"http://127.0.0.1:8080"}}"#,
                Some(None),
            ),
        ] {
            assert_eq!(
                passed_value(os(key), os(value)),
                passed.map(|clean| clean.map(str::to_owned)),
                "{key}={value}"
            );
        }
    }

    /// A Claude Code session's variables, in any case on Windows.
    #[test]
    fn claude_session_variables_are_found_in_any_case_on_windows() {
        use crate::adapters::claude::claude_session_var as session;
        assert!(session(std::ffi::OsStr::new("CLAUDE_CODE_OAUTH_TOKEN")));
        assert!(session(std::ffi::OsStr::new("CLAUDECODE")));
        assert_eq!(
            session(std::ffi::OsStr::new("claude_code_oauth_token")),
            cfg!(windows)
        );
        assert!(!session(std::ffi::OsStr::new("CLAUDE_CONFIG_DIR")));
    }

    #[test]
    fn a_local_model_gets_no_providers_key() {
        let (prefixes, names) = adapter_env_allow("local");
        for key in ["OPENAI_API_KEY", "ANTHROPIC_AUTH_TOKEN", "OPENCODE_API_KEY"] {
            assert!(
                !env_allowed(std::ffi::OsStr::new(key), prefixes, names, &[], false),
                "{key}"
            );
        }
        assert!(env_allowed(
            std::ffi::OsStr::new("OPENCODE_CONFIG"),
            prefixes,
            names,
            &[],
            false
        ));
    }

    /// The whole path through a real child process: this test runs itself again with secrets in
    /// its environment (and on Unix a variable whose name isn't UTF-8), builds the command the
    /// way a call does, then the account and no-push removals that follow it, runs it and reads
    /// what the child got.
    #[test]
    fn a_real_child_gets_none_of_the_callers_secrets() {
        const CHILD: &str = "ROOMIA_ENV_CHILD_TEST";
        let secrets = [
            ("GH_TOKEN", "secret-gh"),
            ("GITHUB_TOKEN", "secret-github"),
            ("GITHUB_PAT", "secret-pat"),
            ("GITHUB_APP_PRIVATE_KEY", "secret-app-key"),
            ("GOOGLE_CLIENT_SECRET", "secret-google"),
            ("GOOGLE_APPLICATION_CREDENTIALS", "secret-adc"),
            ("COPILOT_GITHUB_TOKEN", "secret-copilot"),
            // Sign-in state for other agents: the SSH agent, GPG and Kerberos.
            ("SSH_AUTH_SOCK", "secret-ssh-auth-sock"),
            ("GPG_AGENT_INFO", "secret-gpg-agent"),
            ("KRB5CCNAME", "secret-krb5-ccname"),
            ("AWS_SECRET_ACCESS_KEY", "secret-aws"),
            ("ROOMIA_TOKEN", "secret-roomia"),
            ("RUSTUP_TOKEN", "secret-rustup"),
            ("OPENAI_API_KEY", "secret-openai"),
            ("ANTHROPIC_AUTH_TOKEN", "secret-auth"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "secret-oauth"),
            ("ANTHROPIC_CUSTOM_HEADERS", "x-secret-header"),
            ("HTTPS_PROXY", "http://user:secret-proxy@proxy.invalid:8080"),
            // Passwords with an unencoded `?`, `/` or `#`: dropped whole.
            ("http_proxy", "http://bob:secret-q?t@proxy.invalid:8080"),
            ("ALL_PROXY", "socks5://bob:secret-h#t@proxy.invalid:1080"),
        ];
        if std::env::var_os(CHILD).is_none() {
            let mut child = Command::new(std::env::current_exe().unwrap());
            child
                .args([
                    "--exact",
                    "adapter::environment::tests::a_real_child_gets_none_of_the_callers_secrets",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("ROOMIA_ROLE", "intern")
                .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/bus-socket")
                .envs(secrets);
            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStrExt;
                child.env(
                    std::ffi::OsStr::from_bytes(b"ROOMIA_ROLE\xff"),
                    "secret-bytes",
                );
            }
            let output = child.output().unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let printer = || {
            if cfg!(windows) {
                let mut cmd = Command::new("cmd.exe");
                cmd.args(["/d", "/c", "set"]);
                cmd
            } else {
                Command::new("/usr/bin/env")
            }
        };
        let run = |cmd: &mut Command| {
            let output = cmd.output().unwrap();
            assert!(output.status.success());
            String::from_utf8_lossy(&output.stdout).into_owned()
        };
        // A local model, a Claude account instance and a copilot role that may not push.
        let mut local = printer();
        Config::default().env_args(&mut local, "local");
        // Another Claude account, by its own directory.
        let instance = Config {
            config_dir: Some(std::env::temp_dir().join("roomia-second-account")),
            ..Config::default()
        };
        let mut claude = printer();
        instance.env_args(&mut claude, "claude");
        let mut copilot = printer();
        Config::default().env_args(&mut copilot, "copilot");
        crate::roles::remove_push_access(&mut copilot);
        let mut agy = printer();
        Config::default().env_args(&mut agy, "agy");
        // A login check starts from an empty environment.
        let mut login = login_check_command(printer().get_program());
        if cfg!(windows) {
            login.args(["/d", "/c", "set"]);
        }
        instance.env_args(&mut login, "claude");
        // A quota check run outside any call.
        let mut quota = printer();
        restrict_for(&mut quota, "devin");
        // A merge test or the worker's verify script, with a proxy the room set itself.
        let mut build = printer();
        build.env("HTTPS_PROXY", "http://u:secret-room@proxy.invalid:8080");
        crate::test_runner::restrict_build_env(&mut build);
        for (name, cmd) in [
            ("local", &mut local),
            ("claude", &mut claude),
            ("copilot", &mut copilot),
            ("agy", &mut agy),
            ("login", &mut login),
            ("quota", &mut quota),
            ("build", &mut build),
        ] {
            let out = run(cmd);
            for (_, value) in secrets {
                let secret = value
                    .split(['@', ':'])
                    .find(|part| part.starts_with("secret"));
                assert!(
                    !out.contains(secret.unwrap_or(value)),
                    "{name} got {value}:\n{out}"
                );
            }
            assert!(!out.contains("secret-bytes"), "{name}:\n{out}");
            // The session bus address is for keyrings: Copilot's and the login checks'.
            assert_eq!(
                out.contains("bus-socket"),
                matches!(name, "copilot" | "login"),
                "{name}:\n{out}"
            );
            if !matches!(name, "build" | "quota") {
                assert!(out.contains("ROOMIA_ROLE=intern"), "{name}:\n{out}");
            }
            assert!(
                out.to_ascii_uppercase()
                    .contains("HTTPS_PROXY=HTTP://PROXY.INVALID:8080"),
                "{name}:\n{out}"
            );
        }
        // The primary's own directory doesn't get the session's sign-in either: no login passes.
        if let Some(dir) = quota::primary_dir("claude") {
            let mut primary = printer();
            Config {
                config_dir: Some(dir),
                ..Config::default()
            }
            .env_args(&mut primary, "claude");
            assert!(!run(&mut primary).contains("secret-oauth"));
        }
    }

    #[test]
    fn built_in_agents_run_on_the_primary_even_from_another_accounts_session() {
        const CHILD: &str = "ROOMIA_PRIMARY_ENV_TEST_CHILD";
        if env::var_os(CHILD).is_none() {
            let home = tempfile::tempdir().unwrap();
            let output = Command::new(env::current_exe().unwrap())
                .args([
                    "--exact",
                    "adapter::environment::tests::built_in_agents_run_on_the_primary_even_from_another_accounts_session",
                ])
                .env_clear()
                .env(CHILD, "1")
                .env("HOME", home.path())
                .env("TMPDIR", home.path())
                .current_dir(home.path())
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}"
            );
            return;
        }
        let removed = |adapter: &str, session: Option<PathBuf>| {
            let mut cmd = Command::new("true");
            primary_env(&mut cmd, adapter, session);
            cmd.get_envs()
                .filter(|(_, value)| value.is_none())
                .map(|(key, _)| key.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        let home = tempfile::tempdir().unwrap();
        let other = Some(home.path().join("other-account"));
        let claude = removed("claude", other.clone());
        for name in [
            "CLAUDE_CONFIG_DIR",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "ANTHROPIC_API_KEY",
        ] {
            assert!(claude.iter().any(|key| key == name), "{claude:?}");
        }
        assert!(!claude.iter().any(|key| key == "OPENAI_API_KEY"));
        let codex = removed("codex", other);
        assert!(codex.iter().any(|key| key == "CODEX_HOME"));
        assert!(codex.iter().any(|key| key == "OPENAI_API_KEY"));
        // The primary's own session (or an explicit `CLAUDE_CONFIG_DIR=~/.claude`) is kept.
        assert!(removed("claude", quota::primary_dir("claude")).is_empty());
        assert!(removed("opencode", Some("/x".into())).is_empty());
        // Every call drops the leader's name so a called agent never takes the leader's place.
        let mut cmd = Command::new("true");
        Config::default().env_args(&mut cmd, "opencode");
        assert!(
            cmd.get_envs()
                .any(|(key, value)| key == "ROOMIA_LEADER" && value.is_none())
        );
    }
}
