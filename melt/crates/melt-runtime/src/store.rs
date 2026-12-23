//! The local image store, itself an OCI image layout (`blobs/sha256/<hex>`). A blob enters only through
//! [`ImageStore::put_verified`], which checks length and digest before the blob gets its name. Manifests and configs
//! are hashed again on every read, and layers are hashed again while they are unpacked.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use fastenv::oci_image::{Config, Descriptor, ImageConfiguration, ImageIndex, ImageManifest};
use sha2::{Digest as _, Sha256};

use crate::error::{Error, Result};
use crate::reference::{Digest, ImageRef};

/// Registries cap manifests at 4 MiB. Anything larger is refused before it is parsed.
pub(crate) const MANIFEST_LIMIT: u64 = 4 << 20;

/// The default byte caps of an import: 4 GiB for one blob, 16 GiB for all the layers and the config of one image.
const DEFAULT_BLOB_CAP: u64 = 4 << 30;
const DEFAULT_IMPORT_CAP: u64 = 16 << 30;

/// How many bytes one fetch may take from a source. A blob whose declared size is over `blob`, or an image whose
/// config and layers add up to more than `total`, is refused before any layer is requested. A layer stream that
/// runs past what it declared, or past `blob`, is cut off at the cap and stores nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImportCaps {
    /// The most one blob may be.
    pub blob: u64,
    /// The most the layers and the config of one image may add up to.
    pub total: u64,
}

impl Default for ImportCaps {
    fn default() -> ImportCaps {
        ImportCaps {
            blob: DEFAULT_BLOB_CAP,
            total: DEFAULT_IMPORT_CAP,
        }
    }
}

const INDEX_TYPES: &[&str] = &[
    "application/vnd.oci.image.index.v1+json",
    "application/vnd.docker.distribution.manifest.list.v2+json",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Compression {
    None,
    Gzip,
}

/// One layer of a resolved image, bottom layer first.
#[derive(Clone, Debug)]
pub struct Layer {
    pub digest: Digest,
    pub size: u64,
    pub(crate) compression: Compression,
}

/// An image read back from the store, every blob of it verified.
#[derive(Clone, Debug)]
pub struct ResolvedImage {
    /// The digest that was asked for. It may name an index.
    pub digest: Digest,
    /// The platform manifest the digest resolved to.
    pub manifest: Digest,
    pub config_digest: Digest,
    pub config: ImageConfiguration,
    pub layers: Vec<Layer>,
}

impl ResolvedImage {
    pub(crate) fn process(&self) -> Option<&Config> {
        self.config.config.as_ref()
    }

    /// Every blob this image needs, the top digest included.
    pub fn blobs(&self) -> Vec<Digest> {
        let mut out = vec![
            self.digest.clone(),
            self.manifest.clone(),
            self.config_digest.clone(),
        ];
        out.extend(self.layers.iter().map(|l| l.digest.clone()));
        out.sort();
        out.dedup();
        out
    }
}

/// Where image blobs come from during an import or a pull.
pub(crate) trait BlobSource {
    fn manifest(&self, digest: &Digest) -> Result<Box<dyn Read + '_>>;
    fn blob(&self, digest: &Digest) -> Result<Box<dyn Read + '_>>;
}

pub(crate) struct LayoutSource {
    dir: PathBuf,
}

impl LayoutSource {
    pub(crate) fn new(dir: &Path) -> LayoutSource {
        LayoutSource {
            dir: dir.to_path_buf(),
        }
    }

    fn open(&self, digest: &Digest) -> Result<Box<dyn Read + '_>> {
        let p = self.dir.join("blobs/sha256").join(digest.hex());
        match File::open(&p) {
            Ok(f) => Ok(Box::new(f)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(Error::NotFound(format!(
                "blob {digest} is not in the layout at {}",
                self.dir.display()
            ))),
            Err(e) => Err(e.into()),
        }
    }
}

impl BlobSource for LayoutSource {
    fn manifest(&self, digest: &Digest) -> Result<Box<dyn Read + '_>> {
        self.open(digest)
    }
    fn blob(&self, digest: &Digest) -> Result<Box<dyn Read + '_>> {
        self.open(digest)
    }
}

pub struct ImageStore {
    root: PathBuf,
}

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

impl ImageStore {
    /// Open or create a store at `root`.
    pub fn open(root: impl Into<PathBuf>) -> Result<ImageStore> {
        let root = root.into();
        fs::create_dir_all(root.join("blobs/sha256"))?;
        fs::create_dir_all(root.join("tmp"))?;
        fs::create_dir_all(root.join("layers"))?;
        let layout = root.join("oci-layout");
        if !layout.exists() {
            fs::write(&layout, br#"{"imageLayoutVersion":"1.0.0"}"#)?;
        }
        Ok(ImageStore { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn blob_path(&self, digest: &Digest) -> PathBuf {
        self.root.join("blobs/sha256").join(digest.hex())
    }

    pub fn has_blob(&self, digest: &Digest) -> bool {
        self.blob_path(digest).is_file()
    }

    pub(crate) fn tmp_path(&self, what: &str) -> PathBuf {
        let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        self.root
            .join("tmp")
            .join(format!("{what}-{}-{n}", std::process::id()))
    }

    pub(crate) fn layer_dir(&self, digest: &Digest) -> PathBuf {
        self.root.join("layers").join(digest.hex())
    }

    /// Stream `reader` into the store under `expected`. The bytes are written to a temporary file, then the length
    /// is checked against `size` (when known) and the hash against `expected`. Only then does the file get its name.
    /// At most `limit` bytes are read, so a source that never ends cannot fill the disk. The bytes are checked even
    /// when the store already holds the blob, so `Ok` always means `reader` held the blob `expected` names.
    pub fn put_verified(
        &self,
        reader: &mut dyn Read,
        expected: &Digest,
        size: Option<u64>,
        limit: u64,
    ) -> Result<()> {
        let tmp = self.tmp_path("blob");
        let outcome = (|| {
            let mut out = File::create(&tmp)?;
            let mut hasher = Sha256::new();
            let cap = size.map_or(limit, |s| s.min(limit)).saturating_add(1);
            let mut limited = reader.take(cap);
            let mut buf = vec![0u8; 64 * 1024];
            let mut n_total = 0u64;
            loop {
                let n = limited.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
                out.write_all(&buf[..n])?;
                n_total += n as u64;
            }
            if let Some(s) = size {
                if n_total != s {
                    return Err(Error::SizeMismatch {
                        digest: expected.clone(),
                        expected: s,
                        actual: n_total,
                    });
                }
            } else if n_total > limit {
                return Err(Error::Invalid(format!(
                    "blob {expected} is larger than the {limit} byte limit"
                )));
            }
            let actual = Digest::from_hasher(hasher);
            if &actual != expected {
                return Err(Error::DigestMismatch {
                    expected: expected.clone(),
                    actual,
                });
            }
            out.sync_all()?;
            fs::rename(&tmp, self.blob_path(expected))?;
            Ok(())
        })();
        if outcome.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        outcome
    }

    /// Read a small blob (manifest, index, config), checking its digest again.
    pub(crate) fn read_verified(&self, digest: &Digest) -> Result<Vec<u8>> {
        let path = self.blob_path(digest);
        let f = match File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(Error::NotFound(format!(
                    "image {digest} is not in the store; import or pull it first"
                )))
            }
            Err(e) => return Err(e.into()),
        };
        let mut bytes = Vec::new();
        f.take(MANIFEST_LIMIT + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MANIFEST_LIMIT {
            return Err(Error::Invalid(format!(
                "{digest} is larger than a manifest may be"
            )));
        }
        let actual = Digest::of(&bytes);
        if &actual != digest {
            return Err(Error::DigestMismatch {
                expected: digest.clone(),
                actual,
            });
        }
        Ok(bytes)
    }

    /// Copy the image named by `reference` out of the OCI image layout at `dir`. The digest in the reference picks
    /// the image. `index.json` is never consulted, so a tag inside it cannot choose what runs.
    pub fn import_layout(&self, dir: impl AsRef<Path>, reference: &ImageRef) -> Result<Digest> {
        let dir = dir.as_ref();
        if !dir.join("oci-layout").is_file() {
            return Err(Error::Invalid(format!(
                "{} is not an OCI image layout (no oci-layout file)",
                dir.display()
            )));
        }
        let src = LayoutSource {
            dir: dir.to_path_buf(),
        };
        self.fetch(&src, reference.digest(), None, ImportCaps::default())?;
        Ok(reference.digest().clone())
    }

    /// Copy one image, an index or a manifest, from `src` into the store. Every blob is verified on the way in.
    pub(crate) fn fetch(
        &self,
        src: &dyn BlobSource,
        digest: &Digest,
        size: Option<u64>,
        caps: ImportCaps,
    ) -> Result<()> {
        if !self.has_blob(digest) {
            self.put_verified(&mut src.manifest(digest)?, digest, size, MANIFEST_LIMIT)?;
        }
        let bytes = self.read_verified(digest)?;
        match parse_top(&bytes, digest)? {
            Top::Index(index) => {
                let chosen = select_platform(&index, digest)?;
                self.fetch(src, &descriptor_digest(&chosen)?, Some(chosen.size), caps)
            }
            Top::Manifest(manifest) => {
                let config = &manifest.config;
                let layers = layers_of(&manifest)?;
                let config_digest = descriptor_digest(config)?;
                // Refuse by the declared sizes before any blob is requested.
                let mut total = config.size;
                for layer in &layers {
                    if layer.size > caps.blob {
                        return Err(Error::Invalid(format!(
                            "blob {} is {} bytes, over the cap {}",
                            layer.digest, layer.size, caps.blob
                        )));
                    }
                    total = total.saturating_add(layer.size);
                }
                if total > caps.total {
                    return Err(Error::Invalid(format!(
                        "image {digest} needs {total} bytes of layers and config, over the import cap {}",
                        caps.total
                    )));
                }
                if !self.has_blob(&config_digest) {
                    self.put_verified(
                        &mut src.blob(&config_digest)?,
                        &config_digest,
                        Some(config.size),
                        MANIFEST_LIMIT,
                    )?;
                }
                for layer in layers {
                    if !self.has_blob(&layer.digest) {
                        self.put_verified(
                            &mut src.blob(&layer.digest)?,
                            &layer.digest,
                            Some(layer.size),
                            caps.blob,
                        )?;
                    }
                }
                Ok(())
            }
        }
    }

    /// Read an image back, verifying the index, manifest, and config again, and select the host platform.
    pub fn resolve(&self, digest: &Digest) -> Result<ResolvedImage> {
        let mut current = digest.clone();
        for _ in 0..4 {
            let bytes = self.read_verified(&current)?;
            match parse_top(&bytes, &current)? {
                Top::Index(index) => {
                    current = descriptor_digest(&select_platform(&index, &current)?)?;
                }
                Top::Manifest(manifest) => {
                    let config_digest = descriptor_digest(&manifest.config)?;
                    let config_bytes = self.read_verified(&config_digest)?;
                    let config = serde_json::from_slice::<ImageConfiguration>(&config_bytes)
                        .map_err(|e| Error::Invalid(format!("config {config_digest}: {e}")))?;
                    let (os, arch) = (&config.os, &config.architecture);
                    if os != "linux" || arch != host_arch() {
                        return Err(Error::Unsupported(format!(
                            "image {digest} is for {os}/{arch}, and this host is linux/{}",
                            host_arch()
                        )));
                    }
                    return Ok(ResolvedImage {
                        digest: digest.clone(),
                        manifest: current,
                        config_digest,
                        config,
                        layers: layers_of(&manifest)?,
                    });
                }
            }
        }
        Err(Error::Invalid(format!(
            "image {digest} nests indexes too deeply"
        )))
    }

    /// True when the image resolves for this host and every layer blob of it is in the store. [`resolve`] alone
    /// checks only the manifest and the config, so a pull that stopped before its layers leaves an image that
    /// resolves and cannot be unpacked.
    ///
    /// [`resolve`]: ImageStore::resolve
    pub fn is_complete(&self, digest: &Digest) -> bool {
        match self.resolve(digest) {
            Ok(image) => image.layers.iter().all(|l| self.has_blob(&l.digest)),
            Err(_) => false,
        }
    }

    /// Every blob digest in the store.
    pub(crate) fn blobs(&self) -> Result<Vec<Digest>> {
        let mut out = Vec::new();
        for e in fs::read_dir(self.root.join("blobs/sha256"))? {
            let name = e?.file_name();
            if let Ok(d) = Digest::parse(&format!("sha256:{}", name.to_string_lossy())) {
                out.push(d);
            }
        }
        Ok(out)
    }
}

pub(crate) enum Top {
    Index(Box<ImageIndex>),
    Manifest(Box<ImageManifest>),
}

pub(crate) fn parse_top(bytes: &[u8], digest: &Digest) -> Result<Top> {
    let value: serde_json::Value = serde_json::from_slice(bytes)
        .map_err(|e| Error::Invalid(format!("{digest} is not JSON: {e}")))?;
    let media = value
        .get("mediaType")
        .and_then(|m| m.as_str())
        .unwrap_or("");
    let is_index = INDEX_TYPES.contains(&media) || value.get("manifests").is_some();
    if is_index {
        serde_json::from_slice::<ImageIndex>(bytes)
            .map(|i| Top::Index(Box::new(i)))
            .map_err(|e| Error::Invalid(format!("index {digest}: {e}")))
    } else if value.get("layers").is_some() {
        serde_json::from_slice::<ImageManifest>(bytes)
            .map(|m| Top::Manifest(Box::new(m)))
            .map_err(|e| Error::Invalid(format!("manifest {digest}: {e}")))
    } else {
        Err(Error::Invalid(format!(
            "{digest} is neither an image index nor an image manifest"
        )))
    }
}

pub(crate) fn descriptor_digest(d: &Descriptor) -> Result<Digest> {
    Ok(Digest::parse(d.digest.as_str())?)
}

pub(crate) fn layers_of(manifest: &ImageManifest) -> Result<Vec<Layer>> {
    manifest
        .layers
        .iter()
        .map(|d| {
            let compression = match d.media_type.as_str() {
                "application/vnd.oci.image.layer.v1.tar"
                | "application/vnd.oci.image.layer.nondistributable.v1.tar" => Compression::None,
                "application/vnd.oci.image.layer.v1.tar+gzip"
                | "application/vnd.oci.image.layer.nondistributable.v1.tar+gzip"
                | "application/vnd.docker.image.rootfs.diff.tar.gzip" => Compression::Gzip,
                m if m.contains("zstd") => {
                    return Err(Error::Unsupported(format!(
                        "layer {} is zstd compressed ({m}); rebuild the image with gzip layers",
                        d.digest
                    )))
                }
                m => {
                    return Err(Error::Unsupported(format!(
                        "layer {} has media type {m:?}",
                        d.digest
                    )))
                }
            };
            Ok(Layer {
                digest: descriptor_digest(d)?,
                size: d.size,
                compression,
            })
        })
        .collect()
}

/// The GOARCH name of this host, as image platforms spell it.
pub(crate) fn host_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "x86" => "386",
        "powerpc64" => "ppc64le",
        other => other,
    }
}

pub(crate) fn select_platform(index: &ImageIndex, digest: &Digest) -> Result<Descriptor> {
    let mut seen = Vec::new();
    for d in &index.manifests {
        match &d.platform {
            Some(p) => {
                let (os, arch) = (&p.os, &p.architecture);
                if os == "linux" && arch == host_arch() {
                    return Ok(d.clone());
                }
                seen.push(format!("{os}/{arch}"));
            }
            None => seen.push("no platform".into()),
        }
    }
    // An index of exactly one manifest with no platform, as some layout writers emit, means that manifest.
    let unlabelled: Vec<&Descriptor> = index
        .manifests
        .iter()
        .filter(|d| d.platform.is_none())
        .collect();
    if let [only] = unlabelled.as_slice() {
        if index.manifests.len() == 1 {
            return Ok((*only).clone());
        }
    }
    Err(Error::Unsupported(format!(
        "index {digest} has no linux/{} manifest (it has: {})",
        host_arch(),
        seen.join(", ")
    )))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::io::Cursor;
    use std::sync::Mutex;

    use super::*;

    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Scratch {
            static N: AtomicU64 = AtomicU64::new(0);
            let p = std::env::temp_dir().join(format!(
                "melt-runtime-store-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Scratch(p)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Bytes that never end, counting how many were read.
    struct Endless<'a>(&'a AtomicU64);
    impl Read for Endless<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            buf.fill(7);
            self.0.fetch_add(buf.len() as u64, Ordering::SeqCst);
            Ok(buf.len())
        }
    }

    /// A source holding one manifest and some blobs, logging every blob asked for.
    struct Fake {
        manifests: HashMap<Digest, Vec<u8>>,
        blobs: HashMap<Digest, Vec<u8>>,
        endless: Option<(Digest, AtomicU64)>,
        asked: Mutex<Vec<Digest>>,
    }

    impl BlobSource for Fake {
        fn manifest(&self, digest: &Digest) -> Result<Box<dyn Read + '_>> {
            Ok(Box::new(Cursor::new(self.manifests[digest].clone())))
        }
        fn blob(&self, digest: &Digest) -> Result<Box<dyn Read + '_>> {
            self.asked.lock().unwrap().push(digest.clone());
            if let Some((d, n)) = &self.endless {
                if d == digest {
                    return Ok(Box::new(Endless(n)));
                }
            }
            match self.blobs.get(digest) {
                Some(b) => Ok(Box::new(Cursor::new(b.clone()))),
                None => Err(Error::NotFound(format!("no {digest}"))),
            }
        }
    }

    const CONFIG: &[u8] = b"{}";

    /// An image of layers `(digest, declared size)`, and the digest of its manifest.
    fn fake(layers: &[(Digest, u64)], blobs: Vec<(Digest, Vec<u8>)>) -> (Fake, Digest) {
        let config = Digest::of(CONFIG);
        let manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": config.to_string(),
                "size": CONFIG.len(),
            },
            "layers": layers.iter().map(|(d, s)| serde_json::json!({
                "mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
                "digest": d.to_string(),
                "size": s,
            })).collect::<Vec<_>>(),
        });
        let bytes = serde_json::to_vec(&manifest).unwrap();
        let top = Digest::of(&bytes);
        let mut all: HashMap<Digest, Vec<u8>> = blobs.into_iter().collect();
        all.insert(config, CONFIG.to_vec());
        (
            Fake {
                manifests: HashMap::from([(top.clone(), bytes)]),
                blobs: all,
                endless: None,
                asked: Mutex::new(Vec::new()),
            },
            top,
        )
    }

    #[test]
    fn a_blob_over_the_cap_is_refused_before_it_is_fetched() {
        let five_gib = 5u64 << 30;
        let layer = Digest::of(b"a layer that is never sent");
        let (src, top) = fake(&[(layer.clone(), five_gib)], Vec::new());
        let dir = Scratch::new();
        let store = ImageStore::open(&dir.0).unwrap();
        match store.fetch(&src, &top, None, ImportCaps::default()) {
            Err(Error::Invalid(m)) => {
                assert!(m.contains(&layer.to_string()), "{m}");
                assert!(
                    m.contains(&format!("is {five_gib} bytes, over the cap {}", 4u64 << 30)),
                    "{m}"
                );
            }
            other => panic!("expected the cap refusal, got {other:?}"),
        }
        assert!(src.asked.lock().unwrap().is_empty(), "a blob was requested");
        assert!(!store.has_blob(&layer));
    }

    #[test]
    fn an_import_over_the_total_cap_is_refused_before_any_layer() {
        const MIB: usize = 1 << 20;
        let parts: Vec<Vec<u8>> = (1u8..=3).map(|i| vec![i; 4 * MIB]).collect();
        let layers: Vec<(Digest, u64)> = parts
            .iter()
            .map(|b| (Digest::of(b), b.len() as u64))
            .collect();
        let blobs = || {
            parts
                .iter()
                .map(|b| (Digest::of(b), b.clone()))
                .collect::<Vec<_>>()
        };
        let caps = |total: usize| ImportCaps {
            blob: 8 << 20,
            total: total as u64,
        };

        let (src, top) = fake(&layers, blobs());
        let dir = Scratch::new();
        let store = ImageStore::open(&dir.0).unwrap();
        match store.fetch(&src, &top, None, caps(10 * MIB)) {
            Err(Error::Invalid(m)) => assert!(m.contains("import cap"), "{m}"),
            other => panic!("expected the total cap refusal, got {other:?}"),
        }
        assert!(src.asked.lock().unwrap().is_empty(), "a blob was requested");
        assert!(layers.iter().all(|(d, _)| !store.has_blob(d)));

        let (src, top) = fake(&layers, blobs());
        store.fetch(&src, &top, None, caps(16 * MIB)).unwrap();
        assert!(layers.iter().all(|(d, _)| store.has_blob(d)));
    }

    /// A source whose one top document is `document`, holding no blob.
    fn only(document: &serde_json::Value) -> (Fake, Digest) {
        let bytes = serde_json::to_vec(document).unwrap();
        let top = Digest::of(&bytes);
        (
            Fake {
                manifests: HashMap::from([(top.clone(), bytes)]),
                blobs: HashMap::new(),
                endless: None,
                asked: Mutex::new(Vec::new()),
            },
            top,
        )
    }

    #[test]
    fn a_malformed_document_is_refused_before_any_blob_is_requested() {
        let descriptor = |digest: String, size: serde_json::Value| {
            serde_json::json!({
                "mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
                "digest": digest,
                "size": size,
                "platform": {"os": "linux", "architecture": host_arch()},
            })
        };
        let index_of = |digest: String| serde_json::json!({"schemaVersion": 2, "manifests": [descriptor(digest, 1.into())]});
        let good = Digest::of(b"a blob").to_string();
        let manifest = serde_json::json!({
            "schemaVersion": 2,
            "config": descriptor(good.clone(), 1.into()),
            "layers": [descriptor(good.clone(), "1".into())],
        });
        for (case, document) in [
            ("malformed digest", index_of("sha256:short".into())),
            (
                "sha512 digest",
                index_of(format!("sha512:{}", "a".repeat(128))),
            ),
            ("string layer size", manifest),
        ] {
            let (src, top) = only(&document);
            let dir = Scratch::new();
            let store = ImageStore::open(&dir.0).unwrap();
            assert!(
                store
                    .fetch(&src, &top, None, ImportCaps::default())
                    .is_err(),
                "{case}"
            );
            assert!(
                src.asked.lock().unwrap().is_empty(),
                "{case}: a blob was requested"
            );
            assert_eq!(
                store.blobs().unwrap(),
                vec![top],
                "{case}: only the document itself is stored"
            );
            assert_eq!(
                fs::read_dir(dir.0.join("layers")).unwrap().count(),
                0,
                "{case}"
            );
        }
    }

    #[test]
    fn a_configuration_without_rootfs_is_refused_by_resolve() {
        let dir = Scratch::new();
        let store = ImageStore::open(&dir.0).unwrap();
        let put = |bytes: &[u8]| {
            let digest = Digest::of(bytes);
            store
                .put_verified(&mut Cursor::new(bytes), &digest, None, MANIFEST_LIMIT)
                .unwrap();
            digest
        };
        let image = |config: serde_json::Value| {
            let config = serde_json::to_vec(&config).unwrap();
            let manifest = serde_json::json!({
                "schemaVersion": 2,
                "config": {"mediaType": "application/vnd.oci.image.config.v1+json",
                           "digest": put(&config).to_string(), "size": config.len()},
                "layers": [],
            });
            put(&serde_json::to_vec(&manifest).unwrap())
        };
        let mut config = serde_json::json!({"architecture": host_arch(), "os": "linux",
            "rootfs": {"type": "layers", "diff_ids": []}});
        store.resolve(&image(config.clone())).unwrap();
        config.as_object_mut().unwrap().remove("rootfs");
        match store.resolve(&image(config)) {
            Err(Error::Invalid(m)) => assert!(m.contains("rootfs"), "{m}"),
            other => panic!("expected the rootfs refusal, got {other:?}"),
        }
    }

    /// The two indexes a real registry served (the fixtures of `fastenv::oci_image`).
    #[test]
    fn the_recorded_indexes_select_this_hosts_manifest() {
        let docker: &[u8] = include_bytes!(
            "../../../../crates/fastenv/tests/fixtures/oci/d6db42a4fc258fec0948b1ae7b579fd06947cc92087c162ec0597972a6c36850.blob"
        );
        let oci: &[u8] = include_bytes!(
            "../../../../crates/fastenv/tests/fixtures/oci/294b683cb724975bec92580e1e685676bd4b50bda910ddb8c51d4cabeaec77e6.blob"
        );
        let (docker_want, oci_want) = match host_arch() {
            "amd64" => ("beb3cfe6ec69", "d56c381f961d"),
            "arm64" => ("2c860adb6c25", "260479a1cfaf"),
            other => panic!("no recorded choice for {other}"),
        };
        for (bytes, want) in [(docker, docker_want), (oci, oci_want)] {
            let digest = Digest::of(bytes);
            let Top::Index(index) = parse_top(bytes, &digest).unwrap() else {
                panic!("not an index");
            };
            let chosen = select_platform(&index, &digest).unwrap();
            assert!(
                chosen
                    .digest
                    .as_str()
                    .starts_with(&format!("sha256:{want}")),
                "{}",
                chosen.digest
            );
        }
    }

    #[test]
    fn a_stream_past_the_cap_stores_nothing() {
        let dir = Scratch::new();
        let store = ImageStore::open(&dir.0).unwrap();

        // A layer that declares 100 bytes, within a cap of 100, and streams without end.
        let layer = Digest::of(b"the declared layer");
        let (mut src, top) = fake(&[(layer.clone(), 100)], Vec::new());
        src.endless = Some((layer.clone(), AtomicU64::new(0)));
        let caps = ImportCaps {
            blob: 100,
            total: 1 << 20,
        };
        assert!(matches!(
            store.fetch(&src, &top, None, caps),
            Err(Error::SizeMismatch { .. })
        ));
        let read = src.endless.as_ref().unwrap().1.load(Ordering::SeqCst);
        assert!(
            read <= 64 * 1024,
            "{read} bytes were read past a cap of 100"
        );
        assert!(!store.has_blob(&layer));

        // A stream of unknown size stops at the limit.
        let n = AtomicU64::new(0);
        let d = Digest::of(b"x");
        match store.put_verified(&mut Endless(&n), &d, None, 1000) {
            Err(Error::Invalid(m)) => assert!(m.contains("1000 byte limit"), "{m}"),
            other => panic!("expected the limit refusal, got {other:?}"),
        }
        assert!(n.load(Ordering::SeqCst) <= 64 * 1024);
        assert!(!store.has_blob(&d));
        assert_eq!(fs::read_dir(dir.0.join("tmp")).unwrap().count(), 0);
    }
}
