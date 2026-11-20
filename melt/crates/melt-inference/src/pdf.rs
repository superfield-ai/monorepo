//! PDF text extraction: turn the bytes of a PDF into the source text [`crate::grounding::check_quotes`] checks
//! quotes against.
//!
//! The parser is bought (`melt/docs/decisions.md`, 2026-11-05 and 2026-11-06, buy-versus-build step 5): `lopdf`
//! reads the file structure and maps each page's text operators through the font encodings and ToUnicode maps to
//! Unicode. Melt writes only the bounds and the refusals around it, because a PDF from a caller is untrusted input:
//!
//! 1. Size. More than [`PdfLimits::max_bytes`] is refused before any parsing ([`PdfError::TooLarge`]).
//! 2. Work. Before the parser sees the file, every Flate stream is inflated here into a budget of
//!    [`PdfLimits::max_inflated_bytes`]. A file that inflates past it is refused ([`PdfError::TooMuchContent`]). An
//!    LZW filter is refused by name ([`PdfError::UnsupportedFilter`]), because the parser inflates it without a
//!    bound and this check does not decode it.
//! 3. Encryption. A file that carries an encryption dictionary is refused ([`PdfError::Encrypted`]), even when its
//!    user password is empty. Melt keeps no PDF passwords.
//! 4. Pages. More than [`PdfLimits::max_pages`] page objects is refused ([`PdfError::TooManyPages`]).
//! 5. Time and faults. Parsing runs on its own thread with a large stack. A parser panic becomes
//!    [`PdfError::Malformed`]. A parse that outlives [`PdfLimits::timeout`] returns [`PdfError::TimedOut`]; the thread
//!    is left to finish on its own, inside the bounds above.
//! 6. Output. Text longer than [`PdfLimits::max_text_bytes`] is refused ([`PdfError::TooMuchContent`]). A file with
//!    pages and no text, such as a scan, is refused ([`PdfError::ImageOnly`]): grounding against an empty source would
//!    mark every quote ungrounded for a reason the caller cannot see.
//!
//! The text is returned as the parser lays it out, Latin ligatures (U+FB00 to U+FB06) included. `check_quotes` folds
//! the ligatures to plain letters and removes whitespace itself, on the source and on the quote, so a quote written
//! with plain letters grounds, and so does one that runs across a line break, with or without a space there. A line
//! placed by a positioning operator (`Td`, `TD`, `Tm`) gets no break, and the fold makes that harmless: the words on
//! either side are compared with no whitespace between them. Hyphenation at line ends and text drawn out of reading
//! order are not repaired: a quote across one is `NotFound`, the safe direction.
//! A font the parser cannot decode drops its own text and keeps the rest. When no text is left, the PDF is
//! `Malformed`, not `ImageOnly`.

use std::fmt;
use std::io::Read;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

/// The bounds one extraction runs under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PdfLimits {
    /// The largest PDF accepted, in bytes.
    pub max_bytes: usize,
    /// The most page objects accepted.
    pub max_pages: usize,
    /// The most bytes all Flate streams together may inflate to.
    pub max_inflated_bytes: usize,
    /// The longest text returned, in UTF-8 bytes.
    pub max_text_bytes: usize,
    /// How long parsing may run.
    pub timeout: Duration,
}

impl PdfLimits {
    /// 32 MiB in, 600 pages (the Messages API's per-request page limit for the largest context windows), 256 MiB
    /// inflated, 16 MiB of text, 60 seconds.
    pub const DEFAULT: PdfLimits = PdfLimits {
        max_bytes: 32 * 1024 * 1024,
        max_pages: 600,
        max_inflated_bytes: 256 * 1024 * 1024,
        max_text_bytes: 16 * 1024 * 1024,
        timeout: Duration::from_secs(60),
    };
}

impl Default for PdfLimits {
    fn default() -> Self {
        PdfLimits::DEFAULT
    }
}

/// Why a PDF yields no text. No variant carries document text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PdfError {
    /// The input is larger than `max_bytes`. Nothing was parsed.
    TooLarge { bytes: usize, limit: usize },
    /// The file carries an encryption dictionary.
    Encrypted,
    /// The bytes are not a PDF the parser can read. The reason is the parser's, or "the parser panicked".
    Malformed(String),
    /// The file has pages and none of them yields text, such as a scan.
    ImageOnly { pages: usize },
    /// More page objects than `max_pages`.
    TooManyPages { pages: usize, limit: usize },
    /// Inflated streams or extracted text pass their bound. `what` names which.
    TooMuchContent { what: &'static str, limit: usize },
    /// A stream filter this module cannot bound, by name.
    UnsupportedFilter(&'static str),
    /// Parsing ran past `timeout`.
    TimedOut { after: Duration },
}

impl fmt::Display for PdfError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PdfError::TooLarge { bytes, limit } => {
                write!(f, "the PDF is {bytes} bytes, over the limit of {limit}")
            }
            PdfError::Encrypted => {
                f.write_str("the PDF is encrypted; Melt does not open encrypted PDFs")
            }
            PdfError::Malformed(reason) => write!(f, "the PDF is malformed: {reason}"),
            PdfError::ImageOnly { pages } => {
                write!(
                    f,
                    "the PDF has {pages} page(s) and no extractable text; it is image-only"
                )
            }
            PdfError::TooManyPages { pages, limit } => {
                write!(f, "the PDF has {pages} pages, over the limit of {limit}")
            }
            PdfError::TooMuchContent { what, limit } => {
                write!(f, "the PDF's {what} pass the limit of {limit} bytes")
            }
            PdfError::UnsupportedFilter(name) => {
                write!(f, "the PDF uses the {name} filter, which Melt refuses")
            }
            PdfError::TimedOut { after } => write!(f, "parsing the PDF ran past {after:?}"),
        }
    }
}

impl std::error::Error for PdfError {}

/// Extract the text of `bytes` under `limits`, ready to pass to [`crate::grounding::check_quotes`] as the source.
pub fn extract_text(bytes: &[u8], limits: &PdfLimits) -> Result<String, PdfError> {
    if bytes.len() > limits.max_bytes {
        return Err(PdfError::TooLarge {
            bytes: bytes.len(),
            limit: limits.max_bytes,
        });
    }
    prescan(bytes, limits.max_inflated_bytes)?;

    let owned = bytes.to_vec();
    let lim = *limits;
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("melt-pdf-text".into())
        .stack_size(64 * 1024 * 1024)
        .spawn(move || {
            let result = std::panic::catch_unwind(|| parse(&owned, &lim))
                .unwrap_or_else(|_| Err(PdfError::Malformed("the parser panicked".into())));
            let _ = tx.send(result);
        })
        .map_err(|e| PdfError::Malformed(format!("could not start the parser thread: {e}")))?;
    match rx.recv_timeout(limits.timeout) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => Err(PdfError::TimedOut {
            after: limits.timeout,
        }),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            Err(PdfError::Malformed("the parser panicked".into()))
        }
    }
}

fn parse(bytes: &[u8], limits: &PdfLimits) -> Result<String, PdfError> {
    let doc = match lopdf::Document::load_mem(bytes) {
        Ok(doc) => doc,
        Err(
            lopdf::Error::Decryption(_)
            | lopdf::Error::InvalidPassword
            | lopdf::Error::AlreadyEncrypted,
        ) => return Err(PdfError::Encrypted),
        Err(e) => return Err(PdfError::Malformed(e.to_string())),
    };
    if doc.was_encrypted() || doc.is_encrypted() {
        return Err(PdfError::Encrypted);
    }
    let pages = doc.get_pages().len();
    if pages == 0 {
        return Err(PdfError::Malformed("the PDF has no pages".into()));
    }
    if pages > limits.max_pages {
        return Err(PdfError::TooManyPages {
            pages,
            limit: limits.max_pages,
        });
    }
    // lopdf repairs a damaged cross-reference table and skips a content stream it cannot find, so a truncated file
    // would read as pages with no text. A page that names a content stream the file lacks is malformed.
    let page_ids = doc.get_pages();
    for page_id in page_ids.values() {
        for content_id in doc.get_page_contents(*page_id) {
            if doc
                .get_object(content_id)
                .and_then(lopdf::Object::as_stream)
                .is_err()
            {
                return Err(PdfError::Malformed(
                    "a page names a content stream the file does not hold".into(),
                ));
            }
        }
    }
    let numbers: Vec<u32> = page_ids.into_keys().collect();
    let mut text = String::new();
    let mut first_error = None;
    for chunk in doc.extract_text_chunks_with_limit(&numbers, limits.max_inflated_bytes) {
        match chunk {
            Ok(part) => {
                text.push_str(&part);
                if text.len() > limits.max_text_bytes {
                    break;
                }
            }
            Err(lopdf::Error::Decompress(lopdf::DecompressError::MemoryLimitExceeded {
                ..
            })) => {
                return Err(PdfError::TooMuchContent {
                    what: "inflated streams",
                    limit: limits.max_inflated_bytes,
                });
            }
            Err(e) => {
                first_error.get_or_insert_with(|| e.to_string());
            }
        }
    }
    if text.len() > limits.max_text_bytes {
        return Err(PdfError::TooMuchContent {
            what: "extracted text",
            limit: limits.max_text_bytes,
        });
    }
    if text.trim().is_empty() {
        if let Some(reason) = first_error {
            return Err(PdfError::Malformed(reason));
        }
        return Err(PdfError::ImageOnly { pages });
    }
    Ok(text)
}

/// How deep a Flate stream may nest another (`/Filter [/FlateDecode /FlateDecode]`).
const MAX_NESTED_INFLATE: usize = 8;

/// Inflate every Flate stream into one shared budget, and refuse an LZW filter, before the parser runs. A stream is
/// found by its `stream` keyword; one that does not start with a zlib header is left to the parser, which does not
/// inflate it either.
fn prescan(bytes: &[u8], budget: usize) -> Result<(), PdfError> {
    refuse_lzw(bytes)?;
    let mut remaining = budget;
    let mut at = 0;
    while let Some(found) = find(&bytes[at..], b"stream") {
        let start = at + found;
        at = start + b"stream".len();
        if start >= 3 && &bytes[start - 3..start] == b"end" {
            continue;
        }
        let body = match &bytes[at..] {
            [b'\r', b'\n', rest @ ..] | [b'\n', rest @ ..] | [b'\r', rest @ ..] => rest,
            _ => continue,
        };
        inflate_counted(body, &mut remaining, budget, 0)?;
    }
    Ok(())
}

fn is_zlib_header(b: &[u8]) -> bool {
    b.len() >= 2 && b[0] & 0x0f == 8 && (u16::from(b[0]) << 8 | u16::from(b[1])) % 31 == 0
}

fn inflate_counted(
    body: &[u8],
    remaining: &mut usize,
    budget: usize,
    depth: usize,
) -> Result<(), PdfError> {
    if !is_zlib_header(body) {
        return Ok(());
    }
    let mut out = Vec::new();
    let reader = flate2::read::ZlibDecoder::new(body);
    // A read error after some output still counts what was inflated: the parser's own inflater keeps it too.
    let _ = reader.take(*remaining as u64 + 1).read_to_end(&mut out);
    if out.len() > *remaining {
        return Err(PdfError::TooMuchContent {
            what: "inflated streams",
            limit: budget,
        });
    }
    *remaining -= out.len();
    refuse_lzw(&out)?;
    if depth < MAX_NESTED_INFLATE {
        inflate_counted(&out, remaining, budget, depth + 1)?;
    }
    Ok(())
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Refuse any PDF name that decodes (after `#xx` escapes) to `LZWDecode` or its inline-image abbreviation `LZW`.
fn refuse_lzw(bytes: &[u8]) -> Result<(), PdfError> {
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'/' {
            i += 1;
            continue;
        }
        i += 1;
        let mut name = Vec::new();
        while i < bytes.len() && !is_delimiter(bytes[i]) && name.len() <= 16 {
            if bytes[i] == b'#' && i + 2 < bytes.len() {
                if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                    name.push(h << 4 | l);
                    i += 3;
                    continue;
                }
            }
            name.push(bytes[i]);
            i += 1;
        }
        if name == b"LZWDecode" || name == b"LZW" {
            return Err(PdfError::UnsupportedFilter("LZWDecode"));
        }
    }
    Ok(())
}

fn is_delimiter(b: u8) -> bool {
    b.is_ascii_whitespace()
        || b == 0
        || matches!(
            b,
            b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
        )
}

fn hex(b: u8) -> Option<u8> {
    (b as char).to_digit(16).map(|d| d as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_escaped_lzw_name_is_refused() {
        assert_eq!(
            refuse_lzw(b"<< /Filter /L#5AWDecode >>"),
            Err(PdfError::UnsupportedFilter("LZWDecode"))
        );
        assert_eq!(
            refuse_lzw(b"BI /F /LZW ID"),
            Err(PdfError::UnsupportedFilter("LZWDecode"))
        );
        assert_eq!(refuse_lzw(b"<< /Filter /FlateDecode /LZWish 1 >>"), Ok(()));
    }

    #[test]
    fn the_zlib_header_check_matches_real_headers() {
        assert!(is_zlib_header(&[0x78, 0x9c]));
        assert!(is_zlib_header(&[0x78, 0x01]));
        assert!(!is_zlib_header(b"BT"));
    }
}
