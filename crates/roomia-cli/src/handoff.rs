use anyhow::Result;
use roomia_core::{jobs::Jobs, room::Room};
use roomia_platform::desktop;

pub fn gemini(room: &Room, task: &str) -> Result<String> {
    let instruction = Jobs::new(room).gemini_handoff(room, task)?;
    let copied = desktop::copy_text(&instruction);
    Ok(message(&instruction, copied))
}

fn message(instruction: &str, copied: bool) -> String {
    if copied {
        format!("Open agy and paste: {instruction}")
    } else {
        format!(
            "Nothing was copied to the clipboard. Copy this yourself, open agy and paste: \
             {instruction}"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn says_when_nothing_was_copied() {
        assert_eq!(message("do it", true), "Open agy and paste: do it");
        let failed = message("do it", false);
        assert!(failed.starts_with("Nothing was copied"), "{failed}");
        assert!(failed.ends_with("paste: do it"), "{failed}");
    }
}
