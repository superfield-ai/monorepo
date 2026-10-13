//! In-process embedding for the Nexum component (inlined from the former
//! `sf-embed` crate).
//!
//! Embeds text using `sentence-transformers/all-MiniLM-L6-v2` (384 dimensions)
//! via the `candle` pure-Rust ML framework.  No Node/JS runtime, no pre-built
//! native ONNX binaries, and no external process are required.
//!
//! # Governance constants
//!
//! [`GOVERNED_MODEL`] names the embedding model that every component must use.
//! [`GOVERNED_MODEL_REVISION`] records the Hugging Face commit the weights were
//! taken from.  It matches `models/embedding.lock`.
//! [`GOVERNED_DIM`] is the output vector size that schema columns, index
//! parameters, and cosine-similarity queries depend on.  Any change requires a
//! corpus re-embedding pass and a schema migration — treat them as major
//! breaking changes.
//!
//! # Model weights
//!
//! Nexum makes no network call.  The weights load from a local directory.
//! The directory is named by the [`MODEL_DIR_ENV`] environment variable.
//! It holds `config.json`, `tokenizer.json`, and `model.safetensors`.
//!
//! Each file is pinned by SHA-256 in `models/embedding.sha256`.  That manifest
//! is compiled into the binary as [`WEIGHTS_MANIFEST`].  The embedder reads
//! each file into memory.  It hashes those bytes.  It refuses a file whose
//! digest differs from the manifest.  It then loads the model from the same
//! bytes it hashed.  `scripts/fetch-embed-weights.sh` installs the files.
//! It checks the same manifest with `sha256sum`.

use std::path::{Path, PathBuf};

use candle_core::{DType, Device, Tensor};
use candle_nn::VarBuilder;
use candle_transformers::models::bert::{BertModel, Config, DTYPE};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokenizers::Tokenizer;

// ── Governance constants ──────────────────────────────────────────────────────

/// HuggingFace model ID of the governed embedding model.
pub const GOVERNED_MODEL: &str = "sentence-transformers/all-MiniLM-L6-v2";

/// Hugging Face commit the governed weights were taken from.
///
/// The install script fetches the files at this revision.  The runtime never
/// fetches anything.  See `models/embedding.lock`.
pub const GOVERNED_MODEL_REVISION: &str = "c9745ed";

/// Output dimension of the governed embedding model.
///
/// All pgvector columns, HNSW index parameters, and similarity queries must
/// be sized to this value.  Changing it without re-embedding every corpus
/// will corrupt similarity scores silently.
pub const GOVERNED_DIM: usize = 384;

/// Environment variable that names the local model weights directory.
pub const MODEL_DIR_ENV: &str = "NEXUM_MODEL_DIR";

/// The pinned SHA-256 digest of each governed weight file.
///
/// This is `models/embedding.sha256`, compiled in.  It is the one source of
/// truth for the digests.  The install script and the CI action check the
/// same file with `sha256sum --strict -c`.
pub const WEIGHTS_MANIFEST: &str = include_str!("../../../models/embedding.sha256");

/// The model config file name.
pub const CONFIG_FILE: &str = "config.json";
/// The tokenizer file name.
pub const TOKENIZER_FILE: &str = "tokenizer.json";
/// The safetensors weights file name.
pub const WEIGHTS_FILE: &str = "model.safetensors";

/// The files the embedder loads.  The manifest must pin each of them.
pub const GOVERNED_FILES: [&str; 3] = [CONFIG_FILE, TOKENIZER_FILE, WEIGHTS_FILE];

// ── Error type ────────────────────────────────────────────────────────────────

/// Errors produced by the embedder.
#[derive(Debug, Error)]
pub enum EmbedError {
    /// The model weights or tokenizer could not be loaded from disk.
    #[error("failed to load embedding model: {0}")]
    ModelLoad(String),

    /// The weights directory is not configured.
    #[error(
        "embedding model directory is not configured: set {MODEL_DIR_ENV} to a directory \
         that holds the governed weights (install them with scripts/fetch-embed-weights.sh)"
    )]
    ModelDirUnset,

    /// The digest manifest is malformed or does not pin a governed file.
    #[error("invalid weights manifest: {0}")]
    Manifest(String),

    /// A weight file's SHA-256 digest differs from the pinned digest.
    #[error("weight file {file} has SHA-256 {actual}, expected {expected}; refusing to load it")]
    DigestMismatch {
        file: String,
        expected: String,
        actual: String,
    },

    /// The tokenizer failed to encode the input text.
    #[error("tokenization failed: {0}")]
    Tokenize(String),

    /// Tensor computation failed during inference.
    #[error("embedding inference failed: {0}")]
    Inference(String),

    /// The model returned a vector whose length does not match [`GOVERNED_DIM`].
    /// Indicates a version skew or configuration error.
    #[error("unexpected embedding dimension: got {got}, expected {expected}")]
    DimensionMismatch { got: usize, expected: usize },
}

impl From<candle_core::Error> for EmbedError {
    fn from(e: candle_core::Error) -> Self {
        EmbedError::Inference(e.to_string())
    }
}

// ── Weight verification ───────────────────────────────────────────────────────

/// Parse a manifest in `sha256sum` format.
///
/// Each line is a 64-digit hex digest, two spaces, and a file name.  Blank
/// lines are skipped.  Returns `(file name, digest)` pairs in file order.
pub fn parse_manifest(manifest: &str) -> Result<Vec<(String, [u8; 32])>, EmbedError> {
    let mut entries = Vec::new();
    for (n, line) in manifest.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let (digest_hex, name) = line.split_once("  ").ok_or_else(|| {
            EmbedError::Manifest(format!("line {}: expected '<sha256>  <file>'", n + 1))
        })?;
        let mut digest = [0u8; 32];
        hex::decode_to_slice(digest_hex, &mut digest).map_err(|e| {
            EmbedError::Manifest(format!("line {}: bad SHA-256 digest: {e}", n + 1))
        })?;
        if name.is_empty() || name.contains('/') {
            return Err(EmbedError::Manifest(format!(
                "line {}: bad file name {name:?}",
                n + 1
            )));
        }
        entries.push((name.to_string(), digest));
    }
    Ok(entries)
}

/// Look up the pinned digest for one file in a parsed manifest.
fn pinned_digest(entries: &[(String, [u8; 32])], file: &str) -> Result<[u8; 32], EmbedError> {
    entries
        .iter()
        .find(|(name, _)| name == file)
        .map(|(_, digest)| *digest)
        .ok_or_else(|| EmbedError::Manifest(format!("no digest pinned for {file}")))
}

/// Read a file and check its bytes against a pinned SHA-256 digest.
///
/// Returns the bytes only when the digest matches.  The caller loads from
/// these same bytes, so the file cannot change between check and use.
pub fn read_verified(path: &Path, expected: &[u8; 32]) -> Result<Vec<u8>, EmbedError> {
    let bytes = std::fs::read(path)
        .map_err(|e| EmbedError::ModelLoad(format!("cannot read {}: {e}", path.display())))?;
    let actual = Sha256::digest(&bytes);
    if actual.as_slice() != expected {
        return Err(EmbedError::DigestMismatch {
            file: path.display().to_string(),
            expected: hex::encode(expected),
            actual: hex::encode(actual),
        });
    }
    Ok(bytes)
}

/// The verified bytes of the three governed files.
pub struct VerifiedWeights {
    /// `config.json` bytes.
    pub config: Vec<u8>,
    /// `tokenizer.json` bytes.
    pub tokenizer: Vec<u8>,
    /// `model.safetensors` bytes.
    pub weights: Vec<u8>,
}

/// Read and verify the governed files in `dir` against `manifest`.
///
/// Fails on the first missing file or digest mismatch.
pub fn read_verified_dir(dir: &Path, manifest: &str) -> Result<VerifiedWeights, EmbedError> {
    let entries = parse_manifest(manifest)?;
    let read = |file: &str| read_verified(&dir.join(file), &pinned_digest(&entries, file)?);
    Ok(VerifiedWeights {
        config: read(CONFIG_FILE)?,
        tokenizer: read(TOKENIZER_FILE)?,
        weights: read(WEIGHTS_FILE)?,
    })
}

/// The weights directory from [`MODEL_DIR_ENV`].
pub fn configured_model_dir() -> Result<PathBuf, EmbedError> {
    match std::env::var_os(MODEL_DIR_ENV) {
        Some(dir) if !dir.is_empty() => Ok(PathBuf::from(dir)),
        _ => Err(EmbedError::ModelDirUnset),
    }
}

// ── Internal helpers ──────────────────────────────────────────────────────────

/// Compute the mean of token embeddings, masking out padding tokens.
fn mean_pool(embeddings: &Tensor, attention_mask: &Tensor) -> Result<Tensor, candle_core::Error> {
    // embeddings:     [batch, seq_len, hidden]
    // attention_mask: [batch, seq_len]
    let (batch, seq_len, hidden) = embeddings.dims3()?;

    // Expand mask to [batch, seq_len, hidden] for element-wise multiply.
    let mask = attention_mask
        .unsqueeze(2)? // [batch, seq_len, 1]
        .expand((batch, seq_len, hidden))? // [batch, seq_len, hidden]
        .to_dtype(embeddings.dtype())?;

    let masked_sum = (embeddings * &mask)?.sum(1)?; // [batch, hidden]

    // Count non-padding tokens per batch row: [batch, 1] → [batch, hidden].
    let count = attention_mask
        .to_dtype(embeddings.dtype())?
        .sum_keepdim(candle_core::D::Minus1)? // [batch, 1]
        .expand((batch, hidden))?; // [batch, hidden]

    masked_sum / count
}

/// L2-normalise a 2-D tensor of shape [batch, dim].
fn l2_normalize(tensor: &Tensor) -> Result<Tensor, candle_core::Error> {
    // Compute per-row L2 norm: sum of squares → sqrt → expand to [batch, dim].
    let (batch, dim) = tensor.dims2()?;
    let norm = tensor
        .sqr()?
        .sum_keepdim(candle_core::D::Minus1)? // [batch, 1]
        .sqrt()?
        .expand((batch, dim))?; // [batch, dim]
    tensor / norm
}

// ── Public API ────────────────────────────────────────────────────────────────

/// An in-process BERT embedder backed by [`GOVERNED_MODEL`].
///
/// Construct once via [`Embedder::new`] and reuse across the application.
/// The weights load from the local directory named by [`MODEL_DIR_ENV`].
/// Each file is checked against its pinned SHA-256 digest first.
///
/// # Example
/// ```no_run
/// use nexum::embed::Embedder;
///
/// let embedder = Embedder::new().expect("model load failed");
/// let vec = embedder.embed_one("hello world").expect("embed failed");
/// assert_eq!(vec.len(), nexum::embed::GOVERNED_DIM);
/// ```
pub struct Embedder {
    model: BertModel,
    tokenizer: Tokenizer,
    device: Device,
}

impl Embedder {
    /// Load the embedder from the directory named by [`MODEL_DIR_ENV`].
    ///
    /// Makes no network call.  CPU-only; GPU support can be added later by
    /// exposing a device parameter.
    pub fn new() -> Result<Self, EmbedError> {
        Self::from_dir(&configured_model_dir()?)
    }

    /// Load the embedder from `dir`, verifying each file against
    /// [`WEIGHTS_MANIFEST`] before use.
    pub fn from_dir(dir: &Path) -> Result<Self, EmbedError> {
        let verified = read_verified_dir(dir, WEIGHTS_MANIFEST)?;
        Self::from_verified(verified)
    }

    /// Build the model from bytes that already passed digest verification.
    fn from_verified(verified: VerifiedWeights) -> Result<Self, EmbedError> {
        let device = Device::Cpu;

        let config: Config = serde_json::from_slice(&verified.config)
            .map_err(|e| EmbedError::ModelLoad(e.to_string()))?;

        let tokenizer = Tokenizer::from_bytes(&verified.tokenizer)
            .map_err(|e| EmbedError::ModelLoad(e.to_string()))?;

        let vb = VarBuilder::from_buffered_safetensors(verified.weights, DTYPE, &device)
            .map_err(|e| EmbedError::ModelLoad(e.to_string()))?;
        let model =
            BertModel::load(vb, &config).map_err(|e| EmbedError::ModelLoad(e.to_string()))?;

        Ok(Self {
            model,
            tokenizer,
            device,
        })
    }

    /// Embed a single text snippet.  Returns a normalised `GOVERNED_DIM`-element
    /// vector suitable for cosine-similarity comparisons.
    pub fn embed_one(&self, text: &str) -> Result<Vec<f32>, EmbedError> {
        let mut results = self.embed_batch(&[text])?;
        results
            .pop()
            .ok_or_else(|| EmbedError::Inference("empty batch result".into()))
    }

    /// Embed a batch of text snippets.  Returns one normalised `GOVERNED_DIM`-element
    /// vector per input, in the same order.
    pub fn embed_batch(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, EmbedError> {
        let encodings = self
            .tokenizer
            .encode_batch(texts.to_vec(), true)
            .map_err(|e| EmbedError::Tokenize(e.to_string()))?;

        let max_len = encodings
            .iter()
            .map(|e| e.get_ids().len())
            .max()
            .unwrap_or(0);
        let batch = texts.len();

        let mut input_ids_flat = Vec::with_capacity(batch * max_len);
        let mut attn_mask_flat = Vec::with_capacity(batch * max_len);
        let mut token_type_flat = Vec::with_capacity(batch * max_len);

        for enc in &encodings {
            let ids = enc.get_ids();
            let mask = enc.get_attention_mask();
            let len = ids.len();
            input_ids_flat.extend_from_slice(ids);
            input_ids_flat.extend(std::iter::repeat_n(0u32, max_len - len));
            attn_mask_flat.extend_from_slice(mask);
            attn_mask_flat.extend(std::iter::repeat_n(0u32, max_len - len));
            token_type_flat.extend(std::iter::repeat_n(0u32, max_len));
        }

        let shape = (batch, max_len);

        let input_ids = Tensor::from_vec(input_ids_flat, shape, &self.device)
            .map_err(EmbedError::from)?
            .to_dtype(DType::U32)
            .map_err(EmbedError::from)?;
        let attention_mask = Tensor::from_vec(attn_mask_flat, shape, &self.device)
            .map_err(EmbedError::from)?
            .to_dtype(DType::U32)
            .map_err(EmbedError::from)?;
        let token_type_ids = Tensor::from_vec(token_type_flat, shape, &self.device)
            .map_err(EmbedError::from)?
            .to_dtype(DType::U32)
            .map_err(EmbedError::from)?;

        let output = self
            .model
            .forward(&input_ids, &token_type_ids, Some(&attention_mask))
            .map_err(EmbedError::from)?;

        let pooled = mean_pool(&output, &attention_mask.to_dtype(output.dtype())?)
            .map_err(EmbedError::from)?;
        let normalized = l2_normalize(&pooled).map_err(EmbedError::from)?;

        // Convert to Vec<Vec<f32>>
        let data = normalized
            .to_dtype(DType::F32)
            .map_err(EmbedError::from)?
            .to_vec2::<f32>()
            .map_err(EmbedError::from)?;

        for (i, vec) in data.iter().enumerate() {
            if vec.len() != GOVERNED_DIM {
                return Err(EmbedError::DimensionMismatch {
                    got: vec.len(),
                    expected: GOVERNED_DIM,
                });
            }
            let _ = i;
        }

        Ok(data)
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// CI require-marker (issue #761). The required embedder job
    /// (`.github/workflows/embedder-coverage.yml`) exports `NEXUM_REQUIRE_DB=1`
    /// and runs these `#[ignore]`d tests via `--include-ignored` with the
    /// governed weights installed in `NEXUM_MODEL_DIR`. When the marker is set,
    /// a missing or unloadable model is a LOUD failure (panic / non-zero exit)
    /// that can never masquerade as green-by-skip.
    const REQUIRE_DB_MARKER: &str = "NEXUM_REQUIRE_DB";

    /// Whether the CI require-marker demands the governed weights be present.
    fn weights_required() -> bool {
        std::env::var(REQUIRE_DB_MARKER)
            .map(|v| !v.is_empty())
            .unwrap_or(false)
    }

    /// Construct an [`Embedder`], failing LOUDLY under the require-marker.
    ///
    /// Under `NEXUM_REQUIRE_DB`, a load failure (weights absent, or a digest
    /// mismatch) panics with an explicit message so CI fails non-zero instead
    /// of silently skipping. Without the marker the same `.expect` still
    /// panics, so local `--include-ignored` runs behave as before.
    fn require_embedder() -> Embedder {
        match Embedder::new() {
            Ok(embedder) => embedder,
            Err(err) if weights_required() => panic!(
                "{REQUIRE_DB_MARKER} is set but the governed embedding weights could not \
                 be loaded ({err}): the required embedder job must load the pinned \
                 weights from {MODEL_DIR_ENV}. Refusing to skip silently — install the \
                 governed weights or unset {REQUIRE_DB_MARKER}."
            ),
            Err(err) => panic!("Embedder::new should succeed: {err}"),
        }
    }

    /// Verify that [`GOVERNED_DIM`] matches what the governed model actually
    /// produces.  It needs the real weights (~90 MB) in `NEXUM_MODEL_DIR`.
    ///
    /// `#[ignore]`d so the default `cargo test` skips it locally; the required
    /// embedder job opts it in via `--include-ignored` with the weights
    /// installed. Under `NEXUM_REQUIRE_DB` it fails loudly when the
    /// weights are absent (see [`require_embedder`]).
    #[test]
    #[ignore = "needs the governed weights in NEXUM_MODEL_DIR"]
    fn embed_returns_governed_dimension() {
        let embedder = require_embedder();
        let vec = embedder
            .embed_one("The quick brown fox jumps over the lazy dog.")
            .expect("embed_one should succeed");
        assert_eq!(
            vec.len(),
            GOVERNED_DIM,
            "embedding dimension mismatch: got {}, expected {}",
            vec.len(),
            GOVERNED_DIM
        );
    }

    /// Verify that identical input produces identical output across two calls
    /// (determinism within the same process).
    #[test]
    #[ignore = "needs the governed weights in NEXUM_MODEL_DIR"]
    fn embed_is_deterministic() {
        let embedder = require_embedder();
        let text = "Superfield semantic search";

        let first = embedder
            .embed_one(text)
            .expect("first embed should succeed");
        let second = embedder
            .embed_one(text)
            .expect("second embed should succeed");

        assert_eq!(
            first, second,
            "embedding should be deterministic for the same input"
        );
    }

    /// Verify that a batch returns the correct number of vectors, each of
    /// length [`GOVERNED_DIM`].
    #[test]
    #[ignore = "needs the governed weights in NEXUM_MODEL_DIR"]
    fn embed_batch_returns_correct_count() {
        let embedder = require_embedder();
        let texts = ["hello world", "goodbye world", "semantic search"];
        let results = embedder
            .embed_batch(&texts)
            .expect("embed_batch should succeed");

        assert_eq!(results.len(), texts.len());
        for vec in &results {
            assert_eq!(vec.len(), GOVERNED_DIM);
        }
    }

    // ── Digest verification (no real weights needed) ─────────────────────────

    /// A fresh empty directory under the system temp dir.
    fn scratch_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nexum-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create scratch dir");
        dir
    }

    /// Write synthetic governed files into `dir` and return a manifest that
    /// pins their digests.
    fn synthetic_weights(dir: &Path) -> String {
        let mut manifest = String::new();
        for (i, file) in GOVERNED_FILES.iter().enumerate() {
            let body = format!("synthetic {file} body {i}").into_bytes();
            std::fs::write(dir.join(file), &body).expect("write synthetic file");
            manifest.push_str(&format!("{}  {file}\n", hex::encode(Sha256::digest(&body))));
        }
        manifest
    }

    /// Flip the low bit of one byte in `path`.
    fn flip_one_byte(path: &Path, offset: usize) {
        let mut bytes = std::fs::read(path).expect("read file to flip");
        bytes[offset] ^= 0x01;
        std::fs::write(path, bytes).expect("write flipped file");
    }

    /// The compiled-in manifest pins every governed file with a 32-byte digest.
    #[test]
    fn governed_manifest_pins_every_file() {
        let entries = parse_manifest(WEIGHTS_MANIFEST).expect("governed manifest parses");
        assert_eq!(entries.len(), GOVERNED_FILES.len());
        for file in GOVERNED_FILES {
            pinned_digest(&entries, file).expect("governed file is pinned");
        }
    }

    /// Malformed manifest lines are rejected, never ignored.
    #[test]
    fn malformed_manifest_is_rejected() {
        for bad in [
            "not-a-digest  config.json",
            "abcd  config.json",
            &format!("{}config.json", "0".repeat(64)),
            &format!("{}  ../config.json", "0".repeat(64)),
        ] {
            assert!(
                matches!(parse_manifest(bad), Err(EmbedError::Manifest(_))),
                "manifest line {bad:?} must be rejected"
            );
        }
    }

    /// Files whose digests match the manifest are read back unchanged.
    #[test]
    fn matching_files_are_accepted() {
        let dir = scratch_dir("match");
        let manifest = synthetic_weights(&dir);
        let verified = read_verified_dir(&dir, &manifest).expect("matching files verify");
        assert_eq!(verified.config, b"synthetic config.json body 0");
        assert_eq!(verified.weights, b"synthetic model.safetensors body 2");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A weight file with one flipped byte is refused (test plan).
    #[test]
    fn flipped_byte_is_refused() {
        for file in GOVERNED_FILES {
            let dir = scratch_dir("flip");
            let manifest = synthetic_weights(&dir);
            flip_one_byte(&dir.join(file), 3);
            match read_verified_dir(&dir, &manifest) {
                Err(EmbedError::DigestMismatch { file: got, .. }) => {
                    assert!(got.ends_with(file), "mismatch names {got}, expected {file}")
                }
                Err(other) => panic!("{file}: expected DigestMismatch, got {other}"),
                Ok(_) => panic!("{file}: a flipped byte must be refused"),
            }
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    /// A missing governed file is an error, not a fallback.
    #[test]
    fn missing_file_is_refused() {
        let dir = scratch_dir("missing");
        let manifest = synthetic_weights(&dir);
        std::fs::remove_file(dir.join(WEIGHTS_FILE)).expect("remove weights");
        assert!(matches!(
            read_verified_dir(&dir, &manifest),
            Err(EmbedError::ModelLoad(_))
        ));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `Embedder::from_dir` checks the governed digests before it parses
    /// anything, so files that are not the governed weights are refused.
    #[test]
    fn embedder_refuses_unpinned_files() {
        let dir = scratch_dir("unpinned");
        synthetic_weights(&dir);
        assert!(matches!(
            Embedder::from_dir(&dir),
            Err(EmbedError::DigestMismatch { .. })
        ));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The real governed weights with one flipped byte are refused.  Without
    /// the digest check this tampered safetensors file would load cleanly.
    #[test]
    #[ignore = "needs the governed weights in NEXUM_MODEL_DIR"]
    fn real_weights_with_flipped_byte_are_refused() {
        let src = configured_model_dir().expect("NEXUM_MODEL_DIR must be set");
        let dir = scratch_dir("real-flip");
        for file in GOVERNED_FILES {
            std::fs::copy(src.join(file), dir.join(file)).expect("copy governed file");
        }
        // Flip a byte deep in the tensor data, past the safetensors header.
        let len = std::fs::metadata(dir.join(WEIGHTS_FILE))
            .expect("stat")
            .len() as usize;
        flip_one_byte(&dir.join(WEIGHTS_FILE), len - 16);
        let result = Embedder::from_dir(&dir);
        std::fs::remove_dir_all(&dir).ok();
        assert!(
            matches!(result, Err(EmbedError::DigestMismatch { .. })),
            "a tampered weights file must be refused"
        );
    }
}
