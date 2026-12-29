#[cfg(test)]
pub(crate) fn with_test_home(test: &str, run: impl FnOnce(&std::path::Path)) {
    const CHILD: &str = "ROOMIA_UNIT_TEST_CHILD";
    if std::env::var(CHILD).as_deref() == Ok(test) {
        let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
        run(&home);
        return;
    }

    let home = roomia_core::canonical_tempdir().unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env_clear()
        .env(CHILD, test)
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join(".config"))
        .env("XDG_DATA_HOME", home.path().join(".local/share"))
        .env("XDG_CACHE_HOME", home.path().join("cache"))
        .env("XDG_STATE_HOME", home.path().join("state"))
        .env("PATH", home.path())
        .env("TMPDIR", home.path())
        .env("TZ", "UTC")
        .current_dir(home.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Sends this thread's state records to a temp folder of their own, outside every fixture room.
/// Keep both halves for as long as the room is in use.
#[cfg(test)]
pub(crate) fn temp_state() -> (tempfile::TempDir, roomia_core::TestStateHome) {
    let dir = tempfile::tempdir().unwrap();
    let state = roomia_core::TestStateHome::set(dir.path().join("state"));
    (dir, state)
}
