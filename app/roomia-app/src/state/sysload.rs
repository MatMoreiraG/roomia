#![allow(dead_code)]
//! System load snapshots for hardware sizing (H4a; wired into the app in H4b).
//!
//! On Linux the sampler reads the small `/proc` files of its own process and of the
//! system. On macOS and Windows it reads through `roomia_platform::load`, so callers
//! stay platform-agnostic. The `parse_*` functions take `&str`, so tests run on
//! fixture text and never touch live `/proc` files.
//!
//! Memory is reported in MiB (1024 KiB each, truncated). On Linux, CPU time is in
//! clock ticks from `/proc/self/stat` (utime + stime), converted with the rate from
//! `sysconf(_SC_CLK_TCK)`.

#[cfg(target_os = "linux")]
use std::fs;
use std::time::{Duration, Instant};

use roomia_platform::load::{self, Load};

/// One snapshot of process and system load. A field is `None` when it could not
/// be read; `cpu_pct` is also `None` on the first sample (see its field doc).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SysSample {
    /// Process CPU use over the interval since the previous sample, as a percent
    /// of one core: 100.0 means one core was busy for the whole interval.
    pub cpu_pct: Option<f32>,
    /// The 1-minute load average divided by the logical core count, so 1.0 means
    /// one runnable task per core on average. Always `None` on Windows.
    pub load_ratio: Option<f32>,
    /// System memory available, in MiB (`MemAvailable` on Linux).
    pub mem_available_mb: Option<u64>,
    /// Resident set size of this process, in MiB (the working set on Windows).
    pub rss_mb: Option<u64>,
}

/// A source of [`SysSample`] snapshots. The first sample of a Linux sampler has
/// no CPU interval yet, so its `cpu_pct` is `None`.
pub trait SysSampler {
    fn sample(&mut self) -> SysSample;
}

/// The 1-minute load average: the first field of `/proc/loadavg` text.
pub fn parse_loadavg(text: &str) -> Option<f32> {
    let load: f32 = text.split_whitespace().next()?.parse().ok()?;
    (load.is_finite() && load >= 0.0).then_some(load)
}

/// `MemAvailable` from `/proc/meminfo` text, in MiB. Reuses the KiB parser in
/// `crash.rs`, which already reads this line for crash reports.
pub fn parse_mem_available_mb(text: &str) -> Option<u64> {
    crate::crash::parse_mem_available_kib(text).map(|kib| kib / 1024)
}

/// `VmRSS` from `/proc/self/status` text, in MiB.
pub fn parse_rss_mb(text: &str) -> Option<u64> {
    let line = text.lines().find(|line| line.starts_with("VmRSS:"))?;
    let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kib / 1024)
}

/// utime + stime, in clock ticks, from one `/proc/self/stat` line. The command
/// name may hold spaces and parentheses, so the fields are read after the
/// last `)` (fields 14 and 15 of the line).
pub fn parse_proc_cpu_ticks(text: &str) -> Option<u64> {
    let mut fields = text.rsplit_once(')')?.1.split_whitespace();
    fields.next()?; // state
    fields.next()?; // ppid
    fields.next()?; // pgrp
    // Skip session, tty, tpgid, flags, minflt, cminflt, majflt, cmajflt.
    let mut rest = fields.skip(8);
    let utime: u64 = rest.next()?.parse().ok()?;
    let stime: u64 = rest.next()?.parse().ok()?;
    utime.checked_add(stime)
}

/// CPU percent of one core between two tick readings: the tick delta over the
/// wall-clock interval. `None` for a zero interval, a zero tick rate, or a
/// counter that went backwards.
pub fn cpu_pct(
    prev_ticks: u64,
    curr_ticks: u64,
    elapsed: Duration,
    ticks_per_second: u64,
) -> Option<f32> {
    if elapsed.is_zero() || ticks_per_second == 0 {
        return None;
    }
    let delta = curr_ticks.checked_sub(prev_ticks)?;
    let pct = delta as f32 / ticks_per_second as f32 / elapsed.as_secs_f32() * 100.0;
    pct.is_finite().then_some(pct)
}

/// The logical core count the standard library can see, for the load ratio.
pub fn logical_cores() -> Option<usize> {
    std::thread::available_parallelism().ok().map(|n| n.get())
}

fn load_ratio(loadavg: f32, cores: usize) -> Option<f32> {
    if cores == 0 || !loadavg.is_finite() || loadavg < 0.0 {
        return None;
    }
    Some(loadavg / cores as f32)
}

fn sample_from_texts(
    cpu_pct: Option<f32>,
    loadavg: Option<&str>,
    meminfo: Option<&str>,
    status: Option<&str>,
    cores: Option<usize>,
) -> SysSample {
    SysSample {
        cpu_pct,
        load_ratio: loadavg
            .and_then(parse_loadavg)
            .and_then(|load| cores.and_then(|n| load_ratio(load, n))),
        mem_available_mb: meminfo.and_then(parse_mem_available_mb),
        rss_mb: status.and_then(parse_rss_mb),
    }
}

/// A quick snapshot for the initial Auto hardware sizing: the core count is
/// folded into `load_ratio`, and `cpu_pct` is `None` because no sampling
/// interval has passed yet. Other fields are `None` when unreadable.
pub fn first_start_probe() -> SysSample {
    #[cfg(target_os = "linux")]
    {
        linux_probe()
    }
    #[cfg(not(target_os = "linux"))]
    {
        sample_from_load(None, load::read(), logical_cores())
    }
}

#[cfg(target_os = "linux")]
fn linux_probe() -> SysSample {
    sample_from_texts(
        None,
        read_proc("/proc/loadavg").as_deref(),
        read_proc("/proc/meminfo").as_deref(),
        read_proc("/proc/self/status").as_deref(),
        logical_cores(),
    )
}

#[cfg(target_os = "linux")]
fn read_proc(path: &str) -> Option<String> {
    fs::read_to_string(path).ok()
}

/// The Linux sampler: reads `/proc/self/stat`, `/proc/self/status`,
/// `/proc/loadavg` and `/proc/meminfo` on each sample.
#[cfg(target_os = "linux")]
#[derive(Debug)]
pub struct LinuxSampler {
    prev: Option<(u64, Instant)>,
    ticks_per_second: u64,
}

#[cfg(target_os = "linux")]
impl LinuxSampler {
    pub fn new() -> Self {
        Self {
            prev: None,
            ticks_per_second: clock_ticks_per_second(),
        }
    }
}

#[cfg(target_os = "linux")]
impl Default for LinuxSampler {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(target_os = "linux")]
impl SysSampler for LinuxSampler {
    fn sample(&mut self) -> SysSample {
        let now = Instant::now();
        let ticks = read_proc("/proc/self/stat").and_then(|text| parse_proc_cpu_ticks(&text));
        let cpu = self.prev.and_then(|(prev_ticks, at)| {
            ticks.and_then(|curr| {
                cpu_pct(
                    prev_ticks,
                    curr,
                    now.duration_since(at),
                    self.ticks_per_second,
                )
            })
        });
        // Keep the old baseline when the read failed, so the next good tick
        // reading still spans the whole interval since it.
        if let Some(curr) = ticks {
            self.prev = Some((curr, now));
        }
        sample_from_texts(
            cpu,
            read_proc("/proc/loadavg").as_deref(),
            read_proc("/proc/meminfo").as_deref(),
            read_proc("/proc/self/status").as_deref(),
            logical_cores(),
        )
    }
}

#[cfg(target_os = "linux")]
fn clock_ticks_per_second() -> u64 {
    // SAFETY: sysconf has no preconditions.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    u64::try_from(hz).ok().filter(|hz| *hz > 0).unwrap_or(100)
}

/// CPU percent of one core between two readings of the process's CPU time. `None` for a
/// zero interval or a time that went backwards.
fn cpu_time_pct(prev: Duration, curr: Duration, elapsed: Duration) -> Option<f32> {
    if elapsed.is_zero() {
        return None;
    }
    let used = curr.checked_sub(prev)?;
    Some(used.as_secs_f32() / elapsed.as_secs_f32() * 100.0)
}

fn sample_from_load(cpu_pct: Option<f32>, load: Load, cores: Option<usize>) -> SysSample {
    const MIB: u64 = 1024 * 1024;
    SysSample {
        cpu_pct,
        load_ratio: load
            .load_average
            .and_then(|average| cores.and_then(|n| load_ratio(average, n))),
        mem_available_mb: load.available_bytes.map(|bytes| bytes / MIB),
        rss_mb: load.rss_bytes.map(|bytes| bytes / MIB),
    }
}

/// The sampler outside Linux: reads through `roomia_platform::load`, which knows macOS and
/// Windows. On other systems every field stays `None`.
#[derive(Debug, Default)]
pub struct OsSampler {
    prev: Option<(Duration, Instant)>,
}

impl OsSampler {
    pub fn new() -> Self {
        Self::default()
    }
}

impl SysSampler for OsSampler {
    fn sample(&mut self) -> SysSample {
        let now = Instant::now();
        let load = load::read();
        let cpu = self.prev.and_then(|(prev, at)| {
            load.cpu_time
                .and_then(|curr| cpu_time_pct(prev, curr, now.duration_since(at)))
        });
        // As on Linux, a failed read keeps the old baseline.
        if let Some(curr) = load.cpu_time {
            self.prev = Some((curr, now));
        }
        sample_from_load(cpu, load, logical_cores())
    }
}

/// The sampler for this platform; callers need no `cfg` of their own.
#[cfg(target_os = "linux")]
pub type PlatformSampler = LinuxSampler;

/// The sampler for this platform; callers need no `cfg` of their own.
#[cfg(not(target_os = "linux"))]
pub type PlatformSampler = OsSampler;

#[cfg(test)]
mod tests {
    use super::*;

    // After the command and state, the numbers run ppid 1 to cmajflt 10, then
    // utime 140 and stime 60, so the tick total is 200. The command name holds
    // a space and parentheses.
    const STAT: &str = "4321 (roomia app (beta)) R 1 2 3 4 5 6 7 8 9 10 140 60 0 0 20 0\n";
    const LOADAVG: &str = "0.52 0.58 0.59 1/234 5678\n";
    const MEMINFO: &str = "MemTotal: 16384 kB\nMemAvailable:   12288 kB\nMemFree: 4096 kB\n";
    const STATUS: &str = "Name:\troomia\nVmPeak:\t 99999 kB\nVmRSS:\t 20480 kB\nVmSize:\t 1 kB\n";

    #[test]
    fn loadavg_parses_the_one_minute_field() {
        assert_eq!(parse_loadavg(LOADAVG), Some(0.52));
        assert_eq!(parse_loadavg("4 3 2"), Some(4.0));
    }

    #[test]
    fn loadavg_rejects_malformed_input() {
        assert_eq!(parse_loadavg(""), None);
        assert_eq!(parse_loadavg("soon 0.5 0.5"), None);
        assert_eq!(parse_loadavg("-1 0.5 0.5"), None);
        assert_eq!(parse_loadavg("inf 0.5 0.5"), None);
        assert_eq!(parse_loadavg("NaN 0.5 0.5"), None);
    }

    #[test]
    fn load_ratio_divides_by_cores() {
        assert_eq!(load_ratio(4.0, 4), Some(1.0));
        assert_eq!(load_ratio(1.0, 4), Some(0.25));
        assert_eq!(load_ratio(1.0, 0), None);
        assert_eq!(load_ratio(f32::INFINITY, 4), None);
        assert_eq!(load_ratio(-1.0, 4), None);
    }

    #[test]
    fn mem_available_parses_to_mebibytes() {
        assert_eq!(parse_mem_available_mb(MEMINFO), Some(12));
        assert_eq!(parse_mem_available_mb("MemAvailable: 1024 kB\n"), Some(1));
        // Sub-MiB remainders truncate, as everywhere in this module.
        assert_eq!(parse_mem_available_mb("MemAvailable: 1536 kB\n"), Some(1));
    }

    #[test]
    fn mem_available_rejects_malformed_input() {
        assert_eq!(parse_mem_available_mb(""), None);
        assert_eq!(parse_mem_available_mb("MemTotal: 16384 kB\n"), None);
        assert_eq!(parse_mem_available_mb("MemAvailable: soon kB\n"), None);
        assert_eq!(parse_mem_available_mb("MemAvailable:\n"), None);
        assert_eq!(parse_mem_available_mb("MemAvailable: -1 kB\n"), None);
    }

    #[test]
    fn rss_parses_vm_rss_to_mebibytes() {
        assert_eq!(parse_rss_mb(STATUS), Some(20));
        assert_eq!(parse_rss_mb("VmRSS: 1024 kB\n"), Some(1));
        assert_eq!(parse_rss_mb("VmRSS: 0 kB\n"), Some(0));
    }

    #[test]
    fn rss_rejects_malformed_input() {
        assert_eq!(parse_rss_mb(""), None);
        assert_eq!(parse_rss_mb("VmHWM: 20480 kB\n"), None);
        assert_eq!(parse_rss_mb("VmRSS: soon kB\n"), None);
        assert_eq!(parse_rss_mb("VmRSS:\n"), None);
        assert_eq!(parse_rss_mb("VmRSS: -1 kB\n"), None);
    }

    #[test]
    fn cpu_ticks_sum_utime_and_stime_after_the_command() {
        assert_eq!(parse_proc_cpu_ticks(STAT), Some(200));
        assert_eq!(
            parse_proc_cpu_ticks("(x) R 1 2 3 4 5 6 7 8 9 10 7 8"),
            Some(15)
        );
    }

    #[test]
    fn cpu_ticks_reject_malformed_input() {
        assert_eq!(parse_proc_cpu_ticks(""), None);
        assert_eq!(parse_proc_cpu_ticks("4321 roomia R 1 2 3"), None);
        assert_eq!(parse_proc_cpu_ticks("(x) R 1 2 3"), None);
        assert_eq!(
            parse_proc_cpu_ticks("(x) R 1 2 3 4 5 6 7 8 9 10 x 60"),
            None
        );
        assert_eq!(parse_proc_cpu_ticks("(x) R 1 2 3 4 5 6 7 8 9 10 7 x"), None);
        let overflow = format!("(x) R 1 2 3 4 5 6 7 8 9 10 {} 1", u64::MAX);
        assert_eq!(parse_proc_cpu_ticks(&overflow), None);
    }

    #[test]
    fn cpu_pct_measures_the_delta_over_the_interval() {
        // 100 ticks at 100 Hz for 1 s is one whole core busy.
        assert_eq!(
            cpu_pct(1000, 1100, Duration::from_secs(1), 100),
            Some(100.0)
        );
        // 50 ticks is 0.5 s of CPU spread over a 2 s interval.
        assert_eq!(cpu_pct(100, 150, Duration::from_secs(2), 100), Some(25.0));
        assert_eq!(cpu_pct(100, 100, Duration::from_secs(1), 100), Some(0.0));
        // Half a second at 50 Hz: 25 ticks is 0.5 s of CPU in 0.5 s.
        assert_eq!(cpu_pct(0, 25, Duration::from_millis(500), 50), Some(100.0));
    }

    #[test]
    fn cpu_pct_rejects_unusable_intervals() {
        assert_eq!(cpu_pct(100, 200, Duration::ZERO, 100), None);
        assert_eq!(cpu_pct(100, 200, Duration::from_secs(1), 0), None);
        assert_eq!(cpu_pct(200, 100, Duration::from_secs(1), 100), None);
    }

    #[test]
    fn a_sample_comes_from_fixture_texts() {
        let sample = sample_from_texts(
            Some(12.5),
            Some("4.0 0.5 0.5 1/2 3"),
            Some(MEMINFO),
            Some(STATUS),
            Some(4),
        );
        assert_eq!(
            sample,
            SysSample {
                cpu_pct: Some(12.5),
                load_ratio: Some(1.0),
                mem_available_mb: Some(12),
                rss_mb: Some(20),
            }
        );
    }

    #[test]
    fn malformed_texts_give_an_empty_sample() {
        let sample = sample_from_texts(None, Some("junk"), Some("junk"), Some("junk"), Some(4));
        assert_eq!(sample, SysSample::default());
        // Without a core count the load ratio alone drops out.
        let sample = sample_from_texts(None, Some(LOADAVG), Some(MEMINFO), Some(STATUS), None);
        assert_eq!(sample.cpu_pct, None);
        assert_eq!(sample.load_ratio, None);
        assert_eq!(sample.mem_available_mb, Some(12));
        assert_eq!(sample.rss_mb, Some(20));
        assert_eq!(
            sample_from_texts(None, None, None, None, None),
            SysSample::default()
        );
    }

    #[test]
    fn logical_cores_is_never_zero() {
        assert!(logical_cores().is_none_or(|n| n > 0));
    }

    #[test]
    fn a_sample_comes_from_an_os_reading() {
        let load = Load {
            cpu_time: Some(Duration::from_secs(9)),
            rss_bytes: Some(20 * 1024 * 1024 + 1),
            available_bytes: Some(12 * 1024 * 1024),
            load_average: Some(2.0),
        };
        assert_eq!(
            sample_from_load(Some(12.5), load, Some(4)),
            SysSample {
                cpu_pct: Some(12.5),
                load_ratio: Some(0.5),
                mem_available_mb: Some(12),
                rss_mb: Some(20),
            }
        );
        assert_eq!(
            sample_from_load(None, Load::default(), Some(4)),
            SysSample::default()
        );
    }

    #[test]
    fn cpu_time_pct_measures_the_delta_over_the_interval() {
        let secs = Duration::from_secs;
        assert_eq!(cpu_time_pct(secs(1), secs(2), secs(2)), Some(50.0));
        assert_eq!(cpu_time_pct(secs(1), secs(1), Duration::ZERO), None);
        assert_eq!(cpu_time_pct(secs(2), secs(1), secs(1)), None);
    }

    #[cfg(any(target_os = "macos", windows))]
    #[test]
    fn the_os_sampler_has_memory_at_once_and_cpu_from_the_second_sample() {
        let mut sampler = OsSampler::new();
        let first = sampler.sample();
        assert_eq!(first.cpu_pct, None);
        assert!(first.mem_available_mb.is_some());
        assert!(first.rss_mb.is_some());
        std::thread::sleep(Duration::from_millis(20));
        assert!(sampler.sample().cpu_pct.is_some());
    }
}
