//! Filters for structured log records.
//!
//! A query is a list of conditions joined by `and`:
//!
//! ```text
//! level>=warn and service="billing api" and latency>1.5s and message~timeout
//! ```
//!
//! Fields and operators:
//!
//! - `level` with `= != < <= > >=`, compared by severity
//!   (`trace < debug < info < warn < error`).
//! - `service` with `= !=`, exact match.
//! - `message` with `=` (exact) and `~` (contains).
//! - `latency` with `= != < <= > >=`, a whole number of milliseconds or a
//!   number with an `ms` or `s` suffix (`250`, `250ms`, `1.5s`).
//!
//! Values are bare words or double-quoted strings with `\"` and `\\` escapes.

mod lexer;

use lexer::{Lexer, Token, TokenKind};
use std::fmt;

/// Severity of a record, ordered from least to most severe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
}

impl Level {
    fn parse(text: &str) -> Option<Level> {
        match text {
            "trace" => Some(Level::Trace),
            "debug" => Some(Level::Debug),
            "info" => Some(Level::Info),
            "warn" => Some(Level::Warn),
            "error" => Some(Level::Error),
            _ => None,
        }
    }
}

/// One log record.
#[derive(Debug, Clone)]
pub struct Record {
    pub level: Level,
    pub service: String,
    pub message: String,
    pub latency_ms: u64,
}

/// A query that failed to parse. `pos` is the byte offset where the
/// offending token starts, or the input length when the input ended early.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub pos: usize,
    pub message: String,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "at byte {}: {}", self.pos, self.message)
    }
}

impl std::error::Error for ParseError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Contains,
}

impl Op {
    fn compare<T: Ord>(self, left: T, right: T) -> bool {
        match self {
            Op::Eq => left == right,
            Op::Ne => left != right,
            Op::Lt => left < right,
            Op::Le => left <= right,
            Op::Gt => left > right,
            Op::Ge => left >= right,
            Op::Contains => false,
        }
    }
}

#[derive(Debug, Clone)]
enum Condition {
    Level(Op, Level),
    Service(Op, String),
    Message(Op, String),
    Latency(Op, u64),
}

impl Condition {
    fn matches(&self, record: &Record) -> bool {
        match self {
            Condition::Level(op, level) => op.compare(record.level, *level),
            Condition::Service(op, service) => op.compare(record.service.as_str(), service),
            Condition::Message(Op::Contains, text) => record.message.contains(text.as_str()),
            Condition::Message(op, text) => op.compare(record.message.as_str(), text),
            Condition::Latency(op, ms) => op.compare(record.latency_ms, *ms),
        }
    }
}

/// A parsed query.
#[derive(Debug, Clone)]
pub struct Query {
    conditions: Vec<Condition>,
}

impl Query {
    /// Parses a query.
    pub fn parse(input: &str) -> Result<Query, ParseError> {
        let mut parser = Parser {
            lexer: Lexer::new(input),
            peeked: None,
        };
        let mut conditions = vec![parser.condition()?];
        loop {
            let token = parser.next()?;
            match token.kind {
                TokenKind::End => break,
                TokenKind::Word(ref word) if word == "and" => {
                    conditions.push(parser.condition()?);
                }
                _ => return Err(error(token.pos, "expected 'and'")),
            }
        }
        Ok(Query { conditions })
    }

    /// Whether the record satisfies every condition.
    pub fn matches(&self, record: &Record) -> bool {
        self.conditions.iter().all(|condition| condition.matches(record))
    }
}

fn error(pos: usize, message: &str) -> ParseError {
    ParseError {
        pos,
        message: message.to_string(),
    }
}

struct Parser<'a> {
    lexer: Lexer<'a>,
    peeked: Option<Token>,
}

impl Parser<'_> {
    fn next(&mut self) -> Result<Token, ParseError> {
        match self.peeked.take() {
            Some(token) => Ok(token),
            None => self.lexer.next_token(),
        }
    }

    fn condition(&mut self) -> Result<Condition, ParseError> {
        let field = self.next()?;
        let name = match field.kind {
            TokenKind::Word(name) => name,
            TokenKind::End => return Err(error(field.pos, "expected a condition")),
            _ => return Err(error(field.pos, "expected a field name")),
        };
        let op_token = self.next()?;
        let op = match op_token.kind {
            TokenKind::Op(op) => op,
            _ => return Err(error(op_token.pos, "expected an operator")),
        };
        let value = self.next()?;
        let value_pos = value.pos;
        let text = match value.kind {
            TokenKind::Word(text) | TokenKind::Str(text) => text,
            _ => return Err(error(value_pos, "expected a value")),
        };
        let op = match op.as_str() {
            "=" => Op::Eq,
            "!=" => Op::Ne,
            "<" => Op::Lt,
            "<=" => Op::Le,
            ">" => Op::Gt,
            ">=" => Op::Ge,
            "~" => Op::Contains,
            _ => return Err(error(op_token.pos, "unknown operator")),
        };
        let ordered = !matches!(op, Op::Contains);
        let equality = matches!(op, Op::Eq | Op::Ne);
        match name.as_str() {
            "level" if ordered => Level::parse(&text)
                .map(|level| Condition::Level(op, level))
                .ok_or_else(|| error(value_pos, "unknown level")),
            "service" if equality => Ok(Condition::Service(op, text)),
            "message" if op == Op::Eq || op == Op::Contains => Ok(Condition::Message(op, text)),
            "latency" if ordered => parse_latency(&text)
                .map(|ms| Condition::Latency(op, ms))
                .ok_or_else(|| error(value_pos, "bad latency")),
            "level" | "service" | "message" | "latency" => {
                Err(error(op_token.pos, "operator not allowed for this field"))
            }
            _ => Err(error(field.pos, "unknown field")),
        }
    }
}

/// Parses `250`, `250ms` or `1.5s` into milliseconds. Fractions of a
/// millisecond are rounded down.
fn parse_latency(text: &str) -> Option<u64> {
    if let Some(number) = text.strip_suffix("ms") {
        return number.parse().ok();
    }
    if let Some(number) = text.strip_suffix('s') {
        let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
        if whole.is_empty() || !fraction.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let whole: u64 = whole.parse().ok()?;
        let mut millis = 0;
        for (i, digit) in fraction.bytes().take(3).enumerate() {
            millis += u64::from(digit - b'0') * 10u64.pow(2 - i as u32);
        }
        return whole.checked_mul(1000)?.checked_add(millis);
    }
    text.parse().ok()
}
