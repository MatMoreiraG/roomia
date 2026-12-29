use super::*;

// ---------------------------------------------------------------------------
// Modules (folders with inventoried files + crates)
// ---------------------------------------------------------------------------

pub(super) fn build_modules(files: &[FileEntry], crates: &[CrateEntry]) -> Vec<ModuleEntry> {
    let crate_dirs: HashMap<&str, &CrateEntry> =
        crates.iter().map(|c| (c.path.as_str(), c)).collect();

    let mut folder_files: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for file in files {
        let dir = parent_rel(&file.path);
        folder_files.entry(dir).or_default().push(file.path.clone());
    }
    for krate in crates {
        folder_files.entry(krate.path.clone()).or_default();
    }

    // Ensure intermediate folders between a crate root and its nested file folders exist so
    // `submodules` forms an unbroken tree.
    let existing_folders: Vec<String> = folder_files.keys().cloned().collect();
    for folder in existing_folders {
        let mut current = folder;
        loop {
            let parent = parent_rel(&current);
            if parent.is_empty() || folder_files.contains_key(&parent) {
                break;
            }
            if owning_crate_name(&parent, crates).is_some() {
                folder_files.entry(parent.clone()).or_default();
                current = parent;
            } else {
                break;
            }
        }
    }

    let all_folders: BTreeSet<String> = folder_files.keys().cloned().collect();
    let mut modules = Vec::with_capacity(folder_files.len());

    for (folder, mut dir_files) in folder_files {
        dir_files.sort();
        let is_crate = crate_dirs.contains_key(folder.as_str());
        let owner = crates
            .iter()
            .filter(|c| {
                c.path.is_empty() || folder == c.path || folder.starts_with(&format!("{}/", c.path))
            })
            .max_by_key(|c| c.path.len());
        let crate_name = owner.map(|c| c.name.clone());
        let title = module_title(&folder, owner);

        let submodules: Vec<String> = all_folders
            .iter()
            .filter(|candidate| *candidate != &folder && parent_rel(candidate) == folder)
            .cloned()
            .collect();

        modules.push(ModuleEntry {
            path: folder,
            crate_name,
            is_crate,
            title,
            files: dir_files,
            submodules,
        });
    }

    modules
}

fn module_title(folder: &str, owner: Option<&CrateEntry>) -> String {
    let Some(krate) = owner else {
        if folder.is_empty() {
            return "root".to_owned();
        }
        return folder.split('/').collect::<Vec<_>>().join(" › ");
    };

    if folder == krate.path {
        return krate.name.clone();
    }

    let rel = if krate.path.is_empty() {
        folder
    } else {
        folder
            .strip_prefix(&format!("{}/", krate.path))
            .unwrap_or(folder)
    };
    let rel = rel.strip_prefix("src/").unwrap_or(rel);
    let mut parts = vec![krate.name.as_str()];
    parts.extend(rel.split('/').filter(|s| !s.is_empty()));
    parts.join(" › ")
}
