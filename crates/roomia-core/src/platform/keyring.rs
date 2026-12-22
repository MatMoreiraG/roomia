//! The desktop keyring for the CLIs that keep their login there (Copilot, agy), without the rest
//! of the session bus. The bus reaches systemd, which runs any program outside the sandbox
//! (`systemd-run --user`), so the sandbox hides it. Copilot gets its token from the keyring,
//! read here outside the sandbox. agy has no other way to log in that keeps the user's own
//! subscription, so it reaches the keyring through `xdg-dbus-proxy`, which lets through only
//! the Secret Service's calls that read and save items: no delete, lock, new collection, or any
//! other interface of the keyring daemon.

use std::{
    ffi::{OsStr, OsString},
    fs,
    io::Read,
    os::{
        fd::{AsFd, AsRawFd, OwnedFd},
        unix::{
            ffi::{OsStrExt, OsStringExt},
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
    fcntl::OFlag,
    libc,
    poll::{PollFd, PollFlags, PollTimeout, poll},
    sys::stat::{Mode, SFlag},
};
use roomia_platform::programs;

/// The Secret Service's bus name, the one name the proxy lets an agent talk to.
const SECRETS: &str = "org.freedesktop.secrets";
/// What the proxy lets an agent call on the Secret Service: read items, save one (a CLI saves
/// a refreshed login), unlock, and answer the prompts that brings.
const SECRETS_CALLS: &[&str] = &[
    "org.freedesktop.Secret.Service.OpenSession@/org/freedesktop/secrets",
    "org.freedesktop.Secret.Service.SearchItems@/org/freedesktop/secrets",
    "org.freedesktop.Secret.Service.GetSecrets@/org/freedesktop/secrets",
    "org.freedesktop.Secret.Service.Unlock@/org/freedesktop/secrets",
    "org.freedesktop.Secret.Service.ReadAlias@/org/freedesktop/secrets",
    "org.freedesktop.DBus.Properties.Get@/org/freedesktop/secrets",
    "org.freedesktop.DBus.Properties.GetAll@/org/freedesktop/secrets",
    "org.freedesktop.Secret.Collection.SearchItems@/org/freedesktop/secrets/*",
    "org.freedesktop.Secret.Collection.CreateItem@/org/freedesktop/secrets/*",
    "org.freedesktop.Secret.Item.GetSecret@/org/freedesktop/secrets/*",
    "org.freedesktop.Secret.Item.SetSecret@/org/freedesktop/secrets/*",
    "org.freedesktop.Secret.Session.Close@/org/freedesktop/secrets/*",
    "org.freedesktop.Secret.Prompt.*@/org/freedesktop/secrets/*",
    "org.freedesktop.DBus.Properties.Get@/org/freedesktop/secrets/*",
    "org.freedesktop.DBus.Properties.GetAll@/org/freedesktop/secrets/*",
];
const PROMPT_DONE: &str = "org.freedesktop.Secret.Prompt.Completed@/org/freedesktop/secrets/*";
const MISSING_PROXY: &str = "this CLI keeps its login in the desktop keyring, which the sandbox \
    reaches only through xdg-dbus-proxy. Install it (`apt install xdg-dbus-proxy`, \
    `pacman -S xdg-dbus-proxy`, `dnf install xdg-dbus-proxy`).";
/// Where roomia hands Copilot the token it read from the keyring.
const COPILOT_TOKEN: &str = "COPILOT_GITHUB_TOKEN";

/// Where the sandbox keeps its own runtime folder and, when the agent gets one, the keyring bus.
pub(crate) fn runtime_dir() -> PathBuf {
    // SAFETY: getuid cannot fail.
    Path::new("/run/user").join(unsafe { libc::getuid() }.to_string())
}

/// Whether `agent` needs the keyring proxy in the sandbox. Copilot gets its token from the
/// keyring here, and needs the proxy only when that fails. A token or key in the caller's
/// environment never reaches a CLI, so it doesn't count.
///
/// agy has no other login, so a missing xdg-dbus-proxy is an error for it rather than a call
/// that fails as logged out.
pub(crate) fn needs_proxy(agent: &str, cmd: &mut Command) -> Result<bool> {
    Ok(match agent {
        "agy" => {
            ensure!(
                session_bus().is_none() || proxy_program().is_some(),
                "{MISSING_PROXY}"
            );
            true
        }
        "copilot" => {
            // One set on the command is roomia's own handover; the caller's never reaches Copilot.
            if cmd
                .get_envs()
                .any(|(key, value)| key == COPILOT_TOKEN && value.is_some_and(|v| !v.is_empty()))
            {
                return Ok(false);
            }
            match copilot_token() {
                Some(token) => {
                    cmd.env(COPILOT_TOKEN, token);
                    false
                }
                None => true,
            }
        }
        _ => false,
    })
}

/// Copilot's GitHub token from the keyring (service `copilot-cli`), when there is exactly one.
/// A locked keyring gives none rather than asking for its password on every call; Copilot
/// then unlocks it itself through the proxy.
fn copilot_token() -> Option<String> {
    let program = programs::find("secret-tool", &programs::install_dirs())?;
    let mut cmd = crate::adapter::login_check_command(program.as_os_str());
    cmd.args(["search", "--all", "service", "copilot-cli"])
        .stdin(Stdio::null());
    let output = crate::adapter::capture(cmd, Duration::from_secs(10)).ok()?;
    if !output.status.success() {
        return None;
    }
    pick_token(&String::from_utf8_lossy(&output.stdout))
}

/// The one token in `secret-tool search` output. Its secrets are on standard output, one
/// `secret = ` line per item; a label holding a line break could fake one, and then two tokens
/// show and none is picked.
fn pick_token(search: &str) -> Option<String> {
    let mut tokens: Vec<&str> = search
        .lines()
        .filter_map(|line| line.strip_prefix("secret = "))
        .filter(|secret| is_token(secret))
        .collect();
    tokens.sort_unstable();
    tokens.dedup();
    match tokens.as_slice() {
        [token] => Some((*token).to_owned()),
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

fn proxy_program() -> Option<PathBuf> {
    programs::find("xdg-dbus-proxy", &programs::install_dirs())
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

/// The host's session bus sockets, by their real paths: each one the bus address names, and the
/// one in the runtime folder, which clients try without an address. An abstract socket has no
/// path to list.
pub(crate) fn bus_sockets() -> Vec<PathBuf> {
    let address = std::env::var_os("DBUS_SESSION_BUS_ADDRESS").unwrap_or_default();
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(|dir| Path::new(&dir).join("bus"));
    existing_sockets(address_paths(address.as_bytes()).into_iter().chain(runtime))
}

fn existing_sockets(paths: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    paths
        .into_iter()
        .filter_map(|path| roomia_platform::fs::canonicalize(path).ok())
        .filter(|path| fs::metadata(path).is_ok_and(|meta| meta.file_type().is_socket()))
        .collect()
}

/// The socket paths in a D-Bus address: `unix:path=PATH,guid=…`, several separated by `;`.
fn address_paths(address: &[u8]) -> Vec<PathBuf> {
    address
        .split(|byte| *byte == b';')
        .filter_map(|one| one.strip_prefix(b"unix:"))
        .flat_map(|pairs| pairs.split(|byte| *byte == b','))
        .filter_map(|pair| unescape(pair.strip_prefix(b"path=")?))
        .map(|path| PathBuf::from(OsString::from_vec(path)))
        .collect()
}

/// A D-Bus address value with its `%XX` bytes decoded, or `None` when one is malformed.
fn unescape(value: &[u8]) -> Option<Vec<u8>> {
    let mut decoded = Vec::with_capacity(value.len());
    let mut rest = value;
    while let Some((&byte, after)) = rest.split_first() {
        rest = after;
        if byte == b'%' {
            let (hex, after) = rest.split_at_checked(2)?;
            decoded.push(u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?);
            rest = after;
        } else {
            decoded.push(byte);
        }
    }
    Some(decoded)
}

/// A running `xdg-dbus-proxy` that lets through only the Secret Service. It stops once every
/// copy of its sync descriptor is closed: this one, and the one bwrap keeps open while the
/// sandbox runs (`--sync-fd`).
pub(crate) struct Proxy {
    bus: Arc<OwnedFd>,
    sync: Arc<OwnedFd>,
}

impl Proxy {
    /// Starts the proxy, or `None` when the host has no session bus.
    pub(crate) fn start() -> Option<Self> {
        let bus = session_bus()?;
        let Some(program) = proxy_program() else {
            eprintln!("roomia: {MISSING_PROXY} Running without the keyring.");
            return None;
        };
        // Any other failure costs the CLI its keyring, never the sandbox.
        Self::launch(&program, &bus)
            .inspect_err(|error| {
                eprintln!("roomia: keyring proxy failed, running without the keyring: {error:#}")
            })
            .ok()
    }

    fn launch(program: &Path, bus: &str) -> Result<Self> {
        let (dir, dir_fd) = socket_dir()?;
        let socket = dir.join("bus");
        let (mut ready, writer) = std::io::pipe()?;
        let writer = Arc::new(OwnedFd::from(writer));
        let mut cmd = Command::new(program);
        cmd.env_clear()
            .arg(format!("--fd={}", writer.as_raw_fd()))
            .arg(bus)
            .arg(&socket)
            .arg("--filter")
            .args(
                SECRETS_CALLS
                    .iter()
                    .map(|rule| format!("--call={SECRETS}={rule}")),
            )
            // KWallet and KeePassXC send the end of a prompt as a broadcast.
            .arg(format!("--broadcast={SECRETS}={PROMPT_DONE}"))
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
        let up = loop {
            let mut fds = [PollFd::new(ready.as_fd(), PollFlags::POLLIN)];
            match poll(&mut fds, PollTimeout::from(5000u16)) {
                Err(nix::errno::Errno::EINTR) => continue,
                Ok(1) => break ready.read(&mut byte).is_ok_and(|n| n == 1) && byte == *b"x",
                _ => break false,
            }
        };
        // Bind the socket by descriptor, from the folder roomia created: a swapped folder or a
        // link put in its place can't send another socket into the sandbox.
        let bus = up
            .then(|| {
                nix::fcntl::openat(
                    &dir_fd,
                    "bus",
                    OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                    Mode::empty(),
                )
                .ok()
            })
            .flatten()
            .filter(|fd| {
                nix::sys::stat::fstat(fd).is_ok_and(|stat| {
                    SFlag::from_bits_truncate(stat.st_mode & SFlag::S_IFMT.bits())
                        == SFlag::S_IFSOCK
                        // SAFETY: getuid cannot fail.
                        && stat.st_uid == unsafe { libc::getuid() }
                        // A hard link to another socket, such as the real bus, has two names.
                        && stat.st_nlink == 1
                })
            });
        if bus.is_none() {
            let _ = child.kill();
        }
        drop(dir_fd);
        std::thread::spawn(move || {
            let _ = child.wait();
            let _ = fs::remove_dir_all(&dir);
        });
        let bus = bus.context("xdg-dbus-proxy did not start, or its socket was replaced")?;
        Ok(Self {
            bus: Arc::new(bus),
            sync: Arc::new(OwnedFd::from(ready)),
        })
    }

    /// A proxy that is not running, for tests of the options and descriptors it adds.
    #[cfg(test)]
    pub(crate) fn fake() -> Result<Self> {
        let null = || fs::File::open("/dev/null").map(|file| Arc::new(OwnedFd::from(file)));
        Ok(Self {
            bus: null()?,
            sync: null()?,
        })
    }

    /// Mounts the filtered bus as the sandbox's session bus, kept up while the sandbox runs.
    pub(crate) fn mount(&self, wrapper: &mut Command) {
        let bus = runtime_dir().join("bus");
        let mut address = OsStr::new("unix:path=").to_owned();
        address.push(&bus);
        wrapper
            .arg("--sync-fd")
            .arg(self.sync.as_raw_fd().to_string())
            .arg("--ro-bind-fd")
            .arg(self.bus.as_raw_fd().to_string())
            .arg(&bus)
            .arg("--setenv")
            .arg("DBUS_SESSION_BUS_ADDRESS")
            .arg(address);
    }

    /// Hands the socket and sync descriptors to `wrapper`'s child, for bwrap.
    pub(crate) fn attach(&self, wrapper: &mut Command) {
        keep_in_child(wrapper, self.bus.clone());
        keep_in_child(wrapper, self.sync.clone());
    }
}

/// Clear CLOEXEC on `fd` in `cmd`'s child only, after roomia's own descriptor cleanup. The
/// command owns its copy, so the number stays valid until the command is dropped.
pub(super) fn keep_in_child(cmd: &mut Command, fd: Arc<OwnedFd>) {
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

/// A new private folder for the proxy's socket, in the user's runtime folder (else the temp
/// folder), with a descriptor that keeps pointing at it if it is renamed.
fn socket_dir() -> Result<(PathBuf, OwnedFd)> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute() && dir.is_dir())
        .unwrap_or_else(std::env::temp_dir);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |time| time.subsec_nanos());
    for _ in 0..16 {
        let dir = base.join(format!(
            "roomia-keyring-{}-{}-{nanos:x}",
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
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
        let fd = nix::fcntl::open(
            &dir,
            OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )?;
        let stat = nix::sys::stat::fstat(&fd)?;
        // SAFETY: getuid cannot fail.
        ensure!(
            stat.st_uid == unsafe { libc::getuid() } && stat.st_mode & 0o077 == 0,
            "keyring proxy folder was replaced: {}",
            dir.display()
        );
        return Ok((dir, fd));
    }
    bail!("could not create a folder for the keyring proxy")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_the_one_copilot_token() {
        let one = "[/1]\nlabel = copilot\nsecret = gho_abc123\ncreated = x\n";
        assert_eq!(pick_token(one).as_deref(), Some("gho_abc123"));
        // The same token twice is still one.
        assert_eq!(
            pick_token(&format!("{one}{one}")).as_deref(),
            Some("gho_abc123")
        );
        // Two logins, or a label faking a second item: no pick.
        let two = format!("{one}[/2]\nlabel = x\nsecret = gho_other\n");
        assert_eq!(pick_token(&two), None);
        // Not a token Copilot takes, or not a token at all.
        for secret in ["ghp_classic", "gho_", "gho_a b", "password"] {
            let text = format!("[/x]\nsecret = {secret}\n");
            assert_eq!(pick_token(&text), None, "{secret}");
        }
    }

    #[test]
    fn reads_every_socket_path_of_a_bus_address() {
        let paths = |address: &str| address_paths(address.as_bytes());
        assert_eq!(
            paths("unix:path=/tmp/dbus-a,guid=0f;unix:abstract=/tmp/b;unix:guid=1,path=/srv/c%20d"),
            [Path::new("/tmp/dbus-a"), Path::new("/srv/c d")]
        );
        // Escaped separators belong to the path, and a byte need not be UTF-8.
        assert_eq!(paths("unix:path=/x%2c%3By"), [Path::new("/x,;y")]);
        assert_eq!(
            paths("unix:path=/x%ff"),
            [Path::new(OsStr::from_bytes(b"/x\xff"))]
        );
        for none in ["", ";", "unix:abstract=/x", "tcp:path=/x", "unix:path=/x%2"] {
            assert!(paths(none).is_empty(), "{none}");
        }
    }

    #[test]
    fn lists_only_real_sockets_by_their_real_path() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = roomia_platform::fs::canonicalize(temp.path())?;
        let [bus, link, file, missing] = ["bus", "link", "file", "none"].map(|name| dir.join(name));
        let _listener = std::os::unix::net::UnixListener::bind(&bus)?;
        std::os::unix::fs::symlink(&bus, &link)?;
        fs::write(&file, "")?;
        assert_eq!(existing_sockets([link, file, missing]), [bus]);
        Ok(())
    }

    #[test]
    fn roomias_own_handover_is_left_alone() {
        let mut cmd = Command::new("copilot");
        cmd.env(COPILOT_TOKEN, "github_pat_x");
        assert!(!needs_proxy("copilot", &mut cmd).unwrap());
        assert_eq!(cmd.get_envs().count(), 1);
    }
}
