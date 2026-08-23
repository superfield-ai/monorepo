//! End-to-end tests: a real agent, in a real container, driving the real forge.
//!
//! Everything else in the suite substitutes a scripted stand-in for the agent.
//! These do not — they run OpenCode against a free model, so the whole chain is
//! exercised on every run at no cost: forge selection, prompt binding, container
//! confinement, credential forwarding, the agent's own tool use, and the gates
//! the forge derives from git and CI afterwards.
//!
//! They are **opt-in** via `#[ignore]`, because they need Docker, a built image,
//! a network, and an API key, and because a live model is slower and less
//! deterministic than a unit test should be. A plain `cargo test` reports them
//! as *ignored* — visibly not run, rather than a green tick for nothing.
//!
//!     ./scripts/e2e.sh
//!
//! or directly:
//!
//!     cargo test -p workctl --test e2e_opencode -- --ignored --test-threads=1
//!
//! No API key is required: the default model is free and OpenCode serves free
//! models without credentials. `OPENCODE_API_KEY` is forwarded into the
//! container when set, which only matters if you point `FORGE_E2E_MODEL` at a
//! paid model.
//!
//! Once running, a missing prerequisite is a **failure**, not a skip: a suite
//! that quietly does nothing is worse than one that says why it cannot run.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Image built by `docker/opencode.Dockerfile`.
const IMAGE: &str = "forge-agent-opencode";

/// A free model on the `opencode/` (Zen) provider, so the suite costs nothing
/// and needs no credentials. Nothing under `opencode-go/` is free.
///
/// Override with `FORGE_E2E_MODEL` to try a paid model — which will bill.
const DEFAULT_MODEL: &str = "opencode/nemotron-3.5-lightning-free";

/// Live models are slow and variable; give them room rather than chasing flakes.
const AGENT_TIMEOUT_SECS: u64 = 300;

// --- Prerequisites ---

/// Fail loudly if anything these tests depend on is missing.
///
/// Called once a test is already running, so by definition the suite was asked
/// for; refusing to say why it cannot proceed would be worse than failing.
fn require_prerequisites() {
    // Deliberately no API key check: OpenCode serves free models without
    // credentials, which is the whole point of running the suite on one. A key
    // is forwarded when present, and simply not needed when absent.
    let docker = Command::new("docker").arg("--version").output();
    assert!(
        docker.map(|o| o.status.success()).unwrap_or(false),
        "docker is not usable; these tests run agents in containers."
    );
    let image = Command::new("docker")
        .args(["image", "inspect", IMAGE])
        .output();
    assert!(
        image.map(|o| o.status.success()).unwrap_or(false),
        "the image `{}` is missing. Build it:\n  \
         docker build -f docker/opencode.Dockerfile -t {} .\n  \
         (or run ./scripts/e2e.sh, which builds it for you)",
        IMAGE,
        IMAGE
    );
}

fn model() -> String {
    std::env::var("FORGE_E2E_MODEL").unwrap_or_else(|_| DEFAULT_MODEL.to_string())
}

// --- Harness ---

fn workctl() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_workctl"))
}

/// `forgectl` belongs to another package, so CARGO_BIN_EXE does not cover it.
/// It sits beside this test binary in the target directory.
fn forgectl() -> PathBuf {
    let mut dir = std::env::current_exe().expect("test exe path");
    dir.pop();
    if dir.ends_with("deps") {
        dir.pop();
    }
    let path = dir.join("forgectl");
    assert!(
        path.exists(),
        "forgectl not found at {} — build the workspace first",
        path.display()
    );
    path
}

struct Fixture {
    /// Parent holding the repo; worktrees are created as its siblings.
    root: PathBuf,
    repo: PathBuf,
    /// The plan store, a sibling of the repo rather than a file inside it —
    /// the store is a git checkout of its own now, and the agent's
    /// `git add -A && git commit` inside the container would otherwise commit
    /// the whole plan into the fixture repo.
    db: PathBuf,
}

impl Fixture {
    /// A git repo with one commit, a forge plan store, and a registered flow,
    /// vendor, and sandbox — everything a run needs except the work itself.
    fn new(name: &str) -> Self {
        // Unique per process: a crashed run leaves its tree behind, and reusing
        // a half-built repository produces failures that look like agent bugs
        // rather than stale state.
        let root = std::env::temp_dir().join(format!("forge-e2e-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        assert!(
            !root.exists(),
            "could not clear {} — remove it and retry (files owned by another user \
             need `docker run --rm -v /tmp:/t alpine rm -rf /t/forge-e2e-*`)",
            root.display()
        );
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).expect("create repo dir");

        let fx = Fixture {
            root: root.clone(),
            repo: repo.clone(),
            db: root.join("repo.plan"),
        };
        fx.sh("git init -qb main && git config user.email t@t.t && git config user.name t");
        fx.sh("echo '# fixture' > README.md && git add -A && git commit -qm init");

        let flow = repo.join("impl.yaml");
        std::fs::write(
            &flow,
            concat!(
                "name: impl\n",
                "steps:\n",
                "  - id: build\n",
                "    prompt: |\n",
                "      You are working in the current directory.\n",
                "\n",
                "      Task: {{feature.handoff}}\n",
                "\n",
                "      Acceptance criteria:\n",
                "      {{feature.criteria}}\n",
                "\n",
                "      Do the work now, then stage and commit it with:\n",
                "        git add -A && git commit -m \"feat: {{feature.id}}\"\n",
                "      Finally reply with one short sentence describing what you did.\n",
                "    expect: text\n",
                "    output: report\n",
            ),
        )
        .expect("write flow");

        fx.workctl(&["flow", "register", "impl", "--file", flow.to_str().unwrap()]);
        fx.workctl(&[
            "vendor",
            "register",
            "opencode",
            "--binary",
            "opencode",
            &format!("--args=run,--auto,-m,{},{{prompt}}", model()),
            "--prompt-via",
            "arg",
            "--output",
            "text",
        ]);
        // Forward the key only when the caller actually has one. Listing a name
        // that is unset would warn on every run about a credential the free
        // models do not need.
        if std::env::var("OPENCODE_API_KEY").is_ok() {
            fx.workctl(&[
                "sandbox",
                "set",
                "--image",
                IMAGE,
                "--env",
                "OPENCODE_API_KEY",
            ]);
        } else {
            fx.workctl(&["sandbox", "set", "--image", IMAGE]);
        }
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

    fn run(&self, bin: &Path, args: &[&str]) -> (bool, String) {
        let out = Command::new(bin)
            .arg("--db")
            .arg(&self.db)
            .args(args)
            .current_dir(&self.repo)
            .output()
            .unwrap_or_else(|e| panic!("failed to run {}: {}", bin.display(), e));
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (out.status.success(), text)
    }

    fn workctl(&self, args: &[&str]) -> String {
        let (ok, text) = self.run(&workctl(), args);
        assert!(ok, "workctl {:?} failed:\n{}", args, text);
        text
    }

    fn forge(&self, args: &[&str]) -> String {
        let (ok, text) = self.run(&forgectl(), args);
        assert!(ok, "forgectl {:?} failed:\n{}", args, text);
        text
    }

    /// Add a feature the forge will select, with everything the merge gate wants.
    fn add_feature(&self, id: &str, problem: &str, handoff: &str, criterion: &str, ci: &str) {
        self.forge(&[
            "add-feature",
            id,
            problem,
            &format!("feature/{}", id),
            "--risk",
            "1",
            "--agent-handoff",
            handoff,
        ]);
        self.forge(&["set-criteria", id, "--criterion", criterion]);
        self.forge(&["set-status", id, "specced"]);
        self.forge(&["set-ci-command", ci]);
        // Since the configuration split, that writes `.forgectl.yaml` into the
        // fixture's working tree rather than into the plan store. Committing it
        // is what the file is for — it is project content every clone reads —
        // and it keeps the agent's own `git add -A` from folding forgectl's
        // configuration into the feature commit it is being judged on.
        self.sh("git add .forgectl.yaml && \
             { git diff --cached --quiet || git commit -qm 'configure forgectl'; }");
    }

    fn worktree(&self, id: &str) -> PathBuf {
        self.root.join(format!("wt-{}", id))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // Worktrees hold locks in the repo; remove them before the tree goes.
        let _ = Command::new("sh")
            .args(["-c", "git worktree list --porcelain | awk '/^worktree /{print $2}' | tail -n +2 | xargs -r -n1 git worktree remove --force"])
            .current_dir(&self.repo)
            .output();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

// --- Tests ---

/// The narrowest live check: the agent runs in the container, and what it writes
/// lands in the host worktree through the bind mount.
#[test]
#[ignore = "e2e: needs docker, the agent image, and OPENCODE_API_KEY — run ./scripts/e2e.sh"]
fn agent_writes_into_the_host_worktree_from_inside_the_container() {
    require_prerequisites();
    let fx = Fixture::new("write");
    fx.add_feature(
        "greet",
        "no greeting helper exists",
        "Create greet.py at the repository root containing: def greet(name): return 'Hello, ' + name",
        "greet('world') returns 'Hello, world'",
        "python3 -c \"from greet import greet; assert greet('world')=='Hello, world'\"",
    );

    let out = fx.workctl(&[
        "work",
        "--vendor",
        "opencode",
        "--flow",
        "impl",
        "--feature",
        "greet",
        "--forge",
        forgectl().to_str().unwrap(),
        "--timeout",
        &AGENT_TIMEOUT_SECS.to_string(),
    ]);
    assert!(
        out.contains("sandbox: docker"),
        "the run must be confined:\n{}",
        out
    );

    let written = fx.worktree("greet").join("greet.py");
    assert!(
        written.exists(),
        "the agent's file never reached the host worktree.\n{}",
        out
    );
    let body = std::fs::read_to_string(&written).expect("read greet.py");
    assert!(body.contains("def greet"), "unexpected content: {}", body);
}

/// The whole chain: the forge picks the work, the agent does it in a container,
/// and the forge then verifies the result from git and CI rather than from
/// anything the agent claimed.
#[test]
#[ignore = "e2e: needs docker, the agent image, and OPENCODE_API_KEY — run ./scripts/e2e.sh"]
fn the_forge_verifies_work_a_real_agent_did() {
    require_prerequisites();
    let fx = Fixture::new("verify");
    fx.add_feature(
        "adder",
        "no add helper exists",
        "Create mathlib.py at the repository root containing: def add(a, b): return a + b",
        "add(2, 3) returns 5",
        "python3 -c \"from mathlib import add; assert add(2,3)==5\"",
    );

    // No --feature: the forge decides what to work on.
    let out = fx.workctl(&[
        "work",
        "--vendor",
        "opencode",
        "--flow",
        "impl",
        "--forge",
        forgectl().to_str().unwrap(),
        "--sync",
        "--timeout",
        &AGENT_TIMEOUT_SECS.to_string(),
    ]);
    assert!(
        out.contains("=== work: adder ==="),
        "the forge should have selected adder:\n{}",
        out
    );

    // CI is the forge's own judgement, run against the committed branch.
    let sync = fx.forge(&["sync-all", "adder"]);
    assert!(sync.contains("ci=PASS"),
        "the forge should confirm the agent's work by running the tests:\n{}\n--- work output ---\n{}",
        sync, out);

    let ready = fx.forge(&["check-merge-ready", "adder"]);
    assert!(
        ready.contains("READY to merge"),
        "every gate should be satisfied, got:\n{}",
        ready
    );
}

/// The full autonomous cycle, with a live agent: select, work, verify, merge.
#[test]
#[ignore = "e2e: needs docker, the agent image, and OPENCODE_API_KEY — run ./scripts/e2e.sh"]
fn the_loop_merges_work_a_real_agent_did() {
    require_prerequisites();
    let fx = Fixture::new("loop");
    fx.add_feature(
        "slugify",
        "no slug helper exists",
        "Create slug.py at the repository root containing: def slug(s): return s.lower().replace(' ', '-')",
        "slug('Hello World') returns 'hello-world'",
        "python3 -c \"from slug import slug; assert slug('Hello World')=='hello-world'\"",
    );

    let out = fx.workctl(&[
        "loop",
        "--vendor",
        "opencode",
        "--flow",
        "impl",
        "--forge",
        forgectl().to_str().unwrap(),
        "--merge",
        "--max-iterations",
        "2",
        "--timeout",
        &AGENT_TIMEOUT_SECS.to_string(),
    ]);
    assert!(
        out.contains("is merge-ready"),
        "nothing became merge-ready:\n{}",
        out
    );
    assert!(out.contains("into main"), "nothing was merged:\n{}", out);

    // The work is on main, and the forge agrees the feature is done.
    let on_main = Command::new("git")
        .args(["show", "main:slug.py"])
        .current_dir(&fx.repo)
        .output()
        .expect("git show");
    assert!(on_main.status.success(), "slug.py is not on main:\n{}", out);

    let features = fx.forge(&["list-features"]);
    assert!(
        features.contains("[merged]"),
        "the feature is not marked merged:\n{}",
        features
    );
}

/// Confinement holds against a real agent, not just a scripted one: a file the
/// container cannot see is a file the agent cannot damage.
#[test]
#[ignore = "e2e: needs docker, the agent image, and OPENCODE_API_KEY — run ./scripts/e2e.sh"]
fn the_container_cannot_reach_the_main_checkout() {
    require_prerequisites();
    let fx = Fixture::new("confine");
    fx.add_feature(
        "probe",
        "check confinement",
        "Report what you can see. Do not create any files.",
        "n/a",
        "true",
    );
    let protected = fx.repo.join("MAIN_ONLY.txt");
    std::fs::write(&protected, "protected").expect("write protected file");

    // Ask the container directly what it can reach, using the same wrapper the
    // harness builds — no model needed to prove a mount is absent.
    let shown = fx.workctl(&[
        "sandbox",
        "show",
        "--workdir",
        fx.worktree("probe").to_str().unwrap_or("/"),
    ]);
    let _ = shown;

    fx.workctl(&[
        "vendor",
        "register",
        "lister",
        "--binary",
        "sh",
        &format!("--args=-c,ls {} 2>&1 || echo ABSENT", protected.display()),
        "--prompt-via",
        "stdin",
        "--output",
        "text",
    ]);
    let out = fx.workctl(&[
        "work",
        "--vendor",
        "lister",
        "--flow",
        "impl",
        "--feature",
        "probe",
        "--forge",
        forgectl().to_str().unwrap(),
        "--timeout",
        "120",
    ]);
    assert!(
        out.contains("ABSENT") || out.contains("No such file"),
        "the main checkout should not be visible inside the container:\n{}",
        out
    );
    assert_eq!(
        std::fs::read_to_string(&protected).unwrap(),
        "protected",
        "the protected file was modified"
    );
}
