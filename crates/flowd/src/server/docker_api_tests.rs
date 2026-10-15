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
        eprintln!("skipping: no docker, or no alpine:3 / {JOB_IMAGE}, on this host");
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
    let roots = ServerRoots {
        run_root: base.join("r"),
        cache_root: base.join("c"),
        log_root: base.join("l"),
        default_proxy: None,
        egress: None,
        profile: Default::default(),
    };
    let grants = NodeGrants {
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
    (Fixture { base, run_id }, roots, grants, request)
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
    let me = unsafe { libc::getuid() };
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
    let me = unsafe { libc::getuid() };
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
