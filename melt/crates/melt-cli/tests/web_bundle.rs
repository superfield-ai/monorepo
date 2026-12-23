//! `melt web-bundle verify`: exit codes and refusal lines, over bundles the test signs in memory. And the one `sign`
//! refusal that needs no CCSD. `tests/web_bundle_ccsd.rs` signs through a real CCSD.

#[path = "../../melt-web-bundle/tests/support/mod.rs"]
mod support;

use std::os::unix::fs::symlink;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use support::*;

fn melt(args: &[&str]) -> Output {
    Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
        .arg("web-bundle")
        .args(args)
        .env_clear()
        .output()
        .unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).unwrap()
}

/// A signed fixture and the path of its public key file.
fn fixture() -> (Fixture, String) {
    let f = Fixture::new();
    let key = f.tmp.path().join("release.pem");
    f.signer.write_public_pem(&key);
    let key = key.to_str().unwrap().to_string();
    (f, key)
}

fn verify(f: &Fixture, key: &str, env: &str, name: &str, extra: &[&str]) -> Output {
    let bundle = f.bundle.to_str().unwrap();
    let mut args = vec![
        "verify",
        "--bundle",
        bundle,
        "--trusted-key",
        key,
        "--env",
        env,
        "--name",
        name,
    ];
    args.extend_from_slice(extra);
    melt(&args)
}

#[track_caller]
fn assert_refused(out: Output, name: &str) {
    assert_eq!(text(&out.stderr), format!("refused: {name}\n"));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(out.status.code(), Some(1), "{name}");
}

#[test]
fn a_good_bundle_exits_0_and_names_the_release() {
    let (f, key) = fixture();
    let want = format!(
        "version: 7\nbuild id: 2026.11.23-1\nkey: {}\n",
        f.signer.fingerprint()
    );
    let other = TestSigner::new();
    let other_key = f.tmp.path().join("old.pem");
    other.write_public_pem(&other_key);
    let other_key = other_key.to_str().unwrap();
    for out in [
        verify(&f, &key, "dev", "web", &[]),
        verify(&f, &key, "dev", "web", &["--served-version", "6"]),
        // Two trusted keys, by a repeated flag and by two values.
        verify(&f, other_key, "dev", "web", &["--trusted-key", &key]),
        melt(&[
            "verify",
            "--trusted-key",
            other_key,
            &key,
            "--bundle",
            f.bundle.to_str().unwrap(),
            "--env",
            "dev",
            "--name",
            "web",
        ]),
    ] {
        assert_eq!(text(&out.stderr), "");
        assert_eq!(text(&out.stdout), want);
        assert_eq!(out.status.code(), Some(0));
    }
}

#[test]
fn each_refusal_exits_1_with_its_name() {
    let (f, key) = fixture();
    let print = f.signer.fingerprint();
    assert_refused(verify(&f, &key, "prod", "web", &[]), "environment");
    assert_refused(verify(&f, &key, "dev", "admin", &[]), "name");
    for served in ["7", "8"] {
        assert_refused(
            verify(&f, &key, "dev", "web", &["--served-version", served]),
            "version",
        );
    }

    let other = f.tmp.path().join("other.pem");
    TestSigner::new().write_public_pem(&other);
    assert_refused(
        verify(&f, other.to_str().unwrap(), "dev", "web", &[]),
        &format!("untrusted key {print}"),
    );

    type Change = fn(&Fixture);
    let cases: &[(Change, &str)] = &[
        (
            |f| {
                let path = f.bundle.join("manifest.sig");
                let line = std::fs::read_to_string(&path).unwrap();
                std::fs::write(path, format!("{line}{line}")).unwrap();
            },
            "signature malformed",
        ),
        (
            |f| {
                f.resign(&[&f.signed.manifest_bytes[..], b"\n"].concat());
            },
            "manifest",
        ),
        (
            |f| std::fs::remove_file(f.bundle.join("app.js")).unwrap(),
            "files",
        ),
        (
            |f| std::fs::write(f.bundle.join("extra"), b"x").unwrap(),
            "files",
        ),
        (
            |f| symlink("app.js", f.bundle.join("alias.js")).unwrap(),
            "files",
        ),
        (
            |f| std::fs::create_dir(f.bundle.join("assets")).unwrap(),
            "files",
        ),
        (
            |f| std::fs::write(f.bundle.join("app.js"), b"alert(1)").unwrap(),
            "contents",
        ),
    ];
    for (change, name) in cases {
        let (f, key) = fixture();
        change(&f);
        assert_refused(verify(&f, &key, "dev", "web", &[]), name);
    }

    let (f, key) = fixture();
    let path = f.bundle.join("manifest.json");
    let mut manifest = std::fs::read(&path).unwrap();
    manifest[20] ^= 1;
    std::fs::write(path, manifest).unwrap();
    assert_refused(
        verify(&f, &key, "dev", "web", &[]),
        &format!("signature does not verify (key {})", f.signer.fingerprint()),
    );
}

#[test]
fn a_trusted_key_file_that_is_not_a_pem_p256_public_key_is_refused_by_path() {
    let (f, key) = fixture();
    let bad = f.tmp.path().join("bad.pem");
    std::fs::write(&bad, f.signer.public_key()).unwrap();
    let missing = f.tmp.path().join("missing.pem");
    for path in [&bad, &missing, &f.bundle.join("manifest.json")] {
        let name = format!("trusted key {}", path.display());
        let path = path.to_str().unwrap();
        assert_refused(verify(&f, path, "dev", "web", &[]), &name);
        // One bad file refuses the run even beside a good one.
        assert_refused(
            verify(&f, &key, "dev", "web", &["--trusted-key", path]),
            &name,
        );
    }
}

#[test]
fn no_flag_takes_a_private_key_and_a_wrong_command_line_exits_2() {
    let (f, key) = fixture();
    for flag in [
        "--key",
        "--private-key",
        "--signing-key",
        "--key-file",
        "--private-key-file",
    ] {
        let out = verify(&f, &key, "dev", "web", &[flag, &key]);
        assert_eq!(out.status.code(), Some(2), "{flag}");
        assert!(
            text(&out.stderr).starts_with(&format!("error: unknown argument {flag:?}\n")),
            "{flag}: {}",
            text(&out.stderr)
        );
    }
    let usage = "melt web-bundle verify --bundle <dir> --trusted-key <file>... --env <name> --name <name> [--served-version <n>]";
    let bundle: &Path = &f.bundle;
    let bundle = bundle.to_str().unwrap();
    let wrong: &[&[&str]] = &[
        &[],
        &["sign"],
        &["verify"],
        &[
            "verify", "--bundle", bundle, "--env", "dev", "--name", "web",
        ],
        &[
            "verify",
            "--trusted-key",
            &key,
            "--env",
            "dev",
            "--name",
            "web",
        ],
        &[
            "verify",
            "--bundle",
            bundle,
            "--trusted-key",
            &key,
            "--name",
            "web",
        ],
        &[
            "verify",
            "--bundle",
            bundle,
            "--trusted-key",
            &key,
            "--env",
            "dev",
        ],
        &["verify", "--trusted-key", "--env", "dev"],
        &["verify", "--bundle", bundle, "--bundle", bundle],
        &["verify", "--served-version", "-1", "--bundle", bundle],
        &[
            "verify",
            "--bundle",
            bundle,
            "--trusted-key",
            &key,
            "--env",
            "dev",
            "--name",
            "web",
            "--served-version",
            "x",
        ],
        &["verify", "--env"],
    ];
    for args in wrong {
        let out = melt(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert_eq!(text(&out.stdout), "", "{args:?}");
        assert!(text(&out.stderr).starts_with("error: "), "{args:?}");
    }
    assert!(text(&melt(&[]).stderr).contains(usage));
}

/// `sign` refuses a file with no content type before it contacts CCSD. A listener stands where CCSD's socket would
/// be: it must see no connection. The control run shows that it sees one when the dist is accepted.
#[test]
fn sign_names_a_file_with_no_content_type() {
    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    write_dist(
        &dist,
        &[("index.html", b"<!doctype html>\n"), ("notes.txt", b"n\n")],
    );
    let out = tmp.path().join("bundle");
    let socket = tmp.path().join("ccsd.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let sign = || {
        Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
            .args(["web-bundle", "sign", "--dist"])
            .arg(&dist)
            .arg("--out")
            .arg(&out)
            .args(["--env", "dev", "--name", "web", "--version", "7"])
            .args(["--build-id", "2026.11.25-1"])
            .args(["--git-sha", "99b001a30f22c30cd43b1746b58088cadc7f73cb"])
            .arg("--ccsd-socket")
            .arg(&socket)
            .args(["--key", "web"])
            .env_clear()
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };

    let refused = sign().wait_with_output().unwrap();
    assert_eq!(
        text(&refused.stderr),
        "refused: dist entry \"notes.txt\" has no known content type\n"
    );
    assert_eq!(text(&refused.stdout), "");
    assert_eq!(refused.status.code(), Some(1));
    assert!(!out.exists());
    assert_eq!(
        listener.accept().map(|_| ()).map_err(|e| e.kind()),
        Err(std::io::ErrorKind::WouldBlock),
        "melt contacted CCSD"
    );

    // Control: without the file, the same command connects. The listener hangs up, so nothing is signed.
    std::fs::remove_file(dist.join("notes.txt")).unwrap();
    let mut child = sign();
    let started = Instant::now();
    while listener.accept().is_err() {
        assert!(child.try_wait().unwrap().is_none(), "melt exited early");
        assert!(started.elapsed() < Duration::from_secs(30), "no connection");
        std::thread::sleep(Duration::from_millis(5));
    }
    let hung_up = child.wait_with_output().unwrap();
    assert!(text(&hung_up.stderr).starts_with("ccsd "));
    assert_eq!(hung_up.status.code(), Some(1));
    assert!(!out.exists());
}
