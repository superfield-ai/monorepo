//! Offline probe for the governed embedding weights.
//!
//! Nexum makes no network call.  `Embedder::new()` (`crates/nexum/src/embed.rs`)
//! loads three files from the directory named by `NEXUM_MODEL_DIR`:
//! `config.json`, `tokenizer.json`, and `model.safetensors`.  Each file must
//! match its SHA-256 digest in `models/embedding.sha256`.  The embedder refuses
//! a file whose digest differs.
//!
//! `scripts/fetch-embed-weights.sh` installs the files and checks the same
//! manifest.  The `governed-embed-weights` CI action runs that script, exports
//! `NEXUM_MODEL_DIR`, and then runs the ignored probe below.  Nexum has no HTTP
//! client in its dependency tree, so a pass shows the weights loaded locally.

use nexum::embed::{
    parse_manifest, Embedder, GOVERNED_DIM, GOVERNED_FILES, GOVERNED_MODEL,
    GOVERNED_MODEL_REVISION, MODEL_DIR_ENV, WEIGHTS_MANIFEST,
};

/// Pin the governance constants and the compiled-in manifest.
///
/// Always runs (cheap, no weights needed).
#[test]
fn governed_weights_are_pinned() {
    assert_eq!(GOVERNED_MODEL, "sentence-transformers/all-MiniLM-L6-v2");
    assert_eq!(GOVERNED_MODEL_REVISION, "c9745ed");
    assert_eq!(GOVERNED_DIM, 384);
    assert_eq!(MODEL_DIR_ENV, "NEXUM_MODEL_DIR");

    let entries = parse_manifest(WEIGHTS_MANIFEST).expect("the governed manifest parses");
    let names: Vec<&str> = entries.iter().map(|(name, _)| name.as_str()).collect();
    for file in GOVERNED_FILES {
        assert!(names.contains(&file), "the manifest must pin {file}");
    }
}

/// The compiled-in manifest is byte-identical to the file the install script
/// and the CI action check.
#[test]
fn compiled_manifest_matches_repo_file() {
    let on_disk = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../models/embedding.sha256"
    ))
    .expect("read models/embedding.sha256");
    assert_eq!(on_disk, WEIGHTS_MANIFEST);
}

/// Load the governed weights from `NEXUM_MODEL_DIR` with no network.
///
/// `#[ignore]`d because it needs the real weights.  The CI action runs it with
/// `--include-ignored` after it installs and verifies them.
#[test]
#[ignore = "needs the governed weights in NEXUM_MODEL_DIR"]
fn embedder_resolves_governed_weights_offline() {
    let embedder = Embedder::new()
        .expect("Embedder::new() must load the verified governed weights from NEXUM_MODEL_DIR");
    let v = embedder
        .embed_one("offline resolution probe")
        .expect("embed_one should succeed once weights load");
    assert_eq!(
        v.len(),
        GOVERNED_DIM,
        "the offline embedder must produce a {GOVERNED_DIM}-dim vector"
    );
}
