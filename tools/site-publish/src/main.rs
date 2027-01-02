use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs::{self, File};
use std::io::{self, Seek, Write};
use std::path::Path;
use std::process::{self, Command, Stdio};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn entry(line: &str) -> Option<(&str, &str)> {
    let (key, rest) = line.strip_prefix('"')?.split_once('"')?;
    if key.is_empty()
        || !key
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_.-".contains(&b))
    {
        return None;
    }
    let value = rest.trim().strip_prefix('=')?.trim_start();
    Some((key, value.strip_prefix('"')?.strip_suffix('"')?))
}

fn decode(key: &str, raw: &str) -> Result<String> {
    let mut value = String::new();
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => value.push(match chars.next() {
                Some('n') => '\n',
                Some('r') => '\r',
                Some('t') => '\t',
                Some('b') => '\x08',
                Some('f') => '\x0c',
                Some(c @ ('"' | '\\')) => c,
                _ => {
                    return Err(format!(
                        "Unsupported escape in {key} (use literal UTF-8 for Unicode)"
                    )
                    .into())
                }
            }),
            '"' => return Err(format!("Unescaped quote in {key}").into()),
            '&' => value.push_str("&amp;"),
            '<' => value.push_str("&lt;"),
            '>' => value.push_str("&gt;"),
            _ => value.push(c),
        }
    }
    Ok(value)
}

fn tag_name(text: &str) -> Option<&str> {
    let name = text
        .split(|c: char| !c.is_ascii_lowercase() && !c.is_ascii_digit())
        .next()?;
    name.starts_with(|c: char| c.is_ascii_lowercase())
        .then_some(name)
}

// Only replace text when the very next tag is a simple closing tag.
fn slot(html: &str) -> Result<Option<(&str, &str, &str)>> {
    let Some((open, body)) = html.split_once('>') else {
        return Ok(None);
    };
    let Some(tag) = tag_name(&open[1..]) else {
        return Ok(None);
    };
    let Some((key, _)) = open
        .rsplit_once(" data-copy=\"")
        .and_then(|(_, s)| s.split_once('"'))
    else {
        return Ok(None);
    };
    if key.is_empty() {
        return Ok(None);
    }
    let Some(end) = body.find('<') else {
        return Ok(None);
    };
    let close = &body[end..];
    let Some((name, _)) = close.strip_prefix("</").and_then(|s| s.split_once('>')) else {
        return Ok(None);
    };
    if tag_name(name) != Some(name) {
        return Ok(None);
    }
    if name != tag {
        return Err(format!("Mismatched tag in {key}").into());
    }
    Ok(Some((key, &html[..open.len() + 1], close)))
}

fn render(source: &str, html: &str) -> Result<String> {
    let mut copy = BTreeMap::new();
    for line in source.lines() {
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let (key, raw) = entry(line).ok_or_else(|| format!("Invalid flat TOML entry: {line}"))?;
        if copy.contains_key(key) {
            return Err(format!("Duplicate key: {key}").into());
        }
        copy.insert(key, decode(key, raw)?);
    }
    let mut used = BTreeSet::new();
    let mut output = String::with_capacity(html.len());
    let mut rest = html.trim_end_matches('\n');
    while let Some(i) = rest.find('<') {
        output.push_str(&rest[..i]);
        rest = &rest[i..];
        if let Some((key, open, close)) = slot(rest)? {
            output.push_str(open);
            output.push_str(
                copy.get(key)
                    .ok_or_else(|| format!("Missing copy: {key}"))?,
            );
            used.insert(key);
            rest = close;
        } else {
            output.push('<');
            rest = &rest[1..];
        }
    }
    for key in copy.keys() {
        if !used.contains(*key) {
            return Err(format!("No plain-text HTML slot for {key}").into());
        }
    }
    output.push_str(rest);
    output.push('\n');
    Ok(output)
}

fn apply_copy(site: &Path) -> Result<()> {
    let page = site.join("index.html");
    let output = render(
        &fs::read_to_string(site.join("copy.toml"))?,
        &fs::read_to_string(&page)?,
    )?;
    // Copy into the existing inode to retain its permissions.
    let path = site.join(format!("index.html.{}.tmp", process::id()));
    let mut tmp = File::options()
        .create_new(true)
        .read(true)
        .write(true)
        .open(&path)?;
    let result = (|| -> io::Result<()> {
        tmp.write_all(output.as_bytes())?;
        tmp.rewind()?;
        io::copy(&mut tmp, &mut File::create(page)?)?;
        Ok(())
    })();
    drop(tmp);
    let cleanup = fs::remove_file(path);
    result?;
    cleanup?;
    Ok(())
}

fn deploy(site: &Path) -> Result<()> {
    let host = env::var("ROOMIA_SITE_HOST")
        .ok()
        .filter(|s| !s.is_empty())
        .ok_or("set ROOMIA_SITE_HOST, for example user@example.org")?;
    let root = env::var_os("ROOMIA_SITE_ROOT")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/var/www/roomia".into());
    let root = root.to_str().ok_or("ROOMIA_SITE_ROOT must be UTF-8")?;
    let mut ssh = Command::new("ssh");
    ssh.args(["-o", "BatchMode=yes"]);
    if let Some(key) = env::var_os("ROOMIA_SITE_KEY").filter(|s| !s.is_empty()) {
        ssh.arg("-i").arg(key).args(["-o", "IdentitiesOnly=yes"]);
    }
    ssh.arg("--")
        .arg(&host)
        .arg(format!("tar xzf - -C '{}'", root.replace('\'', "'\\''")));

    apply_copy(site)?;
    let mut tar = Command::new("tar")
        .current_dir(site)
        .args([
            "czf",
            "-",
            "--exclude=app-memory-graph-2.webp",
            "index.html",
            "style.css",
            "favicon.svg",
            "globe.js",
            "changelog.html",
            "docs.html",
            "faq.html",
            "forum.html",
            "plugins.html",
            "plugins.js",
            "robots.txt",
            "sitemap.xml",
            "assets",
            "translations",
        ])
        .stdout(Stdio::piped())
        .spawn()?;
    let remote = ssh.stdin(tar.stdout.take().unwrap()).status();
    drop(ssh);
    let local = tar.wait()?;
    let remote = remote?;
    if !local.success() || !remote.success() {
        return Err(format!("publish failed (tar: {local}, ssh: {remote})").into());
    }
    println!("published to {host}:{root}");
    Ok(())
}

fn run() -> Result<()> {
    let site = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../site");
    let mut args = env::args_os().skip(1);
    match (args.next().as_deref().and_then(|s| s.to_str()), args.next()) {
        (Some("apply-copy"), None) => apply_copy(&site),
        (Some("deploy"), None) => deploy(&site),
        _ => Err("usage: site-publish <apply-copy|deploy>".into()),
    }
}

fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_and_reuses_text() {
        let source = r#"  # comment

"a.b-1_" = "é &<>\n\r\t\b\f\"\\""#;
        let html = r#"<h2 data-copy="a.b-1_" id="x">old</h2><p data-copy="a.b-1_"></p>"#;
        let value = "é &amp;&lt;&gt;\n\r\t\x08\x0c\"\\";
        assert_eq!(render(source, html).unwrap(), format!("<h2 data-copy=\"a.b-1_\" id=\"x\">{value}</h2><p data-copy=\"a.b-1_\">{value}</p>\n"));
    }

    #[test]
    fn rejects_bad_entries() {
        for (source, reason) in [
            ("a = 1", "Invalid flat TOML entry"),
            ("\"a\"=\"\"\n\"a\"=\"\"", "Duplicate key"),
            (r#""a"="\u1234""#, "Unsupported escape"),
            (r#""a"="x"y""#, "Unescaped quote"),
        ] {
            assert!(render(source, "")
                .unwrap_err()
                .to_string()
                .starts_with(reason));
        }
    }

    #[test]
    fn checks_slot_coverage_and_tags() {
        let source = r#""a"="ok""#;
        for (html, reason) in [
            (r#"<p data-copy="b"></p>"#, "Missing copy: b"),
            (r#"<p data-copy="a">x</div>"#, "Mismatched tag in a"),
            (
                r#"<p data-copy="a"><b>x</b></p>"#,
                "No plain-text HTML slot for a",
            ),
        ] {
            assert_eq!(render(source, html).unwrap_err().to_string(), reason);
        }
    }
}
