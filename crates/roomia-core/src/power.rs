//! Whether the machine runs on mains power or on its battery.

use std::{fs, path::Path};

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
