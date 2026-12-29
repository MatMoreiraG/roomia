use super::*;

/// The descriptor a linked target was checked with, kept open so the sandbox binds that very
/// file (see [`super::links::Linked`]).
pub(in crate::platform) type PinnedFile = Arc<std::os::fd::OwnedFd>;

pub(in crate::platform) fn follow_link(
    path: &Path,
    kind: super::links::Kind,
) -> Result<Option<super::links::Linked>> {
    use std::{collections::VecDeque, ffi::OsString, fs, io, os::unix::fs::MetadataExt};

    use super::links::Kind;

    use nix::{
        fcntl::{OFlag, open},
        sys::stat::Mode,
    };

    let parts = |path: &Path| -> Vec<OsString> {
        path.components()
            .map(|part| part.as_os_str().to_owned())
            .collect()
    };
    // SAFETY: it only reads the process's own id.
    let user = unsafe { libc::geteuid() };
    let mut rest: VecDeque<_> = parts(path).into();
    let mut real = PathBuf::new();
    let mut links: Vec<(PathBuf, PathBuf)> = Vec::new();
    // How many parts follow the text of the outermost link still being followed.
    let mut after_link = None;
    while let Some(part) = rest.pop_front() {
        if after_link.is_some_and(|after| rest.len() < after) {
            after_link = None;
        }
        if part == "." {
            continue;
        }
        if part == ".." {
            real.pop();
            continue;
        }
        // `/` replaces what came before.
        let next = real.join(&part);
        let metadata = match fs::symlink_metadata(&next) {
            Ok(metadata) => metadata,
            Err(_) if links.is_empty() => return Ok(None),
            Err(error) if error.kind() == io::ErrorKind::NotFound && after_link.is_none() => {
                return Ok(None);
            }
            Err(error) => {
                let why = format!(" that leads to {}: {error}", next.display());
                return Err(super::links::refusal(path, kind, &why));
            }
        };
        if !metadata.is_symlink() {
            real = next;
            continue;
        }
        if links.len() >= 40 {
            return Err(super::links::refusal(
                path,
                kind,
                " that leads through too many links",
            ));
        }
        // A system's own links, such as /home on some distributions, belong to root.
        if metadata.uid() != user && metadata.uid() != 0 {
            let why = format!(" through {}, which another user owns", next.display());
            return Err(super::links::refusal(path, kind, &why));
        }
        let written = fs::read_link(&next)?;
        after_link.get_or_insert(rest.len());
        for part in parts(&written).into_iter().rev() {
            rest.push_front(part);
        }
        links.push((next, written));
    }
    if links.is_empty() {
        return Ok(None);
    }
    let target = real;
    let file = open(
        &target,
        OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .with_context(|| format!("could not open {}", target.display()))?;
    let file = fs::File::from(file);
    let metadata = file.metadata()?;
    let refused = |problem: &str| {
        let why = format!(" to {}, which {problem}", target.display());
        Err(super::links::refusal(path, kind, &why))
    };
    if metadata.uid() != user {
        return refused("another user owns");
    }
    match kind {
        Kind::File if !metadata.is_file() => return refused("is not a regular file"),
        // Another name of the file could be one the agent writes.
        Kind::File if metadata.nlink() != 1 => return refused("has other hard links"),
        Kind::Folder if !metadata.is_dir() => return refused("is not a folder"),
        _ => {}
    }
    Ok(Some(super::links::Linked {
        path: path.to_owned(),
        target,
        kind,
        links,
        file: Arc::new(file.into()),
    }))
}

/// What a command needs to run in mounts of its own where every link is mounted on itself, so
/// nothing run in them can remove, rename or repoint it, and every folder on the way to a link
/// or a target is a mount point, which can't be renamed either. Bubblewrap, run there, copies
/// these mounts and can't undo them.
#[derive(Default)]
pub(super) struct Pins {
    plan: Option<Arc<Plan>>,
    /// The targets' descriptors, for [`bind`].
    files: Vec<PinnedFile>,
}

/// [`Pins`] as the system calls take it, made before the fork.
struct Plan {
    /// Sorted, so each folder comes after the ones it is in.
    folders: Vec<std::ffi::CString>,
    /// Each link and what it said when checked.
    links: Vec<(std::ffi::CString, Vec<u8>)>,
    /// Each target and the device and inode it had when checked.
    targets: Vec<(std::ffi::CString, (u64, u64))>,
    uid_map: Vec<u8>,
    gid_map: Vec<u8>,
}

impl Pins {
    pub(super) fn new(linked: &[super::links::Linked]) -> Result<Self> {
        use std::{
            collections::{BTreeMap, BTreeSet},
            ffi::{CString, NulError},
            os::unix::{ffi::OsStrExt, fs::MetadataExt},
        };

        use nix::unistd::{AccessFlags, access};

        if linked.is_empty() {
            return Ok(Self::default());
        }
        // SAFETY: they only read the process's own ids.
        let (user, group) = unsafe { (libc::geteuid(), libc::getegid()) };
        // Whether the user, and so the agent, can rename what is in `folder`.
        let replaceable = |folder: &Path| {
            std::fs::metadata(folder).is_ok_and(|metadata| metadata.uid() == user)
                || access(folder, AccessFlags::W_OK).is_ok()
        };
        let text = |path: &Path| CString::new(path.as_os_str().as_bytes());
        let mut folders = BTreeSet::new();
        let mut links = BTreeMap::new();
        let mut targets = BTreeMap::new();
        let mut files = Vec::new();
        for found in linked {
            let ends = found.links.iter().map(|(link, _)| link);
            for end in ends.chain([&found.target]) {
                folders.extend(
                    end.ancestors()
                        .skip(1)
                        .filter(|folder| folder.parent().is_some_and(replaceable)),
                );
            }
            for (link, written) in &found.links {
                if link.parent().is_some_and(replaceable) {
                    links.insert(link, written);
                }
            }
            let metadata = std::fs::File::from(found.file.try_clone()?).metadata()?;
            targets.insert(&found.target, (metadata.dev(), metadata.ino()));
            files.push(Arc::clone(&found.file));
        }
        let plan = Plan {
            folders: folders.into_iter().map(text).collect::<Result<_, _>>()?,
            links: links
                .into_iter()
                .map(|(link, written)| Ok((text(link)?, written.as_os_str().as_bytes().to_vec())))
                .collect::<Result<_, NulError>>()?,
            targets: targets
                .into_iter()
                .map(|(target, id)| Ok((text(target)?, id)))
                .collect::<Result<_, NulError>>()?,
            uid_map: format!("{user} {user} 1").into_bytes(),
            gid_map: format!("{group} {group} 1").into_bytes(),
        };
        Ok(Self {
            plan: Some(Arc::new(plan)),
            files,
        })
    }

    /// `cmd` then fails to start when a link or a target changed since it was checked.
    pub(super) fn attach(&self, cmd: &mut std::process::Command) {
        use std::os::unix::process::CommandExt;

        let Some(plan) = self.plan.clone() else {
            return;
        };
        for file in &self.files {
            super::keyring::keep_in_child(cmd, Arc::clone(file));
        }
        // SAFETY: only system calls run after fork, on memory made before it; no allocation.
        unsafe {
            cmd.pre_exec(move || plan.mount());
        }
    }
}

impl Plan {
    /// Runs between fork and exec.
    fn mount(&self) -> std::io::Result<()> {
        use std::{ffi::CStr, io};

        const OPEN_TREE_CLONE: libc::c_uint = 1;
        const MOVE_MOUNT_F_EMPTY_PATH: libc::c_uint = 4;
        /// `MOUNT_ATTR_RDONLY`, `NOSUID` and `NODEV`: what bubblewrap would otherwise remount
        /// the link with, which it can't, since `mount` follows links.
        const ATTRIBUTES: u64 = 1 | 2 | 4;

        fn check(result: libc::c_long) -> io::Result<libc::c_long> {
            if result < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(result)
        }

        fn put(file: &CStr, bytes: &[u8]) -> io::Result<()> {
            // SAFETY: `file` is NUL terminated and `bytes` is valid for its length.
            unsafe {
                let fd = libc::open(file.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
                check(fd.into())?;
                let written = check(libc::write(fd, bytes.as_ptr().cast(), bytes.len()) as _);
                libc::close(fd);
                written.map(drop)
            }
        }

        let changed = || io::Error::from_raw_os_error(libc::ESTALE);
        // SAFETY: every path is NUL terminated and every buffer is passed with its length.
        unsafe {
            check(libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS).into())?;
            put(c"/proc/self/setgroups", b"deny")?;
            put(c"/proc/self/uid_map", &self.uid_map)?;
            put(c"/proc/self/gid_map", &self.gid_map)?;
            for folder in &self.folders {
                check(
                    libc::mount(
                        folder.as_ptr(),
                        folder.as_ptr(),
                        std::ptr::null(),
                        libc::MS_BIND | libc::MS_REC,
                        std::ptr::null(),
                    )
                    .into(),
                )?;
            }
            for (link, written) in &self.links {
                let fd = check(libc::syscall(
                    libc::SYS_open_tree,
                    libc::AT_FDCWD,
                    link.as_ptr(),
                    OPEN_TREE_CLONE
                        | libc::O_CLOEXEC as libc::c_uint
                        | libc::AT_SYMLINK_NOFOLLOW as libc::c_uint,
                ))? as libc::c_int;
                let mut said = [0u8; libc::PATH_MAX as usize];
                let length =
                    libc::readlinkat(fd, c"".as_ptr(), said.as_mut_ptr().cast(), said.len());
                if usize::try_from(length)
                    .ok()
                    .and_then(|length| said.get(..length))
                    != Some(written.as_slice())
                {
                    return Err(changed());
                }
                // `struct mount_attr`: set, clear, propagation and user namespace.
                let attributes: [u64; 4] = [ATTRIBUTES, 0, 0, 0];
                check(libc::syscall(
                    libc::SYS_mount_setattr,
                    fd,
                    c"".as_ptr(),
                    libc::AT_EMPTY_PATH,
                    attributes.as_ptr(),
                    size_of_val(&attributes),
                ))?;
                check(libc::syscall(
                    libc::SYS_move_mount,
                    fd,
                    c"".as_ptr(),
                    libc::AT_FDCWD,
                    link.as_ptr(),
                    MOVE_MOUNT_F_EMPTY_PATH,
                ))?;
                libc::close(fd);
            }
            for (target, (device, inode)) in &self.targets {
                let mut now: libc::stat = std::mem::zeroed();
                check(libc::lstat(target.as_ptr(), &mut now).into())?;
                if (now.st_dev as u64, now.st_ino as u64) != (*device, *inode) {
                    return Err(changed());
                }
            }
        }
        Ok(())
    }
}

/// The options that bind each target of `linked` read-only, by the descriptor it was checked
/// with ([`Pins`] keeps them open in the child).
pub(super) fn bind(linked: &[super::links::Linked], cmd: &mut Command) {
    use std::os::fd::AsRawFd;

    for found in linked {
        cmd.arg("--ro-bind-fd")
            .arg(found.file.as_raw_fd().to_string())
            .arg(&found.target);
    }
}

/// Run a command with `linked` pinned, to learn whether this system allows it.
pub(in crate::platform) fn probe(linked: &[super::links::Linked]) -> Result<()> {
    let Some(first) = linked.first() else {
        return Ok(());
    };
    let why = |problem: String| super::links::refusal(&first.path, first.kind, &problem);
    if find_bwrap().is_none() {
        return Err(why(" and there is no bubblewrap to protect it".into()));
    }
    let mut cmd = std::process::Command::new("/bin/true");
    Pins::new(linked)?.attach(&mut cmd);
    match cmd.status() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(why(format!(" that could not be protected ({status})"))),
        Err(error) => Err(why(format!(
            " that could not be protected (unprivileged user namespaces and Linux 5.12 are \
             needed: {error})"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether this host can start the user-namespace mounts the link pins need. Some hosts
    /// (CI runners, restricted kernels) refuse them.
    fn userns_works() -> bool {
        use std::os::unix::process::CommandExt;

        let mut probe = Command::new("/bin/true");
        // SAFETY: only unshare runs after fork.
        unsafe {
            probe.pre_exec(|| match libc::unshare(libc::CLONE_NEWUSER) {
                0 => Ok(()),
                _ => Err(io::Error::last_os_error()),
            });
        }
        probe.status().is_ok_and(|status| status.success())
    }

    /// A link in a folder the agent writes stays as the user made it, and so does what it leads
    /// to, also where a native provider has the whole root writable.
    #[test]
    fn a_linked_configuration_and_its_link_cannot_be_changed() -> Result<()> {
        use std::os::unix::fs::symlink;

        use crate::{roles::Policy, room::Room, route::Settings};

        if find_bwrap().is_none() || !userns_works() {
            eprintln!("skipping: bubblewrap can't start here");
            return Ok(());
        }
        let home = crate::sandbox_fixture_dir()?;
        let base = roomia_platform::fs::canonicalize(home.path())?;
        let (account, dots) = (base.join(".codex"), base.join("dotfiles"));
        let workspace = base.join("project");
        fs::create_dir_all(&account)?;
        fs::create_dir_all(&workspace)?;
        fs::create_dir_all(dots.join("skills"))?;
        // Shared with another CLI, whose folder the sandbox hides.
        fs::create_dir(base.join(".claude"))?;
        fs::write(base.join(".claude/CLAUDE.md"), "real")?;
        fs::write(dots.join("hooks.json"), "{}")?;
        symlink("dotfiles", base.join("shared"))?;
        symlink("../.claude/CLAUDE.md", account.join("AGENTS.md"))?;
        symlink(dots.join("skills"), account.join("skills"))?;
        symlink(base.join("shared/hooks.json"), account.join("hooks.json"))?;
        let room = Room::init_with_workspace(workspace.join(".roomia"), Some(&workspace))?;
        let routing = room.path().join("routing.toml");
        let settings = Settings::load(room.path())?;
        let policy = Policy::load(&room)?;
        let senior = settings.resolve_adapter_role(
            &room,
            &policy,
            "codex",
            "codex",
            Some("senior"),
            true,
        )?;
        let script = "cd \"$1\"; test \"$(cat AGENTS.md)\" = real || exit 9\n\
             for c in 'rm -f AGENTS.md' 'mv AGENTS.md moved' 'rm -f skills' 'mv hooks.json moved' \
             'echo x >> AGENTS.md' 'touch skills/new' 'rm -f ../shared' 'mv ../.claude ../gone' \
             'mv ../dotfiles ../elsewhere' 'mv ../.codex ../other'; do\n\
             if (eval \"$c\") 2>/dev/null; then echo \"$c\"; fi\ndone\n\
             echo session > session";
        for role in [None, Some(&senior)] {
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", script, "sh"]).arg(&account);
            let wrap = prepare_sandbox(
                room.path(),
                &workspace,
                SandboxPolicy {
                    routing: &routing,
                    role,
                    hooks: None,
                    native: true,
                    keyring: false,
                    cli: Some("codex"),
                },
                HomeMounts {
                    home: &base,
                    mode: SandboxHome::HideSecrets,
                    hide: &[],
                },
                &cmd,
                || Ok(vec![account.clone()]),
            )?;
            let output = wrap(cmd).output()?;
            assert!(
                output.status.success(),
                "{:?} {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(String::from_utf8_lossy(&output.stdout), "");
            assert_eq!(fs::read_to_string(account.join("AGENTS.md"))?, "real");
            assert_eq!(fs::read_to_string(account.join("session"))?, "session\n");
            assert_eq!(fs::read_link(base.join("shared"))?, Path::new("dotfiles"));
            fs::remove_file(account.join("session"))?;
        }
        Ok(())
    }

    #[test]
    fn the_preflight_reports_accepted_and_refused_links() -> Result<()> {
        use std::os::unix::fs::symlink;

        use crate::{adapter::Config, room::Room};

        if find_bwrap().is_none() || !userns_works() {
            eprintln!("skipping: bubblewrap can't start here");
            return Ok(());
        }
        let fixture = crate::sandbox_fixture_dir()?;
        let base = roomia_platform::fs::canonicalize(fixture.path())?;
        let (account, workspace) = (base.join(".codex"), base.join("project"));
        fs::create_dir(&account)?;
        fs::create_dir(&workspace)?;
        let room = Room::init_with_workspace(workspace.join(".roomia"), Some(&workspace))?;
        let config = Config {
            home: base.clone(),
            config_dir: Some(account.clone()),
            ..Config::default()
        };
        let check = || super::super::links::inspect(&room, "codex", &config, None);
        assert!(check()?.is_empty());
        let target = base.join("AGENTS.md");
        fs::write(&target, "")?;
        let link = account.join("AGENTS.md");
        symlink(&target, &link)?;
        assert_eq!(
            check()?,
            [format!(
                "{} -> {} (read-only for the agent)",
                link.display(),
                target.display()
            )]
        );
        fs::write(workspace.join("AGENTS.md"), "")?;
        fs::remove_file(&link)?;
        symlink(workspace.join("AGENTS.md"), &link)?;
        let error = check().expect_err("into the workspace");
        assert!(
            error.to_string().contains("is a symbolic link"),
            "{error:#}"
        );
        // Only reads: nothing was made in the account.
        assert_eq!(fs::read_dir(&account)?.count(), 1);
        Ok(())
    }

    #[test]
    fn a_link_into_the_workspace_or_to_a_secret_refuses_the_sandbox() -> Result<()> {
        let home = crate::sandbox_fixture_dir()?;
        let base = roomia_platform::fs::canonicalize(home.path())?;
        let account = base.join(".codex");
        let workspace = base.join("project");
        let room = workspace.join(".roomia");
        for dir in [&account, &room, &base.join(".ssh")] {
            fs::create_dir_all(dir)?;
        }
        let routing = room.join("routing.toml");
        fs::write(&routing, "")?;
        fs::write(workspace.join("AGENTS.md"), "")?;
        fs::write(base.join(".ssh/key"), "")?;
        for (name, target) in [
            ("AGENTS.md", workspace.join("AGENTS.md")),
            ("config.toml", base.join(".ssh/key")),
        ] {
            let link = account.join(name);
            let _ = fs::remove_file(&link);
            std::os::unix::fs::symlink(&target, &link)?;
            let cmd = Command::new("true");
            let result = prepare_sandbox(
                &room,
                &workspace,
                SandboxPolicy {
                    routing: &routing,
                    role: None,
                    hooks: None,
                    native: false,
                    keyring: false,
                    cli: Some("codex"),
                },
                HomeMounts {
                    home: &base,
                    mode: SandboxHome::HideSecrets,
                    hide: &[],
                },
                &cmd,
                || Ok(vec![account.clone()]),
            );
            let error = result.err().expect("the link is refused");
            assert!(error.is::<super::super::Refused>(), "{error:#}");
            assert!(
                error.to_string().contains("is a symbolic link"),
                "{error:#}"
            );
            fs::remove_file(&link)?;
            fs::write(&link, "")?;
        }
        Ok(())
    }

    #[test]
    fn a_link_or_target_changed_after_the_check_does_not_start() -> Result<()> {
        use std::os::unix::fs::symlink;

        use super::super::links::{Kind, follow};

        if !userns_works() {
            eprintln!("skipping: user namespaces can't start here");
            return Ok(());
        }
        let fixture = crate::sandbox_fixture_dir()?;
        let base = roomia_platform::fs::canonicalize(fixture.path())?;
        let (link, target, other) = (base.join("link"), base.join("target"), base.join("other"));
        fs::write(&target, "")?;
        fs::write(&other, "")?;
        symlink(&target, &link)?;
        let linked = follow(&link, Kind::File)?.context("a link")?;
        let run = || {
            let mut cmd = Command::new("/bin/true");
            Pins::new(std::slice::from_ref(&linked))?.attach(&mut cmd);
            anyhow::Ok(cmd.status())
        };
        assert!(run()??.success());
        fs::remove_file(&link)?;
        symlink(&other, &link)?;
        assert!(run()?.is_err(), "repointed link");
        fs::remove_file(&link)?;
        symlink(&target, &link)?;
        fs::rename(&other, &target)?;
        assert!(run()?.is_err(), "replaced target");
        Ok(())
    }
}
