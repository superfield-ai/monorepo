//! The local image store, itself an OCI image layout (`blobs/sha256/<hex>`). A blob enters only through
//! [`ImageStore::put_verified`], which checks length and digest before the blob gets its name. Manifests and configs
//! are hashed again on every read, and layers are hashed again while they are unpacked.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use oci_spec::image::{Config, Descriptor, ImageConfiguration, ImageIndex, ImageManifest};
use sha2::{Digest as _, Sha256};

use crate::error::{Error, Result};
use crate::reference::{Digest, ImageRef};

/// Registries cap manifests at 4 MiB. Anything larger is refused before it is parsed.
pub(crate) const MANIFEST_LIMIT: u64 = 4 << 20;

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
        self.config.config().as_ref()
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
        self.fetch(&src, reference.digest(), None)?;
        Ok(reference.digest().clone())
    }

    /// Copy one image, an index or a manifest, from `src` into the store. Every blob is verified on the way in.
    pub(crate) fn fetch(
        &self,
        src: &dyn BlobSource,
        digest: &Digest,
        size: Option<u64>,
    ) -> Result<()> {
        if !self.has_blob(digest) {
            self.put_verified(&mut src.manifest(digest)?, digest, size, MANIFEST_LIMIT)?;
        }
        let bytes = self.read_verified(digest)?;
        match parse_top(&bytes, digest)? {
            Top::Index(index) => {
                let chosen = select_platform(&index, digest)?;
                self.fetch(src, &descriptor_digest(&chosen)?, Some(chosen.size()))
            }
            Top::Manifest(manifest) => {
                let config = manifest.config();
                let layers = layers_of(&manifest)?;
                let config_digest = descriptor_digest(config)?;
                if !self.has_blob(&config_digest) {
                    self.put_verified(
                        &mut src.blob(&config_digest)?,
                        &config_digest,
                        Some(config.size()),
                        MANIFEST_LIMIT,
                    )?;
                }
                for layer in layers {
                    if !self.has_blob(&layer.digest) {
                        self.put_verified(
                            &mut src.blob(&layer.digest)?,
                            &layer.digest,
                            Some(layer.size),
                            u64::MAX,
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
                    let config_digest = descriptor_digest(manifest.config())?;
                    let config_bytes = self.read_verified(&config_digest)?;
                    let config = ImageConfiguration::from_reader(&config_bytes[..])
                        .map_err(|e| Error::Invalid(format!("config {config_digest}: {e}")))?;
                    let os = config.os().to_string();
                    let arch = config.architecture().to_string();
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
        ImageIndex::from_reader(bytes)
            .map(|i| Top::Index(Box::new(i)))
            .map_err(|e| Error::Invalid(format!("index {digest}: {e}")))
    } else if value.get("layers").is_some() {
        ImageManifest::from_reader(bytes)
            .map(|m| Top::Manifest(Box::new(m)))
            .map_err(|e| Error::Invalid(format!("manifest {digest}: {e}")))
    } else {
        Err(Error::Invalid(format!(
            "{digest} is neither an image index nor an image manifest"
        )))
    }
}

pub(crate) fn descriptor_digest(d: &Descriptor) -> Result<Digest> {
    Ok(Digest::parse(d.digest().as_ref())?)
}

pub(crate) fn layers_of(manifest: &ImageManifest) -> Result<Vec<Layer>> {
    manifest
        .layers()
        .iter()
        .map(|d| {
            let media = d.media_type().to_string();
            let compression = match media.as_str() {
                "application/vnd.oci.image.layer.v1.tar"
                | "application/vnd.oci.image.layer.nondistributable.v1.tar" => Compression::None,
                "application/vnd.oci.image.layer.v1.tar+gzip"
                | "application/vnd.oci.image.layer.nondistributable.v1.tar+gzip"
                | "application/vnd.docker.image.rootfs.diff.tar.gzip" => Compression::Gzip,
                m if m.contains("zstd") => {
                    return Err(Error::Unsupported(format!(
                        "layer {} is zstd compressed ({m}); rebuild the image with gzip layers",
                        d.digest()
                    )))
                }
                m => {
                    return Err(Error::Unsupported(format!(
                        "layer {} has media type {m:?}",
                        d.digest()
                    )))
                }
            };
            Ok(Layer {
                digest: descriptor_digest(d)?,
                size: d.size(),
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
    for d in index.manifests() {
        match d.platform() {
            Some(p) => {
                let (os, arch) = (p.os().to_string(), p.architecture().to_string());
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
        .manifests()
        .iter()
        .filter(|d| d.platform().is_none())
        .collect();
    if let [only] = unlabelled.as_slice() {
        if index.manifests().len() == 1 {
            return Ok((*only).clone());
        }
    }
    Err(Error::Unsupported(format!(
        "index {digest} has no linux/{} manifest (it has: {})",
        host_arch(),
        seen.join(", ")
    )))
}
