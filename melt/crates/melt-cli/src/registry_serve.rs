//! `melt registry serve`: the node registry on loopback that a native `melt deploy` pushes to and `fastenv serve`
//! pulls from. It speaks only the OCI distribution subset those two use, by digest.
//!
//! Canonical docs: "Node registry" in `melt/docs/design/deploy.md`.
//!
//! The store is an OCI image layout under `--store` (`melt_runtime::ImageStore`). Beside it,
//! `repositories/<repository>/_blobs/<hex>` and `.../_manifests/<hex>` record what each repository may read. A
//! repository segment never starts with `_`, so a record cannot collide with a repository.
//!
//! Records count against `--max-bytes` like blobs. A new record file claims `RECORD_COST` bytes, and so does each
//! directory it creates, before anything is written. That fixed cost stands for the file, its directory entry, the
//! block it takes and the short-lived `tmp/record-<n>` file. A record that is already counted claims nothing. The
//! count is seeded at start from the records on disk. A repository name over 255 bytes is refused 400.

use std::collections::HashSet;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use http_body_util::BodyExt;
use melt_http::{
    empty, header, read_limited, refusal, Bytes, Incoming, Method, Middleware, Request, Response,
    Router, Server, StatusCode,
};
use melt_runtime::{Digest, ImageStore};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncRead, ReadBuf};
use tokio::sync::mpsc;

const USAGE: &str = "usage: melt registry serve --listen ADDR --store DIR [--max-bytes N]";
/// The default bound on the store.
const DEFAULT_MAX_BYTES: u64 = 20 << 30;
/// Registries cap manifests at 4 MiB.
const MANIFEST_LIMIT: usize = 4 << 20;
/// The longest `Content-Type` a manifest's record keeps.
const CONTENT_TYPE_LIMIT: usize = 255;
/// The longest repository name, as OCI distribution allows.
const REPOSITORY_LIMIT: usize = 255;
/// What a new record file, and each new directory a record makes, claims from the bound: one filesystem block.
const RECORD_COST: u64 = 4096;

/// Which deliberate fault a defeat run injects. Only debug builds can select one.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Defeat {
    None,
    /// An upload is stored under the digest it names without being hashed.
    #[cfg(debug_assertions)]
    SkipVerify,
}

impl Defeat {
    /// The defeat run drives the shipped binary, so it selects the fault by variable.
    fn selected() -> Defeat {
        #[cfg(debug_assertions)]
        if std::env::var_os("MELT_DEFEAT_REGISTRY_SKIP_VERIFY").is_some() {
            return Defeat::SkipVerify;
        }
        Defeat::None
    }
}

/// The bytes the store holds and the bytes uploads in flight have claimed, with the digests whose bytes are counted.
/// Only an upload that claimed a blob's bytes counts it, and nothing is ever removed, so a counted blob stays both
/// on disk and counted.
struct Budget {
    max: u64,
    used: Mutex<(u64, HashSet<Digest>, HashSet<PathBuf>)>,
}

impl Budget {
    /// Whether the store holds `digest` and counts it. An upload of such a blob is hashed and never written.
    fn holds(&self, digest: &Digest) -> bool {
        let used = self.used.lock().unwrap_or_else(|e| e.into_inner());
        used.1.contains(digest)
    }

    fn take(&self, n: u64) -> bool {
        let mut used = self.used.lock().unwrap_or_else(|e| e.into_inner());
        match used.0.checked_add(n) {
            Some(total) if total <= self.max => {
                used.0 = total;
                true
            }
            _ => false,
        }
    }

    /// Claim `RECORD_COST` for each of `paths` (the record and its directories) not yet counted. Nothing is claimed
    /// when the bound would be crossed.
    fn take_records(&self, paths: &[PathBuf]) -> bool {
        let mut used = self.used.lock().unwrap_or_else(|e| e.into_inner());
        let new: Vec<&PathBuf> = paths.iter().filter(|p| !used.2.contains(*p)).collect();
        let cost = RECORD_COST * new.len() as u64;
        match used.0.checked_add(cost) {
            Some(total) if total <= self.max => {
                used.0 = total;
                let new: Vec<PathBuf> = new.into_iter().cloned().collect();
                used.2.extend(new);
                true
            }
            _ => false,
        }
    }

    /// Give back `held` bytes, unless they are now the one counted copy of `stored`.
    fn settle(&self, held: u64, stored: Option<&Digest>) {
        let mut used = self.used.lock().unwrap_or_else(|e| e.into_inner());
        if !stored.is_some_and(|d| used.1.insert(d.clone())) {
            used.0 -= held;
        }
    }
}

struct Node {
    store: ImageStore,
    budget: Budget,
    defeat: Defeat,
    seq: AtomicU64,
    /// Held for the life of the process: one server per store.
    _lock: fs::File,
}

impl Node {
    fn open(dir: &Path, max_bytes: u64) -> Result<Node, String> {
        let at = |e: &dyn std::fmt::Display| format!("--store {}: {e}", dir.display());
        let store = ImageStore::open(dir).map_err(|e| at(&e))?;
        let lock = fs::File::create(dir.join("registry.lock")).map_err(|e| at(&e))?;
        // SAFETY: flock takes a descriptor this function holds open.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(at(&"another melt registry serve holds this store"));
        }
        // What a killed server left of an upload was never named.
        for e in fs::read_dir(dir.join("tmp")).map_err(|e| at(&e))? {
            fs::remove_file(e.map_err(|e| at(&e))?.path()).map_err(|e| at(&e))?;
        }
        let mut used = (0u64, HashSet::new(), HashSet::new());
        for e in fs::read_dir(dir.join("blobs/sha256")).map_err(|e| at(&e))? {
            let e = e.map_err(|e| at(&e))?;
            if let Ok(d) = Digest::parse(&format!("sha256:{}", e.file_name().to_string_lossy())) {
                used.0 += e.metadata().map_err(|e| at(&e))?.len();
                used.1.insert(d);
            }
        }
        // Every record file and directory on disk counts, so a restart does not reset the count.
        let mut pending = vec![dir.join("repositories")];
        while let Some(d) = pending.pop() {
            let entries = match fs::read_dir(&d) {
                Ok(entries) => entries,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(at(&e)),
            };
            for e in entries {
                let e = e.map_err(|e| at(&e))?;
                let path = e.path();
                if e.file_type().map_err(|e| at(&e))?.is_dir() {
                    pending.push(path.clone());
                }
                used.0 += RECORD_COST;
                used.2.insert(path);
            }
        }
        Ok(Node {
            store,
            budget: Budget {
                max: max_bytes,
                used: Mutex::new(used),
            },
            defeat: Defeat::selected(),
            seq: AtomicU64::new(0),
            _lock: lock,
        })
    }

    fn record(&self, repository: &str, kind: &str, digest: &Digest) -> PathBuf {
        let mut p = self.store.root().join("repositories");
        p.push(repository);
        p.push(kind);
        p.push(digest.hex());
        p
    }

    /// Record that `repository` may read `digest`, by atomic rename. The record's cost is claimed first, so a refused
    /// record writes nothing.
    fn link(
        &self,
        repository: &str,
        kind: &str,
        digest: &Digest,
        text: &[u8],
    ) -> Result<(), LinkError> {
        let path = self.record(repository, kind, digest);
        let top = self.store.root().join("repositories");
        let owned: Vec<PathBuf> = path
            .ancestors()
            .take_while(|a| *a != top)
            .map(Path::to_path_buf)
            .collect();
        if !self.budget.take_records(&owned) {
            return Err(LinkError::OverBound);
        }
        fs::create_dir_all(path.parent().expect("a record has a directory"))?;
        let n = self.seq.fetch_add(1, Ordering::Relaxed);
        let tmp = self.store.root().join("tmp").join(format!("record-{n}"));
        let written = fs::File::create(&tmp).and_then(|mut f| {
            f.write_all(text)?;
            f.sync_all()
        });
        match written.and_then(|()| fs::rename(&tmp, path)) {
            Ok(()) => Ok(()),
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                Err(e.into())
            }
        }
    }
}

/// Why a record was not written.
enum LinkError {
    OverBound,
    Io(io::Error),
}

impl From<io::Error> for LinkError {
    fn from(e: io::Error) -> Self {
        LinkError::Io(e)
    }
}

impl LinkError {
    fn response(self) -> Response {
        match self {
            LinkError::OverBound => over_bound(),
            LinkError::Io(e) => failed(&e),
        }
    }
}

/// The request body as the blocking thread reads it. Every byte that is to be written is claimed from the budget
/// first.
struct Upload {
    node: Arc<Node>,
    chunks: mpsc::Receiver<io::Result<Bytes>>,
    chunk: Bytes,
    /// False when the store holds the blob already: nothing is written, so it adds nothing.
    claims: bool,
    held: u64,
    over: bool,
}

impl Read for Upload {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.chunk.is_empty() {
            let Some(next) = self.chunks.blocking_recv() else {
                return Ok(0);
            };
            self.chunk = next?;
            let n = self.chunk.len() as u64;
            if self.claims {
                if !self.node.budget.take(n) {
                    self.over = true;
                    return Err(io::Error::other("over the store bound"));
                }
                self.held += n;
            }
        }
        let n = out.len().min(self.chunk.len());
        out[..n].copy_from_slice(&self.chunk.split_to(n));
        Ok(n)
    }
}

/// A file as a response body of known length.
struct FileBody {
    file: tokio::fs::File,
    left: u64,
}

impl http_body::Body for FileBody {
    type Data = Bytes;
    type Error = melt_http::BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, Self::Error>>> {
        if self.left == 0 {
            return Poll::Ready(None);
        }
        let mut bytes = vec![0u8; self.left.min(64 * 1024) as usize];
        let mut buf = ReadBuf::new(&mut bytes);
        match Pin::new(&mut self.file).poll_read(cx, &mut buf) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(e)) => Poll::Ready(Some(Err(e.into()))),
            Poll::Ready(Ok(())) => {
                let n = buf.filled().len();
                if n == 0 {
                    let short = io::Error::from(io::ErrorKind::UnexpectedEof);
                    return Poll::Ready(Some(Err(short.into())));
                }
                bytes.truncate(n);
                self.left -= n as u64;
                Poll::Ready(Some(Ok(http_body::Frame::data(bytes.into()))))
            }
        }
    }

    fn size_hint(&self) -> http_body::SizeHint {
        http_body::SizeHint::with_exact(self.left)
    }
}

/// Whether `reader` holds the blob `expected` names. Nothing is written.
fn check(reader: &mut dyn Read, expected: &Digest) -> Result<(), melt_runtime::Error> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let hex: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if hex == expected.hex() {
        Ok(())
    } else {
        Err(melt_runtime::Error::Invalid(format!(
            "the body does not hash to {expected}"
        )))
    }
}

fn failed(what: &dyn std::fmt::Display) -> Response {
    eprintln!("error: {what}");
    refusal(StatusCode::INTERNAL_SERVER_ERROR, "the store failed")
}

fn over_bound() -> Response {
    refusal(
        StatusCode::PAYLOAD_TOO_LARGE,
        "the upload is over the store bound (--max-bytes)",
    )
}

fn bad(reason: &str) -> Response {
    refusal(StatusCode::BAD_REQUEST, reason)
}

fn answer(status: StatusCode, location: Option<&str>) -> Response {
    let mut res = Response::new(empty());
    *res.status_mut() = status;
    if let Some(l) = location.and_then(|l| header::HeaderValue::from_str(l).ok()) {
        res.headers_mut().insert(header::LOCATION, l);
    }
    res
}

/// The stored bytes of `digest`, served as `content_type`. A `HEAD` gets the headers only.
async fn serve_blob(node: &Node, digest: &Digest, content_type: &str, head: bool) -> Response {
    let opened = async {
        let file = tokio::fs::File::open(node.store.blob_path(digest)).await?;
        let len = file.metadata().await?.len();
        io::Result::Ok((file, len))
    };
    let (file, len) = match opened.await {
        Ok(o) => o,
        Err(e) => return failed(&format!("{digest}: {e}")),
    };
    let Ok(content_type) = header::HeaderValue::from_str(content_type) else {
        return failed(&format!("{digest}: the recorded content type is unusable"));
    };
    let mut res = Response::new(if head {
        empty()
    } else {
        FileBody { file, left: len }.boxed()
    });
    res.headers_mut().insert(header::CONTENT_TYPE, content_type);
    res.headers_mut().insert(header::CONTENT_LENGTH, len.into());
    res
}

/// `PUT <location>?digest=`: the whole blob, hashed before it gets its name.
async fn put_blob(
    node: Arc<Node>,
    repository: String,
    digest: Digest,
    mut body: Incoming,
) -> Response {
    let held = node.budget.holds(&digest);
    let (tx, chunks) = mpsc::channel(8);
    let mut upload = Upload {
        node: node.clone(),
        chunks,
        chunk: Bytes::new(),
        claims: !held,
        held: 0,
        over: false,
    };
    let writer = tokio::task::spawn_blocking(move || {
        let node = upload.node.clone();
        let stored = if held {
            check(&mut upload, &digest)
        } else {
            let stored = match node.defeat {
                Defeat::None => node
                    .store
                    .put_verified(&mut upload, &digest, None, u64::MAX),
                #[cfg(debug_assertions)]
                Defeat::SkipVerify => fs::File::create(node.store.blob_path(&digest))
                    .and_then(|mut f| io::copy(&mut upload, &mut f))
                    .map(drop)
                    .map_err(Into::into),
            };
            node.budget
                .settle(upload.held, stored.is_ok().then_some(&digest));
            stored
        };
        if upload.over {
            return over_bound();
        }
        use melt_runtime::Error as E;
        match stored {
            Ok(()) => match node.link(&repository, "_blobs", &digest, b"") {
                Ok(()) => answer(
                    StatusCode::CREATED,
                    Some(&format!("/v2/{repository}/blobs/{digest}")),
                ),
                Err(e) => e.response(),
            },
            Err(E::DigestMismatch { .. } | E::Invalid(_)) => {
                bad("the body does not match its digest")
            }
            Err(e) => failed(&e),
        }
    });
    // The whole body is read even after the writer stopped, so the client sees the answer and not a reset.
    while let Some(frame) = body.frame().await {
        match frame {
            Ok(f) => {
                if let Ok(data) = f.into_data() {
                    let _ = tx.send(Ok(data)).await;
                }
            }
            Err(e) => {
                let _ = tx.send(Err(io::Error::other(e))).await;
                break;
            }
        }
    }
    drop(tx);
    writer.await.unwrap_or_else(|e| failed(&e))
}

/// The config and layers an image manifest names. An index names none that must be present: melt pushes an index
/// with only this host's platform child.
fn named_blobs(bytes: &[u8]) -> Option<Vec<Digest>> {
    let v: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let digest_of = |d: &serde_json::Value| Digest::parse(d.get("digest")?.as_str()?).ok();
    if let Some(children) = v.get("manifests") {
        // A document that is also an image manifest would name its blobs unchecked.
        if v.get("config").is_some() || v.get("layers").is_some() {
            return None;
        }
        for c in children.as_array()? {
            digest_of(c)?;
        }
        return Some(Vec::new());
    }
    let mut out = vec![digest_of(v.get("config")?)?];
    for l in v.get("layers")?.as_array()? {
        out.push(digest_of(l)?);
    }
    Some(out)
}

/// `PUT /v2/<repo>/manifests/<digest>`.
async fn put_manifest(
    node: Arc<Node>,
    repository: String,
    digest: Digest,
    content_type: Option<String>,
    body: Incoming,
) -> Response {
    let bytes = match read_limited(body, MANIFEST_LIMIT).await {
        Ok(b) => b,
        Err(e) => return refusal(e.status(), &e.to_string()),
    };
    let Some(content_type) = content_type.filter(|t| t.len() <= CONTENT_TYPE_LIMIT) else {
        return bad("a manifest names its Content-Type, in at most 255 bytes");
    };
    if node.defeat == Defeat::None && Digest::of(&bytes) != digest {
        return bad("the body does not match its digest");
    }
    let Some(blobs) = named_blobs(&bytes) else {
        return bad("the body is neither an image manifest nor an image index");
    };
    // Absent means not readable under this repository: naming a digest never grants another repository its blob.
    if let Some(absent) = blobs
        .iter()
        .find(|b| !node.record(&repository, "_blobs", b).is_file())
    {
        return bad(&format!(
            "the manifest names {absent}, which {repository} never uploaded"
        ));
    }
    let store = move || {
        // The body matched its digest above, so a held manifest has nothing left to write.
        if !node.budget.holds(&digest) {
            let len = bytes.len() as u64;
            if !node.budget.take(len) {
                return over_bound();
            }
            let stored = match node.defeat {
                Defeat::None => {
                    node.store
                        .put_verified(&mut &bytes[..], &digest, None, MANIFEST_LIMIT as u64)
                }
                #[cfg(debug_assertions)]
                Defeat::SkipVerify => {
                    fs::write(node.store.blob_path(&digest), &bytes).map_err(Into::into)
                }
            };
            node.budget.settle(len, stored.is_ok().then_some(&digest));
            if let Err(e) = stored {
                return failed(&e);
            }
        }
        match node.link(&repository, "_manifests", &digest, content_type.as_bytes()) {
            Ok(()) => answer(
                StatusCode::CREATED,
                Some(&format!("/v2/{repository}/manifests/{digest}")),
            ),
            Err(e) => e.response(),
        }
    };
    tokio::task::spawn_blocking(store)
        .await
        .unwrap_or_else(|e| failed(&e))
}

/// A repository path as fastenv's pull accepts it: segments of lowercase letters, digits, `.`, `_` and `-`, none
/// empty and none starting with a separator. Nothing here can leave the store.
fn is_repository(path: &str) -> bool {
    path.len() <= REPOSITORY_LIMIT && has_repository_shape(path)
}

/// Whether `path` is a repository name in everything but its length.
fn has_repository_shape(path: &str) -> bool {
    !path.is_empty()
        && path.split('/').all(|s| {
            s.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
                && s.chars().all(|c| {
                    c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-')
                })
        })
}

/// Whether `path` is a registry route whose only fault is a repository name over the limit.
fn is_overlong_repository(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/v2/") else {
        return false;
    };
    let repository = if let Some(r) = rest.strip_suffix("/blobs/uploads/") {
        r
    } else {
        let Some((front, _)) = rest.rsplit_once('/') else {
            return false;
        };
        match front
            .strip_suffix("/blobs/uploads")
            .or_else(|| front.strip_suffix("/manifests"))
            .or_else(|| front.strip_suffix("/blobs"))
        {
            Some(r) => r,
            None => return false,
        }
    };
    repository.len() > REPOSITORY_LIMIT && has_repository_shape(repository)
}

/// What a path under `/v2/` names.
enum Target<'a> {
    Start,
    Upload,
    Manifest(&'a str),
    Blob(&'a str),
}

/// Split a path from its end, so a repository may itself hold a segment called `blobs` or `manifests`.
fn route(path: &str) -> Option<(&str, Target<'_>)> {
    let rest = path.strip_prefix("/v2/")?;
    let (repository, target) = if let Some(r) = rest.strip_suffix("/blobs/uploads/") {
        (r, Target::Start)
    } else {
        let (front, last) = rest.rsplit_once('/')?;
        if let Some(r) = front.strip_suffix("/blobs/uploads") {
            (r, Target::Upload)
        } else if let Some(r) = front.strip_suffix("/manifests") {
            (r, Target::Manifest(last))
        } else {
            (front.strip_suffix("/blobs")?, Target::Blob(last))
        }
    };
    is_repository(repository).then_some((repository, target))
}

async fn handle(node: Arc<Node>, req: Request) -> Response {
    let method = req.method().clone();
    let path = req.path().to_owned();
    let read = method == Method::GET || method == Method::HEAD;
    let head = method == Method::HEAD;
    let not_allowed = || refusal(StatusCode::METHOD_NOT_ALLOWED, "method not allowed");
    let not_found = || refusal(StatusCode::NOT_FOUND, "not found");
    // Nothing is deleted, uploaded in chunks, or listed.
    if !read && method != Method::POST && method != Method::PUT {
        return not_allowed();
    }
    if path == "/v2/" || path == "/v2" {
        return if read {
            answer(StatusCode::OK, None)
        } else {
            not_allowed()
        };
    }
    if path == "/v2/_catalog" || path.ends_with("/tags/list") {
        return not_allowed();
    }
    let Some((repository, target)) = route(&path) else {
        if is_overlong_repository(&path) {
            return bad("a repository name is at most 255 bytes");
        }
        return not_found();
    };
    let repository = repository.to_owned();
    match target {
        Target::Start if method == Method::POST => {
            let n = node.seq.fetch_add(1, Ordering::Relaxed);
            answer(
                StatusCode::ACCEPTED,
                Some(&format!("/v2/{repository}/blobs/uploads/{n}")),
            )
        }
        Target::Upload if method == Method::PUT => {
            let digest = req
                .head
                .uri
                .query()
                .into_iter()
                .flat_map(|q| q.split('&'))
                .find_map(|p| p.strip_prefix("digest="))
                .map(|d| d.replace("%3A", ":").replace("%3a", ":"));
            match digest.and_then(|d| Digest::parse(&d).ok()) {
                Some(digest) => put_blob(node, repository, digest, req.body).await,
                None => bad("an upload names its blob by ?digest=sha256:<hex>"),
            }
        }
        Target::Manifest(reference) if read => {
            let Ok(digest) = Digest::parse(reference) else {
                return bad("pull by digest: a manifest is never read by tag");
            };
            match fs::read_to_string(node.record(&repository, "_manifests", &digest)) {
                Ok(content_type) => serve_blob(&node, &digest, &content_type, head).await,
                Err(e) if e.kind() == io::ErrorKind::NotFound => not_found(),
                Err(e) => failed(&e),
            }
        }
        Target::Manifest(reference) if method == Method::PUT => {
            let Ok(digest) = Digest::parse(reference) else {
                return bad("push by digest: a tag is never written");
            };
            let content_type = req.header("content-type").map(str::to_owned);
            put_manifest(node, repository, digest, content_type, req.body).await
        }
        Target::Blob(reference) if read => match Digest::parse(reference) {
            Ok(digest) if node.record(&repository, "_blobs", &digest).is_file() => {
                serve_blob(&node, &digest, "application/octet-stream", head).await
            }
            _ => not_found(),
        },
        _ => not_allowed(),
    }
}

/// The address to bind. Anything but loopback is refused, because fastenv's `images.node_registry` accepts only
/// loopback and the registry asks for no credential.
fn loopback(listen: &str) -> Result<SocketAddr, String> {
    let address = match listen.rsplit_once(':') {
        Some(("localhost", port)) => port
            .parse::<u16>()
            .ok()
            .map(|p| SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), p)),
        _ => listen.parse::<SocketAddr>().ok(),
    };
    address.filter(|a| a.ip().is_loopback()).ok_or_else(|| {
        format!(
            "--listen {listen}: the registry binds only a loopback address (127.0.0.0/8, [::1] or \
             localhost) with a port"
        )
    })
}

/// `melt registry serve`, after `registry`. Returns only on an error.
pub fn cli(args: &[String]) -> Result<(), String> {
    if args.first().map(String::as_str) != Some("serve") {
        return Err(USAGE.into());
    }
    let (mut listen, mut dir, mut max_bytes) = (None, None, DEFAULT_MAX_BYTES);
    let mut it = args[1..].iter();
    while let Some(flag) = it.next() {
        let value = it
            .next()
            .ok_or_else(|| format!("{flag} needs a value; {USAGE}"))?;
        match flag.as_str() {
            "--listen" => listen = Some(value),
            "--store" => dir = Some(value),
            "--max-bytes" => {
                max_bytes = value
                    .parse()
                    .map_err(|_| format!("--max-bytes {value:?} is not a number of bytes"))?
            }
            other => return Err(format!("unknown option {other}; {USAGE}")),
        }
    }
    let (Some(listen), Some(dir)) = (listen, dir) else {
        return Err(USAGE.into());
    };
    let address = loopback(listen)?;
    let node = Arc::new(Node::open(Path::new(dir), max_bytes)?);
    let layer: Middleware = Arc::new(move |req, _| Box::pin(handle(node.clone(), req)));
    // `/v2/` and `.../blobs/uploads/` end in a slash, which only a forwarded prefix lets through to a layer.
    let server = Server::new(Router::new())
        .forward_prefix("/v2/")
        .layer(layer);
    let runtime = tokio::runtime::Runtime::new().map_err(|e| format!("runtime: {e}"))?;
    runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind(address)
            .await
            .map_err(|e| format!("--listen {listen}: {e}"))?;
        let bound = listener.local_addr().map_err(|e| e.to_string())?;
        println!("listening: {bound}");
        io::stdout().flush().map_err(|e| e.to_string())?;
        server
            .serve(listener, std::future::pending())
            .await
            .map_err(|e| e.to_string())
    })
}
