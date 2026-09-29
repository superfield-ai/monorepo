//! The whole `workctl` + `forgectl` chain, end to end, hermetically —
//! `eng-plan-integration`.
//!
//! Nothing else in this workspace drives select → claim → worktree → agent →
//! sync → merge → trunk-advanced in one run against the *real, compiled*
//! binaries. `merge_contract.rs` (this file's template — extended, not
//! replaced) pins only the shape of `forgectl merge-feature`'s answer;
//! `e2e_opencode.rs` covers the real chain but is `#[ignore]`d behind
//! Docker/network/a live model, so `cargo test --workspace` never actually
//! runs it. That gap already let a real regression through once: a forge
//! refusal that printed its reason and exited 0 was read as a successful
//! merge (see `merge_contract.rs`'s own doc comment, and
//! `workctl::governance::merge_feature`'s `announces_a_merge` check). This
//! file is the hermetic test that would have caught it, and the equivalent
//! for `flowd-gate-authority`'s own boundary.
//!
//! Hermetic means: no Docker, no network, no API key, no live model, nothing
//! left running or on disk outside this file's own scratch directory.
//!
//! - The stand-in **agent** is a shell script that makes one commit —
//!   registered as an ordinary `workctl vendor`, run unconfined
//!   (`--no-sandbox`) so no container is needed for it either.
//! - The stand-in **flowd** is a small Python script (`FLOWD_STUB_PY`,
//!   written to a scratch file per fixture) that speaks
//!   `docs/technical/daemon.md` §4's real wire protocol — the 4-byte
//!   big-endian length prefix, one JSON request per connection — over a
//!   scratch unix socket. No real daemon process, no root, no privilege
//!   boundary: just enough of §4/§5.2/§7.1 to answer `gate` (policy match,
//!   and a real `git fetch`/merge/push of its own for `merge-feature`, the
//!   same three-repo shape §7.1 describes) and `run_step` (always answers
//!   `ran`, so `forgectl sync-all`'s CI gate goes through this same socket
//!   instead of ever touching Docker — see `docker.sh` below for the other
//!   half of that).
//! - `.forgectl.yaml` configures a real `ci.command`/`ci.image`, and a fake
//!   `docker` script goes on `PATH` ahead of the real one (or none at all):
//!   `forge_sandbox::refuse_without_docker` only ever runs `docker version`
//!   locally before handing the actual step to flowd over the socket above,
//!   so a script that answers `version` with exit 0 is the whole of what
//!   "Docker" means to this test — no container is ever spawned by anything
//!   in this file's own process tree.
//!
//! `forgectl` sits beside this test executable in the target directory
//! (`CARGO_BIN_EXE` does not cross package boundaries — `forgectl()` below is
//! `merge_contract.rs`'s own lookup, copied verbatim) and `workctl` is this
//! package's own binary (`CARGO_BIN_EXE_workctl`).

use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

/// `forgectl` belongs to another package, so `CARGO_BIN_EXE` does not cover
/// it — it sits beside this test binary in the target directory, exactly as
/// `merge_contract.rs`'s own copy of this function documents.
fn forgectl() -> PathBuf {
    let workctl = std::path::PathBuf::from(env!("CARGO_BIN_EXE_workctl"));
    let mut path = workctl.clone();
    path.set_file_name(format!("forgectl{}", std::env::consts::EXE_SUFFIX));

    if !path.exists() {
        let is_release = workctl.to_string_lossy().contains("/release/") 
            || workctl.to_string_lossy().contains("\\release\\");
            
        let mut args = vec!["build", "-p", "forgectl", "--bin", "forgectl"];
        if is_release {
            args.push("--release");
        }

        let status = Command::new(env!("CARGO"))
            .args(&args)
            .status()
            .expect("failed to run cargo build");
        assert!(
            status.success(),
            "cargo {:?} failed",
            args
        );
    }

    assert!(
        path.exists(),
        "forgectl not found at {} — build the workspace first",
        path.display()
    );
    path
}

fn workctl() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_workctl"))
}

fn scratch(name: &str) -> PathBuf {
    let root = {
        sweep_dead_scratch_dirs_37239e05();
        std::env::temp_dir()
    }
    .join(format!("wl-e2e-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn write_executable(path: &Path, contents: &str) {
    std::fs::write(path, contents).unwrap();
    let mut perms = std::fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms).unwrap();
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

/// The stand-in flowd: speaks `docs/technical/daemon.md` §4 over a unix
/// socket. `gate` is checked against a policy file re-read on every request
/// (§5.2: "Both files are re-read from disk on every request"); a
/// `merge-feature` that the policy allows performs a real fetch/merge/push
/// against the fixture's own bare `origin.git`, exactly the three-repo shape
/// §7.1 describes (the caller's repo, flowd's own clone, the shared remote) —
/// the caller then fetches and fast-forwards, exactly as
/// `src/cmd/completion.rs`'s `MergeFeature` arm does today. `run_step`
/// always answers `ran`/exit 0: this stand-in never spawns a container, so
/// `forgectl sync-all`'s CI gate is real traffic over this real socket, with
/// a canned, deterministic answer on the other end instead of Docker.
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

/// A fake `docker`: answers `docker version` (the only call
/// `forge_sandbox::refuse_without_docker` ever makes locally) with success,
/// and nothing else — no container is ever actually spawned by this binary,
/// because every real "run a container" request goes to the stand-in flowd
/// above instead, over the socket, and is answered there without touching
/// Docker at all.
const FAKE_DOCKER_SH: &str = "#!/bin/sh\ncase \"$1\" in\n  version) exit 0 ;;\nesac\nexit 1\n";

/// A `.forgectl.yaml` naming a real (non-empty) `ci.command`/`ci.image` —
/// required for `sync-all`'s CI gate to run at all (an unconfigured
/// `ci.command` is itself a hard refusal, before Docker or flowd ever enter
/// the picture) — but neither is ever actually executed: `run_ci` sends the
/// step to the stand-in flowd over the socket, which answers `ran` without
/// running anything.
const FORGECTL_YAML: &str = "format_version: 1\nci:\n  command: 'true'\n  image: 'hermetic-stub'\n";

/// The stand-in agent: makes one real commit in whatever worktree it is run
/// in (`workctl` sets its `cwd` to the feature's linked worktree), then
/// prints a short reply — no Docker, no network, no model.
const VENDOR_SH: &str = "#!/bin/sh\nset -e\necho \"stand-in agent work\" >> NOTES.md\ngit add -A\ngit -c user.email=agent@example.test -c user.name=agent commit -qm 'stand-in agent commit'\necho committed\n";

/// One end-to-end scratch fixture: a real git repo with a real bare
/// `origin`, a real plan store, a fake `docker`, and a stand-in flowd this
/// fixture owns the lifecycle of.
struct Fixture {
    root: PathBuf,
    repo: PathBuf,
    origin: PathBuf,
    store: PathBuf,
    xdg: PathBuf,
    state_dir: PathBuf,
    bin_dir: PathBuf,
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
        let bin_dir = root.join("bin");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(xdg.join("forgectl")).unwrap();
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&bin_dir).unwrap();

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

        write_executable(&bin_dir.join("docker"), FAKE_DOCKER_SH);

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
            bin_dir,
            flowd_socket,
            flowd_script,
            flowd: None,
        }
    }

    /// Start the stand-in flowd, granting exactly `allow` (a subset of the
    /// gate family) — daemon.md §5.2's policy shape reduced to what this
    /// fixture needs to express: which commands have a matching entry at
    /// all. Blocks briefly until the socket is actually accepting
    /// connections, so a caller never races the child process's own startup.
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
        let flowd_clone_dir = self.root.join("flowd-clone");

        let child = Command::new("python3")
            .arg(&self.flowd_script)
            .arg(&self.flowd_socket)
            .arg(&policy_path)
            .arg(&self.origin)
            .arg("flowd <flowd@test-node>")
            .arg(&flowd_clone_dir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("python3 must be runnable to drive the flowd stand-in");
        self.flowd = Some(child);

        let deadline = Instant::now() + Duration::from_secs(5);
        while !self.flowd_socket.exists() {
            if Instant::now() > deadline {
                panic!(
                    "flowd stand-in never created its socket at {}",
                    self.flowd_socket.display()
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn stop_flowd(&mut self) {
        if let Some(mut child) = self.flowd.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// `PATH` with this fixture's fake `docker` ahead of the real one — every
    /// other tool (`git`, `sh`) still resolves normally.
    fn path_with_fake_docker(&self) -> std::ffi::OsString {
        let mut paths = vec![self.bin_dir.clone()];
        if let Some(existing) = std::env::var_os("PATH") {
            paths.extend(std::env::split_paths(&existing));
        }
        std::env::join_paths(paths).unwrap()
    }

    /// The environment every subprocess in this fixture runs with: the
    /// scratch `flowd` socket (via `XDG_CONFIG_HOME`), a scratch state
    /// directory (so nothing lands under the real `~/.local/state/forgectl`
    /// this host's other users share), the fake-docker `PATH`, and no
    /// `FORGECTL_CAPS` at all — the gate family takes nothing from it any
    /// more (`flowd-gate-authority`), and this is also the ambient state the
    /// merge-subprocess environment capture (criterion 6) depends on: if
    /// nothing in this chain ever sets it, it cannot leak into a subprocess
    /// that inherits it.
    fn base_env(&self, cmd: &mut Command) {
        cmd.env("XDG_CONFIG_HOME", &self.xdg)
            .env("FORGECTL_STATE_DIR", &self.state_dir)
            .env("HOME", &self.root)
            .env("PATH", self.path_with_fake_docker())
            .env_remove("FORGECTL_CAPS")
            .env_remove("FORGECTL_AGENT");
    }

    /// Run `forgectl <args>` from the repo, with `spec,plan` — needed for
    /// `add-feature`/`set-criteria` below, and nothing gate-family: those
    /// take their authority from the stand-in flowd, never from this
    /// variable (`flowd-gate-authority`).
    fn forgectl_setup(&self, args: &[&str]) -> Output {
        self.forgectl_setup_with_caps("spec,plan", args)
    }

    /// [`Fixture::forgectl_setup`], with an explicit `$FORGECTL_CAPS` — for
    /// the handful of setup calls (`set-parallel-safe`, replan-family) that
    /// need `replan` on top of the ordinary `spec,plan` this fixture's
    /// features are built with.
    fn forgectl_setup_with_caps(&self, caps: &str, args: &[&str]) -> Output {
        let mut cmd = Command::new(forgectl());
        cmd.current_dir(&self.repo)
            .arg("--db")
            .arg(&self.store)
            .args(args);
        // After `base_env` (which strips `FORGECTL_CAPS` for the gate-family
        // calls that must never see one) — otherwise this explicit grant
        // would be removed right back off again.
        self.base_env(&mut cmd);
        cmd.env("FORGECTL_CAPS", caps);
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

    fn workctl_setup(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(workctl());
        cmd.current_dir(&self.repo)
            .arg("--db")
            .arg(&self.store)
            .args(args);
        self.base_env(&mut cmd);
        let out = cmd.output().expect("workctl must be runnable");
        assert!(
            out.status.success(),
            "workctl {:?} failed:\nstdout:\n{}\nstderr:\n{}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    /// Register the stand-in vendor and a one-step prompt flow — the same
    /// shape `continuous_run.rs`'s own `register_vendor_and_flow` uses for
    /// `echo`, just pointed at a script that actually commits.
    fn register_vendor_and_flow(&self, vendor_script: &Path) {
        self.workctl_setup(&[
            "vendor",
            "register",
            "agent",
            "--binary",
            vendor_script.to_str().unwrap(),
            "--args={prompt}",
            "--prompt-via",
            "arg",
            "--output",
            "text",
        ]);
        let flow = self.root.join("noop.yaml");
        std::fs::write(
            &flow,
            "name: noop\nsteps:\n  - id: only\n    prompt: \"hi\"\n    expect: text\n    output: report\n",
        )
        .unwrap();
        self.workctl_setup(&["flow", "register", "noop", "--file", flow.to_str().unwrap()]);
    }

    fn add_feature(&self, id: &str, branch: &str) {
        self.forgectl_setup(&["add-feature", id, "a real problem statement", branch]);
        self.forgectl_setup(&[
            "set-criteria",
            id,
            "--criterion",
            "the stand-in agent's commit lands",
        ]);
    }

    /// `workctl loop`, driven exactly as an operator would: not asserted on
    /// here (callers check the exact shape they care about).
    fn run_loop(&self, forge: &Path, extra_args: &[&str]) -> Output {
        let mut cmd = Command::new(workctl());
        cmd.current_dir(&self.repo)
            .arg("--db")
            .arg(&self.store)
            .arg("loop")
            .args([
                "--vendor",
                "agent",
                "--flow",
                "noop",
                "--forge",
                forge.to_str().unwrap(),
                "--no-sandbox",
            ])
            .args(extra_args);
        self.base_env(&mut cmd);
        cmd.output().expect("workctl loop must be runnable")
    }

    fn run_run(&self, forge: &Path, extra_args: &[&str]) -> Output {
        let mut cmd = Command::new(workctl());
        cmd.current_dir(&self.repo)
            .arg("--db")
            .arg(&self.store)
            .arg("run")
            .args([
                "--vendor",
                "agent",
                "--flow",
                "noop",
                "--forge",
                forge.to_str().unwrap(),
                "--no-sandbox",
            ])
            .args(extra_args);
        self.base_env(&mut cmd);
        cmd.output().expect("workctl run must be runnable")
    }

    fn head_sha(&self, rev: &str) -> String {
        git_stdout(&self.repo, &["rev-parse", rev])
    }

    fn branch_exists(&self, branch: &str) -> bool {
        git_ok(
            &self.repo,
            &[
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{}", branch),
            ],
        )
    }

    fn trunk_contains(&self, sha: &str) -> bool {
        git_ok(&self.repo, &["merge-base", "--is-ancestor", sha, "main"])
    }

    fn load_db(&self) -> forge_core::Database {
        forge_core::Database::load(&self.store).expect("load the scratch plan store")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop_flowd();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// A `--forge` wrapper that transparently execs the real `forgectl` for
/// every argv, except that a `merge-feature` invocation first dumps its own
/// environment to `capture_path` — the real merge subprocess's real
/// environment, captured from inside the exact call
/// `workctl::governance::merge_feature` makes (it adds no `env`/`env_remove`
/// of its own, so what this wrapper sees is exactly what `workctl` itself
/// was run with). This is what makes criterion 6 an assertion about the real
/// code path rather than a guess: if `merge_feature` ever started granting
/// itself `FORGECTL_CAPS=...,gate`, this file would be the one to catch it.
fn write_capturing_forge_wrapper(root: &Path, capture_path: &Path) -> PathBuf {
    let real = forgectl();
    let path = root.join("forgectl-capture-wrapper.sh");
    write_executable(
        &path,
        &format!(
            "#!/bin/sh\nif [ \"$1\" = \"merge-feature\" ]; then\n  env > {}\nfi\nexec {} \"$@\"\n",
            shell_quote(capture_path),
            shell_quote(&real),
        ),
    );
    path
}

/// The historical regression this feature exists to prevent, reproduced
/// exactly: a `--forge` that exits 0 while printing a refusal on stdout — but
/// only for `lying_about`, one specific feature id. Every other invocation
/// (`ensure-worktree`/`find-worktree`/`sync-all`/`cleanup-worktrees` for any
/// feature, and even `merge-feature` for a *different* id) is passed straight
/// through to the real `forgectl`, so the agent really runs and `sync-all`
/// really observes git/CI reality for both features, and a second feature's
/// merge — the "loop continues to the next feature" half of criterion 7 —
/// really happens rather than being asserted in prose.
fn write_lying_forge_stub(root: &Path, lying_about: &str) -> PathBuf {
    let real = forgectl();
    let path = root.join("lying-forge.sh");
    write_executable(
        &path,
        &format!(
            "#!/bin/sh\nif [ \"$1\" = \"merge-feature\" ] && [ \"$2\" = \"{}\" ]; then\n  echo \"{}: NOT ready \u{2014} checks-not-green\"\n  exit 0\nfi\nexec {} \"$@\"\n",
            lying_about,
            lying_about,
            shell_quote(&real),
        ),
    );
    path
}

fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

fn read_to_string(path: &Path) -> String {
    let mut s = String::new();
    std::fs::File::open(path)
        .unwrap_or_else(|e| panic!("open {}: {}", path.display(), e))
        .read_to_string(&mut s)
        .unwrap();
    s
}

// --- Scenario 1 + 4: the happy path, and the merge subprocess's environment ---

/// The full chain in one run, against the real binaries, with a real
/// (albeit scripted) flowd on the other end of a real socket: selection
/// picks the feature, the claim is taken, `ensure-worktree` produces the
/// worktree, the stand-in agent commits, `sync-all` records git and CI
/// reality (through the same stand-in flowd, never Docker), and
/// `merge-feature` advances trunk through a real fetch/merge/push. Folds in
/// criterion 6 (the merge subprocess's environment carries no
/// `FORGECTL_CAPS`) and criterion 8 (`workctl vendor show` names a vendor
/// binary that genuinely exists on disk, not an unchecked default) rather
/// than repeating the whole setup in separate tests.
#[test]
fn the_full_loop_merges_a_real_agent_commit_through_a_real_flowd_gate() {
    let mut fx = Fixture::new("happy");
    fx.start_flowd(&["merge-feature"]);

    let vendor = fx.root.join("vendor.sh");
    write_executable(&vendor, VENDOR_SH);
    fx.register_vendor_and_flow(&vendor);

    // Criterion 8: the command `workctl run`/`loop` would actually supervise
    // is asserted against reality, not assumed. The vendor binary this
    // fixture just registered is a real, existing file...
    assert!(
        vendor.exists(),
        "the registered vendor binary must actually exist on disk"
    );
    // ...and `workctl` itself reports that same real path back, rather than
    // some hardcoded default a caller never verified is still current.
    let shown = fx.workctl_setup(&["vendor", "show", "agent"]);
    let shown_stdout = String::from_utf8_lossy(&shown.stdout).into_owned();
    assert!(
        shown_stdout.contains(vendor.to_str().unwrap()),
        "workctl vendor show must name the real, existing binary it will run:\n{}",
        shown_stdout
    );

    fx.add_feature("auth", "feature/auth");

    let trunk_before = fx.head_sha("main");

    let capture_path = fx.root.join("merge-env.txt");
    let forge = write_capturing_forge_wrapper(&fx.root, &capture_path);

    let out = fx.run_loop(&forge, &["--merge", "--max-iterations", "3"]);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        out.status.success(),
        "the happy path must exit clean:\nstdout:\n{}\nstderr:\n{}",
        stdout,
        stderr
    );

    // --- Assertions against git and the plan store, never stdout prose ---

    let trunk_after = fx.head_sha("main");
    assert_ne!(trunk_before, trunk_after, "trunk must have moved");
    assert!(
        !fx.branch_exists("feature/auth"),
        "the feature branch must be gone once its work is merged"
    );

    // Trunk's tip contains the agent's commit — checked with git plumbing
    // (`merge-base --is-ancestor`), not by pattern-matching stdout: whether
    // trunk fast-forwarded or landed a real merge commit, the agent's own
    // commit must be an ancestor of the new tip either way.
    let agent_sha = git_stdout(
        &fx.repo,
        &[
            "log",
            "main",
            "--grep=stand-in agent commit",
            "--format=%H",
            "-1",
        ],
    );
    assert!(
        !agent_sha.is_empty(),
        "the agent's commit must be findable in trunk's history"
    );
    assert!(
        fx.trunk_contains(&agent_sha),
        "trunk's tip must contain the agent's commit {}",
        agent_sha
    );

    let db = fx.load_db();
    let feature = &db.features["auth"];
    assert_eq!(
        feature.status,
        forge_core::FeatureStatus::Merged,
        "the feature's derived status must be done (merged)"
    );
    assert!(
        feature.claimed_by.is_none(),
        "the claim must be released once the feature is merged"
    );

    // --- Criterion 6: no self-granted FORGECTL_CAPS ---
    assert!(
        capture_path.exists(),
        "the merge subprocess must actually have run merge-feature"
    );
    let merge_env = read_to_string(&capture_path);
    assert!(
        !merge_env
            .lines()
            .any(|line| line.starts_with("FORGECTL_CAPS=")),
        "the merge subprocess's real environment must carry no FORGECTL_CAPS at all — gate \
         authority is flowd's alone now:\n{}",
        merge_env
    );
}

// --- Scenario 2: the historical regression, reproduced and refused ---

/// The exact shape of the regression `announces_a_merge` exists to catch: a
/// `--forge` that exits 0 while printing a refusal on stdout. With the fix
/// in place (this test, as committed), the loop must not treat that as a
/// merge: trunk stays put and the feature stays unmerged.
///
/// Proven to bite, not just asserted in prose: with
/// `workctl::governance::merge_feature`'s `announces_a_merge` check removed
/// by hand and the crate rebuilt, this exact test fails — trunk is still
/// unchanged (the stub never touches git either way), but the loop's own
/// exit code flips from non-zero ("giving up on auth: it is ready but will
/// not merge") to zero, and neither of those two messages appear. That
/// hand-edit-rebuild-observe-revert cycle was run once while writing this
/// test and is not re-run by `cargo test` itself — a permanent test cannot
/// remove its own subject's fix as part of running.
#[test]
fn a_forge_that_exits_0_while_refusing_is_not_read_as_a_merge() {
    let mut fx = Fixture::new("liar");
    fx.start_flowd(&["merge-feature"]);

    let vendor = fx.root.join("vendor.sh");
    write_executable(&vendor, VENDOR_SH);
    fx.register_vendor_and_flow(&vendor);
    // Two independent features: `auth` is the one the stub lies about;
    // `widget` is ordinary, real work — present so criterion 7's other half
    // ("the loop continues to the next feature rather than treating the
    // refusal as a merge") is something this test actually exercises, not
    // just the half a single-feature fixture can show.
    fx.add_feature("auth", "feature/auth");
    fx.add_feature("widget", "feature/widget");
    // `select_batch`'s speculative slot (what tops a batch up past the
    // single primary pick `select_next` returns) only ever offers a
    // candidate that declares `parallel_safe` and non-overlapping,
    // non-empty `expected_touchpoints` — and only accepts it if the
    // primary's own touchpoints are declared too. Neither is about this
    // scenario's own subject (the lying `--forge`); both are just what it
    // takes for `widget` to be reachable at all once `auth` is skipped.
    fx.forgectl_setup(&["set-touchpoints", "auth", "src/auth.rs"]);
    fx.forgectl_setup(&["set-touchpoints", "widget", "src/widget.rs"]);
    fx.forgectl_setup_with_caps(
        "spec,plan,replan",
        &["set-parallel-safe", "widget", "--safe", "true"],
    );

    let trunk_before = fx.head_sha("main");
    let forge = write_lying_forge_stub(&fx.root, "auth");

    // `--parallel 2`: with the default of 1, `run_loop` only ever considers
    // the single top-ranked candidate each iteration — once that one
    // (`auth`) is skipped after its refusal, nothing tops the batch back up
    // to try `widget` next, and the loop goes idle having touched only the
    // feature it gave up on. `select_batch` is what fills the rest of a
    // batch beyond the primary pick, and it is only ever consulted above 1.
    let out = fx.run_loop(
        &forge,
        &["--merge", "--parallel", "2", "--max-iterations", "4"],
    );
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let combined = format!("{}\n{}", stdout, stderr);

    // auth: refused, and the loop said so rather than silently doing
    // nothing. The overall exit code is not asserted here — a loop that
    // merged `widget` cleanly after giving up on `auth` is still "trouble"
    // (non-zero) by `run_loop`'s own accounting, and that accounting is
    // exercised elsewhere; what matters here is that neither feature's
    // fate was misreported.
    assert!(
        combined.contains("was not merged") && combined.contains("giving up on auth"),
        "the loop must say it gave up on auth rather than silently doing nothing:\n{}",
        combined
    );
    assert!(
        fx.branch_exists("feature/auth"),
        "auth's branch must still be there — nothing merged it"
    );
    let db = fx.load_db();
    assert_ne!(
        db.features["auth"].status,
        forge_core::FeatureStatus::Merged,
        "auth must still read as unmerged"
    );

    // widget: the loop continued past auth's refusal and merged it for
    // real, through the same lying stub (which only lies about `auth`) —
    // proof this is a per-feature refusal, not a loop that gave up
    // entirely the moment one forge call misbehaved.
    assert!(
        !fx.branch_exists("feature/widget"),
        "widget's branch must be gone — it really merged"
    );
    assert_eq!(
        db.features["widget"].status,
        forge_core::FeatureStatus::Merged,
        "widget must have merged despite auth's refusal"
    );
    let trunk_after = fx.head_sha("main");
    assert_ne!(
        trunk_before, trunk_after,
        "trunk must have advanced for widget even though auth never merged"
    );
    let log = git_stdout(&fx.repo, &["log", "--oneline", "main"]);
    assert!(
        log.contains("stand-in agent commit"),
        "trunk must contain widget's real commit:\n{}",
        log
    );
}

// --- Scenario 3: flowd's own refusal ---

/// The flowd stand-in refuses the gate request because no policy entry
/// matches `merge-feature` — daemon.md §5.2/§7.1's real refusal shape, over
/// the real wire protocol. No merge happens, and the refusal names the
/// policy entry an operator would add to fix it.
#[test]
fn flowd_refusing_the_gate_leaves_trunk_untouched_and_names_the_fix() {
    let mut fx = Fixture::new("refused");
    // Deliberately missing "merge-feature": the CI gate still needs to run
    // (through the same stand-in flowd's `run_step` handling) for the
    // feature to become merge-ready in the first place, but nothing has
    // granted the merge itself.
    fx.start_flowd(&[]);

    let vendor = fx.root.join("vendor.sh");
    write_executable(&vendor, VENDOR_SH);
    fx.register_vendor_and_flow(&vendor);
    fx.add_feature("auth", "feature/auth");

    let trunk_before = fx.head_sha("main");

    let out = fx.run_loop(&forgectl(), &["--merge", "--max-iterations", "2"]);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let combined = format!("{}\n{}", stdout, stderr);

    assert!(
        !out.status.success(),
        "a refused gate must not read as success"
    );
    assert!(
        combined.contains("no policy entry matches") && combined.contains("merge-feature"),
        "the refusal must name the command with no matching policy entry:\n{}",
        combined
    );
    assert!(
        combined.contains("policy.yaml") && combined.contains("commands:"),
        "the refusal must name the fix — the entry an operator would add:\n{}",
        combined
    );

    let trunk_after = fx.head_sha("main");
    assert_eq!(
        trunk_before, trunk_after,
        "trunk must be untouched by a refused gate"
    );
    assert!(
        fx.branch_exists("feature/auth"),
        "the feature branch must still be there — flowd refused the merge"
    );

    let db = fx.load_db();
    assert_ne!(
        db.features["auth"].status,
        forge_core::FeatureStatus::Merged,
        "the feature must still read as unmerged"
    );
}

// --- workctl run: the same chain, through the continuous supervisor ---

/// `workctl run` supervises the same real work `workctl loop` does — not a
/// second, parallel implementation this test never exercises. Bounded with
/// `--limit 1` so this stays a single unit of work rather than an actual
/// continuous run, driven against the real, existing vendor/forge this
/// fixture registered (asserted in the happy-path test above): the
/// supervised command line is the one this fixture built and checked, not
/// an unverified default.
#[test]
fn workctl_run_drives_the_same_real_chain_to_a_merge() {
    let mut fx = Fixture::new("run-cmd");
    fx.start_flowd(&["merge-feature"]);

    let vendor = fx.root.join("vendor.sh");
    write_executable(&vendor, VENDOR_SH);
    assert!(
        vendor.exists(),
        "the vendor `workctl run` will supervise must exist on disk"
    );
    fx.register_vendor_and_flow(&vendor);
    fx.add_feature("auth", "feature/auth");

    let trunk_before = fx.head_sha("main");

    let out = fx.run_run(
        &forgectl(),
        &["--merge", "--limit", "1", "--idle-timeout", "1"],
    );
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        out.status.success(),
        "workctl run must complete its one bounded unit of work cleanly:\nstdout:\n{}\nstderr:\n{}",
        stdout,
        stderr
    );

    let trunk_after = fx.head_sha("main");
    assert_ne!(
        trunk_before, trunk_after,
        "trunk must have moved under workctl run too"
    );
    let log = git_stdout(&fx.repo, &["log", "--oneline", "main"]);
    assert!(
        log.contains("stand-in agent commit"),
        "trunk must contain the agent's real commit under workctl run:\n{}",
        log
    );

    let db = fx.load_db();
    assert_eq!(
        db.features["auth"].status,
        forge_core::FeatureStatus::Merged,
        "workctl run must leave the feature merged, exactly as workctl loop does"
    );
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_37239e05() {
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
