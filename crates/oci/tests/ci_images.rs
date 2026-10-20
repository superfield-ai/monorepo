//! `ci-skipped-tests-run-in-ci`: the CI image bakes the images the suite's
//! container tests run (`ci/fetch-images.sh`, verified by digest), and a run
//! gives them to its docker through this crate's own `forge-oci-serve`
//! (`ci/stock-images.sh`). These drive both scripts for real: the fetch from
//! a fixture registry, the stock against the real server, with a stand-in
//! `docker` that pulls the manifest it is asked for over HTTP.

use forge_oci::{Digest, Store};
use std::path::{Path, PathBuf};
use std::process::Command;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn scratch(tag: &str) -> PathBuf {
    let d = PathBuf::from(std::env::var("HOME").unwrap())
        .join("tmp")
        .join(format!("forge-ci-images-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// One image: an index naming an amd64 manifest (held) and an arm64 one
/// (never fetched), the manifest's config and one layer.
struct Image {
    blobs: Vec<(Digest, Vec<u8>, &'static str)>,
    index: Digest,
    layer: Digest,
    arm64: Digest,
}

fn image() -> Image {
    let config = b"{\"architecture\":\"amd64\",\"os\":\"linux\"}".to_vec();
    let layer = b"layer bytes for ci/images.tsv".to_vec();
    let (cd, ld) = (Digest::of(&config), Digest::of(&layer));
    let manifest = serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": cd.as_str(), "size": config.len()},
        "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar", "digest": ld.as_str(), "size": layer.len()}],
    })
    .to_string()
    .into_bytes();
    let md = Digest::of(&manifest);
    let arm64 = Digest::of(b"an arm64 manifest nobody holds");
    let index = serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.index.v1+json",
        "manifests": [
            {"mediaType": "application/vnd.oci.image.manifest.v1+json", "digest": md.as_str(), "size": manifest.len(), "platform": {"os": "linux", "architecture": "amd64"}},
            {"mediaType": "application/vnd.oci.image.manifest.v1+json", "digest": arm64.as_str(), "size": 1, "platform": {"os": "linux", "architecture": "arm64"}},
        ],
    })
    .to_string()
    .into_bytes();
    let id = Digest::of(&index);
    Image {
        blobs: vec![
            (id.clone(), index, "manifests"),
            (md, manifest, "manifests"),
            (cd, config, "blobs"),
            (ld.clone(), layer, "blobs"),
        ],
        index: id,
        layer: ld,
        arm64,
    }
}

const REPO: &str = "library/fake";

fn list(dir: &Path, img: &Image) -> PathBuf {
    let list = dir.join("images.tsv");
    std::fs::write(
        &list,
        format!("# name<TAB>pin\nfake:1\t{REPO}@{}\n", img.index),
    )
    .unwrap();
    list
}

/// A registry laid out as files, served to curl as `file://`.
fn upstream(dir: &Path, img: &Image) -> PathBuf {
    let up = dir.join("upstream");
    for (d, bytes, kind) in &img.blobs {
        let p = up.join("v2").join(REPO).join(kind).join(d.as_str());
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, bytes).unwrap();
    }
    up
}

fn fetch(dir: &Path, list: &Path, up: &Path) -> std::process::Output {
    Command::new(repo_root().join("ci/fetch-images.sh"))
        .arg(list)
        .arg(dir.join("store"))
        .env("FORGE_IMAGE_REGISTRY", format!("file://{}", up.display()))
        .env("FORGE_IMAGE_AUTH", "")
        .output()
        .unwrap()
}

#[test]
fn fetch_images_stocks_each_pin_for_the_platform_verified() {
    let dir = scratch("fetch");
    let img = image();
    let out = fetch(&dir, &list(&dir, &img), &upstream(&dir, &img));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("fetched fake:1"));
    let store = Store::new(&dir.join("store"));
    for (d, _, _) in &img.blobs {
        assert!(
            store.read_verified(d).is_ok(),
            "{d} is stocked and verifies"
        );
    }
    assert!(!store.has(&img.arm64), "another platform is never fetched");
    assert!(forge_oci::fill::stocked(&store, &img.index, "linux/amd64"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Defeat run: an upstream that serves other bytes for a digest stocks
/// nothing of them, and the fetch fails naming the digest.
#[test]
fn fetch_images_refuses_content_that_does_not_match_its_digest() {
    let dir = scratch("tampered");
    let img = image();
    let up = upstream(&dir, &img);
    std::fs::write(
        up.join("v2")
            .join(REPO)
            .join("blobs")
            .join(img.layer.as_str()),
        b"tampered",
    )
    .unwrap();
    let out = fetch(&dir, &list(&dir, &img), &up);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(
        stderr.contains("refused") && stderr.contains(img.layer.as_str()),
        "{stderr}"
    );
    assert!(!Store::new(&dir.join("store")).has(&img.layer));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A `docker` that logs its arguments and, for a pull, fetches the
/// manifest it was asked for from the registry over HTTP.
fn fake_docker(dir: &Path) -> (PathBuf, PathBuf) {
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let log = dir.join("docker.log");
    let docker = bin.join("docker");
    std::fs::write(
        &docker,
        format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\n\
             if [ \"$1\" = pull ]; then\n\
               ref=$3; host=${{ref%%/*}}; rest=${{ref#*/}}\n\
               exec curl -fsS -o /dev/null \"http://$host/v2/${{rest%@*}}/manifests/${{rest##*@}}\"\n\
             fi\n",
            log.display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
    (bin, log)
}

fn stock(dir: &Path, img: &Image) -> (std::process::Output, String, String) {
    let listen = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().to_string()
    };
    let (bin, log) = fake_docker(dir);
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let out = Command::new(repo_root().join("ci/stock-images.sh"))
        .env("PATH", path)
        .env("FORGE_CI_IMAGES", list(dir, img))
        .env("FORGE_CI_IMAGE_STORE", dir.join("store"))
        .env("FORGE_CI_IMAGE_LISTEN", &listen)
        .env("FORGE_OCI_SERVE", env!("CARGO_BIN_EXE_forge-oci-serve"))
        .output()
        .unwrap();
    let log = std::fs::read_to_string(log).unwrap_or_default();
    (out, log, listen)
}

fn stocked_store(dir: &Path, img: &Image) -> Store {
    let store = Store::new(&dir.join("store"));
    for (d, bytes, _) in &img.blobs {
        store.put_verified(d, bytes).unwrap();
    }
    store
}

#[test]
fn stock_images_pulls_each_pin_from_forge_oci_serve_and_tags_its_name() {
    let dir = scratch("stock");
    let img = image();
    stocked_store(&dir, &img);
    let (out, log, listen) = stock(&dir, &img);
    assert!(
        out.status.success(),
        "{} {log}",
        String::from_utf8_lossy(&out.stderr)
    );
    let pulled = format!("{listen}/{REPO}@{}", img.index);
    assert!(log.contains(&format!("pull -q {pulled}")), "{log}");
    assert!(log.contains(&format!("tag {pulled} fake:1")), "{log}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("stocked fake:1"));
    assert!(
        std::net::TcpStream::connect(&listen).is_err(),
        "the server goes with the script"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Defeat run: a store whose index no longer verifies serves nothing, so
/// the pull fails and the stock names the image instead of tagging it.
#[test]
fn stock_images_fails_by_name_when_the_store_does_not_verify() {
    let dir = scratch("stock-tampered");
    let img = image();
    let store = stocked_store(&dir, &img);
    std::fs::write(store.path_of(&img.index), b"tampered").unwrap();
    let (out, log, _) = stock(&dir, &img);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(stderr.contains("could not pull fake:1"), "{stderr}");
    assert!(!log.contains("tag "), "{log}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The images the formerly skipped tests inspect for are each pinned, the
/// CI image bakes them, and the CI command stocks them before the tests.
#[test]
fn ci_bakes_and_stocks_every_image_the_container_tests_need() {
    let root = repo_root();
    let images = std::fs::read_to_string(root.join("ci/images.tsv")).unwrap();
    let pins: Vec<(&str, &str)> = images
        .lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .map(|l| l.split_once('\t').expect("name<TAB>pin"))
        .collect();
    for want in ["alpine:3", "docker:27-cli", "curlimages/curl:8.17.0"] {
        let (_, pin) = pins
            .iter()
            .find(|(n, _)| *n == want)
            .unwrap_or_else(|| panic!("{want} is not in ci/images.tsv"));
        assert!(forge_oci::Pin::parse(pin).is_ok(), "{want}: {pin}");
    }
    let dockerfile = std::fs::read_to_string(root.join("ci/Dockerfile")).unwrap();
    assert!(
        dockerfile.contains("fetch-images.sh"),
        "ci/Dockerfile bakes them"
    );
    let config = std::fs::read_to_string(root.join(".forgectl.yaml")).unwrap();
    let command = config
        .lines()
        .find(|l| l.trim_start().starts_with("command:") && l.contains("--workspace"))
        .expect("ci.command");
    let (stock, test) = (
        command
            .find("ci/stock-images.sh")
            .expect("ci.command stocks"),
        command.find("cargo test --workspace").unwrap(),
    );
    assert!(stock < test, "stocked before the tests run: {command}");
}
