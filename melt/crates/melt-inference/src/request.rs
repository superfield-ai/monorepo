//! The provider-neutral request.
//!
//! A request has one `mode` field: plain text, a structured output constrained by a JSON Schema, or citations. The
//! type cannot hold citations and a structured output together. [`RequestSpec`] is the flat form a caller fills in or
//! deserializes, with a separate citations flag and output schema. Its [`RequestSpec::build`] refuses the pair with
//! [`InferenceError::CitationsWithStructuredOutput`]. There is no combined mode and no fallback that drops one.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::document::{check_documents, DocumentLimits};
pub use crate::document::{Document, DocumentMediaType, DocumentSource, UploadedFile};
use crate::error::InferenceError;
use crate::grounding::JsonPointer;

#[derive(Debug, Clone, PartialEq)]
pub enum RequestMode {
    /// Free text.
    Text,
    /// Output constrained by this JSON Schema, decoded into a `serde_json::Value`.
    Structured(Value),
    /// Text with provider citations into the documents, decoded into `Citation`s.
    Citations,
}

impl RequestMode {
    pub fn name(&self) -> &'static str {
        match self {
            RequestMode::Text => "text",
            RequestMode::Structured(_) => "structured",
            RequestMode::Citations => "citations",
        }
    }
}

/// One single-turn request: an optional system prompt, documents, and the user prompt after them.
#[derive(Clone, PartialEq)]
pub struct InferenceRequest {
    pub model: String,
    pub system: Option<String>,
    pub documents: Vec<Document>,
    pub prompt: String,
    pub mode: RequestMode,
    pub max_output_tokens: u64,
    /// The caller's input token estimate. Without one the client estimates one token per three bytes of text.
    pub input_token_estimate: Option<u64>,
    /// Pointers to the quote fields of a structured output, for `InferenceClient::structured_grounded`.
    pub quote_paths: Vec<JsonPointer>,
}

/// `Debug` gives sizes, never the prompt, the system prompt or document text.
impl fmt::Debug for InferenceRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InferenceRequest")
            .field("model", &self.model)
            .field("mode", &self.mode.name())
            .field("documents", &self.documents.len())
            .field("prompt_bytes", &self.prompt.len())
            .field("max_output_tokens", &self.max_output_tokens)
            .finish()
    }
}

impl InferenceRequest {
    pub fn new(
        model: impl Into<String>,
        prompt: impl Into<String>,
        max_output_tokens: u64,
    ) -> InferenceRequest {
        InferenceRequest {
            model: model.into(),
            system: None,
            documents: Vec::new(),
            prompt: prompt.into(),
            mode: RequestMode::Text,
            max_output_tokens,
            input_token_estimate: None,
            quote_paths: Vec::new(),
        }
    }

    pub fn system(mut self, system: impl Into<String>) -> Self {
        self.system = Some(system.into());
        self
    }

    pub fn document(mut self, doc: Document) -> Self {
        self.documents.push(doc);
        self
    }

    /// Replace the mode. A request holds exactly one.
    pub fn mode(mut self, mode: RequestMode) -> Self {
        self.mode = mode;
        self
    }

    pub fn structured(self, schema: Value) -> Self {
        self.mode(RequestMode::Structured(schema))
    }

    pub fn citations(self) -> Self {
        self.mode(RequestMode::Citations)
    }

    pub fn quote_paths(mut self, paths: Vec<JsonPointer>) -> Self {
        self.quote_paths = paths;
        self
    }

    pub fn input_estimate(mut self, tokens: u64) -> Self {
        self.input_token_estimate = Some(tokens);
        self
    }

    /// The input tokens the reservation assumes: the caller's estimate, or one token per three bytes of every text
    /// the request carries, rounded up. Three bytes per token over-reserves for English text, which keeps the cap
    /// conservative. A base64 document (a PDF or an image) counts its base64 bytes. A container upload counts its
    /// uploaded `size_bytes`, which over-reserves for an office file.
    pub fn estimated_input_tokens(&self) -> u64 {
        if let Some(n) = self.input_token_estimate {
            return n;
        }
        let mut bytes = (self.prompt.len() + self.system.as_ref().map_or(0, String::len)) as u64;
        for d in &self.documents {
            bytes = bytes
                .saturating_add(d.source.estimate_len())
                .saturating_add(d.title.as_ref().map_or(0, String::len) as u64);
        }
        if let RequestMode::Structured(schema) = &self.mode {
            bytes += schema.to_string().len() as u64;
        }
        bytes.div_ceil(3)
    }

    pub(crate) fn validate(&self) -> Result<(), InferenceError> {
        if self.model.is_empty() {
            return Err(InferenceError::InvalidRequest("the model is empty".into()));
        }
        if self.max_output_tokens == 0 {
            return Err(InferenceError::InvalidRequest(
                "max_output_tokens must be above zero".into(),
            ));
        }
        if self.mode == RequestMode::Citations && self.documents.is_empty() {
            return Err(InferenceError::InvalidRequest(
                "citations need at least one document".into(),
            ));
        }
        Ok(())
    }

    /// Whether any document is a container upload, so the request carries the code execution tool.
    pub fn has_container_upload(&self) -> bool {
        self.documents
            .iter()
            .any(|d| matches!(d.source, DocumentSource::ContainerUpload { .. }))
    }

    /// Checks the base64 documents against `limits`, the provider's, or refuses them by name when the provider
    /// declares none. Runs before anything is reserved, loaded or sent. `InferenceClient::check` runs it with the
    /// client's provider, so prefer that one: it also checks the mode and the request's shape.
    pub fn check_documents(
        &self,
        provider: &'static str,
        limits: Option<DocumentLimits>,
    ) -> Result<(), InferenceError> {
        let mut other = self.prompt.len() + self.system.as_ref().map_or(0, String::len);
        for d in &self.documents {
            other += d.title.as_ref().map_or(0, String::len);
            match &d.source {
                DocumentSource::Text(t) => other += t.len(),
                DocumentSource::ContainerUpload { file_id, .. } => other += file_id.len(),
                DocumentSource::Base64 { .. } => {}
            }
        }
        check_documents(provider, limits, &self.documents, other)
    }
}

/// The flat, provider-neutral form of a request. It can say both `citations: true` and `output_schema`, so
/// [`RequestSpec::build`] checks the pair at run time. A deserialized request goes through the same check.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RequestSpec {
    pub model: String,
    #[serde(default)]
    pub system: Option<String>,
    #[serde(default)]
    pub documents: Vec<Document>,
    pub prompt: String,
    #[serde(default)]
    pub citations: bool,
    #[serde(default)]
    pub output_schema: Option<Value>,
    pub max_output_tokens: u64,
    #[serde(default)]
    pub input_token_estimate: Option<u64>,
    #[serde(default)]
    pub quote_paths: Vec<JsonPointer>,
}

impl fmt::Debug for RequestSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RequestSpec")
            .field("model", &self.model)
            .field("documents", &self.documents.len())
            .field("prompt_bytes", &self.prompt.len())
            .field("citations", &self.citations)
            .field("structured", &self.output_schema.is_some())
            .finish()
    }
}

impl RequestSpec {
    /// The request this spec describes, or the refusal when it asks for citations and a structured output together.
    pub fn build(self) -> Result<InferenceRequest, InferenceError> {
        if self.citations && self.output_schema.is_some() {
            return Err(InferenceError::CitationsWithStructuredOutput);
        }
        let mode = if self.citations {
            RequestMode::Citations
        } else if let Some(schema) = self.output_schema {
            RequestMode::Structured(schema)
        } else {
            RequestMode::Text
        };
        Ok(InferenceRequest {
            model: self.model,
            system: self.system,
            documents: self.documents,
            prompt: self.prompt,
            mode,
            max_output_tokens: self.max_output_tokens,
            input_token_estimate: self.input_token_estimate,
            quote_paths: self.quote_paths,
        })
    }
}
