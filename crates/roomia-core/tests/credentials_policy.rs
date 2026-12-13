use std::{collections::BTreeSet, fs, io::ErrorKind, path::Path};

use anyhow::{Context, Result};
use proc_macro2::{Literal, TokenTree};
use regex::Regex;
use syn::{
    Attribute, Item, Lit, Meta, Token,
    parse::{ParseStream, Parser, discouraged::Speculative},
    punctuated::Punctuated,
};

const ALLOWED: &[(&str, &str)] = &[
    // The sandbox masks this path to keep it out of jobs.
    ("crates/roomia-core/src/platform/mod.rs", "    \".netrc\","),
];

#[test]
fn production_source_does_not_name_cli_credential_files() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .context("expected roomia-core under the workspace's crates directory")?;
    let policy = Policy {
        filenames: Regex::new(
            r"auth\.json|\.credentials\.json|credentials\.json|oauth_creds\.json|hosts\.json|config\.json|\.netrc",
        )?,
        config_context: Regex::new(r"(?i)\b(?:token|login)\b")?,
    };
    let mut hits = BTreeSet::new();
    for krate in fs::read_dir(root.join("crates"))? {
        let krate = krate?;
        if !krate.file_type()?.is_dir() {
            continue;
        }
        let src = krate.path().join("src");
        match fs::symlink_metadata(&src) {
            Ok(meta) if meta.is_dir() => walk(root, &src, &policy, &mut hits)?,
            Ok(_) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err).with_context(|| src.display().to_string()),
        }
    }
    assert!(
        hits.is_empty(),
        "credential filenames in production source:\n{}",
        hits.into_iter().collect::<Vec<_>>().join("\n"),
    );
    Ok(())
}

fn walk(root: &Path, dir: &Path, policy: &Policy, hits: &mut BTreeSet<String>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() && entry.file_name() != "tests" {
            walk(root, &path, policy, hits)?;
        } else if kind.is_file()
            && path.extension().is_some_and(|ext| ext == "rs")
            && entry.file_name() != "tests.rs"
        {
            let relative = path
                .strip_prefix(root)?
                .to_string_lossy()
                .replace('\\', "/");
            let source = fs::read_to_string(&path).with_context(|| relative.clone())?;
            let mut lines = BTreeSet::new();
            (|input: ParseStream<'_>| policy.scan(input, &mut lines))
                .parse_str(&source)
                .map_err(|err| anyhow::anyhow!("{relative}: {err}"))?;
            for (index, line) in source.lines().enumerate() {
                let number = index + 1;
                if lines.contains(&number) && !ALLOWED.contains(&(relative.as_str(), line)) {
                    hits.insert(format!("{relative}:{number}: {line}"));
                }
            }
        }
    }
    Ok(())
}

struct Policy {
    filenames: Regex,
    config_context: Regex,
}

impl Policy {
    fn scan(&self, input: ParseStream<'_>, lines: &mut BTreeSet<usize>) -> syn::Result<()> {
        if input
            .call(Attribute::parse_inner)?
            .iter()
            .any(test_attribute)
        {
            input.parse::<proc_macro2::TokenStream>()?;
            return Ok(());
        }
        while !input.is_empty() {
            if input.peek(Token![#]) {
                let ahead = input.fork();
                if ahead
                    .call(Attribute::parse_outer)
                    .is_ok_and(|attrs| attrs.iter().any(test_attribute))
                    && ahead.parse::<Item>().is_ok()
                {
                    input.advance_to(&ahead);
                    continue;
                }
            }
            match input.parse::<TokenTree>()? {
                TokenTree::Group(group) => {
                    (|input: ParseStream<'_>| self.scan(input, lines)).parse2(group.stream())?;
                }
                TokenTree::Literal(literal) => self.check_literal(literal, lines),
                _ => {}
            }
        }
        Ok(())
    }

    fn check_literal(&self, literal: Literal, lines: &mut BTreeSet<usize>) {
        let start = literal.span().start().line;
        let spelling = literal.to_string();
        let value = match syn::parse2(proc_macro2::TokenStream::from(TokenTree::Literal(literal))) {
            Ok(Lit::Str(lit)) => lit.value(),
            Ok(Lit::ByteStr(lit)) => String::from_utf8_lossy(&lit.value()).into_owned(),
            Ok(Lit::CStr(lit)) => lit.value().to_string_lossy().into_owned(),
            _ => return,
        };
        for name in self.filenames.find_iter(&value).filter(|name| {
            let is_path_char = |ch: char| ch.is_alphanumeric() || matches!(ch, '.' | '_' | '-');
            !value[..name.start()].ends_with(is_path_char)
                && !value[name.end()..].starts_with(is_path_char)
                && (name.as_str() != "config.json" || self.config_context.is_match(&value))
        }) {
            let mut found = false;
            for (offset, line) in spelling.lines().enumerate() {
                if line.contains(name.as_str()) {
                    lines.insert(start + offset);
                    found = true;
                }
            }
            if !found {
                // An escaped filename may only exist in the decoded value.
                lines.insert(start);
            }
        }
    }
}

fn test_attribute(attr: &Attribute) -> bool {
    attr.path().is_ident("test")
        || attr.path().is_ident("cfg")
            && attr
                .parse_args::<Meta>()
                .is_ok_and(|meta| requires_test(&meta))
}

fn requires_test(meta: &Meta) -> bool {
    match meta {
        Meta::Path(path) => path.is_ident("test"),
        Meta::List(list) if list.path.is_ident("all") => list
            .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            .is_ok_and(|parts| parts.iter().any(requires_test)),
        _ => false,
    }
}
