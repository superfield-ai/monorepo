//! The normalization layer: the bounded views of one input that a match may be
//! found in, each one carrying the raw byte span every view byte came from.
//!
//! ADR 0006 lists the forms to normalize: base64, hex, percent encodings, JSON
//! escapes and bounded whitespace splits, to a depth of two and at most four
//! times the input in expanded bytes. The depth is spent as "remove the
//! whitespace, then decode once". Nothing decodes a decoding.
//!
//! Every view keeps two maps, `start[i]` and `end[i]`, so a hit on
//! `bytes[a..b]` becomes the input span `start[a]..end[b - 1]` exactly, even
//! when the view is a decoding of a whitespace-stripped stretch of the input.
//! The monitor turns that span into a position in the log, so the span has to
//! be the real one and not an approximation of it.

use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use base64::Engine as _;

/// How the bytes a match was found in were written in the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Encoding {
    /// The bytes as the workload printed them.
    Raw,
    /// The bytes with ASCII whitespace removed: a secret cut by a newline.
    Split,
    Base64,
    Base64Url,
    Hex,
    Percent,
    JsonEscape,
}

impl Encoding {
    pub fn name(self) -> &'static str {
        match self {
            Encoding::Raw => "raw",
            Encoding::Split => "split",
            Encoding::Base64 => "base64",
            Encoding::Base64Url => "base64url",
            Encoding::Hex => "hex",
            Encoding::Percent => "percent",
            Encoding::JsonEscape => "json-escape",
        }
    }
}

/// One normalized view of the input, with the span mapping back to it.
#[derive(Debug, Clone)]
pub struct View {
    pub bytes: Vec<u8>,
    /// Input offset of the first byte that produced `bytes[i]`.
    pub start: Vec<u32>,
    /// Input offset one past the last byte that produced `bytes[i]`.
    pub end: Vec<u32>,
    pub encoding: Encoding,
}

impl View {
    /// The input span of `bytes[a..b]`: offset and length. An empty range maps
    /// to the offset `a` starts at and length zero.
    pub fn span(&self, a: usize, b: usize) -> (u64, u64) {
        if b <= a || a >= self.bytes.len() {
            let at = self.start.get(a).copied().unwrap_or(0);
            return (u64::from(at), 0);
        }
        let b = b.min(self.bytes.len());
        let from = u64::from(self.start[a]);
        let to = u64::from(self.end[b - 1]);
        (from, to.saturating_sub(from))
    }

    /// The view of the input as it stands, mapping each byte to itself.
    pub fn identity(input: &[u8]) -> View {
        View {
            bytes: input.to_vec(),
            start: (0..input.len() as u32).collect(),
            end: (1..=input.len() as u32).collect(),
            encoding: Encoding::Raw,
        }
    }

    /// The same bytes with every ASCII whitespace byte dropped. `None` when the
    /// input holds no whitespace, so the caller does not scan the input twice.
    pub fn despaced(input: &[u8]) -> Option<View> {
        if !input.iter().any(|b| b.is_ascii_whitespace()) {
            return None;
        }
        let mut v = View {
            bytes: Vec::with_capacity(input.len()),
            start: Vec::with_capacity(input.len()),
            end: Vec::with_capacity(input.len()),
            encoding: Encoding::Split,
        };
        for (i, b) in input.iter().enumerate() {
            if b.is_ascii_whitespace() {
                continue;
            }
            v.bytes.push(*b);
            v.start.push(i as u32);
            v.end.push(i as u32 + 1);
        }
        Some(v)
    }

    fn slice(&self, from: usize, to: usize) -> (&[u8], &[u32], &[u32]) {
        (
            &self.bytes[from..to],
            &self.start[from..to],
            &self.end[from..to],
        )
    }
}

// SCOUT(ccsd-monitor-tail-policy-signature-and-wipes) EDIT: a candidate run stops at a space, quote or colon, and
// decodings() decodes one candidate at a time, so the JSON arm of the escape decoder never sees `\"` or a space inside a
// run. Unescape the whole record first (new `View::json_unescaped`) or document the limit.
/// A byte an encoded secret can be made of. `=` is not one: far more often it
/// separates a name from its value than it pads base64, so a candidate ends at
/// the first `=` and the run of `=` after it is taken as padding.
pub fn body_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'+' | b'/' | b'.' | b'%' | b'\\')
}

/// A maximal run of [`body_byte`] in a view: `(from, to, padding)`, where
/// `padding` is how many `=` bytes follow it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Candidate {
    pub from: usize,
    pub to: usize,
    pub padding: usize,
}

impl Candidate {
    pub fn len(&self) -> usize {
        self.to - self.from
    }

    pub fn is_empty(&self) -> bool {
        self.to == self.from
    }
}

/// Every maximal body-byte run of `view`, longest first is not promised: they
/// come in view order. Runs shorter than `min` or longer than `max` are left
/// out, and an over-long one is reported through `oversize` so the caller can
/// declare the coverage it does not have.
pub fn candidates(
    view: &View,
    min: usize,
    max: usize,
    oversize: &mut Vec<(u64, u64)>,
) -> Vec<Candidate> {
    let mut out = Vec::new();
    let n = view.bytes.len();
    let mut i = 0;
    while i < n {
        if !body_byte(view.bytes[i]) {
            i += 1;
            continue;
        }
        let from = i;
        while i < n && body_byte(view.bytes[i]) {
            i += 1;
        }
        let to = i;
        let mut padding = 0;
        while i < n && view.bytes[i] == b'=' {
            padding += 1;
            i += 1;
        }
        let len = to - from;
        if len > max {
            let (at, l) = view.span(from, to);
            oversize.push((at, l));
            continue;
        }
        if len >= min {
            out.push(Candidate { from, to, padding });
        }
    }
    out
}

/// What one decoding attempt costs and produces. The caller holds the
/// expansion budget of ADR 0006 and stops when it is spent.
pub struct Budget {
    left: usize,
    pub capped: bool,
}

impl Budget {
    /// `input` bytes times the ADR's expansion factor.
    pub fn new(input: usize, factor: usize) -> Budget {
        Budget {
            left: input.saturating_mul(factor),
            capped: false,
        }
    }

    fn take(&mut self, bytes: usize) -> bool {
        if bytes > self.left {
            self.capped = true;
            return false;
        }
        self.left -= bytes;
        true
    }
}

/// Every decoding of `c` inside `view` that produced at least `min` bytes.
/// The whitespace-split view is decoded too, which is the second step of the
/// ADR's depth of two; a decoding is never decoded again.
pub fn decodings(view: &View, c: Candidate, min: usize, budget: &mut Budget) -> Vec<View> {
    let (src, s, e) = view.slice(c.from, c.to);
    let mut out = Vec::new();
    let mut push = |v: Option<View>, budget: &mut Budget| {
        if let Some(v) = v {
            if v.bytes.len() >= min && budget.take(v.bytes.len()) {
                out.push(v);
            }
        }
    };
    push(decode_hex(src, s, e), budget);
    push(decode_percent(src, s, e), budget);
    push(decode_json(src, s, e), budget);
    // base64 at each of the four bit alignments: an encoded secret inside a
    // longer token starts on a quad boundary of its own, not of the token.
    for skip in 0..4usize {
        if skip >= src.len() {
            break;
        }
        for enc in [Encoding::Base64, Encoding::Base64Url] {
            push(
                decode_base64(&src[skip..], &s[skip..], &e[skip..], enc, c.padding),
                budget,
            );
        }
        if budget.capped {
            break;
        }
    }
    out
}

/// One base64 reading of a candidate, with the span of every decoded byte.
///
/// Two attempts: the unpadded alphabet over the bytes as they stand, because
/// the candidate stops before any `=`; and, when the log did hold padding, the
/// padded alphabet over the bytes with that padding put back. A decoded byte
/// comes from the quad at `4 * (i / 3)`, so its span is that quad's span, which
/// is the stretch of the log a redactor would have to cover.
fn decode_base64(
    src: &[u8],
    s: &[u32],
    e: &[u32],
    encoding: Encoding,
    padding: usize,
) -> Option<View> {
    if src.len() < 4 {
        return None;
    }
    let url = encoding == Encoding::Base64Url;
    let bytes = {
        let no_pad = if url {
            &URL_SAFE_NO_PAD
        } else {
            &STANDARD_NO_PAD
        };
        match no_pad.decode(src) {
            Ok(b) => Some(b),
            Err(_) if padding > 0 => {
                let mut with_pad = src.to_vec();
                with_pad.extend(vec![b'='; padding]);
                let pad = if url { &URL_SAFE } else { &STANDARD };
                pad.decode(&with_pad).ok()
            }
            Err(_) => None,
        }
    }?;
    let mut view = View {
        start: Vec::with_capacity(bytes.len()),
        end: Vec::with_capacity(bytes.len()),
        bytes,
        encoding,
    };
    for i in 0..view.bytes.len() {
        let q = 4 * (i / 3);
        if q >= src.len() {
            break;
        }
        let last = (q + 3).min(src.len() - 1);
        view.start.push(s[q]);
        view.end.push(e[last]);
    }
    view.bytes.truncate(view.start.len());
    Some(view)
}

fn decode_hex(src: &[u8], s: &[u32], e: &[u32]) -> Option<View> {
    if src.len() < 2 || !src.iter().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let pairs = src.len() / 2;
    let mut view = View {
        bytes: Vec::with_capacity(pairs),
        start: Vec::with_capacity(pairs),
        end: Vec::with_capacity(pairs),
        encoding: Encoding::Hex,
    };
    for i in 0..pairs {
        let hi = nibble(src[2 * i])?;
        let lo = nibble(src[2 * i + 1])?;
        view.bytes.push(hi << 4 | lo);
        view.start.push(s[2 * i]);
        view.end.push(e[2 * i + 1]);
    }
    Some(view)
}

fn nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn decode_percent(src: &[u8], s: &[u32], e: &[u32]) -> Option<View> {
    if !src.contains(&b'%') {
        return None;
    }
    let mut view = View {
        bytes: Vec::with_capacity(src.len()),
        start: Vec::with_capacity(src.len()),
        end: Vec::with_capacity(src.len()),
        encoding: Encoding::Percent,
    };
    let mut i = 0;
    while i < src.len() {
        if src[i] == b'%' && i + 2 < src.len() {
            if let (Some(hi), Some(lo)) = (nibble(src[i + 1]), nibble(src[i + 2])) {
                view.bytes.push(hi << 4 | lo);
                view.start.push(s[i]);
                view.end.push(e[i + 2]);
                i += 3;
                continue;
            }
        }
        view.bytes.push(src[i]);
        view.start.push(s[i]);
        view.end.push(e[i]);
        i += 1;
    }
    Some(view)
}

/// JSON string escapes. Only the ASCII ones a credential survives: a `\uXXXX`
/// above 0x7f is not decoded, because the byte sequence it stands for depends
/// on an encoding this layer does not know.
fn decode_json(src: &[u8], s: &[u32], e: &[u32]) -> Option<View> {
    if !src.contains(&b'\\') {
        return None;
    }
    let mut view = View {
        bytes: Vec::with_capacity(src.len()),
        start: Vec::with_capacity(src.len()),
        end: Vec::with_capacity(src.len()),
        encoding: Encoding::JsonEscape,
    };
    let mut i = 0;
    while i < src.len() {
        if src[i] == b'\\' && i + 1 < src.len() {
            let (plain, width) = match src[i + 1] {
                b'n' => (Some(b'\n'), 2),
                b't' => (Some(b'\t'), 2),
                b'r' => (Some(b'\r'), 2),
                b'b' => (Some(0x08), 2),
                b'f' => (Some(0x0c), 2),
                b'"' => (Some(b'"'), 2),
                b'\\' => (Some(b'\\'), 2),
                b'/' => (Some(b'/'), 2),
                b'u' if i + 5 < src.len() => {
                    let hex = [
                        nibble(src[i + 2]),
                        nibble(src[i + 3]),
                        nibble(src[i + 4]),
                        nibble(src[i + 5]),
                    ];
                    match hex {
                        [Some(0), Some(0), Some(h), Some(l)] if h < 8 => (Some(h << 4 | l), 6),
                        _ => (None, 0),
                    }
                }
                _ => (None, 0),
            };
            if let Some(b) = plain {
                view.bytes.push(b);
                view.start.push(s[i]);
                view.end.push(e[i + width - 1]);
                i += width;
                continue;
            }
        }
        view.bytes.push(src[i]);
        view.start.push(s[i]);
        view.end.push(e[i]);
        i += 1;
    }
    Some(view)
}
