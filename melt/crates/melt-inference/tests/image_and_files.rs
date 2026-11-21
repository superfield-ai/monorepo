//! A PNG goes as a base64 `image` block, and a DOCX or XLSX is uploaded unchanged through the Files API and passed as
//! a `container_upload` block with the code execution tool, from both adapters, on single calls and in batches. Every
//! request goes to the model-service double over real HTTP. No test calls the live API.

mod common;

use common::{client_with, Double, Reply, BIG_CAP, SENTINEL_KEY};
use melt_inference::{
    ApiKey, Auth, Capabilities, Decoded, Document, InferenceClient, InferenceError,
    InferenceRequest, Provider, ReferenceProvider, StaticKey, UploadedFile, WireRequest,
    FILES_API_MAX_BYTES,
};
use melt_test::model::code_execution_message;
use serde_json::{json, Value};

/// Not a real PNG: the adapters and the double never read an image's bytes, only carry them. Every byte value is in
/// it, so the base64 covers the whole alphabet.
fn png_bytes() -> Vec<u8> {
    let mut b = b"\x89PNG\r\n\x1a\n".to_vec();
    b.extend(0..=255u8);
    b
}

/// Stand-ins for an office file: a zip header, every byte value, CR LF pairs, and a run that looks like a multipart
/// delimiter, so an upload that changes or splits the bytes is caught.
fn office_bytes(tag: &str) -> Vec<u8> {
    let mut b = b"PK\x03\x04".to_vec();
    b.extend(0..=255u8);
    b.extend_from_slice(b"\r\n--not-a-boundary\r\n\r\n");
    b.extend_from_slice(tag.as_bytes());
    b
}

const DOCX: &str = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
const XLSX: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";

fn key() -> StaticKey {
    StaticKey(ApiKey::new(SENTINEL_KEY))
}

fn tool() -> Value {
    json!([{"type": "code_execution_20260521", "name": "code_execution"}])
}

/// The user content blocks of a Messages body.
fn content(body: &Value) -> Vec<Value> {
    body["messages"][0]["content"]
        .as_array()
        .expect("the user content is an array")
        .clone()
}

/// Builds a fresh adapter.
type Make = Box<dyn Fn() -> Box<dyn Provider>>;

/// Every adapter the tests run: the reference adapter, and the bought rig-core one with its feature.
fn adapters() -> Vec<(&'static str, Make)> {
    #[cfg_attr(not(feature = "bought-adapter"), allow(unused_mut))]
    let mut v: Vec<(&'static str, Make)> = vec![(
        "reference",
        Box::new(|| Box::new(ReferenceProvider::new()) as Box<dyn Provider>),
    )];
    #[cfg(feature = "bought-adapter")]
    v.push((
        "rig",
        Box::new(|| {
            Box::new(melt_inference::bought::RigProvider::anthropic("model-a")) as Box<dyn Provider>
        }),
    ));
    v
}

/// A boxed provider as a `Provider`, so `client_with` takes it.
struct Boxed(Box<dyn Provider>);

impl Provider for Boxed {
    fn name(&self) -> &'static str {
        self.0.name()
    }
    fn capabilities(&self) -> Capabilities {
        self.0.capabilities()
    }
    fn auth(&self) -> Auth {
        self.0.auth()
    }
    fn encode_call(&self, req: &InferenceRequest) -> Result<WireRequest, InferenceError> {
        self.0.encode_call(req)
    }
    fn decode_call(&self, req: &InferenceRequest, body: &[u8]) -> Result<Decoded, InferenceError> {
        self.0.decode_call(req, body)
    }
    fn batch_headers(&self) -> Vec<(String, String)> {
        self.0.batch_headers()
    }
    fn file_headers(&self) -> Vec<(String, String)> {
        self.0.file_headers()
    }
}

fn client_for(double: &Double, provider: Box<dyn Provider>) -> InferenceClient {
    client_with(double, Boxed(provider), key(), BIG_CAP).0
}

#[tokio::test]
async fn a_png_goes_as_a_base64_image_block() {
    for (name, make) in adapters() {
        let double = Double::start().await;
        let c = client_for(&double, make());
        let out = c
            .call(
                InferenceRequest::new("model-a", "What does the chart show?", 64)
                    .document(Document::png(&png_bytes())),
            )
            .await
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(out.text, "ok", "{name}");
        let reqs = double.requests();
        assert_eq!(reqs.len(), 1, "{name}");
        let blocks = content(&reqs[0].json());
        assert_eq!(
            blocks[0],
            json!({"type": "image", "source": {
                "type": "base64",
                "media_type": "image/png",
                "data": melt_inference::document::encode_base64(&png_bytes()),
            }}),
            "{name}"
        );
        assert_eq!(blocks[1]["type"], "text", "{name}");
        assert_eq!(blocks[1]["text"], "What does the chart show?", "{name}");
        assert_eq!(blocks.len(), 2, "{name}");
        assert!(reqs[0].json().get("tools").is_none(), "{name}: no tools");
        double.stop();
    }
}

/// The one part of a recorded multipart body, split by the test's own reading of RFC 7578: the part's header lines
/// and its data.
fn one_part(content_type: &str, body: &[u8]) -> (String, Vec<u8>) {
    let boundary = content_type
        .strip_prefix("multipart/form-data; boundary=")
        .expect("a multipart/form-data content type with a boundary");
    let delimiter = format!("--{boundary}");
    let count = body
        .windows(delimiter.len())
        .filter(|w| *w == delimiter.as_bytes())
        .count();
    assert_eq!(count, 2, "one opening and one closing delimiter: one part");
    let open = format!("{delimiter}\r\n");
    let close = format!("\r\n{delimiter}--\r\n");
    assert!(body.starts_with(open.as_bytes()));
    assert!(body.ends_with(close.as_bytes()));
    let inner = &body[open.len()..body.len() - close.len()];
    let split = inner
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("a header end");
    (
        String::from_utf8(inner[..split].to_vec()).unwrap(),
        inner[split + 4..].to_vec(),
    )
}

#[tokio::test]
async fn an_office_file_uploads_unchanged() {
    for (name, make) in adapters() {
        let double = Double::start().await;
        let c = client_for(&double, make());
        let bytes = office_bytes("docx");
        let uploaded = c.upload_file("report.docx", DOCX, &bytes).await.unwrap();
        let held = double.files();
        assert_eq!(held.len(), 1, "{name}");
        let (id, file) = held.iter().next().unwrap();
        assert_eq!(
            file.bytes, bytes,
            "{name}: the double holds the bytes unchanged"
        );
        assert_eq!(
            uploaded,
            UploadedFile {
                id: id.clone(),
                size_bytes: bytes.len() as u64
            },
            "{name}: the returned id is the double's"
        );
        assert_eq!(file.filename, "report.docx", "{name}");
        assert_eq!(file.media_type, DOCX, "{name}");

        let reqs = double.requests();
        assert_eq!(reqs.len(), 1, "{name}");
        let r = &reqs[0];
        assert_eq!((r.method.as_str(), r.path.as_str()), ("POST", "/v1/files"));
        let (head, data) = one_part(r.header("content-type").unwrap(), &r.body);
        let head = head.to_ascii_lowercase();
        assert!(
            head.contains(
                "content-disposition: form-data; name=\"file\"; filename=\"report.docx\""
            ),
            "{name}: {head}"
        );
        assert!(
            head.contains(&format!("content-type: {DOCX}")),
            "{name}: {head}"
        );
        assert_eq!(data, bytes, "{name}: the part carries the bytes unchanged");
        assert_key_header(c_auth(&make), r);
        double.stop();
    }
}

fn c_auth(make: &dyn Fn() -> Box<dyn Provider>) -> Auth {
    make().auth()
}

fn assert_key_header(auth: Auth, r: &common::Recorded) {
    match auth {
        Auth::Bearer => assert_eq!(
            r.header("authorization"),
            Some(format!("Bearer {SENTINEL_KEY}").as_str())
        ),
        Auth::Header(name) => assert_eq!(r.header(name), Some(SENTINEL_KEY)),
    }
}

#[tokio::test]
async fn a_container_upload_carries_the_code_execution_tool() {
    for (name, make) in adapters() {
        let double = Double::start().await;
        let c = client_for(&double, make());
        let docx = c
            .upload_file("report.docx", DOCX, &office_bytes("docx"))
            .await
            .unwrap();
        let xlsx = c
            .upload_file("figures.xlsx", XLSX, &office_bytes("xlsx"))
            .await
            .unwrap();
        c.call(
            InferenceRequest::new("model-a", "Summarize both files.", 256)
                .document(Document::container_upload(&docx))
                .document(Document::new("A note between them."))
                .document(Document::container_upload(&xlsx)),
        )
        .await
        .unwrap_or_else(|e| panic!("{name}: {e}"));
        let reqs = double.requests();
        assert_eq!(reqs.len(), 3, "{name}");
        let body = reqs[2].json();
        assert_eq!(reqs[2].path, "/v1/messages", "{name}");
        assert_eq!(body["tools"], tool(), "{name}: the tool once");
        let blocks = content(&body);
        assert_eq!(blocks.len(), 4, "{name}: {blocks:?}");
        assert_eq!(
            blocks[0],
            json!({"type": "container_upload", "file_id": docx.id}),
            "{name}"
        );
        assert_eq!(blocks[1]["type"], "document", "{name}");
        assert_eq!(
            blocks[2],
            json!({"type": "container_upload", "file_id": xlsx.id}),
            "{name}"
        );
        assert_eq!(blocks[3]["type"], "text", "{name}");
        let text = String::from_utf8(reqs[2].body.clone()).unwrap();
        assert_eq!(
            text.matches("code_execution_20260521").count(),
            1,
            "{name}: the tool is written exactly once"
        );
        double.stop();
    }
}

#[tokio::test]
async fn a_batch_carries_images_and_container_uploads() {
    for (name, make) in adapters() {
        let double = Double::start().await;
        let c = client_for(&double, make());
        let docx = c
            .upload_file("report.docx", DOCX, &office_bytes("docx"))
            .await
            .unwrap();
        let xlsx = c
            .upload_file("figures.xlsx", XLSX, &office_bytes("xlsx"))
            .await
            .unwrap();
        let items = vec![
            (
                "png".to_string(),
                InferenceRequest::new("model-a", "Read the chart.", 64)
                    .document(Document::png(&png_bytes())),
            ),
            (
                "docx".to_string(),
                InferenceRequest::new("model-a", "Read the report.", 64)
                    .document(Document::container_upload(&docx)),
            ),
            (
                "xlsx".to_string(),
                InferenceRequest::new("model-a", "Read the sheet.", 64)
                    .document(Document::container_upload(&xlsx)),
            ),
        ];
        let provider = make();
        let handle = c
            .submit_batch(items.clone())
            .await
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let reqs = double.requests();
        let submitted = reqs.last().unwrap().json();
        let requests = submitted["requests"].as_array().unwrap();
        assert_eq!(requests.len(), 3, "{name}");
        for ((id, req), item) in items.iter().zip(requests) {
            assert_eq!(item["custom_id"], id.as_str(), "{name}");
            let single: Value =
                serde_json::from_slice(&provider.encode_call(req).unwrap().body).unwrap();
            assert_eq!(
                item["params"], single,
                "{name}: {id} is its single-call body"
            );
        }
        let png = content(&requests[0]["params"]);
        assert_eq!(png[0]["type"], "image", "{name}");
        assert_eq!(png[0]["source"]["media_type"], "image/png", "{name}");
        assert!(requests[0]["params"].get("tools").is_none(), "{name}");
        for (i, file) in [(1, &docx), (2, &xlsx)] {
            let params = &requests[i]["params"];
            assert_eq!(
                content(params)[0],
                json!({"type": "container_upload", "file_id": file.id}),
                "{name}"
            );
            assert_eq!(params["tools"], tool(), "{name}");
        }
        c.wait_batch(&handle).await.unwrap();
        let results = c.fetch_batch(handle).await.unwrap();
        assert_eq!(results.items.len(), 3, "{name}");
        for item in &results.items {
            let done = item
                .outcome
                .as_ref()
                .unwrap_or_else(|e| panic!("{name}: {} {e:?}", item.custom_id));
            assert_eq!(done.text, format!("answer {}", item.custom_id), "{name}");
        }
        double.stop();
    }
}

#[tokio::test]
async fn a_code_execution_reply_decodes_to_its_text() {
    for (name, make) in adapters() {
        let double = Double::start().await;
        let reply = code_execution_message("The total is 42.", "python3 sum.py", "42\n");
        double.push(Reply::json(200, reply.clone()));
        double.with(|s| {
            s.item_results.insert(
                "sheet".into(),
                json!({"type": "succeeded", "message": reply.clone()}),
            );
        });
        let c = client_for(&double, make());
        let xlsx = c
            .upload_file("figures.xlsx", XLSX, &office_bytes("xlsx"))
            .await
            .unwrap();
        let req = InferenceRequest::new("model-a", "Sum column B.", 256)
            .document(Document::container_upload(&xlsx));
        let out = c
            .call(req.clone())
            .await
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(out.text, "The total is 42.", "{name}: the call");
        let handle = c.submit_batch(vec![("sheet".into(), req)]).await.unwrap();
        c.wait_batch(&handle).await.unwrap();
        let results = c.fetch_batch(handle).await.unwrap();
        let done = results.items[0]
            .outcome
            .as_ref()
            .unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert_eq!(done.text, "The total is 42.", "{name}: the batch result");
        double.stop();
    }
}

#[tokio::test]
async fn a_deleted_file_is_gone() {
    for (name, make) in adapters() {
        let double = Double::start().await;
        let c = client_for(&double, make());
        let f = c
            .upload_file("report.docx", DOCX, &office_bytes("docx"))
            .await
            .unwrap();
        assert!(double.files().contains_key(&f.id), "{name}");
        c.delete_file(&f.id).await.unwrap();
        let reqs = double.requests();
        let r = reqs.last().unwrap();
        assert_eq!(
            (r.method.as_str(), r.path.clone()),
            ("DELETE", format!("/v1/files/{}", f.id)),
            "{name}"
        );
        assert!(
            double.files().is_empty(),
            "{name}: the double holds no file"
        );
        match c.delete_file(&f.id).await {
            Err(InferenceError::FileNotFound { id }) => assert_eq!(id, f.id, "{name}"),
            other => panic!("{name}: {other:?}"),
        }
        double.stop();
    }
}

#[cfg(feature = "bought-adapter")]
#[tokio::test]
async fn the_bought_adapter_pins_its_version() {
    use melt_inference::bought::RigProvider;
    for (version, provider) in [
        (
            "2026-10-21",
            RigProvider::anthropic("model-a").with_version("2026-10-21"),
        ),
        // rig-core 0.46's own default, unchanged when no version is pinned.
        ("2023-06-01", RigProvider::anthropic("model-a")),
    ] {
        let double = Double::start().await;
        let (c, _) = client_with(&double, provider, key(), BIG_CAP);
        c.call(InferenceRequest::new("model-a", "Say ok.", 16))
            .await
            .unwrap();
        c.submit_batch(vec![(
            "a".into(),
            InferenceRequest::new("model-a", "Say ok.", 16),
        )])
        .await
        .unwrap();
        c.upload_file("report.docx", DOCX, &office_bytes("docx"))
            .await
            .unwrap();
        let reqs = double.requests();
        let paths: Vec<&str> = reqs.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(paths, ["/v1/messages", "/v1/messages/batches", "/v1/files"]);
        for r in &reqs {
            assert_eq!(
                r.header("anthropic-version"),
                Some(version),
                "{} {}",
                r.method,
                r.path
            );
        }
        double.stop();
    }
}

#[tokio::test]
async fn an_oversized_upload_sends_nothing() {
    let double = Double::start().await;
    let c = client_for(&double, Box::new(ReferenceProvider::new()));
    // Zeroed pages the allocator never touches: the size check runs before any byte is read.
    let big = vec![0u8; FILES_API_MAX_BYTES as usize + 1];
    match c.upload_file("huge.docx", DOCX, &big).await {
        Err(InferenceError::FileTooLarge { bytes, limit }) => {
            assert_eq!((bytes, limit), (500_000_001, 500_000_000))
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(double.count(), 0, "the double recorded no request");
    double.stop();
}

/// The reference adapter declaring neither images nor files.
struct NoMedia;

impl Provider for NoMedia {
    fn name(&self) -> &'static str {
        "no-media"
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            images: false,
            files: false,
            ..ReferenceProvider::new().capabilities()
        }
    }
    fn auth(&self) -> Auth {
        ReferenceProvider::new().auth()
    }
    fn encode_call(&self, req: &InferenceRequest) -> Result<WireRequest, InferenceError> {
        ReferenceProvider::new().encode_call(req)
    }
    fn decode_call(&self, req: &InferenceRequest, body: &[u8]) -> Result<Decoded, InferenceError> {
        ReferenceProvider::new().decode_call(req, body)
    }
}

#[tokio::test]
async fn a_provider_without_images_or_files_refuses_them() {
    let double = Double::start().await;
    let (c, _) = client_with(&double, NoMedia, key(), BIG_CAP);
    let file = UploadedFile {
        id: "file_9".into(),
        size_bytes: 1000,
    };
    let cases = [
        (Document::png(&png_bytes()), "image/png"),
        (Document::container_upload(&file), "container_upload"),
    ];
    for (doc, expected) in cases {
        let req = InferenceRequest::new("model-a", "Read it.", 64).document(doc);
        match c.call(req.clone()).await {
            Err(InferenceError::UnsupportedDocument {
                provider,
                media_type,
            }) => assert_eq!((provider, media_type), ("no-media", expected)),
            other => panic!("{expected}: {other:?}"),
        }
        match c.submit_batch(vec![("a".into(), req)]).await {
            Err(InferenceError::BatchItem { error, .. }) => assert!(
                matches!(*error, InferenceError::UnsupportedDocument { media_type, .. } if media_type == expected),
                "{expected}: {error:?}"
            ),
            other => panic!("{expected}: {other:?}"),
        }
    }
    assert!(matches!(
        c.upload_file("report.docx", DOCX, b"PK").await,
        Err(InferenceError::UnsupportedDocument { .. })
    ));
    assert_eq!(double.count(), 0, "nothing reached the double");
    assert_eq!(c.ledger().reserved_micros, 0, "nothing was reserved");
    double.stop();
}

#[test]
fn a_container_upload_estimate_counts_its_size_and_round_trips_as_json() {
    let file = UploadedFile {
        id: "file_1".into(),
        size_bytes: 3000,
    };
    let req =
        InferenceRequest::new("model-a", "abc", 10).document(Document::container_upload(&file));
    // 3 prompt bytes and 3000 file bytes at one token per three bytes.
    assert_eq!(req.estimated_input_tokens(), 1001);
    let doc = Document::container_upload(&file);
    let text = serde_json::to_value(&doc).unwrap();
    assert_eq!(text, json!({"file_id": "file_1", "size_bytes": 3000}));
    assert_eq!(serde_json::from_value::<Document>(text).unwrap(), doc);
    let png = Document::png(b"\x89PNG");
    let text = serde_json::to_value(&png).unwrap();
    assert_eq!(text["media_type"], "image/png");
    assert_eq!(serde_json::from_value::<Document>(text).unwrap(), png);
    assert!(serde_json::from_value::<Document>(
        json!({"file_id": "f", "text": "x", "size_bytes": 1})
    )
    .is_err());
}
