//! `melt deploy` with `network: bridge`, root tier (docs/design/deploy.md, "Bridge network"; docs/design/runtime.md,
//! "Bridge network"). An `api` service and a `client` that names it as a peer share the runtime root's bridge. The
//! client asks the api for its version every 20 ms and writes one line per request to its volume, which the test
//! reads on the host, because the host has no route into the bridge. A `stranger` on the same bridge names nobody
//! and asks the api's address directly.
//!
//! The test proves three things through `melt deploy` as a real process: the named peer connects and the stranger
//! is refused, a new api digest replaces the old one beside it while the client sees no failed request, and a bad
//! api release rolls back with the old container serving, again with no failed request.
//!
//! It needs root with CAP_SYS_ADMIN and CAP_NET_ADMIN, cgroup v2, overlayfs, and the host's `ip`, `nsenter`, and
//! `nft`. As an ordinary user it fails with that cause, and never skips. Run it as root on a host that opts in:
//!   sudo -E cargo test -p melt-cli --features root-tier --test deploy_bridge
//! The `root-tier` feature builds it, so an ordinary `cargo test -p melt-cli` (the docs and ci profiles, as an
//! ordinary user) does not. ci/not-run-in-ci.tsv lists it, because the CI job never runs as root.
//!
//! Defeat run: change `API_NETWORK` to `host`. The client can no longer resolve or reach the api by name, so the
//! reachability and zero-drop assertions fail.

#[path = "../../melt-runtime/tests/support/mod.rs"]
mod support;

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use melt_runtime::Digest;
use support::*;

/// The api's network. `host` is the defeat run.
const API_NETWORK: &str = "bridge";
const API_PORT: u16 = 8080;
const CLIENT_PORT: u16 = 8081;
const STRANGER_PORT: u16 = 8082;

struct Host {
    _tmpfs: Tmpfs,
    _cgroup: TestCgroup,
    root: PathBuf,
    cgroup: PathBuf,
    layout: PathBuf,
    spec_file: PathBuf,
}

impl Host {
    fn new() -> Host {
        require_root();
        let tmpfs = Tmpfs::new("deploy-bridge");
        let cgroup = TestCgroup::new("deploy-bridge");
        let root = tmpfs.0.join("runtime");
        let layout = tmpfs.0.join("layout");
        fs::create_dir_all(&layout).unwrap();
        Host {
            root,
            cgroup: cgroup.0.clone(),
            spec_file: tmpfs.0.join("deploy.yaml"),
            layout,
            _tmpfs: tmpfs,
            _cgroup: cgroup,
        }
    }

    fn image(&self, version: &str) -> Digest {
        write_image(&self.layout, &hello_image(version)).digest
    }

    /// One bridged hello-service entry. `extra` is more indented YAML lines (four spaces).
    fn entry(&self, name: &str, d: &Digest, port: u16, env: &str, extra: &str) -> String {
        format!(
            "  - name: {name}\n    image: hello@{d}\n    layout: {}\n    read_only_root: false\n    stop_grace_secs: 2\n    env: {{PORT: '{port}'{env}}}\n    health: {{kind: http, port: {port}, path: /healthz, deadline_secs: {}}}\n{extra}",
            self.layout.display(),
            if env.contains("HELLO_HEALTHY") { 3 } else { 30 },
        )
    }

    fn api(&self, d: &Digest, env: &str) -> String {
        self.entry(
            "api",
            d,
            API_PORT,
            env,
            &format!("    network: {API_NETWORK}\n"),
        )
    }

    /// A service that asks `target` in a loop and logs to its volume `out`.
    fn asker(&self, name: &str, d: &Digest, port: u16, target: &str, peers: &str) -> String {
        self.entry(
            name,
            d,
            port,
            &format!(", HELLO_LOOP: '{target}:{API_PORT}', HELLO_LOOP_OUT: /out/loop.log"),
            &format!("    network: bridge\n{peers}    volumes: {{out: /out}}\n"),
        )
    }

    fn deploy(&self, release: &str, services: &str) -> (i32, String) {
        let text = format!(
            "release: {release}\nruntime:\n  root: {}\n  cgroup: {}\nservices:\n{services}",
            self.root.display(),
            self.cgroup.display()
        );
        fs::write(&self.spec_file, text).unwrap();
        self.melt("deploy")
    }

    fn melt(&self, verb: &str) -> (i32, String) {
        let mut cmd = Command::new((&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak()));
        cmd.arg("deploy");
        if verb != "deploy" {
            cmd.arg(verb);
        }
        let out = cmd.arg(&self.spec_file).output().unwrap();
        (
            out.status.code().unwrap_or(-1),
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        )
    }

    /// The lines a service's request loop wrote.
    fn loop_log(&self, name: &str) -> Vec<String> {
        fs::read_to_string(self.root.join("volumes").join(name).join("out/loop.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// Wait until `name`'s loop has written `more` lines past `from` that satisfy `pred`.
    fn wait_lines(&self, name: &str, from: usize, more: usize, pred: impl Fn(&str) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let lines = self.loop_log(name);
            let n = lines.iter().skip(from).filter(|l| pred(l)).count();
            if n >= more {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{name}: {n} of {more} wanted lines after line {from}; the last ones: {:?}",
                lines.iter().rev().take(10).collect::<Vec<_>>()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// The bridge address the api holds, from its lease. The stranger asks it directly.
    fn api_address(&self) -> String {
        for e in fs::read_dir(self.root.join("containers"))
            .unwrap()
            .flatten()
        {
            let Ok(text) = fs::read_to_string(e.path().join("net.json")) else {
                continue;
            };
            let lease: serde_json::Value = serde_json::from_str(&text).unwrap();
            if lease["name"] == "api" && lease["retiring"] != true {
                return lease["address"].as_str().unwrap().to_string();
            }
        }
        panic!("the api holds no bridge address")
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.melt("stop");
    }
}

/// Every failed request in a loop log, with the line number.
fn failures(lines: &[String]) -> Vec<(usize, &String)> {
    lines
        .iter()
        .enumerate()
        .filter(|(_, l)| !l.starts_with("ok "))
        .collect()
}

#[test]
fn a_bridged_api_reaches_only_its_peers_and_is_replaced_and_rolled_back_with_no_failed_request() {
    let h = Host::new();
    let (v1, v2, v3) = (h.image("v1"), h.image("v2"), h.image("v3"));
    let client = h.asker("client", &v1, CLIENT_PORT, "api", "    peers: [api]\n");

    // r1: the api and a client that names it. The client reaches the api by name.
    let (code, out) = h.deploy("r1", &format!("{}{client}", h.api(&v1, "")));
    assert_eq!(code, 0, "{out}");
    h.wait_lines("client", 0, 20, |l| l == "ok v1");
    assert_eq!(
        failures(&h.loop_log("client")),
        Vec::<(usize, &String)>::new(),
        "the named peer must reach the api from its first request"
    );

    // r1b: a stranger that names nobody asks the api's address. Its frames are dropped, so every request fails.
    let stranger = h.asker("stranger", &v1, STRANGER_PORT, &h.api_address(), "");
    let (code, out) = h.deploy("r1b", &format!("{}{client}{stranger}", h.api(&v1, "")));
    assert_eq!(code, 0, "{out}");
    h.wait_lines("stranger", 0, 3, |l| l.starts_with("fail "));
    let reached: Vec<_> = h
        .loop_log("stranger")
        .into_iter()
        .filter(|l| l.starts_with("ok "))
        .collect();
    assert!(
        reached.is_empty(),
        "a container the api does not name must not reach it: {reached:?}"
    );

    // r2: a new api digest starts beside the old one, which serves until the new one is healthy.
    let before = h.loop_log("client").len();
    let (code, out) = h.deploy("r2", &format!("{}{client}{stranger}", h.api(&v2, "")));
    assert_eq!(code, 0, "{out}");
    h.wait_lines("client", before, 20, |l| l == "ok v2");
    let log = h.loop_log("client");
    assert_eq!(
        failures(&log),
        Vec::<(usize, &String)>::new(),
        "the client saw a failed request while the api was replaced"
    );
    assert!(
        log[before..].iter().any(|l| l == "ok v1"),
        "the old api served during the replace"
    );

    // r3: a bad api release never becomes healthy. The old container keeps serving, and the release rolls back.
    let before = h.loop_log("client").len();
    let (code, out) = h.deploy(
        "r3",
        &format!("{}{client}{stranger}", h.api(&v3, ", HELLO_HEALTHY: '0'")),
    );
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("release r2 is back in place"), "{out}");
    h.wait_lines("client", before, 20, |l| l == "ok v2");
    let log = h.loop_log("client");
    assert_eq!(
        failures(&log),
        Vec::<(usize, &String)>::new(),
        "the client saw a failed request while a bad api release rolled back"
    );
    assert!(
        !log.iter().any(|l| l == "ok v3"),
        "the unhealthy api must get no traffic"
    );
    let current: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(h.root.join("deploy/current.json")).unwrap())
            .unwrap();
    assert_eq!(current["release"], "r2", "the recorded release");
}
