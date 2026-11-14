//! A static file server for the pages a test wants to drive, on `tiny_http`,
//! the small bought HTTP server `anomaly` also uses. It replaces the
//! `python3 -m http.server` the runner used to spawn. Nothing in it is
//! hand-written HTTP.

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;

/// Serves one directory on loopback until dropped.
pub struct StaticServer {
    server: Arc<tiny_http::Server>,
    worker: Option<JoinHandle<()>>,
    base_url: String,
}

impl StaticServer {
    /// Serve `root` on a free loopback port.
    pub fn serve(root: impl Into<PathBuf>) -> Result<Self, String> {
        let root: PathBuf = root.into();
        let root = root
            .canonicalize()
            .map_err(|e| format!("static root {}: {e}", root.display()))?;
        let listener =
            TcpListener::bind("127.0.0.1:0").map_err(|e| format!("static server bind: {e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("static server addr: {e}"))?
            .port();
        let server = Arc::new(
            tiny_http::Server::from_listener(listener, None)
                .map_err(|e| format!("static server: {e}"))?,
        );
        let worker_server = Arc::clone(&server);
        let worker = std::thread::spawn(move || {
            for request in worker_server.incoming_requests() {
                let _ = respond(&root, request);
            }
        });
        Ok(Self {
            server,
            worker: Some(worker),
            base_url: format!("http://127.0.0.1:{port}"),
        })
    }

    /// `http://127.0.0.1:<port>`, without a trailing slash.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// The URL of `path` under the served root. `path` starts with `/`.
    pub fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }
}

impl Drop for StaticServer {
    fn drop(&mut self) {
        self.server.unblock();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// The file `root/<path>`, or `index.html` for a directory. Paths that leave
/// the root are 404, so are missing files.
fn resolve(root: &Path, url_path: &str) -> Option<PathBuf> {
    let path = url_path.split('?').next().unwrap_or("");
    let mut file = root.to_path_buf();
    for part in path.split('/').filter(|p| !p.is_empty()) {
        if part == ".." || part == "." {
            return None;
        }
        file.push(part);
    }
    if file.is_dir() {
        file.push("index.html");
    }
    let file = file.canonicalize().ok()?;
    (file.starts_with(root) && file.is_file()).then_some(file)
}

fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("js") | Some("mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("wasm") => "application/wasm",
        Some("json") => "application/json",
        Some("png") => "image/png",
        Some("svg") => "image/svg+xml",
        Some("ttf") => "font/ttf",
        Some("woff2") => "font/woff2",
        _ => "application/octet-stream",
    }
}

fn respond(root: &Path, request: tiny_http::Request) -> std::io::Result<()> {
    let header = |name: &str, value: &str| {
        tiny_http::Header::from_bytes(name, value).expect("static header")
    };
    match resolve(root, request.url()) {
        Some(file) => {
            let body = std::fs::read(&file)?;
            let response = tiny_http::Response::from_data(body)
                .with_header(header("Content-Type", content_type(&file)))
                .with_header(header("Cache-Control", "no-store"));
            request.respond(response)
        }
        None => {
            request.respond(tiny_http::Response::from_string("not found").with_status_code(404))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cdp-static-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("index.html"), "<h1>home</h1>").unwrap();
        std::fs::write(dir.join("sub/app.js"), "export const x = 1;").unwrap();
        dir
    }

    fn get(url: &str) -> (u16, String, String) {
        let resp = ureq::AgentBuilder::new().build().get(url).call();
        match resp {
            Ok(r) => {
                let ct = r.header("content-type").unwrap_or("").to_string();
                (r.status(), ct, r.into_string().unwrap())
            }
            Err(ureq::Error::Status(code, r)) => (code, String::new(), r.into_string().unwrap()),
            Err(e) => panic!("{e}"),
        }
    }

    #[test]
    fn serves_files_with_types_and_refuses_paths_outside_the_root() {
        let dir = fixture();
        let server = StaticServer::serve(&dir).unwrap();
        assert_eq!(
            get(&server.url("/")),
            (
                200,
                "text/html; charset=utf-8".into(),
                "<h1>home</h1>".into()
            )
        );
        let (code, ct, body) = get(&server.url("/sub/app.js?v=2"));
        assert_eq!(
            (code, ct.as_str(), body.as_str()),
            (200, "text/javascript; charset=utf-8", "export const x = 1;")
        );
        assert_eq!(get(&server.url("/missing.html")).0, 404);
        // `ureq` normalises `..` away, so the traversal request is written raw.
        let mut raw =
            std::net::TcpStream::connect(server.base_url().trim_start_matches("http://")).unwrap();
        use std::io::{Read, Write};
        raw.write_all(b"GET /../index.html HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut status = String::new();
        raw.read_to_string(&mut status).unwrap();
        assert!(status.starts_with("HTTP/1.1 404"), "{status}");
        assert_eq!(
            resolve(&dir.canonicalize().unwrap(), "/sub/../../etc/passwd"),
            None
        );
        drop(server);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
