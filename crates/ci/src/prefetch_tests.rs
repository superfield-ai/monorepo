use super::*;
use std::path::PathBuf;

/// A scratch workspace owned by this (non-root) user, with a lockfile.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!(
            "forge-ci-prefetch-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("ws")).unwrap();
        std::fs::write(dir.join("ws").join("Cargo.lock"), "# lock\n").unwrap();
        Scratch(dir)
    }
    fn ws(&self) -> PathBuf {
        self.0.join("ws")
    }
    fn cache_root(&self) -> PathBuf {
        self.0.join("cache")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // The container wrote as this uid, so the tree is ours to remove.
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const ALPINE: &str =
    "alpine@sha256:294b683cb724975bec92580e1e685676bd4b50bda910ddb8c51d4cabeaec77e6";

/// `None` only on a host with no docker, which prints a visible skip line.
/// Otherwise the pinned image is present (pulled by digest, or the test
/// fails), and the uid the job must run as is returned: as root, the
/// fixture is handed to `nobody` (65534), the trunk pattern.
fn prepare(scratch: &Scratch) -> Option<u32> {
    if !forge_sandbox::docker_available() {
        forge_test_skip::skipping!("no docker");
        return None;
    }
    ensure_pinned_image(ALPINE).unwrap_or_else(|why| panic!("{why}"));
    let me = std::process::Command::new("id").arg("-u").output().unwrap();
    let me: u32 = String::from_utf8_lossy(&me.stdout).trim().parse().unwrap();
    if me != 0 {
        return Some(me);
    }
    let chown = std::process::Command::new("chown")
        .args(["-R", "65534:65534"])
        .arg(&scratch.0)
        .status()
        .unwrap();
    assert!(chown.success());
    Some(65534)
}

fn sandbox() -> SandboxConfig {
    SandboxConfig {
        image: ALPINE.to_string(),
        ci_sandbox: vec!["docker".into()],
        ..Default::default()
    }
}

fn deps() -> Vec<CacheMount> {
    vec![CacheMount {
        name: "deps".into(),
        key: "v1".into(),
        paths: vec!["/deps".into()],
        ..Default::default()
    }]
}

fn networked_flowd() -> PathBuf {
    crate::test_flowd::start(vec![forge_flowd::capability::CapabilityGrant {
        project: String::new(),
        capability: forge_flowd::capability::ContainerCapability::Network,
        step: String::new(),
        expires_at: None,
    }])
}

fn job(scratch: &Scratch, socket: &Path, cache: &[CacheMount], command: &str) -> exec::RunOutput {
    exec::RunExecutor.run_full_env_with_grants(
        &exec::ci_command_step(command, &[], cache),
        Some(&scratch.ws()),
        Some(&sandbox()),
        &[],
        socket,
        Some(&scratch.cache_root()),
        &RunLedgerContext::default(),
    )
}

/// The prefetch reaches the network and fills the cache. The job then
/// reads it offline, cannot write it, and cannot reach the network. The
/// fetched set is in the record.
#[test]
fn a_prefetch_fills_the_cache_and_the_job_reads_it_offline_read_only() {
    let scratch = Scratch::new("offline");
    let Some(uid) = prepare(&scratch) else {
        return;
    };
    let socket = networked_flowd();
    let cache = deps();
    let entries = vec![
        PrefetchEntry {
            run: "test -s Cargo.lock # --locked".into(),
            cache: vec!["deps".into()],
            crates: "Cargo.lock".into(),
            ..Default::default()
        },
        PrefetchEntry {
            run: "wget -q -O /deps/config.json --timeout=10 https://index.crates.io/config.json \
                  && printf toolchain > /deps/tc"
                .into(),
            cache: vec!["deps".into()],
            toolchain: "/deps/tc".into(),
            sha256: sha256_hex(b"toolchain"),
            ..Default::default()
        },
    ];
    let ws = scratch.ws();
    let cache_root = scratch.cache_root();
    let sb = sandbox();
    let run = PrefetchRun {
        entries: &entries,
        cache: &cache,
        dir: Some(&ws),
        sandbox: &sb,
        flowd_socket: &socket,
        cache_root: Some(&cache_root),
        project: "",
        sha: "",
        workflow_hash: "",
    };
    let (record, _, (read, write, net)) = run
        .run_then(|job_cache| {
            assert!(job_cache.iter().all(|m| m.read_only));
            (
                job(
                    &scratch,
                    &socket,
                    job_cache,
                    "test -s /deps/config.json && cat /deps/tc",
                ),
                job(&scratch, &socket, job_cache, "touch /deps/new"),
                job(
                    &scratch,
                    &socket,
                    job_cache,
                    "wget -q -O /dev/null --timeout=5 https://index.crates.io/config.json",
                ),
            )
        })
        .unwrap_or_else(|f| panic!("{}\n{}\n{}", f.message, f.stdout, f.stderr));
    assert!(
        read.success,
        "the job must read the cache offline: {}",
        read.stderr
    );
    assert_eq!(read.cost.sandbox.as_ref().map(|t| t.uid), Some(uid));
    assert_eq!(read.stdout.trim(), "toolchain");
    assert!(!write.success, "a cache mount must be read-only in the job");
    assert!(write.stderr.contains("Read-only"), "{}", write.stderr);
    assert!(!net.success, "the job must have no network: {}", net.stdout);
    assert_eq!(
        record.crates,
        vec![FetchedCrates {
            lockfile: "Cargo.lock".into(),
            sha256: sha256_hex(b"# lock\n"),
        }]
    );
    assert_eq!(
        record.toolchains,
        vec![FetchedToolchain {
            path: "/deps/tc".into(),
            sha256: sha256_hex(b"toolchain"),
        }]
    );
}

/// A manifest whose hash is not the pinned digest fails the run, and the
/// job never starts.
#[test]
fn a_wrong_digest_fails_before_the_job_starts() {
    let scratch = Scratch::new("digest");
    let Some(_uid) = prepare(&scratch) else {
        return;
    };
    let socket = networked_flowd();
    let cache = deps();
    let pinned = |body: &[u8]| -> Vec<PrefetchEntry> {
        vec![PrefetchEntry {
            run: "printf manifest > /deps/m.json".into(),
            cache: vec!["deps".into()],
            image: format!("ghcr.io/acme/testpg@sha256:{}", sha256_hex(body)),
            manifest: "/deps/m.json".into(),
            ..Default::default()
        }]
    };
    let ws = scratch.ws();
    let cache_root = scratch.cache_root();
    let sb = sandbox();
    let tampered = pinned(b"tampered");
    let run = PrefetchRun {
        entries: &tampered,
        cache: &cache,
        dir: Some(&ws),
        sandbox: &sb,
        flowd_socket: &socket,
        cache_root: Some(&cache_root),
        project: "",
        sha: "",
        workflow_hash: "",
    };
    let mut started = false;
    let failure = run.run_then(|_| started = true).unwrap_err();
    assert!(!started, "the job must not start");
    assert!(
        failure.message.contains("cannot verify image")
            && failure.message.contains("the job did not start"),
        "{}",
        failure.message
    );
    let honest = pinned(b"manifest");
    let run = PrefetchRun {
        entries: &honest,
        ..run
    };
    let (record, _, ()) = run
        .run_then(|_| ())
        .unwrap_or_else(|f| panic!("{}", f.message));
    assert_eq!(
        record.images,
        vec![FetchedImage {
            reference: honest[0].image.clone(),
            digest: format!("sha256:{}", sha256_hex(b"manifest")),
        }]
    );
}

/// The prefetch writes only into its caches: the workspace is read-only.
#[test]
fn a_prefetch_cannot_write_the_workspace() {
    let scratch = Scratch::new("ws-ro");
    let Some(_uid) = prepare(&scratch) else {
        return;
    };
    let socket = networked_flowd();
    let cache = deps();
    let entries = vec![PrefetchEntry {
        run: "touch ./inside".into(),
        cache: vec!["deps".into()],
        toolchain: "/deps/tc".into(),
        sha256: sha256_hex(b""),
        ..Default::default()
    }];
    let ws = scratch.ws();
    let cache_root = scratch.cache_root();
    let sb = sandbox();
    let run = PrefetchRun {
        entries: &entries,
        cache: &cache,
        dir: Some(&ws),
        sandbox: &sb,
        flowd_socket: &socket,
        cache_root: Some(&cache_root),
        project: "",
        sha: "",
        workflow_hash: "",
    };
    let failure = run.run().unwrap_err();
    assert!(
        failure.message.contains("prefetch failed"),
        "{}",
        failure.message
    );
    assert!(!ws.join("inside").exists());
}

#[test]
fn job_cache_marks_only_prefetched_caches_read_only() {
    let mut cache = deps();
    cache.push(CacheMount {
        name: "target".into(),
        key: "v1".into(),
        paths: vec!["/workspace/target".into()],
        ..Default::default()
    });
    let entries = vec![PrefetchEntry {
        run: "x".into(),
        cache: vec!["deps".into()],
        ..Default::default()
    }];
    let job = job_cache(&entries, &cache);
    assert!(job[0].read_only);
    assert!(!job[1].read_only);
}

/// An image with no `sha256sum` is refused by name at verify time.
#[test]
fn an_image_without_sha256sum_is_refused_by_name() {
    let scratch = Scratch::new("no-sha");
    let Some(_uid) = prepare(&scratch) else {
        return;
    };
    let socket = networked_flowd();
    let cache = deps();
    let entries = vec![PrefetchEntry {
        run: "printf x > /deps/tc".into(),
        cache: vec!["deps".into()],
        toolchain: "/deps/tc".into(),
        sha256: sha256_hex(b"x"),
        ..Default::default()
    }];
    let ws = scratch.ws();
    let cache_root = scratch.cache_root();
    // busybox `sh` is in /bin, its `sha256sum` in /usr/bin.
    let sb = SandboxConfig {
        docker_args: vec!["-e".into(), "PATH=/bin".into()],
        ..sandbox()
    };
    let run = PrefetchRun {
        entries: &entries,
        cache: &cache,
        dir: Some(&ws),
        sandbox: &sb,
        flowd_socket: &socket,
        cache_root: Some(&cache_root),
        project: "",
        sha: "",
        workflow_hash: "",
    };
    let failure = run.run().unwrap_err();
    assert!(
        failure.message.contains("has no sha256sum"),
        "{}",
        failure.message
    );
}

#[test]
fn an_image_is_only_ever_pulled_by_digest() {
    let err = ensure_pinned_image("alpine:3").unwrap_err();
    assert!(err.contains("not pinned by digest"), "{err}");
}
