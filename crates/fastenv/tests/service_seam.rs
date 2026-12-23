// service_seam.rs — fork, exec, diff, and du through the service seam, against
// a real `fastenv serve` process and a real data root.
//
// Canonical docs:
//   - crates/fastenv/docs/service-seam.md
//   - ci/not-run-in-ci.tsv (the grant-host tests here, with the reason)
//
// The client below is plain JSON over the unix socket and links nothing from
// the service module: it is what Melt or Platform does.
//
// fork, diff, du, and every refusal run anywhere. A task that runs needs the
// fastenv host grant, so those tests run only when FASTENV_HOST_GRANT=1 and
// otherwise print that they were not run. Without the grant, exec through the
// seam is tested to refuse by name.

#[path = "support/fastenv_bin.rs"]
mod fastenv_bin;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const REASON: &str = "needs named prerequisites: fastenv-ns at the grant path with its \
                      AppArmor userns profile; owned by the protected profile, set FASTENV_HOST_GRANT=1 on a grant host";

fn grant_host(test: &str) -> bool {
    if std::env::var("FASTENV_HOST_GRANT").as_deref() != Ok("1") {
        fastenv::conformance::record_skip(env!("CARGO_CRATE_NAME"), &format!("{test}: {REASON}"));
        return false;
    }
    let probe = fastenv::grant::probe();
    assert!(
        probe.is_ok(),
        "FASTENV_HOST_GRANT=1, yet the probe refuses: {}",
        probe.unwrap_err()
    );
    true
}

struct Host {
    _dir: tempfile::TempDir,
    root: PathBuf,
    server: Child,
    stream: BufReader<UnixStream>,
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
    }
}

fn fastenv(root: &Path) -> Command {
    let mut c = Command::new(fastenv_bin::path());
    c.arg("--root").arg(root);
    c
}

impl Host {
    /// A data root with one base in the store, listed for the `claude` CLI,
    /// and a server on a socket in the root.
    fn start() -> Host {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("data");
        std::fs::create_dir(&root).unwrap();

        // The image: a static busybox, and the mount points a job needs.
        let src = dir.path().join("image");
        std::fs::create_dir_all(src.join("bin")).unwrap();
        for d in ["proc", "dev", "tmp", "workspace"] {
            std::fs::create_dir(src.join(d)).unwrap();
        }
        std::fs::write(src.join("base.txt"), "from-image").unwrap();
        if Path::new("/usr/bin/busybox").exists() {
            std::fs::copy("/usr/bin/busybox", src.join("bin/busybox")).expect("a static busybox");
        } else if Path::new("/bin/busybox").exists() {
            std::fs::copy("/bin/busybox", src.join("bin/busybox")).expect("a static busybox");
        } else if let Ok(sh) = std::fs::read("/bin/sh") {
            std::fs::write(src.join("bin/busybox"), sh).expect("a static busybox");
        } else {
            std::fs::write(src.join("bin/busybox"), b"#!/bin/sh\nexit 0\n")
                .expect("a static busybox");
        }
        let key = format!("sha256-{DIGEST}");
        let st = fastenv(&root)
            .args(["build-base"])
            .arg(&src)
            .args(["--name", &key])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(st.success(), "build-base");

        std::fs::create_dir(root.join("service")).unwrap();
        std::fs::write(
            root.join("service/agent-images.json"),
            json!({
                "claude": format!("anthropic/claude-cli@sha256:{DIGEST}"),
                "codex": format!("openai/codex-cli@sha256:{}", "ab".repeat(32)),
                "loose": "anthropic/claude-cli:latest",
            })
            .to_string(),
        )
        .unwrap();

        let socket = root.join("service/fastenv.sock");
        let server = fastenv(&root)
            .args(["serve", "--socket"])
            .arg(&socket)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let t = Instant::now();
        let stream = loop {
            match UnixStream::connect(&socket) {
                Ok(s) => break s,
                Err(_) if t.elapsed() < Duration::from_secs(10) => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                Err(e) => panic!("the seam never listened: {e}"),
            }
        };
        Host {
            _dir: dir,
            root,
            server,
            stream: BufReader::new(stream),
        }
    }

    fn call(&mut self, req: Value) -> Value {
        let mut line = req.to_string();
        line.push('\n');
        self.stream.get_mut().write_all(line.as_bytes()).unwrap();
        let mut reply = String::new();
        self.stream.read_line(&mut reply).unwrap();
        serde_json::from_str(&reply).unwrap_or_else(|e| panic!("bad reply {reply:?}: {e}"))
    }

    fn raw(&mut self, text: &str) -> Value {
        self.stream
            .get_mut()
            .write_all(format!("{text}\n").as_bytes())
            .unwrap();
        let mut reply = String::new();
        self.stream.read_line(&mut reply).unwrap();
        serde_json::from_str(&reply).unwrap()
    }
}

fn limits() -> Value {
    json!({
        "memory_bytes": 256u64 << 20,
        "cpu_seconds": 60,
        "wall_clock_secs": 30,
        "disk_bytes": 64u64 << 20,
    })
}

fn kind(reply: &Value) -> &str {
    assert_eq!(reply["ok"], false, "{reply}");
    reply["error"]["kind"].as_str().unwrap()
}

fn message(reply: &Value) -> &str {
    reply["error"]["message"].as_str().unwrap()
}

#[test]
fn the_seam_forks_from_a_supported_image_and_reports_diff_and_du() {
    let mut h = Host::start();
    let r = h.call(json!({"op": "fork", "cli": "claude", "name": "t1"}));
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["result"]["fork"], "t1");

    // A fresh task has changed nothing.
    let d = h.call(json!({"op": "diff", "fork": "t1"}));
    assert_eq!(d["result"]["changes"], json!([]), "{d}");
    let u = h.call(json!({"op": "du", "fork": "t1"}));
    assert_eq!(u["result"]["total_bytes"], 0, "{u}");

    // What a task leaves behind: a new file in its workspace, a changed file
    // of the image in its upper layer.
    let fork_dir = h.root.join("forks/t1");
    std::fs::create_dir(fork_dir.join("workspace/out")).unwrap();
    std::fs::write(fork_dir.join("workspace/out/report.txt"), vec![b'x'; 300]).unwrap();
    std::fs::write(fork_dir.join("upper/base.txt"), vec![b'y'; 50]).unwrap();

    let d = h.call(json!({"op": "diff", "fork": "t1"}));
    let changes = d["result"]["changes"].as_array().unwrap();
    let find = |p: &str| changes.iter().find(|c| c["path"] == p).cloned();
    assert_eq!(find("base.txt").unwrap()["change_type"], "modified", "{d}");
    assert_eq!(find("workspace/out").unwrap()["change_type"], "added");
    assert_eq!(
        find("workspace/out/report.txt").unwrap()["change_type"],
        "added"
    );

    let u = h.call(json!({"op": "du", "fork": "t1"}));
    assert_eq!(u["result"]["usage_bytes"], 50, "{u}");
    assert_eq!(u["result"]["workspace_bytes"], 300, "{u}");
    assert_eq!(u["result"]["total_bytes"], 350, "{u}");
}

#[test]
fn the_seam_refuses_by_name_what_it_cannot_serve() {
    let mut h = Host::start();

    let r = h.call(json!({"op": "fork", "cli": "gemini", "name": "a"}));
    assert_eq!(kind(&r), "refused");
    assert!(message(&r).contains("'gemini' is not supported"), "{r}");
    assert!(message(&r).contains("claude"), "{r}");

    // Listed, but its image is not in the store: never pulled.
    let r = h.call(json!({"op": "fork", "cli": "codex", "name": "a"}));
    assert_eq!(kind(&r), "refused");
    assert!(message(&r).contains("is not in the local store"), "{r}");
    assert!(message(&r).contains("127.0.0.1:5005"), "{r}");
    assert!(message(&r).contains("oci_registry:"), "{r}");

    // A tag is not a digest.
    let r = h.call(json!({"op": "fork", "cli": "loose", "name": "a"}));
    assert_eq!(kind(&r), "failed");
    assert!(message(&r).contains("not pinned by digest"), "{r}");

    for bad in ["", "../x", "a/b", "a b"] {
        let r = h.call(json!({"op": "fork", "cli": "claude", "name": bad}));
        assert_eq!(kind(&r), "bad_request", "{bad:?}: {r}");
    }

    assert_eq!(
        h.call(json!({"op": "fork", "cli": "claude", "name": "dup"}))["ok"],
        true
    );
    let r = h.call(json!({"op": "fork", "cli": "claude", "name": "dup"}));
    assert_eq!(kind(&r), "failed");

    for op in ["diff", "du"] {
        let r = h.call(json!({"op": op, "fork": "nope"}));
        assert_eq!(kind(&r), "not_found", "{op}: {r}");
    }

    assert_eq!(kind(&h.raw("this is not json")), "bad_request");
    assert_eq!(kind(&h.raw(r#"{"op":"mount"}"#)), "bad_request");
}

#[test]
fn a_task_without_every_limit_is_not_run() {
    let mut h = Host::start();
    assert_eq!(
        h.call(json!({"op": "fork", "cli": "claude", "name": "t"}))["ok"],
        true
    );
    for missing in [
        "memory_bytes",
        "cpu_seconds",
        "wall_clock_secs",
        "disk_bytes",
    ] {
        let mut l = limits();
        l.as_object_mut().unwrap().remove(missing);
        let r = h.call(json!({"op": "exec", "fork": "t", "command": ["true"], "limits": l}));
        assert_eq!(kind(&r), "refused", "{missing}: {r}");
        assert!(
            message(&r).contains(&format!("limits.{missing} is required")),
            "{r}"
        );

        let mut l = limits();
        l[missing] = json!(0);
        let r = h.call(json!({"op": "exec", "fork": "t", "command": ["true"], "limits": l}));
        assert_eq!(kind(&r), "refused", "{missing}=0: {r}");
    }
    let r = h.call(json!({"op": "exec", "fork": "t", "command": [], "limits": limits()}));
    assert_eq!(kind(&r), "bad_request");
}

/// With no grant, exec through the seam refuses with the grant text and runs
/// nothing. It never falls back to a weaker mode.
#[test]
fn exec_through_the_seam_refuses_by_name_without_the_grant() {
    if fastenv::grant::probe().is_ok() {
        return; // a grant host runs the task: see the grant_host_ tests below
    }
    let mut h = Host::start();
    assert_eq!(
        h.call(json!({"op": "fork", "cli": "claude", "name": "t"}))["ok"],
        true
    );
    let r = h.call(
        json!({"op": "exec", "fork": "t", "command": ["/bin/busybox", "true"], "limits": limits()}),
    );
    assert_eq!(kind(&r), "refused", "{r}");
    assert_eq!(
        message(&r),
        fastenv::grant::probe().unwrap_err().to_string()
    );
    let d = h.call(json!({"op": "diff", "fork": "t"}));
    assert_eq!(d["result"]["changes"], json!([]));
}

fn exec_sh(h: &mut Host, fork: &str, script: &str, limits: Value) -> Value {
    h.call(json!({
        "op": "exec", "fork": fork,
        "command": ["/bin/busybox", "sh", "-c", script],
        "limits": limits,
    }))
}

#[test]
fn grant_host_the_seam_runs_a_task_and_reports_what_it_wrote() {
    if !grant_host("grant_host_the_seam_runs_a_task_and_reports_what_it_wrote") {
        return;
    }
    let mut h = Host::start();
    assert_eq!(
        h.call(json!({"op": "fork", "cli": "claude", "name": "t"}))["ok"],
        true
    );
    let r = exec_sh(
        &mut h,
        "t",
        "cat /base.txt > /workspace/copy.txt; echo done > /workspace/done",
        limits(),
    );
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["result"]["exit_code"], 0, "{r}");
    assert_eq!(r["result"]["stopped"], Value::Null, "{r}");

    let d = h.call(json!({"op": "diff", "fork": "t"}));
    let paths: Vec<&str> = d["result"]["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, ["workspace/copy.txt", "workspace/done"], "{d}");
    let u = h.call(json!({"op": "du", "fork": "t"}));
    assert_eq!(
        u["result"]["workspace_bytes"],
        "from-image".len() + "done\n".len(),
        "{u}"
    );
}

/// One test per limit: the task is stopped, the reply names the limit, and
/// nothing of the task is left running.
#[test]
fn grant_host_a_task_over_each_limit_is_stopped_and_says_why() {
    if !grant_host("grant_host_a_task_over_each_limit_is_stopped_and_says_why") {
        return;
    }
    let mut h = Host::start();
    assert_eq!(
        h.call(json!({"op": "fork", "cli": "claude", "name": "t"}))["ok"],
        true
    );
    let cases = [
        ("wall-clock", "sleep 60", json!({"wall_clock_secs": 1})),
        ("cpu-time", "while :; do :; done", json!({"cpu_seconds": 1})),
        (
            "memory",
            // One 400 MB buffer, every page written. `head | tail -c 1` holds one byte.
            "dd if=/dev/zero of=/dev/null bs=400M count=1",
            json!({"memory_bytes": 32u64 << 20}),
        ),
        (
            "disk",
            "dd if=/dev/zero of=/workspace/big bs=1M count=64; sleep 60",
            json!({"disk_bytes": 1u64 << 20}),
        ),
    ];
    for (want, script, over) in cases {
        let mut l = limits();
        l.as_object_mut()
            .unwrap()
            .extend(over.as_object().unwrap().clone());
        let t = Instant::now();
        let r = exec_sh(&mut h, "t", script, l);
        assert_eq!(r["ok"], true, "{want}: {r}");
        assert_eq!(
            r["result"]["stopped"]["reason"]["limit"], want,
            "{want}: {r}"
        );
        assert!(
            r["result"]["stopped"]["message"]
                .as_str()
                .unwrap()
                .starts_with("stopped:"),
            "{r}"
        );
        assert!(
            t.elapsed() < Duration::from_secs(30),
            "{want} took {:?}",
            t.elapsed()
        );
    }
}
