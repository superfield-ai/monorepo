//! The reference adapter: the Messages-shaped JSON wire that the local test double serves, written in Melt with
//! serde. It is the adapter the conformance suite always runs, and the one whose exact request bytes the tests pin.
//! It is not a shipped vendor adapter. Which vendor adapter Melt ships is recorded in `melt/docs/decisions.md`
//! (2026-11-04).
//!
//! The body is serialized from structs, so its key order is the field order below whatever map type serde_json
//! is built with.

use serde::Serialize;
use serde_json::Value;

use crate::document::{
    DocumentLimits, DocumentSource, CODE_EXECUTION_TOOL_NAME, CODE_EXECUTION_TOOL_TYPE,
    MESSAGES_DOCUMENT_LIMITS,
};
use crate::error::InferenceError;
use crate::provider::{
    decode_messages, malformed, Auth, Capabilities, Decoded, Provider, WireRequest,
};
use crate::request::{InferenceRequest, RequestMode};

/// The reference adapter. Its base64 document limits are set at construction: [`ReferenceProvider::new`] takes
/// `MESSAGES_DOCUMENT_LIMITS`, and [`ReferenceProvider::with_document_limits`] sets others, such as the larger page
/// limit a long-context model accepts. `capabilities()` reports the configured limits.
#[derive(Debug, Clone)]
pub struct ReferenceProvider {
    document_limits: DocumentLimits,
}

impl Default for ReferenceProvider {
    fn default() -> Self {
        ReferenceProvider::new()
    }
}

impl ReferenceProvider {
    /// The adapter with the default limits, `MESSAGES_DOCUMENT_LIMITS`.
    pub fn new() -> ReferenceProvider {
        ReferenceProvider {
            document_limits: MESSAGES_DOCUMENT_LIMITS,
        }
    }

    /// The adapter holding every request to `limits` instead of the default.
    pub fn with_document_limits(mut self, limits: DocumentLimits) -> ReferenceProvider {
        self.document_limits = limits;
        self
    }
}

#[derive(Serialize)]
struct Body<'a> {
    model: &'a str,
    max_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<&'a str>,
    messages: [Message<'a>; 1],
    #[serde(skip_serializing_if = "Option::is_none")]
    output_config: Option<OutputConfig<'a>>,
    /// The code execution tool, once, when the request holds a container upload. Absent otherwise, so a request
    /// with none is byte-identical to one written before the field existed.
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<[Tool; 1]>,
}

#[derive(Serialize)]
struct Tool {
    #[serde(rename = "type")]
    kind: &'static str,
    name: &'static str,
}

#[derive(Serialize)]
struct Message<'a> {
    role: &'static str,
    content: Vec<Part<'a>>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Part<'a> {
    Document {
        source: Source<'a>,
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        citations: Option<Enabled>,
    },
    Image {
        source: Source<'a>,
    },
    ContainerUpload {
        file_id: &'a str,
    },
    Text {
        text: &'a str,
    },
}

/// A document's source: its text, or base64 bytes with their media type.
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Source<'a> {
    Text {
        media_type: &'static str,
        data: &'a str,
    },
    Base64 {
        media_type: &'static str,
        data: &'a str,
    },
}

#[derive(Serialize)]
struct Enabled {
    enabled: bool,
}

#[derive(Serialize)]
struct OutputConfig<'a> {
    format: Format<'a>,
}

#[derive(Serialize)]
struct Format<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    schema: &'a Value,
}

pub const MESSAGES_PATH: &str = "/v1/messages";

impl Provider for ReferenceProvider {
    fn name(&self) -> &'static str {
        "reference"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            structured: true,
            citations: true,
            batches: true,
            base64_documents: Some(self.document_limits),
            images: true,
            files: true,
        }
    }

    fn auth(&self) -> Auth {
        Auth::Bearer
    }

    fn encode_call(&self, req: &InferenceRequest) -> Result<WireRequest, InferenceError> {
        let cite = req.mode == RequestMode::Citations;
        let mut content: Vec<Part<'_>> = req
            .documents
            .iter()
            .map(|d| match &d.source {
                DocumentSource::Text(t) => Part::Document {
                    source: Source::Text {
                        media_type: "text/plain",
                        data: t,
                    },
                    title: d.title.as_deref(),
                    citations: cite.then_some(Enabled { enabled: true }),
                },
                DocumentSource::Base64 { media_type, data } if media_type.is_image() => {
                    Part::Image {
                        source: Source::Base64 {
                            media_type: media_type.as_str(),
                            data,
                        },
                    }
                }
                DocumentSource::Base64 { media_type, data } => Part::Document {
                    source: Source::Base64 {
                        media_type: media_type.as_str(),
                        data,
                    },
                    title: d.title.as_deref(),
                    citations: cite.then_some(Enabled { enabled: true }),
                },
                DocumentSource::ContainerUpload { file_id, .. } => {
                    Part::ContainerUpload { file_id }
                }
            })
            .collect();
        content.push(Part::Text { text: &req.prompt });
        let output_config = match &req.mode {
            RequestMode::Structured(schema) => Some(OutputConfig {
                format: Format {
                    kind: "json_schema",
                    schema,
                },
            }),
            _ => None,
        };
        let body = Body {
            model: &req.model,
            max_tokens: req.max_output_tokens,
            system: req.system.as_deref(),
            messages: [Message {
                role: "user",
                content,
            }],
            output_config,
            tools: req.has_container_upload().then_some([Tool {
                kind: CODE_EXECUTION_TOOL_TYPE,
                name: CODE_EXECUTION_TOOL_NAME,
            }]),
        };
        Ok(WireRequest {
            path: MESSAGES_PATH.to_string(),
            headers: vec![("content-type".into(), "application/json".into())],
            body: serde_json::to_vec(&body).map_err(|e| malformed(&e))?,
        })
    }

    fn decode_call(&self, _req: &InferenceRequest, body: &[u8]) -> Result<Decoded, InferenceError> {
        decode_messages(body)
    }
}
