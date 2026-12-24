//! Opt-in memory history (#224): with `ROOMIA_MEMORY_LOG` set, appends one JSON line per
//! interval to `app-memory.jsonl` in the crash folder's parent (see `docs/crash-report.md`), so a
//! long session shows which number grows. Off by default; the app then starts no task for it.
//!
//! The UI thread only counts its own collections; [`append`] reads the process and GPU numbers
//! and writes the line, and belongs on a background thread.

// Only unix reads the GPU numbers, so their parsers go unused elsewhere.
#![cfg_attr(not(unix), allow(dead_code))]

use std::{collections::BTreeMap, fs, io::Write, path::Path, time::Duration};

use roomia_platform::crash as platform_crash;
use serde_json::{Map, Value, json};

use crate::crash;

const ENV: &str = "ROOMIA_MEMORY_LOG";
const FILE: &str = "app-memory.jsonl";
const LIMIT: u64 = 5 * 1024 * 1024;
const DEFAULT_SECONDS: u64 = 30;
const MIN_SECONDS: u64 = 5;
const SMI_TIMEOUT: Duration = Duration::from_secs(3);

/// The sampling interval the environment asks for, or `None` when logging is off.
pub fn interval() -> Option<Duration> {
    parse_interval(std::env::var_os(ENV)?.to_str()?)
}

/// Empty or `0` is off; a number is seconds (at least 5); any other text means 30 s.
fn parse_interval(value: &str) -> Option<Duration> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    match value.parse::<u64>() {
        Ok(0) => None,
        Ok(seconds) => Some(Duration::from_secs(seconds.max(MIN_SECONDS))),
        Err(_) => Some(Duration::from_secs(DEFAULT_SECONDS)),
    }
}

/// Mappings of GPU memory in a `maps` listing: how many and their size, by kind.
fn parse_gpu_maps(text: &str) -> BTreeMap<&'static str, (u64, u64)> {
    let mut found = BTreeMap::new();
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let Some((start, end)) = fields.next().and_then(|range| range.split_once('-')) else {
            continue;
        };
        let Some(kind) = fields.nth(4).and_then(gpu_kind) else {
            continue;
        };
        let (Ok(start), Ok(end)) = (u64::from_str_radix(start, 16), u64::from_str_radix(end, 16))
        else {
            continue;
        };
        let entry: &mut (u64, u64) = found.entry(kind).or_default();
        entry.0 += 1;
        entry.1 += end.saturating_sub(start) / 1024;
    }
    found
}

/// The kind of GPU object a mapping's or descriptor's target is, if any.
fn gpu_kind(target: &str) -> Option<&'static str> {
    if target.starts_with("/dev/nvidia") {
        Some("nvidia")
    } else if target.starts_with("/dev/dri/") {
        Some("dri")
    } else if target.contains("dmabuf") {
        Some("dmabuf")
    } else {
        None
    }
}

/// One DRM descriptor's `fdinfo`: its client id and its memory keys in KiB. Intel and AMD
/// report them; the NVIDIA proprietary driver does not.
fn parse_drm_fdinfo(text: &str) -> Option<(u64, Vec<(String, u64)>)> {
    let mut client = None;
    let mut memory = Vec::new();
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let mut value = value.split_whitespace();
        let Some(number) = value.next().and_then(|n| n.parse::<u64>().ok()) else {
            continue;
        };
        if key == "drm-client-id" {
            client = Some(number);
        } else if key.starts_with("drm-total-") || key.starts_with("drm-resident-") {
            let kib = match value.next() {
                Some("KiB") => number,
                Some("MiB") => number.saturating_mul(1024),
                _ => number / 1024,
            };
            memory.push((key.to_owned(), kib));
        }
    }
    client.map(|client| (client, memory))
}

/// From `nvidia-smi -q -d MEMORY,PIDS`: the cards' total and used video memory, and what `pid`
/// holds, all in MiB and summed over cards. A number that is not listed is left out.
fn parse_nvidia_smi(text: &str, pid: u32) -> BTreeMap<&'static str, u64> {
    let mut found = BTreeMap::new();
    let mut in_frame_buffer = false;
    let mut own = false;
    for line in text.lines().map(str::trim) {
        let Some((key, value)) = line.split_once(':') else {
            // A section heading.
            in_frame_buffer = line == "FB Memory Usage";
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        if key == "Process ID" {
            own = value.parse() == Ok(pid);
            in_frame_buffer = false;
            continue;
        }
        let name = match key {
            "Total" if in_frame_buffer => "vram_total_mib",
            "Used" if in_frame_buffer => "vram_used_mib",
            "Used GPU Memory" if own => "vram_app_mib",
            _ => continue,
        };
        if let Some(mib) = value
            .strip_suffix(" MiB")
            .and_then(|v| v.parse::<u64>().ok())
        {
            *found.entry(name).or_default() += mib;
        }
    }
    found
}

/// The `VmSwap` line of a `status` file, in KiB.
fn parse_swap_kib(text: &str) -> Option<u64> {
    let line = text.lines().find_map(|l| l.strip_prefix("VmSwap:"))?;
    line.split_whitespace().next()?.parse().ok()
}

fn process_numbers() -> Value {
    let status = platform_crash::process_status_text().unwrap_or_default();
    let [anon, file, shmem] = crash::parse_rss_breakdown(&status);
    let rss = platform_crash::process_memory_text()
        .zip(platform_crash::page_bytes().ok())
        .and_then(|(statm, page)| crash::parse_statm_rss_kib(&statm, page));
    let available =
        platform_crash::system_memory_text().and_then(|text| crash::parse_mem_available_kib(&text));
    let out = json!({
        "rss_kib": rss,
        "rss_anon_kib": anon,
        "rss_file_kib": file,
        "rss_shmem_kib": shmem,
        "swap_kib": parse_swap_kib(&status),
        "mem_available_kib": available,
    });
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    let out = {
        let info = platform_crash::mallinfo2();
        let mut out = out;
        out["heap_used_bytes"] = info.uordblks.into();
        out["heap_free_bytes"] = info.fordblks.into();
        out["heap_mapped_bytes"] = info.hblkhd.into();
        out
    };
    out
}

/// GPU objects this process holds. `nvidia-smi` runs only while the process has an NVIDIA
/// device open, so the log never starts using a card the app does not use.
#[cfg(unix)]
fn gpu_numbers() -> Value {
    let mut out = Map::new();
    if let Ok(maps) = fs::read_to_string("/proc/self/maps") {
        out.insert("maps".into(), maps.lines().count().into());
        for (kind, (count, kib)) in parse_gpu_maps(&maps) {
            out.insert(format!("{kind}_maps"), count.into());
            out.insert(format!("{kind}_maps_kib"), kib.into());
        }
    }
    let mut fds = 0u64;
    let mut gpu_fds: BTreeMap<&str, u64> = BTreeMap::new();
    let mut clients = BTreeMap::new();
    for entry in fs::read_dir("/proc/self/fd")
        .into_iter()
        .flatten()
        .flatten()
    {
        fds += 1;
        let Ok(target) = fs::read_link(entry.path()) else {
            continue;
        };
        let target = target.to_string_lossy();
        let Some(kind) = gpu_kind(&target) else {
            continue;
        };
        *gpu_fds.entry(kind).or_default() += 1;
        if kind == "dri"
            && let Ok(info) =
                fs::read_to_string(Path::new("/proc/self/fdinfo").join(entry.file_name()))
            && let Some((client, memory)) = parse_drm_fdinfo(&info)
        {
            // Duplicated descriptors name the same client; count it once.
            clients.insert(client, memory);
        }
    }
    out.insert("fds".into(), fds.into());
    for (kind, count) in &gpu_fds {
        out.insert(format!("{kind}_fds"), (*count).into());
    }
    let mut drm: BTreeMap<String, u64> = BTreeMap::new();
    for (key, kib) in clients.into_values().flatten() {
        *drm.entry(format!("{key}_kib")).or_default() += kib;
    }
    out.extend(drm.into_iter().map(|(key, kib)| (key, kib.into())));
    if gpu_fds.contains_key("nvidia") {
        let args = ["-q", "-d", "MEMORY,PIDS"].map(str::to_owned);
        match crash::run_capped("nvidia-smi", &args, SMI_TIMEOUT) {
            Ok(text) => out.extend(
                parse_nvidia_smi(&text, std::process::id())
                    .into_iter()
                    .map(|(key, mib)| (key.to_owned(), mib.into())),
            ),
            Err(problem) => {
                out.insert("nvidia_smi".into(), problem.into());
            }
        }
    }
    Value::Object(out)
}

#[cfg(not(unix))]
fn gpu_numbers() -> Value {
    Value::Object(Map::new())
}

/// The log line for the app's collection sizes and the process and GPU readings.
fn line(time: &str, uptime_s: u64, app: &[(&str, u64)], process: Value, gpu: Value) -> String {
    let app: Map<String, Value> = app
        .iter()
        .map(|&(name, size)| (name.to_owned(), size.into()))
        .collect();
    json!({
        "time": time,
        "pid": std::process::id(),
        "uptime_s": uptime_s,
        "process": process,
        "gpu": gpu,
        "app": app,
    })
    .to_string()
}

/// Reads the process and GPU numbers and appends one line under `dir`, rotating at 5 MB.
pub fn append(dir: &Path, uptime: Duration, app: &[(&str, u64)]) -> std::io::Result<()> {
    let path = dir.join(FILE);
    let text = line(
        &chrono::Utc::now().to_rfc3339(),
        uptime.as_secs(),
        app,
        process_numbers(),
        gpu_numbers(),
    );
    fs::create_dir_all(dir)?;
    crash::rotate(&path, LIMIT);
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(file, "{text}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_variable_turns_logging_on_with_an_interval() {
        assert_eq!(parse_interval(""), None);
        assert_eq!(parse_interval("0"), None);
        assert_eq!(parse_interval("1"), Some(Duration::from_secs(5)));
        assert_eq!(parse_interval(" 60 "), Some(Duration::from_secs(60)));
        assert_eq!(parse_interval("yes"), Some(Duration::from_secs(30)));
    }

    #[test]
    fn gpu_mappings_are_counted_and_sized_by_kind() {
        let maps = "\
7f0000000000-7f0000001000 rw-s 00000000 00:05 1 /dev/nvidia0
7f0000001000-7f0000004000 rw-s 00000000 00:05 2 /dev/nvidiactl
7f0000004000-7f0000006000 rw-s 00000000 00:05 3 /dev/dri/renderD128
7f0000006000-7f0000007000 rw-s 00000000 00:0e 4 /dmabuf:
7f0000007000-7f0000008000 r-xp 00000000 00:2f 5 /usr/lib/libnvidia-glcore.so
7f0000008000-7f0000009000 rw-p 00000000 00:00 0
";
        let found = parse_gpu_maps(maps);
        assert_eq!(found["nvidia"], (2, 16));
        assert_eq!(found["dri"], (1, 8));
        assert_eq!(found["dmabuf"], (1, 4));
        assert_eq!(found.len(), 3);
    }

    #[test]
    fn drm_fdinfo_gives_the_client_and_its_memory_in_kib() {
        let text = "pos:\t0\ndrm-driver:\ti915\ndrm-client-id:\t7\ndrm-total-system0:\t2 MiB\ndrm-resident-system0:\t12 KiB\ndrm-total-stolen:\t2048\n";
        assert_eq!(
            parse_drm_fdinfo(text),
            Some((
                7,
                vec![
                    ("drm-total-system0".to_owned(), 2048),
                    ("drm-resident-system0".to_owned(), 12),
                    ("drm-total-stolen".to_owned(), 2),
                ]
            ))
        );
        assert_eq!(parse_drm_fdinfo("pos:\t0\n"), None);
    }

    #[test]
    fn nvidia_smi_gives_card_and_own_video_memory() {
        let text = "\
GPU 00000000:01:00.0
    FB Memory Usage
        Total                             : 8188 MiB
        Used                              : 900 MiB
    BAR1 Memory Usage
        Total                             : 8192 MiB
        Used                              : 5 MiB
    Processes
        Process ID                        : 100
            Type                          : G
            Used GPU Memory               : 500 MiB
        Process ID                        : 42
            Type                          : G
            Used GPU Memory               : 300 MiB
";
        let found = parse_nvidia_smi(text, 42);
        assert_eq!(found["vram_total_mib"], 8188);
        assert_eq!(found["vram_used_mib"], 900);
        assert_eq!(found["vram_app_mib"], 300);
        assert!(!parse_nvidia_smi(text, 7).contains_key("vram_app_mib"));
    }

    #[test]
    fn a_line_holds_every_section() {
        let text = line(
            "t",
            9,
            &[("graph_nodes", 3)],
            json!({"rss_kib": 1}),
            json!({}),
        );
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["uptime_s"], 9);
        assert_eq!(value["app"]["graph_nodes"], 3);
        assert_eq!(value["process"]["rss_kib"], 1);
        assert_eq!(parse_swap_kib("VmSwap:\t  12 kB\n"), Some(12));
    }
}
