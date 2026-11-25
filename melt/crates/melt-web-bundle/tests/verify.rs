//! Verification: every refusal by name, in order, over bundles signed in memory.

mod support;

use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use melt_web_bundle::{verify, Refusal, TrustedKey, Verified};
use support::*;

/// Verifies a fixture as the deploy side does, with the fixture's key pinned.
fn check(f: &Fixture) -> Result<Verified, Refusal> {
    check_as(f, "dev", "web", 0)
}

fn check_as(f: &Fixture, environment: &str, name: &str, served: u64) -> Result<Verified, Refusal> {
    let keys = [f.signer.trusted(f.tmp.path())];
    verify(&f.bundle, &keys, environment, name, served)
}

/// Asserts the refusal and its name.
#[track_caller]
fn refused(got: Result<Verified, Refusal>, want: Refusal, name: &str) {
    let got = got.expect_err(name);
    assert_eq!(got, want);
    assert_eq!(got.to_string(), name);
}

fn read(f: &Fixture, name: &str) -> Vec<u8> {
    std::fs::read(f.bundle.join(name)).unwrap()
}

fn write(f: &Fixture, name: &str, bytes: &[u8]) {
    std::fs::write(f.bundle.join(name), bytes).unwrap();
}

#[test]
fn a_good_bundle_verifies_above_the_served_version() {
    let f = Fixture::new();
    for served in [0, 6] {
        let verified = check_as(&f, "dev", "web", served).unwrap();
        assert_eq!(verified.manifest.version, 7);
        assert_eq!(verified.manifest.build_id, "2026.11.23-1");
        assert_eq!(verified.files.len(), GOLDEN_DIST.len());
    }
}

#[test]
fn a_signature_file_in_any_other_form_is_malformed() {
    let f = Fixture::new();
    let good = String::from_utf8(read(&f, "manifest.sig")).unwrap();
    let print = f.signer.fingerprint();
    let encoded = good.trim_end().rsplit(' ').next().unwrap();
    let cases = [
        ("two lines", format!("{good}{good}")),
        ("a blank second line", format!("{good}\n")),
        ("no newline", good.trim_end().to_string()),
        ("a carriage return", format!("{}\r\n", good.trim_end())),
        ("empty", String::new()),
        ("another algorithm", good.replacen("es256", "ed25519", 1)),
        (
            "an upper-case fingerprint",
            format!("es256 ABCDEF0123456789 {encoded}\n"),
        ),
        (
            "a short fingerprint",
            format!("es256 {} {encoded}\n", &print[..15]),
        ),
        ("no signature", format!("es256 {print}\n")),
        ("a short signature", format!("es256 {print} AAAA\n")),
        ("no padding", good.replace("==", "")),
        ("a fourth word", format!("{} x\n", good.trim_end())),
        ("too long", "a".repeat(4096)),
    ];
    for (case, line) in cases {
        write(&f, "manifest.sig", line.as_bytes());
        let got = check(&f).expect_err(case);
        assert_eq!(got.to_string(), "signature malformed", "{case}");
        assert_eq!(got, Refusal::SignatureMalformed, "{case}");
    }

    // A missing file, a link to a good one, and a pipe are no signature either.
    let path = f.bundle.join("manifest.sig");
    std::fs::remove_file(&path).unwrap();
    refused(
        check(&f),
        Refusal::SignatureMalformed,
        "signature malformed",
    );
    let elsewhere = f.tmp.path().join("elsewhere.sig");
    std::fs::write(&elsewhere, &good).unwrap();
    symlink(&elsewhere, &path).unwrap();
    refused(
        check(&f),
        Refusal::SignatureMalformed,
        "signature malformed",
    );
    std::fs::remove_file(&path).unwrap();
    mkfifo(&path);
    refused(
        check(&f),
        Refusal::SignatureMalformed,
        "signature malformed",
    );
}

fn mkfifo(path: &Path) {
    let path = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
}

#[test]
fn a_key_that_is_not_trusted_is_named_by_fingerprint() {
    let f = Fixture::new();
    let print = f.signer.fingerprint();
    let other = TestSigner::new().trusted(f.tmp.path());
    for keys in [vec![], vec![other.clone()]] {
        refused(
            verify(&f.bundle, &keys, "dev", "web", 0),
            Refusal::UntrustedKey(print.clone()),
            &format!("untrusted key {print}"),
        );
    }
    // A second trusted key lets a key change overlap, in either order.
    let own = f.signer.trusted(f.tmp.path());
    for keys in [[other.clone(), own.clone()], [own, other]] {
        verify(&f.bundle, &keys, "dev", "web", 0).unwrap();
    }
}

#[test]
fn one_changed_manifest_byte_does_not_verify() {
    let f = Fixture::new();
    let print = f.signer.fingerprint();
    let want = format!("signature does not verify (key {print})");
    let manifest = read(&f, "manifest.json");
    // The version 7 becomes 8: still canonical, so only the signature can refuse it.
    let text = String::from_utf8(manifest.clone()).unwrap();
    let changed = text.replacen("\"version\":7", "\"version\":8", 1);
    assert_ne!(changed, text);
    write(&f, "manifest.json", changed.as_bytes());
    refused(check(&f), Refusal::BadSignature(print.clone()), &want);

    for at in [0, manifest.len() / 2, manifest.len() - 1] {
        let mut bytes = manifest.clone();
        bytes[at] ^= 1;
        write(&f, "manifest.json", &bytes);
        refused(check(&f), Refusal::BadSignature(print.clone()), &want);
    }
    // No manifest, and one too long to read.
    std::fs::remove_file(f.bundle.join("manifest.json")).unwrap();
    refused(check(&f), Refusal::BadSignature(print.clone()), &want);
    write(&f, "manifest.json", &vec![b' '; (1 << 20) + 1]);
    refused(check(&f), Refusal::BadSignature(print), &want);
}

#[test]
fn a_changed_signature_does_not_verify() {
    let f = Fixture::new();
    let print = f.signer.fingerprint();
    let want = format!("signature does not verify (key {print})");
    let other = TestSigner::new();
    let signed = ccsd_bytes(&read(&f, "manifest.json"));
    // Another key's signature under the trusted key's fingerprint.
    f.write_signature(&other.sign_raw(&signed));
    refused(check(&f), Refusal::BadSignature(print.clone()), &want);
    // The high-S encoding of a good signature.
    let low = p256::ecdsa::Signature::from_slice(&f.signer.sign_raw(&signed)).unwrap();
    let (r, s) = low.split_scalars();
    let high = p256::ecdsa::Signature::from_scalars(r.to_bytes(), (-*s).to_bytes()).unwrap();
    f.write_signature(&high.to_bytes().into());
    refused(check(&f), Refusal::BadSignature(print), &want);
}

#[test]
fn a_signed_manifest_that_is_not_canonical_is_refused() {
    let f = Fixture::new();
    let good = String::from_utf8(read(&f, "manifest.json")).unwrap();
    let swap = |from: &str, to: &str| {
        let changed = good.replacen(from, to, 1);
        assert_ne!(changed, good, "{from}");
        changed
    };
    let first = good.find("{\"path\"").unwrap();
    let second = first + 1 + good[first + 1..].find("{\"path\"").unwrap();
    let third = second + 1 + good[second + 1..].find("{\"path\"").unwrap();
    let (a, b) = (&good[first..second - 1], &good[second..third - 1]);
    let unsorted = swap(&format!("{a},{b}"), &format!("{b},{a}"));
    let repeated = swap(&format!("{a},{b}"), &format!("{a},{a}"));
    let digest = &good[good.find("\"sha256\":\"").unwrap() + 10..][..64];
    let cases = [
        ("a space", swap(",", ", ")),
        ("a trailing newline", format!("{good}\n")),
        (
            "keys out of order",
            swap(
                "\"environment\":\"dev\",\"name\":\"web\"",
                "\"name\":\"web\",\"environment\":\"dev\"",
            ),
        ),
        ("unsorted files", unsorted),
        ("a repeated path", repeated),
        ("upper-case hex", swap(digest, &digest.to_uppercase())),
        ("an escaped string", swap("\"dev\"", "\"d\\u0065v\"")),
        ("version 0", swap("\"version\":7", "\"version\":0")),
        (
            "version 2^53",
            swap("\"version\":7", "\"version\":9007199254740992"),
        ),
        ("a fraction", swap("\"version\":7", "\"version\":7.0")),
        ("schema 2", swap("\"schema\":1", "\"schema\":2")),
        ("an extra key", swap("\"schema\":1", "\"schema\":1,\"x\":1")),
        (
            "a repeated key",
            swap("\"schema\":1", "\"schema\":1,\"schema\":1"),
        ),
        ("a missing key", swap("\"schema\":1,", "")),
        (
            "the signature as a file",
            swap("\"Zeta.txt\"", "\"manifest.sig\""),
        ),
        (
            "the manifest as a file",
            swap("\"index.html\"", "\"manifest.json\""),
        ),
        ("a path outside the bundle", swap("\"10.js\"", "\"../x\"")),
        ("dot dot", swap("\"10.js\"", "\"..\"")),
        (
            "no files",
            format!("{}[]}}", &good[..good.find('[').unwrap()]),
        ),
        ("not an object", "[]".to_string()),
        (
            "over 61440 bytes",
            swap("\"dev\"", &format!("\"{}\"", "d".repeat(61_440))),
        ),
    ];
    for (case, manifest) in cases {
        f.resign(manifest.as_bytes());
        let got = check(&f).expect_err(case);
        assert_eq!((got.to_string().as_str(), case), ("manifest", case));
    }
    f.resign(good.as_bytes());
    check(&f).unwrap();
}

#[test]
fn the_environment_the_name_and_the_version_must_match() {
    let f = Fixture::new();
    refused(
        check_as(&f, "prod", "web", 0),
        Refusal::Environment,
        "environment",
    );
    refused(check_as(&f, "dev", "admin", 0), Refusal::Name, "name");
    for served in [7, 8, u64::MAX] {
        refused(
            check_as(&f, "dev", "web", served),
            Refusal::Version,
            "version",
        );
    }
    // The first refusal in order wins.
    refused(
        check_as(&f, "prod", "admin", 9),
        Refusal::Environment,
        "environment",
    );
    refused(check_as(&f, "dev", "admin", 9), Refusal::Name, "name");
    std::fs::remove_file(f.bundle.join("app.js")).unwrap();
    refused(check_as(&f, "dev", "web", 9), Refusal::Version, "version");
}

#[test]
fn the_directory_must_hold_exactly_the_listed_regular_files() {
    type Change = fn(&Path, PathBuf);
    let cases: &[(&str, Change)] = &[
        ("a missing file", |b, _| {
            std::fs::remove_file(b.join("app.js")).unwrap()
        }),
        ("a missing empty file", |b, _| {
            std::fs::remove_file(b.join("empty")).unwrap()
        }),
        ("an extra file", |b, _| {
            std::fs::write(b.join("extra.js"), b"x").unwrap()
        }),
        ("an extra hidden file", |b, _| {
            std::fs::write(b.join(".env"), b"x").unwrap()
        }),
        ("an extra link", |b, _| {
            symlink("app.js", b.join("alias.js")).unwrap()
        }),
        (
            "a listed file that is a link to the same bytes",
            |b, tmp| {
                let moved = tmp.join("app.js");
                std::fs::rename(b.join("app.js"), &moved).unwrap();
                symlink(moved, b.join("app.js")).unwrap();
            },
        ),
        ("the manifest as a link", |b, tmp| {
            let moved = tmp.join("manifest.json");
            std::fs::rename(b.join("manifest.json"), &moved).unwrap();
            symlink(moved, b.join("manifest.json")).unwrap();
        }),
        ("an extra directory", |b, _| {
            std::fs::create_dir(b.join("assets")).unwrap()
        }),
        ("a listed file that is a directory", |b, _| {
            std::fs::remove_file(b.join("app.js")).unwrap();
            std::fs::create_dir(b.join("app.js")).unwrap();
        }),
        ("a listed file that is a pipe", |b, _| {
            std::fs::remove_file(b.join("empty")).unwrap();
            mkfifo(&b.join("empty"));
        }),
    ];
    for (case, change) in cases {
        let f = Fixture::new();
        change(&f.bundle, f.tmp.path().to_path_buf());
        let got = check(&f).expect_err(case);
        // A manifest that is a link is never read, so its signature cannot be checked.
        let want = if *case == "the manifest as a link" {
            format!("signature does not verify (key {})", f.signer.fingerprint())
        } else {
            "files".to_string()
        };
        assert_eq!((got.to_string(), *case), (want, *case));
    }
}

#[test]
fn a_changed_file_is_refused_by_contents() {
    let f = Fixture::new();
    let good = read(&f, "app.js");
    let mut same_size = good.clone();
    same_size[0] ^= 1;
    let longer = [&good[..], b" "].concat();
    for bytes in [same_size, longer, good[..good.len() - 1].to_vec()] {
        write(&f, "app.js", &bytes);
        refused(check(&f), Refusal::Contents, "contents");
    }
    write(&f, "app.js", &good);
    write(&f, "empty", b"x");
    refused(check(&f), Refusal::Contents, "contents");
}

#[test]
fn a_signed_size_that_differs_is_refused_by_contents() {
    let f = Fixture::new();
    let good = String::from_utf8(read(&f, "manifest.json")).unwrap();
    let changed = good.replacen("\"size\":0}", "\"size\":1}", 1);
    assert_ne!(changed, good);
    f.resign(changed.as_bytes());
    refused(check(&f), Refusal::Contents, "contents");
}

#[test]
fn only_a_pem_p256_public_key_is_a_trusted_key() {
    let tmp = TempDir::new().unwrap();
    let signer = TestSigner::new();
    let good = tmp.path().join("good.pem");
    signer.write_public_pem(&good);
    let pem = std::fs::read_to_string(&good).unwrap();
    assert!(pem.starts_with("-----BEGIN PUBLIC KEY-----\n"));
    assert_eq!(
        TrustedKey::read(&good).unwrap().fingerprint(),
        signer.fingerprint()
    );

    let cases: &[(&str, Vec<u8>)] = &[
        // Public keys of another curve, both fixed test values.
        (
            "ed25519.pem",
            b"-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEAGb9ECWmEzf6FQbrBZ9w7lshQhqowtrbLDFw4rXAxZuE=\n-----END PUBLIC KEY-----\n".to_vec(),
        ),
        // The secp256k1 generator point.
        (
            "secp256k1.pem",
            b"-----BEGIN PUBLIC KEY-----\nMFYwEAYHKoZIzj0CAQYFK4EEAAoDQgAEeb5mfvncu6xVoGKVzocLBwKb/NstzijZ\nWfKBWxb4F5hIOtp3JqPEZV2k+/wOEQio/Re0SKaFVBmcR9CP+xDUuA==\n-----END PUBLIC KEY-----\n".to_vec(),
        ),
        ("sec1.hex", signer.public_key().to_vec()),
        ("body.pem", pem.lines().nth(1).unwrap().as_bytes().to_vec()),
        (
            "label.pem",
            pem.replace("PUBLIC KEY", "CERTIFICATE").into_bytes(),
        ),
        ("long.pem", [pem.as_bytes(), &[b'\n'; 8192]].concat()),
        ("empty.pem", Vec::new()),
    ];
    for (name, bytes) in cases {
        let path = tmp.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        let got = TrustedKey::read(&path).expect_err(name);
        assert_eq!(got.to_string(), format!("trusted key {}", path.display()));
        assert_eq!(got, Refusal::TrustedKey(path));
    }
    let pipe = tmp.path().join("pipe.pem");
    mkfifo(&pipe);
    for path in [pipe, tmp.path().join("missing.pem"), tmp.path().into()] {
        assert_eq!(
            TrustedKey::read(&path).unwrap_err(),
            Refusal::TrustedKey(path)
        );
    }
}
