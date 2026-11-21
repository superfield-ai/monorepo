//! Document blocks: a source that is plain text, base64 bytes with a media type (a PDF or a PNG image), or a file
//! uploaded through the Files API that code execution opens in its container. Also the provider limits a request
//! with base64 documents is checked against before anything is reserved or sent.
//!
//! The limits are the provider's published ones (`melt/docs/design/inference.md`, "Documents"). A provider declares
//! base64 documents by giving its limits in `Capabilities::base64_documents`. One that gives none refuses a base64
//! document by name with `InferenceError::UnsupportedDocument`.
//!
//! Base64 is written here, standard alphabet with padding, so no crate is added for it.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::error::InferenceError;

/// The media types a base64 document can carry. A PDF goes as a `document` block, a PNG as an `image` block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DocumentMediaType {
    #[serde(rename = "application/pdf")]
    Pdf,
    #[serde(rename = "image/png")]
    Png,
}

impl DocumentMediaType {
    pub fn as_str(self) -> &'static str {
        match self {
            DocumentMediaType::Pdf => "application/pdf",
            DocumentMediaType::Png => "image/png",
        }
    }

    /// An image media type, sent as an `image` block rather than a `document` block.
    pub fn is_image(self) -> bool {
        matches!(self, DocumentMediaType::Png)
    }
}

/// The name a container upload goes by in `InferenceError::UnsupportedDocument`.
pub const CONTAINER_UPLOAD: &str = "container_upload";

/// The code execution tool a request with a container upload carries, once: its `type` and `name`.
/// `code_execution_20260521` is the current version (`melt/docs/decisions.md`, 2026-11-21).
pub const CODE_EXECUTION_TOOL_TYPE: &str = "code_execution_20260521";
pub const CODE_EXECUTION_TOOL_NAME: &str = "code_execution";

/// A file the Files API holds, as `InferenceClient::upload_file` returns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadedFile {
    pub id: String,
    pub size_bytes: u64,
}

/// Where a document's content is: its own UTF-8 text, base64 bytes of a typed file, or a file already uploaded
/// through the Files API that code execution opens in its container.
#[derive(Clone, PartialEq, Eq)]
pub enum DocumentSource {
    Text(String),
    Base64 {
        media_type: DocumentMediaType,
        /// Standard base64 with padding, as the provider receives it.
        data: String,
    },
    /// `{"type": "container_upload", "file_id": ..}`. `size_bytes` is the uploaded size, used by the estimate only.
    ContainerUpload {
        file_id: String,
        size_bytes: u64,
    },
}

impl DocumentSource {
    /// The bytes this source puts on the wire.
    pub fn wire_len(&self) -> usize {
        match self {
            DocumentSource::Text(t) => t.len(),
            DocumentSource::Base64 { data, .. } => data.len(),
            DocumentSource::ContainerUpload { file_id, .. } => file_id.len(),
        }
    }

    /// The bytes the input token estimate counts: the wire bytes, or a container upload's file size.
    pub fn estimate_len(&self) -> u64 {
        match self {
            DocumentSource::ContainerUpload { size_bytes, .. } => *size_bytes,
            other => other.wire_len() as u64,
        }
    }
}

/// A document block. The provider receives it as a typed document part, not pasted into the prompt.
///
/// In JSON a text document is `{"title"?, "text"}`, a base64 one is `{"title"?, "media_type", "data"}`, and a
/// container upload is `{"title"?, "file_id", "size_bytes"}`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(into = "DocumentWire", try_from = "DocumentWire")]
pub struct Document {
    pub title: Option<String>,
    pub source: DocumentSource,
}

impl Document {
    pub fn new(text: impl Into<String>) -> Document {
        Document {
            title: None,
            source: DocumentSource::Text(text.into()),
        }
    }

    pub fn titled(title: impl Into<String>, text: impl Into<String>) -> Document {
        Document {
            title: Some(title.into()),
            source: DocumentSource::Text(text.into()),
        }
    }

    /// A PDF from its raw bytes. The bytes are base64-encoded here.
    pub fn pdf(bytes: &[u8]) -> Document {
        Document::pdf_base64(encode_base64(bytes))
    }

    /// A PDF already in standard base64. It is decoded and checked when the request is checked.
    pub fn pdf_base64(data: impl Into<String>) -> Document {
        Document {
            title: None,
            source: DocumentSource::Base64 {
                media_type: DocumentMediaType::Pdf,
                data: data.into(),
            },
        }
    }

    /// A PNG image from its raw bytes. The bytes are base64-encoded here. It goes as an `image` block, which has no
    /// title, so a title set on it is not sent.
    pub fn png(bytes: &[u8]) -> Document {
        Document {
            title: None,
            source: DocumentSource::Base64 {
                media_type: DocumentMediaType::Png,
                data: encode_base64(bytes),
            },
        }
    }

    /// A file uploaded through the Files API (`InferenceClient::upload_file`), opened by the code execution tool in
    /// its container. A request holding one carries the code execution tool. A container upload has no title on the
    /// wire, so a title set on it is not sent.
    pub fn container_upload(file: &UploadedFile) -> Document {
        Document {
            title: None,
            source: DocumentSource::ContainerUpload {
                file_id: file.id.clone(),
                size_bytes: file.size_bytes,
            },
        }
    }

    pub fn with_title(mut self, title: impl Into<String>) -> Document {
        self.title = Some(title.into());
        self
    }

    /// The text, for a text document.
    pub fn text(&self) -> Option<&str> {
        match &self.source {
            DocumentSource::Text(t) => Some(t),
            DocumentSource::Base64 { .. } | DocumentSource::ContainerUpload { .. } => None,
        }
    }
}

/// `Debug` gives the kind and size, never the content.
impl fmt::Debug for Document {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match &self.source {
            DocumentSource::Text(_) => "text",
            DocumentSource::Base64 { media_type, .. } => media_type.as_str(),
            DocumentSource::ContainerUpload { .. } => CONTAINER_UPLOAD,
        };
        f.debug_struct("Document")
            .field("titled", &self.title.is_some())
            .field("kind", &kind)
            .field("bytes", &self.source.wire_len())
            .finish()
    }
}

#[derive(Serialize, Deserialize)]
struct DocumentWire {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    media_type: Option<DocumentMediaType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    data: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    size_bytes: Option<u64>,
}

impl From<Document> for DocumentWire {
    fn from(d: Document) -> Self {
        match d.source {
            DocumentSource::Text(t) => DocumentWire {
                title: d.title,
                text: Some(t),
                media_type: None,
                data: None,
                file_id: None,
                size_bytes: None,
            },
            DocumentSource::Base64 { media_type, data } => DocumentWire {
                title: d.title,
                text: None,
                media_type: Some(media_type),
                data: Some(data),
                file_id: None,
                size_bytes: None,
            },
            DocumentSource::ContainerUpload {
                file_id,
                size_bytes,
            } => DocumentWire {
                title: d.title,
                text: None,
                media_type: None,
                data: None,
                file_id: Some(file_id),
                size_bytes: Some(size_bytes),
            },
        }
    }
}

impl TryFrom<DocumentWire> for Document {
    type Error = String;

    fn try_from(w: DocumentWire) -> Result<Self, Self::Error> {
        let source = match (w.text, w.media_type, w.data, w.file_id, w.size_bytes) {
            (Some(t), None, None, None, None) => DocumentSource::Text(t),
            (None, Some(media_type), Some(data), None, None) => {
                DocumentSource::Base64 { media_type, data }
            }
            (None, None, None, Some(file_id), Some(size_bytes)) => DocumentSource::ContainerUpload {
                file_id,
                size_bytes,
            },
            _ => {
                return Err(
                    "a document has exactly one of `text`, `media_type` and `data`, or `file_id` and `size_bytes`"
                        .into(),
                )
            }
        };
        Ok(Document {
            title: w.title,
            source,
        })
    }
}

/// A provider's published limits on one request that carries base64 documents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DocumentLimits {
    /// The largest request, in bytes. It counts every byte the request carries, base64 included.
    pub max_request_bytes: u64,
    /// The most PDF pages across every document in the request.
    pub max_pages: u64,
}

/// The Messages API's PDF limits: 128 MB per request on the first-party API, and 100 pages when the request's
/// context window is under 1M tokens (600 above it). The lower page limit is the default, because it holds for
/// every model. Source: <https://platform.claude.com/docs/en/build-with-claude/pdf-support>, "Check PDF
/// requirements", read 4 November 2026.
pub const MESSAGES_DOCUMENT_LIMITS: DocumentLimits = DocumentLimits {
    max_request_bytes: 128_000_000,
    max_pages: 100,
};

/// Checks every base64 document in `documents` against the provider's limits. `other_bytes` is the request's
/// other text (prompt, system, titles, text documents, container upload ids). A container upload is not a base64
/// document: the client checks it against `Capabilities::files`. Nothing is sent before this returns `Ok`.
pub(crate) fn check_documents(
    provider: &'static str,
    limits: Option<DocumentLimits>,
    documents: &[Document],
    other_bytes: usize,
) -> Result<(), InferenceError> {
    let mut bytes = other_bytes as u64;
    let mut pages = 0u64;
    let mut any = false;
    for d in documents {
        let DocumentSource::Base64 { media_type, data } = &d.source else {
            continue;
        };
        let Some(_) = limits else {
            return Err(InferenceError::UnsupportedDocument {
                provider,
                media_type: media_type.as_str(),
            });
        };
        any = true;
        let raw = decode_base64(data).ok_or_else(|| {
            InferenceError::InvalidRequest("a base64 document is not standard base64".into())
        })?;
        bytes += data.len() as u64;
        pages += match media_type {
            DocumentMediaType::Pdf => pdf_page_count(&raw),
            DocumentMediaType::Png => 0,
        };
    }
    let Some(limits) = limits.filter(|_| any) else {
        return Ok(());
    };
    if bytes > limits.max_request_bytes {
        return Err(InferenceError::DocumentTooLarge {
            provider,
            bytes,
            limit: limits.max_request_bytes,
        });
    }
    if pages > limits.max_pages {
        return Err(InferenceError::DocumentTooManyPages {
            provider,
            pages,
            limit: limits.max_pages,
        });
    }
    Ok(())
}

/// The page objects a PDF declares: each `/Type /Page` dictionary entry, not `/Pages`. A PDF that keeps its page
/// objects in compressed object streams counts low here, and the provider's own check then refuses it.
pub fn pdf_page_count(pdf: &[u8]) -> u64 {
    let mut n = 0;
    let mut i = 0;
    while let Some(off) = find(&pdf[i..], b"/Type") {
        let mut j = i + off + b"/Type".len();
        while j < pdf.len() && matches!(pdf[j], b' ' | b'\t' | b'\r' | b'\n' | b'\x0c' | b'\0') {
            j += 1;
        }
        if pdf[j..].starts_with(b"/Page") {
            let end = j + b"/Page".len();
            if pdf.get(end).is_none_or(|c| !c.is_ascii_alphanumeric()) {
                n += 1;
            }
        }
        i = j;
    }
    n
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 with padding.
pub fn encode_base64(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for k in 0..4 {
            if k <= chunk.len() {
                out.push(ALPHABET[((n >> (18 - 6 * k)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Standard base64 with padding, or `None` for anything else.
pub fn decode_base64(s: &str) -> Option<Vec<u8>> {
    let s = s.as_bytes();
    if !s.len().is_multiple_of(4) {
        return None;
    }
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    let quads = s.len() / 4;
    for (q, chunk) in s.chunks(4).enumerate() {
        let pad = chunk.iter().rev().take_while(|&&c| c == b'=').count();
        if pad > 2 || (pad > 0 && q + 1 != quads) {
            return None;
        }
        let mut n = 0u32;
        for &c in &chunk[..4 - pad] {
            n = (n << 6) | val(c)?;
        }
        n <<= 6 * pad as u32;
        let bytes = [(n >> 16) as u8, (n >> 8) as u8, n as u8];
        out.extend_from_slice(&bytes[..3 - pad]);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_round_trips() {
        for len in 0..20 {
            let bytes: Vec<u8> = (0..len).map(|i| (i * 37 + 11) as u8).collect();
            let enc = encode_base64(&bytes);
            assert_eq!(decode_base64(&enc).as_deref(), Some(&bytes[..]), "{enc}");
        }
        assert_eq!(encode_base64(b"%PDF"), "JVBERg==");
        assert_eq!(decode_base64("JVBER"), None);
        assert_eq!(decode_base64("JV=E"), None);
        assert_eq!(decode_base64("JV!E"), None);
    }

    #[test]
    fn pages_count_page_objects_not_the_tree() {
        let pdf = b"<< /Type /Pages /Count 2 >> << /Type /Page >> << /Type/Page/Parent 1 0 R >>";
        assert_eq!(pdf_page_count(pdf), 2);
        assert_eq!(pdf_page_count(b"no pages"), 0);
    }
}
