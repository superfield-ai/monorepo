//! The `Provider` trait: one model API's wire, as a codec. A provider turns a request into bytes and bytes into a
//! decoded response. It never sends anything. The client sends every request through `melt-http`, so an adapter,
//! bought or written, cannot bring its own HTTP client, TLS or retry policy.
//!
//! Batches follow the Message Batches shape (submit, poll, results as JSON lines, cancel), written once here as
//! default methods over each item's single-call body. An adapter that encodes and decodes single calls gets batches
//! from them. Melt writes this part under every option of the vendor decision (`melt/docs/decisions.md`,
//! 2026-11-04), because no library that passes the transport filter covers batches.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;

use crate::accounting::Usage;
use crate::citations::{Citation, CitationLocation};
use crate::document::DocumentLimits;
use crate::error::InferenceError;
use crate::request::InferenceRequest;
use crate::stop::StopReason;

/// How the key travels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Auth {
    /// `Authorization: Bearer <key>`, set by melt-http's bearer layer.
    Bearer,
    /// The key alone in this header, marked sensitive.
    Header(&'static str),
}

/// The modes and operations a provider declares. A mode it does not declare is refused with
/// `InferenceError::UnsupportedMode` before anything is reserved or sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    pub structured: bool,
    pub citations: bool,
    pub batches: bool,
    /// Base64 documents and the provider's published limits on them. `None` refuses a base64 document with
    /// `InferenceError::UnsupportedDocument` before anything is reserved or sent.
    pub base64_documents: Option<DocumentLimits>,
    /// Base64 PNG images, sent as `image` blocks. `false` refuses one with `InferenceError::UnsupportedDocument`
    /// before anything is reserved or sent.
    pub images: bool,
    /// Files API uploads and `container_upload` blocks with the code execution tool. `false` refuses a container
    /// upload with `InferenceError::UnsupportedDocument` before anything is reserved or sent.
    pub files: bool,
}

/// A request ready for the transport. `path` is joined to the client's base URL. `headers` never carries the key:
/// the client adds it from `Provider::auth`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireRequest {
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// One decoded response.
#[derive(Clone, PartialEq, Default)]
pub struct Decoded {
    /// The provider's message id, when it reports one.
    pub id: Option<String>,
    pub text: String,
    pub citations: Vec<Citation>,
    pub usage: Usage,
    /// Why the model stopped, mapped by the adapter. `None` when the provider reports nothing.
    pub stop_reason: Option<StopReason>,
}

impl std::fmt::Debug for Decoded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Decoded")
            .field("id", &self.id)
            .field("text_bytes", &self.text.len())
            .field("citations", &self.citations.len())
            .field("usage", &self.usage)
            .field("stop_reason", &self.stop_reason)
            .finish()
    }
}

/// A batch as the provider reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchStatus {
    pub id: String,
    /// The provider's word for the state, such as `in_progress`, `canceling` or `ended`.
    pub processing_status: String,
}

impl BatchStatus {
    pub fn ended(&self) -> bool {
        self.processing_status == "ended"
    }
}

/// A batch in the provider's list, newest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedBatch {
    pub status: BatchStatus,
    /// Seconds since the Unix epoch, from the provider's `created_at`.
    pub created_at: u64,
}

/// One page of the provider's batch list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchPage {
    pub batches: Vec<ListedBatch>,
    pub has_more: bool,
    /// The cursor for the next page, the id of the last batch of this one.
    pub last_id: Option<String>,
}

/// Seconds since the Unix epoch of an RFC 3339 UTC time such as `2024-09-24T00:00:00.123456Z`. `None` when the text
/// is not that shape.
pub fn parse_rfc3339_secs(text: &str) -> Option<u64> {
    let b = text.as_bytes();
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let num = |a: usize, z: usize| text.get(a..z)?.parse::<i64>().ok();
    let (y, m, d) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (h, mi, sec) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    // Days from civil (Howard Hinnant).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days * 86_400 + h * 3600 + mi * 60 + sec).ok()
}

/// One batch item's outcome. Every variant carries the usage the provider reported for it, zero when none.
#[derive(Debug, Clone, PartialEq)]
pub enum ItemOutcome {
    Succeeded(Decoded),
    Errored {
        error_type: String,
        message: String,
        usage: Usage,
    },
    Canceled {
        usage: Usage,
    },
    Expired {
        usage: Usage,
    },
}

impl ItemOutcome {
    pub fn usage(&self) -> Usage {
        match self {
            ItemOutcome::Succeeded(d) => d.usage,
            ItemOutcome::Errored { usage, .. }
            | ItemOutcome::Canceled { usage }
            | ItemOutcome::Expired { usage } => *usage,
        }
    }
}

/// A JSON parse failure, described by position and category only. serde_json's own message can quote the input,
/// and the input can hold document text.
pub fn malformed(e: &serde_json::Error) -> InferenceError {
    InferenceError::MalformedResponse(format!(
        "{:?} error at line {} column {}",
        e.classify(),
        e.line(),
        e.column()
    ))
}

pub trait Provider: Send + Sync + 'static {
    /// A short stable name, used in spans and errors.
    fn name(&self) -> &'static str;

    fn capabilities(&self) -> Capabilities;

    fn auth(&self) -> Auth;

    /// The single-call request for `req`.
    fn encode_call(&self, req: &InferenceRequest) -> Result<WireRequest, InferenceError>;

    /// The response to `req`, from a 2xx body.
    fn decode_call(&self, req: &InferenceRequest, body: &[u8]) -> Result<Decoded, InferenceError>;

    /// Headers every batch call carries besides the key, such as a protocol version.
    fn batch_headers(&self) -> Vec<(String, String)> {
        vec![("content-type".into(), "application/json".into())]
    }

    /// The Files API collection path. Upload is `POST {root}`, delete `DELETE {root}/{id}`.
    fn files_root(&self) -> &'static str {
        "/v1/files"
    }

    /// Headers every Files API call carries besides the key and the content type the client writes, such as a
    /// protocol version.
    fn file_headers(&self) -> Vec<(String, String)> {
        Vec::new()
    }

    /// The batch collection path. Poll is `{root}/{id}`, results `{root}/{id}/results`, cancel
    /// `{root}/{id}/cancel`.
    fn batch_root(&self) -> &'static str {
        "/v1/messages/batches"
    }

    /// The submit request: `{"requests":[{"custom_id":..,"params":<single-call body>}, ..]}`, written byte for
    /// byte so the body is each item's single-call body unchanged.
    fn encode_batch(
        &self,
        items: &[(String, InferenceRequest)],
    ) -> Result<WireRequest, InferenceError> {
        let mut body = Vec::from(&b"{\"requests\":["[..]);
        for (i, (custom_id, req)) in items.iter().enumerate() {
            if i > 0 {
                body.push(b',');
            }
            let call = self.encode_call(req)?;
            body.extend_from_slice(b"{\"custom_id\":");
            body.extend_from_slice(
                serde_json::to_string(custom_id)
                    .map_err(|e| InferenceError::InvalidRequest(e.to_string()))?
                    .as_bytes(),
            );
            body.extend_from_slice(b",\"params\":");
            body.extend_from_slice(&call.body);
            body.push(b'}');
        }
        body.extend_from_slice(b"]}");
        Ok(WireRequest {
            path: self.batch_root().to_string(),
            headers: self.batch_headers(),
            body,
        })
    }

    /// The list request, newest batch first. `after` is the cursor of a previous page.
    fn batch_list_path(&self, after: Option<&str>) -> String {
        match after {
            None => format!("{}?limit=100", self.batch_root()),
            Some(id) => format!("{}?limit=100&after_id={id}", self.batch_root()),
        }
    }

    /// One page of `{"data":[{"id","processing_status","created_at"}, ..],"has_more":..,"last_id":..}`.
    fn decode_batch_list(&self, body: &[u8]) -> Result<BatchPage, InferenceError> {
        #[derive(Deserialize)]
        struct Row {
            id: String,
            processing_status: String,
            created_at: String,
        }
        #[derive(Deserialize)]
        struct Wire {
            data: Vec<Row>,
            #[serde(default)]
            has_more: bool,
            #[serde(default)]
            last_id: Option<String>,
        }
        let w: Wire = serde_json::from_slice(body).map_err(|e| malformed(&e))?;
        let mut batches = Vec::with_capacity(w.data.len());
        for r in w.data {
            let created_at = parse_rfc3339_secs(&r.created_at).ok_or_else(|| {
                InferenceError::MalformedResponse(format!("created_at {:?}", r.created_at))
            })?;
            batches.push(ListedBatch {
                status: BatchStatus {
                    id: r.id,
                    processing_status: r.processing_status,
                },
                created_at,
            });
        }
        Ok(BatchPage {
            batches,
            has_more: w.has_more,
            last_id: w.last_id,
        })
    }

    fn decode_batch_status(&self, body: &[u8]) -> Result<BatchStatus, InferenceError> {
        #[derive(Deserialize)]
        struct Wire {
            id: String,
            processing_status: String,
        }
        let w: Wire = serde_json::from_slice(body).map_err(|e| malformed(&e))?;
        Ok(BatchStatus {
            id: w.id,
            processing_status: w.processing_status,
        })
    }

    /// The results file: one JSON object per line, `{"custom_id":..,"result":{"type":..}}`. A succeeded item's
    /// `message` is decoded with `decode_call` against the request it answers. An item whose request is unknown, as
    /// after `adopt_batch`, is decoded as plain text.
    fn decode_batch_results(
        &self,
        requests: &BTreeMap<String, InferenceRequest>,
        body: &[u8],
    ) -> Result<Vec<(String, ItemOutcome)>, InferenceError> {
        #[derive(Deserialize)]
        struct Line {
            custom_id: String,
            result: Value,
        }
        let text = std::str::from_utf8(body)
            .map_err(|_| InferenceError::MalformedResponse("results are not UTF-8".into()))?;
        let fallback = InferenceRequest::new("unknown", "", 1);
        let mut out = Vec::new();
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            let l: Line = serde_json::from_str(line).map_err(|e| malformed(&e))?;
            let usage = l
                .result
                .get("usage")
                .map(usage_from)
                .transpose()?
                .unwrap_or_default();
            let kind = l.result.get("type").and_then(Value::as_str).unwrap_or("");
            let outcome = match kind {
                "succeeded" => {
                    let message = l.result.get("message").ok_or_else(|| {
                        InferenceError::MalformedResponse("succeeded item has no message".into())
                    })?;
                    let bytes = serde_json::to_vec(message).map_err(|e| malformed(&e))?;
                    let req = requests.get(&l.custom_id).unwrap_or(&fallback);
                    ItemOutcome::Succeeded(self.decode_call(req, &bytes)?)
                }
                "errored" => {
                    // The provider wraps the error: `{"error":{"type":"error","error":{"type":..,"message":..}}}`.
                    // The inner object names the failure. A flat `{"error":{"type":..,"message":..}}` is read too.
                    let inner = l
                        .result
                        .pointer("/error/error")
                        .filter(|e| e.is_object())
                        .or_else(|| {
                            l.result
                                .get("error")
                                .filter(|e| e.get("type").and_then(Value::as_str) != Some("error"))
                        });
                    let field = |k: &str| {
                        inner
                            .and_then(|e| e.get(k))
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    };
                    ItemOutcome::Errored {
                        error_type: field("type").unwrap_or_else(|| "unknown".into()),
                        message: field("message").unwrap_or_default(),
                        usage,
                    }
                }
                "canceled" => ItemOutcome::Canceled { usage },
                "expired" => ItemOutcome::Expired { usage },
                _ => {
                    return Err(InferenceError::MalformedResponse(
                        "unknown batch result type".into(),
                    ))
                }
            };
            out.push((l.custom_id, outcome));
        }
        Ok(out)
    }
}

/// `usage` in the Messages shape.
pub fn usage_from(v: &Value) -> Result<Usage, InferenceError> {
    #[derive(Deserialize)]
    struct Wire {
        #[serde(default)]
        input_tokens: u64,
        #[serde(default)]
        output_tokens: u64,
        #[serde(default)]
        cache_read_input_tokens: Option<u64>,
        #[serde(default)]
        cache_creation_input_tokens: Option<u64>,
    }
    let w = Wire::deserialize(v).map_err(|e| malformed(&e))?;
    Ok(Usage {
        input_tokens: w.input_tokens,
        output_tokens: w.output_tokens,
        cache_read_input_tokens: w.cache_read_input_tokens.unwrap_or(0),
        cache_creation_input_tokens: w.cache_creation_input_tokens.unwrap_or(0),
    })
}

/// A Messages-shaped response body: `content` blocks of type `text`, each with optional `citations`, a
/// `stop_reason` and `usage`.
pub fn decode_messages(body: &[u8]) -> Result<Decoded, InferenceError> {
    #[derive(Deserialize)]
    struct Block {
        #[serde(rename = "type")]
        kind: String,
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        citations: Option<Vec<Value>>,
    }
    #[derive(Deserialize)]
    struct Wire {
        #[serde(default)]
        id: Option<String>,
        content: Vec<Block>,
        #[serde(default)]
        stop_reason: Option<String>,
        usage: Value,
    }
    let w: Wire = serde_json::from_slice(body).map_err(|e| malformed(&e))?;
    let mut text = String::new();
    let mut citations = Vec::new();
    for b in w.content {
        if b.kind != "text" {
            continue;
        }
        text.push_str(b.text.as_deref().unwrap_or(""));
        for c in b.citations.unwrap_or_default() {
            citations.push(citation_from(&c)?);
        }
    }
    Ok(Decoded {
        id: w.id,
        text,
        citations,
        usage: usage_from(&w.usage)?,
        stop_reason: w.stop_reason.as_deref().map(StopReason::from_messages),
    })
}

fn citation_from(c: &Value) -> Result<Citation, InferenceError> {
    let num = |k: &str| c.get(k).and_then(Value::as_u64);
    let bad = || InferenceError::MalformedResponse("citation is missing a field".into());
    let kind = c.get("type").and_then(Value::as_str).ok_or_else(bad)?;
    let location = match kind {
        "char_location" => CitationLocation::Chars {
            start: num("start_char_index").ok_or_else(bad)?,
            end: num("end_char_index").ok_or_else(bad)?,
        },
        "page_location" => CitationLocation::Pages {
            start: num("start_page_number").ok_or_else(bad)?,
            end: num("end_page_number").ok_or_else(bad)?,
        },
        "content_block_location" => CitationLocation::Blocks {
            start: num("start_block_index").ok_or_else(bad)?,
            end: num("end_block_index").ok_or_else(bad)?,
        },
        _ => {
            return Err(InferenceError::MalformedResponse(
                "unknown citation type".into(),
            ))
        }
    };
    Ok(Citation {
        document_index: num("document_index").ok_or_else(bad)? as usize,
        cited_text: c
            .get("cited_text")
            .and_then(Value::as_str)
            .ok_or_else(bad)?
            .to_string(),
        location,
    })
}

#[cfg(test)]
mod rfc3339_tests {
    use super::parse_rfc3339_secs;

    #[test]
    fn parses_utc_times() {
        assert_eq!(parse_rfc3339_secs("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_rfc3339_secs("2024-09-24T12:30:45.123456Z"),
            Some(1_727_181_045)
        );
        assert_eq!(parse_rfc3339_secs("not a time"), None);
    }
}
