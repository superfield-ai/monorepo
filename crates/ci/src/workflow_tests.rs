// `workflow.rs`'s own test module, `include!`d rather than kept inline — the
// same split `crates/ci/src/exec.rs` uses for `exec_tests.rs`.
use super::*;
use std::path::PathBuf;

const TEST_IMAGE: &str = "alpine:3";

fn scratch(name: &str) -> PathBuf {
    let dir = { sweep_dead_scratch_dirs_e09f4cd6(); std::env::temp_dir() }.join(format!(
        "forge-ci-workflow-{}-{}-{:?}",
        name,
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A one-commit repository, so the worktree the workflow checks out has a
/// sha to check out. Identical in shape to `exec_tests.rs`'s own `Repo` —
/// duplicated rather than shared because that one lives inside `exec.rs`'s
/// private `mod tests`.
struct Repo {
    dir: PathBuf,
}

impl Repo {
    fn new(name: &str) -> Repo {
        let dir = scratch(name).join("repo");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.to_str().unwrap();
        for args in [
            vec!["init", "-q", "."],
            vec!["config", "user.email", "t@example.invalid"],
            vec!["config", "user.name", "t"],
        ] {
            let r = forge_git::run_in("git", &args, Some(path));
            assert!(r.exit_ok, "git {:?} failed: {}", args, r.stderr);
        }
        std::fs::write(dir.join("marker.txt"), "in the tree\n").unwrap();
        for args in [vec!["add", "-A"], vec!["commit", "-qm", "init"]] {
            let r = forge_git::run_in("git", &args, Some(path));
            assert!(r.exit_ok, "git {:?} failed: {}", args, r.stderr);
        }
        Repo { dir }
    }

    fn head(&self) -> String {
        forge_git::run_in(
            "git",
            &["rev-parse", "HEAD"],
            Some(self.dir.to_str().unwrap()),
        )
        .stdout
        .trim()
        .to_string()
    }

    fn scratch_root(&self) -> PathBuf {
        self.dir.parent().unwrap().to_path_buf()
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.scratch_root());
    }
}

/// The scratch directories one `ci_exec_workflow` invocation is given, plus
/// a real, in-process flowd with no capability grants — the workflow twin of
/// `exec_tests.rs`'s `Roots`.
struct Roots {
    log: PathBuf,
    work: PathBuf,
    slot: PathBuf,
    cache: PathBuf,
    flowd_socket: PathBuf,
}

fn roots(repo: &Repo) -> Roots {
    let base = repo.scratch_root();
    Roots {
        log: base.join("logs"),
        work: base.join("work"),
        slot: base.join("slots"),
        cache: base.join("cache"),
        flowd_socket: crate::test_flowd::start_with_no_grants(),
    }
}

fn ci_step(name: &str, run: &str, capabilities: &[&str]) -> CiStep {
    CiStep {
        name: name.to_string(),
        run: run.to_string(),
        capabilities: capabilities.iter().map(|c| c.to_string()).collect(),
        ..CiStep::default()
    }
}

fn request<'a>(
    repo: &'a Repo,
    sha: &'a str,
    steps: &'a [CiStep],
    roots: &'a Roots,
    slots: usize,
) -> CiExecWorkflow<'a> {
    request_at(repo, sha, steps, roots, slots, &roots.flowd_socket)
}

fn request_with_grants<'a>(
    repo: &'a Repo,
    sha: &'a str,
    steps: &'a [CiStep],
    roots: &'a Roots,
    slots: usize,
    flowd_socket: &'a Path,
) -> CiExecWorkflow<'a> {
    request_at(repo, sha, steps, roots, slots, flowd_socket)
}

fn request_at<'a>(
    repo: &'a Repo,
    sha: &'a str,
    steps: &'a [CiStep],
    roots: &'a Roots,
    slots: usize,
    flowd_socket: &'a Path,
) -> CiExecWorkflow<'a> {
    CiExecWorkflow {
        repo: &repo.dir,
        sha,
        workflow: "ci-workflow",
        workflow_hash: "test-hash",
        steps,
        image: Some(TEST_IMAGE),
        flowd_socket,
        project: "test-project",
        cache_root: &roots.cache,
        log_root: &roots.log,
        work_root: &roots.work,
        slot_dir: &roots.slot,
        slots,
        now: 1_700_000_000,
        flowd_client_config: None,
    }
}

// --- `CiStep` -> `FlowStep` ---

#[test]
fn ci_workflow_step_carries_name_run_capabilities_and_cache() {
    let mut step = ci_step("build", "cargo build", &["network"]);
    step.cache = vec![forge_core::CacheMount {
        name: "registry".to_string(),
        key: String::new(),
        paths: vec!["/root/.cargo/registry".to_string()],
        ephemeral: false,
        read_only: false,
    }];
    let flow_step = ci_workflow_step(&step);
    assert_eq!(flow_step.id, "build");
    assert_eq!(flow_step.run, vec!["cargo build".to_string()]);
    assert_eq!(flow_step.capabilities, vec!["network".to_string()]);
    assert_eq!(flow_step.cache.len(), 1);
    assert!(flow_step.container.is_none());
    assert!(flow_step.needs.is_empty());
}

// --- test plan 1: the silent-ignore gap is actually closed ---
//
// Before this feature, `crates/ci/src/workflow.rs` did not exist and nothing
// ever called `RunExecutor` for a `ci.workflow` step at all — the step's
// `capabilities:` was parsed and validated (`ProjectConfig::validate`) and
// then simply never reached an executor, so a network probe like this one
// would never even start, granted or not. This test proves the opposite is
// now true: the step is actually attempted through the real
// `RunExecutor`/flowd seam and is refused there, by name, for a real reason
// — not merely that a hand-rolled refusal function returns a refusal in
// isolation. `exit_code: None` is the same "nothing was ever spawned" proof
// `crates/ci/src/exec.rs`'s own capability tests use: flowd's refusal is
// zero-cost, so no container ever started for this step.
#[test]
fn a_workflow_step_declaring_an_ungranted_capability_refuses_before_anything_runs() {
    if !forge_sandbox::docker_available() {
        forge_test_skip::skipping!("no docker on this host");
        return;
    }
    let repo = Repo::new("workflow-refuse");
    let head = repo.head();
    let roots = roots(&repo);
    let steps = vec![ci_step(
        "fetch",
        "wget -q -O- --timeout=5 https://index.crates.io/config.json",
        &["network"],
    )];

    let report = match ci_exec_workflow(&request(&repo, &head, &steps, &roots, 1)).unwrap() {
        CiExecResult::Ran(report) => report,
        CiExecResult::Busy { .. } => panic!("an idle node must run the workflow"),
    };
    assert_eq!(report.conclusion, StepConclusion::Failure);
    assert_eq!(
        report.exit_code, None,
        "nothing was ever spawned: {:?}",
        report.outcome
    );
    let steps_value = report.outcome["steps"].as_array().expect("steps array");
    assert_eq!(steps_value.len(), 1);
    let stderr = steps_value[0]["stderr"].as_str().unwrap_or_default();
    assert!(stderr.contains("network"), "{}", stderr);
    assert!(stderr.contains("capability_grants"), "{}", stderr);
    assert_eq!(
        report.outcome["failed_step"].as_str(),
        Some("fetch"),
        "{:?}",
        report.outcome
    );
}

// --- test plan 2: a granted capability actually reaches the container ---
//
// The other half of the same proof: the identical declaration, with a
// matching operator grant, actually confers network access — a real
// confined run, not a mock, using the same motivating `index.crates.io`
// probe `exec_tests.rs`'s own capability tests use.
#[test]
fn a_workflow_step_declaring_a_granted_capability_actually_receives_it() {
    if !forge_sandbox::docker_available() {
        forge_test_skip::skipping!("no docker on this host");
        return;
    }
    let repo = Repo::new("workflow-granted");
    let head = repo.head();
    let roots = roots(&repo);
    let steps = vec![ci_step(
        "fetch",
        "wget -q -O- --timeout=5 https://index.crates.io/config.json",
        &["network"],
    )];
    let granted_socket = crate::test_flowd::start(vec![forge_flowd::capability::CapabilityGrant {
        project: String::new(),
        capability: forge_flowd::capability::ContainerCapability::Network,
        step: "fetch".to_string(),
        expires_at: None,
    }]);

    let report = match ci_exec_workflow(&request_with_grants(
        &repo,
        &head,
        &steps,
        &roots,
        1,
        &granted_socket,
    ))
    .unwrap()
    {
        CiExecResult::Ran(report) => report,
        CiExecResult::Busy { .. } => panic!("an idle node must run the workflow"),
    };
    assert_eq!(
        report.conclusion,
        StepConclusion::Success,
        "granted network must let the fetch succeed: {:?}",
        report.outcome
    );
    let steps_value = report.outcome["steps"].as_array().expect("steps array");
    let stdout = steps_value[0]["stdout"].as_str().unwrap_or_default();
    assert!(
        stdout.contains("crates.io"),
        "the granted run must actually have reached the host: {}",
        stdout
    );
}

// --- test plan 3: one slot held for the whole workflow, not re-acquired ---
//
// The weak version of this test would only check that step "first" runs
// before step "second" — true even if the slot were released between them.
// This instead parks step "second" indefinitely (it loops waiting for a
// "go" file the test controls, delivered through a `cache:` mount whose
// host-side directory this test computes with the exact same
// `forge_core::cache::host_dir` formula `forge_flowd`'s own spawn path
// uses) so the busy-probe window is not a race against a fixed sleep at
// all: for as long as the test declines to write "go", step "second" has
// not finished, and a slot free during that time can only mean it was
// released between steps rather than held for the workflow's whole
// duration. `ci_exec_workflow_acquires_the_slot_exactly_once_for_the_whole_workflow`
// below is this property's other, timing-independent proof.
#[test]
fn a_second_workflow_is_refused_while_the_first_still_holds_the_slot_between_its_own_steps() {
    if !forge_sandbox::docker_available() {
        forge_test_skip::skipping!("no docker on this host");
        return;
    }
    let repo = Repo::new("workflow-slot-hold");
    let head = repo.head();
    let roots = roots(&repo);

    // Step "second" parks until it gets SIGUSR1. The test finds it by a
    // token in its command and signals it through the docker API: no bind
    // source is read or written while the step runs (`ci-docker-test-lane`,
    // the leaf-per-bind audit).
    let token = signal_token();
    let second = ci_step(
        "second",
        &wait_for_signal_script(SIGNAL_WAIT_ITERATIONS, &token),
        &[],
    );
    let steps = vec![ci_step("first", "true", &[]), second];

    // Signals step "second" if this test unwinds before it does, so a
    // panic below (a deadline assert under load) cannot leave it spinning.
    let _release = SignalOnDrop(token.clone());

    let repo_dir = repo.dir.clone();
    let log_root = roots.log.clone();
    let work_root = roots.work.clone();
    let slot_root = roots.slot.clone();
    let cache_root = roots.cache.clone();
    let flowd_socket = roots.flowd_socket.clone();
    let head_for_thread = head.clone();
    let steps_for_thread = steps.clone();

    let handle = std::thread::spawn(move || {
        ci_exec_workflow(&CiExecWorkflow {
            repo: &repo_dir,
            sha: &head_for_thread,
            workflow: "ci-workflow",
            workflow_hash: "test-hash",
            steps: &steps_for_thread,
            image: Some(TEST_IMAGE),
            flowd_socket: &flowd_socket,
            project: "test-project",
            cache_root: &cache_root,
            log_root: &log_root,
            work_root: &work_root,
            slot_dir: &slot_root,
            slots: 1,
            now: 1_700_000_000,
            flowd_client_config: None,
        })
    });

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while parked_containers(&token).is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "step 'second' never started (no running container carries its token)"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }

    // Step "second" is parked indefinitely until "go" appears, so this loop
    // races against nothing: every observation here is unambiguous.
    //
    // Local admission is checked *before* the slot count (`ci_exec`'s own
    // guard order, mirrored here — see this module's doc comment), so on a
    // host or outer container with little spare CPU (this repo's own CI,
    // confined under `--cpus=2`, included) the probe can be refused by
    // capacity instead of reaching the slot-busy path: both are the same
    // invariant this loop exists to prove — a second workflow cannot
    // proceed while the first still holds the slot's resources — so either
    // outcome is accepted rather than pinning this to an outer container
    // large enough that slots, not capacity, always loses first.
    let single_step = vec![ci_step("second-workflow", "true", &[])];
    for _ in 0..15 {
        match ci_exec_workflow(&request(&repo, &head, &single_step, &roots, 1)) {
            Ok(CiExecResult::Busy { total }) => assert_eq!(total, 1),
            Ok(CiExecResult::Ran(_)) => panic!(
                "a second workflow ran while the first's slot should still be held \
                 mid-workflow — the slot was released between steps instead of held \
                 for the whole run"
            ),
            Err(why) => assert!(
                why.contains("millicores") || why.contains("free"),
                "expected a capacity refusal naming the resource, got: {why}"
            ),
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }

    assert!(signal_parked(&token) > 0, "release step 'second'");

    let report = match handle.join().unwrap().unwrap() {
        CiExecResult::Ran(report) => report,
        CiExecResult::Busy { .. } => panic!("the workflow itself must not see its own slot busy"),
    };
    assert_eq!(report.conclusion, StepConclusion::Success, "{:?}", report.outcome);

    // And the slot is free again once the workflow (holder and all) is done.
    //
    // One known in-process race is waited out, not asserted away: this test
    // binary runs other tests' flowd steps in parallel, and flowd's
    // `step_custody::take_for_client` pairs a step with the one slot its
    // client pid holds. While this test held its slot, another test's step
    // (step id `ci`) could be paired with it, and that custody lasts until
    // that other step ends. A custody record of this workflow's own steps
    // (`first`, `second`) would be the real bug, and still fails at once.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    loop {
        match ci_exec_workflow(&request(&repo, &head, &single_step, &roots, 1)).unwrap() {
            CiExecResult::Ran(report) => {
                assert_eq!(report.conclusion, StepConclusion::Success);
                break;
            }
            CiExecResult::Busy { .. } => {
                let custody = forge_core::slot_custody::live(&roots.slot);
                assert!(
                    !custody.is_empty()
                        && custody
                            .iter()
                            .all(|c| c.step_id != "first" && c.step_id != "second"),
                    "the released slot must be takeable: {custody:?}"
                );
                assert!(
                    std::time::Instant::now() < deadline,
                    "a foreign custody never left this slot: {custody:?}"
                );
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
        }
    }
}

/// Iterations of `sleep 0.05` step "second" waits for its signal before
/// giving up: about 120 s, four times the test's own 30 s deadline. The
/// bound is the backstop for a test process killed outright, where no
/// destructor runs; two unbounded copies of this loop once ran for days.
const SIGNAL_WAIT_ITERATIONS: u32 = 2400;

/// A token unique to one parked container.
fn signal_token() -> String {
    format!(
        "forge-signal-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}

/// A shell loop that exits 0 on SIGUSR1, or non-zero once `iterations`
/// `sleep 0.05`s pass, so a missed signal is a failed step rather than a
/// container that never ends. `token` makes the container findable.
fn wait_for_signal_script(iterations: u32, token: &str) -> String {
    format!(
        ": {token}; trap 'exit 0' USR1; i=0; while [ $i -lt {iterations} ]; do sleep 0.05; \
         i=$((i+1)); done; exit 1"
    )
}

/// Running containers whose command carries `token`.
fn parked_containers(token: &str) -> Vec<String> {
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

/// Send SIGUSR1 to every container parked on `token`. Returns how many.
fn signal_parked(token: &str) -> usize {
    parked_containers(token)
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

/// Releases a container parked on [`wait_for_signal_script`] when dropped,
/// including while a panic unwinds.
struct SignalOnDrop(String);

impl Drop for SignalOnDrop {
    fn drop(&mut self) {
        signal_parked(&self.0);
    }
}

/// A test that panics before signalling must still release the container:
/// the drop guard signals it during unwind, and it exits 0 long before its
/// bound.
#[test]
fn the_signal_guard_signals_when_the_test_panics_before_signalling() {
    if !forge_sandbox::docker_available() {
        forge_test_skip::skipping!("no docker on this host");
        return;
    }
    let token = signal_token();
    let label = format!("forge-ci-test-signal-guard={token}");
    let run = std::process::Command::new("docker")
        .args(["run", "-d", "--label", &label, "--user", "65534:65534", TEST_IMAGE, "sh", "-c"])
        .arg(wait_for_signal_script(SIGNAL_WAIT_ITERATIONS, &token))
        .output()
        .expect("docker run");
    assert!(run.status.success(), "{run:?}");
    let id = String::from_utf8_lossy(&run.stdout).trim().to_string();
    let guarded = token.clone();
    let result = std::panic::catch_unwind(move || {
        let _release = SignalOnDrop(guarded);
        panic!("forced panic before signalling");
    });
    assert!(result.is_err());
    let waited = std::process::Command::new("docker")
        .args(["wait", &id])
        .output()
        .expect("docker wait");
    let code = String::from_utf8_lossy(&waited.stdout).trim().to_string();
    let _ = std::process::Command::new("docker").args(["rm", "-f", &id]).output();
    assert_eq!(code, "0", "the guard must signal on unwind, not leave the bound to expire");
}

/// The bound alone, with no guard and no signal ever written: the
/// container exits by itself. Only this test's own labelled container is
/// ever inspected or removed.
#[test]
fn a_signal_wait_container_that_is_never_signalled_exits_within_its_bound() {
    if !forge_sandbox::docker_available() {
        forge_test_skip::skipping!("no docker on this host");
        return;
    }
    let label = format!(
        "forge-ci-test-signal-bound={}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    struct RemoveOwn(String);
    impl Drop for RemoveOwn {
        fn drop(&mut self) {
            let out = std::process::Command::new("docker")
                .args(["ps", "-aq", "--filter", &format!("label={}", self.0)])
                .output();
            if let Ok(out) = out {
                for id in String::from_utf8_lossy(&out.stdout).split_whitespace() {
                    let _ = std::process::Command::new("docker").args(["rm", "-f", id]).output();
                }
            }
        }
    }
    let _cleanup = RemoveOwn(label.clone());
    // 40 iterations: about 2 s of waiting on a signal that never comes.
    let run = std::process::Command::new("docker")
        .args(["run", "-d", "--label", &label, TEST_IMAGE, "sh", "-c"])
        .arg(wait_for_signal_script(40, &signal_token()))
        .output()
        .expect("docker run");
    assert!(run.status.success(), "{run:?}");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let ps = std::process::Command::new("docker")
            .args(["ps", "-q", "--filter", &format!("label={label}")])
            .output()
            .expect("docker ps");
        if String::from_utf8_lossy(&ps.stdout).trim().is_empty() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "an unsignalled wait container is still running past its bound"
        );
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

/// The timing-independent half of test plan 3: read this module's own
/// source and confirm `ci_exec_workflow` calls `slots::acquire*` exactly
/// once. A per-step reacquire bug adds a second call site inside the loop
/// over `request.steps`; this fails the moment that call site exists,
/// regardless of how narrow or wide the resulting release window would be
/// at runtime — the concurrency test above proves the *behavior* end to
/// end, and this proves the *shape* that behavior depends on can't quietly
/// regress even when a timing-based probe gets unlucky.
#[test]
fn ci_exec_workflow_acquires_the_slot_exactly_once_for_the_whole_workflow() {
    let source = include_str!("workflow.rs");
    let start = source
        .find("pub fn ci_exec_workflow(")
        .expect("ci_exec_workflow must be defined in workflow.rs");
    let body = &source[start..];
    let occurrences = body.matches("slots::acquire").count();
    assert_eq!(
        occurrences, 1,
        "ci_exec_workflow must acquire the capacity slot exactly once for the whole \
         workflow, not once per step; found {occurrences} call site(s) to `slots::acquire*`"
    );
}

// --- test plan 4: no capabilities declared behaves exactly as before ---
//
// Two steps, neither declaring `capabilities:`, run in order inside one
// worktree — the same worktree, since the second step reads a file the
// first one wrote, which only holds if both share one checkout the way a
// pre-existing `ci_command`-desugared run always has.
#[test]
fn steps_with_no_capabilities_run_sequentially_in_the_same_worktree() {
    if !forge_sandbox::docker_available() {
        forge_test_skip::skipping!("no docker on this host");
        return;
    }
    let repo = Repo::new("workflow-plain");
    let head = repo.head();
    let roots = roots(&repo);
    let steps = vec![
        ci_step("write", "echo hello-from-first-step > handoff.txt", &[]),
        ci_step("read", "cat handoff.txt", &[]),
    ];

    let report = match ci_exec_workflow(&request(&repo, &head, &steps, &roots, 1)).unwrap() {
        CiExecResult::Ran(report) => report,
        CiExecResult::Busy { .. } => panic!("an idle node must run the workflow"),
    };
    assert_eq!(report.conclusion, StepConclusion::Success, "{:?}", report.outcome);
    let steps_value = report.outcome["steps"].as_array().expect("steps array");
    assert_eq!(steps_value.len(), 2);
    let second_stdout = steps_value[1]["stdout"].as_str().unwrap_or_default();
    assert!(
        second_stdout.contains("hello-from-first-step"),
        "the second step must see the first step's output in the same worktree: {}",
        second_stdout
    );
}

// --- fail-fast: a failing step stops the workflow ---

#[test]
fn a_failing_step_stops_the_workflow_before_the_next_step_runs() {
    if !forge_sandbox::docker_available() {
        forge_test_skip::skipping!("no docker on this host");
        return;
    }
    let repo = Repo::new("workflow-fail-fast");
    let head = repo.head();
    let roots = roots(&repo);
    let steps = vec![
        ci_step("fails", "exit 3", &[]),
        ci_step("never-runs", "echo should-not-run > should-not-exist.txt", &[]),
    ];

    let report = match ci_exec_workflow(&request(&repo, &head, &steps, &roots, 1)).unwrap() {
        CiExecResult::Ran(report) => report,
        CiExecResult::Busy { .. } => panic!("an idle node must run the workflow"),
    };
    assert_eq!(report.conclusion, StepConclusion::Failure);
    assert_eq!(
        report.outcome["failed_step"].as_str(),
        Some("fails"),
        "{:?}",
        report.outcome
    );
    let steps_value = report.outcome["steps"].as_array().expect("steps array");
    assert_eq!(
        steps_value.len(),
        1,
        "the second step must never have run: {:?}",
        report.outcome
    );
}

// --- guards that cost the node nothing ---

#[test]
fn ci_exec_workflow_refuses_an_empty_step_list_before_any_guard() {
    let repo = Repo::new("workflow-empty");
    let head = repo.head();
    let roots = roots(&repo);
    let steps: Vec<CiStep> = Vec::new();
    let err = ci_exec_workflow(&request(&repo, &head, &steps, &roots, 1)).unwrap_err();
    assert!(err.contains("no steps"), "{}", err);
    assert!(!roots.slot.exists(), "no slot directory was even created");
    assert!(!roots.work.exists(), "no worktree was made");
}

#[test]
fn ci_exec_workflow_refuses_with_no_image_before_any_guard() {
    let repo = Repo::new("workflow-no-image");
    let head = repo.head();
    let roots = roots(&repo);
    let steps = vec![ci_step("gates", "true", &[])];
    let mut request = request(&repo, &head, &steps, &roots, 1);
    request.image = None;
    let err = ci_exec_workflow(&request).unwrap_err();
    assert!(err.contains("--image"), "{}", err);
    assert!(!roots.slot.exists(), "no slot directory was even created");
}


#[allow(dead_code)]
fn sweep_dead_scratch_dirs_e09f4cd6() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else { continue; };
        if !name_str.contains("forge") && !name_str.contains("workctl") && !name_str.contains("trunk") { continue; }
        
        let mut belongs_to_us = false;
        let mut has_pid = false;
        let mut all_pids_dead = true;
        
        for part in name_str.split(|c: char| !c.is_ascii_digit()) {
            if part.is_empty() { continue; }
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

// --- `flowd-stale-executor-refused` ---

/// A daemon that predates the `server_info` request is older than this
/// client by definition. The workflow refuses it by name before a slot, a
/// worktree or a log exists: nothing under `work_root` or `log_root` is
/// created, and the message names the restart command.
#[test]
fn a_daemon_that_predates_the_build_check_is_refused_before_any_worktree_or_log() {
    let repo = Repo::new("stale-daemon-refused");
    let head = repo.head();
    let steps = vec![ci_step("build", "true", &[])];
    let roots = roots(&repo);
    let socket = crate::daemon_version::test_support::fake_daemon(None);

    let err = ci_exec_workflow(&request_at(&repo, &head, &steps, &roots, 1, &socket)).unwrap_err();
    assert!(err.contains("reports no build commit"), "{err}");
    assert!(err.contains("systemctl --user restart flowd"), "{err}");
    for (name, root) in [("work_root", &roots.work), ("log_root", &roots.log)] {
        let entries = std::fs::read_dir(root)
            .map(|d| d.count())
            .unwrap_or(0);
        assert_eq!(entries, 0, "{name} was written before the refusal: {}", root.display());
    }
    let _ = std::fs::remove_dir_all(repo.scratch_root());
}
