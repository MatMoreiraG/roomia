//! Which editor "Open in editor" in the Project tab starts, and its arguments.
//!
//! Pure apart from [`default_template`], which reads `$VISUAL`, `$EDITOR` and `PATH`. A template
//! is split into a program and its arguments by [`Template`], never by a shell, so the file path
//! always reaches the program as one argument.

use std::{
    env,
    path::{Path, PathBuf},
};

use super::open_external::Template;

/// Shown in the file bar when no editor can be used.
pub const HINT: &str = "Set an editor in settings";

/// GUI editors looked for on `PATH`, in order, with their template.
const GUI: [(&str, &str); 3] = [
    ("zed", "zed {file}:{line}"),
    ("code", "code --goto {file}:{line}"),
    ("subl", "subl {file}:{line}"),
];

/// An editor found without a setting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub template: String,
    /// A terminal editor from `$VISUAL` or `$EDITOR`: it needs a terminal to run in.
    pub terminal: bool,
}

/// The program and its arguments for `file` at `line`: `template` split into words, with `{file}`
/// and `{line}` replaced. Empty when the template is empty or cannot be used (no `{file}`, an
/// unclosed quote, an unknown placeholder).
pub fn command(template: &str, file: &Path, line: usize) -> Vec<String> {
    let line = u32::try_from(line.max(1)).unwrap_or(u32::MAX);
    match Template::parse(template) {
        Ok(Some(template)) => {
            let (program, args) = template.build(file, line, 1);
            std::iter::once(program).chain(args).collect()
        }
        _ => Vec::new(),
    }
}

/// The first of `$VISUAL`, `$EDITOR`, then zed, code and subl on `PATH`.
#[allow(dead_code)]
pub fn default_template() -> Option<String> {
    default_editor().map(|found| found.template)
}

/// Like [`default_template`], and whether the editor needs a terminal.
pub fn default_editor() -> Option<Found> {
    let visual = env::var("VISUAL").ok();
    let editor = env::var("EDITOR").ok();
    find(visual.as_deref(), editor.as_deref(), on_path)
}

/// The template to run: the `project_editor` setting, then `editor.command`, then a found GUI
/// editor. `None` when there is none, or only a terminal editor, since the app has no terminal
/// tab to run it in.
pub fn chosen(
    project_editor: &str,
    editor_command: &str,
    found: impl FnOnce() -> Option<Found>,
) -> Option<String> {
    [project_editor, editor_command]
        .into_iter()
        .find(|text| !text.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| {
            found()
                .filter(|found| !found.terminal)
                .map(|found| found.template)
        })
}

/// [`default_editor`] with the environment handed in.
fn find(
    visual: Option<&str>,
    editor: Option<&str>,
    on_path: impl Fn(&str) -> bool,
) -> Option<Found> {
    for value in [visual, editor].into_iter().flatten() {
        let value = value.trim();
        let Some(program) = value.split_whitespace().next() else {
            continue;
        };
        let name = Path::new(program)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        if let Some((_, gui)) = GUI.iter().find(|(gui, _)| *gui == name) {
            // Keep the user's program path and flags, then the editor's own position syntax.
            let rest = gui.split_once(' ').map_or("", |(_, rest)| rest);
            return Some(Found {
                template: format!("{value} {rest}"),
                terminal: false,
            });
        }
        return Some(Found {
            template: format!("{value} +{{line}} {{file}}"),
            terminal: true,
        });
    }
    GUI.iter()
        .find(|(name, _)| on_path(name))
        .map(|(_, template)| Found {
            template: (*template).to_owned(),
            terminal: false,
        })
}

/// Whether an executable `name` is in a folder of `PATH`.
fn on_path(name: &str) -> bool {
    let Some(path) = env::var_os("PATH") else {
        return false;
    };
    env::split_paths(&path).any(|dir| is_executable(&dir.join(name)))
}

fn is_executable(path: &PathBuf) -> bool {
    let Ok(meta) = path.metadata() else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_owned()).collect()
    }

    #[test]
    fn both_placeholders_are_replaced() {
        assert_eq!(
            command("code --goto {file}:{line}", Path::new("/r/a.rs"), 12),
            strings(&["code", "--goto", "/r/a.rs:12"])
        );
        assert_eq!(
            command("nvim +{line} {file}", Path::new("/r/a.rs"), 3),
            strings(&["nvim", "+3", "/r/a.rs"])
        );
    }

    #[test]
    fn a_path_with_spaces_stays_one_argument() {
        assert_eq!(
            command("zed {file}:{line}", Path::new("/r/my dir/a b.rs"), 4),
            strings(&["zed", "/r/my dir/a b.rs:4"])
        );
        assert_eq!(
            command("ed {file}", Path::new("/r/x; rm -rf ~"), 1),
            strings(&["ed", "/r/x; rm -rf ~"])
        );
    }

    #[test]
    fn a_template_without_line_appends_nothing() {
        assert_eq!(
            command("subl {file}", Path::new("/r/a.rs"), 9),
            strings(&["subl", "/r/a.rs"])
        );
    }

    #[test]
    fn an_empty_template_gives_no_command() {
        assert!(command("", Path::new("/r/a.rs"), 1).is_empty());
        assert!(command("   ", Path::new("/r/a.rs"), 1).is_empty());
        assert!(command("ed --wait", Path::new("/r/a.rs"), 1).is_empty());
    }

    #[test]
    fn visual_then_editor_then_gui_editors_on_path() {
        let none = |_: &str| false;
        assert_eq!(
            find(Some("nvim"), Some("vi"), none),
            Some(Found {
                template: "nvim +{line} {file}".into(),
                terminal: true
            })
        );
        assert_eq!(
            find(Some(" "), Some("/usr/bin/code --wait"), none),
            Some(Found {
                template: "/usr/bin/code --wait --goto {file}:{line}".into(),
                terminal: false
            })
        );
        assert_eq!(
            find(None, None, |name| name == "code" || name == "subl"),
            Some(Found {
                template: "code --goto {file}:{line}".into(),
                terminal: false
            })
        );
        assert_eq!(find(None, None, none), None);
    }

    #[test]
    fn the_setting_wins_and_a_terminal_editor_is_not_run() {
        let terminal = || {
            Some(Found {
                template: "nvim +{line} {file}".into(),
                terminal: true,
            })
        };
        assert_eq!(
            chosen("zed {file}", "code {file}", terminal),
            Some("zed {file}".into())
        );
        assert_eq!(
            chosen("", "code {file}", terminal),
            Some("code {file}".into())
        );
        assert_eq!(chosen("", "", terminal), None);
        assert_eq!(chosen("", "", || None), None);
    }
}
