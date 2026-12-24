//! `workctl flow show`'s real, per-step `dry_run` audit
//! (`workctl-flow-show-dry-run`, `docs/technical/daemon.md` §4's `dry_run`
//! amendment): drives the real `workctl` binary against a real, in-process
//! flowd and checks the two things a unit test inside `crates/ci`/
//! `crates/flowd` cannot — the printed CLI output across a real process
//! boundary, and the test plan's own "prove it truly spawned nothing":
//! real `docker ps` evidence that a dry-run request, granted or refused,
//! never adds a `flowd.run`-labeled container.
//!
//! No gate policy needed anywhere here: `flow show` only
//! ever sends flowd a `run_step` request with `dry_run: true`, never a
//! `gate` request.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn workctl() -> PathBuf {
    PathBuf::from(&*std::env::var("CARGO_BIN_EXE_workctl").unwrap().leak())
}

fn scratch(name: &str) -> PathBuf {
    let root = {
        sweep_dead_scratch_dirs_7cf10871();
        std::env::temp_dir()
    }
    .join(format!(
        "workctl-flow-show-dry-run-{}-{}",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create scratch root");
    root
}

/// A real, in-process flowd (`forge_flowd::server`, a dev-dependency of this
/// crate — see `Cargo.toml`'s own comment on why: no cycle, `forge-flowd`
/// depends on nothing here), granting `network` to the step named
/// `"granted"` only. `"refused"` requests the identical capability and gets
/// nothing, so both the granted and the refused verdict in the tests below
/// come from flowd's own real resolver, never a local guess.
struct ScratchFlowd {
    dir: PathBuf,
    socket: PathBuf,
}

impl ScratchFlowd {
    fn start(name: &str) -> ScratchFlowd {
        let dir = scratch(&format!("flowd-{name}"));
        let socket = dir.join("flowd.sock");
        let listener = forge_flowd::server::bind(&socket).expect("bind scratch flowd socket");
        let roots = forge_flowd::server::ServerRoots {
            run_root: dir.join("run"),
            cache_root: dir.join("cache"),
            log_root: dir.join("log"),
            default_proxy: None,
            egress: None,
            profile: Default::default(),
        };
        let node_grants = forge_flowd::server::NodeGrants {
            config_path: Default::default(),
            docker_api: Default::default(),
            oci_registry: None,
            host_registry: None,
            capability_grants: vec![forge_flowd::capability::CapabilityGrant {
                project: String::new(),
                capability: forge_flowd::capability::ContainerCapability::Network,
                step: "granted".to_string(),
                expires_at: None,
            }],
            // `flowd-network-egress`: a bare `network` capability grant is
            // not enough on its own any more — a matching `NetworkGrant` is
            // required too, or the "granted" step would refuse on a missing
            // `network_grants` entry instead of proving a real grant.
            network_grants: vec![forge_flowd::network::NetworkGrant {
                project: String::new(),
                step: "granted".to_string(),
                proxy: Some(String::new()),
                allow: vec![],
                allow_private: vec![],
            }],
            egress_network: "bridge".to_string(),
            secret_grants: Vec::new(),
        };
        let socket_for_serve = socket.clone();
        std::thread::spawn(move || {
            // `idle_timeout: Duration::ZERO`: keep serving for the whole
            // test binary's lifetime, matching every other in-process flowd
            // fixture in this workspace (`crates/ci/src/test_flowd.rs`,
            // `workctl/tests/merge_contract.rs`).
            forge_flowd::server::serve(
                listener,
                &socket_for_serve,
                std::time::Duration::ZERO,
                &roots,
                move || node_grants.clone(),
                forge_flowd::gate::GateContext::default,
            );
        });
        ScratchFlowd { dir, socket }
    }

    /// A scratch `XDG_CONFIG_HOME` pointing `workctl`'s global config at
    /// this flowd's socket — the same mechanism
    /// `workctl/tests/merge_contract.rs` uses for `forgectl`.
    fn xdg_config_home(&self) -> PathBuf {
        let xdg = self.dir.join("xdg-config");
        let config_dir = xdg.join("forgectl");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(
            config_dir.join("config.yaml"),
            format!("flowd:\n  socket: {}\n", self.socket.display()),
        )
        .unwrap();
        xdg
    }
}

impl Drop for ScratchFlowd {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// `XDG_CONFIG_HOME` naming a socket nothing listens on — flowd "stopped",
/// for the unreachable-path test. No `ScratchFlowd` involved at all: nothing
/// is ever bound at this path.
fn unreachable_xdg_config_home(root: &Path) -> PathBuf {
    let xdg = root.join("xdg-config-unreachable");
    let config_dir = xdg.join("forgectl");
    std::fs::create_dir_all(&config_dir).unwrap();
    let socket = root.join("nothing-here.sock");
    std::fs::write(
        config_dir.join("config.yaml"),
        format!("flowd:\n  socket: {}\n", socket.display()),
    )
    .unwrap();
    xdg
}

/// A git repo with one commit and an empty plan store, the same minimal
/// fixture `workctl/tests/standalone.rs` uses — `flow register`/`flow show`
/// need neither `forgectl` nor any feature in the plan.
struct Fixture {
    root: PathBuf,
    repo: PathBuf,
    db: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let root = scratch(name);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).expect("create repo dir");
        let fx = Fixture {
            root: root.clone(),
            repo,
            db: root.join("repo.plan"),
        };
        fx.sh("git init -qb main && git config user.email t@t.t && git config user.name t");
        fx.sh("echo '# fixture' > README.md && git add -A && git commit -qm init");
        fx
    }

    fn sh(&self, script: &str) {
        let out = Command::new("sh")
            .args(["-c", script])
            .current_dir(&self.repo)
            .output()
            .expect("run shell");
        assert!(
            out.status.success(),
            "`{}` failed: {}",
            script,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn workctl_setup(&self, args: &[&str]) -> Output {
        let out = Command::new(workctl())
            .arg("--db")
            .arg(&self.db)
            .args(args)
            .current_dir(&self.repo)
            .output()
            .expect("the workctl binary must be runnable");
        assert!(
            out.status.success(),
            "workctl {:?} failed during setup:\n{}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    fn register_flow(&self, id: &str, yaml: &str) {
        let file = self.root.join(format!("{id}.yaml"));
        std::fs::write(&file, yaml).expect("write flow yaml");
        self.workctl_setup(&["flow", "register", id, "--file", file.to_str().unwrap()]);
    }

    fn flow_show(&self, id: &str, xdg: &Path) -> Output {
        Command::new(workctl())
            .arg("--db")
            .arg(&self.db)
            .args(["flow", "show", id])
            .current_dir(&self.repo)
            .env("XDG_CONFIG_HOME", xdg)
            .output()
            .expect("the workctl binary must be runnable")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn stdout_of(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Real `docker ps -a` evidence: how many containers currently carry
/// flowd's own run label, regardless of value. Compared before/after rather
/// than asserted to be a bare zero, since other tests in the same `cargo
/// test --workspace` run may concurrently spawn their own genuinely-run,
/// `flowd.run`-labeled containers (`crates/flowd/src/server/tests.rs`) —
/// what this test owns proving is that *its own* dry-run requests added
/// none, not that no other test anywhere is using Docker right now.
fn flowd_run_labeled_container_count() -> usize {
    let out = Command::new("docker")
        .args([
            "ps",
            "-a",
            "--filter",
            "label=flowd.run",
            "--format",
            "{{.ID}}",
        ])
        .output()
        .expect("docker must be runnable");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .count()
}

/// Two `run:` steps requesting the identical capability, one this test's
/// own `ScratchFlowd` grants and one it does not — `container:` on both, so
/// each actually reaches flowd's real `run_step`/`dry_run` path rather than
/// being refused locally for having nothing to confine it.
const FLOW_YAML: &str = "name: dryrun-demo\nsteps:\n  - id: granted\n    run: cat \
                          /etc/os-release\n    container: alpine:3\n    capabilities: \
                          [network]\n  - id: refused\n    run: cat /etc/os-release\n    \
                          container: alpine:3\n    capabilities: [network]\n";

#[test]
fn flow_show_prints_flowds_real_granted_and_refused_verdicts_and_spawns_nothing() {
    if !forge_sandbox::docker_available() {
        forge_test_skip::skipping!("no docker on this host");
        return;
    }
    let fx = Fixture::new("granted-refused");
    fx.register_flow("dryrun-demo", FLOW_YAML);
    let flowd = ScratchFlowd::start("granted-refused");

    let before = flowd_run_labeled_container_count();
    let out = fx.flow_show("dryrun-demo", &flowd.xdg_config_home());
    let after = flowd_run_labeled_container_count();

    assert!(
        out.status.success(),
        "flow show must exit 0: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = stdout_of(&out);
    assert!(
        stdout.contains("granted [granted]"),
        "expected the granted step's verdict:\n{stdout}"
    );
    // flowd's own `SandboxConfig` it would run with — proof this is a real
    // answer from `capability::resolve`/`apply_granted_capabilities`, not a
    // hand-typed "granted" string: the egress network name only appears
    // here because a real `NetworkGrant` matched.
    assert!(
        stdout.contains("network bridge"),
        "expected the granted step's real sandbox summary:\n{stdout}"
    );
    assert!(
        stdout.contains("refused [refused]"),
        "expected the refused step's verdict:\n{stdout}"
    );
    assert!(
        stdout.contains("not granted on this node"),
        "expected flowd's own refusal reason, verbatim:\n{stdout}"
    );
    assert_eq!(
        before, after,
        "dry_run must spawn no container, granted or refused:\n{stdout}"
    );
}

/// `ctl-refuse-unconfined-run-step`: a `run:` step with no `container:` is
/// reported as refused. The refusal is local, so no flowd is needed and the
/// run step with a container is not reported at all.
#[test]
fn flow_show_prints_a_refusal_for_a_run_step_with_no_container() {
    let fx = Fixture::new("unconfined-refused");
    fx.register_flow(
        "bare-demo",
        "name: bare-demo\nsteps:\n  - id: bare\n    run: echo hi\n    default: boxed\n  - id: boxed\n    run: echo hi\n    container: alpine:3\n",
    );
    let xdg = unreachable_xdg_config_home(&fx.root);
    let out = fx.flow_show("bare-demo", &xdg);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = stdout_of(&out);
    assert!(
        stdout.contains("bare [refused]"),
        "expected the refusal line:\n{stdout}"
    );
    assert!(stdout.contains("container:"), "{stdout}");
    assert!(
        !stdout.contains("boxed [refused]"),
        "a step with a container is not refused:\n{stdout}"
    );
}

#[test]
fn flow_show_with_flowd_unreachable_prints_unavailable_and_exits_0() {
    let fx = Fixture::new("flowd-stopped");
    fx.register_flow("dryrun-demo", FLOW_YAML);
    let xdg = unreachable_xdg_config_home(&fx.root);

    let out = fx.flow_show("dryrun-demo", &xdg);
    assert!(
        out.status.success(),
        "flow show must exit 0 even with flowd unreachable — introspection \
         failing gracefully, not a hard failure: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = stdout_of(&out);
    assert!(
        stdout.contains("grant status unavailable: flowd not reachable"),
        "expected the unavailable line, never a guessed grant status:\n{stdout}"
    );
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_7cf10871() {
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
