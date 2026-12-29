use super::*;

/// The short cut a waiting job polls with agrees with the full order, for every way four
/// entries can wait behind one another, readable or not.
#[test]
fn the_first_entry_is_the_first_of_the_line() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let queue = Queue::with_key(dir.path(), "key");
    fs::create_dir_all(&queue.dir)?;
    assert!(queue.first()?.is_none());
    let names: Vec<String> = (1..=4)
        .map(|seq| format!("{seq:020}-room-job{seq}.json"))
        .collect();
    // Three bits for each entry: which of the other three it waits behind.
    for mask in 0..1_u32 << 12 {
        for (index, name) in names.iter().enumerate() {
            let after: Vec<&String> = names
                .iter()
                .filter(|other| *other != name)
                .enumerate()
                .filter(|(bit, _)| mask & (1 << (index * 3 + bit)) != 0)
                .map(|(_, other)| other)
                .collect();
            let mut entry = json!({
                "room": "/room",
                "id": format!("job{}", index + 1),
                "pid": 1,
                "birth": null,
                "state": "queued",
                "head": "head",
            });
            if !after.is_empty() {
                entry["blamed"] = json!({"batch": [], "after": after, "why": ""});
            }
            fs::write(queue.dir.join(name), serde_json::to_vec(&entry)?)?;
        }
        let first = queue.first()?.map(|(path, _)| path);
        assert_eq!(first.as_ref(), queue.line()?.first(), "mask {mask:#x}");
    }
    fs::write(queue.dir.join(&names[0]), "not an entry")?;
    let first = queue.first()?.context("no first entry")?;
    assert_eq!(first.0, queue.dir.join(&names[0]));
    assert!(first.1.is_none());
    Ok(())
}
