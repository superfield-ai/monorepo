//! `forgectl ci-exec` as a caller over ssh meets it: the real binary, a repository
//! with no plan store anywhere near it, and the step definition on stdin.
//!
//! The library tests in `forge_ci::exec` already cover what the executor does.
//! What only the process can show is the property the whole command exists for
//! — that it answers **without a plan**. So every test here runs in a scratch
//! git repository that has never been `forgectl`-managed, and asserts afterwards
//! that none appeared: `git rev-parse` for the tree, a directory listing for
//! the store. A library call cannot make that claim, because the decision it
//! rests on is the position of one arm inside `run()`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// From `forge_core::exit`: 6 is a refusal — checked, said no, did nothing.
/// Repeated as a literal because 6 is the part a dispatcher depends on.
const REFUSED: i32 = 6;

/// A real, in-process flowd on a scratch socket, for a spawned `forgectl`
/// subprocess to reach — see [`Node`]'s doc comment.
fn start_scratch_flowd() -> PathBuf {
    let dir = {
        sweep_dead_scratch_dirs_81966172();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-ci-exec-test-flowd-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let socket_path = dir.join("flowd.sock");
    let listener = forge_flowd::server::bind(&socket_path).unwrap();
    let roots = forge_flowd::server::ServerRoots {
        run_root: dir.join("run"),
        cache_root: dir.join("cache"),
        log_root: dir.join("log"),
        default_proxy: None,
        egress: None,
        profile: Default::default(),
    };
    let socket_path_for_serve = socket_path.clone();
    std::thread::spawn(move || {
        // `Duration::ZERO` disables `flowd-lazy-spawn`'s idle self-exit
        // (`crate::server::serve`'s own doc comment) — this test double
        // must keep serving for the whole test binary's lifetime.
        forge_flowd::server::serve(
            listener,
            &socket_path_for_serve,
            std::time::Duration::ZERO,
            &roots,
            forge_flowd::server::NodeGrants::default,
            forge_flowd::gate::GateContext::default,
        );
    });
    socket_path
}

/// `ci-exec` confines every step it runs (`ci-runs-unconfined`) and takes no
/// config, so every test in this file that expects a step to actually run
/// must name an image on the command line. `alpine:3` is small and already
/// local wherever this suite has run before — this host is documented to have
/// Docker, so these are real container runs, not stubs.
const TEST_IMAGE: &str = "alpine:3";

fn skip_without_docker() -> bool {
    !Command::new("docker")
        .args(["version", "--format", "{{.Server.Version}}"])
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

fn scratch(name: &str) -> PathBuf {
    let root = {
        sweep_dead_scratch_dirs_81966172();
        std::env::temp_dir()
    }
    .join(format!("forgectl-ci-exec-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn git(dir: &Path, args: &[&str]) -> Output {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git must be runnable");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// A one-commit repository, and the three node-local directories `ci-exec`
/// writes in. Nothing here is a plan store, and nothing creates one.
///
/// `ci-exec` confines every step it runs (`ci-runs-unconfined`), and since
/// `flowd-switch-run-executor` that means sending the run to a real flowd —
/// so every `Node` starts its own, in-process, on a scratch socket, and
/// points a scratch `XDG_CONFIG_HOME` (never this host's own
/// `~/.config/forgectl/`) at it. "Takes no config" (the module doc's
/// description of `ci-exec`) always meant "no plan/`--db`", never "reads
/// nothing from `~/.config/forgectl/config.yaml`" — `node_root`'s
/// `state_dir` fallback already came from there before this feature.
struct Node {
    root: PathBuf,
    xdg_config_home: PathBuf,
}

impl Node {
    fn new(name: &str) -> Node {
        let root = scratch(name);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "."]);
        git(&repo, &["config", "user.email", "t@example.invalid"]);
        git(&repo, &["config", "user.name", "t"]);
        std::fs::write(repo.join("marker.txt"), "committed\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "init"]);

        let socket = start_scratch_flowd();
        let xdg_config_home = root.join("xdg-config");
        let config_dir = xdg_config_home.join("forgectl");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(
            config_dir.join("config.yaml"),
            format!("flowd:\n  socket: {}\n", socket.display()),
        )
        .unwrap();

        Node {
            root,
            xdg_config_home,
        }
    }

    fn repo(&self) -> PathBuf {
        self.root.join("repo")
    }

    fn head(&self) -> String {
        String::from_utf8_lossy(&git(&self.repo(), &["rev-parse", "HEAD"]).stdout)
            .trim()
            .to_string()
    }

    /// The flags a local caller would otherwise get from this node's config.
    /// Named explicitly so the test's temp directory is the only thing touched.
    fn roots(&self) -> Vec<String> {
        vec![
            "--log-root".to_string(),
            self.root.join("logs").display().to_string(),
            "--work-root".to_string(),
            self.root.join("work").display().to_string(),
            "--slot-dir".to_string(),
            self.root.join("slots").display().to_string(),
        ]
    }

    /// Run `forgectl ci-exec …` from inside the repository, with `definition` piped
    /// in on stdin — which is exactly the shape
    /// `ssh node 'cd repo && forgectl ci-exec --sha … --step -' < step.yaml` takes.
    fn ci_exec(&self, definition: &str, extra: &[&str]) -> Output {
        self.ci_exec_env(definition, extra, &[])
    }

    /// [`Node::ci_exec`] with extra environment variables.
    fn ci_exec_env(&self, definition: &str, extra: &[&str], envs: &[(&str, &Path)]) -> Output {
        let mut child = crate::support::forgectl()
            .arg("ci-exec")
            .args(extra)
            .args(self.roots())
            .current_dir(self.repo())
            .env_remove("FORGECTL_CAPS")
            .env_remove("FORGECTL_AGENT")
            .env_remove("FORGECTL_DB")
            .env_remove("FORGECTL_RECEIPT_KEY")
            .envs(envs.iter().copied())
            .env("XDG_CONFIG_HOME", &self.xdg_config_home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the forgectl binary must be runnable");
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(definition.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    /// What this test file exists to assert: no plan store was created, here or
    /// at the sibling path `--db` defaults to.
    fn assert_no_plan_store(&self) {
        for candidate in [
            self.repo().join("plan.yaml"),
            self.root.join("repo.plan"),
            self.root.join("repo.plan.git"),
        ] {
            assert!(
                !candidate.exists(),
                "ci-exec created {}, so it is not stateless",
                candidate.display()
            );
        }
        // `git status` stays empty too: a run that committed anything into the
        // repository would show here. (The store-consulted check lives on the
        // caller, in `assert_never_looked_for_a_plan`, because only the process
        // output can show it.)
        let status = git(&self.repo(), &["status", "--porcelain"]);
        assert!(
            String::from_utf8_lossy(&status.stdout).trim().is_empty(),
            "ci-exec left the repository dirty: {}",
            String::from_utf8_lossy(&status.stdout)
        );
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// The command never went looking for a plan, either.
///
/// `run()` prints `No plan found at <path> — starting from an empty one.` on
/// stderr when it loads the store and finds none there — guarded, not
/// unconditional: `if !forge_core::plan::is_managed(&db_path)` in `src/lib.rs`.
/// So the line's absence only means something in a repository that has never
/// been managed, which every test in this file uses (see [`Node::new`]) and
/// which is a precondition of this check rather than a convenience. Given that,
/// a command that reached the load would print it, `ci-exec` is answered above
/// the load and does not — and that absence is the only externally visible
/// proof of *where* the arm sits, which no library test can give.
fn assert_never_looked_for_a_plan(out: &Output) {
    assert!(
        !stderr(out).contains("No plan found"),
        "ci-exec reached the store load: {}",
        stderr(out)
    );
}

/// The `run_start` event out of the JSONL log a `--json` report names.
///
/// Written by `forge_ci::exec::ci_exec` before the step's commands are spawned,
/// and the only record of what the run was *given* as opposed to what it
/// printed back.
fn run_start(report: &serde_json::Value) -> serde_json::Value {
    let log = report["log"].as_str().expect("the report names its log");
    let text = std::fs::read_to_string(log).expect("the log the report names exists");
    text.lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|event| event["kind"] == serde_json::json!("run_start"))
        .unwrap_or_else(|| panic!("no run_start event in {}: {}", log, text))
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).to_string()
}

/// Criterion 6: one machine can be handed `(sha, step, image)` over a pipe and
/// answer, with nothing of this project's bookkeeping on it.
///
/// Two phases, because a green answer alone cannot tell "it ran the step" from
/// "it never looked": the passing step's own command is `test -f marker.txt`
/// against a file that only exists inside a checkout of the sha, and the second
/// phase makes the same call produce `failure`.
#[test]
fn a_node_with_no_plan_runs_a_step_from_stdin_and_says_what_it_concluded() {
    if skip_without_docker() {
        return;
    }
    let node = Node::new("stdin");
    let head = node.head();

    let out = node.ci_exec(
        "name: ci\nsteps:\n  - id: gates\n    run:\n      - test -f marker.txt\n      - echo ok\n",
        &["--sha", &head, "--step", "-", "--image", TEST_IMAGE],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout={} stderr={}",
        stdout(&out),
        stderr(&out)
    );
    assert!(
        stdout(&out).contains("conclusion=success"),
        "stdout={}",
        stdout(&out)
    );
    assert!(
        stdout(&out).contains(&head),
        "the answer names the sha it judged: {}",
        stdout(&out)
    );
    // The banner names the build on stderr and the answer is on stdout; a
    // caller redirecting stdout must get only the answer.
    assert!(
        !stdout(&out).contains("superfield"),
        "the version banner must stay off stdout: {}",
        stdout(&out)
    );
    node.assert_no_plan_store();
    assert_never_looked_for_a_plan(&out);

    // A red step is an answer, not an error: exit 0 with the conclusion on
    // stdout, the same reading `run-ci` makes of a failing gate.
    let out = node.ci_exec(
        "name: ci\nsteps:\n  - id: gates\n    run: exit 5\n",
        &["--sha", &head, "--step", "-", "--image", TEST_IMAGE],
    );
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr(&out));
    assert!(
        stdout(&out).contains("conclusion=failure"),
        "stdout={}",
        stdout(&out)
    );
    assert!(stdout(&out).contains("exit=5"), "stdout={}", stdout(&out));
    node.assert_no_plan_store();
    assert_never_looked_for_a_plan(&out);
}

/// The JSON form, which is what the pull worker in a later phase reads. Same
/// two conclusions, and the fields a scheduler needs to record a result.
///
/// The step's command is `pwd`, so the report also settles *where* it ran: the
/// answer has to be under `--work-root` and not the repository the caller was
/// standing in. Running in the caller's own directory would pass every other
/// assertion in this file — `marker.txt` is committed, so it is present in both
/// places — which is why the check is a path comparison and not a file test.
#[test]
fn the_json_report_carries_the_conclusion_and_where_the_log_went() {
    if skip_without_docker() {
        return;
    }
    let node = Node::new("json");
    let head = node.head();
    let out = node.ci_exec(
        "name: release\nsteps:\n  - id: gates\n    run: pwd\n",
        &[
            "--sha", &head, "--step", "-", "--json", "--image", TEST_IMAGE,
        ],
    );
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr(&out));
    let report: serde_json::Value = serde_json::from_str(stdout(&out).trim())
        .unwrap_or_else(|e| panic!("stdout is not JSON ({}): {}", e, stdout(&out)));
    assert_eq!(report["ran"], serde_json::json!(true));
    assert_eq!(report["conclusion"], serde_json::json!("success"));
    assert_eq!(report["sha"], serde_json::json!(head));
    assert_eq!(report["step"], serde_json::json!("gates"));
    assert_eq!(report["exit_code"], serde_json::json!(0));
    assert_eq!(report["cleaned_up"], serde_json::json!(true));
    assert!(report["cost"]["wall_time_ms"].as_u64().is_some());
    for field in [
        "cpu_time_usec",
        "average_cpu_millicores",
        "peak_memory_bytes",
        "disk_bytes",
    ] {
        assert!(
            report["cost"].get(field).is_some(),
            "missing {}: {}",
            field,
            report
        );
    }

    // Where it ran: a throwaway worktree under --work-root, mounted at the
    // one stable in-container path every run uses
    // (`ci-target-cache-path-dependent-binaries`, `forge_sandbox::STABLE_WORKDIR`),
    // so the command's `pwd` is that path and never the host worktree. The
    // committed `marker.txt` the command tested for is what proves it ran in
    // a checkout of the sha rather than the caller's repository; afterwards
    // the work root holds no worktree at all.
    let work_root = node.root.join("work");
    let ran_in = report["outcome"]["stdout"]
        .as_str()
        .expect("the outcome carries what the command printed")
        .trim()
        .to_string();
    assert_eq!(
        ran_in, "/workspace",
        "the step must run at the stable container path, not a host path"
    );
    let leftover: Vec<_> = std::fs::read_dir(&work_root)
        .map(|entries| entries.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    assert!(
        leftover.is_empty(),
        "the throwaway worktree is gone again: {leftover:?}"
    );

    let log = report["log"].as_str().expect("a log path");
    let text = std::fs::read_to_string(log).expect("the log the report names exists");
    assert!(text.contains("\"kind\":\"run_end\""), "{}", text);
    assert!(text.contains("\"kind\":\"ci_cost\""), "{}", text);
    assert!(text.contains("\"workflow\":\"release\""), "{}", text);
    node.assert_no_plan_store();
    assert_never_looked_for_a_plan(&out);
}

/// Criterion 2 at the command line: forgectl refuses a prompt step, and says
/// where that kind lives instead of failing obscurely.
#[test]
fn a_prompt_step_is_refused_with_the_kind_named() {
    let node = Node::new("prompt");
    let head = node.head();
    let out = node.ci_exec(
        "name: t\nsteps:\n  - id: ask\n    prompt: what broke?\n",
        &["--sha", &head, "--step", "-"],
    );
    assert_eq!(out.status.code(), Some(REFUSED), "stdout={}", stdout(&out));
    let said = stderr(&out);
    assert!(said.contains("prompt"), "{}", said);
    assert!(said.contains("workctl"), "{}", said);
    assert!(
        !node.root.join("logs").exists() && !node.root.join("work").exists(),
        "a refused step must cost the node nothing"
    );
    node.assert_no_plan_store();
    assert_never_looked_for_a_plan(&out);
}

/// Criterion 3, stated as a refusal so it cannot rot: naming a plan store is an
/// error rather than an ignored flag, because a caller who passed one believes
/// something about this command that is not true.
#[test]
fn naming_a_plan_store_is_refused() {
    let node = Node::new("db-flag");
    let head = node.head();
    let store = node.root.join("some-plan");
    let out = crate::support::forgectl()
        .arg("--db")
        .arg(&store)
        .args(["ci-exec", "--sha", &head, "--step", "-"])
        .current_dir(node.repo())
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_DB")
        .output()
        .expect("the forgectl binary must be runnable");
    assert_eq!(out.status.code(), Some(REFUSED), "stdout={}", stdout(&out));
    assert!(stderr(&out).contains("no --db"), "{}", stderr(&out));
    assert!(
        !store.exists(),
        "the refusal must not have bootstrapped {}",
        store.display()
    );
}

/// Criterion 4 through the process: with the node's one slot already held by
/// another `ci-exec`, the second answers busy immediately and exits 6, so a
/// dispatcher can turn to a different node. Two-phase — the same call succeeds
/// once the holder is gone.
#[test]
fn a_full_node_answers_busy_and_the_slot_comes_back() {
    if skip_without_docker() {
        return;
    }
    let node = Node::new("busy");
    let head = node.head();
    let definition = "name: ci\nsteps:\n  - id: gates\n    run: sleep 5\n";

    let mut holder = crate::support::forgectl()
        .arg("ci-exec")
        .args([
            "--sha", &head, "--step", "-", "--slots", "1", "--image", TEST_IMAGE,
        ])
        .args(node.roots())
        .current_dir(node.repo())
        .env_remove("FORGECTL_AGENT")
        .env("XDG_CONFIG_HOME", &node.xdg_config_home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the forgectl binary must be runnable");
    holder
        .stdin
        .as_mut()
        .unwrap()
        .write_all(definition.as_bytes())
        .unwrap();
    drop(holder.stdin.take());

    // Wait for the slot to actually be held before asking for it: otherwise a
    // `busy` here could just mean the holder had not started yet, and a
    // `success` could mean it had already finished.
    let slot = node.root.join("slots").join("slot-0");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while std::time::Instant::now() < deadline {
        if std::fs::read_to_string(&slot)
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(slot.exists(), "the holder never took a slot");

    let out = node.ci_exec(
        "name: ci\nsteps:\n  - id: gates\n    run: echo ok\n",
        &[
            "--sha", &head, "--step", "-", "--slots", "1", "--image", TEST_IMAGE,
        ],
    );
    assert_eq!(
        out.status.code(),
        Some(REFUSED),
        "stdout={} stderr={}",
        stdout(&out),
        stderr(&out)
    );
    // `ci_exec` (`crates/ci/src/exec.rs`) checks real machine/container
    // capacity *before* the slot count — "Local admission is authoritative"
    // — so on a host or container with little spare CPU (a
    // `nested_containers`-granted outer container running this repo's own
    // CI included: `docker_argv` caps it at `--cpus=2`, and
    // `available_parallelism` is cgroup-aware, so `ci-exec`'s own pessimistic
    // 1 CPU-core-per-job default estimate can exhaust that before `--slots 1`
    // ever becomes the binding constraint) the second job is refused by
    // capacity, on stderr, before the slot check that would print "busy
    // 1/1" to stdout ever runs. Both are the same invariant this test
    // exists to prove — a second concurrent request is refused, not run,
    // while the first still holds the node's one slot — so either wording is
    // accepted rather than pinning the assertion to a host/container large
    // enough that slots, not capacity, always loses first.
    let (out_text, err_text) = (stdout(&out), stderr(&out));
    assert!(
        out_text.contains("busy 1/1") || err_text.contains("but only"),
        "stdout={} stderr={}",
        out_text,
        err_text
    );

    let held = holder.wait_with_output().unwrap();
    assert_eq!(held.status.code(), Some(0), "stderr={}", stderr(&held));

    let out = node.ci_exec(
        "name: ci\nsteps:\n  - id: gates\n    run: echo ok\n",
        &[
            "--sha", &head, "--step", "-", "--slots", "1", "--image", TEST_IMAGE,
        ],
    );
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr(&out));
    assert!(
        stdout(&out).contains("conclusion=success"),
        "the slot must come back when its holder exits: {}",
        stdout(&out)
    );
    node.assert_no_plan_store();
    assert_never_looked_for_a_plan(&out);
}

/// Criterion 3's third input: the image the caller named reaches the run.
///
/// `--image` is the only source: `grep -n image src/lib.rs` shows it entering
/// as the clap `Option<String>` on the `CiExec` variant, carried on
/// `CiExecArgs`, and read in exactly two places — the request handed to the
/// executor and the `--json` report. `forge_ci::exec::ci_exec` writes the
/// request's copy into the log's `run_start` event, so the log is where an
/// outside caller can see the flag reached the executor.
/// The `--json` report's own `image` field is printed straight from the parsed
/// argv, so it keeps saying the right thing even when nothing passes the image
/// on: asserting on the log is what closes that gap, and a reviewer proved the
/// gap was open by setting the request's `image` to `None` with every test in
/// this file still passing.
///
/// Two phases, named and omitted, so the field is shown to track the flag
/// rather than being a constant that happens to match.
#[test]
fn the_image_the_caller_named_reaches_the_run_log() {
    if skip_without_docker() {
        return;
    }
    let node = Node::new("image");
    let head = node.head();
    let definition = "name: ci\nsteps:\n  - id: gates\n    run: echo ok\n";

    let out = node.ci_exec(
        definition,
        &[
            "--sha", &head, "--step", "-", "--json", "--image", TEST_IMAGE,
        ],
    );
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr(&out));
    let report: serde_json::Value = serde_json::from_str(stdout(&out).trim())
        .unwrap_or_else(|e| panic!("stdout is not JSON ({}): {}", e, stdout(&out)));
    assert_eq!(report["image"], serde_json::json!(TEST_IMAGE));
    assert_eq!(
        run_start(&report)["image"],
        serde_json::json!(TEST_IMAGE),
        "the image the caller named never reached the run"
    );
    node.assert_no_plan_store();
    assert_never_looked_for_a_plan(&out);

    // `ci-runs-unconfined`: an unnamed image is no longer run with a `null`
    // recorded and no confinement — it is refused, by name, before a slot, a
    // worktree or a log exists at all. `--image` is the *only* source (this
    // command holds no config to fall back to), so omitting it must refuse
    // rather than invent a default.
    // A fresh node, so "cost the node nothing" can be checked here too — the
    // node used above already has a log and a worktree root from the run that
    // named an image.
    let fresh = Node::new("image-refused");
    let head = fresh.head();
    let out = fresh.ci_exec(definition, &["--sha", &head, "--step", "-", "--json"]);
    assert_eq!(out.status.code(), Some(REFUSED), "stdout={}", stdout(&out));
    let said = stderr(&out);
    assert!(said.contains("--image"), "{}", said);
    assert!(
        !fresh.root.join("logs").exists() && !fresh.root.join("work").exists(),
        "a refusal for no image must cost the node nothing"
    );
    fresh.assert_no_plan_store();
    assert_never_looked_for_a_plan(&out);
}

/// Criterion 4's other end: a node told it has zero slots is refused, and told
/// what to pass instead.
///
/// `forge_ci::slots::acquire` refuses zero as well, and its own unit test
/// covers that one. This is about the early return in `run_ci_exec`, which has
/// its own message and its own exit path: it lands *before* the step definition
/// is read, which is why the definition named here is a file that does not
/// exist and the refusal still has to be about the slots. Without that early
/// return the run gets as far as `acquire` and says something else entirely.
///
/// Second phase: the same node, one slot, a real step — so `refused` above
/// means "zero was refused" and not "this call never worked".
#[test]
fn a_node_told_it_has_zero_slots_is_refused_before_the_step_is_read() {
    if skip_without_docker() {
        return;
    }
    let node = Node::new("zero-slots");
    let head = node.head();
    let missing = node.root.join("no-such-step.yaml");

    let out = node.ci_exec(
        "",
        &[
            "--sha",
            &head,
            "--step",
            missing.to_str().unwrap(),
            "--slots",
            "0",
        ],
    );
    assert_eq!(out.status.code(), Some(REFUSED), "stdout={}", stdout(&out));
    let said = stderr(&out);
    assert!(said.contains("--slots 0"), "{}", said);
    assert!(
        said.contains("at least 1"),
        "the refusal must say what to pass instead: {}",
        said
    );
    assert!(
        !said.contains(missing.to_str().unwrap()),
        "the slot count is refused before the definition is read: {}",
        said
    );

    let out = node.ci_exec(
        "name: ci\nsteps:\n  - id: gates\n    run: echo ok\n",
        &[
            "--sha", &head, "--step", "-", "--slots", "1", "--image", TEST_IMAGE,
        ],
    );
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr(&out));
    assert!(
        stdout(&out).contains("conclusion=success"),
        "one slot must be enough to run: {}",
        stdout(&out)
    );
    node.assert_no_plan_store();
    assert_never_looked_for_a_plan(&out);
}

const JOB_GREEN: &str = "format_version: 1\nmode: scheduled\nname: ci\njobs:\n  build:\n    steps:\n      - {id: compile, run: echo built}\n";
const JOB_RED: &str = "format_version: 1\nmode: scheduled\nname: ci\njobs:\n  build:\n    steps:\n      - {id: compile, run: exit 3}\n";

/// A scratch plan store, a receipt key file and (when `trusted`) a trust
/// policy naming that key. Returns (store, key file).
fn plan_with_key(node: &Node, name: &str, trusted: bool) -> (PathBuf, PathBuf) {
    let store = node.root.join(format!("{name}.plan"));
    forge_core::plan::bootstrap(&store).unwrap();
    let key_path = node.root.join("keys").join(format!("{name}.key"));
    let (key, _) =
        forge_flowd::receipt::ReceiptKey::load_or_generate(&key_path, None, "test").unwrap();
    if trusted {
        forge_core::executor_trust::trust_executor(
            &store,
            "proj",
            forge_flowd_protocol::TrustedExecutor {
                key_id: key.key_id().to_string(),
                public_key: key.public_key_hex(),
                allowed_profiles: Vec::new(),
            },
            &forge_core::node::Signer::default(),
        )
        .unwrap();
    }
    (store, key_path)
}

/// Every file under `dir` with its bytes, to compare a tree before and after.
fn tree(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                out.push((path.clone(), std::fs::read(&path).unwrap()));
            }
        }
    }
    out.sort();
    out
}

/// The result files the job path wrote under the store's `ci/` tree.
fn result_files(store: &Path) -> Vec<PathBuf> {
    tree(&store.join("ci"))
        .into_iter()
        .map(|(p, _)| p)
        .filter(|p| p.extension().is_some_and(|e| e == "yaml"))
        .collect()
}

/// Read the single written `ci` result back and the gate's verdict on it.
fn written_result(store: &Path) -> (forge_core::plan::results::StepResultFile, Vec<&'static str>) {
    let files = result_files(store);
    assert_eq!(files.len(), 1, "exactly one result: {files:?}");
    let text = std::fs::read_to_string(&files[0]).unwrap();
    let file: forge_core::plan::results::StepResultFile = serde_yaml::from_str(&text).unwrap();
    let key = forge_core::plan::results::ResultKey {
        sha: file.sha.clone(),
        workflow: file.workflow.clone(),
        workflow_hash: file.workflow_hash.clone(),
        image: file.image.clone(),
    };
    let blockers = forge_core::executor_trust::merge_blockers(store, &key, &["ci".to_string()]);
    (file, blockers)
}

/// `job-evidence-writer-and-policy-cli`, through the real binary: a job
/// workflow with a trust policy and a receipt key writes evidence the gate
/// accepts, and a red required job writes a failure the gate refuses.
#[test]
fn a_job_workflow_with_a_policy_and_a_key_writes_evidence_the_gate_judges() {
    if skip_without_docker() {
        return;
    }
    let node = Node::new("jobs-evidence");
    let head = node.head();
    let (store, key) = plan_with_key(&node, "a", true);
    let args = ["--sha", &head, "--step", "-", "--image", TEST_IMAGE];
    let envs = [
        ("FORGECTL_DB", store.as_path()),
        ("FORGECTL_RECEIPT_KEY", key.as_path()),
    ];

    let out = node.ci_exec_env(JOB_GREEN, &args, &envs);
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr(&out));
    assert!(
        stdout(&out).contains("conclusion=success"),
        "{}",
        stdout(&out)
    );
    let (file, blockers) = written_result(&store);
    assert!(file.job_evidence.is_some());
    assert_eq!(file.step, "ci");
    assert_eq!(file.sha, head);
    assert!(file.conclusion.is_success());
    assert_eq!(blockers, Vec::<&str>::new());

    // A different workflow text is a different run, and a red required job.
    let out = node.ci_exec_env(JOB_RED, &args, &envs);
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr(&out));
    assert!(
        stdout(&out).contains("conclusion=failure"),
        "{}",
        stdout(&out)
    );
    let (file, blockers) = written_result(&store);
    assert!(!file.conclusion.is_success(), "the file matches the run");
    assert_eq!(blockers, vec!["executor-job-evidence-refused"]);
}

/// With no trust policy, or no receipt key, a job workflow behaves as it did:
/// the plan store tree is untouched and stdout is the same as a run with no
/// store and no key at all.
#[test]
fn a_job_workflow_with_no_policy_or_no_key_changes_nothing() {
    if skip_without_docker() {
        return;
    }
    let node = Node::new("jobs-noevidence");
    let head = node.head();
    let args = ["--sha", &head, "--step", "-", "--image", TEST_IMAGE];
    // The comparable part of an answer: everything but timing and paths.
    let shape = |out: &Output| -> String {
        stdout(out)
            .split_whitespace()
            .filter(|w| !w.starts_with("duration=") && !w.starts_with("log="))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let baseline = node.ci_exec(JOB_GREEN, &args);
    assert_eq!(
        baseline.status.code(),
        Some(0),
        "stderr={}",
        stderr(&baseline)
    );

    // No policy, with a key and a store.
    let (store, key) = plan_with_key(&node, "nopolicy", false);
    let before = tree(&store);
    let out = node.ci_exec_env(
        JOB_GREEN,
        &args,
        &[
            ("FORGECTL_DB", store.as_path()),
            ("FORGECTL_RECEIPT_KEY", key.as_path()),
        ],
    );
    assert_eq!(out.status.code(), baseline.status.code());
    assert_eq!(shape(&out), shape(&baseline));
    assert_eq!(stderr(&out), stderr(&baseline));
    assert_eq!(
        tree(&store),
        before,
        "no policy: the plan store is untouched"
    );

    // A policy, with a store and no key.
    let (store2, _) = plan_with_key(&node, "nokey", true);
    let before = tree(&store2);
    let out = node.ci_exec_env(JOB_GREEN, &args, &[("FORGECTL_DB", store2.as_path())]);
    assert_eq!(out.status.code(), baseline.status.code());
    assert_eq!(shape(&out), shape(&baseline));
    assert_eq!(tree(&store2), before, "no key: the plan store is untouched");
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_81966172() {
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

// --- `ci-stable-workspace-path` -------------------------------------------

/// A step definition with one cache mounted at `/cache`, keyed as given.
fn cached_step(key: &str, run: &str) -> String {
    format!(
        "name: ci\nsteps:\n  - id: gates\n    cache:\n      - name: shared\n        key: '{key}'\n        paths: [/cache]\n    run: {run}\n"
    )
}

/// AC4: what one checkout builds runs from another after the first is gone.
/// The "binary" is a script that bakes in the directory it was built in;
/// with every checkout at the stable container path it still runs from a
/// different checkout, and it fails the moment the mount is a host path.
#[test]
fn a_build_from_one_checkout_runs_from_another_after_the_first_is_deleted() {
    if skip_without_docker() {
        return;
    }
    let cache_root = scratch("stable-cache-root");
    let cache = ["--cache-root", cache_root.to_str().unwrap()];
    let builder = Node::new("stable-a");
    let head_a = builder.head();
    let out = builder.ci_exec(
        &cached_step(
            "fixed",
            "mkdir -p /cache/bin && printf 'cd %s && cat marker.txt\\n' \"$(pwd)\" > /cache/bin/built.sh",
        ),
        &[&["--sha", &head_a, "--step", "-", "--image", TEST_IMAGE][..], &cache[..]].concat(),
    );
    assert!(
        stdout(&out).contains("conclusion=success"),
        "stdout={} stderr={}",
        stdout(&out),
        stderr(&out)
    );
    drop(builder);

    let runner = Node::new("stable-b");
    let head_b = runner.head();
    let out = runner.ci_exec(
        &cached_step("fixed", "sh /cache/bin/built.sh"),
        &[
            &["--sha", &head_b, "--step", "-", "--image", TEST_IMAGE][..],
            &cache[..],
        ]
        .concat(),
    );
    assert!(
        stdout(&out).contains("conclusion=success"),
        "a build from a deleted checkout must still run here: stdout={} stderr={}",
        stdout(&out),
        stderr(&out)
    );
    let _ = std::fs::remove_dir_all(&cache_root);
}

/// AC3 and AC5: with the `${{ checkout }}` key two simultaneous runs from
/// different checkouts get their own cache partition, and both finish with
/// their own verdict.
#[test]
fn two_concurrent_runs_from_different_checkouts_keep_separate_partitions_and_verdicts() {
    if skip_without_docker() {
        return;
    }
    let cache_root = scratch("checkout-cache-root");
    let nodes = [Node::new("concurrent-a"), Node::new("concurrent-b")];
    let step = |tag: &str| {
        cached_step(
            "per-${{ checkout }}",
            &format!(
                "test ! -e /cache/other-than-{tag} && touch /cache/mine-{tag} && sleep 2 && \
                 test -e /cache/mine-{tag} && ls /cache | grep -v mine-{tag} | grep -q . && exit 7 || true"
            ),
        )
    };
    let definitions = [step("a"), step("b")];
    let mut handles = Vec::new();
    for (node, definition) in nodes.iter().zip(definitions.iter()) {
        let head = node.head();
        let definition = definition.clone();
        let cache_root = cache_root.clone();
        let root = node.root.clone();
        let xdg = node.xdg_config_home.clone();
        handles.push(std::thread::spawn(move || {
            let view = Node {
                root,
                xdg_config_home: xdg,
            };
            let out = view.ci_exec(
                &definition,
                &[
                    "--sha",
                    &head,
                    "--step",
                    "-",
                    "--image",
                    TEST_IMAGE,
                    "--cache-root",
                    cache_root.to_str().unwrap(),
                ],
            );
            // The view must not remove the node's root when it drops.
            std::mem::forget(view);
            (stdout(&out), stderr(&out))
        }));
    }
    let outcomes: Vec<(String, String)> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    for (stdout, stderr) in &outcomes {
        assert!(
            stdout.contains("conclusion=success"),
            "stdout={stdout} stderr={stderr}"
        );
    }
    // Two partitions on disk, one marker each: nothing crossed over.
    let mut markers = Vec::new();
    for entry in walkdir(&cache_root) {
        if let Some(name) = entry.file_name().and_then(|n| n.to_str()) {
            if name.starts_with("mine-") {
                markers.push(entry.clone());
            }
        }
    }
    assert_eq!(markers.len(), 2, "one marker per checkout: {markers:?}");
    assert_ne!(
        markers[0].parent(),
        markers[1].parent(),
        "the two runs shared a partition"
    );
    let _ = std::fs::remove_dir_all(&cache_root);
}

/// `ci-target-cache-serves-stale-builds-across-worktrees`: with no key at
/// all, a mount under the container working tree is still served per
/// checkout — two simultaneous runs from different checkouts each see only
/// their own `/workspace/target` marker — while a mount outside the working
/// tree is shared, and both runs see each other's marker there. The run's
/// evidence names the partitions. Defeat: serve every mount from one
/// partition and the first assertion fails with the other checkout's marker.
#[test]
fn an_unkeyed_target_under_the_workdir_is_per_checkout_while_an_outside_cache_is_shared() {
    if skip_without_docker() {
        return;
    }
    let cache_root = scratch("default-partition-cache-root");
    let nodes = [Node::new("default-a"), Node::new("default-b")];
    // Each run marks both mounts, then waits for one event: the other
    // checkout's marker appearing in the shared `/cache`. That proves the
    // two runs overlap (the other run had already marked its own target)
    // and that `/cache` is shared. The wait is capped at 300 s and exits 8
    // naming the marker it waited for.
    let step = |tag: &str, other: &str| {
        format!(
            "name: ci\nsteps:\n  - id: gates\n    cache:\n      - name: target\n        paths: [/workspace/target]\n      - name: shared\n        paths: [/cache]\n    run: >-\n      touch /workspace/target/mine-{tag} && touch /cache/mine-{tag} && i=0 &&\n      while [ ! -e /cache/mine-{other} ]; do if [ $i -ge 3000 ]; then echo \"timed out after 300s waiting for /cache/mine-{other}, the other checkout's shared-cache marker\" >&2; exit 8; fi; sleep 0.1; i=$((i+1)); done &&\n      test -e /workspace/target/mine-{tag} &&\n      if ls /workspace/target | grep -v mine-{tag} | grep -q .; then exit 7; fi\n"
        )
    };
    let definitions = [step("a", "b"), step("b", "a")];
    let mut handles = Vec::new();
    for (node, definition) in nodes.iter().zip(definitions.iter()) {
        let head = node.head();
        let definition = definition.clone();
        let cache_root = cache_root.clone();
        let root = node.root.clone();
        let xdg = node.xdg_config_home.clone();
        handles.push(std::thread::spawn(move || {
            let view = Node {
                root,
                xdg_config_home: xdg,
            };
            let out = view.ci_exec(
                &definition,
                &[
                    "--sha",
                    &head,
                    "--step",
                    "-",
                    "--image",
                    TEST_IMAGE,
                    "--cache-root",
                    cache_root.to_str().unwrap(),
                    "--json",
                ],
            );
            std::mem::forget(view);
            (stdout(&out), stderr(&out))
        }));
    }
    let outcomes: Vec<(String, String)> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    for (stdout, stderr) in &outcomes {
        let report: serde_json::Value = serde_json::from_str(stdout).unwrap_or_else(|e| {
            panic!("report is not json ({e}): stdout={stdout} stderr={stderr}")
        });
        assert_eq!(
            report["conclusion"], "success",
            "exit 7 = saw the other checkout's target, exit 8 = timed out waiting for the other \
             checkout's marker in the shared cache: \
             stdout={stdout} stderr={stderr}"
        );
        // AC4: the evidence names the partitions this run was served from.
        let partitions = report["cost"]["cache_partitions"]
            .as_array()
            .unwrap_or_else(|| panic!("no cache_partitions in evidence: {report}"));
        assert!(
            partitions
                .iter()
                .any(|p| p.as_str().unwrap_or("").starts_with("target=")
                    && p.as_str().unwrap_or("").contains("checkout-")),
            "{partitions:?}"
        );
        assert!(
            partitions
                .iter()
                .any(|p| p.as_str().unwrap_or("").starts_with("shared=")
                    && !p.as_str().unwrap_or("").contains("checkout-")),
            "{partitions:?}"
        );
    }
    // On disk: two target partitions with one marker each, one shared
    // directory with both markers.
    let mut target_markers = Vec::new();
    let mut shared_markers = Vec::new();
    for entry in walkdir(&cache_root) {
        let name = entry.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if !name.starts_with("mine-") {
            continue;
        }
        if entry.to_string_lossy().contains("/target/") {
            target_markers.push(entry.clone());
        } else {
            shared_markers.push(entry.clone());
        }
    }
    assert_eq!(target_markers.len(), 2, "{target_markers:?}");
    assert_ne!(target_markers[0].parent(), target_markers[1].parent());
    assert_eq!(shared_markers.len(), 2, "{shared_markers:?}");
    assert_eq!(shared_markers[0].parent(), shared_markers[1].parent());
    let _ = std::fs::remove_dir_all(&cache_root);
}

fn walkdir(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(root) {
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(walkdir(&p));
            } else {
                out.push(p);
            }
        }
    }
    out
}

/// Poll until `ready` holds, panicking with `what` after a generous deadline.
/// The wait is on a named event (a file appearing or going), never a fixed
/// sleep standing in for one.
fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    while !ready() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Running containers whose command carries `token`.
fn parked(token: &str) -> Vec<String> {
    let out = std::process::Command::new("docker")
        .args(["ps", "-q", "--no-trunc", "--filter", "status=running"])
        .output();
    let Ok(out) = out else { return Vec::new() };
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .filter(|id| {
            std::process::Command::new("docker")
                .args(["inspect", "--format", "{{json .Args}}", id])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).contains(token))
                .unwrap_or(false)
        })
        .map(str::to_string)
        .collect()
}

/// SIGUSR1 to every container parked on `token`. Returns how many.
fn release(token: &str) -> usize {
    parked(token)
        .iter()
        .filter(|id| {
            std::process::Command::new("docker")
                .args(["kill", "--signal", "USR1", id])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        })
        .count()
}

/// Releases the parked container if the test unwinds first.
struct ReleaseOnDrop(String);
impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        release(&self.0);
    }
}

/// `flowd-orphaned-steps-counted`: kill the client of a running step and the
/// step keeps its slot and reservation — counted and listed as orphaned, by
/// run id and sha — until its container exits. While the orphan holds the
/// node's only slot, a new run is answered busy rather than started; once
/// the container exits and its ledger line is written, the slot comes back.
#[test]
fn a_step_whose_client_died_keeps_its_slot_until_its_container_exits() {
    orphaned_step_keeps_its_slot_until_its_container_exits("orphan", |run| {
        format!("name: ci\nsteps:\n  - id: gates\n    run: {run}\n")
    });
}

/// The same guarantee for a job workflow (`mode: scheduled`), whose steps
/// the job driver (`forge_ci::job_driver`) runs, each under its own slot
/// taken on the thread that sends the step, so the step's `slot_claim`
/// names it (`flowd-custody-compat-and-job-driver`).
#[test]
fn a_job_driver_step_whose_client_died_keeps_its_slot_until_its_container_exits() {
    orphaned_step_keeps_its_slot_until_its_container_exits("orphan-jobs", |run| {
        format!(
                "format_version: 1\nmode: scheduled\nname: ci\njobs:\n  build:\n    steps:\n      - id: gates\n        run: {run}\n"
            )
    });
}

fn orphaned_step_keeps_its_slot_until_its_container_exits(
    name: &str,
    definition: impl Fn(&str) -> String,
) {
    if skip_without_docker() {
        return;
    }
    let node = Node::new(name);
    let head = node.head();
    let slot_dir = node.root.join("slots");
    // The container runs until the test signals it. The test finds it by a
    // token in its command and releases it with SIGUSR1 through the docker
    // API, so it never reads or writes the step's worktree, a bind source,
    // while the step runs (`ci-docker-test-lane`, the leaf-per-bind audit).
    // The 2400-iteration bound (about 120 s) is the backstop for a test
    // process killed outright.
    let token = format!("forge-{name}-{}-{}", std::process::id(), head);
    let run = format!(
        "\": {token}; trap 'exit 0' USR1; i=0; \\
         while [ $i -lt 2400 ]; do sleep 0.05; i=$((i+1)); done; exit 1\""
    );
    let definition = definition(&run);
    let _release = ReleaseOnDrop(token.clone());
    let mut client = crate::support::forgectl()
        .arg("ci-exec")
        .args([
            "--sha", &head, "--step", "-", "--slots", "1", "--image", TEST_IMAGE,
        ])
        .args(node.roots())
        .current_dir(node.repo())
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_CAPS")
        .env("XDG_CONFIG_HOME", &node.xdg_config_home)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("the forgectl binary must be runnable");
    client
        .stdin
        .as_mut()
        .unwrap()
        .write_all(definition.as_bytes())
        .unwrap();
    drop(client.stdin.take());

    wait_for("the container to start", || !parked(&token).is_empty());
    wait_for("flowd to take custody of the slot", || {
        !forge_core::slot_custody::live(&slot_dir).is_empty()
    });

    // The client dies; the kernel releases its slot file's lock with it.
    client.kill().unwrap();
    client.wait().unwrap();
    assert!(
        !forge_core::slot_custody::slot_file_locked(&slot_dir, 0),
        "the dead client's slot file lock must be gone"
    );

    // Still counted, and listed as orphaned by run id and sha.
    assert_eq!(forge_ci::capacity::held_slot_count(&slot_dir, 1), 1);
    let orphans = forge_core::slot_custody::orphaned(&slot_dir);
    assert_eq!(orphans.len(), 1, "{orphans:?}");
    assert_eq!(orphans[0].sha, head);
    assert!(!orphans[0].run_id.is_empty());
    let running = forge_ci::slots::held_slot_descriptions(&slot_dir, 1);
    assert!(
        running.iter().any(|l| l.contains("orphaned")
            && l.contains(&orphans[0].run_id)
            && l.contains(&head[..12])),
        "{running:?}"
    );
    let reserved = forge_ci::capacity::current_reserved(&slot_dir, &node.root.join("no-disk"));
    assert!(
        reserved.cpu_millicores > 0,
        "the orphan keeps its reservation: {reserved:?}"
    );

    // All slots held by an orphan: a new run is not started.
    match forge_ci::slots::acquire(&slot_dir, 1).unwrap() {
        forge_ci::slots::Acquired::Busy { total } => assert_eq!(total, 1),
        forge_ci::slots::Acquired::Slot(s) => {
            panic!("slot-{} handed out while an orphan runs on it", s.index())
        }
    }
    let busy = node.ci_exec(
        "name: ci\nsteps:\n  - id: gates\n    run: echo ok\n",
        &[
            "--sha", &head, "--step", "-", "--slots", "1", "--image", TEST_IMAGE,
        ],
    );
    assert_eq!(
        busy.status.code(),
        Some(REFUSED),
        "stdout={} stderr={}",
        stdout(&busy),
        stderr(&busy)
    );

    // The container exits; only then does the slot come back.
    assert!(
        release(&token) > 0,
        "the orphan's container must take the signal"
    );
    wait_for("the orphan's container to exit and custody to end", || {
        forge_core::slot_custody::live(&slot_dir).is_empty()
    });
    assert_eq!(forge_ci::capacity::held_slot_count(&slot_dir, 1), 0);
    let out = node.ci_exec(
        "name: ci\nsteps:\n  - id: gates\n    run: echo ok\n",
        &[
            "--sha", &head, "--step", "-", "--slots", "1", "--image", TEST_IMAGE,
        ],
    );
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr(&out));
    assert!(
        stdout(&out).contains("conclusion=success"),
        "{}",
        stdout(&out)
    );
}
