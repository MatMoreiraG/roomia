//! Whether the machine runs on mains power or on its battery, and keeping it awake while the
//! merge queue works (#339).

use std::{
    fs,
    path::Path,
    process::{self, Child, Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
};

use roomia_platform::programs;

use crate::call_policy::RoomPolicy;

/// Holds off the system's idle sleep until dropped. It asks for nothing else: a suspend the
/// user asks for, a closed lid, low battery and shutdown go ahead.
pub(crate) struct Awake<'a> {
    child: Child,
    note: Box<dyn Fn(String) + 'a>,
}

impl Drop for Awake<'_> {
    fn drop(&mut self) {
        // A helper that stopped by itself held nothing, for instance without logind.
        if let Ok(Some(status)) = self.child.try_wait() {
            note_once(&*self.note, &format!("the helper ended early ({status})"));
        }
        drop(self.child.stdin.take());
        // Killing releases the hold at once, so a hung service cannot delay the merge queue.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The program and arguments that hold off idle sleep on `os` (as [`std::env::consts::OS`])
/// while the process `pid` lives, or `None` where roomia has no way to.
///
/// On Linux `cat` reads a pipe from this process, so it ends, and the inhibitor with it, also
/// when this process is killed. `idle:sleep` would also block a requested suspend.
fn awake_command(os: &str, pid: u32) -> Option<(&'static str, Vec<String>)> {
    let (program, args): (_, &[&str]) = match os {
        "linux" => (
            "systemd-inhibit",
            &[
                "--what=idle",
                "--mode=block",
                "--who=roomia",
                "--why=roomia is testing or landing a job",
                "cat",
            ],
        ),
        "macos" => ("caffeinate", &["-i", "-w"]),
        _ => return None,
    };
    let mut args: Vec<String> = args.iter().map(|&arg| arg.to_owned()).collect();
    if os == "macos" {
        args.push(pid.to_string());
    }
    Some((program, args))
}

/// Keeps the computer awake for the holder of the merge queue's turn, unless the room at `room`
/// sets `[merge] keep_awake = false`. Never fails: what goes wrong goes to `note`, once per
/// process. Tests never reach the system's service.
pub(crate) fn keep_awake<'a>(room: &Path, note: impl Fn(String) + 'a) -> Option<Awake<'a>> {
    if cfg!(any(test, feature = "test-support"))
        || !RoomPolicy::load(room).is_ok_and(|policy| policy.merge.keep_awake)
    {
        return None;
    }
    let command = awake_command(std::env::consts::OS, process::id()).and_then(|(name, args)| {
        let mut command = Command::new(programs::find(name, &programs::helper_dirs())?);
        command.args(args);
        Some(command)
    });
    hold(command, note)
}

/// Starts `command`, which holds the computer awake while it runs.
fn hold<'a>(command: Option<Command>, note: impl Fn(String) + 'a) -> Option<Awake<'a>> {
    let Some(mut command) = command else {
        note_once(&note, "no program for it on this system");
        return None;
    };
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    match command.spawn() {
        Ok(child) => Some(Awake {
            child,
            note: Box::new(note),
        }),
        Err(error) => {
            note_once(&note, &error.to_string());
            None
        }
    }
}

fn note_once(note: &dyn Fn(String), why: &str) {
    static NOTED: AtomicBool = AtomicBool::new(false);
    if !NOTED.swap(true, Ordering::Relaxed) {
        note(format!("cannot keep the computer awake: {why}"));
    }
}

/// The machine's power source. `Unknown` counts as mains.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Power {
    Mains,
    Battery,
    Unknown,
}

/// The power source now: `/sys/class/power_supply` on Linux, `Unknown` elsewhere.
pub fn current() -> Power {
    #[cfg(target_os = "linux")]
    {
        read(Path::new("/sys/class/power_supply"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Power::Unknown
    }
}

/// Reads a sysfs `power_supply` directory. A `Mains` or `USB` supply that is online means mains;
/// when there are such supplies and none is online, the machine runs on battery. Without them, a
/// `Discharging` battery means battery. No battery at all is a desktop, so mains. Batteries with
/// `scope=Device` (a wireless mouse) are not the machine's.
pub fn read(dir: &Path) -> Power {
    let Ok(entries) = fs::read_dir(dir) else {
        return Power::Unknown;
    };
    let value = |supply: &Path, name: &str| {
        fs::read_to_string(supply.join(name))
            .map(|text| text.trim().to_owned())
            .unwrap_or_default()
    };
    let mut external = Vec::new();
    let mut discharging = Vec::new();
    for entry in entries.flatten() {
        let supply = entry.path();
        if value(&supply, "scope") == "Device" {
            continue;
        }
        match value(&supply, "type").as_str() {
            "Mains" | "USB" => external.push(value(&supply, "online") == "1"),
            "Battery" => discharging.push(value(&supply, "status") == "Discharging"),
            _ => {}
        }
    }
    if discharging.is_empty() {
        Power::Mains
    } else if !external.is_empty() {
        if external.contains(&true) {
            Power::Mains
        } else {
            Power::Battery
        }
    } else if discharging.contains(&true) {
        Power::Battery
    } else {
        Power::Mains
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::*;

    fn supply(dir: &Path, name: &str, files: &[(&str, &str)]) -> io::Result<()> {
        let supply = dir.join(name);
        fs::create_dir(&supply)?;
        for (file, text) in files {
            fs::write(supply.join(file), format!("{text}\n"))?;
        }
        Ok(())
    }

    #[test]
    fn builds_the_inhibitor_command_of_each_platform() {
        let (program, args) = awake_command("linux", 42).unwrap_or_default();
        assert_eq!(program, "systemd-inhibit");
        assert_eq!(
            args,
            [
                "--what=idle",
                "--mode=block",
                "--who=roomia",
                "--why=roomia is testing or landing a job",
                "cat",
            ]
        );
        assert_eq!(
            awake_command("macos", 42),
            Some(("caffeinate", vec!["-i".into(), "-w".into(), "42".into()]))
        );
        assert_eq!(awake_command("windows", 42), None);
    }

    #[cfg(unix)]
    #[test]
    fn the_hold_ends_with_the_turn() -> io::Result<()> {
        let mut pid = 0;
        // Leaving the turn with an error releases the hold too.
        let turn = |pid: &mut u32| -> io::Result<()> {
            // `cat` stands in for the helper: like it, it runs until it is released.
            let awake = hold(Some(Command::new("cat")), |_| {})
                .ok_or_else(|| io::Error::other("cat did not start"))?;
            *pid = awake.child.id();
            assert!(roomia_platform::process::pid_is_running(*pid));
            Err(io::Error::other("the merge failed"))
        };
        assert!(turn(&mut pid).is_err());
        assert_ne!(pid, 0);
        assert!(!roomia_platform::process::pid_is_running(pid));
        Ok(())
    }

    #[test]
    fn a_missing_program_is_noted_once() {
        let notes = std::cell::RefCell::new(Vec::new());
        for _ in 0..2 {
            let missing = Command::new("roomia-no-such-program");
            assert!(hold(Some(missing), |line| notes.borrow_mut().push(line)).is_none());
        }
        assert_eq!(notes.borrow().len(), 1);
    }

    #[test]
    fn reads_mains_and_battery_from_sysfs() -> io::Result<()> {
        let battery = [("type", "Battery"), ("status", "Discharging")];

        let online = crate::sandbox_fixture_dir()?;
        supply(online.path(), "AC", &[("type", "Mains"), ("online", "1")])?;
        // A laptop's unused USB-C port stays offline while the adapter is plugged in.
        supply(online.path(), "ucsi", &[("type", "USB"), ("online", "0")])?;
        supply(
            online.path(),
            "BAT0",
            &[("type", "Battery"), ("status", "Charging")],
        )?;
        assert_eq!(read(online.path()), Power::Mains);

        let offline = crate::sandbox_fixture_dir()?;
        supply(offline.path(), "AC", &[("type", "Mains"), ("online", "0")])?;
        supply(offline.path(), "BAT0", &battery)?;
        assert_eq!(read(offline.path()), Power::Battery);

        let no_mains = crate::sandbox_fixture_dir()?;
        supply(no_mains.path(), "BAT0", &battery)?;
        assert_eq!(read(no_mains.path()), Power::Battery);

        let desktop = crate::sandbox_fixture_dir()?;
        supply(
            desktop.path(),
            "mouse",
            &[
                ("type", "Battery"),
                ("scope", "Device"),
                ("status", "Discharging"),
            ],
        )?;
        assert_eq!(read(desktop.path()), Power::Mains);
        assert_eq!(read(&desktop.path().join("missing")), Power::Unknown);
        Ok(())
    }
}
