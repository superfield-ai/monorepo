//! Signing: the golden manifest, the signed bytes, every refusal, reproducibility, and where the private key goes.

mod support;

use std::collections::BTreeMap;
use std::os::unix::fs::symlink;
use std::path::Path;

use melt_web_bundle::{
    sign, verify, Manifest, ManifestSignature, ManifestSigner, Refusal, SignError, SignOptions,
    SignerError, FORMAT_MELT_RELEASE_MANIFEST,
};
use p256::ecdsa::signature::Verifier as _;
use p256::ecdsa::Signature;
use support::*;

const GOLDEN: &[u8] = include_bytes!("data/release_manifest_v1.json");

/// Every file of a directory by name, with its bytes.
fn snapshot(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (
                e.file_name().into_string().unwrap(),
                std::fs::read(e.path()).unwrap(),
            )
        })
        .collect()
}

fn signature_of(bundle: &Path) -> [u8; 64] {
    use base64::Engine as _;
    let line = std::fs::read_to_string(bundle.join("manifest.sig")).unwrap();
    let encoded = line.trim_end().rsplit(' ').next().unwrap();
    base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .unwrap()
        .try_into()
        .unwrap()
}

#[test]
fn the_golden_dist_gives_the_golden_manifest() {
    let f = Fixture::from_sign();
    let want = signable_manifest(GOLDEN);
    let written = std::fs::read(f.bundle.join("manifest.json")).unwrap();
    assert_eq!(
        String::from_utf8_lossy(&written),
        String::from_utf8_lossy(&want)
    );
    assert_eq!(f.signed.manifest_bytes, want);
    assert_eq!(Manifest::parse(&want).unwrap(), f.signed.manifest);

    // The golden manifest itself holds names `sign` refuses. The format holds it all the same.
    let f = Fixture::new();
    assert_eq!(f.signed.manifest_bytes, GOLDEN);
    let parsed = Manifest::parse(GOLDEN).unwrap();
    assert_eq!(parsed, f.signed.manifest);
    assert_eq!(parsed.encode().unwrap(), GOLDEN);
}

#[test]
fn the_signature_is_es256_over_the_ccsd_domain_the_format_byte_and_the_manifest() {
    let f = Fixture::from_sign();
    let trusted = [f.signer.trusted(f.tmp.path())];
    let check = || verify(&f.bundle, &trusted, "dev", "web", 0);

    let verified = check().unwrap();
    assert_eq!(verified.manifest, f.signed.manifest);
    assert_eq!(verified.fingerprint, f.signer.fingerprint());
    assert_eq!(f.signed.fingerprint, f.signer.fingerprint());
    assert_eq!(trusted[0].fingerprint(), f.signer.fingerprint());
    let dist: BTreeMap<String, Vec<u8>> = signable_dist()
        .iter()
        .map(|(n, b)| (n.to_string(), b.to_vec()))
        .collect();
    assert_eq!(verified.files, dist);

    // `manifest.sig` is one line in the stated form.
    let line = std::fs::read_to_string(f.bundle.join("manifest.sig")).unwrap();
    let prefix = format!("es256 {} ", f.signer.fingerprint());
    assert!(line.starts_with(&prefix), "{line:?}");
    assert_eq!(line.len(), prefix.len() + 88 + 1, "{line:?}");
    assert_eq!(line.matches('\n').count(), 1);

    // An independent check, with the domain spelled out here.
    let manifest = std::fs::read(f.bundle.join("manifest.json")).unwrap();
    let signature = Signature::from_slice(&signature_of(&f.bundle)).unwrap();
    let mut message = b"ccsd-typed-sign-v1\0".to_vec();
    message.push(0x02);
    message.extend_from_slice(&manifest);
    f.signer
        .verifying_key()
        .verify(&message, &signature)
        .expect("the signature covers ccsd-typed-sign-v1\\0 || 0x02 || manifest.json");
    assert_eq!(melt_web_bundle::signed_bytes(&manifest), message);
    assert_eq!(melt_web_bundle::TYPED_SIGN_DOMAIN, b"ccsd-typed-sign-v1\0");
    assert_eq!(FORMAT_MELT_RELEASE_MANIFEST, 2);

    // The same key over other bytes is refused.
    let refused = Refusal::BadSignature(f.signer.fingerprint());
    let no_domain = manifest.clone();
    let format_one = [&b"ccsd-typed-sign-v1\0"[..], &[0x01], &manifest].concat();
    let no_domain_with_format = [&[0x02][..], &manifest].concat();
    for other in [no_domain, format_one, no_domain_with_format] {
        f.write_signature(&f.signer.sign_raw(&other));
        let got = check().unwrap_err();
        assert_eq!(got, refused);
        assert_eq!(
            got.to_string(),
            format!("signature does not verify (key {})", f.signer.fingerprint())
        );
    }
}

#[test]
fn two_signs_of_one_dist_give_identical_manifest_and_file_bytes() {
    let tmp = TempDir::new().unwrap();
    let mut backwards = signable_dist();
    backwards.reverse();
    let mut signer = TestSigner::new();
    let mut outs = Vec::new();
    for (tag, files) in [("a", signable_dist()), ("b", backwards)] {
        let dist = tmp.path().join(format!("dist-{tag}"));
        let out = tmp.path().join(format!("out-{tag}"));
        write_dist(&dist, &files);
        sign(&dist, &out, &golden_options(), &mut signer).unwrap();
        let mut got = snapshot(&out);
        // The signature may differ between signers. Everything else may not.
        got.remove("manifest.sig").unwrap();
        outs.push(got);
    }
    assert_eq!(outs[0], outs[1]);
    assert_eq!(outs[0]["manifest.json"], signable_manifest(GOLDEN));
    assert_eq!(outs[0].len(), GOLDEN_DIST.len() + 1);
}

/// Signs a small dist that `prepare` changed, and returns the refusal. The signer must not have been asked.
fn refused_before_the_signer(
    prepare: impl Fn(&Path),
    options: SignOptions,
    case: &str,
) -> SignError {
    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    let out = tmp.path().join("out");
    write_dist(&dist, &[("index.html", b"<p>")]);
    prepare(&dist);
    let mut signer = TestSigner::new();
    let error = sign(&dist, &out, &options, &mut signer).expect_err(case);
    assert_eq!(signer.calls, 0, "{case}: the signer was called");
    assert!(!out.exists(), "{case}: out was made");
    error
}

#[test]
fn a_dist_entry_a_bundle_cannot_hold_is_refused_before_the_signer() {
    type Prepare = fn(&Path);
    let cases: &[(&str, Prepare, &str, &str)] = &[
        (
            "directory",
            |d| std::fs::create_dir(d.join("assets")).unwrap(),
            "assets",
            "is a directory",
        ),
        (
            "link to a file",
            |d| symlink("index.html", d.join("alias.html")).unwrap(),
            "alias.html",
            "is a link",
        ),
        (
            "dangling link",
            |d| symlink("/nonexistent", d.join("gone")).unwrap(),
            "gone",
            "is a link",
        ),
        (
            "pipe",
            |d| {
                let path = std::ffi::CString::new(d.join("pipe").to_str().unwrap()).unwrap();
                assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
            },
            "pipe",
            "is not a regular file",
        ),
        (
            "space",
            |d| std::fs::write(d.join("a b.js"), b"x").unwrap(),
            "a b.js",
            "is not an allowed file name",
        ),
        (
            "non-ASCII",
            |d| std::fs::write(d.join("caf\u{e9}.js"), b"x").unwrap(),
            "caf\u{e9}.js",
            "is not an allowed file name",
        ),
        (
            "manifest.json",
            |d| std::fs::write(d.join("manifest.json"), b"{}").unwrap(),
            "manifest.json",
            "is not an allowed file name",
        ),
        (
            "manifest.sig",
            |d| std::fs::write(d.join("manifest.sig"), b"x").unwrap(),
            "manifest.sig",
            "is not an allowed file name",
        ),
    ];
    for (case, prepare, want_name, want_why) in cases {
        match refused_before_the_signer(prepare, golden_options(), case) {
            SignError::Dist { name, why } => {
                assert_eq!((name.as_str(), why), (*want_name, *want_why), "{case}")
            }
            other => panic!("{case}: {other}"),
        }
    }
    let long = format!("{}.js", "a".repeat(98));
    let error = refused_before_the_signer(
        |d| std::fs::write(d.join(&long), b"x").unwrap(),
        golden_options(),
        "101 bytes",
    );
    assert!(matches!(error, SignError::Dist { .. }), "{error}");
}

#[test]
fn a_file_with_no_content_type_is_refused_before_signing() {
    for name in ["notes.txt", "LICENSE", "a.wasm"] {
        let error = refused_before_the_signer(
            |d| {
                std::fs::write(d.join("csp.json"), b"{}").unwrap();
                std::fs::write(d.join(name), b"notes").unwrap();
            },
            golden_options(),
            name,
        );
        assert_eq!(
            error.to_string(),
            format!("dist entry {name:?} has no known content type")
        );
        assert!(matches!(error, SignError::Dist { .. }), "{error}");
    }

    // An empty `out` stays empty.
    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    let out = tmp.path().join("out");
    write_dist(
        &dist,
        &[
            ("index.html", b"<p>"),
            ("csp.json", b"{}"),
            ("notes.txt", b"notes"),
        ],
    );
    std::fs::create_dir(&out).unwrap();
    let mut signer = TestSigner::new();
    let error = sign(&dist, &out, &golden_options(), &mut signer).unwrap_err();
    assert!(error.to_string().contains("notes.txt"), "{error}");
    assert_eq!(signer.calls, 0);
    assert!(snapshot(&out).is_empty());
}

#[test]
fn a_dist_with_an_mjs_file_signs() {
    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    let out = tmp.path().join("out");
    let files: &[(&str, &[u8])] = &[
        ("index-0a1b2c3d.css", b"body{}"),
        ("index.html", b"<p>"),
        ("index-0a1b2c3d.js", b"1"),
        ("csp.json", b"{}"),
        ("index-pxtgym3d.mjs", b"2"),
        ("a-0a1b2c3d.woff2", b"3"),
        ("b-0a1b2c3d.woff2", b"4"),
    ];
    write_dist(&dist, files);
    let mut signer = TestSigner::new();
    let signed = sign(&dist, &out, &golden_options(), &mut signer).unwrap();
    assert_eq!(signer.calls, 1);
    assert_eq!(signed.manifest.files.len(), files.len());
    verify(&out, &[signer.trusted(tmp.path())], "dev", "web", 0).unwrap();
}

#[test]
fn a_bad_option_or_file_count_is_refused_before_the_signer() {
    let change = |f: fn(&mut SignOptions)| {
        let mut options = golden_options();
        f(&mut options);
        options
    };
    let cases = [
        ("version 0", change(|o| o.version = 0)),
        ("version 2^53", change(|o| o.version = 1 << 53)),
        ("short git sha", change(|o| o.git_sha.truncate(39))),
        ("long git sha", change(|o| o.git_sha.push('0'))),
        (
            "upper-case git sha",
            change(|o| o.git_sha = o.git_sha.to_uppercase()),
        ),
        (
            "git sha that is not hex",
            change(|o| o.git_sha = "g".repeat(40)),
        ),
        ("environment", change(|o| o.environment = "Dev".into())),
        ("empty environment", change(|o| o.environment.clear())),
        ("name", change(|o| o.name = "web_1".into())),
        ("long name", change(|o| o.name = "a".repeat(64))),
        ("build id", change(|o| o.build_id = "a/b".into())),
        ("escaped build id", change(|o| o.build_id = "a\"b".into())),
    ];
    for (case, options) in cases {
        let error = refused_before_the_signer(|_| {}, options, case);
        assert!(matches!(error, SignError::Manifest(_)), "{case}: {error}");
    }

    let empty = refused_before_the_signer(
        |d| std::fs::remove_file(d.join("index.html")).unwrap(),
        golden_options(),
        "empty dist",
    );
    assert!(matches!(empty, SignError::Manifest(_)), "{empty}");

    let too_many = refused_before_the_signer(
        |d| {
            for i in 0..1024 {
                std::fs::write(d.join(format!("f{i}")), b"").unwrap();
            }
        },
        golden_options(),
        "1025 files",
    );
    assert!(matches!(too_many, SignError::Manifest(_)), "{too_many}");

    // 700 files with long names fit the file count but not the manifest limit.
    let too_long = refused_before_the_signer(
        |d| {
            for i in 0..700 {
                std::fs::write(d.join(format!("{i:0>100}")), b"").unwrap();
            }
        },
        golden_options(),
        "manifest over 61440 bytes",
    );
    assert_eq!(too_long.to_string(), "the manifest is over 61440 bytes");
}

#[test]
fn an_out_that_is_not_an_empty_directory_is_refused_before_the_signer() {
    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    write_dist(&dist, &[("index.html", b"<p>")]);
    let full = tmp.path().join("full");
    write_dist(&full, &[("keep", b"mine")]);
    let file = tmp.path().join("file");
    std::fs::write(&file, b"mine").unwrap();
    let empty = tmp.path().join("empty");
    std::fs::create_dir(&empty).unwrap();
    let link = tmp.path().join("link");
    symlink(&empty, &link).unwrap();

    let mut signer = TestSigner::new();
    for out in [&full, &file, &link, &dist] {
        let error = sign(&dist, out, &golden_options(), &mut signer).unwrap_err();
        assert!(matches!(error, SignError::OutNotEmpty(_)), "{error}");
    }
    assert_eq!(signer.calls, 0);
    assert_eq!(snapshot(&full).len(), 1);
    assert_eq!(std::fs::read(&file).unwrap(), b"mine");
    assert!(snapshot(&empty).is_empty());

    // An empty directory is accepted.
    sign(&dist, &empty, &golden_options(), &mut signer).unwrap();
    assert_eq!(signer.calls, 1);
    assert_eq!(snapshot(&empty).len(), 3);
}

/// Answers whatever `answer` makes of the manifest.
struct Answers<F>(F);

impl<F: Fn(u64, &[u8]) -> Result<ManifestSignature, SignerError>> ManifestSigner for Answers<F> {
    fn sign_manifest(
        &mut self,
        version: u64,
        manifest: &[u8],
    ) -> Result<ManifestSignature, SignerError> {
        (self.0)(version, manifest)
    }
}

/// The other encoding of the same signature: `s` replaced by `n - s`.
fn high_s(signature: [u8; 64]) -> [u8; 64] {
    let low = Signature::from_slice(&signature).unwrap();
    let (r, s) = low.split_scalars();
    let high = Signature::from_scalars(r.to_bytes(), (-*s).to_bytes()).unwrap();
    assert_ne!(high, low);
    high.to_bytes().into()
}

#[test]
fn a_signature_that_does_not_verify_is_refused_and_nothing_is_written() {
    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    write_dist(&dist, &signable_dist());
    let key = TestSigner::new();
    let other = TestSigner::new();
    let good = |m: &[u8]| key.sign_raw(&ccsd_bytes(m));

    type Make<'a> = Box<dyn Fn(&[u8]) -> ([u8; 64], [u8; 65]) + 'a>;
    let cases: Vec<(&str, Make)> = vec![
        (
            "another key's signature",
            Box::new(|m| (other.sign_raw(&ccsd_bytes(m)), key.public_key())),
        ),
        (
            "another public key",
            Box::new(|m| (good(m), other.public_key())),
        ),
        (
            "no domain",
            Box::new(|m| (key.sign_raw(m), key.public_key())),
        ),
        (
            "one flipped bit",
            Box::new(|m| {
                let mut s = good(m);
                s[63] ^= 1;
                (s, key.public_key())
            }),
        ),
        ("high S", Box::new(|m| (high_s(good(m)), key.public_key()))),
        ("all zero", Box::new(|_| ([0; 64], key.public_key()))),
        ("not a point", Box::new(|m| (good(m), [4; 65]))),
    ];
    let absent = tmp.path().join("absent");
    let empty = tmp.path().join("empty");
    std::fs::create_dir(&empty).unwrap();
    for (case, make) in &cases {
        for out in [&absent, &empty] {
            let mut signer = Answers(|_, m: &[u8]| {
                let (signature, public_key) = make(m);
                Ok(ManifestSignature {
                    signature,
                    public_key,
                })
            });
            let error = sign(&dist, out, &golden_options(), &mut signer).expect_err(case);
            assert!(matches!(error, SignError::BadSignature), "{case}: {error}");
        }
        assert!(!absent.exists(), "{case}");
        assert!(snapshot(&empty).is_empty(), "{case}");
    }
}

#[test]
fn the_signer_gets_the_version_and_the_manifest_and_its_error_is_handed_back() {
    #[derive(Debug)]
    struct Refused;
    impl std::fmt::Display for Refused {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("version already signed")
        }
    }
    impl std::error::Error for Refused {}

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    let out = tmp.path().join("out");
    write_dist(&dist, &signable_dist());
    let mut signer = Answers(|version, manifest: &[u8]| {
        assert_eq!(version, 7);
        assert_eq!(manifest, signable_manifest(GOLDEN));
        Err(Box::new(Refused) as SignerError)
    });
    match sign(&dist, &out, &golden_options(), &mut signer) {
        Err(SignError::Signer(e)) => assert!(e.downcast_ref::<Refused>().is_some()),
        other => panic!("{other:?}"),
    }
    assert!(!out.exists());
}

/// Every regular file under `dir` that holds one of `needles`.
fn files_holding(dir: &Path, needles: &[Vec<u8>]) -> (usize, Vec<std::path::PathBuf>) {
    let (mut read, mut found) = (0, Vec::new());
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                stack.push(entry.path());
                continue;
            }
            let bytes = std::fs::read(entry.path()).unwrap();
            read += 1;
            if needles
                .iter()
                .any(|n| bytes.windows(n.len()).any(|w| w == n))
            {
                found.push(entry.path());
            }
        }
    }
    (read, found)
}

#[test]
fn no_file_holds_the_private_key_after_sign_and_verify() {
    use base64::Engine as _;
    let f = Fixture::from_sign();
    let trusted = [f.signer.trusted(f.tmp.path())];
    verify(&f.bundle, &trusted, "dev", "web", 0).unwrap();

    let secret = f.signer.secret_bytes();
    let hex: String = secret.iter().map(|b| format!("{b:02x}")).collect();
    let needles = vec![
        secret.clone(),
        hex.to_uppercase().into_bytes(),
        hex.into_bytes(),
        base64::engine::general_purpose::STANDARD_NO_PAD
            .encode(&secret)
            .into_bytes(),
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(&secret)
            .into_bytes(),
    ];
    let (read, found) = files_holding(f.tmp.path(), &needles);
    // The dist, the bundle and the public key file were all read.
    assert_eq!(read, 2 * GOLDEN_DIST.len() + 2 + 1);
    assert!(found.is_empty(), "the private key is in {found:?}");
    // The search does find what is there.
    let (_, signed) = files_holding(f.tmp.path(), &[f.signer.fingerprint().into_bytes()]);
    assert!(signed.contains(&f.bundle.join("manifest.sig")));
}

#[test]
fn neither_the_crate_nor_the_command_reads_the_environment_or_links_a_key_holder() {
    let root = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak());
    let mut sources: Vec<_> = std::fs::read_dir(root.join("src"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(sources.len(), 4, "{sources:?}");
    sources.push(root.join("../melt-cli/src/web_bundle.rs"));
    for path in sources {
        let text = std::fs::read_to_string(&path).unwrap();
        for banned in ["env::", "env!(", "getenv", "environ()"] {
            assert!(
                !text.contains(banned),
                "{} reads the environment: {banned}",
                path.display()
            );
        }
    }
    let manifest = std::fs::read_to_string(root.join("Cargo.toml")).unwrap();
    assert!(manifest.contains("ccsd-protocol"));
    for banned in ["melt-cred", "ccsd-core"] {
        assert!(
            !manifest
                .lines()
                .filter(|l| !l.trim_start().starts_with('#'))
                .any(|l| l.contains(banned)),
            "Cargo.toml names {banned}"
        );
    }
}
