//! Quote grounding: is each quote the model returned a word-for-word substring of the source document?
//!
//! One fold is applied, identically, to the source and to every quote ([`normalize`]): each Latin ligature U+FB00 to
//! U+FB06 becomes its plain letters (ff, fi, fl, ffi, ffl, st, st), and every Unicode whitespace character
//! (`char::is_whitespace`) is removed. A PDF text layer often keeps ligatures and breaks lines where a model writes a
//! space or none, so both sides are folded before the search. Nothing else is folded. Case, punctuation, curly versus
//! straight quotes and Unicode composition forms all stay significant, so a changed word, a changed case, a changed
//! accent or a smart-quote swap is ungrounded. A looser rule would let an altered quote pass as evidence.
//!
//! A grounded quote is reported as the byte range of the matched passage in the source the caller passed, not in the
//! folded text: the fold keeps, for each byte it writes, the offset of the source character it came from. A match
//! that starts or ends inside a ligature covers the whole ligature.
//!
//! The check is a pure function. It never rewrites the output and never drops a failing quote: every pointer gets
//! an entry, and the caller decides what an ungrounded quote means.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::InferenceError;

/// An RFC 6901 JSON pointer, such as `/findings/0/quote`. The empty pointer names the whole document.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct JsonPointer(String);

impl JsonPointer {
    pub fn new(pointer: impl Into<String>) -> Result<JsonPointer, InferenceError> {
        let p = pointer.into();
        if p.is_empty() || p.starts_with('/') {
            Ok(JsonPointer(p))
        } else {
            Err(InferenceError::InvalidRequest(format!(
                "JSON pointer {p:?} must be empty or start with /"
            )))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn child(&self, index: usize) -> JsonPointer {
        JsonPointer(format!("{}/{index}", self.0))
    }
}

impl TryFrom<String> for JsonPointer {
    type Error = String;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        JsonPointer::new(s).map_err(|e| e.to_string())
    }
}

impl From<JsonPointer> for String {
    fn from(p: JsonPointer) -> String {
        p.0
    }
}

impl fmt::Display for JsonPointer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Why a quote is not grounded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UngroundedReason {
    /// The folded quote is not a substring of the folded source.
    NotFound,
    /// The quote is empty after folding.
    Empty,
    /// The pointer selects something that is not a string (nor an array of them).
    NotAString,
    /// The pointer selects nothing in the output.
    PointerMissing,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GroundingEntry {
    /// `source[offset..end]` is the matched passage in the source the caller passed.
    Grounded {
        pointer: JsonPointer,
        offset: usize,
        end: usize,
    },
    /// `quote` is the text that failed: the string as the model wrote it, the JSON of a non-string, or empty when
    /// the pointer selects nothing.
    Ungrounded {
        pointer: JsonPointer,
        quote: String,
        reason: UngroundedReason,
    },
}

/// `Debug` shows the length of a failing quote, never its text: a quote is document text.
impl fmt::Debug for GroundingEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GroundingEntry::Grounded {
                pointer,
                offset,
                end,
            } => f
                .debug_struct("Grounded")
                .field("pointer", pointer)
                .field("offset", offset)
                .field("end", end)
                .finish(),
            GroundingEntry::Ungrounded {
                pointer,
                quote,
                reason,
            } => f
                .debug_struct("Ungrounded")
                .field("pointer", pointer)
                .field("quote_bytes", &quote.len())
                .field("reason", reason)
                .finish(),
        }
    }
}

impl GroundingEntry {
    pub fn pointer(&self) -> &JsonPointer {
        match self {
            GroundingEntry::Grounded { pointer, .. }
            | GroundingEntry::Ungrounded { pointer, .. } => pointer,
        }
    }

    pub fn is_grounded(&self) -> bool {
        matches!(self, GroundingEntry::Grounded { .. })
    }
}

/// One entry per string checked, in pointer order. An array pointer contributes one entry per element.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroundingReport {
    pub entries: Vec<GroundingEntry>,
}

impl GroundingReport {
    pub fn all_grounded(&self) -> bool {
        self.entries.iter().all(GroundingEntry::is_grounded)
    }

    pub fn ungrounded(&self) -> impl Iterator<Item = &GroundingEntry> {
        self.entries.iter().filter(|e| !e.is_grounded())
    }
}

/// The plain letters of a Latin ligature U+FB00 to U+FB06, or `None` for any other character.
fn ligature(c: char) -> Option<&'static str> {
    Some(match c {
        '\u{FB00}' => "ff",
        '\u{FB01}' => "fi",
        '\u{FB02}' => "fl",
        '\u{FB03}' => "ffi",
        '\u{FB04}' => "ffl",
        '\u{FB05}' | '\u{FB06}' => "st",
        _ => return None,
    })
}

/// The folded text of `s`, and for each byte of it the byte offset in `s` of the character it came from.
fn fold(s: &str) -> (String, Vec<usize>) {
    let mut key = String::with_capacity(s.len());
    let mut from = Vec::with_capacity(s.len());
    for (i, c) in s.char_indices() {
        if c.is_whitespace() {
            continue;
        }
        match ligature(c) {
            Some(letters) => key.push_str(letters),
            None => key.push(c),
        }
        from.resize(key.len(), i);
    }
    (key, from)
}

/// The key grounding compares: each Latin ligature U+FB00 to U+FB06 becomes its plain letters, and every Unicode
/// whitespace character is removed. Nothing else changes.
pub fn normalize(s: &str) -> String {
    fold(s).0
}

/// The source folded once for every quote, with the map back to the caller's bytes.
struct Folded<'a> {
    source: &'a str,
    key: String,
    from: Vec<usize>,
}

impl Folded<'_> {
    /// The byte range in the caller's source of the folded bytes `at..at + len`. A range that starts or ends inside
    /// a ligature's letters widens to the whole ligature.
    fn range(&self, at: usize, len: usize) -> (usize, usize) {
        let last = self.from[at + len - 1];
        let width = self.source[last..].chars().next().map_or(0, char::len_utf8);
        (self.from[at], last + width)
    }
}

fn check_one(
    source: &Folded<'_>,
    pointer: JsonPointer,
    value: &Value,
    out: &mut Vec<GroundingEntry>,
) {
    match value {
        Value::String(quote) => {
            let q = normalize(quote);
            let entry = if q.is_empty() {
                GroundingEntry::Ungrounded {
                    pointer,
                    quote: quote.clone(),
                    reason: UngroundedReason::Empty,
                }
            } else {
                match source.key.find(&q) {
                    Some(at) => {
                        let (offset, end) = source.range(at, q.len());
                        GroundingEntry::Grounded {
                            pointer,
                            offset,
                            end,
                        }
                    }
                    None => GroundingEntry::Ungrounded {
                        pointer,
                        quote: quote.clone(),
                        reason: UngroundedReason::NotFound,
                    },
                }
            };
            out.push(entry);
        }
        other => out.push(GroundingEntry::Ungrounded {
            pointer,
            quote: other.to_string(),
            reason: UngroundedReason::NotAString,
        }),
    }
}

/// Check every quote the pointers select against `source`. A pointer that selects an array checks each element and
/// reports it under its own indexed pointer (`/quotes/0`, `/quotes/1`).
pub fn check_quotes(source: &str, output: &Value, quote_paths: &[JsonPointer]) -> GroundingReport {
    let (key, from) = fold(source);
    let normalized = Folded { source, key, from };
    let mut entries = Vec::new();
    for p in quote_paths {
        match output.pointer(p.as_str()) {
            None => entries.push(GroundingEntry::Ungrounded {
                pointer: p.clone(),
                quote: String::new(),
                reason: UngroundedReason::PointerMissing,
            }),
            Some(Value::Array(items)) => {
                for (i, item) in items.iter().enumerate() {
                    check_one(&normalized, p.child(i), item, &mut entries);
                }
            }
            Some(v) => check_one(&normalized, p.clone(), v, &mut entries),
        }
    }
    GroundingReport { entries }
}
