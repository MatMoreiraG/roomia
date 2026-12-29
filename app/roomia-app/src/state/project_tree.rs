//! Pure file tree for the Project tab: a sorted path index built from git output (or a plain
//! walk), folder listings in GitHub order, change marks and the ignored list. Nothing spawns a
//! process; callers run `git` off the UI thread and pass bytes in.
//! Inputs: `git -c core.quotePath=false ls-files -z --cached --others --exclude-standard`,
//! `git status --porcelain=v2 -z`, and
//! `git ls-files -z --others --ignored --exclude-standard --directory`.

// No caller until the Project tab view (P9a) lands.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

/// Folder names the non-git walker never enters.
pub const WALK_SKIP: [&str; 3] = [".git", "node_modules", "target"];

/// What git says changed about a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Modified,
    Added,
    Deleted,
    Untracked,
    Renamed,
    /// An unmerged entry (`u` record).
    Conflicted,
}

/// One `status --porcelain=v2` record that carries a mark.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusEntry {
    pub path: String,
    pub change: Change,
    /// The old path of a rename.
    pub from: Option<String>,
}

/// One row of a folder listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Child {
    pub name: String,
    /// Full path from the root, `/`-separated.
    pub path: String,
    pub is_dir: bool,
}

/// One row of the tree: a child and where it sits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub child: Child,
    /// 0 at the root.
    pub depth: usize,
    /// A folder whose children follow it.
    pub open: bool,
}

/// One entry of the ignored list; an ignored directory is a single entry.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg(test)]
pub struct IgnoredEntry {
    /// Without the trailing `/`.
    pub path: String,
    pub is_dir: bool,
}

/// The files of a workspace, sorted, with the change marks and the cap flag.
#[derive(Debug, Clone, Default)]
pub struct PathIndex {
    paths: Vec<String>,
    changes: HashMap<String, Change>,
    /// Untracked folders, with their trailing `/`: `status` lists one as `? dir/` instead of
    /// its files, so every path under it is untracked.
    untracked_dirs: Vec<String>,
    /// True when the cap cut the list: the tab shows a banner.
    pub capped: bool,
}

fn split_nul(bytes: &[u8]) -> impl Iterator<Item = String> + '_ {
    bytes
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
}

/// Paths from `ls-files -z`, in the order given.
pub fn parse_ls_files(bytes: &[u8]) -> Vec<String> {
    split_nul(bytes).collect()
}

/// Ignored entries from `ls-files -z --others --ignored --exclude-standard --directory`.
#[cfg(test)]
pub fn parse_ignored(bytes: &[u8]) -> Vec<IgnoredEntry> {
    let mut out: Vec<IgnoredEntry> = split_nul(bytes)
        .map(|p| match p.strip_suffix('/') {
            Some(dir) => IgnoredEntry {
                path: dir.to_string(),
                is_dir: true,
            },
            None => IgnoredEntry {
                path: p,
                is_dir: false,
            },
        })
        .collect();
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// Maps the `XY` code of a `1`/`2` record: rename wins, then delete, add, modify.
fn change_of_xy(xy: &str) -> Option<Change> {
    let has = |c: char| xy.contains(c);
    if has('R') {
        Some(Change::Renamed)
    } else if has('D') {
        Some(Change::Deleted)
    } else if has('A') || has('C') {
        Some(Change::Added)
    } else if has('M') || has('T') {
        Some(Change::Modified)
    } else {
        None
    }
}

/// Records of `status --porcelain=v2 -z`. Headers (`#`) and ignored (`!`) records are skipped.
/// A rename (`2`) record is followed by one more NUL field, the old path.
pub fn parse_status(bytes: &[u8]) -> Vec<StatusEntry> {
    let mut out = Vec::new();
    let mut fields = bytes.split(|b| *b == 0).filter(|s| !s.is_empty());
    while let Some(raw) = fields.next() {
        let rec = String::from_utf8_lossy(raw);
        let kind = rec.chars().next();
        match kind {
            Some('?') => {
                if let Some(p) = rec.get(2..) {
                    out.push(StatusEntry {
                        path: p.to_string(),
                        change: Change::Untracked,
                        from: None,
                    });
                }
            }
            Some('1') | Some('2') | Some('u') => {
                // Field counts before the path: `1` 8, `2` 9, `u` 10 (spaces in the path stay).
                let before = match kind {
                    Some('1') => 8,
                    Some('2') => 9,
                    _ => 10,
                };
                let mut parts = rec.splitn(before + 1, ' ');
                let _ = parts.next();
                let xy = parts.next().unwrap_or("");
                let path = parts.last();
                let from = if kind == Some('2') {
                    fields
                        .next()
                        .map(|f| String::from_utf8_lossy(f).into_owned())
                } else {
                    None
                };
                let change = if kind == Some('u') {
                    Some(Change::Conflicted)
                } else {
                    change_of_xy(xy)
                };
                if let (Some(path), Some(change)) = (path, change) {
                    out.push(StatusEntry {
                        path: path.to_string(),
                        change,
                        from,
                    });
                }
            }
            _ => {}
        }
    }
    out
}

fn key_lower(s: &str) -> String {
    s.to_lowercase()
}

impl PathIndex {
    /// Builds the index from file paths (any order), keeping at most `cap`. Sets `capped` when
    /// paths were dropped. Duplicates (a path both cached and listed as other) are removed.
    pub fn new(mut paths: Vec<String>, cap: usize) -> Self {
        paths.sort();
        paths.dedup();
        let capped = paths.len() > cap;
        paths.truncate(cap);
        PathIndex {
            paths,
            changes: HashMap::new(),
            untracked_dirs: Vec::new(),
            capped,
        }
    }

    /// From `ls-files -z` bytes.
    #[cfg(test)]
    pub fn from_ls_files(bytes: &[u8], cap: usize) -> Self {
        Self::new(parse_ls_files(bytes), cap)
    }

    /// Adds the change marks from parsed status records.
    pub fn apply_status(&mut self, entries: &[StatusEntry]) {
        for e in entries {
            if e.change == Change::Untracked && e.path.ends_with('/') {
                self.untracked_dirs.push(e.path.clone());
            }
            self.changes.insert(e.path.clone(), e.change);
        }
    }

    /// The untracked folder `path` (a file, or a folder with its trailing `/`) is in.
    fn in_untracked_dir(&self, path: &str) -> bool {
        self.untracked_dirs.iter().any(|dir| path.starts_with(dir))
    }

    pub fn len(&self) -> usize {
        self.paths.len()
    }

    #[cfg(test)]
    pub fn contains(&self, path: &str) -> bool {
        self.paths
            .binary_search_by(|p| p.as_str().cmp(path))
            .is_ok()
    }

    /// A directory is indexed by its own slash-terminated entry or by any descendant.
    pub fn contains_dir(&self, dir: &str) -> bool {
        let dir = dir.trim_matches('/');
        if dir.is_empty() {
            return true;
        }
        let prefix = format!("{dir}/");
        let start = self.paths.partition_point(|path| path < &prefix);
        self.paths
            .get(start)
            .is_some_and(|path| path.starts_with(&prefix))
    }

    /// The mark of a file path; a file inside an untracked folder is untracked.
    pub fn change(&self, path: &str) -> Option<Change> {
        self.changes
            .get(path)
            .copied()
            .or_else(|| self.in_untracked_dir(path).then_some(Change::Untracked))
    }

    /// Exclude new paths even when an older, deleted file had the same name.
    pub fn has_history(&self, child: &Child) -> bool {
        let tracked = |path: &str| {
            !matches!(
                self.change(path),
                Some(Change::Untracked | Change::Added | Change::Renamed)
            )
        };
        if !child.is_dir {
            return tracked(&child.path);
        }
        let prefix = format!("{}/", child.path);
        let start = self.paths.partition_point(|p| p < &prefix);
        self.paths[start..]
            .iter()
            .take_while(|p| p.starts_with(&prefix))
            .any(|p| tracked(p))
    }

    /// True when any file under `dir` carries a mark (the dot on a folder row).
    pub fn dir_changed(&self, dir: &str) -> bool {
        let prefix = format!("{}/", dir.trim_end_matches('/'));
        self.changes.keys().any(|p| p.starts_with(&prefix)) || self.in_untracked_dir(&prefix)
    }

    /// Rows of one folder (`""` is the root): folders first, then files, each group sorted
    /// ignoring case (ties broken by the exact name).
    pub fn children(&self, dir: &str) -> Vec<Child> {
        let dir = dir.trim_matches('/');
        let prefix = if dir.is_empty() {
            String::new()
        } else {
            format!("{dir}/")
        };
        // Every path under a prefix is contiguous in byte order.
        let start = self.paths.partition_point(|p| p.as_str() < prefix.as_str());
        let mut seen: HashSet<&str> = HashSet::new();
        let mut out = Vec::new();
        for p in &self.paths[start..] {
            let Some(rest) = p.strip_prefix(prefix.as_str()) else {
                break;
            };
            // `nested/` (an untracked nested repository) is the folder itself, not a row in it.
            if rest.is_empty() {
                continue;
            }
            let (name, is_dir) = match rest.split_once('/') {
                Some((first, _)) => (first, true),
                None => (rest, false),
            };
            if seen.insert(name) {
                out.push(Child {
                    name: name.to_string(),
                    path: format!("{prefix}{name}"),
                    is_dir,
                });
            }
        }
        out.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| key_lower(&a.name).cmp(&key_lower(&b.name)))
                .then_with(|| a.name.cmp(&b.name))
        });
        out
    }

    /// The tree as one list: each folder in `open` is followed by its children. With `find`,
    /// only the files whose name holds it (ignoring case) and their folders, all open.
    pub fn tree(&self, open: &BTreeSet<String>, find: &str) -> Vec<Row> {
        let mut rows = Vec::new();
        if find.is_empty() {
            self.push_rows("", 0, Some(open), &mut rows);
        } else {
            let find = key_lower(find);
            let found = self.paths.iter().filter(|path| {
                let name = path
                    .rsplit_once('/')
                    .map_or(path.as_str(), |(_, name)| name);
                !name.is_empty() && key_lower(name).contains(&find)
            });
            Self::new(found.cloned().collect(), usize::MAX).push_rows("", 0, None, &mut rows);
        }
        rows
    }

    /// Appends the rows of `dir`; `open: None` opens every folder.
    fn push_rows(
        &self,
        dir: &str,
        depth: usize,
        open: Option<&BTreeSet<String>>,
        rows: &mut Vec<Row>,
    ) {
        for child in self.children(dir) {
            let is_open = child.is_dir && open.is_none_or(|open| open.contains(&child.path));
            let path = is_open.then(|| child.path.clone());
            rows.push(Row {
                child,
                depth,
                open: is_open,
            });
            if let Some(path) = path {
                self.push_rows(&path, depth + 1, open, rows);
            }
        }
    }
}

/// Walks a folder that is not a git repository. Skips `WALK_SKIP`, does not follow symlinks to
/// folders, and stops at `cap` files with `capped` set.
pub fn walk_dir(root: &Path, cap: usize) -> PathIndex {
    let mut paths: Vec<String> = Vec::new();
    let mut capped = false;
    let mut stack: Vec<(std::path::PathBuf, String)> = vec![(root.to_path_buf(), String::new())];
    'walk: while let Some((dir, rel)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Ok(ft) = entry.file_type() else { continue };
            let rel_path = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            if ft.is_dir() {
                if !WALK_SKIP.contains(&name.as_str()) {
                    stack.push((entry.path(), rel_path));
                }
            } else {
                if paths.len() >= cap {
                    capped = true;
                    break 'walk;
                }
                paths.push(rel_path);
            }
        }
    }
    let mut idx = PathIndex::new(paths, usize::MAX);
    idx.capped = capped;
    idx
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idx(paths: &[&str]) -> PathIndex {
        PathIndex::new(paths.iter().map(|s| s.to_string()).collect(), usize::MAX)
    }

    fn names(c: &[Child]) -> Vec<(&str, bool)> {
        c.iter().map(|c| (c.name.as_str(), c.is_dir)).collect()
    }

    #[test]
    fn folders_first_then_files_ignoring_case() {
        let i = idx(&["b.txt", "A.txt", "zeta/x", "Alpha/y", "c.rs", "beta/z"]);
        assert_eq!(
            names(&i.children("")),
            vec![
                ("Alpha", true),
                ("beta", true),
                ("zeta", true),
                ("A.txt", false),
                ("b.txt", false),
                ("c.rs", false),
            ]
        );
    }

    #[test]
    fn open_folders_list_inline_and_find_matches_file_names() {
        let i = idx(&["src/a.rs", "src/sub/Main.rs", "main/readme", "z"]);
        let shown = |open: &[&str], find: &str| -> Vec<(String, usize)> {
            let open = open.iter().map(|dir| (*dir).to_owned()).collect();
            let rows = i.tree(&open, find).into_iter();
            rows.map(|row| (row.child.path, row.depth)).collect()
        };
        let at = |path: &str, depth: usize| (path.to_owned(), depth);
        assert_eq!(shown(&[], ""), [at("main", 0), at("src", 0), at("z", 0)]);
        assert_eq!(
            shown(&["src"], ""),
            [
                at("main", 0),
                at("src", 0),
                at("src/sub", 1),
                at("src/a.rs", 1),
                at("z", 0)
            ]
        );
        // The folder `main` holds no file of that name.
        assert_eq!(
            shown(&[], "MAIN"),
            [at("src", 0), at("src/sub", 1), at("src/sub/Main.rs", 2)]
        );
        assert!(shown(&["src"], "nope").is_empty());
    }

    #[test]
    fn slash_and_dot_siblings() {
        // "a.b" sorts before "a/b" in bytes; the folder `a` must still list `b` and come first.
        let i = idx(&["a.b", "a/b", "a/c", "a0"]);
        assert_eq!(
            names(&i.children("")),
            vec![("a", true), ("a.b", false), ("a0", false)]
        );
        let sub = i.children("a");
        assert_eq!(names(&sub), vec![("b", false), ("c", false)]);
        assert_eq!(sub[0].path, "a/b");
    }

    #[test]
    fn spaces_and_non_ascii() {
        let bytes = "my dir/file one.txt\0ünï/çà.rs\0日本/語.md\0Éa\0".as_bytes();
        let i = PathIndex::from_ls_files(bytes, 100);
        assert_eq!(
            names(&i.children("")),
            vec![
                ("my dir", true),
                ("ünï", true),
                ("日本", true),
                ("Éa", false)
            ]
        );
        assert_eq!(names(&i.children("my dir")), vec![("file one.txt", false)]);
        assert!(i.contains("ünï/çà.rs"));
    }

    #[test]
    fn deep_listing_and_duplicates() {
        let i = idx(&["s/a/b/c.rs", "s/a/d.rs", "s/a/d.rs", "t"]);
        assert_eq!(i.len(), 3);
        assert_eq!(
            names(&i.children("s/a")),
            vec![("b", true), ("d.rs", false)]
        );
        assert!(i.children("nope").is_empty());
    }

    #[test]
    fn cap_sets_flag() {
        let bytes = b"a\0b\0c\0d\0";
        let i = PathIndex::from_ls_files(bytes, 3);
        assert!(i.capped);
        assert_eq!(i.len(), 3);
        let j = PathIndex::from_ls_files(bytes, 4);
        assert!(!j.capped);
    }

    #[test]
    fn walker_skips_and_caps() {
        let t = tempfile::tempdir().unwrap();
        let r = t.path();
        for d in [".git", "node_modules", "target", "src"] {
            std::fs::create_dir_all(r.join(d)).unwrap();
            std::fs::write(r.join(d).join("f.txt"), "x").unwrap();
        }
        std::fs::write(r.join("top.txt"), "x").unwrap();
        let i = walk_dir(r, 100);
        assert!(!i.capped);
        assert_eq!(i.paths, vec!["src/f.txt", "top.txt"]);
        let c = walk_dir(r, 1);
        assert!(c.capped);
        assert_eq!(c.len(), 1);
        let exact = walk_dir(r, 2);
        assert!(!exact.capped);
    }

    #[test]
    fn ignored_target_is_one_entry() {
        let list = parse_ignored(b"target/\0.env\0web/node_modules/\0");
        assert_eq!(
            list,
            vec![
                IgnoredEntry {
                    path: ".env".into(),
                    is_dir: false
                },
                IgnoredEntry {
                    path: "target".into(),
                    is_dir: true
                },
                IgnoredEntry {
                    path: "web/node_modules".into(),
                    is_dir: true
                },
            ]
        );
    }

    /// `ls-files --others` lists an untracked nested repository as `nested/`: a folder with no
    /// listed files, never a row with an empty name.
    #[test]
    fn a_nested_repository_is_a_folder_without_an_empty_row() {
        let i = PathIndex::from_ls_files(b"a.rs\0nested/\0", 100);
        assert_eq!(
            names(&i.children("")),
            vec![("nested", true), ("a.rs", false)]
        );
        assert!(
            i.children("nested").is_empty(),
            "{:?}",
            i.children("nested")
        );
    }

    /// `status` lists an untracked folder as `? dir/`: every file under it is untracked.
    #[test]
    fn files_in_an_untracked_folder_are_marked() {
        let mut i = idx(&["dir/a.txt", "dir/sub/b.txt", "dirt.txt", "top.txt"]);
        i.apply_status(&parse_status(b"? dir/\0? top.txt\0"));
        for child in i.children("") {
            assert_eq!(i.has_history(&child), child.name == "dirt.txt");
        }
        assert_eq!(i.change("dir/a.txt"), Some(Change::Untracked));
        assert_eq!(i.change("dir/sub/b.txt"), Some(Change::Untracked));
        assert_eq!(i.change("top.txt"), Some(Change::Untracked));
        assert_eq!(i.change("dirt.txt"), None);
        assert!(i.dir_changed("dir"));
        assert!(i.dir_changed("dir/sub"));
        assert!(!i.dir_changed("other"));
    }

    #[test]
    fn status_codes_map() {
        let bytes = "# branch.oid abc\0\
1 .M N... 100644 100644 100644 h h src/mod.rs\0\
1 A. N... 000000 100644 100644 0 h new file.rs\0\
1 .D N... 100644 100644 000000 h h gone.rs\0\
1 MM N... 100644 100644 100644 h h both.rs\0\
2 R. N... 100644 100644 100644 h h R100 renamed.rs\0old name.rs\0\
? untracked/ü.txt\0\
u UU N... 1 2 3 4 h1 h2 h3 conflict.rs\0\
! ignored.o\0"
            .as_bytes();
        let e = parse_status(bytes);
        let got: Vec<(&str, Change)> = e.iter().map(|e| (e.path.as_str(), e.change)).collect();
        assert_eq!(
            got,
            vec![
                ("src/mod.rs", Change::Modified),
                ("new file.rs", Change::Added),
                ("gone.rs", Change::Deleted),
                ("both.rs", Change::Modified),
                ("renamed.rs", Change::Renamed),
                ("untracked/ü.txt", Change::Untracked),
                ("conflict.rs", Change::Conflicted),
            ]
        );
        assert_eq!(e[4].from.as_deref(), Some("old name.rs"));
        let mut i = idx(&["src/mod.rs", "new file.rs"]);
        i.apply_status(&e);
        assert_eq!(i.change("src/mod.rs"), Some(Change::Modified));
        assert!(i.dir_changed("src"));
        assert!(!i.dir_changed("other"));
    }
}
