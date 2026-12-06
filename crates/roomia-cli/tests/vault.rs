use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use anyhow::{Result, ensure};

/// A git project with `src/lib.rs` and a room at `.roomia`, under /var/tmp.
struct Project {
    dir: tempfile::TempDir,
    head: String,
}

impl Project {
    fn new() -> Result<Self> {
        let base = Path::new("/var/tmp");
        let dir = tempfile::Builder::new()
            .prefix("roomia-vault-cli-")
            .tempdir_in(if base.is_dir() {
                base.to_owned()
            } else {
                std::env::temp_dir()
            })?;
        let project = Self {
            dir,
            head: String::new(),
        };
        let path = project.path();
        fs::create_dir_all(path.join("src"))?;
        fs::create_dir_all(path.join(".roomia"))?;
        fs::write(path.join(".gitignore"), ".roomia/\n")?;
        fs::write(path.join("src/lib.rs"), "fn alpha() {\n    let a = 1;\n}\n")?;
        fs::write(path.join(".roomia/sessions.json"), "{}")?;
        fs::write(
            path.join(".roomia/room.toml"),
            format!("workspace = {:?}\n", path.display().to_string()),
        )?;
        project.git(&["init", "--quiet", "--initial-branch=main"])?;
        project.git(&["add", "--all"])?;
        project.git(&["commit", "--quiet", "-m", "Start"])?;
        let head = project.git(&["rev-parse", "HEAD"])?;
        Ok(Self { head, ..project })
    }

    fn path(&self) -> PathBuf {
        self.dir.path().canonicalize().expect("canonical folder")
    }

    fn git(&self, args: &[&str]) -> Result<String> {
        let out = Command::new("git")
            .current_dir(self.path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
            ])
            .args(args)
            .output()?;
        ensure!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(String::from_utf8(out.stdout)?.trim().to_owned())
    }

    /// Runs `roomia --room ROOM ARGS` from `cwd` inside the project, with its own home.
    fn roomia(&self, cwd: &str, args: &[&str]) -> Result<Output> {
        let path = self.path();
        let home = path.join(".roomia/home");
        fs::create_dir_all(&home)?;
        Ok(Command::new(env!("CARGO_BIN_EXE_roomia"))
            .current_dir(path.join(cwd))
            .env("HOME", &home)
            .env("XDG_STATE_HOME", home.join("state"))
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("XDG_CACHE_HOME", home.join("cache"))
            .arg("--room")
            .arg(path.join(".roomia"))
            .args(args)
            .output()?)
    }

    fn stdout(&self, cwd: &str, args: &[&str]) -> Result<String> {
        let out = self.roomia(cwd, args)?;
        ensure!(
            out.status.success(),
            "roomia {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(String::from_utf8(out.stdout)?)
    }

    fn note(&self, name: &str, kind: &str, summary: &str, paths: &str) -> Result<()> {
        fs::write(
            self.path().join(".roomia/vault/knowledge").join(name),
            format!(
                "---\ntype: {kind}\nsummary: {summary}\npaths: [{paths}]\nstatus: active\n\
                 writer: codex\nchecked: {}\n---\n",
                self.head
            ),
        )?;
        Ok(())
    }
}

#[test]
fn vault_notes_lists_ranked_notes_with_their_flags() -> Result<()> {
    let project = Project::new()?;
    assert!(
        project
            .stdout(".", &["vault", "notes", "src/lib.rs"])?
            .contains("no vault yet")
    );
    project.stdout(".", &["vault", "init"])?;
    assert!(project.path().join(".roomia/vault/.git").is_dir());

    project.note("layout.md", "how", "The src folder layout", "src/")?;
    project.note(
        "alpha.md",
        "trap",
        "Alpha must stay 1",
        "src/lib.rs#fn alpha",
    )?;
    let listed = project.stdout(".", &["vault", "notes", "src/lib.rs"])?;
    let lines: Vec<&str> = listed.lines().skip(1).collect();
    assert_eq!(
        lines,
        [
            "- trap knowledge/alpha.md: Alpha must stay 1",
            "- how knowledge/layout.md: The src folder layout",
        ],
        "{listed}"
    );

    // A relative path is read from the current folder inside the workspace.
    fs::write(
        project.path().join("src/lib.rs"),
        "fn alpha() {\n    let a = 2;\n}\n",
    )?;
    let listed = project.stdout("src", &["vault", "notes", "lib.rs"])?;
    assert!(
        listed.contains("- trap knowledge/alpha.md: Alpha must stay 1 [maybe outdated]\n"),
        "{listed}"
    );
    assert!(
        listed.contains("- how knowledge/layout.md: The src folder layout\n"),
        "{listed}"
    );

    assert_eq!(
        project.stdout("src", &["vault", "notes", "../app"])?,
        "No active notes for app.\n"
    );
    let outside = project.roomia(".", &["vault", "notes", "/etc"])?;
    assert!(!outside.status.success());
    assert!(String::from_utf8_lossy(&outside.stderr).contains("outside the workspace"));
    Ok(())
}
