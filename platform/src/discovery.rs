//! The agent discovery document. It is one static, versioned JSON file compiled into the binary and
//! served without authentication at `GET /.well-known/superfield-agent.json`. It names the claim
//! endpoints and the key requirements an agent must meet. It carries no credential and never
//! changes per caller, so it can be cached and compared byte for byte with the source file.

use melt_http::{full, header, Request, Response, StatusCode};

/// The path the document is served at. The auth layer leaves it open.
pub const PATH: &str = "/.well-known/superfield-agent.json";

/// The document, verbatim from `contracts/agent-discovery.v1.json`.
pub const DOCUMENT: &str = include_str!("../contracts/agent-discovery.v1.json");

/// The protocol version the served document declares.
pub const PROTOCOL_VERSION: &str = "1";

pub async fn serve(_req: Request) -> Response {
    let mut res = http::Response::new(full(DOCUMENT));
    *res.status_mut() = StatusCode::OK;
    let headers = res.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/json"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("public, max-age=300"),
    );
    headers.insert(
        header::HeaderName::from_static("superfield-protocol-version"),
        header::HeaderValue::from_static(PROTOCOL_VERSION),
    );
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_document_is_json_and_declares_its_version() {
        let doc: serde_json::Value = serde_json::from_str(DOCUMENT).expect("valid JSON");
        assert_eq!(doc["protocol"], "superfield-agent-onboarding");
        assert_eq!(doc["protocol_version"], PROTOCOL_VERSION);
    }

    #[test]
    fn the_document_names_the_claim_endpoint_and_key_requirements() {
        let doc: serde_json::Value = serde_json::from_str(DOCUMENT).unwrap();
        assert_eq!(doc["claim"]["challenge_path"], "/v1/claims/challenges");
        assert_eq!(doc["claim"]["submit_path"], "/v1/claims");
        assert_eq!(doc["key"]["provider"], "ccsd");
        assert_eq!(doc["key"]["algorithm"], "ES256");
        assert_eq!(doc["key"]["exportable"], false);
    }

    #[test]
    fn the_document_carries_no_credential() {
        let doc: serde_json::Value = serde_json::from_str(DOCUMENT).unwrap();
        fn walk(v: &serde_json::Value) {
            if let Some(map) = v.as_object() {
                for (k, v) in map {
                    assert!(
                        !["token", "secret", "private_key", "bearer"].contains(&k.as_str()),
                        "credential-shaped key {k}"
                    );
                    walk(v);
                }
            }
            if let Some(list) = v.as_array() {
                list.iter().for_each(walk);
            }
        }
        walk(&doc);
    }
}
