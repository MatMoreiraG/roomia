use super::*;

pub(crate) fn read_resource_counters() -> io::Result<[String; 3]> {
    let meminfo = fs::read_to_string("/proc/meminfo")?;
    let cpu = read_pressure("/proc/pressure/cpu")?;
    let memory = read_pressure("/proc/pressure/memory")?;
    Ok([meminfo, cpu, memory])
}

fn read_pressure(path: &str) -> io::Result<String> {
    match fs::read_to_string(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        result => result,
    }
}

/// Resident memory in MB (rounded up) of process `root` and all its descendants, or `None` when
/// `root` is gone or `/proc` cannot be read. Shared pages count once per process that maps them,
/// so this can read high for a tree of workers.
pub(crate) fn process_tree_rss_mb(root: u32) -> Option<u64> {
    // SAFETY: sysconf only reads a system constant.
    let page = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) })
        .ok()
        .filter(|page| *page > 0)?;
    let mut procs = Vec::new();
    for entry in fs::read_dir("/proc").ok()?.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        else {
            continue;
        };
        // A process can end between the listing and the read: skip it.
        let (Ok(stat), Ok(statm)) = (
            fs::read_to_string(entry.path().join("stat")),
            fs::read_to_string(entry.path().join("statm")),
        ) else {
            continue;
        };
        if let (Some(parent), Some(pages)) = (stat_parent(&stat), statm_resident_pages(&statm)) {
            procs.push((pid, parent, pages));
        }
    }
    let pages = tree_resident_pages(&procs, root)?;
    Some((pages * page).div_ceil(1024 * 1024))
}

/// The parent pid in `/proc/<pid>/stat`. The command name sits in parentheses and may hold
/// spaces and parentheses, so the fields are counted from the last `)`.
fn stat_parent(stat: &str) -> Option<u32> {
    let after = &stat[stat.rfind(')')? + 1..];
    after.split_whitespace().nth(1)?.parse().ok()
}

/// The resident page count (second field) in `/proc/<pid>/statm`.
fn statm_resident_pages(statm: &str) -> Option<u64> {
    statm.split_whitespace().nth(1)?.parse().ok()
}

/// The resident pages of `root` and everything below it in `(pid, parent, pages)` rows; `None`
/// when `root` is not listed.
fn tree_resident_pages(procs: &[(u32, u32, u64)], root: u32) -> Option<u64> {
    let mut total = procs
        .iter()
        .find(|(pid, _, _)| *pid == root)
        .map(|(_, _, pages)| *pages)?;
    let mut seen = vec![root];
    let mut next = 0;
    while let Some(&parent) = seen.get(next) {
        next += 1;
        for &(pid, _, pages) in procs.iter().filter(|(_, ppid, _)| *ppid == parent) {
            if !seen.contains(&pid) {
                seen.push(pid);
                total += pages;
            }
        }
    }
    Some(total)
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_parent_and_resident_pages_of_proc_files() {
        assert_eq!(stat_parent("42 (bash) S 7 42 42 0 -1"), Some(7));
        assert_eq!(stat_parent("42 (a b) c) R 9 42"), Some(9));
        assert_eq!(stat_parent("garbage"), None);
        assert_eq!(statm_resident_pages("100 25 10 1 0 5 0\n"), Some(25));
        assert_eq!(statm_resident_pages("100"), None);
    }

    #[test]
    fn sums_a_process_and_its_descendants_only() {
        let procs = [(10, 1, 5), (11, 10, 7), (12, 11, 11), (13, 1, 100)];
        assert_eq!(tree_resident_pages(&procs, 10), Some(23));
        assert_eq!(tree_resident_pages(&procs, 12), Some(11));
        assert_eq!(tree_resident_pages(&procs, 99), None);
    }

    #[test]
    fn reads_the_resident_memory_of_this_process() {
        assert!(process_tree_rss_mb(std::process::id()).is_some_and(|mb| mb > 0));
    }
}
