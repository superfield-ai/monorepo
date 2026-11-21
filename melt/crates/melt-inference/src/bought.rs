//! The bought adapter: rig-core's Anthropic Messages codec behind [`Provider`]. Built only with the
//! `bought-adapter` feature. This is the one module that names the crate (`melt/docs/decisions.md`, 2026-11-04,
//! option D, a provisional exception).
//!
//! rig-core is used narrowly, as a codec. `Wire::encode` builds the request and `decode_reply` reads the reply from
//! bytes already in hand. rig never sends anything: its `HttpClientExt` transport, agents, vector stores, tools and
//! loaders are not used, and with `default-features = false` no reqwest or TLS is compiled. The transport is the
//! client's melt-http path, like every other adapter's.
//!
//! The key never reaches rig. The codec is built with an empty key, its `x-api-key` header is dropped from the
//! encoded request, and the client adds the real key as a sensitive header.
//!
//! Batches use the default Message Batches methods of [`Provider`] over this codec's single-call bodies: rig has no
//! batch support. Base64 PDF documents go through rig's `DocumentSourceKind::Base64` with `DocumentMediaType::PDF`,
//! which its Anthropic codec writes as a base64 document block. A PNG goes through rig's image content as a base64
//! `image` block. rig-core 0.46 has no `container_upload` block, so each one is spliced into the encoded body's user
//! content after rig encodes it, at its place among the documents, and the code execution tool goes through rig's
//! `additional_params.tools` (`melt/docs/decisions.md`, 2026-11-21). Citations are not declared: rig's decoding of
//! non-streaming citations was not verified, so a citations request is refused with `UnsupportedMode`.

use rig_core::completion::message::{
    Document as RigDocument, DocumentData, DocumentMediaType as RigMediaType, DocumentSourceKind,
    Image as RigImage, ImageMediaType, Message, UserContent,
};
use rig_core::completion::{CompletionRequest, CompletionResponse, FinishReason};
use rig_core::message::AssistantContent;
use rig_core::providers::anthropic::{AnthropicConfig, Messages};
use rig_core::wire::{decode_reply, Body, Mode, Wire, WireFrame};

use crate::accounting::Usage;
use crate::document::{
    DocumentLimits, DocumentMediaType, DocumentSource, CODE_EXECUTION_TOOL_NAME,
    CODE_EXECUTION_TOOL_TYPE, MESSAGES_DOCUMENT_LIMITS,
};
use crate::error::InferenceError;
use crate::provider::{malformed, Auth, Capabilities, Decoded, Provider, WireRequest};
use crate::request::{InferenceRequest, RequestMode};
use crate::stop::StopReason;

/// The header rig puts the key in. The client sets it, never rig.
const KEY_HEADER: &str = "x-api-key";

#[derive(Debug, Clone)]
pub struct RigProvider {
    wire: Messages,
    document_limits: DocumentLimits,
}

impl RigProvider {
    /// The Anthropic Messages codec for `model`. The base URL is the client's, so rig's own is never used. Its base64
    /// document limits are `MESSAGES_DOCUMENT_LIMITS` until [`RigProvider::with_document_limits`] sets others.
    pub fn anthropic(model: &str) -> RigProvider {
        RigProvider {
            wire: AnthropicConfig::new("").completion(model),
            document_limits: MESSAGES_DOCUMENT_LIMITS,
        }
    }

    /// This model's base64 document limits, such as the larger page limit a long-context model accepts.
    /// `capabilities()` reports them, and the client checks every request against them.
    pub fn with_document_limits(mut self, limits: DocumentLimits) -> RigProvider {
        self.document_limits = limits;
        self
    }

    /// Pin the `anthropic-version` header of every call, batch and Files API call, such as `2026-10-21`. Without
    /// it the header is rig's default.
    pub fn with_version(mut self, version: impl Into<String>) -> RigProvider {
        self.wire.provider.version = version.into();
        self
    }

    /// The request as rig sees it. A container upload is left out here: rig has no block for it, so `encode_call`
    /// splices it into the encoded body. The code execution tool goes in `additional_params.tools`.
    fn to_rig(req: &InferenceRequest) -> Result<CompletionRequest, InferenceError> {
        let mut content: Vec<UserContent> = req
            .documents
            .iter()
            .filter_map(|d| {
                let (data, media_type) = match &d.source {
                    DocumentSource::Text(t) => (DocumentData::Text(t.clone()), None),
                    DocumentSource::Base64 {
                        media_type: DocumentMediaType::Png,
                        data,
                    } => {
                        return Some(UserContent::Image(RigImage {
                            data: DocumentSourceKind::Base64(data.clone()),
                            media_type: Some(ImageMediaType::PNG),
                            ..RigImage::default()
                        }))
                    }
                    DocumentSource::Base64 {
                        media_type: DocumentMediaType::Pdf,
                        data,
                    } => (
                        DocumentData::File(DocumentSourceKind::Base64(data.clone())),
                        Some(RigMediaType::PDF),
                    ),
                    DocumentSource::ContainerUpload { .. } => return None,
                };
                Some(UserContent::Document(RigDocument {
                    data,
                    media_type,
                    additional_params: d.title.as_ref().map(|t| serde_json::json!({ "title": t })),
                }))
            })
            .collect();
        content.push(UserContent::text(req.prompt.clone()));
        let mut rig = CompletionRequest::new(Message::User { content }).model(req.model.clone());
        if req.has_container_upload() {
            rig.additional_params = Some(serde_json::json!({
                "tools": [{"type": CODE_EXECUTION_TOOL_TYPE, "name": CODE_EXECUTION_TOOL_NAME}]
            }));
        }
        if let Some(system) = &req.system {
            rig = rig.preamble(system.clone());
        }
        rig.max_tokens = Some(req.max_output_tokens);
        if let RequestMode::Structured(schema) = &req.mode {
            let schema = rig_core::schemars::Schema::try_from(schema.clone()).map_err(|_| {
                InferenceError::InvalidRequest(
                    "the output schema is not a JSON Schema object".into(),
                )
            })?;
            rig.output_schema = Some(schema);
        }
        Ok(rig)
    }
}

fn usage_of(r: &CompletionResponse) -> Usage {
    let u = &r.usage;
    let cache_read = u.cached_input_tokens.unwrap_or(0);
    let cache_write = u.cache_creation_input_tokens.unwrap_or(0);
    Usage {
        input_tokens: u
            .input_tokens
            .unwrap_or(0)
            .saturating_sub(cache_read)
            .saturating_sub(cache_write),
        output_tokens: u.output_tokens.unwrap_or(0),
        cache_read_input_tokens: cache_read,
        cache_creation_input_tokens: cache_write,
    }
}

/// rig's normalized finish reason as a [`StopReason`]. rig decodes a Messages `refusal` as `ContentFilter` with the
/// explanation in `error`, so either is `Refused`. rig folds `end_turn`, `stop_sequence` and `pause_turn` into `Stop`,
/// so this adapter reports all three as `EndTurn` and never `StopSequence`.
fn stop_of(r: &CompletionResponse) -> Option<StopReason> {
    if r.error.is_some() {
        return Some(StopReason::Refused);
    }
    Some(match r.finish_reason()? {
        FinishReason::Stop => StopReason::EndTurn,
        FinishReason::Length => StopReason::MaxTokens,
        FinishReason::ToolCalls => StopReason::ToolUse,
        FinishReason::ContentFilter => StopReason::Refused,
        FinishReason::Other(word) => StopReason::Other(word),
        other => StopReason::Other(format!("{other:?}")),
    })
}

impl Provider for RigProvider {
    fn name(&self) -> &'static str {
        "rig-anthropic"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            structured: true,
            citations: false,
            batches: true,
            base64_documents: Some(self.document_limits),
            images: true,
            files: true,
        }
    }

    fn auth(&self) -> Auth {
        Auth::Header(KEY_HEADER)
    }

    fn encode_call(&self, req: &InferenceRequest) -> Result<WireRequest, InferenceError> {
        if req.mode == RequestMode::Citations {
            return Err(InferenceError::UnsupportedMode {
                provider: self.name(),
                mode: req.mode.name(),
            });
        }
        let encoded = self
            .wire
            .encode(Self::to_rig(req)?, Mode::Unary)
            .map_err(|e| InferenceError::InvalidRequest(format!("rig could not encode: {e}")))?;
        let (parts, body) = encoded.request.into_parts();
        let body = match body {
            Body::Bytes(b) => b,
            Body::Multipart(_) => {
                return Err(InferenceError::InvalidRequest(
                    "rig encoded a multipart body".into(),
                ))
            }
        };
        let body = if req.has_container_upload() {
            splice_container_uploads(req, &body)?
        } else {
            body
        };
        let headers = parts
            .headers
            .iter()
            .filter(|(k, _)| k.as_str() != KEY_HEADER)
            .filter_map(|(k, v)| {
                v.to_str()
                    .ok()
                    .map(|v| (k.as_str().to_string(), v.to_string()))
            })
            .collect();
        Ok(WireRequest {
            path: parts.uri.path().to_string(),
            headers,
            body,
        })
    }

    fn decode_call(&self, req: &InferenceRequest, body: &[u8]) -> Result<Decoded, InferenceError> {
        let rig = Self::to_rig(req)?;
        let r = decode_reply(
            &self.wire,
            &rig,
            Mode::Unary,
            [WireFrame::Bytes(body.to_vec())],
        )
        .map_err(|e| {
            InferenceError::MalformedResponse(format!("rig could not decode: {:?}", e.kind()))
        })?;
        let text = r
            .choice
            .iter()
            .filter_map(|c| match c {
                AssistantContent::Text(t) => Some(t.text.as_str()),
                _ => None,
            })
            .collect::<String>();
        Ok(Decoded {
            id: None,
            text,
            citations: Vec::new(),
            usage: usage_of(&r),
            stop_reason: stop_of(&r),
        })
    }

    fn batch_headers(&self) -> Vec<(String, String)> {
        vec![
            ("content-type".into(), "application/json".into()),
            (
                "anthropic-version".into(),
                self.wire.provider.version.clone(),
            ),
        ]
    }

    fn file_headers(&self) -> Vec<(String, String)> {
        vec![(
            "anthropic-version".into(),
            self.wire.provider.version.clone(),
        )]
    }
}

/// rig's encoded body with each `container_upload` block put back at its place among the documents, before the
/// prompt. rig wrote one user content block per document it was given, in order, then the prompt, so the blocks are
/// walked alongside `req.documents`.
fn splice_container_uploads(
    req: &InferenceRequest,
    body: &[u8],
) -> Result<Vec<u8>, InferenceError> {
    let mut v: serde_json::Value = serde_json::from_slice(body).map_err(|e| malformed(&e))?;
    let bad =
        || InferenceError::InvalidRequest("rig encoded no user content to splice into".into());
    let content = v
        .pointer_mut("/messages/0/content")
        .and_then(serde_json::Value::as_array_mut)
        .ok_or_else(bad)?;
    let mut encoded = std::mem::take(content).into_iter();
    let mut out = Vec::with_capacity(encoded.len() + req.documents.len());
    for d in &req.documents {
        match &d.source {
            DocumentSource::ContainerUpload { file_id, .. } => out.push(serde_json::json!({
                "type": "container_upload",
                "file_id": file_id,
            })),
            _ => out.push(encoded.next().ok_or_else(bad)?),
        }
    }
    out.extend(encoded);
    *content = out;
    serde_json::to_vec(&v).map_err(|e| malformed(&e))
}
