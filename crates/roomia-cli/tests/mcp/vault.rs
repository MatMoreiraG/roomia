use super::*;

#[test]
fn vault_tools_are_listed_and_round_trip() -> Result<()> {
    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    roomia_core::link_test_program(dir.path(), "git", &roomia_core::test_git_program())?;
    assert!(
        cli(&room, dir.path())
            .args(["vault", "init"])
            .status()?
            .success()
    );
    let replies = transcript(
        &room,
        dir.path(),
        &[
            request(1, "tools/list", json!({})),
            tool(2, "session_note", json!({"done": "Wrote the MCP tools"})),
            tool(3, "session_note", json!({})),
            tool(4, "vault_find", json!({"term": "merge queue"})),
            tool(5, "vault_log", json!({})),
            tool(6, "vault_log", json!({"agent": "nobody"})),
            tool(7, "vault_log", json!({"since": "yesterday"})),
        ],
        false,
    )?;
    let names: Vec<&str> = replies[0]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    for name in ["session_note", "vault_find", "vault_log"] {
        assert!(names.contains(&name), "{name} missing from {names:?}");
    }
    let path = data(&replies[1])["path"].as_str().unwrap().to_owned();
    let note = fs::read_to_string(&path)?;
    assert!(note.contains("Wrote the MCP tools"), "{note}");
    assert_eq!(replies[2]["result"]["isError"], true);
    assert!(content(&replies[2]).contains("at least one section"));
    assert_eq!(replies[3]["result"]["isError"], false);
    assert!(content(&replies[3]).len() <= 700);
    assert_eq!(replies[4]["result"]["isError"], false);
    assert_eq!(replies[5]["result"]["isError"], false);
    assert_eq!(replies[6]["result"]["isError"], true);
    assert!(content(&replies[6]).contains("YYYY-MM-DD"));
    Ok(())
}
