//! Host resource snapshots and admission decisions for concurrent jobs.

use std::{fs, io};

#[derive(Debug, PartialEq)]
pub struct Snapshot {
    pub mem_available_mb: u64,
    pub cpu_pressure_avg10: f64,
    pub mem_pressure_avg10: f64,
}

impl Snapshot {
    pub fn read() -> io::Result<Self> {
        let meminfo = fs::read_to_string("/proc/meminfo")?;
        let cpu = read_pressure("/proc/pressure/cpu")?;
        let mem = read_pressure("/proc/pressure/memory")?;
        Self::parse(&meminfo, &cpu, &mem)
    }

    pub fn parse(meminfo: &str, cpu: &str, mem: &str) -> io::Result<Self> {
        let mem_available_kb = meminfo
            .lines()
            .find_map(|line| line.strip_prefix("MemAvailable:"))
            .and_then(|value| value.split_whitespace().next())
            .and_then(|value| value.parse::<u64>().ok())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid or missing MemAvailable",
                )
            })?;

        Ok(Self {
            mem_available_mb: mem_available_kb / 1024,
            cpu_pressure_avg10: pressure_avg10(cpu),
            mem_pressure_avg10: pressure_avg10(mem),
        })
    }
}

fn read_pressure(path: &str) -> io::Result<String> {
    match fs::read_to_string(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        result => result,
    }
}

fn pressure_avg10(pressure: &str) -> f64 {
    pressure
        .lines()
        .map(str::split_whitespace)
        .find_map(|mut fields| {
            if fields.next() == Some("some") {
                fields.find_map(|field| field.strip_prefix("avg10="))
            } else {
                None
            }
        })
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| (0.0..=100.0).contains(value))
        .unwrap_or(0.0)
}

#[derive(Debug, PartialEq, Eq)]
pub struct Cost {
    pub peak_mb: u64,
}

pub fn default_cost(language: &str) -> Cost {
    let peak_mb = match language.to_ascii_lowercase().as_str() {
        "rust" => 4096,
        "python" => 1024,
        "go" => 2048,
        "java" => 3072,
        _ => 1536, // Node and all other languages.
    };
    Cost { peak_mb }
}

#[derive(Debug, PartialEq)]
pub struct Policy {
    pub reserve_desktop_mb: u64,
    pub max_cpu_pressure: f64,
    pub max_mem_pressure: f64,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            reserve_desktop_mb: 3072,
            max_cpu_pressure: 40.0,
            max_mem_pressure: 10.0,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    Admit,
    Wait { reason: String },
}

pub fn admit(
    snapshot: &Snapshot,
    reserved_mb: u64,
    cost: &Cost,
    policy: &Policy,
    running: usize,
) -> Decision {
    // Let the first job start even when the host is below the configured limits.
    if running == 0 {
        return Decision::Admit;
    }

    let free_mb = snapshot
        .mem_available_mb
        .saturating_sub(policy.reserve_desktop_mb)
        .saturating_sub(reserved_mb);
    if free_mb < cost.peak_mb {
        return Decision::Wait {
            reason: format!(
                "waiting for memory, {free_mb} MB free, needs {} MB",
                cost.peak_mb
            ),
        };
    }

    for (resource, pressure, limit) in [
        ("CPU", snapshot.cpu_pressure_avg10, policy.max_cpu_pressure),
        (
            "memory",
            snapshot.mem_pressure_avg10,
            policy.max_mem_pressure,
        ),
    ] {
        if pressure < limit {
            continue;
        }
        return Decision::Wait {
            reason: format!("waiting for {resource} pressure, {pressure}% avg10, limit {limit}%"),
        };
    }

    Decision::Admit
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mem_available_and_some_avg10() {
        let snapshot = Snapshot::parse(
            "MemTotal: 16777216 kB\nMemFree: 1024 kB\nMemAvailable: 6291457 kB\n",
            "full avg10=99.00 avg60=0.00 total=37\nsome avg10=12.34 avg60=1.00 total=42\n",
            "some avg10=5.67 avg60=2.00 total=15\nfull avg10=3.00 avg60=0.00 total=12\n",
        )
        .unwrap();
        assert_eq!(snapshot.mem_available_mb, 6144);
        assert_eq!(snapshot.cpu_pressure_avg10, 12.34);
        assert_eq!(snapshot.mem_pressure_avg10, 5.67);
    }

    #[test]
    fn missing_pressure_defaults_to_zero_and_missing_mem_available_is_an_error() {
        let snapshot = Snapshot::parse("MemAvailable: 1024 kB\n", "", "").unwrap();
        assert_eq!(snapshot.cpu_pressure_avg10, 0.0);
        assert_eq!(snapshot.mem_pressure_avg10, 0.0);
        assert!(Snapshot::parse("MemFree: 1024 kB\n", "", "").is_err());
    }

    #[test]
    fn defaults_by_language() {
        for (language, peak_mb) in [
            ("Rust", 4096),
            ("Node", 1536),
            ("Python", 1024),
            ("Go", 2048),
            ("Java", 3072),
            ("other", 1536),
        ] {
            assert_eq!(default_cost(language), Cost { peak_mb }, "{language}");
        }
    }

    #[test]
    fn admits_when_idle() {
        let snapshot = Snapshot {
            mem_available_mb: 0,
            cpu_pressure_avg10: 100.0,
            mem_pressure_avg10: 100.0,
        };
        assert_eq!(
            admit(
                &snapshot,
                4096,
                &default_cost("rust"),
                &Policy::default(),
                0
            ),
            Decision::Admit
        );
    }

    #[test]
    fn waits_for_memory() {
        let snapshot = Snapshot {
            mem_available_mb: 6172,
            cpu_pressure_avg10: 0.0,
            mem_pressure_avg10: 0.0,
        };
        assert_eq!(
            admit(&snapshot, 0, &Cost { peak_mb: 4500 }, &Policy::default(), 1),
            Decision::Wait {
                reason: "waiting for memory, 3100 MB free, needs 4500 MB".to_owned(),
            }
        );
    }

    #[test]
    fn waits_at_pressure_limits() {
        let mut snapshot = Snapshot {
            mem_available_mb: 8192,
            cpu_pressure_avg10: 40.0,
            mem_pressure_avg10: 0.0,
        };
        let policy = Policy::default();
        let cost = default_cost("rust");
        assert_eq!(
            admit(&snapshot, 0, &cost, &policy, 1),
            Decision::Wait {
                reason: "waiting for CPU pressure, 40% avg10, limit 40%".to_owned(),
            }
        );

        snapshot.cpu_pressure_avg10 = 39.9;
        snapshot.mem_pressure_avg10 = 10.0;
        assert_eq!(
            admit(&snapshot, 0, &cost, &policy, 1),
            Decision::Wait {
                reason: "waiting for memory pressure, 10% avg10, limit 10%".to_owned(),
            }
        );
    }

    #[test]
    fn counts_reserved_memory() {
        let snapshot = Snapshot {
            mem_available_mb: 8192,
            cpu_pressure_avg10: 0.0,
            mem_pressure_avg10: 0.0,
        };
        let policy = Policy::default();
        let cost = default_cost("rust");
        assert_eq!(admit(&snapshot, 1024, &cost, &policy, 1), Decision::Admit);
        assert_eq!(
            admit(&snapshot, 1025, &cost, &policy, 1),
            Decision::Wait {
                reason: "waiting for memory, 4095 MB free, needs 4096 MB".to_owned(),
            }
        );
    }
}
