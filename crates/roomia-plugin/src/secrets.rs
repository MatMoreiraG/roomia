//! Named plugin credentials. Values travel only between stdin, the keyring and the guest.

use std::io::{self, BufRead, IsTerminal, Write};

use anyhow::{Result, ensure};
use zeroize::Zeroizing;

use crate::manifest::{self, Manifest};

const MAX_SECRET: usize = 64 * 1024;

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
            service: format!("roomia-plugin-{}", manifest.state_key()),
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
        backend::get(&self.service, self.name)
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
    use anyhow::Context;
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

    pub(super) fn get(service: &str, name: &str) -> Result<Secret> {
        let mut child = roomia_core::platform::os::programs::command("secret-tool")
            .args(["lookup", "service", service, "name", name])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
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
        let status = child.wait()?;
        read?;
        ensure!(
            status.success(),
            "secret is missing or the system keyring is unavailable"
        );
        // secret-tool emits an extra newline for terminal output only.
        ensure!(
            !bytes.is_empty() && bytes.len() <= MAX_SECRET,
            "invalid secret size in system keyring"
        );
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| anyhow::anyhow!("invalid UTF-8 in system keyring"))?;
        Ok(Secret(Zeroizing::new(text.to_owned())))
    }
}

#[cfg(windows)]
mod backend {
    use super::*;
    use std::{ptr, slice};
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

    pub(super) fn get(service: &str, name: &str) -> Result<Secret> {
        let target = target(service, name);
        let mut credential = ptr::null_mut();
        // Windows allocates the returned credential and its fields in a single buffer.
        ensure!(
            unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut credential) } != 0,
            "secret is missing or the system keyring is unavailable"
        );
        // The allocation is owned by this call until CredFree.
        let data = unsafe { &*credential };
        let result = if data.CredentialBlobSize > 0 && !data.CredentialBlob.is_null() {
            let bytes = unsafe {
                slice::from_raw_parts_mut(data.CredentialBlob, data.CredentialBlobSize as usize)
            };
            let value = std::str::from_utf8(bytes)
                .map(|text| Secret(Zeroizing::new(text.to_owned())))
                .map_err(|_| anyhow::anyhow!("invalid UTF-8 in system keyring"));
            bytes.zeroize();
            value
        } else {
            Err(anyhow::anyhow!("invalid secret size in system keyring"))
        };
        unsafe { CredFree(credential.cast()) };
        result
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
mod backend {
    use super::*;

    pub(super) fn set(_service: &str, _name: &str, _value: &str) -> Result<()> {
        anyhow::bail!("system keyring support is unavailable on this platform")
    }

    pub(super) fn get(_service: &str, _name: &str) -> Result<Secret> {
        anyhow::bail!("system keyring support is unavailable on this platform")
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grants::tests::MANIFEST;
    use std::path::Path;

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
