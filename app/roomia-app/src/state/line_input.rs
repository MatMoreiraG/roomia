//! Text editing by key name, shared by the Memory editor (many lines) and the Settings view's
//! single-line inputs.

/// The text a key types: its `key_char`, or nothing while Ctrl or the platform key is held, so a
/// shortcut such as Ctrl+C does not type a letter.
pub fn typed(key_char: Option<&str>, control: bool, platform: bool) -> Option<&str> {
    if control || platform { None } else { key_char }
}

/// Applies one key to `chars` at `cursor`. `typed` is the character the key produced with its
/// modifiers (`key_char`, see [`typed`]); a key that typed nothing (a shortcut, a dead key)
/// inserts nothing, rather than its key name.
pub fn edit_chars(chars: &mut Vec<char>, cursor: &mut usize, key: &str, typed: Option<&str>) {
    *cursor = (*cursor).min(chars.len());
    match key {
        "backspace" if *cursor > 0 => {
            chars.remove(*cursor - 1);
            *cursor -= 1;
        }
        "delete" if *cursor < chars.len() => {
            chars.remove(*cursor);
        }
        "left" => *cursor = cursor.saturating_sub(1),
        "right" => *cursor = (*cursor + 1).min(chars.len()),
        "home" => {
            *cursor = chars[..*cursor]
                .iter()
                .rposition(|character| *character == '\n')
                .map_or(0, |position| position + 1)
        }
        "end" => {
            *cursor += chars[*cursor..]
                .iter()
                .position(|character| *character == '\n')
                .unwrap_or(chars.len() - *cursor);
        }
        "enter" => insert_char(chars, cursor, '\n'),
        "tab" => insert_char(chars, cursor, '\t'),
        "space" => insert_char(chars, cursor, ' '),
        _ => {
            let Some(text) = typed else {
                return;
            };
            let mut letters = text.chars();
            if let (Some(character), None) = (letters.next(), letters.next())
                && !character.is_control()
            {
                insert_char(chars, cursor, character);
            }
        }
    }
}

fn insert_char(chars: &mut Vec<char>, cursor: &mut usize, character: char) {
    chars.insert(*cursor, character);
    *cursor += 1;
}

/// What a key did to a [`LineInput`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Edited,
    /// Enter: use the text.
    Submit,
    /// Escape: drop the edit.
    Cancel,
}

/// One line of text being edited, with its cursor.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LineInput {
    chars: Vec<char>,
    cursor: usize,
}

impl LineInput {
    pub fn new(text: &str) -> Self {
        let chars: Vec<char> = text.chars().collect();
        Self {
            cursor: chars.len(),
            chars,
        }
    }

    pub fn text(&self) -> String {
        self.chars.iter().collect()
    }

    /// The text split at the cursor, for drawing it.
    pub fn split(&self) -> (String, String) {
        let cursor = self.cursor.min(self.chars.len());
        (
            self.chars[..cursor].iter().collect(),
            self.chars[cursor..].iter().collect(),
        )
    }

    pub fn key(&mut self, key: &str, typed: Option<&str>) -> Outcome {
        match key {
            "enter" => Outcome::Submit,
            "escape" => Outcome::Cancel,
            // One line: no tabs or line breaks.
            "tab" => Outcome::Edited,
            "home" => {
                self.cursor = 0;
                Outcome::Edited
            }
            "end" => {
                self.cursor = self.chars.len();
                Outcome::Edited
            }
            _ => {
                edit_chars(&mut self.chars, &mut self.cursor, key, typed);
                Outcome::Edited
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_one_line_and_reports_enter_and_escape() {
        let mut input = LineInput::new("100");
        assert_eq!(input.key("backspace", None), Outcome::Edited);
        assert_eq!(input.key("5", Some("5")), Outcome::Edited);
        assert_eq!(input.text(), "105");
        input.key("home", None);
        input.key("a", Some("A"));
        assert_eq!(input.text(), "A105");
        assert_eq!(input.split(), ("A".to_owned(), "105".to_owned()));
        input.key("tab", None);
        input.key("end", None);
        input.key("slash", Some("/"));
        input.key("shift", None);
        assert_eq!(input.text(), "A105/");
        assert_eq!(input.key("enter", None), Outcome::Submit);
        assert_eq!(input.key("escape", None), Outcome::Cancel);
        assert_eq!(input.text(), "A105/");
    }

    #[test]
    fn many_lines_keep_enter_and_home_per_line() {
        let mut chars: Vec<char> = "ab\ncd".chars().collect();
        let mut cursor = 5;
        edit_chars(&mut chars, &mut cursor, "home", None);
        assert_eq!(cursor, 3);
        edit_chars(&mut chars, &mut cursor, "enter", None);
        assert_eq!(chars.iter().collect::<String>(), "ab\n\ncd");
    }

    #[test]
    fn shortcuts_and_dead_keys_type_nothing() {
        let mut input = LineInput::new("ab");
        // Ctrl+C: GPUI may still report `key_char` "c"; the held Ctrl drops it.
        input.key("c", typed(Some("c"), true, false));
        input.key("a", typed(Some("a"), false, true));
        // A dead key or a shortcut with no `key_char` must not type its key name.
        input.key("c", None);
        input.key("[", typed(None, true, false));
        assert_eq!(input.text(), "ab");
        input.key("c", typed(Some("ç"), false, false));
        assert_eq!(input.text(), "abç");
    }
}
