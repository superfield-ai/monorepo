//! Serves the host page and the wasm bundle from `melt-http`.
//!
//! `GET /` returns the host HTML. The wasm file and its JavaScript glue are served under
//! digest-named paths (`/assets/<stem>.<sha256 prefix>.<ext>`) with the right content type and an
//! immutable `Cache-Control`, so a browser can cache them forever and a new build gets a new URL.
//! The host page is never cached, because it names the current digests. No other server is involved.

use std::collections::BTreeMap;
use std::sync::Arc;

use melt_http::{full, header, Response, Router, StatusCode};

use crate::pin::sha256_hex;

/// Length of the digest prefix in an asset path.
pub const DIGEST_LEN: usize = 16;
/// `Cache-Control` for a digest-named asset.
pub const IMMUTABLE: &str = "public, max-age=31536000, immutable";
/// `Cache-Control` for the host page.
pub const NO_CACHE: &str = "no-cache";

const WASM_TYPE: &str = "application/wasm";
const JS_TYPE: &str = "text/javascript; charset=utf-8";
const HTML_TYPE: &str = "text/html; charset=utf-8";

struct Asset {
    content_type: &'static str,
    bytes: bytes::Bytes,
}

/// The host page plus the glue and wasm files it loads.
pub struct Assets {
    title: String,
    glue_path: String,
    wasm_path: String,
    files: BTreeMap<String, Asset>,
}

fn digest_path(stem: &str, ext: &str, bytes: &[u8]) -> String {
    format!("{stem}.{}.{ext}", &sha256_hex(bytes)[..DIGEST_LEN])
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

impl Assets {
    /// `stem` names the files, such as `wham`. `glue` is the wasm-bindgen JavaScript module and
    /// `wasm` is the `.wasm` binary.
    pub fn new(
        title: &str,
        stem: &str,
        glue: impl Into<bytes::Bytes>,
        wasm: impl Into<bytes::Bytes>,
    ) -> Assets {
        let glue = glue.into();
        let wasm = wasm.into();
        let glue_name = digest_path(stem, "js", &glue);
        let wasm_name = digest_path(&format!("{stem}_bg"), "wasm", &wasm);
        let mut files = BTreeMap::new();
        files.insert(
            glue_name.clone(),
            Asset {
                content_type: JS_TYPE,
                bytes: glue,
            },
        );
        files.insert(
            wasm_name.clone(),
            Asset {
                content_type: WASM_TYPE,
                bytes: wasm,
            },
        );
        Assets {
            title: title.to_string(),
            glue_path: format!("/assets/{glue_name}"),
            wasm_path: format!("/assets/{wasm_name}"),
            files,
        }
    }

    /// Path of the JavaScript glue, with its digest.
    pub fn glue_path(&self) -> &str {
        &self.glue_path
    }

    /// Path of the wasm binary, with its digest.
    pub fn wasm_path(&self) -> &str {
        &self.wasm_path
    }

    /// The host HTML. The glue is a module. Its default export starts the wasm from the given path.
    pub fn host_html(&self) -> String {
        format!(
            "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
             <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
             <title>{title}</title>\n</head>\n<body>\n\
             <canvas id=\"wham-canvas\"></canvas>\n\
             <noscript>This page needs JavaScript and WebAssembly.</noscript>\n\
             <script type=\"module\">\n\
             import init from \"{glue}\";\n\
             await init(\"{wasm}\");\n\
             </script>\n</body>\n</html>\n",
            title = escape(&self.title),
            glue = self.glue_path,
            wasm = self.wasm_path,
        )
    }

    /// Add `GET /` and `GET /assets/:name` to a router.
    pub fn mount(self, router: Router) -> Router {
        let html = bytes::Bytes::from(self.host_html());
        let files = Arc::new(self.files);
        router
            .get("/", move |_| {
                let html = html.clone();
                async move { respond(HTML_TYPE, NO_CACHE, html) }
            })
            .get("/assets/:name", move |req| {
                let found = req.param("name").and_then(|n| files.get(n));
                let res = match found {
                    Some(a) => respond(a.content_type, IMMUTABLE, a.bytes.clone()),
                    None => melt_http::text(StatusCode::NOT_FOUND, "not found"),
                };
                async move { res }
            })
    }

    /// A router with only the host page and assets.
    pub fn router(self) -> Router {
        self.mount(Router::new())
    }
}

fn respond(content_type: &'static str, cache: &'static str, body: bytes::Bytes) -> Response {
    let mut res = http::Response::new(full(body));
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static(content_type),
    );
    h.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static(cache),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    res
}
