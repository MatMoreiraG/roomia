use super::*;
use std::collections::BTreeMap;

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
    let pages = tree_resident_pages(&processes()?, root)?;
    Some((pages * page_size()?).div_ceil(1024 * 1024))
}

/// Resident memory in MB (rounded down) of the process tree of each of `roots`, from one scan.
/// A process below several roots counts only for the nearest one, so no memory is in two
/// results. A root that is gone or cannot be read is not in the map.
pub(crate) fn separate_trees_rss_mb(roots: &[u32]) -> BTreeMap<u32, u64> {
    let (Some(page), Some(procs)) = (page_size(), processes()) else {
        return BTreeMap::new();
    };
    separate_tree_pages(&procs, roots)
        .into_iter()
        .map(|(root, pages)| (root, pages * page / (1024 * 1024)))
        .collect()
}

fn page_size() -> Option<u64> {
    // SAFETY: sysconf only reads a system constant.
    u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) })
        .ok()
        .filter(|page| *page > 0)
}

/// The `(pid, parent, resident pages)` of every process that can be read.
fn processes() -> Option<Vec<(u32, u32, u64)>> {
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
    Some(procs)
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

/// The resident pages of each listed root in `(pid, parent, pages)` rows, where each process
/// counts for its nearest root only.
fn separate_tree_pages(procs: &[(u32, u32, u64)], roots: &[u32]) -> BTreeMap<u32, u64> {
    let parents: BTreeMap<u32, u32> = procs.iter().map(|&(pid, ppid, _)| (pid, ppid)).collect();
    let mut trees: BTreeMap<u32, u64> = roots
        .iter()
        .filter(|root| parents.contains_key(*root))
        .map(|&root| (root, 0))
        .collect();
    for &(pid, _, pages) in procs {
        let mut at = pid;
        // The rows are not read at one instant, so a reused pid could close a loop: the climb
        // is bounded.
        for _ in 0..procs.len() {
            if let Some(total) = trees.get_mut(&at) {
                *total += pages;
                break;
            }
            let Some(&parent) = parents.get(&at) else {
                break;
            };
            at = parent;
        }
    }
    trees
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
    fn a_process_below_two_roots_counts_for_the_nearest_one() {
        let procs = [
            (10, 1, 5),
            (11, 10, 7),
            (12, 11, 11),
            (13, 12, 2),
            (14, 1, 100),
        ];
        assert_eq!(
            separate_tree_pages(&procs, &[10, 12, 99]),
            BTreeMap::from([(10, 12), (12, 13)])
        );
        // A loop of parents ends and counts for nobody.
        let looped = [(10, 1, 5), (20, 21, 1), (21, 20, 1)];
        assert_eq!(
            separate_tree_pages(&looped, &[10]),
            BTreeMap::from([(10, 5)])
        );
    }

    #[test]
    fn reads_the_resident_memory_of_this_process() {
        let own = std::process::id();
        assert!(process_tree_rss_mb(own).is_some_and(|mb| mb > 0));
        let trees = separate_trees_rss_mb(&[own, u32::MAX]);
        assert_eq!(trees.keys().collect::<Vec<_>>(), [&own]);
    }
}
