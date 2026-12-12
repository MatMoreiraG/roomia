//! Validate SPDX license expressions using the SPDX 3.0.1 grammar.

use std::{collections::HashSet, sync::LazyLock};

// SPDX License List 3.29.0, from https://github.com/spdx/license-list-data (CC0-1.0).
// The first group lists licenses and the second lists exceptions.
const IDENTIFIERS: &str = include_str!("spdx-identifiers.txt");
static CATALOG: LazyLock<[HashSet<&str>; 2]> = LazyLock::new(|| {
    let (licenses, exceptions) = IDENTIFIERS.split_once("\n\n").expect("SPDX list groups");
    [
        licenses
            .split_whitespace()
            .filter(|id| !id.ends_with('+'))
            .collect(),
        exceptions.split_whitespace().collect(),
    ]
});

pub fn valid(mut source: &str) -> bool {
    let mut depth = 0usize;
    let mut state = State::Expression;
    while let Some(token) = next_token(&mut source) {
        state = match (state, token) {
            (State::Expression, "(") => {
                depth += 1;
                State::Expression
            }
            (State::Expression, license)
                if listed(license.strip_suffix('+').unwrap_or(license), 0)
                    || reference(license, "LicenseRef-") =>
            {
                State::License
            }
            (State::License, "WITH" | "with") => State::Exception,
            (State::Exception, exception)
                if listed(exception, 1) || reference(exception, "AdditionRef-") =>
            {
                State::Complete
            }
            (State::License | State::Complete, "AND" | "and" | "OR" | "or") => State::Expression,
            (State::License | State::Complete, ")") if depth > 0 => {
                depth -= 1;
                State::Complete
            }
            _ => return false,
        };
    }
    depth == 0 && matches!(state, State::License | State::Complete)
}

enum State {
    Expression,
    License,
    Exception,
    Complete,
}

fn next_token<'a>(source: &mut &'a str) -> Option<&'a str> {
    let text = source.trim_start_matches([' ', '\t']);
    let end = match text.as_bytes().first()? {
        b'(' | b')' => 1,
        _ => text.find([' ', '\t', '(', ')']).unwrap_or(text.len()),
    };
    let (token, rest) = text.split_at(end);
    *source = rest;
    Some(token)
}

fn listed(id: &str, group: usize) -> bool {
    CATALOG[group].contains(id.to_ascii_lowercase().as_str())
}

fn reference(token: &str, prefix: &str) -> bool {
    let reference = match token.split_once(':') {
        Some((document, reference))
            if document.strip_prefix("DocumentRef-").is_some_and(id_string) =>
        {
            reference
        }
        Some(_) => return false,
        None => token,
    };
    reference.strip_prefix(prefix).is_some_and(id_string)
}

fn id_string(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.'))
}
