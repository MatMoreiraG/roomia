use super::*;
use crate::room_locator::{RoomLocation, journal::FileEdit};

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct Repair {
    records: Vec<String>,
    git_pins: Option<BTreeMap<String, String>>,
    // Version 2 stored a flat list of file edits.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    files: Vec<FileEdit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    steps: Option<Vec<Step>>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Step {
    File(FileEdit),
    Checkout(CheckoutRepair),
}

#[derive(Deserialize, Serialize)]
struct CheckoutRepair {
    id: String,
    checks: Vec<FileCheck>,
    edits: Vec<FileEdit>,
}

/// Metadata with the same verified contents on both sides of the rename.
#[derive(Deserialize, Serialize)]
struct FileCheck {
    path: PathBuf,
    digest: String,
}

impl FileCheck {
    fn new(path: PathBuf, bytes: &[u8]) -> Self {
        Self {
            path,
            digest: state::digest(bytes),
        }
    }

    fn verify(&self) -> Result<()> {
        ensure!(
            state::digest(&FileEdit::read(&self.path)?) == self.digest,
            "rename repair preimage changed at {}",
            self.path.display()
        );
        Ok(())
    }
}

impl Repair {
    pub(crate) fn count(&self) -> usize {
        self.records.len()
    }

    pub(crate) fn prepare(root: &Path, room_key: &str, location: &RoomLocation) -> Result<Self> {
        let directory = root.join("worktrees");
        let records = record_ids(&directory, room_key)?;
        let project = &location.recorded_workspace;
        let mut steps = Vec::new();
        let git = project.join(".git");
        match fs::symlink_metadata(&git) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                ensure!(
                    records.is_empty(),
                    "retained worktrees require the project's Git directory (jobs {})",
                    records.join(", ")
                );
                return Ok(Self {
                    steps: Some(steps),
                    ..Self::default()
                });
            }
            metadata => {
                let kind = metadata?.file_type();
                ensure!(
                    kind.is_dir() || kind.is_file(),
                    "unexpected project .git entry"
                );
                ensure_checkout_root(project)?;
                if kind.is_file() {
                    steps.push(Step::File(prepare_linked_project(location, &git)?));
                } else {
                    ensure!(
                        fs::symlink_metadata(git.join("worktrees"))
                            .is_err_and(|error| error.kind() == io::ErrorKind::NotFound),
                        "rename requires repair of linked Git worktrees"
                    );
                }
            }
        }
        let pins = git_pins(project, room_key)?;
        if records.is_empty() {
            return Ok(Self {
                records,
                git_pins: Some(pins),
                steps: Some(steps),
                ..Self::default()
            });
        }
        let directory = roomia_platform::fs::canonicalize(&directory)?;
        ensure!(
            !directory.starts_with(project) && !directory.starts_with(&location.workspace),
            "worktree state must be outside the workspace"
        );
        let (git_dir, objects) = shared_git(project)?;
        let scratch = tempfile::NamedTempFile::new()?;
        let mut rejected = 0;
        let mut first_error = None;
        for id in &records {
            let layout = Layout::for_key(room_key, id, project.clone(), &directory);
            match prepare_record(
                &layout,
                id,
                (&git_dir, &objects),
                &pins,
                location,
                scratch.path(),
            ) {
                Ok(repair) => steps.push(Step::Checkout(repair)),
                Err(error) => {
                    rejected += 1;
                    first_error.get_or_insert_with(|| format!("job {id}: {error:#}"));
                }
            }
        }
        if let Some(error) = first_error {
            anyhow::bail!(
                "cannot repair {rejected} of {} retained worktree records. First error: {error}",
                records.len()
            );
        }
        Ok(Self {
            records,
            git_pins: Some(pins),
            steps: Some(steps),
            ..Self::default()
        })
    }

    pub(crate) fn append_files(&mut self, files: Vec<FileEdit>) {
        self.steps
            .as_mut()
            .expect("new repair has an ordered list")
            .extend(files.into_iter().map(Step::File));
    }

    fn steps(&self) -> &[Step] {
        self.steps.as_deref().unwrap_or_default()
    }

    fn checkouts(&self) -> impl Iterator<Item = &CheckoutRepair> {
        self.steps().iter().filter_map(|step| match step {
            Step::Checkout(checkout) => Some(checkout),
            Step::File(_) => None,
        })
    }

    pub(crate) fn has_ordered_steps(&self) -> bool {
        self.steps.is_some()
            && self.files.is_empty()
            && self.checkouts().map(|step| &step.id).eq(&self.records)
    }

    pub(crate) fn edits(&self) -> impl Iterator<Item = &FileEdit> {
        self.files
            .iter()
            .chain(self.steps().iter().flat_map(|step| match step {
                Step::File(edit) => std::slice::from_ref(edit),
                Step::Checkout(checkout) => &checkout.edits,
            }))
    }

    pub(crate) fn verify_checks(&self) -> Result<()> {
        for checkout in self.checkouts() {
            for check in &checkout.checks {
                check
                    .verify()
                    .with_context(|| format!("rename job {}", checkout.id))?;
            }
        }
        Ok(())
    }

    pub(crate) fn verify_repaired(
        &self,
        root: &Path,
        room_key: &str,
        project: &Path,
    ) -> Result<()> {
        if self.records.is_empty() {
            return Ok(());
        }
        let directory = roomia_platform::fs::canonicalize(root.join("worktrees"))?;
        for id in &self.records {
            let layout = Layout::for_key(room_key, id, project.to_owned(), &directory);
            Worktree::load_at(&layout, id)
                .and_then(|worktree| worktree.verify_admin())
                .with_context(|| format!("verifying repaired worktree for job {id}"))?;
        }
        Ok(())
    }

    pub(crate) fn verify_inventory(&self, root: &Path, room_key: &str) -> Result<()> {
        ensure!(
            record_ids(&root.join("worktrees"), room_key)? == self.records,
            "retained worktree inventory changed after rename intent"
        );
        Ok(())
    }

    pub(crate) fn verify_pins(&self, project: &Path, room_key: &str) -> Result<()> {
        if let Some(expected) = &self.git_pins {
            let actual = git_pins(project, room_key)?;
            if let Some(name) = expected
                .keys()
                .chain(actual.keys())
                .find(|name| expected.get(*name) != actual.get(*name))
            {
                anyhow::bail!("Roomia worktree pin {name} changed after rename intent");
            }
        }
        Ok(())
    }
}

fn git_pins(project: &Path, room_key: &str) -> Result<BTreeMap<String, String>> {
    let prefix = format!("refs/roomia/worktrees/{room_key}-");
    git_text(
        project,
        &[
            "for-each-ref",
            "--format=%(refname) %(objectname) %(objecttype)",
            &format!("{prefix}*"),
        ],
    )?
    .lines()
    .map(|line| {
        let (name, object) = line
            .split_once(' ')
            .context("invalid Roomia worktree ref")?;
        ensure!(
            name.strip_prefix(&prefix).is_some_and(valid_id),
            "invalid Roomia worktree pin {name}"
        );
        let commit = object
            .strip_suffix(" commit")
            .filter(|commit| is_commit_id(commit))
            .with_context(|| format!("Roomia worktree pin {name} must point to a commit"))?;
        Ok((name.to_owned(), commit.to_owned()))
    })
    .collect()
}

pub(crate) fn record_ids(directory: &Path, room_key: &str) -> Result<Vec<String>> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let prefix = format!("{room_key}-");
    let mut ids = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        if name.as_encoded_bytes().starts_with(prefix.as_bytes()) {
            let id = name
                .to_str()
                .and_then(|name| name.strip_prefix(&prefix))
                .filter(|id| valid_id(id))
                .with_context(|| {
                    format!("invalid retained worktree name {}", entry.path().display())
                })?;
            ids.push(id.to_owned());
        }
    }
    ids.sort_unstable();
    Ok(ids)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn prepare_linked_project(location: &RoomLocation, gitfile: &Path) -> Result<FileEdit> {
    let project = &location.recorded_workspace;
    let admin = roomia_platform::fs::canonicalize(PathBuf::from(git_text(
        project,
        &["rev-parse", "--absolute-git-dir"],
    )?))?;
    let (common, _) = shared_git(project)?;
    ensure!(
        admin.parent() == Some(&common.join("worktrees"))
            && !admin.starts_with(project)
            && !admin.starts_with(&location.workspace),
        "unsupported linked project Git directory"
    );
    let back = admin.join("gitdir");
    let before = FileEdit::read(&back)?;
    let target = Path::new(std::str::from_utf8(&before)?.trim_end_matches('\n'));
    ensure!(
        roomia_platform::fs::canonicalize(admin.join(target))? == gitfile,
        "linked project Git back-pointer changed"
    );
    let new_gitfile = location.workspace.join(".git");
    let path = git_path_text(&new_gitfile)?;
    FileEdit::new(location, &back, &before, format!("{path}\n").into_bytes())
}

fn git_path_text(path: &Path) -> Result<&str> {
    let text = path.to_str().context("Git metadata path must be UTF-8")?;
    ensure!(!text.contains('\n'), "Git metadata path contains a newline");
    Ok(text)
}

fn prepare_record(
    layout: &Layout,
    id: &str,
    (git_dir, objects): (&Path, &Path),
    pins: &BTreeMap<String, String>,
    location: &RoomLocation,
    scratch: &Path,
) -> Result<CheckoutRepair> {
    let path = layout.job_dir().join(RECORD);
    let before = FileEdit::read(&path)?;
    let record: Record<Worktree> = serde_json::from_slice(&before)?;
    ensure!(
        record.version == RECORD_VERSION,
        "unsupported worktree record version"
    );
    let worktree = record.worktree;
    worktree.verify_layout(layout, id)?;
    ensure!(
        worktree.shared_git_dir == git_dir && worktree.shared_objects == objects,
        "the project's Git directory moved since the job started"
    );
    ensure!(
        pins.get(&worktree.base_ref) == Some(&worktree.base),
        "the project no longer pins the job's starting commit"
    );
    for dir in [&worktree.path, &worktree.git_dir] {
        ensure!(
            roomia_platform::fs::canonicalize(dir)? == *dir,
            "unexpected checkout or Git admin directory"
        );
    }
    let mut checks = Vec::new();
    for file in [
        worktree.path.join(".git"),
        worktree.git_dir.join("gitdir"),
        worktree.git_dir.join("commondir"),
        worktree.git_dir.join("HEAD"),
    ] {
        let bytes = FileEdit::read(&file)?;
        checks.push(FileCheck::new(file, &bytes));
    }
    // The private mirror still records the branch that was checked out when the job began.
    // The project can be on a different branch by the time the job is retained.
    let target_head = worktree.common_git_dir.join("HEAD");
    let target = FileEdit::read(&target_head)?;
    ensure!(
        target == format!("ref: {}\n", worktree.target).into_bytes(),
        "the job's target branch disagrees with the private mirror"
    );
    checks.push(FileCheck::new(target_head, &target));
    worktree.verify_admin()?;
    let alternates = layout.common_git_dir.join("objects/info/alternates");
    let old_alternates = FileEdit::read(&alternates)?;
    let old_objects = std::str::from_utf8(&old_alternates)?
        .strip_suffix('\n')
        .context("invalid Git object alternates")?;
    ensure!(
        old_alternates == worktree.alternates
            && Path::new(old_objects).is_absolute()
            && !old_objects.contains('\n')
            && roomia_platform::fs::canonicalize(Path::new(old_objects))? == objects,
        "the job changed its Git object alternates"
    );
    let new_git_dir = location.remap_path(git_dir);
    let new_objects = location.remap_path(objects);
    let mut edits = Vec::new();
    // Use the canonical object path even when the clone recorded a symlink spelling.
    let new_alternates = format!("{}\n", git_path_text(&new_objects)?).into_bytes();
    if new_alternates != old_alternates {
        edits.push(FileEdit::new(
            location,
            &alternates,
            &old_alternates,
            new_alternates.clone(),
        )?);
    } else {
        checks.push(FileCheck::new(alternates, &old_alternates));
    }

    let config = layout.common_git_dir.join("config");
    let old_config = FileEdit::read(&config)?;
    let old_include = git_dir.join("config");
    let new_include = new_git_dir.join("config");
    fs::write(scratch, &old_config)?;
    let git_config = || {
        let mut command = git_command(&layout.project);
        command
            .args(["config", "--no-includes", "--file"])
            .arg(scratch);
        command
    };
    let includes = git_config()
        .args(["-z", "--get-all", "include.path"])
        .output()?;
    ensure!(
        includes.status.success()
            && includes
                .stdout
                .split(|byte| *byte == 0)
                .filter(|value| {
                    *value == &*roomia_platform::fs::os_str_to_bytes(old_include.as_os_str())
                })
                .count()
                == 1,
        "the job's Git config lost its project include or has multiple copies"
    );
    if old_include != new_include {
        let status = git_config()
            .args(["--fixed-value", "--replace-all", "include.path"])
            .arg(new_include)
            .arg(old_include)
            .status()?;
        ensure!(
            status.success(),
            "could not prepare the Git config include update"
        );
        edits.push(FileEdit::new(
            location,
            &config,
            &old_config,
            fs::read(scratch)?,
        )?);
    } else {
        checks.push(FileCheck::new(config, &old_config));
    }
    worktree.verified_head()?;

    let mut desired: serde_json::Value = serde_json::from_slice(&before)?;
    desired["project"] = serde_json::to_value(&location.workspace)?;
    desired["shared_git_dir"] = serde_json::to_value(new_git_dir)?;
    desired["shared_objects"] = serde_json::to_value(new_objects)?;
    desired["alternates"] = serde_json::to_value(new_alternates)?;
    edits.push(FileEdit::new(
        location,
        &path,
        &before,
        serde_json::to_vec_pretty(&desired)?,
    )?);
    Ok(CheckoutRepair {
        id: id.to_owned(),
        checks,
        edits,
    })
}
