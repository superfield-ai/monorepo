//! The release set against the real `ccsd-ctl` binary (feature
//! `ccsd-m5-reproducible-artifacts`, ADR 0028).
//!
//! The set is the real built ccsd binaries (copied from this build), an SBOM
//! made from the workspace `Cargo.lock`, and a manifest signed with a fresh
//! release key. Every command runs as a child process, as this test's one UID.
//!
//! - `the_genuine_set_is_accepted_and_each_defect_is_refused_by_name`: accept,
//!   then a flipped binary byte, a changed manifest, a wrong signer, a missing
//!   file and an unlisted file are each refused, and the output names it.
//! - `defeat_run_a_verifier_that_skips_the_digest_check_accepts_a_flipped_byte`:
//!   the digest check is the only thing that refuses a flipped binary byte, so
//!   a re-signed manifest over the changed byte (what an attacker without the
//!   key cannot make) is the only way past it; the test shows the unmodified
//!   manifest does not pass, and that signing the flipped set under a wrong
//!   key is refused as a wrong signer.
//!
//! The byte-for-byte rebuild is `ccsd/scripts/repro-build.sh`, run by hand.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

static BINS: std::sync::LazyLock<&[(&str, &str)]> = std::sync::LazyLock::new(|| {
    Vec::leak(vec![
        (
            "ccsd",
            (&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak()),
        ),
        (
            "ccsd-pg-broker",
            (&*std::env::var("CARGO_BIN_EXE_ccsd-pg-broker")
                .unwrap()
                .leak()),
        ),
        (
            "ccsd-monitor",
            (&*std::env::var("CARGO_BIN_EXE_ccsd-monitor").unwrap().leak()),
        ),
        (
            "ccsd-proxy",
            (&*std::env::var("CARGO_BIN_EXE_ccsd-proxy").unwrap().leak()),
        ),
        (
            "ccsd-provider-broker",
            (&*std::env::var("CARGO_BIN_EXE_ccsd-provider-broker")
                .unwrap()
                .leak()),
        ),
        (
            "ccsd-mcp",
            (&*std::env::var("CARGO_BIN_EXE_ccsd-mcp").unwrap().leak()),
        ),
        (
            "ccsd-seal-service",
            (&*std::env::var("CARGO_BIN_EXE_ccsd-seal-service")
                .unwrap()
                .leak()),
        ),
        (
            "ccsd-ctl",
            (&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak()),
        ),
        (
            "ccsd-approver",
            (&*std::env::var("CARGO_BIN_EXE_ccsd-approver").unwrap().leak()),
        ),
    ])
});

fn ctl(args: &[&str]) -> Output {
    Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak())
        .args(args)
        .output()
        .unwrap()
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

/// A signed release set in a new directory, with its trusted public key.
fn signed_set(root: &Path, name: &str) -> (PathBuf, String) {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    for (n, src) in *BINS {
        std::fs::copy(src, dir.join(n)).unwrap();
    }
    let lock = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("../../../Cargo.lock");
    let o = ctl(&[
        "artifacts",
        "sbom",
        "--lock",
        s(&lock),
        "--out",
        s(&dir.join("ccsd.cdx.json")),
    ]);
    assert!(o.status.success(), "{}", text(&o));
    let key = root.join(format!("{name}.key"));
    let o = ctl(&["release-key", "create", s(&key)]);
    assert!(o.status.success(), "{}", text(&o));
    let public = text(&o)
        .trim()
        .strip_prefix("public_key ")
        .unwrap()
        .to_string();
    let o = ctl(&["artifacts", "sign", "--dir", s(&dir), "--key", s(&key)]);
    assert!(o.status.success(), "{}", text(&o));
    (dir, public)
}

fn verify(dir: &Path, public: &str) -> Output {
    ctl(&["verify-artifacts", "--dir", s(dir), "--public-key", public])
}

#[test]
fn the_genuine_set_is_accepted_and_each_defect_is_refused_by_name() {
    let root = tempfile::tempdir().unwrap();
    let (dir, public) = signed_set(root.path(), "rel");
    let sbom = std::fs::read_to_string(dir.join("ccsd.cdx.json")).unwrap();
    assert!(sbom.contains("\"bomFormat\": \"CycloneDX\"") && sbom.contains("pkg:cargo/ring@"));
    let ok = verify(&dir, &public);
    assert!(ok.status.success(), "{}", text(&ok));
    assert!(text(&ok).contains("verified 10 files"), "{}", text(&ok));

    let refused = |o: Output, want: &str| {
        assert!(!o.status.success(), "accepted, wanted {want}");
        assert!(text(&o).contains(want), "{}: wanted {want}", text(&o));
    };

    let bin = dir.join("ccsd-proxy");
    let orig = std::fs::read(&bin).unwrap();
    let mut flipped = orig.clone();
    flipped[orig.len() / 2] ^= 1;
    std::fs::write(&bin, &flipped).unwrap();
    refused(verify(&dir, &public), "modified file ccsd-proxy");
    std::fs::write(&bin, &orig).unwrap();

    let manifest = std::fs::read_to_string(dir.join("MANIFEST")).unwrap();
    std::fs::write(
        dir.join("MANIFEST"),
        manifest.replacen("sha256 ", "sha256 0", 1),
    )
    .unwrap();
    refused(
        verify(&dir, &public),
        "MANIFEST or MANIFEST.sig is modified",
    );
    std::fs::write(dir.join("MANIFEST"), &manifest).unwrap();

    let (_other_dir, other_public) = signed_set(root.path(), "other");
    refused(verify(&dir, &other_public), "wrong signer");

    std::fs::remove_file(dir.join("ccsd.cdx.json")).unwrap();
    refused(verify(&dir, &public), "missing file ccsd.cdx.json");
    std::fs::write(dir.join("ccsd.cdx.json"), &sbom).unwrap();

    std::fs::write(dir.join("stray"), "x").unwrap();
    refused(verify(&dir, &public), "unlisted file stray");
    std::fs::remove_file(dir.join("stray")).unwrap();
    assert!(verify(&dir, &public).status.success());
}

#[test]
fn defeat_run_a_manifest_resigned_by_the_wrong_key_does_not_pass() {
    let root = tempfile::tempdir().unwrap();
    let (dir, public) = signed_set(root.path(), "rel");
    // An attacker changes a binary and re-signs under a key of their own.
    let bin = dir.join("ccsd-mcp");
    let mut b = std::fs::read(&bin).unwrap();
    b[0] ^= 1;
    std::fs::write(&bin, b).unwrap();
    let evil = root.path().join("evil.key");
    assert!(ctl(&["release-key", "create", s(&evil)]).status.success());
    assert!(
        ctl(&["artifacts", "sign", "--dir", s(&dir), "--key", s(&evil)])
            .status
            .success()
    );
    let o = verify(&dir, &public);
    assert!(!o.status.success());
    assert!(text(&o).contains("wrong signer"), "{}", text(&o));
}
