//! The Memory tab's note list as a tree of folders. Pure: the view only draws what these
//! functions return.
//!
//! Order: at the vault root the notes come first (they sit at the top of the list), then the
//! folders. Inside a folder, sub-folders come first, then its notes. Each group is alphabetical,
//! ignoring case.

use std::collections::HashSet;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeNode {
    /// The folder name or the note's file name.
    pub name: String,
    /// The folder's path (`log/2026`, no trailing slash) or the note's full path. Unique, so two
    /// notes with the same name in different folders stay apart.
    pub path: String,
    pub is_folder: bool,
    /// Notes in the folder, sub-folders included; 1 for a note.
    pub count: usize,
    pub children: Vec<TreeNode>,
}

/// One line of the drawn list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub depth: usize,
    pub name: String,
    pub path: String,
    pub is_folder: bool,
    pub count: usize,
    /// Meaningful for folders: whether its children follow.
    pub open: bool,
}

/// The tree of `paths` (note paths relative to the vault, `/`-separated).
pub fn build_tree(paths: &[String]) -> Vec<TreeNode> {
    let mut root: Vec<TreeNode> = Vec::new();
    for path in paths {
        let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
        let Some((file, folders)) = parts.split_last() else {
            continue;
        };
        let mut level = &mut root;
        let mut folder_path = String::new();
        for folder in folders {
            if !folder_path.is_empty() {
                folder_path.push('/');
            }
            folder_path.push_str(folder);
            let position = level
                .iter()
                .position(|node| node.is_folder && node.name == *folder)
                .unwrap_or_else(|| {
                    level.push(TreeNode {
                        name: (*folder).to_owned(),
                        path: folder_path.clone(),
                        is_folder: true,
                        count: 0,
                        children: Vec::new(),
                    });
                    level.len() - 1
                });
            level[position].count += 1;
            level = &mut level[position].children;
        }
        level.push(TreeNode {
            name: (*file).to_owned(),
            path: path.clone(),
            is_folder: false,
            count: 1,
            children: Vec::new(),
        });
    }
    sort(&mut root, true);
    root
}

fn sort(level: &mut [TreeNode], root: bool) {
    level.sort_by(|a, b| {
        // Root notes lead; elsewhere folders lead.
        let a_first = a.is_folder != root;
        let b_first = b.is_folder != root;
        b_first
            .cmp(&a_first)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });
    for node in level {
        sort(&mut node.children, false);
    }
}

/// The folders that hold `path`, outermost first: `a/b/c.md` gives `a`, `a/b`.
pub fn ancestors(path: &str) -> Vec<String> {
    let mut folders = Vec::new();
    let mut end = 0;
    for part in path.split('/') {
        let next = if end == 0 {
            part.len()
        } else {
            end + 1 + part.len()
        };
        if next >= path.len() {
            break;
        }
        folders.push(path[..next].to_owned());
        end = next;
    }
    folders
}

/// The lines to draw. A folder's children follow only when it is in `open`, or when
/// `all_open` is set (a filter is active, so every folder left is a hit).
pub fn flatten(nodes: &[TreeNode], open: &HashSet<String>, all_open: bool) -> Vec<Row> {
    let mut rows = Vec::new();
    push_rows(nodes, 0, open, all_open, &mut rows);
    rows
}

fn push_rows(
    nodes: &[TreeNode],
    depth: usize,
    open: &HashSet<String>,
    all_open: bool,
    rows: &mut Vec<Row>,
) {
    for node in nodes {
        let is_open = node.is_folder && (all_open || open.contains(&node.path));
        rows.push(Row {
            depth,
            name: node.name.clone(),
            path: node.path.clone(),
            is_folder: node.is_folder,
            count: node.count,
            open: is_open,
        });
        if is_open {
            push_rows(&node.children, depth + 1, open, all_open, rows);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(list: &[&str]) -> Vec<String> {
        list.iter().map(|path| (*path).to_owned()).collect()
    }

    fn names(nodes: &[TreeNode]) -> Vec<&str> {
        nodes.iter().map(|node| node.name.as_str()).collect()
    }

    #[test]
    fn nested_paths_become_the_right_tree() {
        let tree = build_tree(&paths(&["a/b/c.md", "a/d.md", "e/f.md"]));
        assert_eq!(names(&tree), ["a", "e"]);
        assert_eq!(names(&tree[0].children), ["b", "d.md"]);
        assert_eq!(tree[0].children[0].path, "a/b");
        assert_eq!(names(&tree[0].children[0].children), ["c.md"]);
        assert_eq!(tree[0].children[0].children[0].path, "a/b/c.md");
    }

    #[test]
    fn counts_include_subfolders() {
        let tree = build_tree(&paths(&["a/b/c.md", "a/b/d.md", "a/e.md"]));
        assert_eq!(tree[0].count, 3);
        assert_eq!(tree[0].children[0].count, 2);
    }

    #[test]
    fn root_notes_lead_and_folders_come_before_notes_inside() {
        let tree = build_tree(&paths(&["z/x.md", "b.md", "a/y.md", "a.md", "a/sub/q.md"]));
        assert_eq!(names(&tree), ["a.md", "b.md", "a", "z"]);
        let a = &tree[2];
        assert_eq!(names(&a.children), ["sub", "y.md"]);
    }

    #[test]
    fn same_name_in_different_folders_stays_apart() {
        let tree = build_tree(&paths(&["x/note.md", "y/note.md", "x/y/note.md"]));
        let x = &tree[0];
        let y = &tree[1];
        assert_eq!((x.name.as_str(), x.count), ("x", 2));
        assert_eq!((y.name.as_str(), y.count), ("y", 1));
        assert_eq!(x.children[1].path, "x/note.md");
        assert_eq!(x.children[0].path, "x/y");
        assert_eq!(x.children[0].children[0].path, "x/y/note.md");
        assert_eq!(y.children[0].path, "y/note.md");
    }

    #[test]
    fn open_note_path_gives_its_parents() {
        assert_eq!(ancestors("a/b/c.md"), ["a", "a/b"]);
        assert_eq!(ancestors("a/c.md"), ["a"]);
        assert!(ancestors("c.md").is_empty());
    }

    #[test]
    fn closed_by_default_and_open_path_expands() {
        let tree = build_tree(&paths(&["a/b/c.md", "a/d.md", "e/f.md"]));
        let closed = flatten(&tree, &HashSet::new(), false);
        assert_eq!(closed.len(), 2);
        assert!(closed.iter().all(|row| row.is_folder && !row.open));
        let open: HashSet<String> = ancestors("a/b/c.md").into_iter().collect();
        let rows = flatten(&tree, &open, false);
        let shown: Vec<(&str, usize)> = rows.iter().map(|r| (r.path.as_str(), r.depth)).collect();
        assert_eq!(
            shown,
            [
                ("a", 0),
                ("a/b", 1),
                ("a/b/c.md", 2),
                ("a/d.md", 1),
                ("e", 0)
            ]
        );
    }

    #[test]
    fn filter_shows_only_folders_with_hits_and_expanded() {
        // The caller builds the tree from the notes that match.
        let tree = build_tree(&paths(&["a/b/hit.md"]));
        let rows = flatten(&tree, &HashSet::new(), true);
        let shown: Vec<&str> = rows.iter().map(|row| row.path.as_str()).collect();
        assert_eq!(shown, ["a", "a/b", "a/b/hit.md"]);
        assert!(rows[0].open && rows[1].open);
    }
}
