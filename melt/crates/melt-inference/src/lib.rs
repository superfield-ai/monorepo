//! A provider-neutral client for model APIs, built on `melt-http`. Design: `melt/docs/design/inference.md`.
//!
//! An app builds an [`InferenceClient`] from a `melt_http::Client`, a [`Provider`] adapter and a
//! [`CredentialSource`]. Every call and every batch goes through one path:
//!
//! 1. The request is checked. Citations and a structured output together are refused
//!    ([`InferenceError::CitationsWithStructuredOutput`]), and a mode the provider does not declare is refused
//!    ([`InferenceError::UnsupportedMode`]). Nothing is reserved and no credential is loaded.
//! 2. The estimated cost is reserved in the in-process [`Ledger`] in one critical section. A reservation that would
//!    pass the cap is refused ([`CapRefused`]) and nothing is sent.
//! 3. The key is loaded, the request goes out through `melt-http` with bounded retries, and the response is decoded.
//! 4. The reservation is settled at the usage the provider reported, and the rest is released.
//! 5. One span row is emitted, held to `anomaly::conventions`.
//!
//! A caller that must record a batch send before it happens takes the submission in two parts:
//! [`InferenceClient::prepare_batch`] runs the steps up to and including the key load, and [`PreparedBatch::send`]
//! sends.
//!
//! The key never appears in `Debug`, `Display`, an error, a span or a log. The ledger lives in process memory only:
//! a restart loses reservations unless the app stores each [`BatchHandle`] record and calls
//! [`InferenceClient::adopt_batch`].
//!
//! [`pdf::extract_text`] turns the bytes of a PDF into the source text [`check_quotes`] grounds quotes against,
//! under size, work and time bounds, and refuses an encrypted, malformed or image-only PDF by name.
//!
//! The adapters: [`ReferenceProvider`] speaks the Messages-shaped wire of the local test double, written in Melt.
//! With the `bought-adapter` feature, `bought::RigProvider` encodes and decodes through rig-core's Anthropic codec,
//! a provisional import (`melt/docs/decisions.md`, 2026-11-04). Neither adapter owns a transport.

pub mod accounting;
pub mod batch;
#[cfg(feature = "bought-adapter")]
pub mod bought;
pub mod cap;
pub mod citations;
pub mod client;
pub mod credential;
pub mod document;
pub mod error;
pub mod grounding;
pub mod pdf;
pub mod provider;
pub mod reference;
pub mod request;
pub mod span;
pub mod stop;

pub use accounting::{Rates, Usage};
pub use batch::{BatchHandle, BatchItemResult, BatchRecord, BatchResults, ItemError};
pub use cap::{CapRefused, Ledger, LedgerSnapshot, OutstandingReservation, OverCap};
pub use citations::{Citation, CitationLocation};
pub use client::{
    ClientConfig, Completion, GroundedOutput, InferenceClient, PreparedBatch, RetryPolicy,
    FILES_API_MAX_BYTES,
};
pub use credential::{ApiKey, CredentialError, CredentialSource, SealedFileSource, StaticKey};
pub use document::{
    Document, DocumentLimits, DocumentMediaType, DocumentSource, UploadedFile,
    CODE_EXECUTION_TOOL_NAME, CODE_EXECUTION_TOOL_TYPE, CONTAINER_UPLOAD, MESSAGES_DOCUMENT_LIMITS,
};
pub use error::InferenceError;
pub use grounding::{check_quotes, GroundingEntry, GroundingReport, JsonPointer, UngroundedReason};
pub use pdf::{extract_text as extract_pdf_text, PdfError, PdfLimits};
pub use provider::{
    parse_rfc3339_secs, Auth, BatchPage, BatchStatus, Capabilities, Decoded, ItemOutcome,
    ListedBatch, Provider, WireRequest,
};
pub use reference::ReferenceProvider;
pub use request::{InferenceRequest, RequestMode, RequestSpec};
pub use span::{parent_from_traceparent, LogSink, SpanSink};
pub use stop::StopReason;
