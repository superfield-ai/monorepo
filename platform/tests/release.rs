//! The signed `sf` release, end to end: a throwaway git repository tagged `platform/v0.0.1`, the real
//! release tool with an openssl-made key, the real Platform serving the release, and a clean directory
//! that checks it with the `openssl` binary only.
//!
//! The release tool builds `sf` itself from a clean clone of the tag. The throwaway repository holds a
//! small package whose `sf` says it was built from the tagged commit, so each release builds in a second.
//! The onboarding acceptance test releases the real `sf` the same way.

mod common;

use common::release::{
    git, openssl_key, openssl_sha256, openssl_verifies, release_command, release_tool, run,
    LEAK_VAR, SMALL_SF_SAYS,
};

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let d = std::env::temp_dir().join(format!(
            "platform-release-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }

    fn join(&self, p: &str) -> PathBuf {
        self.0.join(p)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A P-256 key made by openssl, owner-only.
fn key(dir: &Dir, name: &str) -> PathBuf {
    openssl_key(&dir.join(name))
}

fn release(repo: &Path, version: &str, key: &Path, out: &Path) -> Output {
    release_tool(repo, version, key, out)
}

/// A throwaway repository with one commit tagged `platform/v0.0.1`.
fn tagged_repo() -> Dir {
    tagged_repo_at().0
}

/// The same, with the tagged commit.
fn tagged_repo_at() -> (Dir, String) {
    let repo = Dir::new("repo");
    let head = common::release::tagged_repo(&repo.0, "platform/v0.0.1");
    (repo, head)
}

fn first_line(cmd: &mut Command) -> String {
    let out = run(cmd);
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .unwrap()
        .to_string()
}

fn refused(o: &Output, want: &str) {
    assert!(!o.status.success(), "release succeeded");
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains(want), "missing {want:?} in: {err}");
}

struct Api {
    child: Child,
    port: u16,
    _dir: Dir,
}

impl Drop for Api {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The server binds a port the kernel picks, and defaults its public origin to that address.
fn platform(release_dir: Option<&Path>, data: &Path) -> Command {
    let mut cmd = Command::new(
        &*std::env::var("CARGO_BIN_EXE_superfield-platform")
            .unwrap()
            .leak(),
    );
    cmd.env("PLATFORM_TOKEN", TOKEN)
        .env("PLATFORM_BIND", "127.0.0.1:0")
        .env("PLATFORM_DATA_DIR", data)
        .env_remove("PLATFORM_PUBLIC_ORIGIN")
        .env_remove("PLATFORM_CLI_RELEASE_DIR")
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if let Some(d) = release_dir {
        cmd.env("PLATFORM_CLI_RELEASE_DIR", d);
    }
    cmd
}

fn start_api(release_dir: Option<&Path>) -> Api {
    let dir = Dir::new("api");
    // Nobody reads stderr while the server runs, so it must not fill a pipe.
    let (child, port) = common::spawn_ready(platform(release_dir, &dir.0).stderr(Stdio::null()));
    Api {
        child,
        port,
        _dir: dir,
    }
}

fn get(port: u16, path: &str) -> (u16, Vec<u8>) {
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(30))
        .build();
    let res = match agent
        .get(&format!("http://127.0.0.1:{port}{path}"))
        .set("Accept", "application/json")
        .call()
    {
        Ok(r) => r,
        Err(ureq::Error::Status(_, r)) => r,
        Err(e) => panic!("{e}"),
    };
    let status = res.status();
    let mut body = Vec::new();
    std::io::Read::read_to_end(&mut res.into_reader(), &mut body).unwrap();
    (status, body)
}

fn post_json(port: u16, path: &str, body: &serde_json::Value) -> serde_json::Value {
    let res = ureq::post(&format!("http://127.0.0.1:{port}{path}"))
        .set("Accept", "application/json")
        .send_string(&body.to_string())
        .unwrap();
    serde_json::from_str(&res.into_string().unwrap()).unwrap()
}

fn flip_byte(file: &Path, at: usize) {
    let mut bytes = std::fs::read(file).unwrap();
    bytes[at] ^= 0x01;
    std::fs::write(file, bytes).unwrap();
}

#[test]
fn a_tagged_release_is_served_and_verifies_with_openssl_alone() {
    let repo = tagged_repo();
    let keys = Dir::new("keys");
    let k = key(&keys, "release.pem");
    let out = Dir::new("out");
    let made = release(&repo.0, "0.0.1", &k, &out.0);
    assert!(
        made.status.success(),
        "{}",
        String::from_utf8_lossy(&made.stderr)
    );

    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(out.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(manifest["version"], "0.0.1");
    assert_eq!(manifest["tag"], "platform/v0.0.1");
    let head = run(Command::new("git")
        .arg("-C")
        .arg(&repo.0)
        .args(["rev-parse", "HEAD"]));
    assert_eq!(
        manifest["commit"],
        String::from_utf8_lossy(&head.stdout).trim()
    );
    assert!(manifest["created_at"].as_u64().unwrap() > 0);
    let artifact = &manifest["artifacts"][0];
    let file = artifact["file"].as_str().unwrap().to_string();
    let target = artifact["target"].as_str().unwrap();
    assert_eq!(file, format!("sf-{target}"));
    assert_eq!(
        artifact["size"].as_u64().unwrap(),
        std::fs::metadata(out.join(&file)).unwrap().len()
    );

    // The private key never lands in the release.
    for entry in std::fs::read_dir(&out.0).unwrap() {
        let bytes = std::fs::read(entry.unwrap().path()).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("PRIVATE KEY"));
    }

    // Platform serves it on open routes, and the pairing document names it.
    let api = start_api(Some(&out.0));
    let clean = Dir::new("clean");
    for (path, name) in [
        ("/v1/cli/releases/stable", "manifest.json"),
        ("/v1/cli/releases/stable.sig", "manifest.sig"),
        ("/v1/cli/releases/key.pem", "key.pem"),
        (&*format!("/v1/cli/releases/0.0.1/{file}"), file.as_str()),
    ] {
        let (status, body) = get(api.port, path);
        assert_eq!(status, 200, "{path}");
        std::fs::write(clean.join(name), body).unwrap();
    }
    assert_eq!(
        std::fs::read(clean.join("manifest.json")).unwrap(),
        std::fs::read(out.join("manifest.json")).unwrap(),
        "the manifest is served byte for byte"
    );
    assert_eq!(get(api.port, "/v1/cli/releases/0.0.2/x").0, 404);
    assert_eq!(get(api.port, "/v1/cli/releases/0.0.1/manifest.json").0, 404);

    // A clean machine with openssl only: the signature and the digest verify.
    assert!(openssl_verifies(&clean.0));
    let digest = artifact["sha256"].as_str().unwrap();
    assert_eq!(openssl_sha256(&clean.join(&file)), digest);
    // And what verified is the CLI.
    std::fs::set_permissions(clean.join(&file), std::fs::Permissions::from_mode(0o755)).unwrap();
    let help = run(Command::new(clean.join(&file)).arg("help"));
    assert!(String::from_utf8_lossy(&help.stdout).contains(SMALL_SF_SAYS));

    // A tampered artifact fails the digest. A tampered manifest fails the signature.
    flip_byte(&clean.join(&file), 1000);
    assert_ne!(openssl_sha256(&clean.join(&file)), digest);
    let pristine = std::fs::read(clean.join("manifest.json")).unwrap();
    flip_byte(&clean.join("manifest.json"), 20);
    assert!(!openssl_verifies(&clean.0));
    std::fs::write(clean.join("manifest.json"), &pristine).unwrap();
    assert!(openssl_verifies(&clean.0));
    // Another key's public half does not verify it either.
    let other = key(&keys, "other.pem");
    run(Command::new("openssl")
        .args(["pkey", "-pubout", "-in"])
        .arg(&other)
        .arg("-out")
        .arg(clean.join("key.pem")));
    assert!(!openssl_verifies(&clean.0));

    // The per-pairing document names the manifest, the signature, the key, and the digest.
    let raw = run(Command::new("openssl")
        .args(["pkey", "-pubout", "-in"])
        .arg(&k));
    let public_pem = String::from_utf8_lossy(&raw.stdout).into_owned();
    let browser = melt_auth::token::generate_signing_key().unwrap();
    let point = browser
        .verifying_key()
        .to_sec1_point(false)
        .as_bytes()
        .to_vec();
    let pairing = post_json(
        api.port,
        "/v1/pairings",
        &serde_json::json!({ "public_key": base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, &point) }),
    );
    let address = pairing["address"].as_str().unwrap();
    let (status, doc) = get(api.port, &format!("/{address}"));
    assert_eq!(status, 200);
    let doc: serde_json::Value = serde_json::from_slice(&doc).unwrap();
    let origin = format!("http://127.0.0.1:{}", api.port);
    let cli = &doc["cli"];
    assert_eq!(cli["available"], true);
    assert_eq!(cli["version"], "0.0.1");
    assert_eq!(
        cli["manifest_url"],
        format!("{origin}/v1/cli/releases/stable")
    );
    assert_eq!(
        cli["signature_url"],
        format!("{origin}/v1/cli/releases/stable.sig")
    );
    assert_eq!(cli["signing_key"], public_pem.as_str());
    assert_eq!(cli["artifacts"][0]["sha256"], digest);
    assert_eq!(
        cli["artifacts"][0]["url"],
        format!("{origin}/v1/cli/releases/0.0.1/{file}")
    );
}

#[test]
fn without_a_release_the_routes_answer_404_and_the_document_says_so() {
    let api = start_api(None);
    for path in [
        "/v1/cli/releases/stable",
        "/v1/cli/releases/stable.sig",
        "/v1/cli/releases/key.pem",
        "/v1/cli/releases/0.0.1/sf-x",
    ] {
        assert_eq!(get(api.port, path).0, 404, "{path}");
    }
    // The origin document carries paths only, never a deployment's values.
    let (_, doc) = get(api.port, "/.well-known/superfield-agent.json");
    let doc: serde_json::Value = serde_json::from_slice(&doc).unwrap();
    assert_eq!(
        doc["cli"]["release_manifest_path"],
        "/v1/cli/releases/stable"
    );
    assert!(doc["cli"].get("manifest_url").is_none());
    assert!(doc["cli"].get("signing_key").is_none());
}

#[test]
fn the_release_tool_refuses_untagged_wrong_dirty_and_open_keys() {
    let keys = Dir::new("keys");
    let k = key(&keys, "release.pem");

    // A key file group or others can read.
    let repo = tagged_repo();
    std::fs::set_permissions(&k, std::fs::Permissions::from_mode(0o640)).unwrap();
    let out = Dir::new("out");
    refused(&release(&repo.0, "0.0.1", &k, &out.join("r")), "chmod 600");
    std::fs::set_permissions(&k, std::fs::Permissions::from_mode(0o600)).unwrap();

    // A tag for another version.
    refused(
        &release(&repo.0, "0.0.2", &k, &out.join("r")),
        "not platform/v0.0.2",
    );

    // A dirty tree, tracked or untracked.
    std::fs::write(repo.join("sf.rs"), "fn main() {}\n").unwrap();
    refused(&release(&repo.0, "0.0.1", &k, &out.join("r")), "not clean");
    git(&repo.0, &["checkout", "-q", "sf.rs"]);
    std::fs::write(repo.join("stray"), "x").unwrap();
    refused(&release(&repo.0, "0.0.1", &k, &out.join("r")), "not clean");
    std::fs::remove_file(repo.join("stray")).unwrap();

    // HEAD moved past the tag.
    git(&repo.0, &["commit", "-q", "--allow-empty", "-m", "two"]);
    refused(
        &release(&repo.0, "0.0.1", &k, &out.join("r")),
        "not at a release tag",
    );
    assert!(!out.join("r").exists(), "a refused release wrote files");
}

#[test]
fn platform_refuses_to_serve_a_tampered_release() {
    let repo = tagged_repo();
    let keys = Dir::new("keys");
    let k = key(&keys, "release.pem");
    let out = Dir::new("out");
    assert!(release(&repo.0, "0.0.1", &k, &out.0).status.success());
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(out.join("manifest.json")).unwrap()).unwrap();
    let file = manifest["artifacts"][0]["file"].as_str().unwrap();
    flip_byte(&out.join(file), 1000);
    let data = Dir::new("data");
    let o = platform(Some(&out.0), &data.0).output().unwrap();
    assert!(!o.status.success());
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("does not match its manifest digest"),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
}

/// A release builds `sf` from a clean clone of the tagged commit, and the manifest says how.
///
/// The throwaway repository has an ignored local Cargo config. `git status` calls the tree clean. The
/// release goes ahead. A build in the checkout would see that config. The binary would then print it. A
/// build from a clean clone never sees it.
#[test]
fn a_release_builds_sf_from_a_clean_clone_of_the_tag_and_records_how() {
    let (repo, head) = tagged_repo_at();
    let keys = Dir::new("keys");
    let k = key(&keys, "release.pem");
    let out = Dir::new("out");
    let made = release(&repo.0, "0.0.1", &k, &out.0);
    assert!(
        made.status.success(),
        "{}",
        String::from_utf8_lossy(&made.stderr)
    );

    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(out.join("manifest.json")).unwrap()).unwrap();
    let build = &manifest["build"];
    assert_eq!(build["commit"], head.as_str());
    assert_eq!(manifest["commit"], head.as_str());
    assert_eq!(
        build["rustc"],
        first_line(Command::new("rustc").current_dir(&repo.0).arg("-vV")).as_str()
    );
    assert_eq!(
        build["cargo"],
        first_line(Command::new("cargo").current_dir(&repo.0).arg("-V")).as_str()
    );
    assert_eq!(
        build["command"],
        "cargo build --release --locked -p superfield-platform --bin sf --message-format=json"
    );

    // The artifact is the tagged source, and nothing outside the commit reached its build.
    let file = manifest["artifacts"][0]["file"].as_str().unwrap();
    let said = run(&mut Command::new(out.join(file)));
    let said = String::from_utf8_lossy(&said.stdout);
    assert!(said.contains(SMALL_SF_SAYS), "{said}");
    assert!(
        !said.contains("leaked"),
        "the ignored local config ({LEAK_VAR}) reached the release build: {said}"
    );
    // The release built nothing in the operator's checkout.
    assert!(
        !repo.join("target").exists(),
        "the release built in the checkout"
    );
}

/// A binary built elsewhere cannot be signed as a release.
#[test]
fn the_release_tool_refuses_a_handed_artifact() {
    let repo = tagged_repo();
    let keys = Dir::new("keys");
    let k = key(&keys, "release.pem");
    let out = Dir::new("out");
    let o = release_command(&repo.0, "0.0.1", &k, &out.join("r"))
        .arg("--artifact")
        .arg(&*std::env::var("CARGO_BIN_EXE_sf").unwrap().leak())
        .output()
        .unwrap();
    refused(&o, "--artifact is refused");
    assert!(!out.join("r").exists(), "a refused release wrote files");
}
