//! Opening a file of the room in the user's own editor (`editor.command` in settings.json).
//!
//! Everything here is pure except [`Spawner`], the one place a program starts, so tests hand in
//! a recorder. The template is split into arguments without a shell: `;`, `&`, `|` and `$` are
//! plain characters, and each argument reaches the program exactly as built. Quotes group words
//! (`'...'` is literal; in `"..."` only `\"` and `\\` are escapes) and the placeholders `{file}`,
//! `{line}` and `{col}` are replaced everywhere, quotes or not. A template without `{line}`
//! appends nothing. An empty template means the system's default app for the file.

use std::{
    fmt::Write as _,
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
};

/// A parsed `editor.command`: the program and its arguments, each a list of pieces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Template {
    words: Vec<Vec<Piece>>,
}

/// One piece of an argument: text as written, or a value filled in at open time.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Piece {
    Text(String),
    File,
    Line,
    Col,
}

/// What to start for one file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Launch {
    /// The system's default app (`cx.open_with_system`).
    System(PathBuf),
    Program {
        program: String,
        args: Vec<String>,
    },
}

/// Where a program starts. The app's own implementation is [`ProcessSpawner`].
pub trait Spawner {
    fn spawn(&mut self, program: &str, args: &[String]) -> Result<(), String>;
    /// Opens `path` with the system's default app.
    fn system(&mut self, path: &Path);
}

/// Starts the program for real: no shell, no window handles, output discarded, never waited on
/// by the UI thread.
pub struct ProcessSpawner<F: FnMut(&Path)> {
    /// Opens a path with the system's default app (`cx.open_with_system`).
    pub system: F,
}

impl<F: FnMut(&Path)> Spawner for ProcessSpawner<F> {
    fn spawn(&mut self, program: &str, args: &[String]) -> Result<(), String> {
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| format!("could not start `{program}`: {error}"))?;
        // Reap it when it ends, so a finished editor launcher leaves no zombie behind.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }

    fn system(&mut self, path: &Path) {
        (self.system)(path);
    }
}

impl Template {
    /// Splits `text` into arguments. `Ok(None)` for an empty (or blank) template: use the system
    /// default. Errors name the problem in words the UI can show.
    pub fn parse(text: &str) -> Result<Option<Self>, String> {
        let mut words: Vec<Vec<Piece>> = Vec::new();
        let mut word: Vec<Piece> = Vec::new();
        let mut literal = String::new();
        let mut started = false;
        let mut quote: Option<char> = None;
        let mut chars = text.chars().peekable();
        let flush = |literal: &mut String, word: &mut Vec<Piece>| {
            if !literal.is_empty() {
                word.push(Piece::Text(std::mem::take(literal)));
            }
        };
        while let Some(ch) = chars.next() {
            match (quote, ch) {
                (None, ch) if ch.is_whitespace() => {
                    if started {
                        flush(&mut literal, &mut word);
                        words.push(std::mem::take(&mut word));
                        started = false;
                    }
                }
                (None, '"' | '\'') => {
                    quote = Some(ch);
                    started = true;
                }
                (Some(open), ch) if ch == open => quote = None,
                (Some('"'), '\\') if matches!(chars.peek(), Some('"' | '\\')) => {
                    literal.extend(chars.next());
                }
                (_, '{') => {
                    started = true;
                    let mut name = String::new();
                    loop {
                        match chars.next() {
                            Some('}') => break,
                            Some(next) => name.push(next),
                            None => return Err("the command has a `{` without a `}`".into()),
                        }
                    }
                    let piece = match name.as_str() {
                        "file" => Piece::File,
                        "line" => Piece::Line,
                        "col" => Piece::Col,
                        other => {
                            return Err(format!(
                                "the command has an unknown placeholder {{{other}}}; \
                                 use {{file}}, {{line}} or {{col}}"
                            ));
                        }
                    };
                    flush(&mut literal, &mut word);
                    word.push(piece);
                }
                (_, ch) => {
                    started = true;
                    literal.push(ch);
                }
            }
        }
        if let Some(open) = quote {
            return Err(format!(
                "the command has a {open} quote that is never closed"
            ));
        }
        if started {
            flush(&mut literal, &mut word);
            words.push(word);
        }
        if words.is_empty() {
            return Ok(None);
        }
        if !words
            .iter()
            .flatten()
            .any(|piece| matches!(piece, Piece::File))
        {
            return Err("the command has no {file}, so it would not say which file to open".into());
        }
        if words[0]
            .iter()
            .any(|piece| !matches!(piece, Piece::Text(_)))
        {
            return Err("the program name cannot hold a placeholder".into());
        }
        Ok(Some(Self { words }))
    }

    /// The program and arguments for `file` at `line` and `col` (counted from 1).
    pub fn build(&self, file: &Path, line: u32, col: u32) -> (String, Vec<String>) {
        let mut built = self.words.iter().map(|word| {
            let mut out = String::new();
            for piece in word {
                match piece {
                    Piece::Text(text) => out.push_str(text),
                    Piece::File => out.push_str(&file.to_string_lossy()),
                    Piece::Line => {
                        let _ = write!(out, "{line}");
                    }
                    Piece::Col => {
                        let _ = write!(out, "{col}");
                    }
                }
            }
            out
        });
        let program = built.next().unwrap_or_default();
        (program, built.collect())
    }
}

/// `relative` inside `base`, as an absolute path to an existing file: the resolved path that was
/// checked, so a link swapped after the check cannot lead out. Refuses an absolute path, a `..`
/// and a symbolic link that leads out of `base`.
pub fn resolve_in(base: &Path, relative: &str) -> Result<PathBuf, String> {
    let path = Path::new(relative);
    let mut clean = PathBuf::new();
    for part in path.components() {
        match part {
            Component::Normal(name) => clean.push(name),
            Component::CurDir => {}
            _ => return Err(format!("{relative} is outside the room folder")),
        }
    }
    if clean.as_os_str().is_empty() {
        return Err("no file to open".into());
    }
    let joined = base.join(&clean);
    let real = joined.canonicalize().map_err(|_| {
        format!(
            "{} is not in the room folder (a job's files appear there once it lands)",
            clean.display()
        )
    })?;
    let real_base = base
        .canonicalize()
        .map_err(|error| format!("the room folder cannot be read: {error}"))?;
    if !real.starts_with(&real_base) {
        return Err(format!("{relative} is outside the room folder"));
    }
    if !real.is_file() {
        return Err(format!("{} is not a file", clean.display()));
    }
    Ok(real)
}

/// What to start to open `relative` (under `base`) with `template`.
pub fn plan(
    template: &str,
    base: &Path,
    relative: &str,
    line: u32,
    col: u32,
) -> Result<Launch, String> {
    let template = Template::parse(template)?;
    let file = resolve_in(base, relative)?;
    Ok(match template {
        None => Launch::System(file),
        Some(template) => {
            let (program, args) = template.build(&file, line, col);
            Launch::Program { program, args }
        }
    })
}

/// Opens `relative` (under `base`) at the start of the file: `editor.command`, or the system's
/// default app when it is empty. The error is for the UI.
pub fn open(
    spawner: &mut impl Spawner,
    template: &str,
    base: &Path,
    relative: &str,
) -> Result<(), String> {
    match plan(template, base, relative, 1, 1)? {
        Launch::System(path) => {
            spawner.system(&path);
            Ok(())
        }
        Launch::Program { program, args } => spawner.spawn(&program, &args),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[derive(Default)]
    struct Recorder {
        started: Vec<(String, Vec<String>)>,
        system: Vec<PathBuf>,
        fail: bool,
    }

    impl Spawner for Recorder {
        fn spawn(&mut self, program: &str, args: &[String]) -> Result<(), String> {
            if self.fail {
                return Err(format!("could not start `{program}`"));
            }
            self.started.push((program.into(), args.to_vec()));
            Ok(())
        }

        fn system(&mut self, path: &Path) {
            self.system.push(path.into());
        }
    }

    fn build(template: &str, file: &str, line: u32, col: u32) -> (String, Vec<String>) {
        Template::parse(template)
            .unwrap()
            .unwrap()
            .build(Path::new(file), line, col)
    }

    fn room_with(files: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for file in files {
            let path = dir.path().join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "x").unwrap();
        }
        dir
    }

    #[test]
    fn the_template_splits_on_spaces_and_fills_the_placeholders() {
        assert_eq!(
            build("code -g {file}:{line}:{col}", "/r/a.rs", 3, 7),
            ("code".into(), vec!["-g".into(), "/r/a.rs:3:7".into()])
        );
    }

    #[test]
    fn quotes_group_words_and_keep_their_content() {
        assert_eq!(
            build(
                r#""my editor" --title 'a "b" c' "x \"y\" \\" {file}"#,
                "/r/a",
                1,
                1
            ),
            (
                "my editor".into(),
                vec![
                    "--title".into(),
                    r#"a "b" c"#.into(),
                    r#"x "y" \"#.into(),
                    "/r/a".into()
                ]
            )
        );
        // An empty quoted argument is still an argument, and quotes join the text around them.
        assert_eq!(
            build(r#"ed "" pre"mid dle"post {file}"#, "/r/a", 1, 1),
            (
                "ed".into(),
                vec!["".into(), "premid dlepost".into(), "/r/a".into()]
            )
        );
    }

    #[test]
    fn a_semicolon_stays_a_literal_character() {
        let (program, args) = build("ed ; rm -rf x && echo $HOME | cat {file}", "/r/a", 1, 1);
        assert_eq!(program, "ed");
        assert_eq!(
            args,
            [
                ";", "rm", "-rf", "x", "&&", "echo", "$HOME", "|", "cat", "/r/a"
            ]
        );
        let (_, args) = build("ed a;b {file}", "/r/a", 1, 1);
        assert_eq!(args[0], "a;b");
    }

    #[test]
    fn a_template_without_line_appends_nothing() {
        assert_eq!(
            build("subl {file}", "/r/a.rs", 9, 9),
            ("subl".into(), vec!["/r/a.rs".into()])
        );
        assert_eq!(
            build("ed {file} -c {col}", "/r/a.rs", 9, 4),
            ("ed".into(), vec!["/r/a.rs".into(), "-c".into(), "4".into()])
        );
    }

    #[test]
    fn a_blank_template_means_the_system_default() {
        assert_eq!(Template::parse("").unwrap(), None);
        assert_eq!(Template::parse("   \t ").unwrap(), None);
        let room = room_with(&["src/a.rs"]);
        let mut recorder = Recorder::default();
        open(&mut recorder, "", room.path(), "src/a.rs").unwrap();
        assert_eq!(
            recorder.system,
            [room.path().canonicalize().unwrap().join("src/a.rs")]
        );
        assert!(recorder.started.is_empty());
    }

    #[test]
    fn a_command_starts_with_the_file_and_line_one() {
        let room = room_with(&["src/a.rs"]);
        let mut recorder = Recorder::default();
        open(
            &mut recorder,
            "code -g {file}:{line}",
            room.path(),
            "src/a.rs",
        )
        .unwrap();
        let file = room.path().canonicalize().unwrap().join("src/a.rs");
        assert_eq!(
            recorder.started,
            [(
                "code".to_owned(),
                vec!["-g".to_owned(), format!("{}:1", file.display())]
            )]
        );
        assert!(recorder.system.is_empty());
    }

    #[test]
    fn paths_with_spaces_and_non_ascii_stay_one_argument() {
        let room = room_with(&["dir with space/ação ü.rs"]);
        let mut recorder = Recorder::default();
        open(
            &mut recorder,
            "ed {file}",
            room.path(),
            "dir with space/ação ü.rs",
        )
        .unwrap();
        let (_, args) = &recorder.started[0];
        assert_eq!(
            args,
            &[room
                .path()
                .canonicalize()
                .unwrap()
                .join("dir with space/ação ü.rs")
                .to_string_lossy()
                .into_owned()]
        );
    }

    #[test]
    fn a_path_outside_the_room_is_refused() {
        let outer = tempfile::tempdir().unwrap();
        fs::write(outer.path().join("secret"), "x").unwrap();
        let room = outer.path().join("room");
        fs::create_dir_all(room.join("sub")).unwrap();
        fs::write(room.join("sub/in.txt"), "x").unwrap();
        for bad in [
            "../secret",
            "sub/../../secret",
            "/etc/passwd",
            "",
            "sub",
            "missing.txt",
        ] {
            let mut recorder = Recorder::default();
            let result = open(&mut recorder, "ed {file}", &room, bad);
            assert!(result.is_err(), "{bad:?} opened");
            assert!(recorder.started.is_empty() && recorder.system.is_empty());
        }
        assert!(open(&mut Recorder::default(), "ed {file}", &room, "./sub/in.txt").is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_that_leads_out_of_the_room_is_refused() {
        let outer = tempfile::tempdir().unwrap();
        fs::write(outer.path().join("secret"), "x").unwrap();
        let room = outer.path().join("room");
        fs::create_dir_all(&room).unwrap();
        std::os::unix::fs::symlink(outer.path().join("secret"), room.join("link")).unwrap();
        let error = open(&mut Recorder::default(), "ed {file}", &room, "link").unwrap_err();
        assert!(error.contains("outside the room folder"), "{error}");
    }

    /// The path handed to the editor is the one that was checked, not the link: a link swapped
    /// after the check cannot send the editor out of the room.
    #[cfg(unix)]
    #[test]
    fn the_opened_path_is_the_checked_one() {
        let room = room_with(&["real.txt"]);
        std::os::unix::fs::symlink(room.path().join("real.txt"), room.path().join("link")).unwrap();
        let mut recorder = Recorder::default();
        open(&mut recorder, "ed {file}", room.path(), "link").unwrap();
        let real = room.path().canonicalize().unwrap().join("real.txt");
        assert_eq!(recorder.started[0].1, [real.to_string_lossy().into_owned()]);
    }

    #[test]
    fn a_bad_template_returns_an_error_for_the_ui() {
        let room = room_with(&["a.rs"]);
        for (template, words) in [
            (r#"ed "{file}"#, "never closed"),
            ("ed {file", "without a `}`"),
            ("ed {path}", "unknown placeholder {path}"),
            ("ed --wait", "no {file}"),
            ("{file}", "program name"),
        ] {
            let mut recorder = Recorder::default();
            let error = open(&mut recorder, template, room.path(), "a.rs").unwrap_err();
            assert!(error.contains(words), "{template:?}: {error}");
            assert!(recorder.started.is_empty() && recorder.system.is_empty());
        }
    }

    #[test]
    fn a_program_that_cannot_start_returns_its_error() {
        let room = room_with(&["a.rs"]);
        let mut recorder = Recorder {
            fail: true,
            ..Recorder::default()
        };
        let error = open(&mut recorder, "nope {file}", room.path(), "a.rs").unwrap_err();
        assert!(error.contains("could not start `nope`"));
    }
}
