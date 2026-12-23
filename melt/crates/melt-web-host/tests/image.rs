//! The packing recipe: a static `melt-web-host`, packed by `melt image build --binary --assets` with the bundle as
//! the assets, serves from the unpacked layout. Never skips.

#[path = "../../melt-web-bundle/tests/support/mod.rs"]
mod support;

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use melt_web_bundle::sign;
use support::*;

/// Cargo's target directory, from the path of the binary this package built.
fn target_dir() -> PathBuf {
    Path::new(&*std::env::var("CARGO_BIN_EXE_melt-web-host").unwrap().leak())
        .ancestors()
        .nth(2)
        .unwrap()
        .to_path_buf()
}

fn cargo(args: &[&str]) {
    let status = Command::new(env!("CARGO"))
        .args(args)
        .arg("--target-dir")
        .arg(target_dir())
        .current_dir(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        // A flag from either variable would replace the static-link flag below.
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .status()
        .unwrap();
    assert!(status.success(), "cargo {args:?} failed");
}

/// The static host. `--target` keeps the flag off build scripts and procedural macros.
fn static_host() -> PathBuf {
    let triple = format!("{}-unknown-linux-gnu", std::env::consts::ARCH);
    let flags = format!("target.{triple}.rustflags=['-C', 'target-feature=+crt-static']");
    cargo(&[
        "build",
        "--quiet",
        "--locked",
        "-p",
        "melt-web-host",
        "--bin",
        "melt-web-host",
        "--target",
        &triple,
        "--config",
        &flags,
    ]);
    target_dir().join(triple).join("debug/melt-web-host")
}

fn melt() -> PathBuf {
    cargo(&[
        "build", "--quiet", "--locked", "-p", "melt-cli", "--bin", "melt",
    ]);
    target_dir().join("debug/melt")
}

fn read_json(path: PathBuf) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

#[test]
fn the_static_host_serves_from_the_layout_melt_image_build_writes() {
    let tmp = TempDir::new().unwrap();
    let assets = tmp.path().join("web");
    let dist = tmp.path().join("dist");
    write_dist(
        &dist,
        &[
            ("index.html", b"<!doctype html><title>packed</title>"),
            ("csp.json", b"{\"script-src\": []}"),
        ],
    );
    let mut signer = TestSigner::new();
    sign(
        &dist,
        &assets.join("current"),
        &golden_options(),
        &mut signer,
    )
    .unwrap();
    let key = tmp.path().join("trusted.pem");
    signer.write_public_pem(&key);

    let layout = tmp.path().join("layout");
    let packed = Command::new(melt())
        .args(["image", "build", "--binary"])
        .arg(static_host())
        .arg("--assets")
        .arg(&assets)
        .arg("--out")
        .arg(&layout)
        .output()
        .unwrap();
    assert!(
        packed.status.success(),
        "{}",
        String::from_utf8_lossy(&packed.stderr)
    );

    // Unpack the one layer of the layout.
    let blob = |digest: &serde_json::Value| {
        let hex = digest.as_str().unwrap().strip_prefix("sha256:").unwrap();
        layout.join("blobs/sha256").join(hex)
    };
    let index = read_json(layout.join("index.json"));
    let manifest = read_json(blob(&index["manifests"][0]["digest"]));
    let root = tmp.path().join("root");
    std::fs::create_dir_all(&root).unwrap();
    let tar = Command::new("tar")
        .arg("-xzf")
        .arg(blob(&manifest["layers"][0]["digest"]))
        .arg("-C")
        .arg(&root)
        .status()
        .unwrap();
    assert!(tar.success());
    assert!(root.join("app/melt-web-host").is_file());
    assert!(root.join("app/web/current/manifest.json").is_file());

    let mut child = Command::new(root.join("app/melt-web-host"))
        .args(["--listen", "127.0.0.1:0", "--bundle"])
        .arg(root.join("app/web/current"))
        .arg("--trusted-key")
        .arg(&key)
        .args(["--env", "dev", "--name", "web"])
        .args(["--api-upstream", "http://127.0.0.1:1"])
        // The image has no environment to lean on.
        .env_clear()
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let served = line.trim_end().rsplit_once("listen=").map(|(_, address)| {
        let mut stream = TcpStream::connect(address).unwrap();
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: web.test\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        answer
    });
    child.kill().unwrap();
    child.wait().unwrap();
    let served = served.unwrap_or_else(|| panic!("the packed host did not start: {line:?}"));
    assert!(served.starts_with("HTTP/1.1 200"), "{served}");
    assert!(
        served.ends_with("<!doctype html><title>packed</title>"),
        "{served}"
    );
}
