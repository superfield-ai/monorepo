//! A `docker_api` step end to end through flowd's own run step
//! (`ci-docker-test-lane` item 4): the job, a `docker:27-cli` container
//! running as this test's uid, finds its proxy socket, `DOCKER_HOST`,
//! `TMPDIR` and `FORGE_DOCKER_API_CHILD`; its children run as 65534; the
//! real docker socket is absent; and everything the run created is gone
//! afterwards, also when the job is killed.

use super::tests::base_request;
use super::*;
use crate::capability::{CapabilityGrant, ContainerCapability};
use std::process::Command;

const JOB_IMAGE: &str = "docker:27-cli";

fn ready() -> bool {
    let has = |image: &str| {
        Command::new("docker")
            .args(["image", "inspect", image])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    };
    let ok = forge_sandbox::docker_available() && has("alpine:3") && has(JOB_IMAGE);
    if !ok {
        forge_test_skip::skipping!("no docker, or no alpine:3 / {JOB_IMAGE}, on this host");
    }
    ok
}

fn alpine_digest() -> String {
    let out = Command::new("docker")
        .args([
            "image",
            "inspect",
            "alpine:3",
            "--format",
            "{{index .RepoDigests 0}}",
        ])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

struct Fixture {
    base: std::path::PathBuf,
    run_id: String,
    /// The uid the request comes from, and the workspace's owner.
    uid: u32,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        crate::docker_api::server::remove_run_objects(
            &crate::docker_api::engine::Engine::from_env(),
            &format!("{}={}", crate::docker_api::LABEL_RUN, self.run_id),
        );
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

/// Short paths under `$HOME/tmp`: the socket path must fit in 108 bytes.
fn fixture(tag: &str) -> (Fixture, ServerRoots, NodeGrants, RunStepRequest) {
    let base = std::path::PathBuf::from(std::env::var("HOME").unwrap())
        .join("tmp")
        .join(format!("fdw-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let workdir = base.join("w");
    std::fs::create_dir_all(&workdir).unwrap();
    // A job never runs as root, so ctl's own CI, which runs as root, hands
    // the workspace to `nobody` and asks as that uid: flowd then serves a
    // job of another uid, the way a separate-uid install does.
    let uid = match unsafe { libc::getuid() } {
        0 => {
            std::os::unix::fs::chown(&workdir, Some(65534), Some(65534)).unwrap();
            65534
        }
        me => me,
    };
    let roots = ServerRoots {
        run_root: base.join("r"),
        cache_root: base.join("c"),
        log_root: base.join("l"),
        default_proxy: None,
        egress: None,
        profile: Default::default(),
    };
    let grants = NodeGrants {
        config_path: Default::default(),
        capability_grants: vec![CapabilityGrant {
            project: "ctl".to_string(),
            capability: ContainerCapability::DockerApi,
            step: String::new(),
            expires_at: None,
        }],
        docker_api: crate::docker_api::DockerApiNodeConfig {
            images: [("alpine:3".to_string(), alpine_digest())].into(),
            egress_projects: vec![],
            binds_root: None,
            egress_relay: None,
        },
        ..Default::default()
    };
    let mut request = base_request(
        "dapi",
        vec!["docker_api".to_string()],
        Some(SandboxConfig {
            image: JOB_IMAGE.to_string(),
            ci_sandbox: vec!["docker".to_string()],
            ..Default::default()
        }),
    );
    let run_id = format!("dapi-{}-{tag}", std::process::id());
    request.run_id = run_id.clone();
    request.project = "ctl".to_string();
    request.workdir = workdir.display().to_string();
    (Fixture { base, run_id, uid }, roots, grants, request)
}

fn objects_of(run_id: &str) -> usize {
    let label = format!("label={}={run_id}", crate::docker_api::LABEL_RUN);
    [
        vec!["ps", "-aq", "--filter", &label],
        vec!["volume", "ls", "-q", "--filter", &label],
        vec!["network", "ls", "-q", "--filter", &label],
    ]
    .iter()
    .map(|a| {
        let o = Command::new("docker").args(a).output().unwrap();
        String::from_utf8_lossy(&o.stdout)
            .split_whitespace()
            .count()
    })
    .sum()
}

#[test]
fn a_docker_api_job_reaches_docker_only_through_its_proxy() {
    if !ready() {
        return;
    }
    let (f, roots, grants, mut request) = fixture("e2e");
    request.commands = vec!["set -e; \
        echo \"host=$DOCKER_HOST tmp=$TMPDIR child=$FORGE_DOCKER_API_CHILD\"; \
        test -S /forge/docker-api.sock && echo sock-ok; \
        test ! -e /var/run/docker.sock && echo no-real-sock; \
        docker run --rm --network none alpine:3 id -u; \
        docker run --rm -v /workspace/.forge-tmp/x:/x alpine:3 true 2>&1 | grep -q binds_root && echo bind-refused; \
        docker ps -aq | wc -l"
        .to_string()];
    let me = f.uid;
    match resolve_run_step(request, &grants, &roots, me) {
        RunStepResponse::Ran {
            exit_code,
            stdout,
            stderr,
            ..
        } => {
            assert_eq!(exit_code, Some(0), "stdout={stdout} stderr={stderr}");
            assert!(
                stdout.contains("host=unix:///forge/docker-api.sock tmp=/workspace/.forge-tmp child=65534:65534"),
                "{stdout}"
            );
            for want in ["sock-ok", "no-real-sock", "bind-refused"] {
                assert!(stdout.contains(want), "{want}: {stdout} {stderr}");
            }
            let lines: Vec<&str> = stdout.lines().collect();
            assert!(lines.contains(&"65534"), "{stdout}");
            assert_eq!(
                lines.last().map(|l| l.trim()),
                Some("0"),
                "the job sees no container: {stdout}"
            );
            assert!(
                stderr.contains("docker proxy: "),
                "the run summary: {stderr}"
            );
        }
        other => panic!("expected Ran, got {other:?}"),
    }
    assert_eq!(objects_of(&f.run_id), 0, "nothing of the run survives");
}

/// The job container is killed from outside (SIGKILL) while its children,
/// a volume and the run network exist; flowd's teardown still removes them.
#[test]
fn a_killed_docker_api_job_leaves_nothing_behind() {
    if !ready() {
        return;
    }
    let (f, roots, grants, mut request) = fixture("kill");
    request.commands = vec![format!(
        "docker run -d --network none alpine:3 sleep 300 >/dev/null && \
         docker volume create dk-{} >/dev/null && sleep 120",
        std::process::id()
    )];
    let run_id = f.run_id.clone();
    let killer = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        // Its child container and volume, plus the run network.
        while objects_of(&run_id) < 3 {
            assert!(
                std::time::Instant::now() < deadline,
                "the job never created its objects"
            );
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let label = format!("label={}={run_id}", crate::reconcile::RUN_LABEL_KEY);
        let ids = Command::new("docker")
            .args(["ps", "-q", "--filter", &label])
            .output()
            .unwrap();
        for id in String::from_utf8_lossy(&ids.stdout).split_whitespace() {
            let _ = Command::new("docker").args(["kill", id]).output();
        }
    });
    let me = f.uid;
    let response = resolve_run_step(request, &grants, &roots, me);
    killer.join().unwrap();
    match response {
        RunStepResponse::Ran { exit_code, .. } => assert_eq!(exit_code, Some(137)),
        other => panic!("expected Ran, got {other:?}"),
    }
    assert_eq!(
        objects_of(&f.run_id),
        0,
        "teardown runs however the job exits"
    );
}

/// `ci-node-oci-registry`: a static `forge-oci-serve`, built the way
/// `cargo release-rustc-cache` builds it, in a target directory of its own.
fn static_oci_server() -> std::path::PathBuf {
    static BIN: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    BIN.get_or_init(|| {
        let root = std::path::Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
            .join("../..");
        let target = root.join("target/oci-static-flowd-tests");
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let out = Command::new(cargo)
            .current_dir(&root)
            .args(["build", "--locked", "--offline", "-p", "forge-oci"])
            .args(["--target", "x86_64-unknown-linux-gnu", "--config"])
            .arg("target.x86_64-unknown-linux-gnu.rustflags=['-C', 'target-feature=+crt-static']")
            .arg("--target-dir")
            .arg(&target)
            .env_remove("RUSTC_WRAPPER")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        target.join("x86_64-unknown-linux-gnu/debug/forge-oci-serve")
    })
    .clone()
}

/// A tiny image in a store: an index naming one amd64 manifest, its config
/// and one layer. Returns (index, layer).
fn stock(store: &forge_oci::Store) -> (forge_oci::Digest, forge_oci::Digest) {
    use forge_oci::Digest;
    let put = |bytes: &[u8]| {
        let d = Digest::of(bytes);
        store.put_verified(&d, bytes).unwrap();
        d
    };
    let config = put(b"{\"architecture\":\"amd64\",\"os\":\"linux\"}");
    let layer = put(b"layer bytes for the registry e2e");
    let manifest = put(
        serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": config.as_str(), "size": 1},
            "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar", "digest": layer.as_str(), "size": 1}],
        })
        .to_string()
        .as_bytes(),
    );
    let index = put(
        serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.index.v1+json",
            "manifests": [{"mediaType": "application/vnd.oci.image.manifest.v1+json", "digest": manifest.as_str(), "size": 1, "platform": {"os": "linux", "architecture": "amd64"}}],
        })
        .to_string()
        .as_bytes(),
    );
    (index, layer)
}

/// The run's registry, from a job with no egress: by digest under the pinned
/// path it is served and verifies; by tag, under another path, a write, or
/// any other host, it is not. `tamper` corrupts the stored layer first.
fn registry_run(tag: &str, tamper: bool) -> (Option<i32>, String, String) {
    let (f, roots, mut grants, mut request) = fixture(tag);
    let store = forge_oci::Store::new(&crate::oci_registry::store_root(&roots.cache_root));
    let (index, layer) = stock(&store);
    if tamper {
        std::fs::write(store.path_of(&layer), b"tampered").unwrap();
    }
    grants.oci_registry = Some(crate::oci_registry::OciRegistryNodeConfig {
        images: [(
            "fake:1".to_string(),
            format!("docker.io/library/fake@{index}"),
        )]
        .into(),
        server: Some(static_oci_server()),
        ..Default::default()
    });
    request.commands = vec![format!(
        "u=\"$FORGE_OCI_REGISTRY/v2/library/fake\"; t=\"$TMPDIR\"; \
         echo endpoint=$FORGE_OCI_REGISTRY; \
         wget -qO $t/m \"$u/manifests/{index}\" && sha256sum $t/m | grep -q {ih} && echo index-ok; \
         wget -qO $t/b \"$u/blobs/{layer}\" && sha256sum $t/b | grep -q {lh} && echo layer-ok; \
         wget -qO- \"$u/manifests/1\" >/dev/null 2>&1 || echo tag-refused; \
         wget -qO- \"$FORGE_OCI_REGISTRY/v2/library/other/blobs/{layer}\" >/dev/null 2>&1 || echo name-refused; \
         wget -qO- --post-data=x \"$u/blobs/{layer}\" >/dev/null 2>&1 || echo write-refused; \
         wget -T 3 -qO- http://example.com >/dev/null 2>&1 || echo no-egress; \
         true",
        ih = index.hex(),
        lh = layer.hex(),
    )];
    let me = f.uid;
    let out = match resolve_run_step(request, &grants, &roots, me) {
        RunStepResponse::Ran {
            exit_code,
            stdout,
            stderr,
            ..
        } => (exit_code, stdout, stderr),
        other => panic!("expected Ran, got {other:?}"),
    };
    assert_eq!(
        objects_of(&f.run_id),
        0,
        "the registry container goes with the run"
    );
    out
}

#[test]
fn a_job_with_no_egress_fetches_pinned_content_from_the_run_registry() {
    if !ready() {
        return;
    }
    let (code, stdout, stderr) = registry_run("reg", false);
    assert_eq!(code, Some(0), "stdout={stdout} stderr={stderr}");
    for want in [
        "endpoint=http://forge-registry:5000",
        "index-ok",
        "layer-ok",
        "tag-refused",
        "name-refused",
        "write-refused",
        "no-egress",
    ] {
        assert!(stdout.contains(want), "{want}: {stdout} {stderr}");
    }
}

/// Defeat run: the same job, with the stored layer corrupted, gets no layer.
#[test]
fn a_tampered_layer_never_reaches_the_job() {
    if !ready() {
        return;
    }
    let (_, stdout, stderr) = registry_run("regt", true);
    assert!(stdout.contains("index-ok"), "{stdout} {stderr}");
    assert!(!stdout.contains("layer-ok"), "{stdout} {stderr}");
}

/// An alpine index the host does not hold (`alpine:3.19`), so only the node
/// registry can supply it. The fill stocks it from Docker Hub.
const ABSENT_ALPINE: &str =
    "sha256:6baf43584bcb78f2e5847d1de515f23499913ac9f12bdf834811a3145eb11ca1";

fn absent_alpine_pin() -> String {
    format!("docker.io/library/alpine@{ABSENT_ALPINE}")
}

/// Docker, the job image, and an alpine digest the host does not hold yet.
/// A digest it does hold cannot show the registry supplied it, so that
/// skips, as `ready()` does for a missing image.
fn absent_ready() -> bool {
    let has = |reference: &str| {
        Command::new("docker")
            .args(["image", "inspect", reference])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    };
    let ok = forge_sandbox::docker_available()
        && has(JOB_IMAGE)
        && !has(&format!("alpine@{ABSENT_ALPINE}"));
    if !ok {
        forge_test_skip::record(
            env!("CARGO_CRATE_NAME"),
            &format!("no docker, no {JOB_IMAGE}, or alpine@{ABSENT_ALPINE} is on this host"),
        );
    }
    ok
}

/// Removes the one image the registry pulled into the daemon for a test.
struct Pulled(String);

impl Drop for Pulled {
    fn drop(&mut self) {
        let _ = Command::new("docker").args(["rmi", &self.0]).output();
    }
}

/// `docker-api-images-from-node-registry`: the image is absent from the host,
/// the node registry holds it, and the job's `docker run alpine:3` runs on
/// it with no egress. The daemon pulls it from the host listener only.
#[test]
fn a_docker_api_job_runs_an_image_only_the_node_registry_supplies() {
    if !absent_ready() {
        return;
    }
    let (f, roots, mut grants, mut request) = fixture("supplied");
    let store = forge_oci::Store::new(&crate::oci_registry::store_root(&roots.cache_root));
    let config = crate::oci_registry::OciRegistryNodeConfig {
        images: [("alpine:3".to_string(), absent_alpine_pin())].into(),
        listen: "127.0.0.1:0".into(),
        server: Some(static_oci_server()),
        ..Default::default()
    };
    let (addr, registry) =
        crate::oci_registry::start_host_listener(&config, store.clone()).unwrap();
    let mut lines = vec![];
    crate::oci_registry::fill_all(&config, &store, &registry, |l| lines.push(l));
    assert!(
        lines.iter().all(|l| !l.contains("NOT stocked")),
        "{lines:?}"
    );
    let _pulled = Pulled(format!("{addr}/library/alpine@{ABSENT_ALPINE}"));

    grants.oci_registry = Some(crate::oci_registry::OciRegistryNodeConfig {
        listen: addr.to_string(),
        ..config
    });
    grants.docker_api.images = [("alpine:3".to_string(), absent_alpine_pin())].into();
    request.commands =
        vec!["set -e; docker run --rm --network none alpine:3 echo supplied".to_string()];
    let me = f.uid;
    match resolve_run_step(request, &grants, &roots, me) {
        RunStepResponse::Ran {
            exit_code,
            stdout,
            stderr,
            ..
        } => {
            assert_eq!(exit_code, Some(0), "stdout={stdout} stderr={stderr}");
            assert!(stdout.contains("supplied"), "{stdout} {stderr}");
        }
        other => panic!("expected Ran, got {other:?}"),
    }
    assert_eq!(objects_of(&f.run_id), 0, "nothing of the run survives");
}

/// Defeat run: the same absent image with the node registry off is refused
/// by name before the job starts, and nothing runs.
#[test]
fn an_absent_docker_api_image_nothing_supplies_is_refused_by_name() {
    if !absent_ready() {
        return;
    }
    let (f, roots, mut grants, mut request) = fixture("unsupplied");
    grants.docker_api.images = [("alpine:3".to_string(), absent_alpine_pin())].into();
    request.commands = vec!["echo should-not-run".to_string()];
    let me = f.uid;
    match resolve_run_step(request, &grants, &roots, me) {
        RunStepResponse::Refused { reason, .. } => {
            assert!(reason.contains("docker_api.images alpine:3"), "{reason}");
            assert!(reason.contains("hosts no OCI registry"), "{reason}");
        }
        other => panic!("expected Refused, got {other:?}"),
    }
    assert_eq!(objects_of(&f.run_id), 0, "nothing of the run survives");
}
