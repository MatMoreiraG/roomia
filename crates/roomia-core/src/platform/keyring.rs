//! The desktop keyring for the CLIs that keep their login there (Copilot, agy), without the rest
//! of the session bus. The bus reaches systemd, which runs any program outside the sandbox
//! (`systemd-run --user`), so the sandbox hides it. Copilot gets its token from the keyring,
//! read here outside the sandbox. agy has no other way to log in that keeps the user's own
//! subscription, so it reaches the keyring through `xdg-dbus-proxy`, which lets through only
//! the Secret Service.

use std::{
    ffi::OsStr,
    fs,
    io::Read,
    os::{
        fd::{AsFd, AsRawFd, OwnedFd},
        unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, FileTypeExt},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use nix::{
    libc,
    poll::{PollFd, PollFlags, PollTimeout, poll},
};
use roomia_platform::programs;

/// The Secret Service's bus name, the one name the proxy lets an agent talk to.
const SECRETS: &str = "org.freedesktop.secrets";
const COPILOT_TOKENS: [&str; 3] = ["COPILOT_GITHUB_TOKEN", "GH_TOKEN", "GITHUB_TOKEN"];

/// Where the sandbox keeps its own runtime folder and, when the agent gets one, the keyring bus.
pub(crate) fn runtime_dir() -> PathBuf {
    // SAFETY: getuid cannot fail.
    Path::new("/run/user").join(unsafe { libc::getuid() }.to_string())
}

/// Whether `agent` needs the keyring proxy in the sandbox. Copilot gets its token from the
/// keyring here when it has none in its environment, and needs the proxy only when that fails.
pub(crate) fn needs_proxy(agent: &str, cmd: &mut Command, home: &Path) -> bool {
    match agent {
        "agy" => true,
        "copilot" => {
            let set = |name: &str| match cmd.get_envs().find(|(key, _)| *key == name) {
                Some((_, value)) => value.is_some_and(|value| !value.is_empty()),
                None => std::env::var_os(name).is_some_and(|value| !value.is_empty()),
            };
            if COPILOT_TOKENS.iter().any(|name| set(name)) {
                return false;
            }
            match copilot_token(home) {
                Some(token) => {
                    cmd.env(COPILOT_TOKENS[0], token);
                    false
                }
                None => true,
            }
        }
        _ => false,
    }
}

/// Copilot's GitHub token from the keyring (service `copilot-cli`). With several logins, the one
/// `~/.copilot/config.json` names as the last; `None` when that can't be told.
fn copilot_token(home: &Path) -> Option<String> {
    let program = programs::find("secret-tool", &programs::install_dirs())?;
    let mut cmd = crate::adapter::login_check_command(program.as_os_str());
    cmd.args(["search", "--all", "--unlock", "service", "copilot-cli"])
        .stdin(Stdio::null());
    let output = crate::adapter::capture(cmd, Duration::from_secs(10)).ok()?;
    if !output.status.success() {
        return None;
    }
    let config = fs::read_to_string(home.join(".copilot/config.json")).ok();
    let login = config
        .as_deref()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
        .and_then(|config| {
            config
                .pointer("/last_logged_in_user/login")?
                .as_str()
                .map(str::to_owned)
        });
    pick_token(&String::from_utf8_lossy(&output.stdout), login.as_deref())
}

/// The one token in `secret-tool search` output, or the one whose account names `login`.
fn pick_token(search: &str, login: Option<&str>) -> Option<String> {
    let mut items: Vec<(Option<&str>, &str)> = Vec::new();
    for line in search.lines() {
        if line.starts_with('[') {
            items.push((None, ""));
        } else if let Some(item) = items.last_mut() {
            if let Some(secret) = line.strip_prefix("secret = ") {
                item.1 = secret;
            } else if let Some(account) = line.strip_prefix("attribute.account = ") {
                item.0 = Some(account);
            }
        }
    }
    items.retain(|(_, secret)| is_token(secret));
    items.sort_unstable_by_key(|(_, secret)| *secret);
    items.dedup_by_key(|(_, secret)| *secret);
    if items.len() > 1 {
        let login = login?;
        items.retain(|(account, _)| {
            account.is_some_and(|account| {
                account == login
                    || account
                        .rsplit_once([':', '/'])
                        .is_some_and(|(_, name)| name == login)
            })
        });
    }
    match items.as_slice() {
        [(_, token)] => Some((*token).to_owned()),
        _ => None,
    }
}

/// A token Copilot takes from its environment: OAuth (`gho_`), app user (`ghu_`) or
/// fine-grained (`github_pat_`).
fn is_token(text: &str) -> bool {
    ["gho_", "ghu_", "github_pat_"].iter().any(|prefix| {
        text.strip_prefix(prefix).is_some_and(|rest| {
            !rest.is_empty()
                && rest.len() < 256
                && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
    })
}

/// The host's session bus, or `None` when there is none to reach.
fn session_bus() -> Option<String> {
    if let Some(address) = std::env::var_os("DBUS_SESSION_BUS_ADDRESS")
        && !address.is_empty()
    {
        return address.into_string().ok();
    }
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .unwrap_or_else(runtime_dir);
    let socket = runtime.join("bus");
    fs::metadata(&socket)
        .is_ok_and(|meta| meta.file_type().is_socket())
        .then(|| format!("unix:path={}", socket.display()))
}

/// A running `xdg-dbus-proxy` that lets through only the Secret Service. It stops once every
/// copy of its sync descriptor is closed: this one, and the one bwrap keeps open while the
/// sandbox runs (`--sync-fd`).
pub(crate) struct Proxy {
    socket: PathBuf,
    sync: Arc<OwnedFd>,
}

impl Proxy {
    /// Starts the proxy, or `None` when the host has no session bus.
    pub(crate) fn start() -> Result<Option<Self>> {
        let Some(bus) = session_bus() else {
            return Ok(None);
        };
        let program = programs::find("xdg-dbus-proxy", &programs::install_dirs()).context(
            "this CLI keeps its login in the desktop keyring, which the sandbox reaches only \
             through xdg-dbus-proxy. Install it (`apt install xdg-dbus-proxy`, \
             `pacman -S xdg-dbus-proxy`, `dnf install xdg-dbus-proxy`).",
        )?;
        let dir = socket_dir()?;
        let socket = dir.join("bus");
        let (mut ready, writer) = std::io::pipe()?;
        let writer = Arc::new(OwnedFd::from(writer));
        let mut cmd = Command::new(program);
        cmd.env_clear()
            .arg(format!("--fd={}", writer.as_raw_fd()))
            .arg(bus)
            .arg(&socket)
            .arg("--filter")
            .arg(format!("--talk={SECRETS}"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        roomia_platform::process::close_extra_fds_on_exec(&mut cmd);
        keep_in_child(&mut cmd, writer);
        let child = cmd.spawn();
        // Only the proxy keeps the writing end now.
        drop(cmd);
        let mut child = match child {
            Ok(child) => child,
            Err(error) => {
                let _ = fs::remove_dir_all(&dir);
                return Err(error).context("could not start xdg-dbus-proxy");
            }
        };
        // The proxy writes one byte once its socket listens.
        let mut byte = [0];
        let up = {
            let mut fds = [PollFd::new(ready.as_fd(), PollFlags::POLLIN)];
            poll(&mut fds, PollTimeout::from(5000u16)).is_ok_and(|n| n == 1)
                && ready.read(&mut byte).is_ok_and(|n| n == 1)
                && byte == *b"x"
        };
        if !up {
            let _ = child.kill();
        }
        std::thread::spawn(move || {
            let _ = child.wait();
            let _ = fs::remove_dir_all(&dir);
        });
        ensure!(up, "xdg-dbus-proxy did not start");
        Ok(Some(Self {
            socket,
            sync: Arc::new(OwnedFd::from(ready)),
        }))
    }

    /// Mounts the filtered bus as the sandbox's session bus, kept up while the sandbox runs.
    pub(crate) fn mount(&self, wrapper: &mut Command) {
        let bus = runtime_dir().join("bus");
        let mut address = OsStr::new("unix:path=").to_owned();
        address.push(&bus);
        wrapper
            .arg("--sync-fd")
            .arg(self.sync.as_raw_fd().to_string())
            .arg("--ro-bind")
            .arg(&self.socket)
            .arg(&bus)
            .arg("--setenv")
            .arg("DBUS_SESSION_BUS_ADDRESS")
            .arg(address);
    }

    /// Hands the sync descriptor to `wrapper`'s child, so bwrap can keep it open.
    pub(crate) fn attach(&self, wrapper: &mut Command) {
        keep_in_child(wrapper, self.sync.clone());
    }
}

/// Clear CLOEXEC on `fd` in `cmd`'s child only, after roomia's own descriptor cleanup. The
/// command owns its copy, so the number stays valid until the command is dropped.
fn keep_in_child(cmd: &mut Command, fd: Arc<OwnedFd>) {
    // SAFETY: only fcntl runs after fork, on a descriptor the closure keeps open.
    unsafe {
        cmd.pre_exec(move || {
            if libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// A new private folder for the proxy's socket, in the user's runtime folder when it has one.
fn socket_dir() -> Result<PathBuf> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute() && dir.is_dir())
        .unwrap_or_else(std::env::temp_dir);
    for _ in 0..16 {
        let dir = base.join(format!(
            "roomia-keyring-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        // A socket path holds at most 107 bytes.
        ensure!(
            dir.join("bus").as_os_str().as_bytes().len() < 108,
            "runtime folder path too long for a socket: {}",
            base.display()
        );
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => return Ok(dir),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    }
    bail!("could not create a folder for the keyring proxy")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_the_one_copilot_token_or_the_last_login() {
        let one = "[/org/freedesktop/secrets/collection/login/1]\nlabel = x\nsecret = gho_abc123\n\
                   attribute.service = copilot-cli\nattribute.account = https://github.com:mat\n";
        assert_eq!(pick_token(one, None).as_deref(), Some("gho_abc123"));
        let two = format!(
            "{one}[/org/freedesktop/secrets/collection/login/2]\nsecret = gho_other\n\
             attribute.account = https://github.com:work\n"
        );
        assert_eq!(pick_token(&two, None), None);
        assert_eq!(pick_token(&two, Some("work")).as_deref(), Some("gho_other"));
        assert_eq!(pick_token(&two, Some("nobody")), None);
        // Not a token Copilot takes, or not a token at all.
        for secret in ["ghp_classic", "gho_", "gho_a b", "password"] {
            let text = format!("[/x]\nsecret = {secret}\n");
            assert_eq!(pick_token(&text, None), None, "{secret}");
        }
    }
}
