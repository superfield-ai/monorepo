//! Every way a call fails, typed. No variant carries the API key, a prompt, document text or a response body: a
//! provider's error body can echo any of them, so only its status and the provider's error type are kept.

use std::fmt;
use std::time::Duration;

use crate::cap::CapRefused;
use crate::credential::CredentialError;

#[derive(Debug)]
pub enum InferenceError {
    /// Admission refused: the estimate would pass the spend cap. Nothing was sent.
    CapRefused(CapRefused),
    /// A request asked for citations and a structured output together. Nothing was reserved, loaded or sent.
    CitationsWithStructuredOutput,
    /// The provider does not declare this mode. Nothing was reserved, loaded or sent.
    UnsupportedMode {
        provider: &'static str,
        mode: &'static str,
    },
    /// A document the provider does not declare: a base64 document when it declares no base64 documents, an image
    /// when it declares no `images`, or a container upload (`media_type` is `container_upload`) when it declares no
    /// `files`. Nothing was reserved, loaded or sent.
    UnsupportedDocument {
        provider: &'static str,
        media_type: &'static str,
    },
    /// The request with its base64 documents passes the provider's published request size. Nothing was sent.
    DocumentTooLarge {
        provider: &'static str,
        bytes: u64,
        limit: u64,
    },
    /// The documents' PDF pages pass the provider's published page limit. Nothing was sent.
    DocumentTooManyPages {
        provider: &'static str,
        pages: u64,
        limit: u64,
    },
    /// A file for the Files API passes its published size limit. Nothing was sent.
    FileTooLarge { bytes: u64, limit: u64 },
    /// The Files API holds no file with this id (a 404 on delete). A caller cleaning up after a restart can treat it
    /// as already deleted.
    FileNotFound { id: String },
    /// The request is malformed (an empty model, a bad pointer, a duplicate batch item id).
    InvalidRequest(String),
    /// The key could not be loaded.
    Credential(CredentialError),
    /// 429 on every attempt the retry budget allowed. `retry_after` is the provider's last hint.
    RateLimited {
        retry_after: Option<Duration>,
        attempts: u32,
    },
    /// A 5xx on every attempt the retry budget allowed.
    Server { status: u16, attempts: u32 },
    /// A 4xx other than 429. Not retried.
    Rejected { status: u16 },
    /// The response arrived and is not the JSON the provider promised. Not retried: the call may have been billed.
    MalformedResponse(String),
    /// The deadline passed on every attempt the retry budget allowed.
    Timeout { attempts: u32 },
    /// Connect or protocol failure on every attempt the retry budget allowed.
    Transport { message: String, attempts: u32 },
    /// The response body passed the configured size limit.
    TooLarge,
    /// A batch call failed for a reason the batch protocol names (an unknown batch, polling gave up).
    Batch(String),
    /// One batch item failed the request check, so the whole batch was refused before anything was reserved or
    /// sent. `index` is the item's position in the submitted list, `custom_id` its key, and `error` what the check
    /// returned for it. `kind()` is the inner error's kind.
    BatchItem {
        index: usize,
        custom_id: String,
        error: Box<InferenceError>,
    },
}

impl InferenceError {
    /// A short stable name for the error, used as the span's `exception.type`.
    pub fn kind(&self) -> &'static str {
        match self {
            InferenceError::CapRefused(_) => "inference.cap_refused",
            InferenceError::CitationsWithStructuredOutput => {
                "inference.citations_with_structured_output"
            }
            InferenceError::UnsupportedMode { .. } => "inference.unsupported_mode",
            InferenceError::UnsupportedDocument { .. } => "inference.unsupported_document",
            InferenceError::DocumentTooLarge { .. } => "inference.document_too_large",
            InferenceError::DocumentTooManyPages { .. } => "inference.document_too_many_pages",
            InferenceError::FileTooLarge { .. } => "inference.file_too_large",
            InferenceError::FileNotFound { .. } => "inference.file_not_found",
            InferenceError::InvalidRequest(_) => "inference.invalid_request",
            InferenceError::Credential(_) => "inference.credential",
            InferenceError::RateLimited { .. } => "inference.rate_limited",
            InferenceError::Server { .. } => "inference.server_error",
            InferenceError::Rejected { .. } => "inference.rejected",
            InferenceError::MalformedResponse(_) => "inference.malformed_response",
            InferenceError::Timeout { .. } => "inference.timeout",
            InferenceError::Transport { .. } => "inference.transport",
            InferenceError::TooLarge => "inference.too_large",
            InferenceError::Batch(_) => "inference.batch",
            InferenceError::BatchItem { error, .. } => error.kind(),
        }
    }
}

impl fmt::Display for InferenceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InferenceError::CapRefused(c) => write!(f, "{c}"),
            InferenceError::CitationsWithStructuredOutput => write!(
                f,
                "a request cannot ask for citations and structured output together. Send two requests: one in \
                 RequestMode::Citations for citations, and one in RequestMode::Structured for structured output"
            ),
            InferenceError::UnsupportedMode { provider, mode } => {
                write!(f, "provider {provider} does not support the {mode} mode")
            }
            InferenceError::UnsupportedDocument {
                provider,
                media_type,
            } => write!(
                f,
                "provider {provider} does not take this document; it is {media_type}"
            ),
            InferenceError::FileTooLarge { bytes, limit } => write!(
                f,
                "the file is {bytes} bytes; the Files API takes at most {limit}"
            ),
            InferenceError::FileNotFound { id } => write!(f, "the Files API holds no file {id}"),
            InferenceError::DocumentTooLarge {
                provider,
                bytes,
                limit,
            } => write!(
                f,
                "the request with its documents is {bytes} bytes; provider {provider} takes at most {limit}"
            ),
            InferenceError::DocumentTooManyPages {
                provider,
                pages,
                limit,
            } => write!(
                f,
                "the documents have {pages} pages; provider {provider} takes at most {limit} per request"
            ),
            InferenceError::InvalidRequest(m) => write!(f, "invalid request: {m}"),
            InferenceError::Credential(e) => write!(f, "credential: {e}"),
            InferenceError::RateLimited {
                retry_after,
                attempts,
            } => match retry_after {
                Some(d) => write!(
                    f,
                    "rate limited (429) after {attempts} attempts; retry after {}s",
                    d.as_secs()
                ),
                None => write!(f, "rate limited (429) after {attempts} attempts"),
            },
            InferenceError::Server { status, attempts } => {
                write!(f, "server error {status} after {attempts} attempts")
            }
            InferenceError::Rejected { status } => write!(f, "request rejected with {status}"),
            InferenceError::MalformedResponse(m) => write!(f, "malformed response: {m}"),
            InferenceError::Timeout { attempts } => {
                write!(f, "timed out after {attempts} attempts")
            }
            InferenceError::Transport { message, attempts } => {
                write!(f, "transport error after {attempts} attempts: {message}")
            }
            InferenceError::TooLarge => write!(f, "response body too large"),
            InferenceError::Batch(m) => write!(f, "batch: {m}"),
            InferenceError::BatchItem {
                index,
                custom_id,
                error,
            } => write!(f, "batch item {index} ({custom_id:?}): {error}"),
        }
    }
}

impl std::error::Error for InferenceError {}

impl From<CapRefused> for InferenceError {
    fn from(c: CapRefused) -> Self {
        InferenceError::CapRefused(c)
    }
}

impl From<CredentialError> for InferenceError {
    fn from(e: CredentialError) -> Self {
        InferenceError::Credential(e)
    }
}
