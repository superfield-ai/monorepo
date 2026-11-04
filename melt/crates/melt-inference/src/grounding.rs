//! Quote grounding: is each quote the model returned a word-for-word substring of the source document?
//!
//! One normalization is applied, identically, to the source and to every quote: each run of Unicode whitespace
//! (`char::is_whitespace`) becomes one space, and leading and trailing whitespace is trimmed. Nothing else is folded.
//! Case, punctuation, curly versus straight quotes and Unicode composition forms all stay significant, so a changed
//! word, a changed case or a smart-quote swap is ungrounded. A looser rule would let an altered quote pass as
//! evidence.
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
    /// The normalized quote is not a substring of the normalized source.
    NotFound,
    /// The quote is empty after normalization.
    Empty,
    /// The pointer selects something that is not a string (nor an array of them).
    NotAString,
    /// The pointer selects nothing in the output.
    PointerMissing,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GroundingEntry {
    /// `offset` is the byte offset of the quote in the normalized source.
    Grounded { pointer: JsonPointer, offset: usize },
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
            GroundingEntry::Grounded { pointer, offset } => f
                .debug_struct("Grounded")
                .field("pointer", pointer)
                .field("offset", offset)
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
            GroundingEntry::Grounded { pointer, .. } | GroundingEntry::Ungrounded { pointer, .. } => {
                pointer
            }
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

/// Collapse every run of Unicode whitespace to one space and trim both ends. Nothing else changes.
pub fn normalize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut pending_space = false;
    for c in s.chars() {
        if c.is_whitespace() {
            pending_space = !out.is_empty();
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(c);
        }
    }
    out
}

fn check_one(source: &str, pointer: JsonPointer, value: &Value, out: &mut Vec<GroundingEntry>) {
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
                match source.find(&q) {
                    Some(offset) => GroundingEntry::Grounded { pointer, offset },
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
    let normalized = normalize(source);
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
