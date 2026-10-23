//! The production path, end to end, in a real container — `ctl-sandboxed-run-e2e-gate`.
//!
//! `e2e_loop.rs` drives the whole select → claim → worktree → agent → sync →
//! merge chain, but it passes `--debug-no-sandbox` and sets
//! `WORKCTL_DEBUG_UNATTENDED_NO_SANDBOX`, so the one thing it never exercises
//! is the mechanism the unattended loop actually runs agents with.
//! `e2e_opencode.rs` does use a container, but it is `#[ignore]`d behind a
//! live model, so `cargo test` never runs it. Between the two, nothing
//! automated ran the sandbox. That is how three defects reached a released
//! build and were found in the live loop instead:
//!
//!  - **22 October 2026, the nine-hour stall.** The runner on the host was a
//!    0.9-era binary, deleted from disk and replaced by 0.10.1 the day before,
//!    still running from memory. It launched sandboxed agents with *no egress
//!    proxy*, so `claude` failed with `duration_api_ms` 0. workctl labelled
//!    those failures `transport`, then `cost-exhausted` — `402f` inside the
//!    session id read as an HTTP 402 — opened the claude breaker for an hour
//!    and parked twelve features. The operator hand-edited the breaker and
//!    parking JSON to recover, and broke it once doing so.
//!  - **22 October 2026 13:15, the lost build grants.** The plan's stored
//!    sandbox had lost its egress hosts and its `--cargo-registry`; canon
//!    records both. Agents were answered 403 by the proxy for
//!    `index.crates.io` and cargo sat on a futex for fifteen minutes with no
//!    error. Re-running canon's `sandbox set` fixed the store.
//!
//! Every test here drives the real `workctl run` binary with **no bypass
//! flag**: no `--debug-no-sandbox`, and `WORKCTL_DEBUG_UNATTENDED_NO_SANDBOX`
//! removed from the environment rather than merely not set, so a variable the
//! host happens to export cannot quietly turn the gate into
//! `e2e_loop.rs`. The agent is a scripted stand-in
//! (`docker/sandbox-gate-stub.sh`, baked into
//! `docker/sandbox-gate.Dockerfile`) that answers in claude Code's own
//! `-p --output-format json` envelope, so the vendor-error classification
//! under test is the real one. No live model, no API key, no bill.
//!
//! ## Where this runs
//!
//! It needs a usable `docker` and, for the egress legs, a host that can reach
//! `index.crates.io` and `static.crates.io`. On a host without docker every
//! container test here *skips*, by name and with a reason, through
//! `forge_test_skip::skipping!` — declared in `ci/skips.tsv`, counted in the
//! CI report, never silently gone. `docs/technical/sandboxed-run-gate.md` is
//! the contract: which lanes run it, and how a release is refused without it.
//! `scripts/sandbox-gate.sh` is the release-gate runner; it makes every
//! prerequisite a hard failure and refuses to record a pass if any test
//! skipped.
//!
//! The one test that needs no container —
//! `sandbox_set_that_omits_the_build_grants_says_loudly_that_it_removes_them`
//! — runs in every lane.
//!
//! `forgectl` sits beside this test executable in the target directory
//! (`CARGO_BIN_EXE` does not cross package boundaries) and `workctl` is this
//! package's own binary. The stand-in flowd is `e2e_loop.rs`'s, copied
//! verbatim for the same reason `e2e_loop.rs` copied `merge_contract.rs`'s
//! helpers: an integration test is its own crate, and a shared module here
//! would make one file's fixture another file's contract.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

// --- Prerequisites ---

/// The gate image's tag. Built from `docker/sandbox-gate.Dockerfile` on
/// demand; `FORGE_SANDBOX_GATE_IMAGE` names one that is already built (a host
/// whose Rust base differs, or a pre-seeded CI image).
const IMAGE: &str = "forge-sandbox-gate";
const IMAGE_ENV: &str = "FORGE_SANDBOX_GATE_IMAGE";
const DOCKERFILE: &str = "docker/sandbox-gate.Dockerfile";

/// An allowed egress host: the sparse crates.io index. Named by every
/// sandbox here that is meant to let cargo work, and the one
/// `ctl-sandboxed-run-e2e-gate`'s second finding is about.
const ALLOWED_HOST: &str = "index.crates.io";

/// The crate downloads live here. Needed beside the index for `cargo fetch`
/// to get as far as a `.crate` file.
const DOWNLOAD_HOST: &str = "static.crates.io";

/// Named by no sandbox in this file, ever. The proxy must answer a CONNECT to
/// it with 403.
const DENIED_HOST: &str = "example.com";

/// ctl's own checkout root — the `docker build` context, and where
/// `docker/` lives.
fn ctl_root() -> PathBuf {
    // `workctl/`'s parent. Not `current_dir`: cargo runs a test from the
    // workspace root, which is the monorepo's, not ctl's.
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workctl has a parent directory")
        .to_path_buf()
}

fn docker_usable() -> bool {
    Command::new("docker")
        .arg("version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// The gate image, built once per test process.
///
/// `Err` carries why, so the caller can decide: a container test skips (the
/// prerequisite is the host's, not the code's), while
/// `scripts/sandbox-gate.sh` builds the image itself first and fails there,
/// before any test runs, so a release is never gated on a skip.
fn gate_image() -> Result<String, String> {
    static BUILT: OnceLock<Result<String, String>> = OnceLock::new();
    BUILT
        .get_or_init(|| {
            if let Some(named) = std::env::var_os(IMAGE_ENV) {
                let named = named.to_string_lossy().into_owned();
                return match Command::new("docker")
                    .args(["image", "inspect", &named])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                {
                    Ok(s) if s.success() => Ok(named),
                    _ => Err(format!(
                        "{} names {}, which docker cannot inspect",
                        IMAGE_ENV, named
                    )),
                };
            }
            let root = ctl_root();
            let out = Command::new("docker")
                .current_dir(&root)
                .args(["build", "-f", DOCKERFILE, "-t", IMAGE, "."])
                .output()
                .map_err(|e| format!("cannot run docker build: {}", e))?;
            if out.status.success() {
                Ok(IMAGE.to_string())
            } else {
                Err(format!(
                    "docker build -f {} failed in {}:\n{}",
                    DOCKERFILE,
                    root.display(),
                    String::from_utf8_lossy(&out.stderr).trim()
                ))
            }
        })
        .clone()
}

/// Everything a container test needs, or the reason it cannot run.
///
/// A skip is recorded through `forge_test_skip`, so a CI run lists it by name
/// with its reason and the gate on `ci/skips.tsv` fails if it was never
/// declared. Returning `None` is the caller's cue to return without
/// asserting anything.
macro_rules! gate_image_or_skip {
    () => {{
        if !docker_usable() {
            forge_test_skip::skipping!(
                "no usable docker on this host; the sandboxed release gate runs the agent in a real container"
            );
            return;
        }
        match gate_image() {
            Ok(image) => image,
            Err(why) => {
                forge_test_skip::skipping!("the gate image is not available: {}", why);
                return;
            }
        }
    }};
}

// --- Binaries and scratch state ---

fn workctl() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_workctl"))
}

/// `forgectl` belongs to another package, so `CARGO_BIN_EXE` does not cover
/// it — it sits beside this test binary in the target directory.
fn forgectl() -> PathBuf {
    let mut path = PathBuf::from(env!("CARGO_BIN_EXE_workctl"));
    path.set_file_name(format!("forgectl{}", std::env::consts::EXE_SUFFIX));
    assert!(
        path.exists(),
        "forgectl not found at {} — build the workspace first",
        path.display()
    );
    path
}

fn scratch(name: &str) -> PathBuf {
    sweep_dead_scratch_dirs_5c41b0d7();
    let root = std::env::temp_dir().join(format!("wl-gate-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("git must be runnable");
    assert!(
        out.status.success(),
        "git {:?} in {} failed:\n{}",
        args,
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn git_stdout(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("git must be runnable");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn git_ok(dir: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .current_dir(dir)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// The stand-in flowd, copied verbatim from `e2e_loop.rs`: it speaks
/// `docs/technical/daemon.md` §4 over a unix socket, answers `gate` against a
/// policy file re-read per request, performs a real fetch/merge/push for
/// `merge-feature`, and answers `run_step` `ran`. No real daemon, no root.
/// The CI gate in this file is therefore real traffic over a real socket with
/// a canned answer on the other end — the agent container is the part that is
/// real here, not flowd.
const FLOWD_STUB_PY: &str = r#"
import json
import os
import socket
import struct
import subprocess
import sys
import threading

SOCKET_PATH, POLICY_PATH, ORIGIN, IDENTITY, CLONE_DIR = sys.argv[1:6]


def read_frame(conn):
    hdr = b""
    while len(hdr) < 4:
        chunk = conn.recv(4 - len(hdr))
        if not chunk:
            return None
        hdr += chunk
    (length,) = struct.unpack(">I", hdr)
    buf = b""
    while len(buf) < length:
        chunk = conn.recv(length - len(buf))
        if not chunk:
            return None
        buf += chunk
    return json.loads(buf)


def write_frame(conn, obj):
    payload = json.dumps(obj).encode()
    conn.sendall(struct.pack(">I", len(payload)) + payload)


def run(cmd, cwd=None):
    return subprocess.run(cmd, cwd=cwd, capture_output=True, text=True)


def load_policy():
    with open(POLICY_PATH) as f:
        return json.load(f)


def handle_gate(req):
    policy = load_policy()
    command = req["command"]
    if command not in policy.get("allow", []):
        return {
            "kind": "refused",
            "reason": "no policy entry matches project=%s command=%s"
            % (req["project"], command),
            "fix": (
                "add to /etc/flowd/policy.yaml:\n"
                "  gate:\n"
                "    - uid: 0\n"
                '      project: "%s"\n'
                "      commands: [%s]" % (req["project"], command)
            ),
        }
    if command == "merge-feature":
        return do_merge(req)
    return {"kind": "done", "output": "%s ok" % command}


def do_merge(req):
    args = req["args"]
    branch = args["branch"]
    trunk = args["trunk"]
    repo = req["repo"]
    name, _, email = IDENTITY.partition("<")
    email = email.rstrip(">")
    if not os.path.isdir(CLONE_DIR):
        r = run(["git", "clone", "-q", ORIGIN, CLONE_DIR])
        if r.returncode != 0:
            return {"kind": "error", "error_kind": "internal", "message": r.stderr}
    run(["git", "fetch", "-q", repo, "%s:refs/heads/incoming" % branch], cwd=CLONE_DIR)
    run(["git", "fetch", "-q", "origin", trunk], cwd=CLONE_DIR)
    r = run(["git", "checkout", "-q", "-B", trunk, "origin/%s" % trunk], cwd=CLONE_DIR)
    if r.returncode != 0:
        return {"kind": "error", "error_kind": "internal", "message": r.stderr}
    r = run(
        [
            "git",
            "-c",
            "user.name=%s" % name.strip(),
            "-c",
            "user.email=%s" % email.strip(),
            "merge",
            "--no-ff",
            "incoming",
            "-m",
            "merge: %s" % req["feature_id"],
        ],
        cwd=CLONE_DIR,
    )
    if r.returncode != 0:
        return {"kind": "error", "error_kind": "internal", "message": r.stderr}
    push = run(["git", "push", "-q", "origin", "%s:%s" % (trunk, trunk)], cwd=CLONE_DIR)
    if push.returncode != 0:
        return {"kind": "error", "error_kind": "internal", "message": push.stderr}
    new_sha = run(["git", "rev-parse", trunk], cwd=CLONE_DIR).stdout.strip()
    return {"kind": "done", "output": "pushed origin/%s ..%s" % (trunk, new_sha)}


def handle_run_step(_req):
    return {
        "kind": "ran",
        "exit_code": 0,
        "stdout": "",
        "stderr": "",
        "duration_ms": 1,
        "container_bytes": 0,
        "failed_command": None,
    }


def client(conn):
    try:
        req = read_frame(conn)
        if req is None:
            return
        if req.get("kind") == "gate":
            resp = handle_gate(req)
        elif req.get("kind") == "run_step":
            resp = handle_run_step(req)
        else:
            resp = {"kind": "error", "error_kind": "protocol", "message": "unknown kind"}
        write_frame(conn, resp)
    except Exception as e:
        try:
            write_frame(conn, {"kind": "error", "error_kind": "internal", "message": str(e)})
        except Exception:
            pass
    finally:
        conn.close()


def main():
    try:
        os.unlink(SOCKET_PATH)
    except FileNotFoundError:
        pass
    srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    srv.bind(SOCKET_PATH)
    srv.listen(16)
    print("flowd_stub listening on %s" % SOCKET_PATH, flush=True)
    while True:
        conn, _ = srv.accept()
        threading.Thread(target=client, args=(conn,), daemon=True).start()


if __name__ == "__main__":
    main()
"#;

/// A `.forgectl.yaml` naming a real (non-empty) `ci.command`/`ci.image` —
/// an unconfigured `ci.command` is a hard refusal before anything else — but
/// neither is executed: the step goes to the stand-in flowd, which answers
/// `ran`. The agent's own container is this file's subject; flowd's is not.
const FORGECTL_YAML: &str = "format_version: 1\nci:\n  command: 'true'\n  image: 'hermetic-stub'\n";

/// The one-step flow. `expect: json` is what reads the verdict object out of
/// claude's `result` field, which is the shape the stub answers in.
const FLOW_YAML: &str = "name: gate\nsteps:\n  - id: only\n    prompt: \"do the gate work\"\n    expect: json\n    output: report\n";

/// What the stub writes into the worktree and commits. Read back out of the
/// imported commit, not out of the worktree: a merged feature's worktree is
/// removed, and reading the commit also proves the import happened.
const PROBE_FILE: &str = "gate-probe.txt";

// --- The fixture ---

/// One end-to-end scratch fixture: a real git repo with a real bare `origin`,
/// a real plan store beside it, a scratch HOME carrying a claude login, a
/// scratch host cargo registry, and a stand-in flowd this fixture owns.
struct Fixture {
    root: PathBuf,
    repo: PathBuf,
    origin: PathBuf,
    store: PathBuf,
    xdg: PathBuf,
    state_dir: PathBuf,
    /// `$CARGO_HOME` for the `sandbox set --cargo-registry` call: that flag
    /// resolves `$CARGO_HOME/registry` on the host and refuses one that does
    /// not exist, so the fixture owns a real (empty) directory rather than
    /// reaching into the caller's.
    cargo_home: PathBuf,
    flowd_socket: PathBuf,
    flowd_script: PathBuf,
    flowd: Option<Child>,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let root = scratch(name);
        let repo = root.join("repo");
        let origin = root.join("origin.git");
        let xdg = root.join("xdg");
        let state_dir = root.join("state");
        let cargo_home = root.join("cargo");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(xdg.join("forgectl")).unwrap();
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(cargo_home.join("registry")).unwrap();
        // The claude harness's login, where `credentials.rs` looks for it
        // with no config file and no `CLAUDE_CONFIG_DIR`: `~/.claude`. A
        // confined run checks it before any network or proxy exists, so a
        // fixture without one never gets as far as a container.
        std::fs::create_dir_all(root.join(".claude")).unwrap();
        std::fs::write(
            root.join(".claude/.credentials.json"),
            "{\"claudeAiOauth\":{\"expiresAt\":99999999999999}}\n",
        )
        .unwrap();

        git(&repo, &["init", "-q", "-b", "main", "."]);
        git(&repo, &["config", "user.email", "t@example.test"]);
        git(&repo, &["config", "user.name", "t"]);
        std::fs::write(repo.join("README.md"), "start\n").unwrap();
        std::fs::write(repo.join(".forgectl.yaml"), FORGECTL_YAML).unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "init"]);

        git(&root, &["init", "-q", "--bare", origin.to_str().unwrap()]);
        git(&origin, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        git(
            &repo,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        git(&repo, &["push", "-q", "origin", "main"]);

        let flowd_socket = root.join("flowd.sock");
        std::fs::write(
            xdg.join("forgectl").join("config.yaml"),
            format!("flowd:\n  socket: {}\n", flowd_socket.display()),
        )
        .unwrap();
        let flowd_script = root.join("flowd_stub.py");
        std::fs::write(&flowd_script, FLOWD_STUB_PY).unwrap();

        Fixture {
            store: root.join("proj.plan"),
            root,
            repo,
            origin,
            xdg,
            state_dir,
            cargo_home,
            flowd_socket,
            flowd_script,
            flowd: None,
        }
    }

    fn start_flowd(&mut self, allow: &[&str]) {
        assert!(
            self.flowd.is_none(),
            "flowd already started for this fixture"
        );
        let policy_path = self.root.join("policy.json");
        let allow_json: Vec<String> = allow.iter().map(|c| format!("\"{}\"", c)).collect();
        std::fs::write(
            &policy_path,
            format!("{{\"allow\": [{}]}}", allow_json.join(", ")),
        )
        .unwrap();
        let child = Command::new("python3")
            .arg(&self.flowd_script)
            .arg(&self.flowd_socket)
            .arg(&policy_path)
            .arg(&self.origin)
            .arg("flowd <flowd@test-node>")
            .arg(self.root.join("flowd-clone"))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("python3 must be runnable to drive the flowd stand-in");
        self.flowd = Some(child);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !self.flowd_socket.exists() {
            assert!(
                Instant::now() <= deadline,
                "flowd stand-in never created its socket at {}",
                self.flowd_socket.display()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn stop_flowd(&mut self) {
        if let Some(mut child) = self.flowd.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// The environment every subprocess here runs with.
    ///
    /// `WORKCTL_DEBUG_UNATTENDED_NO_SANDBOX` is *removed*, not merely unset:
    /// `e2e_loop.rs` sets it to run `workctl run` unconfined, and a host that
    /// exported it would otherwise turn this whole file into a second copy of
    /// that test. `CLAUDE_CONFIG_DIR` is removed so the login resolves to
    /// this fixture's own `~/.claude`, and the two Anthropic key variables
    /// because the claude login profile refuses a run that sets either.
    fn base_env(&self, cmd: &mut Command) {
        cmd.env("XDG_CONFIG_HOME", &self.xdg)
            .env("FORGECTL_STATE_DIR", &self.state_dir)
            .env("HOME", &self.root)
            .env_remove("FORGECTL_CAPS")
            .env_remove("FORGECTL_AGENT")
            .env_remove("WORKCTL_DEBUG_UNATTENDED_NO_SANDBOX")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("ANTHROPIC_AUTH_TOKEN");
    }

    fn forgectl_setup(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(forgectl());
        cmd.current_dir(&self.repo)
            .arg("--db")
            .arg(&self.store)
            .args(args);
        self.base_env(&mut cmd);
        cmd.env("FORGECTL_CAPS", "spec,plan");
        let out = cmd.output().expect("forgectl must be runnable");
        assert!(
            out.status.success(),
            "forgectl {:?} failed:\nstdout:\n{}\nstderr:\n{}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    /// `workctl <args>`, with `$CARGO_HOME` pointed at this fixture's own
    /// registry directory so `sandbox set --cargo-registry` resolves to it.
    fn workctl_raw(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(workctl());
        cmd.current_dir(&self.repo)
            .arg("--db")
            .arg(&self.store)
            .args(args);
        self.base_env(&mut cmd);
        cmd.env("CARGO_HOME", &self.cargo_home);
        cmd.output().expect("workctl must be runnable")
    }

    fn workctl_setup(&self, args: &[&str]) -> String {
        let out = self.workctl_raw(args);
        let text = combined(&out);
        assert!(out.status.success(), "workctl {:?} failed:\n{}", args, text);
        text
    }

    /// Store the sandbox the way canon does: the gate image, the egress hosts
    /// the agent needs, and the host cargo registry. The network is
    /// deliberately left unset — that is what makes `apply_login_with`
    /// provision workctl's own internal network and egress proxy instead of
    /// handing the container an open bridge.
    fn sandbox_set(&self, image: &str, egress_hosts: &[&str], cargo_registry: bool) -> String {
        let mut args: Vec<String> = vec![
            "sandbox".into(),
            "set".into(),
            "--image".into(),
            image.into(),
        ];
        for host in egress_hosts {
            args.push("--egress-host".into());
            args.push((*host).into());
        }
        if cargo_registry {
            args.push("--cargo-registry".into());
        }
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        self.workctl_setup(&refs)
    }

    /// Register the stand-in vendor under the **claude** harness.
    ///
    /// The harness is what chooses the login profile, and the login profile
    /// is what declares egress hosts — which is in turn what makes workctl
    /// provision its proxy at all. A vendor with no profile would take the
    /// unconfined-egress path and prove nothing about the mechanism that
    /// failed on 22 October.
    fn register_vendor(&self, mode: &str, probe_host: Option<&str>) {
        let args = match probe_host {
            Some(host) => format!("--args={},{}", mode, host),
            None => format!("--args={}", mode),
        };
        self.workctl_setup(&[
            "vendor",
            "register",
            "stub",
            "--binary",
            "/usr/local/bin/claude-gate-stub",
            &args,
            "--prompt-via",
            "stdin",
            "--output",
            "json",
            "--json-field",
            "result",
            "--error-field",
            "is_error",
            "--harness",
            "claude",
        ]);
    }

    fn register_flow(&self) {
        let flow = self.root.join("gate.yaml");
        std::fs::write(&flow, FLOW_YAML).unwrap();
        self.workctl_setup(&["flow", "register", "gate", "--file", flow.to_str().unwrap()]);
    }

    fn add_feature(&self, id: &str) {
        self.forgectl_setup(&[
            "add-feature",
            id,
            "the sandboxed run must be proven end to end",
            &format!("feature/{}", id),
        ]);
        self.forgectl_setup(&[
            "set-criteria",
            id,
            "--criterion",
            "the stand-in agent's probe commit lands",
        ]);
    }

    /// `workctl run`, exactly as the unattended loop is driven: no
    /// `--debug-no-sandbox`, no debug override. `vendor` is the policy spec, so a
    /// caller can set the breaker knobs (`!failover-after=…;open=…`).
    fn run_cmd(&self, vendor: &str, extra: &[&str]) -> Command {
        let mut cmd = Command::new(workctl());
        cmd.current_dir(&self.repo)
            .arg("--db")
            .arg(&self.store)
            .arg("run")
            .args([
                "--vendor",
                vendor,
                "--flow",
                "gate",
                "--forge",
                forgectl().to_str().unwrap(),
            ])
            .args(extra);
        self.base_env(&mut cmd);
        cmd.env("CARGO_HOME", &self.cargo_home);
        // The loop host configures `agent_name`, so every `workctl run` on it
        // is the same caller and a restarted runner can resume its own claim.
        // Without a name each process is an anonymous caller of its own
        // (`forge_core::node::caller_identity`), and the fresh-runner leg
        // below would be refused a claim its predecessor left behind rather
        // than inheriting the breaker it is about.
        cmd.env("FORGECTL_AGENT", "gate-runner");
        cmd
    }

    fn run(&self, vendor: &str, extra: &[&str]) -> Output {
        self.run_cmd(vendor, extra)
            .output()
            .expect("workctl run must be runnable")
    }

    fn head_sha(&self, rev: &str) -> String {
        git_stdout(&self.repo, &["rev-parse", rev])
    }

    fn trunk_contains(&self, sha: &str) -> bool {
        git_ok(&self.repo, &["merge-base", "--is-ancestor", sha, "main"])
    }

    /// The probe the agent committed, read out of trunk. Fails loudly rather
    /// than returning an empty string: an absent probe means the container
    /// never ran, never committed, or the import dropped it, and each of
    /// those is the thing this file exists to catch.
    fn probe_from_trunk(&self) -> String {
        let out = Command::new("git")
            .current_dir(&self.repo)
            .args(["show", &format!("main:{}", PROBE_FILE)])
            .output()
            .expect("git must be runnable");
        assert!(
            out.status.success(),
            "trunk carries no {} — the sandboxed agent's commit did not land:\n{}\n{}",
            PROBE_FILE,
            String::from_utf8_lossy(&out.stderr),
            git_stdout(&self.repo, &["log", "--oneline", "-5", "main"])
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn load_db(&self) -> forge_core::Database {
        forge_core::Database::load(&self.store).expect("load the scratch plan store")
    }

    /// The provider-scoped breaker sidecar, as JSON.
    fn breaker_json(&self) -> serde_json::Value {
        let mut path = self.store.clone().into_os_string();
        path.push(".vendor-breaker.json");
        let text = std::fs::read_to_string(PathBuf::from(path)).unwrap_or_else(|e| {
            panic!("the breaker store must exist after a vendor failure: {}", e)
        });
        let store: serde_json::Value =
            serde_json::from_str(&text).expect("the breaker store must be JSON");
        // The store wraps its per-vendor states in `records`.
        store.get("records").cloned().unwrap_or(store)
    }

    /// The durable per-attempt invocation sidecar, as JSON. Each record's
    /// `status` is `started`, `completed`, or a failure class name.
    fn invocation_store_json(&self) -> serde_json::Value {
        let mut path = self.store.clone().into_os_string();
        path.push(".invocation-store.json");
        let text = std::fs::read_to_string(PathBuf::from(path)).unwrap_or_else(|e| {
            panic!("the invocation store must exist after a vendor call: {}", e)
        });
        let store: serde_json::Value =
            serde_json::from_str(&text).expect("the invocation store must be JSON");
        // The store wraps its per-attempt records in `records`.
        store.get("records").cloned().unwrap_or(store)
    }

    /// The durable parking sidecar, as JSON.
    fn parking_json(&self) -> serde_json::Value {
        let mut path = self.store.clone().into_os_string();
        path.push(".parking-store.json");
        let text = std::fs::read_to_string(PathBuf::from(path)).unwrap_or_default();
        serde_json::from_str(&text).unwrap_or(serde_json::Value::Null)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop_flowd();
        // Worktrees hold locks in the repo; remove them before the tree goes.
        let _ = Command::new("sh")
            .args([
                "-c",
                "git worktree list --porcelain | awk '/^worktree /{print $2}' \
                 | tail -n +2 | xargs -r -n1 git worktree remove --force",
            ])
            .current_dir(&self.repo)
            .output();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn combined(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// One `key=value` line of the committed probe.
fn probe_field(probe: &str, key: &str) -> String {
    probe
        .lines()
        .find_map(|l| l.strip_prefix(&format!("{}=", key)))
        .unwrap_or_else(|| panic!("the probe records no {}=:\n{}", key, probe))
        .to_string()
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// --- Criterion 1 + 2: the production path, and what the proxy allows ---

/// `workctl run --limit 1 --merge`, with no bypass flag, through a real
/// container on workctl's own egress network, merging one unit.
///
/// Everything asserted here is read from git, the plan store or the file the
/// agent committed — never from the run's prose:
///
///  - the agent really ran in a container (`/.dockerenv`) and really got a
///    proxy (`HTTPS_PROXY` set, which is the thing the 0.9-era runner did not
///    give it);
///  - the allowed host answered 200 and the denied host was refused 403 *by
///    the proxy, by name*;
///  - `cargo fetch` reached crates.io through that proxy;
///  - the commit was imported and the feature merged, so trunk's tip contains
///    the probe.
#[test]
fn the_sandboxed_run_merges_one_unit_and_the_proxy_allows_only_the_hosts_the_sandbox_names() {
    let image = gate_image_or_skip!();
    let mut fx = Fixture::new("happy");
    fx.start_flowd(&["merge-feature"]);
    fx.sandbox_set(&image, &[ALLOWED_HOST, DOWNLOAD_HOST], true);
    fx.register_vendor("work", None);
    fx.register_flow();
    fx.add_feature("probe");

    // The stored sandbox is what the dispatch will use, so assert it carries
    // both build grants before the run rather than inferring it afterwards.
    let shown = fx.workctl_setup(&["sandbox", "show"]);
    assert!(
        shown.contains(ALLOWED_HOST) && shown.contains(DOWNLOAD_HOST),
        "sandbox show must list the egress hosts the plan stored:\n{}",
        shown
    );
    assert!(
        shown.contains("Cargo registry"),
        "sandbox show must list the mounted cargo registry:\n{}",
        shown
    );

    let trunk_before = fx.head_sha("main");
    let out = fx.run(
        "stub",
        &[
            "--merge",
            "--limit",
            "1",
            "--idle-timeout",
            "1",
            "--timeout",
            "600",
            "--work-timeout",
            "900",
        ],
    );
    let text = combined(&out);
    assert!(
        out.status.success(),
        "the sandboxed run must complete its one unit cleanly:\n{}",
        text
    );

    // The run supervised a confined vendor, not an unconfined one.
    assert!(
        text.contains("sandbox: stub docker"),
        "the run must report a docker-confined vendor:\n{}",
        text
    );
    assert!(
        !text.contains("NONE (--debug-no-sandbox)"),
        "no vendor in this run may have been dispatched unconfined:\n{}",
        text
    );

    let probe = fx.probe_from_trunk();
    assert_eq!(
        probe_field(&probe, "dockerenv"),
        "yes",
        "the agent must have run inside a container:\n{}",
        probe
    );
    let proxy = probe_field(&probe, "proxy");
    assert!(
        proxy.starts_with("http://") && proxy != "unset",
        "the container must have been given the egress proxy — the 22 October runner was not:\n{}",
        probe
    );
    assert_eq!(
        probe_field(&probe, "allowed"),
        "200",
        "the allowed host must be reachable from inside the container:\n{}",
        probe
    );
    let denied_msg = probe_field(&probe, "denied_msg");
    assert_ne!(
        probe_field(&probe, "denied_rc"),
        "0",
        "a host no sandbox named must not be reachable:\n{}",
        probe
    );
    assert!(
        denied_msg.contains("403"),
        "the denied host must be refused 403 by the proxy:\n{}",
        probe
    );
    // The other side of that same refusal: workctl's own proxy logs every
    // denial, so the 403 the container saw is tied to the host it asked for
    // rather than to any 403 the container could have produced itself.
    assert!(
        text.contains(&format!("{} is not an egress host", DENIED_HOST)),
        "the egress proxy must refuse {} by name:\n{}",
        DENIED_HOST,
        text
    );
    assert_eq!(
        probe_field(&probe, "cargo"),
        "ok",
        "cargo inside the sandbox must fetch from crates.io through the proxy:\n{}",
        probe
    );

    // --- git and the plan store ---
    let trunk_after = fx.head_sha("main");
    assert_ne!(trunk_before, trunk_after, "trunk must have moved");
    let agent_sha = git_stdout(
        &fx.repo,
        &[
            "log",
            "main",
            "--grep=the sandboxed probe",
            "--format=%H",
            "-1",
        ],
    );
    assert!(
        !agent_sha.is_empty(),
        "the container's own commit must be findable in trunk's history:\n{}",
        git_stdout(&fx.repo, &["log", "--oneline", "-5", "main"])
    );
    assert!(
        fx.trunk_contains(&agent_sha),
        "trunk's tip must contain the agent's commit {}",
        agent_sha
    );
    let db = fx.load_db();
    assert_eq!(
        db.features["probe"].status,
        forge_core::FeatureStatus::Merged,
        "the one unit must have merged"
    );
}

// --- The second finding, (1): a missing egress host fails fast and by name ---

/// The same real run, with the crates.io hosts left out of the stored
/// sandbox: exactly the 13:15 state, where canon named them and the store did
/// not.
///
/// cargo must come back with a named error — the proxy's own 403 for the host
/// it was not allowed to reach — and it must come back *fast*. The incident's
/// symptom was a fifteen-minute futex wait with nothing printed, so the stub
/// bounds its own cargo call with `timeout` and records which happened: a
/// `cargo=timeout` here fails this test rather than letting the gate wait for
/// its own deadline and call it something else.
#[test]
fn a_sandbox_that_omits_the_registry_host_makes_cargo_fail_fast_and_by_name() {
    let image = gate_image_or_skip!();
    let mut fx = Fixture::new("no-registry-host");
    fx.start_flowd(&["merge-feature"]);
    // The claude profile's own hosts are still allowed, so this is not "no
    // egress at all" — it is precisely the build grant having gone missing.
    fx.sandbox_set(&image, &[], true);
    fx.register_vendor("work", None);
    fx.register_flow();
    fx.add_feature("probe");

    let out = fx.run(
        "stub",
        &[
            "--merge",
            "--limit",
            "1",
            "--idle-timeout",
            "1",
            "--timeout",
            "600",
            "--work-timeout",
            "900",
        ],
    );
    let text = combined(&out);
    assert!(
        out.status.success(),
        "the run itself still completes — it is cargo inside it that is refused:\n{}",
        text
    );

    let probe = fx.probe_from_trunk();
    assert_eq!(
        probe_field(&probe, "cargo"),
        "error",
        "cargo must fail, and fail as an error rather than a timeout:\n{}",
        probe
    );
    let cargo_err = probe_field(&probe, "cargo_err");
    assert!(
        cargo_err.contains("403"),
        "cargo's failure must name the proxy's refusal rather than being silent:\n{}",
        probe
    );
    assert!(
        cargo_err.contains(ALLOWED_HOST)
            || cargo_err.contains("crates-io")
            || cargo_err.contains("index"),
        "cargo's failure must name the registry it could not reach:\n{}",
        probe
    );
    let secs: u64 = probe_field(&probe, "cargo_secs")
        .parse()
        .unwrap_or(u64::MAX);
    assert!(
        secs < 60,
        "a denied registry must fail fast, not hang: cargo took {}s\n{}",
        secs,
        probe
    );
    // And the host nothing ever names is still denied, so this test fails for
    // the reason it says rather than because the container had no egress at
    // all.
    assert_ne!(
        probe_field(&probe, "denied_rc"),
        "0",
        "the denied host must still be denied:\n{}",
        probe
    );
}

// --- Criterion 3a: a misclassified vendor error ---

/// The 22 October incident reply, through the whole real chain: a claude
/// `is_error` envelope with `duration_api_ms` 0 and `402f` inside its session
/// id.
///
/// It must be recorded as `transport`. Read as `cost-exhausted` — which is
/// what the bare substring match did — the breaker opens on a conclusion about
/// the *account* drawn from a request that never left the machine, and the
/// only fix is an operator editing JSON by hand. Asserted against the breaker
/// sidecar, not the run's prose, and the run must also say what claude itself
/// complained about rather than printing the envelope.
#[test]
fn a_claude_reply_with_402_in_its_session_id_opens_the_breaker_as_transport_not_cost() {
    let image = gate_image_or_skip!();
    let mut fx = Fixture::new("misclassified");
    fx.start_flowd(&["merge-feature"]);
    fx.sandbox_set(&image, &[ALLOWED_HOST, DOWNLOAD_HOST], true);
    fx.register_vendor("always-fail", None);
    fx.register_flow();
    fx.add_feature("probe");

    let before = now_secs();
    // `!failover-after=1` opens the breaker on the first transient failure and
    // `open=20` keeps it open for twenty seconds rather than the default five
    // minutes: the class and the inheritance are the subject, not the clock.
    let out = fx.run(
        "stub,!failover-after=1;open=20;backoff=0",
        &[
            "--merge",
            "--limit",
            "1",
            "--idle-timeout",
            "1",
            "--timeout",
            "600",
            "--work-timeout",
            "900",
        ],
    );
    let text = combined(&out);

    let breaker = fx.breaker_json();
    let state = breaker.get("stub").unwrap_or_else(|| {
        panic!(
            "the breaker must carry a state for stub:\n{}\n{}",
            breaker, text
        )
    });
    assert_eq!(
        state.get("last_failure").and_then(|v| v.as_str()),
        Some("transport"),
        "a reply whose own envelope says the API was never reached is transport, \
         never cost-exhausted:\n{}\n{}",
        breaker,
        text
    );
    let open_until = state
        .get("open_until")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    assert!(
        open_until > before,
        "the breaker must be open after the failure: open_until {} vs {}\n{}",
        open_until,
        before,
        breaker
    );

    // The run log says what claude said, not the envelope it said it in.
    assert!(
        text.contains("API Error: Connection error."),
        "the run must report claude's own message:\n{}",
        text
    );
    assert!(
        !text.contains("2883555c-4a9f-402f"),
        "the session id must not be in front of the classifier, or `402f` reads as a 402:\n{}",
        text
    );
    // And the durable per-attempt record agrees: the invocation store keeps
    // the failure class of every attempt, so "classified transport" is read
    // off disk rather than inferred from a line of prose.
    let attempts = fx.invocation_store_json();
    let statuses: Vec<String> = attempts
        .as_object()
        .map(|m| {
            m.values()
                .filter_map(|r| r.get("status").and_then(|v| v.as_str()))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    assert!(
        statuses.iter().any(|s| s == "transport"),
        "an attempt must be recorded transport:\n{}\n{}",
        attempts,
        text
    );
    assert!(
        !statuses.iter().any(|s| s == "cost-exhausted"),
        "no attempt may be recorded against the account:\n{}\n{}",
        attempts,
        text
    );

    // Nothing merged, and nothing is parked: an outage is the vendor's, so
    // the loop pauses dispatch instead of parking the feature for it
    // (`ctl-vendor-breaker-operator-controls`).
    let db = fx.load_db();
    assert_ne!(
        db.features["probe"].status,
        forge_core::FeatureStatus::Merged,
        "a failed vendor call must not merge anything"
    );
    let parking = fx.parking_json();
    let parking = parking.get("records").unwrap_or(&parking);
    assert!(
        parking.get("probe").is_none(),
        "a vendor outage must not park the feature:\n{}\n{}",
        parking,
        text
    );
}

// --- Criterion 3b: a fresh runner inheriting an open breaker ---

/// The other half of the nine-hour stall: once the breaker was open, a runner
/// started afterwards had to wait it out and then get on with the work. In the
/// incident the operator could not wait, hand-edited the breaker and parking
/// JSON, and broke it once.
///
/// The first runner fails (the same incident reply) and leaves an open breaker
/// and a parked feature behind. A **second, fresh `workctl run` process** on
/// the same plan store then inherits both, and must: not dispatch while the
/// breaker is open, and dispatch — and merge — once it closes. The stub's
/// `fail-once` mode is what makes the second attempt succeed: it leaves a
/// marker in the mounted worktree, so the switch is the worktree's state and
/// not a second registration this test quietly swapped in.
#[test]
fn a_fresh_runner_waits_out_an_inherited_open_breaker_and_then_dispatches() {
    let image = gate_image_or_skip!();
    let mut fx = Fixture::new("inherited-breaker");
    fx.start_flowd(&["merge-feature"]);
    fx.sandbox_set(&image, &[ALLOWED_HOST, DOWNLOAD_HOST], true);
    fx.register_vendor("fail-once", None);
    fx.register_flow();
    fx.add_feature("probe");

    let policy = "stub,!failover-after=1;open=15;backoff=0";
    // `--cooldown 1` only so the wait under test is the breaker's own and not
    // the abandoned-attempt cooldown on top of it; the breaker's `open=15` is
    // what the second runner must sit out.
    let bounded: &[&str] = &[
        "--idle-timeout",
        "2",
        "--cooldown",
        "1",
        "--timeout",
        "600",
        "--work-timeout",
        "900",
    ];
    let mut first_args = vec!["--limit", "1"];
    first_args.extend_from_slice(bounded);
    let first = fx.run(policy, &first_args);
    let first_text = combined(&first);
    let opened = fx
        .breaker_json()
        .get("stub")
        .and_then(|s| s.get("open_until"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    assert!(
        opened > now_secs(),
        "the first runner must leave the breaker open for the second to inherit:\n{}",
        first_text
    );

    // A fresh process: nothing of the first runner's in-memory state survives,
    // so everything it must honour comes off disk.
    let mut second_args = vec!["--merge", "--limit", "1", "--max-idle", "60"];
    second_args.extend_from_slice(bounded);
    let second = fx.run(policy, &second_args);
    let second_text = combined(&second);
    assert!(
        second.status.success(),
        "the fresh runner must get the work done once the breaker closes:\n{}",
        second_text
    );
    assert!(
        second_text
            .contains("[run] every vendor in the policy is out — dispatch paused, nothing parked"),
        "the fresh runner must hold off while the breaker it inherited is open:\n{}",
        second_text
    );
    assert!(
        second_text.contains("[run] dispatching probe"),
        "and it must dispatch once the breaker closes, not stay parked forever:\n{}",
        second_text
    );

    let probe = fx.probe_from_trunk();
    assert_eq!(probe_field(&probe, "dockerenv"), "yes", "{}", probe);
    assert_eq!(
        probe_field(&probe, "allowed"),
        "200",
        "the recovered dispatch must have run with egress:\n{}",
        probe
    );
    let db = fx.load_db();
    assert_eq!(
        db.features["probe"].status,
        forge_core::FeatureStatus::Merged,
        "the inherited breaker must delay the unit, never lose it"
    );
}

// --- The second finding, (3): a running loop and a changed sandbox ---

/// The 13:15 finding's third requirement: the operator re-ran canon's
/// `sandbox set` and the running `workctl run` was believed to have kept its
/// startup sandbox and proxy allow-list until it was restarted.
///
/// Driven as the operator's situation, not as a unit test of the reload: the
/// loop is started with a sandbox that does **not** name
/// `static.crates.io`, and is observed to be running and idle (its own "no
/// ready work" line) before anything changes. Only then is the sandbox
/// replaced with one that does name it, and the work added. The dispatch that
/// follows must have run under the *new* sandbox — proven from inside the
/// container, which could reach `static.crates.io` only if the proxy the
/// dispatch got was provisioned for the stored host set and not for the one
/// at startup.
#[test]
fn a_running_loop_dispatches_with_the_sandbox_stored_now_not_the_one_it_started_with() {
    let image = gate_image_or_skip!();
    let mut fx = Fixture::new("sandbox-reload");
    fx.start_flowd(&["merge-feature"]);
    // Startup sandbox: the index only. `static.crates.io` is refused.
    fx.sandbox_set(&image, &[ALLOWED_HOST], true);
    fx.register_vendor("work", Some(DOWNLOAD_HOST));
    fx.register_flow();

    let log_path = fx.root.join("run.log");
    let log = std::fs::File::create(&log_path).unwrap();
    let mut child = fx
        .run_cmd(
            "stub",
            &[
                "--merge",
                "--limit",
                "1",
                "--idle-timeout",
                "1",
                "--max-idle",
                "120",
                "--timeout",
                "600",
                "--work-timeout",
                "900",
            ],
        )
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .expect("workctl run must be runnable");

    // Wait until the loop is demonstrably running with nothing to do. Until
    // this line appears, a later dispatch could not be said to have outlived
    // a configuration change.
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let text = std::fs::read_to_string(&log_path).unwrap_or_default();
        if text.contains("[run] no ready work") {
            break;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the loop never reported itself idle:\n{}", text);
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    // Now change the stored sandbox under the running loop, and give it work.
    fx.sandbox_set(&image, &[ALLOWED_HOST, DOWNLOAD_HOST], true);
    fx.add_feature("probe");

    let out = child.wait_with_output().expect("the loop must exit");
    let text = format!(
        "{}\n--- log ---\n{}",
        combined(&out),
        std::fs::read_to_string(&log_path).unwrap_or_default()
    );
    assert!(
        out.status.success() || text.contains("[run] dispatching probe"),
        "the loop must pick up the work it was given while running:\n{}",
        text
    );

    let probe = fx.probe_from_trunk();
    assert_eq!(
        probe_field(&probe, "probe_host"),
        DOWNLOAD_HOST,
        "the stub must have probed the host the second sandbox added:\n{}",
        probe
    );
    assert_eq!(
        probe_field(&probe, "probe_rc"),
        "0",
        "the dispatch must have run under the sandbox stored now — the one that \
         names {} — not the one the loop started with, which would have been \
         refused 403 here:\n{}\n{}",
        DOWNLOAD_HOST,
        probe,
        text
    );
    // The status itself is not the point and is not asserted: a CDN root may
    // answer anything. What a three-digit code proves is that the CONNECT
    // tunnel was established at all, which under the startup sandbox it could
    // not have been.
    let answered = probe_field(&probe, "probe_msg");
    assert!(
        answered.len() == 3 && answered.chars().all(|c| c.is_ascii_digit()) && answered != "000",
        "{} must have answered through the re-provisioned proxy, not been refused \
         by it (got {:?}):\n{}",
        DOWNLOAD_HOST,
        answered,
        probe
    );
    // And the proxy never logged a denial for it, so the tunnel was allowed
    // rather than merely retried into something that looked like an answer.
    assert!(
        !text.contains(&format!("{} is not an egress host", DOWNLOAD_HOST)),
        "the re-provisioned proxy must not have refused {}:\n{}",
        DOWNLOAD_HOST,
        text
    );
}

// --- The second finding, (2): what `sandbox set` takes away ---

/// A `sandbox set` that omits `--egress-host` and `--cargo-registry` replaces
/// the whole sandbox, as it always has — but it now says so, names each grant
/// it removed, and prints the flags that would have kept it.
///
/// This is the one test here that needs no container: the defect was in what
/// the command printed, and it is asserted against the real binary's real
/// output. It runs in every lane, including the ones that skip everything
/// above.
#[test]
fn sandbox_set_that_omits_the_build_grants_says_loudly_that_it_removes_them() {
    let fx = Fixture::new("build-grants");
    let stored = fx.sandbox_set("agent:1", &[ALLOWED_HOST, DOWNLOAD_HOST], true);
    assert!(
        stored.contains(ALLOWED_HOST) && stored.contains("Cargo registry"),
        "the first set must store both grants:\n{}",
        stored
    );

    // Canon's own command, minus the two build flags — the 13:15 state.
    let again = fx.sandbox_set("agent:1", &[], false);
    assert!(
        again.contains("REMOVES build access"),
        "the removal must be announced, not silent:\n{}",
        again
    );
    assert!(
        again.contains(ALLOWED_HOST) && again.contains(DOWNLOAD_HOST),
        "it must name every egress host it removed:\n{}",
        again
    );
    assert!(
        again.contains("403 from the egress proxy"),
        "and say what the agent will now see:\n{}",
        again
    );
    assert!(
        again.contains("--egress-host index.crates.io --egress-host static.crates.io"),
        "and print the flags that would have kept them:\n{}",
        again
    );
    assert!(
        again.contains("cargo registry removed") && again.contains("--cargo-registry"),
        "the cargo registry is the other half of the same loss:\n{}",
        again
    );

    // The store really is empty of both now — the notice is a warning, not a
    // refusal, and `set` still means replace.
    let shown = fx.workctl_setup(&["sandbox", "show"]);
    assert!(
        !shown.contains(ALLOWED_HOST) && !shown.contains("Cargo registry"),
        "sandbox show must agree with what the set said it did:\n{}",
        shown
    );

    // Re-stating them is the fix the notice names, and it says nothing.
    let restored = fx.sandbox_set("agent:1", &[ALLOWED_HOST, DOWNLOAD_HOST], true);
    assert!(
        !restored.contains("REMOVES build access"),
        "a set that keeps both grants must say nothing about removing them:\n{}",
        restored
    );
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_5c41b0d7() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.contains("forge")
            && !name_str.contains("workctl")
            && !name_str.contains("trunk")
            && !name_str.contains("wl-gate")
        {
            continue;
        }

        let mut belongs_to_us = false;
        let mut has_pid = false;
        let mut all_pids_dead = true;

        for part in name_str.split(|c: char| !c.is_ascii_digit()) {
            if part.is_empty() {
                continue;
            }
            if let Ok(pid) = part.parse::<u32>() {
                has_pid = true;
                if pid == std::process::id() {
                    belongs_to_us = true;
                }
                #[cfg(unix)]
                if pid > 1 && std::path::Path::new(&format!("/proc/{pid}")).exists() {
                    all_pids_dead = false;
                }
            }
        }
        if has_pid && !belongs_to_us && all_pids_dead {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}
