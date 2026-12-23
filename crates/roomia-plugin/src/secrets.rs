//! Named plugin credentials. Values travel only between stdin, the keyring and the guest.

use std::io::{self, BufRead, IsTerminal, Write};

use anyhow::{Context, Result, anyhow, ensure};
use zeroize::Zeroizing;

use crate::manifest::{self, Manifest};

const MAX_SECRET: usize = 64 * 1024;

/// The keyring service that holds the secrets of one state key (`Manifest::state_key`).
/// Backends match the service attribute exactly, so `hello` never reaches `hello-world`.
pub(crate) fn service(key: &str) -> String {
    format!("roomia-plugin-{key}")
}

/// Whether the manifest can have stored secrets at all. Installs that do not declare any
/// are never searched, so a platform without keyring listing does not block them.
pub(crate) fn declared(manifest: &Manifest) -> bool {
    manifest
        .permissions
        .common
        .iter()
        .any(|permission| permission == "secrets")
        && manifest
            .secrets
            .as_ref()
            .is_some_and(|secrets| !secrets.names.is_empty())
}

/// The system keyring of this platform cannot do the operation (for example Windows, whose
/// target names hash the entry name, so entries cannot be listed by name).
#[derive(Debug)]
pub struct Unsupported(&'static str);

impl std::fmt::Display for Unsupported {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{} secret entries is not supported by the system keyring on this platform",
            self.0
        )
    }
}

impl std::error::Error for Unsupported {}

/// Whether `error` says the platform keyring cannot list or delete entries by name.
pub fn is_unsupported(error: &anyhow::Error) -> bool {
    error.downcast_ref::<Unsupported>().is_some()
}

/// What the move and clear logic needs from a keyring. The real one is `System`; tests use
/// an in-memory fake with the same contract: `service` and `name` match exactly.
pub(crate) trait Keyring {
    /// Entry names of one service. Never returns values.
    fn list(&self, service: &str) -> Result<Vec<String>>;
    /// `Ok(None)` only when the entry is absent; any keyring failure is an error.
    fn get(&self, service: &str, name: &str) -> Result<Option<Secret>>;
    fn set(&self, service: &str, name: &str, value: &str) -> Result<()>;
    fn delete(&self, service: &str, name: &str) -> Result<()>;
}

#[cfg_attr(test, allow(dead_code))]
struct System;

#[cfg(not(test))]
impl Keyring for System {
    fn list(&self, service: &str) -> Result<Vec<String>> {
        backend::list(service)
    }

    fn get(&self, service: &str, name: &str) -> Result<Option<Secret>> {
        backend::get(service, name)
    }

    fn set(&self, service: &str, name: &str, value: &str) -> Result<()> {
        backend::set(service, name, value)
    }

    fn delete(&self, service: &str, name: &str) -> Result<()> {
        backend::delete(service, name)
    }
}

#[cfg(not(test))]
fn with_keyring<R>(run: impl FnOnce(&dyn Keyring) -> R) -> R {
    run(&System)
}

// Unit tests of this crate never reach the real keyring: each test thread has its own fake.
#[cfg(test)]
fn with_keyring<R>(run: impl FnOnce(&dyn Keyring) -> R) -> R {
    fake::current(|keyring| run(keyring))
}

/// Entry names stored under `service`.
pub fn list_entries(service: &str) -> Result<Vec<String>> {
    with_keyring(|keyring| keyring.list(service))
}

/// How many entries already stored under `service` the plugin of `manifest` would find there.
/// Where the platform cannot list entries, each declared name is looked up instead: a plugin
/// can read no other name. Only a missing entry counts as absent; any other lookup error is
/// returned so a locked or unavailable keyring does not read as empty.
pub(crate) fn count_stored(service: &str, manifest: &Manifest) -> Result<usize> {
    with_keyring(|keyring| match keyring.list(service) {
        Ok(names) => Ok(names.len()),
        Err(error) if is_unsupported(&error) => {
            let mut count = 0;
            for name in manifest
                .secrets
                .iter()
                .flat_map(|secrets| secrets.names.keys())
            {
                if keyring
                    .get(service, name)
                    .with_context(|| format!("cannot read secret {name:?} of {service}"))?
                    .is_some()
                {
                    count += 1;
                }
            }
            Ok(count)
        }
        Err(error) => Err(error),
    })
}

/// Delete every entry of `service`. Fails, naming the entries, if any is still there after.
pub fn clear_entries(service: &str) -> Result<usize> {
    with_keyring(|keyring| clear_with(keyring, service))
}

/// Move every entry of `old` to `new`. Safe to repeat after a crash.
pub fn move_entries(old: &str, new: &str) -> Result<usize> {
    with_keyring(|keyring| move_with(keyring, old, new))
}

/// Store a copy of every entry of `old` under `new` and leave `old` untouched.
/// On failure the copies this call made are removed again.
pub fn copy_entries(old: &str, new: &str) -> Result<Copied> {
    with_keyring(|keyring| copy_with(keyring, old, new))
}

/// The result of `copy_entries`: what exists under the new service now.
pub struct Copied {
    new_service: String,
    names: Vec<String>,
    created: Vec<String>,
}

/// `copy_entries` failed after storing some entries under the new service, and removing those
/// copies failed too. Those copies remain under the new service.
#[derive(Debug)]
struct PartialCopy {
    new_service: String,
    error: anyhow::Error,
    undo: anyhow::Error,
}

impl std::fmt::Display for PartialCopy {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{:#}; the copies already stored under {} could not be removed either: {:#}",
            self.error, self.new_service, self.undo
        )
    }
}

impl std::error::Error for PartialCopy {}

/// Whether `error` from `copy_entries` means copies remain stored under the new service because
/// removing them failed too.
pub(crate) fn has_leftover_copies(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.is::<PartialCopy>())
}

fn copy_with(keyring: &dyn Keyring, old: &str, new: &str) -> Result<Copied> {
    ensure!(
        old != new,
        "the old and the new keyring service are the same"
    );
    let names = keyring.list(old)?;
    let mut copied = Copied {
        new_service: new.to_owned(),
        names: Vec::new(),
        created: Vec::new(),
    };
    if names.is_empty() {
        return Ok(copied);
    }
    let present = keyring.list(new)?;
    for name in &names {
        if let Err(error) = copy_one(
            keyring,
            old,
            new,
            name,
            present.contains(name),
            &mut copied.created,
        ) {
            return Err(match undo_with(keyring, &copied) {
                Ok(()) => error,
                Err(undo) => PartialCopy {
                    new_service: new.to_owned(),
                    error,
                    undo,
                }
                .into(),
            });
        }
    }
    copied.names = names;
    Ok(copied)
}

/// Copy one entry. An entry that already exists under `new` is accepted only when its value
/// is identical, which is what a repeated move after a crash finds.
fn copy_one(
    keyring: &dyn Keyring,
    old: &str,
    new: &str,
    name: &str,
    in_new: bool,
    created: &mut Vec<String>,
) -> Result<()> {
    let value = keyring
        .get(old, name)
        .with_context(|| format!("cannot read secret {name:?} of {old}"))?
        .with_context(|| format!("secret {name:?} of {old} is missing"))?;
    if in_new {
        let existing = keyring
            .get(new, name)
            .with_context(|| format!("cannot read secret {name:?} already stored under {new}"))?
            .with_context(|| format!("secret {name:?} already stored under {new} is missing"))?;
        ensure!(
            existing.as_str() == value.as_str(),
            "secret {name:?} already exists under {new} with a different value"
        );
        return Ok(());
    }
    keyring
        .set(new, name, value.as_str())
        .with_context(|| format!("cannot store secret {name:?} under {new}"))?;
    created.push(name.to_owned());
    let stored = keyring
        .get(new, name)
        .with_context(|| format!("cannot read back secret {name:?} stored under {new}"))?
        .with_context(|| format!("secret {name:?} stored under {new} did not read back"))?;
    ensure!(
        stored.as_str() == value.as_str(),
        "secret {name:?} stored under {new} did not read back identically"
    );
    Ok(())
}

/// Remove the entries that `copy_with` itself created, not ones that were already there.
fn undo_with(keyring: &dyn Keyring, copied: &Copied) -> Result<()> {
    delete_all(keyring, &copied.new_service, &copied.created)
}

/// Copy first, delete the old entries only once every copy is stored and read back.
fn move_with(keyring: &dyn Keyring, old: &str, new: &str) -> Result<usize> {
    let copied = copy_with(keyring, old, new)?;
    delete_all(keyring, old, &copied.names)?;
    Ok(copied.names.len())
}

fn clear_with(keyring: &dyn Keyring, service: &str) -> Result<usize> {
    let names = keyring.list(service)?;
    delete_all(keyring, service, &names)?;
    Ok(names.len())
}

/// Delete `names` and decide success from a fresh listing, so an entry that is still there
/// is always reported, whatever the delete call said.
fn delete_all(keyring: &dyn Keyring, service: &str, names: &[String]) -> Result<()> {
    if names.is_empty() {
        return Ok(());
    }
    let mut first_error = None;
    for name in names {
        if let Err(error) = keyring.delete(service, name) {
            first_error.get_or_insert(error);
        }
    }
    let left = keyring.list(service)?;
    let remaining: Vec<&String> = names.iter().filter(|name| left.contains(name)).collect();
    if remaining.is_empty() {
        return Ok(());
    }
    let message = format!(
        "{} secret entr{} of {service} could not be deleted: {remaining:?}",
        remaining.len(),
        if remaining.len() == 1 { "y" } else { "ies" }
    );
    Err(match first_error {
        Some(error) => error.context(message),
        None => anyhow!(message),
    })
}

pub struct Secret(Zeroizing<String>);

impl Secret {
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    #[cfg(test)]
    pub(crate) fn for_test(value: &str) -> Self {
        Self(Zeroizing::new(value.into()))
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Secret([redacted])")
    }
}

pub struct Entry<'a> {
    service: String,
    name: &'a str,
}

impl<'a> Entry<'a> {
    pub fn new(manifest: &Manifest, name: &'a str) -> Result<Self> {
        manifest::valid_id(&manifest.id).map_err(anyhow::Error::msg)?;
        ensure!(
            manifest
                .permissions
                .common
                .iter()
                .any(|permission| permission == "secrets")
                && manifest
                    .secrets
                    .as_ref()
                    .is_some_and(|secrets| secrets.names.contains_key(name)),
            "secret name is not declared by {}",
            manifest.id
        );
        Ok(Self {
            service: service(&manifest.state_key()),
            name,
        })
    }

    pub fn set_from_stdin(&self) -> Result<()> {
        let stdin = io::stdin();
        let terminal = stdin.is_terminal();
        let echo = terminal.then(|| EchoGuard::disable(&stdin)).transpose()?;
        if terminal {
            let mut stderr = io::stderr().lock();
            write!(stderr, "Enter secret ")?;
            stderr.flush()?;
        }
        let result = read_input(stdin.lock());
        drop(echo);
        if terminal {
            writeln!(io::stderr())?;
        }
        backend::set(&self.service, self.name, result?.as_str())
    }

    pub fn get(&self) -> Result<Secret> {
        backend::get(&self.service, self.name)?
            .context("secret is not stored in the system keyring")
    }
}

fn read_input(input: impl BufRead) -> Result<Secret> {
    let mut value = Zeroizing::new(String::new());
    input
        .take((MAX_SECRET + 3) as u64)
        .read_line(&mut value)
        .map_err(|_| anyhow::anyhow!("could not read a UTF-8 secret from stdin"))?;
    if value.ends_with('\n') {
        value.pop();
        if value.ends_with('\r') {
            value.pop();
        }
    }
    ensure!(
        !value.is_empty() && value.len() <= MAX_SECRET && !value.contains('\0'),
        "secret must have 1 to 65536 bytes of UTF-8 with no NUL"
    );
    Ok(Secret(value))
}

#[cfg(target_os = "linux")]
mod backend {
    use super::*;
    use std::collections::BTreeSet;
    use std::io::Read;
    use std::process::Stdio;

    pub(super) fn set(service: &str, name: &str, value: &str) -> Result<()> {
        let mut child = roomia_core::platform::os::programs::command("secret-tool")
            .args([
                "store", "--label", service, "service", service, "name", name,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("starting the system Secret Service client")?;
        let written = child
            .stdin
            .take()
            .expect("secret-tool stdin is piped")
            .write_all(value.as_bytes());
        let status = child.wait()?;
        ensure!(
            written.is_ok() && status.success(),
            "system keyring could not store the secret"
        );
        Ok(())
    }

    pub(super) fn get(service: &str, name: &str) -> Result<Option<Secret>> {
        let mut child = roomia_core::platform::os::programs::command("secret-tool")
            .args(["lookup", "service", service, "name", name])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("starting the system Secret Service client")?;
        let mut bytes = Zeroizing::new(Vec::new());
        let read = child
            .stdout
            .take()
            .expect("secret-tool stdout is piped")
            .take((MAX_SECRET + 2) as u64)
            .read_to_end(&mut bytes);
        if read.is_err() || bytes.len() > MAX_SECRET + 1 {
            let _ = child.kill();
        }
        let mut err_byte = Zeroizing::new(Vec::new());
        let has_stderr = child
            .stderr
            .take()
            .expect("secret-tool stderr is piped")
            .take(1)
            .read_to_end(&mut err_byte)
            .is_err()
            || !err_byte.is_empty();
        let status = child.wait()?;
        read?;
        if !status.success() {
            if status.code() == Some(1) && bytes.is_empty() && !has_stderr {
                return Ok(None);
            }
            anyhow::bail!("the system keyring lookup failed");
        }
        // secret-tool emits an extra newline for terminal output only.
        ensure!(
            !bytes.is_empty() && bytes.len() <= MAX_SECRET,
            "invalid secret size in system keyring"
        );
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| anyhow::anyhow!("invalid UTF-8 in system keyring"))?;
        Ok(Some(Secret(Zeroizing::new(text.to_owned()))))
    }

    #[cfg_attr(test, allow(dead_code))]
    pub(super) fn list(service: &str) -> Result<Vec<String>> {
        let child = match roomia_core::platform::os::programs::command("secret-tool")
            .args(["search", "--all", "service", service])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            // Without the client nothing can have been stored through it.
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => {
                return Err(
                    anyhow::Error::new(error).context("starting the system Secret Service client")
                );
            }
        };
        let output = child
            .wait_with_output()
            .context("reading the system keyring listing")?;
        // The listing carries the secret values: neither stream is kept or put in an error.
        let stdout = Zeroizing::new(output.stdout);
        let stderr = Zeroizing::new(output.stderr);
        if output.status.success() {
            return parse_search(&stdout, &stderr, service);
        }
        // `secret-tool search` exits 1 without any output when nothing matches. A message
        // means the keyring itself failed, which must not read as "no secrets".
        ensure!(
            stdout.is_empty() && stderr.is_empty(),
            "the system keyring search failed"
        );
        Ok(Vec::new())
    }

    /// Entry names from the output of `secret-tool search --all service SERVICE`. It prints the
    /// `[/path]` header, label, secret value and dates of each item on stdout, and its
    /// `attribute.KEY = VALUE` lines on stderr. Stdout is searched for names only when stderr
    /// has none, so text inside a secret value is not taken for a name. Items without any
    /// readable name are an error: they must not read as "no secrets".
    pub(super) fn parse_search(stdout: &[u8], stderr: &[u8], service: &str) -> Result<Vec<String>> {
        let mut names = attribute_names(stderr, service)?;
        if names.is_empty() {
            names = item_names(stdout, service);
        }
        let found = stdout
            .split(|byte| *byte == b'\n')
            .any(|line| line.starts_with(b"[/"));
        ensure!(
            !found || !names.is_empty(),
            "the system keyring found secret entries but their names could not be read"
        );
        Ok(names)
    }

    /// Names from the attribute lines on stderr. Nothing there separates the items, but the
    /// search matched the service exactly, so every name belongs to it. Another service means
    /// the search did something else, and no name can be trusted.
    fn attribute_names(stderr: &[u8], service: &str) -> Result<Vec<String>> {
        let mut names = BTreeSet::new();
        for line in stderr.split(|byte| *byte == b'\n') {
            let Ok(line) = std::str::from_utf8(line) else {
                continue;
            };
            let line = line.trim_end_matches('\r');
            if let Some(found) = line.strip_prefix("attribute.service = ") {
                ensure!(
                    found == service,
                    "the system keyring listed entries of another service"
                );
            } else if let Some(name) = line.strip_prefix("attribute.name = ")
                && !name.is_empty()
            {
                names.insert(name.to_owned());
            }
        }
        Ok(names.into_iter().collect())
    }

    /// Names from a listing that has the attributes under each `[/path]` header. Only items
    /// whose service attribute equals `service` count, and nothing else in the text is read.
    fn item_names(output: &[u8], service: &str) -> Vec<String> {
        type Item<'a> = (Option<&'a str>, Option<&'a str>);
        fn keep(item: Item<'_>, service: &str, names: &mut BTreeSet<String>) {
            if let (Some(found), Some(name)) = item
                && found == service
                && !name.is_empty()
            {
                names.insert(name.to_owned());
            }
        }
        let mut names = BTreeSet::new();
        let mut item: Item<'_> = (None, None);
        for line in output.split(|byte| *byte == b'\n') {
            let Ok(line) = std::str::from_utf8(line) else {
                continue;
            };
            let line = line.trim_end_matches('\r');
            if line.starts_with('[') {
                keep(item, service, &mut names);
                item = (None, None);
            } else if let Some(value) = line.strip_prefix("attribute.service = ") {
                item.0 = Some(value);
            } else if let Some(value) = line.strip_prefix("attribute.name = ") {
                item.1 = Some(value);
            }
        }
        keep(item, service, &mut names);
        names.into_iter().collect()
    }

    #[cfg_attr(test, allow(dead_code))]
    pub(super) fn delete(service: &str, name: &str) -> Result<()> {
        let status = roomia_core::platform::os::programs::command("secret-tool")
            .args(["clear", "service", service, "name", name])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .context("starting the system Secret Service client")?;
        ensure!(
            status.success(),
            "system keyring could not delete the secret"
        );
        Ok(())
    }
}

#[cfg(windows)]
mod backend {
    use super::*;
    use std::{ptr, slice};
    use windows_sys::Win32::Foundation::ERROR_NOT_FOUND;
    use windows_sys::Win32::Security::Credentials::{
        CRED_MAX_CREDENTIAL_BLOB_SIZE, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW,
        CredFree, CredReadW, CredWriteW,
    };
    use zeroize::Zeroize;

    fn target(service: &str, name: &str) -> Vec<u16> {
        let name_hash = roomia_plugin_log::sha256_hex(name.as_bytes());
        format!("{service}/{name_hash}")
            .encode_utf16()
            .chain([0])
            .collect()
    }

    pub(super) fn set(service: &str, name: &str, value: &str) -> Result<()> {
        ensure!(
            value.len() <= CRED_MAX_CREDENTIAL_BLOB_SIZE as usize,
            "secret exceeds the Windows keyring size limit"
        );
        let mut target = target(service, name);
        let mut bytes = Zeroizing::new(value.as_bytes().to_vec());
        let credential = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            TargetName: target.as_mut_ptr(),
            CredentialBlob: bytes.as_mut_ptr(),
            CredentialBlobSize: bytes.len() as u32,
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            ..Default::default()
        };
        // Both buffers remain valid for the duration of the call.
        ensure!(
            unsafe { CredWriteW(&credential, 0) } != 0,
            "system keyring could not store the secret"
        );
        Ok(())
    }

    pub(super) fn get(service: &str, name: &str) -> Result<Option<Secret>> {
        let target = target(service, name);
        let mut credential = ptr::null_mut();
        // Windows allocates the returned credential and its fields in a single buffer.
        if unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut credential) } == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_NOT_FOUND as i32) {
                return Ok(None);
            }
            return Err(error).context("reading a secret from the system keyring");
        }
        // The allocation is owned by this call until CredFree.
        let data = unsafe { &*credential };
        let result = if data.CredentialBlobSize > 0 && !data.CredentialBlob.is_null() {
            let bytes = unsafe {
                slice::from_raw_parts_mut(data.CredentialBlob, data.CredentialBlobSize as usize)
            };
            let value = std::str::from_utf8(bytes)
                .map(|text| Some(Secret(Zeroizing::new(text.to_owned()))))
                .map_err(|_| anyhow::anyhow!("invalid UTF-8 in system keyring"));
            bytes.zeroize();
            value
        } else {
            Err(anyhow::anyhow!("invalid secret size in system keyring"))
        };
        unsafe { CredFree(credential.cast()) };
        result
    }

    // Target names are `service/<sha256 of the entry name>`: the name cannot be recovered from
    // an enumerated target, so entries cannot be listed (or moved or cleared) by name.
    #[cfg(not(test))]
    pub(super) fn list(_service: &str) -> Result<Vec<String>> {
        Err(Unsupported("listing").into())
    }

    #[cfg(not(test))]
    pub(super) fn delete(_service: &str, _name: &str) -> Result<()> {
        Err(Unsupported("deleting").into())
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
mod backend {
    use super::*;

    pub(super) fn set(_service: &str, _name: &str, _value: &str) -> Result<()> {
        anyhow::bail!("system keyring support is unavailable on this platform")
    }

    pub(super) fn get(_service: &str, _name: &str) -> Result<Option<Secret>> {
        anyhow::bail!("system keyring support is unavailable on this platform")
    }

    pub(super) fn list(_service: &str) -> Result<Vec<String>> {
        Err(Unsupported("listing").into())
    }

    pub(super) fn delete(_service: &str, _name: &str) -> Result<()> {
        Err(Unsupported("deleting").into())
    }
}

#[cfg(unix)]
struct EchoGuard<'a> {
    stdin: &'a io::Stdin,
    mode: rustix::termios::Termios,
}

#[cfg(unix)]
impl<'a> EchoGuard<'a> {
    fn disable(stdin: &'a io::Stdin) -> Result<Self> {
        use rustix::termios::{LocalModes, OptionalActions, tcgetattr, tcsetattr};
        let mode = tcgetattr(stdin)?;
        let mut hidden = mode.clone();
        hidden
            .local_modes
            .remove(LocalModes::ECHO | LocalModes::ECHONL);
        tcsetattr(stdin, OptionalActions::Now, &hidden)?;
        Ok(Self { stdin, mode })
    }
}

#[cfg(unix)]
impl Drop for EchoGuard<'_> {
    fn drop(&mut self) {
        let _ = rustix::termios::tcsetattr(
            self.stdin,
            rustix::termios::OptionalActions::Now,
            &self.mode,
        );
    }
}

#[cfg(windows)]
struct EchoGuard<'a> {
    stdin: &'a io::Stdin,
    mode: u32,
}

#[cfg(windows)]
impl<'a> EchoGuard<'a> {
    fn disable(stdin: &'a io::Stdin) -> Result<Self> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::Console::{
            ENABLE_ECHO_INPUT, GetConsoleMode, SetConsoleMode,
        };
        let handle = stdin.as_raw_handle();
        let mut mode = 0;
        // The handle is borrowed from stdin and the mode output points to initialized storage.
        if unsafe { GetConsoleMode(handle, &mut mode) } == 0
            || unsafe { SetConsoleMode(handle, mode & !ENABLE_ECHO_INPUT) } == 0
        {
            return Err(io::Error::last_os_error().into());
        }
        Ok(Self { stdin, mode })
    }
}

#[cfg(windows)]
impl Drop for EchoGuard<'_> {
    fn drop(&mut self) {
        use std::os::windows::io::AsRawHandle;
        // The stdin handle remains valid until this guard is dropped.
        unsafe {
            windows_sys::Win32::System::Console::SetConsoleMode(
                self.stdin.as_raw_handle(),
                self.mode,
            );
        }
    }
}

/// In-memory keyring for tests, with the contract of the real ones and switchable failures.
#[cfg(test)]
pub(crate) mod fake {
    use super::*;
    use std::{
        cell::{Cell, RefCell},
        collections::{BTreeMap, BTreeSet},
    };

    type Id = (String, String);

    #[derive(Default)]
    pub(crate) struct Fake {
        entries: RefCell<BTreeMap<Id, String>>,
        unreadable: RefCell<BTreeSet<Id>>,
        unstorable: RefCell<BTreeSet<Id>>,
        undeletable: RefCell<BTreeSet<Id>>,
        no_listing: Cell<bool>,
    }

    fn id(service: &str, name: &str) -> Id {
        (service.to_owned(), name.to_owned())
    }

    impl Fake {
        pub(crate) fn reset(&self) {
            self.entries.borrow_mut().clear();
            self.heal();
        }

        /// Clear every switched failure; the entries stay.
        pub(crate) fn heal(&self) {
            self.unreadable.borrow_mut().clear();
            self.unstorable.borrow_mut().clear();
            self.undeletable.borrow_mut().clear();
            self.no_listing.set(false);
        }

        pub(crate) fn put(&self, service: &str, name: &str, value: &str) {
            self.entries
                .borrow_mut()
                .insert(id(service, name), value.to_owned());
        }

        pub(crate) fn value(&self, service: &str, name: &str) -> Option<String> {
            self.entries.borrow().get(&id(service, name)).cloned()
        }

        pub(crate) fn names(&self, service: &str) -> Vec<String> {
            self.entries
                .borrow()
                .keys()
                .filter(|(found, _)| found == service)
                .map(|(_, name)| name.clone())
                .collect()
        }

        pub(crate) fn fail_read(&self, service: &str, name: &str) {
            self.unreadable.borrow_mut().insert(id(service, name));
        }

        pub(crate) fn fail_store(&self, service: &str, name: &str) {
            self.unstorable.borrow_mut().insert(id(service, name));
        }

        pub(crate) fn fail_delete(&self, service: &str, name: &str) {
            self.undeletable.borrow_mut().insert(id(service, name));
        }

        /// Behave like a keyring that cannot list or delete by name.
        pub(crate) fn without_listing(&self) {
            self.no_listing.set(true);
        }
    }

    impl Keyring for Fake {
        fn list(&self, service: &str) -> Result<Vec<String>> {
            if self.no_listing.get() {
                return Err(Unsupported("listing").into());
            }
            Ok(self.names(service))
        }

        fn get(&self, service: &str, name: &str) -> Result<Option<Secret>> {
            let key = id(service, name);
            let readable = !self.unreadable.borrow().contains(&key);
            ensure!(readable, "fake keyring: unreadable");
            Ok(self
                .entries
                .borrow()
                .get(&key)
                .cloned()
                .map(|value| Secret(Zeroizing::new(value))))
        }

        fn set(&self, service: &str, name: &str, value: &str) -> Result<()> {
            let key = id(service, name);
            let storable = !self.unstorable.borrow().contains(&key);
            ensure!(storable, "fake keyring: unstorable");
            self.entries.borrow_mut().insert(key, value.to_owned());
            Ok(())
        }

        fn delete(&self, service: &str, name: &str) -> Result<()> {
            if self.no_listing.get() {
                return Err(Unsupported("deleting").into());
            }
            let key = id(service, name);
            let deletable = !self.undeletable.borrow().contains(&key);
            ensure!(deletable, "fake keyring: undeletable");
            self.entries.borrow_mut().remove(&key);
            Ok(())
        }
    }

    thread_local! {
        static CURRENT: Fake = Fake::default();
    }

    /// The fake behind `list_entries`, `move_entries`, `copy_entries` and `clear_entries` on
    /// this thread. Tests that depend on its content start with `reset`.
    pub(crate) fn current<R>(run: impl FnOnce(&Fake) -> R) -> R {
        CURRENT.with(run)
    }
}

#[cfg(test)]
mod tests {
    use super::fake::Fake;
    use super::*;
    use crate::grants::tests::MANIFEST;
    use std::path::Path;

    fn filled() -> Fake {
        let keyring = Fake::default();
        keyring.put("old", "a", "value-a");
        keyring.put("old", "b", "value-b");
        keyring
    }

    #[test]
    fn move_stores_and_verifies_every_entry_then_deletes_the_old_ones() -> Result<()> {
        let keyring = filled();
        keyring.put("new", "other", "kept");
        assert_eq!(move_with(&keyring, "old", "new")?, 2);
        assert!(keyring.names("old").is_empty());
        assert_eq!(keyring.value("new", "a").as_deref(), Some("value-a"));
        assert_eq!(keyring.value("new", "b").as_deref(), Some("value-b"));
        assert_eq!(keyring.value("new", "other").as_deref(), Some("kept"));
        assert_eq!(move_with(&keyring, "old", "new")?, 0);
        Ok(())
    }

    #[test]
    fn a_secret_that_cannot_be_stored_stops_the_move_and_leaves_every_old_entry() {
        let keyring = filled();
        keyring.fail_store("new", "b");
        let error = format!("{:#}", move_with(&keyring, "old", "new").unwrap_err());
        assert!(error.contains("\"b\""), "{error}");
        assert!(!error.contains("value-"), "{error}");
        assert_eq!(keyring.names("old"), ["a", "b"]);
        assert_eq!(keyring.value("old", "a").as_deref(), Some("value-a"));
        assert!(
            keyring.names("new").is_empty(),
            "copies made before the failure are removed again"
        );
    }

    #[test]
    fn an_unreadable_entry_is_an_error_not_a_skip() {
        let keyring = filled();
        keyring.fail_read("old", "b");
        let error = format!("{:#}", move_with(&keyring, "old", "new").unwrap_err());
        assert!(error.contains("\"b\""), "{error}");
        assert_eq!(keyring.names("old"), ["a", "b"]);
        assert!(keyring.names("new").is_empty());
    }

    #[test]
    fn an_existing_entry_with_another_value_is_never_overwritten() {
        let keyring = filled();
        keyring.put("new", "b", "someone else's value");
        let error = format!("{:#}", move_with(&keyring, "old", "new").unwrap_err());
        assert!(error.contains("different value"), "{error}");
        assert_eq!(keyring.names("old"), ["a", "b"]);
        assert_eq!(
            keyring.value("new", "b").as_deref(),
            Some("someone else's value")
        );
        assert_eq!(
            keyring.names("new"),
            ["b"],
            "the copy of a is removed again"
        );
    }

    #[test]
    fn a_move_interrupted_after_the_copies_resumes_and_deletes_only_then() -> Result<()> {
        let keyring = filled();
        let copied = copy_with(&keyring, "old", "new")?;
        assert_eq!(keyring.names("old"), ["a", "b"]);
        assert_eq!(keyring.names("new"), ["a", "b"]);
        drop(copied);
        // Crash after the copies and after deleting only `a`.
        keyring.fail_delete("old", "b");
        let error = format!("{:#}", move_with(&keyring, "old", "new").unwrap_err());
        assert!(error.contains("\"b\""), "{error}");
        assert_eq!(keyring.names("old"), ["b"]);
        assert_eq!(keyring.names("new"), ["a", "b"]);
        keyring.heal();
        assert_eq!(move_with(&keyring, "old", "new")?, 1);
        assert!(keyring.names("old").is_empty());
        assert_eq!(keyring.value("new", "b").as_deref(), Some("value-b"));
        Ok(())
    }

    #[test]
    fn failed_copy_undo_marks_leftover_copies() {
        let keyring = filled();
        keyring.fail_store("new", "b");
        keyring.fail_delete("new", "a");
        let error = copy_with(&keyring, "old", "new").err().unwrap();
        assert!(has_leftover_copies(&error), "{error:#}");
        let text = format!("{error:#}");
        assert!(text.contains("\"b\""), "{text}");
        assert!(text.contains("\"a\""), "{text}");
        assert!(!text.contains("value-"), "{text}");
        assert_eq!(keyring.names("new"), ["a"]);

        keyring.reset();
        keyring.put("old", "a", "value-a");
        keyring.put("old", "b", "value-b");
        keyring.fail_store("new", "b");
        let error = copy_with(&keyring, "old", "new").err().unwrap();
        assert!(!has_leftover_copies(&error), "{error:#}");
        assert!(keyring.names("new").is_empty());
    }

    #[test]
    fn undo_removes_only_the_copies_this_call_made() -> Result<()> {
        let keyring = filled();
        keyring.put("new", "a", "value-a");
        let copied = copy_with(&keyring, "old", "new")?;
        assert_eq!(keyring.names("new"), ["a", "b"]);
        undo_with(&keyring, &copied)?;
        assert_eq!(keyring.names("new"), ["a"]);
        assert_eq!(keyring.names("old"), ["a", "b"]);
        Ok(())
    }

    #[test]
    fn clear_reports_an_entry_it_could_not_delete() -> Result<()> {
        let keyring = filled();
        keyring.fail_delete("old", "a");
        let error = format!("{:#}", clear_with(&keyring, "old").unwrap_err());
        assert!(error.contains("\"a\""), "{error}");
        assert!(!error.contains("value-"), "{error}");
        assert_eq!(keyring.names("old"), ["a"]);
        keyring.heal();
        assert_eq!(clear_with(&keyring, "old")?, 1);
        assert_eq!(clear_with(&keyring, "old")?, 0);
        Ok(())
    }

    #[test]
    fn services_match_exactly_never_by_prefix() -> Result<()> {
        let keyring = Fake::default();
        let others = [
            service("hello-world"),
            service("hello.folder-aa"),
            service("hello-world.folder-aa"),
        ];
        for other in &others {
            keyring.put(other, "api_key", "kept");
        }
        keyring.put(&service("hello"), "api_key", "gone");
        assert_eq!(clear_with(&keyring, &service("hello"))?, 1);
        for other in &others {
            assert_eq!(keyring.value(other, "api_key").as_deref(), Some("kept"));
        }
        keyring.put(&service("hello"), "api_key", "moved");
        assert_eq!(
            move_with(&keyring, &service("hello"), &service("hello.folder-bb"))?,
            1
        );
        for other in &others {
            assert_eq!(keyring.names(other), ["api_key"]);
        }
        assert_eq!(
            keyring
                .value(&service("hello.folder-bb"), "api_key")
                .as_deref(),
            Some("moved")
        );
        Ok(())
    }

    #[test]
    fn a_keyring_that_cannot_list_is_unsupported_not_empty() {
        let keyring = filled();
        keyring.without_listing();
        for error in [
            move_with(&keyring, "old", "new").unwrap_err(),
            copy_with(&keyring, "old", "new").err().unwrap(),
            clear_with(&keyring, "old").unwrap_err(),
        ] {
            assert!(is_unsupported(&error), "{error:#}");
            assert!(error.to_string().contains("not supported"), "{error:#}");
        }
        assert_eq!(keyring.names("old"), ["a", "b"]);
        assert!(keyring.names("new").is_empty());
    }

    #[test]
    fn the_same_service_cannot_be_moved_onto_itself() {
        let keyring = filled();
        assert!(move_with(&keyring, "old", "old").is_err());
        assert_eq!(keyring.names("old"), ["a", "b"]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn names_are_read_from_the_attribute_lines_secret_tool_prints_on_stderr() -> Result<()> {
        const SERVICE: &str = "roomia-plugin-hello";
        // The second value holds text that looks like attribute lines of another entry.
        let stdout = b"[/org/freedesktop/secrets/collection/login/1]\n\
label = roomia-plugin-hello\n\
secret = hunter2\n\
created = 2026-12-20 10:00:00\n\
modified = 2026-12-20 10:00:00\n\
schema = org.freedesktop.Secret.Generic\n\
[/org/freedesktop/secrets/collection/login/2]\n\
label = roomia-plugin-hello\n\
secret = first\n\
attribute.service = roomia-plugin-hello\n\
attribute.name = hunter3\n\
created = 2026-12-20 10:00:00\n\
modified = 2026-12-20 10:00:00\n\
schema = org.freedesktop.Secret.Generic\n";
        let stderr = b"attribute.service = roomia-plugin-hello\n\
attribute.name = token\n\
attribute.name = api_key\n\
attribute.service = roomia-plugin-hello\n";
        assert_eq!(
            backend::parse_search(stdout, stderr, SERVICE)?,
            ["api_key", "token"]
        );
        assert!(backend::parse_search(b"", b"", SERVICE)?.is_empty());

        // Entries without a readable name, or of another service, are errors without values.
        let unnamed = b"[/org/freedesktop/secrets/collection/login/1]\nsecret = hunter2\n";
        let other = b"attribute.service = roomia-plugin-hello-world\nattribute.name = api_key\n";
        for stderr in [
            &b""[..],
            b"attribute.service = roomia-plugin-hello\n",
            other,
        ] {
            let error = backend::parse_search(unnamed, stderr, SERVICE).unwrap_err();
            assert!(!format!("{error:#}").contains("hunter"), "{error:#}");
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn attributes_on_stdout_are_read_for_the_exact_service_and_only_for_names() -> Result<()> {
        let output = b"[/org/freedesktop/secrets/collection/login/1]\n\
label = roomia-plugin-hello\n\
secret = hunter2\n\
schema = org.freedesktop.Secret.Generic\n\
attribute.service = roomia-plugin-hello\n\
attribute.name = api_key\n\
[/org/freedesktop/secrets/collection/login/2]\n\
secret = other\n\
attribute.name = decoy\n\
attribute.service = roomia-plugin-hello-world\n\
[/org/freedesktop/secrets/collection/login/3]\n\
attribute.service = roomia-plugin-hello\r\n\
attribute.name = token\r\n";
        assert_eq!(
            backend::parse_search(output, b"", "roomia-plugin-hello")?,
            ["api_key", "token"]
        );
        Ok(())
    }

    #[test]
    fn only_manifests_that_declare_secrets_are_searched() {
        let plain = Manifest::parse(Path::new("manifest.toml"), MANIFEST).unwrap();
        assert!(!declared(&plain));
        let text = MANIFEST.replace(
            "common = [\"settings\", \"timer\"]",
            "common = [\"settings\", \"timer\", \"secrets\"]",
        );
        let with = Manifest::parse(
            Path::new("manifest.toml"),
            &format!("{text}\n[secrets.names]\napi_key = 'API key'\n"),
        )
        .unwrap();
        assert!(declared(&with));
        assert_eq!(service("hello"), "roomia-plugin-hello");
    }

    #[test]
    fn only_declared_names_can_reach_the_plugin_keyring() -> Result<()> {
        let text = MANIFEST.replace(
            "common = [\"settings\", \"timer\"]",
            "common = [\"settings\", \"timer\", \"secrets\"]",
        );
        let mut manifest = Manifest::parse(
            Path::new("manifest.toml"),
            &format!("{text}\n[secrets.names]\napi_key = 'API key'\n"),
        )
        .unwrap();
        let entry = Entry::new(&manifest, "api_key")?;
        assert_eq!(entry.service, "roomia-plugin-hello");
        assert_eq!(entry.name, "api_key");
        assert!(Entry::new(&manifest, "other").is_err());
        manifest.origin = format!("folder-{}", "a".repeat(64));
        let first = Entry::new(&manifest, "api_key")?.service;
        manifest.origin = format!("folder-{}", "b".repeat(64));
        let second = Entry::new(&manifest, "api_key")?.service;
        assert_ne!(first, second);
        assert_ne!(first, entry.service);
        assert_ne!(second, entry.service);
        Ok(())
    }

    #[test]
    fn stdin_takes_one_line_and_errors_do_not_include_its_value() -> Result<()> {
        let secret = read_input(&b"  value  \r\nextra"[..])?;
        assert!(secret.as_str() == "  value  ");
        assert!(!format!("{secret:?}").contains("value"));
        let error = read_input(&b"some\0private\n"[..]).unwrap_err().to_string();
        assert!(!error.contains("private"));
        assert!(read_input(&b"\n"[..]).is_err());
        assert!(read_input(vec![b'x'; MAX_SECRET + 1].as_slice()).is_err());
        Ok(())
    }
}
