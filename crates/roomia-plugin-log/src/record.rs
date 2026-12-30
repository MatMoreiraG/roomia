//! The record type and the hash chain (design section 7).

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// What a record is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Call,
    Export,
    Grant,
    Revoke,
    Load,
    Refuse,
    Limit,
    Quarantine,
    Anchor,
}

/// How a call was decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Decision {
    Allowed,
    Denied,
    AskedYes,
    AskedNo,
    AskedSession,
    Unavailable,
}

/// One line of `ID.jsonl`. The field order is part of the hash input: do not reorder.
///
/// `installed` is set on the first record only: it holds the install time that seeds the
/// chain (`prev` of record 1 is `SHA-256("roomia-plugin-log:" + id + ":" + installed)`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub seq: u64,
    pub at: String,
    pub plugin: String,
    pub version: String,
    pub module: String,
    pub kind: Kind,
    pub call: String,
    pub decision: Option<Decision>,
    pub args: String,
    pub args_sha256: String,
    pub result: String,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub micros: u64,
    pub fuel: u64,
    pub installed: Option<String>,
    pub prev: String,
    pub hash: String,
}

/// The record without `hash`, borrowed, in the same order: its `serde_json` output is the
/// canonical form.
#[derive(Serialize)]
struct Body<'a> {
    seq: u64,
    at: &'a str,
    plugin: &'a str,
    version: &'a str,
    module: &'a str,
    kind: Kind,
    call: &'a str,
    decision: Option<Decision>,
    args: &'a str,
    args_sha256: &'a str,
    result: &'a str,
    bytes_in: u64,
    bytes_out: u64,
    micros: u64,
    fuel: u64,
    installed: Option<&'a str>,
    prev: &'a str,
}

impl Record {
    /// Compact `serde_json` of every field but `hash`, in declaration order.
    pub fn canonical(&self) -> Vec<u8> {
        let body = Body {
            seq: self.seq,
            at: &self.at,
            plugin: &self.plugin,
            version: &self.version,
            module: &self.module,
            kind: self.kind,
            call: &self.call,
            decision: self.decision,
            args: &self.args,
            args_sha256: &self.args_sha256,
            result: &self.result,
            bytes_in: self.bytes_in,
            bytes_out: self.bytes_out,
            micros: self.micros,
            fuel: self.fuel,
            installed: self.installed.as_deref(),
            prev: &self.prev,
        };
        serde_json::to_vec(&body).expect("record body serializes")
    }

    /// `SHA-256(prev_bytes || canonical)`, hex. `None` when `prev` is not 64 hex digits.
    pub fn compute_hash(&self) -> Option<String> {
        chain_hash(&self.prev, &self.canonical())
    }

    /// The stored line, newline included.
    pub fn to_line(&self) -> String {
        let mut line = serde_json::to_string(self).expect("record serializes");
        line.push('\n');
        line
    }
}

/// What the broker hands the writer; the writer adds `seq`, `at`, the plugin identity and the chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub kind: Kind,
    pub call: String,
    pub decision: Option<Decision>,
    pub args: String,
    pub args_sha256: String,
    pub result: String,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub micros: u64,
    pub fuel: u64,
    /// Time of the event; the writer uses the current time when `None`.
    pub at: Option<DateTime<Utc>>,
}

impl Entry {
    /// An entry with empty arguments and result `ok`.
    pub fn new(kind: Kind, call: impl Into<String>) -> Self {
        Self {
            kind,
            call: call.into(),
            decision: None,
            args: String::new(),
            args_sha256: sha256_hex(b""),
            result: "ok".to_string(),
            bytes_in: 0,
            bytes_out: 0,
            micros: 0,
            fuel: 0,
            at: None,
        }
    }

    pub fn decision(mut self, decision: Decision) -> Self {
        self.decision = Some(decision);
        self
    }

    /// The short summary, and the full argument bytes whose SHA-256 is stored.
    pub fn args(mut self, summary: impl Into<String>, full: &[u8]) -> Self {
        self.args = summary.into();
        self.args_sha256 = sha256_hex(full);
        self
    }

    pub fn result(mut self, result: impl Into<String>) -> Self {
        self.result = result.into();
        self
    }

    pub fn bytes(mut self, bytes_in: u64, bytes_out: u64) -> Self {
        self.bytes_in = bytes_in;
        self.bytes_out = bytes_out;
        self
    }

    pub fn micros(mut self, micros: u64) -> Self {
        self.micros = micros;
        self
    }

    pub fn fuel(mut self, fuel: u64) -> Self {
        self.fuel = fuel;
        self
    }

    /// A time that was read a moment ago. The writer does not compare it with the clock.
    pub fn at(mut self, at: DateTime<Utc>) -> Self {
        self.at = Some(at);
        self
    }
}

/// RFC 3339 UTC with milliseconds, as stored in `at`.
pub fn format_time(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// The `prev` of record 1.
pub fn genesis(id: &str, installed: &str) -> String {
    sha256_hex(format!("roomia-plugin-log:{id}:{installed}").as_bytes())
}

/// `SHA-256(prev_bytes || bytes)`, hex. `None` when `prev_hex` is not 64 hex digits.
pub fn chain_hash(prev_hex: &str, bytes: &[u8]) -> Option<String> {
    let prev = hex_decode32(prev_hex)?;
    let mut hasher = Sha256::new();
    hasher.update(prev);
    hasher.update(bytes);
    Some(hex(&hasher.finalize()))
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 0xf) as usize] as char);
    }
    out
}

/// Lowercase hex only, so a hash has exactly one spelling.
pub(crate) fn hex_decode32(text: &str) -> Option<[u8; 32]> {
    let bytes = text.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let digit = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    let mut out = [0u8; 32];
    for (i, pair) in bytes.chunks(2).enumerate() {
        out[i] = (digit(pair[0])? << 4) | digit(pair[1])?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_keeps_field_order_and_has_no_spaces() {
        let record = Record {
            seq: 1,
            at: "2026-12-12T10:00:00.000Z".into(),
            plugin: "hello".into(),
            version: "0.1.0".into(),
            module: "m".into(),
            kind: Kind::Call,
            call: "net.fetch".into(),
            decision: Some(Decision::AskedYes),
            args: "GET example.org /".into(),
            args_sha256: sha256_hex(b""),
            result: "ok".into(),
            bytes_in: 1,
            bytes_out: 2,
            micros: 3,
            fuel: 4,
            installed: None,
            prev: genesis("hello", "x"),
            hash: String::new(),
        };
        let text = String::from_utf8(record.canonical()).unwrap();
        assert!(text.starts_with(r#"{"seq":1,"at":"#));
        assert!(text.contains(r#""decision":"asked-yes""#));
        assert!(text.ends_with(&format!(r#""prev":"{}"}}"#, record.prev)));
        assert!(!text.contains("hash\""));
        assert!(!text.contains(", "));
    }

    #[test]
    fn hex_round_trip_rejects_uppercase() {
        let h = sha256_hex(b"abc");
        assert_eq!(hex(&hex_decode32(&h).unwrap()), h);
        assert!(hex_decode32(&h.to_uppercase()).is_none());
        assert!(hex_decode32("00").is_none());
    }
}
