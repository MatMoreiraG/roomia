use std::{
    io::Write,
    process::Stdio,
    thread,
    time::{Duration, Instant},
};

use anyhow::Result;
use roomia_core::{jobs::Jobs, room::Room};

pub fn gemini(room: &Room, task: &str) -> Result<String> {
    let instruction = Jobs::new(room).gemini_handoff(room, task)?;
    if !copy("wl-copy", &[], &instruction) {
        copy("xclip", &["-selection", "clipboard"], &instruction);
    }
    Ok(format!("Open agy and paste: {instruction}"))
}

fn copy(program: &str, args: &[&str], text: &str) -> bool {
    let Ok(mut child) = roomia_core::platform::os::programs::named(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let written = child
        .stdin
        .take()
        .is_some_and(|mut stdin| stdin.write_all(text.as_bytes()).is_ok());
    let started = Instant::now();
    while written && started.elapsed() < Duration::from_millis(250) {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    false
}
