use std::fs;
use std::io;
use std::path::Path;

const UNIX_ONLY: &[&str] = &[
    "std::os::unix",
    "nix::",
    "libc::",
    "/proc/",
    "rustix::",
    "std::os::fd",
];

// These files are guarded by the module declaration in their parent.
const GUARDED_MODULES: &[&str] = &[
    "crates/roomia-core/src/platform/keyring.rs", // platform/mod.rs loads it on Linux.
    "crates/roomia-core/src/platform/linux/codex.rs", // platform/mod.rs loads it on Linux.
    "crates/roomia-core/src/platform/linux/command.rs", // platform/mod.rs loads it on Linux.
    "crates/roomia-core/src/platform/linux/git.rs", // platform/mod.rs loads it on Linux.
    "crates/roomia-core/src/platform/linux/login.rs", // platform/mod.rs loads it on Linux.
    "crates/roomia-core/src/platform/linux/mod.rs", // platform/mod.rs loads it on Linux.
    "crates/roomia-core/src/platform/linux/mounts.rs", // platform/mod.rs loads it on Linux.
    "crates/roomia-core/src/platform/linux/nested.rs", // platform/mod.rs loads it on Linux.
    "crates/roomia-core/src/platform/linux/pins.rs", // platform/mod.rs loads it on Linux.
    "crates/roomia-core/src/platform/linux/plugin.rs", // platform/mod.rs loads it on Linux.
    "crates/roomia-core/src/platform/linux/prepare.rs", // platform/mod.rs loads it on Linux.
    "crates/roomia-core/src/platform/linux/probe.rs", // platform/mod.rs loads it on Linux.
    "crates/roomia-core/src/platform/linux/resources.rs", // platform/mod.rs loads it on Linux.
    "crates/roomia-core/src/platform/linux/test_sandbox.rs", // platform/mod.rs loads it on Linux.
    "crates/roomia-core/src/platform/linux/test_support.rs", // platform/mod.rs loads it on Linux.
    "crates/roomia-core/src/platform/terminal.rs", // platform/mod.rs loads it on Linux and macOS.
    "crates/roomia-core/src/room_locator/journal.rs", // room_locator.rs loads it on Linux GNU.
    "crates/roomia-core/src/room_locator/journal/tests.rs", // journal.rs loads it in Unix tests.
];

// In these files, only items with an explicit Linux cfg get the exception.
const LINUX_ITEMS: &[&str] = &[
    "app/roomia-app/src/state/leader.rs", // Linux process start-time lookup.
    "app/roomia-app/src/state/sysload.rs", // Linux system load sampling.
    "app/roomia-app/src/state/existing.rs", // Linux process working-directory lookup.
    "crates/roomia-core/src/adapter/subprocess.rs", // Linux command and signal handling.
    "crates/roomia-core/src/adapters/codex.rs", // Linux-only review module (tmpfs handle).
    "crates/roomia-core/src/blame.rs",    // Linux process lookup in tests.
    "crates/roomia-core/src/jobs.rs",     // Linux job runner and lock handling.
    "crates/roomia-core/src/mailbox.rs",  // Linux inotify wait for new mail.
    "crates/roomia-core/src/platform/mod.rs", // Linux memory lookup.
    "crates/roomia-core/src/room.rs",     // Linux GNU process handling.
    "crates/roomia-core/src/state.rs",    // Linux OFD lock helpers.
    "crates/roomia-core/src/worker.rs",   // Linux lock inspection and handling.
];

#[test]
fn unix_code_is_guarded_outside_platform() -> io::Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut failures = Vec::new();
    for directory in ["crates", "app"] {
        for package in fs::read_dir(root.join(directory))? {
            let package = package?;
            if !package.file_type()?.is_dir()
                || (directory == "crates" && package.file_name() == "roomia-platform")
            {
                continue;
            }
            let src = package.path().join("src");
            if src.is_dir() {
                scan_dir(&src, &root, &mut failures)?;
            }
        }
    }
    failures.sort();
    assert!(
        failures.is_empty(),
        "Unguarded Unix references outside roomia-platform:\n{}",
        failures.join("\n")
    );
    Ok(())
}

fn scan_dir(dir: &Path, root: &Path, failures: &mut Vec<String>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            scan_dir(&path, root, failures)?;
        } else if kind.is_file() && path.extension().is_some_and(|ext| ext == "rs") {
            let relative = path.strip_prefix(root).unwrap();
            let name = relative.to_string_lossy().replace('\\', "/");
            if GUARDED_MODULES.contains(&name.as_str()) {
                continue;
            }
            let source = fs::read_to_string(&path)
                .map_err(|error| io::Error::new(error.kind(), format!("{name}: {error}")))?;
            let visible = unguarded_source(&source, LINUX_ITEMS.contains(&name.as_str()));
            for (index, line) in visible.lines().enumerate() {
                if let Some(marker) = UNIX_ONLY.iter().find(|marker| mentions(line, marker)) {
                    failures.push(format!("{name}:{}: {marker}", index + 1));
                }
            }
        }
    }
    Ok(())
}

fn mentions(line: &str, marker: &str) -> bool {
    line.match_indices(marker).any(|(start, _)| {
        // The path marker can follow any byte. Crate names need a word boundary
        // so that e.g. nix:: does not match unix::.
        let bytes = line.as_bytes();
        let end = start + marker.len();
        marker == "/proc/"
            || (start == 0 || !is_ident_byte(bytes[start - 1]))
                && (marker.ends_with("::")
                    || bytes.get(end).is_none_or(|&byte| !is_ident_byte(byte)))
    })
}

fn is_ident_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || !byte.is_ascii()
}

// Blank comments and guarded spans while preserving source line numbers.
fn unguarded_source(source: &str, allow_linux_items: bool) -> String {
    let mut visible = source.as_bytes().to_vec();
    let tokens = tokenize(source, &mut visible);
    let mut index = 0;
    while index + 1 < tokens.len() {
        if tokens[index].1 != "#" || tokens[index + 1].1 != "[" {
            index += 1;
            continue;
        }
        let start = tokens[index].0;
        let mut guarded = false;
        while tokens.get(index).is_some_and(|token| token.1 == "#")
            && tokens.get(index + 1).is_some_and(|token| token.1 == "[")
        {
            let end = group_end(&tokens, index + 1);
            let attribute: String = tokens[index + 2..end - 1]
                .iter()
                .map(|token| token.1)
                .collect();
            guarded |= matches!(
                attribute.as_str(),
                "cfg(unix)" | "cfg(not(windows))" | "cfg(test)"
            ) || allow_linux_items
                && matches!(
                    attribute.as_str(),
                    "cfg(target_os=\"linux\")"
                        | "cfg(all(target_os=\"linux\",target_env=\"gnu\"))"
                        | "cfg(all(test,target_os=\"linux\"))"
                );
            index = end;
        }
        if guarded {
            index = item_end(&tokens, index);
            let end = tokens.get(index).map_or(source.len(), |token| token.0);
            blank(&mut visible[start..end]);
        }
    }
    String::from_utf8(visible).expect("blanking preserves UTF-8")
}

type Token<'a> = (usize, &'a str);

fn item_end(tokens: &[Token<'_>], mut index: usize) -> usize {
    let mut needs_semicolon = false;
    let mut angles: usize = 0;
    while let Some(&(_, token)) = tokens.get(index) {
        match token {
            ";" => return index + 1,
            "}" | "]" | ")" => return index,
            "," if angles == 0 && !needs_semicolon => return index,
            "<" => angles += 1,
            ">" => angles = angles.saturating_sub(1),
            "use" | "let" | "static" => needs_semicolon = true,
            "=" if angles == 0 => needs_semicolon = true,
            "{" if !needs_semicolon => {
                let end = group_end(tokens, index);
                return end + usize::from(tokens.get(end).is_some_and(|token| token.1 == ";"));
            }
            "{" | "(" | "[" => {
                index = group_end(tokens, index);
                continue;
            }
            _ => {}
        }
        index += 1;
    }
    index
}

fn group_end(tokens: &[Token<'_>], start: usize) -> usize {
    let mut depth = 0;
    for (index, &(_, token)) in tokens.iter().enumerate().skip(start) {
        match token {
            "{" | "(" | "[" => depth += 1,
            "}" | ")" | "]" => {
                depth -= 1;
                if depth == 0 {
                    return index + 1;
                }
            }
            _ => {}
        }
    }
    panic!("Unclosed delimiter at byte {}", tokens[start].0);
}

fn tokenize<'a>(source: &'a str, visible: &mut [u8]) -> Vec<Token<'a>> {
    let mut tokens = Vec::new();
    let mut offset = 0;
    while offset < source.len() {
        let rest = &source[offset..];
        let first = rest.chars().next().unwrap();
        if first.is_whitespace() {
            offset += first.len_utf8();
            continue;
        }
        if let Some(len) = comment_len(rest) {
            blank(&mut visible[offset..offset + len]);
            offset += len;
            continue;
        }
        let len = literal_len(rest).unwrap_or_else(|| {
            if is_ident_byte(rest.as_bytes()[0]) {
                rest.bytes()
                    .position(|byte| !is_ident_byte(byte))
                    .unwrap_or(rest.len())
            } else if rest.starts_with("->") || rest.starts_with("=>") {
                2
            } else {
                first.len_utf8()
            }
        });
        tokens.push((offset, &rest[..len]));
        offset += len;
    }
    tokens
}

fn comment_len(rest: &str) -> Option<usize> {
    if rest.starts_with("//") {
        return Some(rest.find('\n').unwrap_or(rest.len()));
    }
    let mut tail = rest.strip_prefix("/*")?;
    let mut depth = 1;
    while let Some(index) = tail.find(['/', '*']) {
        let delimiter = &tail[index..];
        if let Some(next) = delimiter.strip_prefix("*/") {
            depth -= 1;
            if depth == 0 {
                return Some(rest.len() - next.len());
            }
            tail = next;
        } else if let Some(next) = delimiter.strip_prefix("/*") {
            depth += 1;
            tail = next;
        } else {
            tail = &delimiter[1..];
        }
    }
    Some(rest.len())
}

// Delimiters inside literals have no effect on the item span. Literal text
// remains visible so that the guard also checks paths such as /proc/self/stat.
fn literal_len(rest: &str) -> Option<usize> {
    if let Some(raw) = rest
        .strip_prefix("br")
        .or_else(|| rest.strip_prefix("cr"))
        .or_else(|| rest.strip_prefix('r'))
    {
        let hashes = raw.bytes().take_while(|&byte| byte == b'#').count();
        if let Some(body) = raw[hashes..].strip_prefix('"') {
            let end = body.find(&format!("\"{}", &raw[..hashes]))?;
            return Some(rest.len() - body.len() + end + hashes + 1);
        }
    }
    let first = rest.as_bytes()[0];
    if first == b'\'' {
        let tail = &rest[1..];
        if !tail.starts_with('\\') {
            // A lifetime begins with the same quote as a character literal.
            let width = tail.chars().next()?.len_utf8();
            return tail[width..].starts_with('\'').then_some(width + 2);
        }
    } else if first != b'"' {
        return None;
    }
    let mut escaped = false;
    for (index, byte) in rest.bytes().enumerate().skip(1) {
        if escaped {
            escaped = false;
        } else if byte == first {
            return Some(index + 1);
        } else if byte == b'\\' {
            escaped = true;
        }
    }
    None
}

fn blank(bytes: &mut [u8]) {
    for byte in bytes {
        if *byte != b'\n' {
            *byte = b' ';
        }
    }
}
