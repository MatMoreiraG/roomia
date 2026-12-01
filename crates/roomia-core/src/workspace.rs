use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions, TryLockError},
    io,
    path::{Path, PathBuf},
    process, thread,
    time::Duration,
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::{
    jobs,
    room::{Room, atomic_write, warn_corrupt},
    state::{self, UnlockOnDrop},
    workspace_diff::{self, Paths, WorkspaceDiff},
};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Access {
    Shared,
    Exclusive,
}

pub(crate) fn acquire(file: &File, access: Access) -> Result<()> {
    if !jobs::cancellable() {
        match access {
            Access::Exclusive => file.lock()?,
            Access::Shared => file.lock_shared()?,
        }
        return Ok(());
    }
    loop {
        jobs::check_cancelled()?;
        let attempt = match access {
            Access::Exclusive => file.try_lock(),
            Access::Shared => file.try_lock_shared(),
        };
        match attempt {
            Ok(()) => return jobs::check_cancelled(),
            Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(20)),
            Err(error) => return Err(error.into()),
        }
    }
}

fn open_lock(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

pub(crate) struct Workspace {
    root: PathBuf,
    state: PathBuf,
    access: Access,
    _lock: UnlockOnDrop,
}

impl Workspace {
    pub(crate) fn lock(room: &Room, access: Access) -> Result<Self> {
        let root = room
            .workspace()
            .canonicalize()
            .context("could not resolve workspace")?;
        let directory = state::directory("workspaces")?;
        anyhow::ensure!(
            !directory.starts_with(room.path()),
            "workspace locks must be outside the room"
        );
        let state = directory.join(state::path_digest(&root));
        let file = open_lock(&state.with_extension("lock"))?;
        acquire(&file, access)?;
        Ok(Self {
            root,
            state,
            access,
            _lock: UnlockOnDrop(file),
        })
    }

    pub(crate) fn start(&self, room: &Room, id: &str) -> Result<Call<'_>> {
        let key = format!("{}:{id}", state::path_digest(room.path()));
        let before = if self.access == Access::Shared {
            self.update(true, |ledger, snapshot| {
                let peers = ledger
                    .calls
                    .iter_mut()
                    .filter(|call| !call.finished)
                    .map(|call| {
                        call.peers.insert(key.clone());
                        call.key.clone()
                    })
                    .collect();
                ledger.calls.push(Participant {
                    key: key.clone(),
                    id: id.into(),
                    pid: process::id(),
                    birth: jobs::process_birth(process::id()),
                    finished: false,
                    peers,
                    own: Paths::new(),
                    observed: Paths::new(),
                });
                ledger.snapshot = snapshot.clone();
                Ok(snapshot)
            })?
        } else {
            self.capture()
        };
        Ok(Call {
            workspace: self,
            key,
            before,
        })
    }

    fn capture(&self) -> Option<WorkspaceDiff> {
        let directory = self.state.parent().expect("workspace state directory");
        WorkspaceDiff::capture(&self.root, directory.strip_prefix(&self.root).ok()).ok()
    }

    fn update<T>(
        &self,
        cancellable: bool,
        apply: impl FnOnce(&mut Ledger, Option<WorkspaceDiff>) -> Result<T>,
    ) -> Result<T> {
        let file = open_lock(&self.state.with_extension("tracking.lock"))?;
        if cancellable {
            acquire(&file, Access::Exclusive)?;
        } else {
            file.lock()?;
        }
        let _guard = UnlockOnDrop(file);
        let path = self.state.with_extension("json");
        let mut ledger: Ledger = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|_| {
                warn_corrupt(&path, None, "invalid workspace tracking record");
                Ledger::default()
            }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ledger::default(),
            Err(error) => return Err(error.into()),
        };
        let snapshot = self.capture();
        if let Some(paths) = ledger
            .snapshot
            .as_ref()
            .zip(snapshot.as_ref())
            .and_then(|(before, after)| before.changes(after, &self.root))
        {
            let active = ledger.calls.iter().filter(|call| !call.finished).count();
            for call in ledger.calls.iter_mut().filter(|call| !call.finished) {
                call.observed.extend(paths.iter().cloned());
                if active == 1 {
                    call.own.extend(paths.iter().cloned());
                }
            }
        }
        for call in &mut ledger.calls {
            if !call.finished && call.birth != jobs::process_birth(call.pid) {
                call.finished = true;
            }
        }
        let result = apply(&mut ledger, snapshot)?;
        let retained = ledger
            .calls
            .iter()
            .filter(|call| !call.finished)
            .flat_map(|call| call.peers.iter().chain(std::iter::once(&call.key)))
            .cloned()
            .collect::<BTreeSet<_>>();
        ledger.calls.retain(|call| retained.contains(&call.key));
        if ledger.calls.is_empty() {
            ledger.snapshot = None;
        }
        atomic_write(&path, &serde_json::to_vec(&ledger)?)?;
        Ok(result)
    }
}

#[derive(Default, Deserialize, Serialize)]
struct Ledger {
    snapshot: Option<WorkspaceDiff>,
    calls: Vec<Participant>,
}

#[derive(Deserialize, Serialize)]
struct Participant {
    key: String,
    id: String,
    pid: u32,
    birth: Option<u64>,
    finished: bool,
    peers: BTreeSet<String>,
    own: Paths,
    observed: Paths,
}

pub(crate) struct Call<'a> {
    workspace: &'a Workspace,
    key: String,
    before: Option<WorkspaceDiff>,
}

pub(crate) struct Report {
    pub unchanged: bool,
    pub changes: Option<String>,
    pub warning: Option<String>,
    pub paths: Option<Paths>,
}

impl Call<'_> {
    pub(crate) fn finish(self) -> Result<Report> {
        let changes = |after: Option<&WorkspaceDiff>| {
            self.before
                .as_ref()
                .zip(after)
                .and_then(|(before, after)| before.changes(after, &self.workspace.root))
        };
        if self.workspace.access == Access::Exclusive {
            let paths = changes(self.workspace.capture().as_ref());
            return Ok(Report {
                unchanged: paths.as_ref().is_some_and(Paths::is_empty),
                changes: paths
                    .as_ref()
                    .filter(|paths| !paths.is_empty())
                    .map(workspace_diff::display),
                warning: None,
                paths,
            });
        }
        self.workspace.update(false, |ledger, snapshot| {
            let paths = changes(snapshot.as_ref());
            let unchanged = paths.as_ref().is_some_and(Paths::is_empty);
            ledger.snapshot = snapshot;
            let index = ledger
                .calls
                .iter()
                .position(|call| call.key == self.key)
                .context("workspace call tracking record is missing")?;
            ledger.calls[index].finished = true;
            let current = &ledger.calls[index];
            let mut warnings = Vec::new();
            for peer in ledger
                .calls
                .iter()
                .filter(|peer| current.peers.contains(&peer.key))
            {
                let common = current
                    .observed
                    .intersection(&peer.observed)
                    .cloned()
                    .collect::<Paths>();
                if !common.is_empty() {
                    let paths = workspace_diff::display(&common).replace('\n', ", ");
                    warnings.push(format!(
                        "Workspace overlap with job {}. Possibly changed by both: {paths}",
                        peer.id
                    ));
                }
            }
            Ok(Report {
                unchanged: unchanged && current.observed.is_empty(),
                changes: (!current.own.is_empty()).then(|| workspace_diff::display(&current.own)),
                warning: (!warnings.is_empty()).then(|| warnings.join("\n")),
                paths,
            })
        })
    }
}
