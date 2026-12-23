//! Fake programs for tests. A test writes a fake agent as a `#!/bin/sh` script; on Unix the
//! script is the program. Windows cannot run a script as a program, so the script gets a
//! launcher next to it (`codex` gets `codex.exe`) that runs it with Git for Windows' `sh`. A
//! launcher can also forward to a real program, as a symlink would on Unix.

use std::{
    io,
    path::{Path, PathBuf},
};

/// Make the script at `path` runnable as the program of that name.
pub fn make_test_program(path: impl AsRef<Path>) -> io::Result<()> {
    imp::make_program(path.as_ref())
}

/// Make `dir/name` run the real program `target`.
pub fn link_test_program(dir: &Path, name: &str, target: &Path) -> io::Result<()> {
    imp::link_program(dir, name, target)
}

/// The real Git, for tests that put it on a fixture's `PATH`.
pub fn test_git_program() -> PathBuf {
    imp::git_program()
}

#[cfg(unix)]
mod imp {
    use std::{
        fs, io,
        os::unix::fs::PermissionsExt,
        path::{Path, PathBuf},
        process::Command,
    };

    /// The program is a copy that only `cp` had open for writing. A child another test thread
    /// forks can still hold the descriptor this process wrote the script with, and running that
    /// file would fail with "Text file busy".
    pub(super) fn make_program(path: &Path) -> io::Result<()> {
        let mut copy = path.as_os_str().to_owned();
        copy.push(".copy");
        let copied = Command::new("/bin/cp").arg(path).arg(&copy).status()?;
        if !copied.success() {
            return Err(io::Error::other(format!(
                "could not copy {}: {copied}",
                path.display()
            )));
        }
        fs::set_permissions(&copy, fs::Permissions::from_mode(0o700))?;
        fs::rename(&copy, path)
    }

    pub(super) fn link_program(dir: &Path, name: &str, target: &Path) -> io::Result<()> {
        std::os::unix::fs::symlink(target, dir.join(name))
    }

    pub(super) fn git_program() -> PathBuf {
        PathBuf::from("/usr/bin/git")
    }
}

#[cfg(windows)]
mod imp {
    use std::{
        env,
        ffi::OsString,
        fs, io,
        path::{Path, PathBuf},
        process::Command,
        sync::OnceLock,
    };

    /// The launcher. It runs `<its own path without .exe>` with `sh`, or, when a
    /// `<name>.target` file sits next to it, the program named there.
    const LAUNCHER: &str = r#"
use std::{env, fs, os::windows::process::CommandExt, process::{exit, Command}};

const SH: &str = @SH@;

/// With globbing off, sh strips quotes from its command line without reading any escape, so
/// a `\"` would lose its quote: each argument goes in single quotes instead, and each single
/// quote in it in double quotes.
fn sh_quote(arg: &str) -> String {
    let mut quoted = String::from("'");
    for c in arg.chars() {
        if c == '\'' {
            quoted.push_str("'\"'\"'");
        } else {
            quoted.push(c);
        }
    }
    quoted.push('\'');
    quoted
}

fn main() {
    let exe = env::current_exe().expect("launcher path");
    let stem = exe.with_extension("");
    let mut target = stem.clone().into_os_string();
    target.push(".target");
    let mut command = match fs::read_to_string(&target) {
        Ok(program) => {
            let mut command = Command::new(program.trim());
            command.args(env::args_os().skip(1));
            command
        }
        Err(_) => {
            let mut command = Command::new(SH);
            command.raw_arg(sh_quote(&stem.to_string_lossy().replace('\\', "/")));
            for arg in env::args_os().skip(1) {
                command.raw_arg(sh_quote(&arg.to_string_lossy()));
            }
            command.env("MSYS", "noglob");
            command
        }
    };
    match command.status() {
        Ok(status) => exit(status.code().unwrap_or(1)),
        Err(error) => {
            eprintln!("{}: {error}", exe.display());
            exit(127)
        }
    }
}
"#;

    fn exe_path(path: &Path) -> PathBuf {
        let mut exe = OsString::from(path.as_os_str());
        exe.push(".exe");
        PathBuf::from(exe)
    }

    pub(super) fn make_program(path: &Path) -> io::Result<()> {
        fs::copy(launcher()?, exe_path(path)).map(drop)
    }

    pub(super) fn link_program(dir: &Path, name: &str, target: &Path) -> io::Result<()> {
        let path = dir.join(name);
        let mut file = OsString::from(path.as_os_str());
        file.push(".target");
        fs::write(file, target.as_os_str().as_encoded_bytes())?;
        make_program(&path)
    }

    pub(super) fn git_program() -> PathBuf {
        let path = env::var_os("PATH").unwrap_or_default();
        env::split_paths(&path)
            .find_map(|dir| roomia_platform::fs::program_in(&dir, "git".as_ref()))
            .unwrap_or_else(|| PathBuf::from("git"))
    }

    fn launcher() -> io::Result<&'static Path> {
        static LAUNCHER_EXE: OnceLock<Result<PathBuf, String>> = OnceLock::new();
        LAUNCHER_EXE
            .get_or_init(|| build().map_err(|error| error.to_string()))
            .as_deref()
            .map_err(|error| io::Error::other(error.clone()))
    }

    /// Git for Windows' `sh`: `ROOMIA_TEST_SH`, else `usr\bin\sh.exe` above Git's exec path.
    fn shell() -> io::Result<PathBuf> {
        if let Some(sh) = env::var_os("ROOMIA_TEST_SH") {
            return Ok(sh.into());
        }
        let output = Command::new(git_program()).arg("--exec-path").output()?;
        let exec = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
        exec.ancestors()
            .map(|dir| dir.join("usr/bin/sh.exe"))
            .find(|sh| sh.is_file())
            .ok_or_else(|| {
                io::Error::other(format!(
                    "no sh.exe above Git's exec path {}",
                    exec.display()
                ))
            })
    }

    fn build() -> io::Result<PathBuf> {
        let sh = shell()?;
        let dir = env::temp_dir().join(format!("roomia-test-launcher-{}", std::process::id()));
        fs::create_dir_all(&dir)?;
        let source = dir.join("launcher.rs");
        let literal = format!("{:?}", sh.to_string_lossy());
        fs::write(&source, LAUNCHER.replace("@SH@", &literal))?;
        let exe = dir.join("launcher.exe");
        let rustc = env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let output = Command::new(rustc)
            .args(["--edition=2021", "-O", "-C", "strip=symbols", "-o"])
            .arg(&exe)
            .arg(&source)
            .output()?;
        if !output.status.success() {
            return Err(io::Error::other(format!(
                "building the test launcher failed: {}",
                String::from_utf8_lossy(&output.stderr)
            )));
        }
        Ok(exe)
    }
}
