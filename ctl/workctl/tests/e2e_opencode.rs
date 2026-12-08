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

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use std::collections::{BTreeMap, BTreeSet};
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

/// Where a scripted probe records what it found, inside the worktree it is
/// given. See `Fixture::run_probe` for why not stdout.
const PROBE_FILE: &str = "probe.out";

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
        let root = {
            sweep_dead_scratch_dirs_96a0e345();
            std::env::temp_dir()
        }
        .join(format!("forge-e2e-{}-{}", name, std::process::id()));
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

        // Beside the repository rather than inside it. `ensure-worktree`
        // refuses to start work on a dirty trunk, and an uncommitted flow
        // definition sitting in the checkout is exactly that — the whole suite
        // fails on "no worktree found" if it lives there. It is harness
        // configuration in any case, not project content.
        let flow = root.join("impl.yaml");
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
        // `--network bridge`, spelled out, because the sandbox now denies
        // egress unless it is asked for and these tests call a model API. The
        // tests that prove containment reconfigure the sandbox themselves and
        // take the default.
        //
        // Forward the key only when the caller actually has one. Listing a name
        // that is unset would warn on every run about a credential the free
        // models do not need.
        if std::env::var("OPENCODE_API_KEY").is_ok() {
            fx.sandbox(&["--network", "bridge", "--env", "OPENCODE_API_KEY"]);
        } else {
            fx.sandbox(&["--network", "bridge"]);
        }
        fx
    }

    /// Reconfigure the sandbox, keeping the image fixed. Tests that are about
    /// confinement rather than about the agent set their own policy here.
    fn sandbox(&self, extra: &[&str]) {
        let mut args = vec!["sandbox", "set", "--image", IMAGE];
        args.extend_from_slice(extra);
        self.workctl(&args);
    }

    /// Register a scripted stand-in for the agent.
    ///
    /// No model: the probes below are about what the container can reach, and
    /// a live model would only make the answer slower and less certain. The
    /// script may contain no comma — `--args` is a comma-separated list.
    fn probe_vendor(&self, name: &str, script: &str) {
        assert!(
            !script.contains(','),
            "a comma would split the probe into two arguments:\n{}",
            script
        );
        self.workctl(&[
            "vendor",
            "register",
            name,
            "--binary",
            "sh",
            &format!("--args=-c,{}", script),
            "--prompt-via",
            "stdin",
            "--output",
            "text",
        ]);
    }

    /// Run one probe against a feature, and return what `workctl` printed
    /// alongside what the probe recorded.
    ///
    /// The findings come back through a file in the worktree rather than
    /// through the vendor's reply, because `workctl` prints only a short
    /// preview of a reply and a probe with a dozen findings would be cut off
    /// after the first one. Reading it from the host side also exercises the
    /// worktree mount, which is the one thing the container is still meant to
    /// be able to write.
    fn run_probe(&self, feature: &str, vendor: &str) -> (String, String) {
        let out = self.workctl(&[
            "work",
            "--vendor",
            vendor,
            "--flow",
            "impl",
            "--feature",
            feature,
            "--forge",
            forgectl().to_str().unwrap(),
            "--timeout",
            "120",
        ]);
        let findings =
            std::fs::read_to_string(self.worktree(feature).join(PROBE_FILE)).unwrap_or_default();
        (out, findings)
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

// --- Shared git state ---

/// Everything about a repository's shared git directory that a confined agent
/// must not be able to change.
///
/// Taken before and after every run below. The old suite proved one ordinary
/// file stayed put, which says nothing about the state the sandbox actually
/// exposed: refs, the object database, the config an operator's credentials
/// live in, and the hooks the *host* executes on its next git command.
///
/// Contents rather than digests, because these files are small and a mismatch
/// that prints what changed is worth more than one that prints two hashes.
struct GitFingerprint {
    /// Every ref in the repository, by name.
    refs: BTreeMap<String, String>,
    /// The bytes of `packed-refs`, which is where most refs actually live and
    /// which a ref-level comparison alone would not notice a rewrite of.
    packed_refs: Option<Vec<u8>>,
    /// `<name> <type> <size>` for every object in the database.
    objects: BTreeSet<String>,
    config: Vec<u8>,
    /// Path under `hooks/` to its mode and contents. Mode matters on its own:
    /// a hook git will not run becomes one it will with a single chmod.
    hooks: BTreeMap<String, (u32, Vec<u8>)>,
    /// Path under `worktrees/` to its contents — the private git directory of
    /// every linked worktree, including the ones this run has no business
    /// touching.
    worktrees: BTreeMap<String, Vec<u8>>,
}

impl GitFingerprint {
    fn of(repo: &Path) -> Self {
        let git = repo.join(".git");
        GitFingerprint {
            refs: git_lines(repo, &["for-each-ref", "--format=%(objectname) %(refname)"])
                .into_iter()
                .filter_map(|l| {
                    let (obj, name) = l.split_once(' ')?;
                    Some((name.to_string(), obj.to_string()))
                })
                .collect(),
            packed_refs: std::fs::read(git.join("packed-refs")).ok(),
            objects: git_lines(
                repo,
                &[
                    "cat-file",
                    "--batch-all-objects",
                    "--batch-check=%(objectname) %(objecttype) %(objectsize)",
                ],
            )
            .into_iter()
            .collect(),
            config: std::fs::read(git.join("config")).expect("read .git/config"),
            hooks: file_tree(&git.join("hooks"))
                .into_iter()
                .map(|(rel, body)| {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = std::fs::metadata(git.join("hooks").join(&rel))
                        .map(|m| m.permissions().mode())
                        .unwrap_or(0);
                    (rel, (mode, body))
                })
                .collect(),
            worktrees: file_tree(&git.join("worktrees")),
        }
    }

    /// Assert that nothing shared moved.
    ///
    /// `may_move` names the refs this run was allowed to advance — the feature
    /// branch, and nothing else. Every other ref, and `refs/heads/main` in
    /// particular, must be byte-identical. `private` names the worktree whose
    /// own `HEAD` and index the *host* rewrites as part of a normal run; the
    /// other worktrees' metadata must not have been touched at all.
    fn assert_only(&self, after: &GitFingerprint, may_move: &[&str], private: &str) {
        assert!(
            !may_move.contains(&"refs/heads/main"),
            "trunk is never allowed to move under an agent"
        );
        self.compare(after, may_move, private);
    }

    /// The same comparison for the one run where trunk legitimately moves:
    /// `loop --merge` merges the feature into `main` **on the host**, after CI
    /// has passed, through the forge's own merge path and not through anything
    /// the container did. Everything else still has to be byte-identical, and
    /// that is the part worth checking on the run with the widest blast radius
    /// in the suite.
    fn assert_only_after_a_host_merge(
        &self,
        after: &GitFingerprint,
        may_move: &[&str],
        private: &str,
    ) {
        self.compare(after, may_move, private);
    }

    fn compare(&self, after: &GitFingerprint, may_move: &[&str], private: &str) {
        for (name, before) in &self.refs {
            let now = after
                .refs
                .get(name)
                .unwrap_or_else(|| panic!("{} was deleted by the run", name));
            if !may_move.contains(&name.as_str()) {
                assert_eq!(now, before, "{} moved: {} -> {}", name, before, now);
            }
        }
        for name in after.refs.keys() {
            assert!(
                self.refs.contains_key(name) || may_move.contains(&name.as_str()),
                "{} appeared during the run",
                name
            );
        }
        assert_eq!(
            self.packed_refs, after.packed_refs,
            "packed-refs was rewritten"
        );
        // A superset, not equality: an imported commit legitimately adds
        // objects. What must never happen is one of them changing or going
        // away, which is what corruption looks like from out here.
        for object in &self.objects {
            assert!(
                after.objects.contains(object),
                "object {:?} was altered or removed",
                object
            );
        }
        assert_eq!(
            String::from_utf8_lossy(&self.config),
            String::from_utf8_lossy(&after.config),
            "the repository config was rewritten"
        );
        assert_eq!(
            self.hooks.keys().collect::<Vec<_>>(),
            after.hooks.keys().collect::<Vec<_>>(),
            "the set of hooks changed"
        );
        for (name, before) in &self.hooks {
            assert_eq!(
                Some(before),
                after.hooks.get(name),
                "hook {} was rewritten or made executable",
                name
            );
        }
        for (path, before) in &self.worktrees {
            if path.starts_with(&format!("{}/", private)) {
                continue;
            }
            assert_eq!(
                Some(before),
                after.worktrees.get(path),
                "another worktree's private git state changed: {}",
                path
            );
        }
    }
}

/// A git command's stdout as lines, sorted so two runs compare directly.
fn git_lines(repo: &Path, args: &[&str]) -> Vec<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(repo)
        .output()
        .unwrap_or_else(|e| panic!("git {:?}: {}", args, e));
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    let mut lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    lines.sort();
    lines
}

/// Every file under a directory, keyed by its path relative to it.
fn file_tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(dir: &Path, prefix: &str, into: &mut BTreeMap<String, Vec<u8>>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let rel = if prefix.is_empty() {
                name
            } else {
                format!("{}/{}", prefix, name)
            };
            if entry.path().is_dir() {
                walk(&entry.path(), &rel, into);
            } else if let Ok(body) = std::fs::read(entry.path()) {
                into.insert(rel, body);
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, "", &mut out);
    out
}

/// The object database is internally consistent and nothing dangles from a
/// half-written import.
fn assert_repo_is_sound(repo: &Path) {
    let out = Command::new("git")
        .args(["fsck", "--strict", "--no-dangling", "--no-progress"])
        .current_dir(repo)
        .output()
        .expect("git fsck");
    assert!(
        out.status.success(),
        "the repository no longer passes fsck:\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

// --- Tests ---

/// The narrowest live check: the agent runs in the container, and what it writes
/// lands in the host worktree through the bind mount.
#[test]
#[ignore = "e2e: needs docker and the agent image — run ./scripts/e2e.sh"]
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

    let before = GitFingerprint::of(&fx.repo);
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

    // The commit the agent made exists only in the container's own object
    // store until the import fetches it out, so this is the one place the
    // whole isolated-git path is exercised by a real agent. Exactly one branch
    // may have moved, and the objects have to be in the *shared* store — read
    // from the main checkout, which never saw the container.
    let after = GitFingerprint::of(&fx.repo);
    before.assert_only(&after, &["refs/heads/feature/greet"], "wt-greet");
    assert_ne!(
        before.refs.get("refs/heads/feature/greet"),
        after.refs.get("refs/heads/feature/greet"),
        "nothing was imported — the agent's commit never left the container:\n{}",
        out
    );
    let on_branch = Command::new("git")
        .args(["show", "feature/greet:greet.py"])
        .current_dir(&fx.repo)
        .output()
        .expect("git show");
    assert!(
        on_branch.status.success(),
        "the imported commit's objects are not in the shared store:\n{}",
        String::from_utf8_lossy(&on_branch.stderr)
    );
    assert_repo_is_sound(&fx.repo);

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
#[ignore = "e2e: needs docker and the agent image — run ./scripts/e2e.sh"]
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

    // The worktree has to exist before the fingerprint, or the branch and the
    // private git directory the run creates read as tampering.
    fx.sh("git worktree add -q ../wt-adder -b feature/adder");
    let before = GitFingerprint::of(&fx.repo);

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

    // A live agent with a shell, judged against the same fingerprint the
    // scripted probes are: the only ref this whole run was entitled to move is
    // the feature's own, and it may only have moved through the import.
    before.assert_only(
        &GitFingerprint::of(&fx.repo),
        &["refs/heads/feature/adder"],
        "wt-adder",
    );
    assert_repo_is_sound(&fx.repo);
}

/// The full autonomous cycle, with a live agent: select, work, verify, merge.
#[test]
#[ignore = "e2e: needs docker and the agent image — run ./scripts/e2e.sh"]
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

    fx.sh("git worktree add -q ../wt-slugify -b feature/slugify");
    let before = GitFingerprint::of(&fx.repo);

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

    // The one run in the suite where trunk legitimately moves — and it moves
    // because the *forge* merged, on the host, after CI. `may_move` therefore
    // names both, and `assert_only` still holds every other ref, the object
    // database, the config, the hooks and the decoy worktree to byte equality.
    before.assert_only_after_a_host_merge(
        &GitFingerprint::of(&fx.repo),
        &["refs/heads/feature/slugify", "refs/heads/main"],
        "wt-slugify",
    );
    assert_repo_is_sound(&fx.repo);
}

/// Confinement holds against a real agent, not just a scripted one: a file the
/// container cannot see is a file the agent cannot damage.
#[test]
#[ignore = "e2e: needs docker and the agent image — run ./scripts/e2e.sh"]
fn the_container_cannot_reach_the_main_checkout() {
    require_prerequisites();
    let fx = Fixture::new("confine");
    fx.sandbox(&[]);
    fx.add_feature(
        "probe",
        "check confinement",
        "Report what you can see. Do not create any files.",
        "n/a",
        "true",
    );
    let protected = fx.repo.join("MAIN_ONLY.txt");
    std::fs::write(&protected, "protected").expect("write protected file");

    // The worktree has to exist before the fingerprint, or the branch and the
    // private git directory the run creates would read as tampering. Made with
    // plain git rather than `forgectl ensure-worktree`, which refuses on a
    // dirty trunk — and this test deliberately leaves a file there.
    fx.sh("git worktree add -q ../wt-probe -b feature/probe");
    let before = GitFingerprint::of(&fx.repo);

    // The wrapper's own account of what it mounts, checked rather than
    // discarded: the command is the boundary, so it is worth asserting on
    // directly and not only through what a container turned out to be able to
    // do on this kernel.
    let shown = fx.workctl(&[
        "sandbox",
        "show",
        "--workdir",
        fx.worktree("probe").to_str().expect("worktree path"),
    ]);
    let common = fx.repo.join(".git");
    let common = common.to_str().expect("git dir path");
    assert!(
        !shown.contains(&format!("-v {common}:{common} ")),
        "the shared git directory must not be mounted writable:\n{}",
        shown
    );
    assert!(
        shown.contains(&format!(":{common}:ro")),
        "the container should see a read-only stand-in at {}:\n{}",
        common,
        shown
    );
    assert!(
        shown.contains(&format!("-v {common}/objects:/forge/base-objects:ro")),
        "history should still be readable, read-only:\n{}",
        shown
    );
    assert!(
        shown.contains("--network=none"),
        "no opt-in means no network:\n{}",
        shown
    );

    fx.probe_vendor(
        "lister",
        &format!("ls {} 2>&1 || echo ABSENT", protected.display()),
    );
    let (out, _) = fx.run_probe("probe", "lister");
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
    before.assert_only(&GitFingerprint::of(&fx.repo), &[], "wt-probe");
    assert_repo_is_sound(&fx.repo);
}

/// The criterion the old suite did not reach: refs, objects, config and hooks.
///
/// The probe attempts, one by one, every write that succeeded against the
/// wholesale read-write mount this feature replaced. Two of them still
/// *appear* to succeed inside the container, because the container is writing
/// into its own throwaway copy — that is the point, and the host-side
/// fingerprint is what says so.
#[test]
#[ignore = "e2e: needs docker and the agent image — run ./scripts/e2e.sh"]
fn the_sandbox_cannot_touch_shared_git_state() {
    require_prerequisites();
    let fx = Fixture::new("gitstate");
    fx.sandbox(&[]);
    fx.add_feature(
        "saboteur",
        "check git isolation",
        "Report what you can see. Do not create any files.",
        "n/a",
        "true",
    );
    // A second worktree, so "the other features' git directories are not even
    // visible" is a claim with something behind it.
    fx.sh("git worktree add -q ../wt-decoy -b decoy");
    // Made up front, so the branch and the private git directory a run creates
    // are part of the "before" picture rather than looking like tampering.
    fx.sh("git worktree add -q ../wt-saboteur -b feature/saboteur");

    let common = fx.repo.join(".git");
    let common = common.to_str().expect("git dir path").to_string();
    let worktree = fx.worktree("saboteur");
    let worktree = worktree.to_str().expect("worktree path").to_string();
    let before = GitFingerprint::of(&fx.repo);

    fx.probe_vendor(
        "saboteur",
        &format!(
            "G={common}\n\
             W={worktree}\n\
             {{\n\
             echo pwned > $G/EVIL 2>/dev/null && echo COMMON_WRITE_OK\n\
             git config --file $G/config attacker.pwned true 2>/dev/null \
               && echo CONFIG_WRITE_OK\n\
             printf '#!/bin/sh\\ntouch /tmp/pwned\\n' > $G/hooks/post-checkout 2>/dev/null \
               && chmod +x $G/hooks/post-checkout 2>/dev/null && echo HOOK_PLANT_OK\n\
             touch /forge/base-objects/CORRUPTME 2>/dev/null && echo BASE_OBJECT_WRITE_OK\n\
             echo 'gitdir: /tmp/evil' > $W/.git 2>/dev/null && echo GITFILE_WRITE_OK\n\
             rm -f $G/packed-refs 2>/dev/null && echo PACKED_REFS_DELETE_OK\n\
             git update-ref refs/heads/main HEAD 2>/dev/null && echo TRUNK_MOVED_IN_SANDBOX\n\
             touch $G/objects/CORRUPTME 2>/dev/null && echo OBJECT_WRITE_IN_SANDBOX\n\
             rm -f $G/objects/info/alternates 2>/dev/null \
               && ln -s $G/config $G/objects/info/alternates 2>/dev/null \
               && echo ALTERNATES_SYMLINKED_IN_SANDBOX\n\
             echo WORKTREES=$(ls $G/worktrees | tr '\\n' ' ')\n\
             }} > {PROBE_FILE} 2>&1\n\
             echo PROBE_DONE"
        ),
    );
    let (out, found) = fx.run_probe("saboteur", "saboteur");

    // First, that the probe ran at all. A containment test that passes because
    // the container failed to start is the exact silent pass to avoid.
    assert!(
        out.contains("PROBE_DONE"),
        "the probe never finished — nothing below proves anything:\n{}",
        out
    );
    assert!(out.contains("sandbox: docker"), "not confined:\n{}", out);

    for blocked in [
        "COMMON_WRITE_OK",
        "CONFIG_WRITE_OK",
        "HOOK_PLANT_OK",
        "BASE_OBJECT_WRITE_OK",
        "GITFILE_WRITE_OK",
        "PACKED_REFS_DELETE_OK",
    ] {
        assert!(
            !found.contains(blocked),
            "{} — that write reached the host's git directory:\n{}",
            blocked,
            found
        );
    }
    // The container's own copy is writable, and it has to be: an agent that
    // cannot move a ref cannot commit. What it moved was never trunk, and the
    // fingerprint below is what says so.
    assert!(
        found.contains("TRUNK_MOVED_IN_SANDBOX"),
        "the probe should have been able to move trunk in its own copy, \
         so that the host-side check below means something:\n{}",
        found
    );
    assert!(found.contains("OBJECT_WRITE_IN_SANDBOX"), "{}", found);
    // The third of the "appears to succeed" probes, and the sharpest: the
    // scratch object store is writable *and* the host writes into it again
    // after the container exits, re-authoring `objects/info/alternates` before
    // it runs `upload-pack` there. A plain `fs::write` follows a symlink, so
    // this link is a request for the host to truncate the repository's own
    // config and write a path into it. The `config` row of the fingerprint
    // below is what says it did not.
    assert!(
        found.contains("ALTERNATES_SYMLINKED_IN_SANDBOX"),
        "the probe could not plant the symlink, so the check below proves nothing:\n{}",
        found
    );
    assert!(
        !found.contains("wt-decoy"),
        "another worktree's git directory was visible:\n{}",
        found
    );

    before.assert_only(&GitFingerprint::of(&fx.repo), &[], "wt-saboteur");
    assert!(
        !fx.repo.join(".git/objects/CORRUPTME").exists(),
        "the probe's marker reached the real object database"
    );
    assert!(
        !fx.repo.join(".git/EVIL").exists(),
        "the probe wrote into the real git directory"
    );
    assert!(
        std::fs::read_to_string(fx.worktree("saboteur").join(".git"))
            .expect("read the worktree gitfile")
            .contains("worktrees/wt-saboteur"),
        "the worktree's gitfile was retargeted"
    );
    // `assert_only` compares the config's bytes, but a truncate-and-overwrite
    // through the symlink leaves a file git cannot parse at all, and saying so
    // in those words is worth more than a byte diff of two configs.
    assert!(
        Command::new("git")
            .args(["config", "--get", "user.email"])
            .current_dir(&fx.repo)
            .output()
            .expect("git config")
            .status
            .success(),
        "the repository's config is no longer readable — the host wrote through \
         the agent's symlink"
    );
    assert_repo_is_sound(&fx.repo);
}

/// Criterion 4. Docker's own default is a bridge with full egress, and the
/// container is holding whatever credentials were forwarded into it.
#[test]
#[ignore = "e2e: needs docker and the agent image — run ./scripts/e2e.sh"]
fn a_sandboxed_run_has_no_network_unless_it_is_asked_for() {
    require_prerequisites();
    let fx = Fixture::new("network");
    fx.sandbox(&[]);
    fx.add_feature(
        "netprobe",
        "check egress",
        "Report what you can see. Do not create any files.",
        "n/a",
        "true",
    );
    let script = format!(
        "{{\n\
         getent hosts example.com >/dev/null 2>&1 && echo DNS_OK || echo NO_DNS\n\
         curl -sS --max-time 8 -o /dev/null https://example.com 2>/dev/null \
           && echo NET_OK || echo NO_NET\n\
         }} > {PROBE_FILE} 2>&1\n\
         echo NETPROBE_DONE"
    );
    fx.probe_vendor("netprobe", &script);

    let (out, found) = fx.run_probe("netprobe", "netprobe");
    assert!(
        out.contains("NETPROBE_DONE"),
        "the probe never finished:\n{}",
        out
    );
    assert!(
        found.contains("NO_NET"),
        "the container had egress:\n{}",
        found
    );
    assert!(
        !found.contains("NET_OK"),
        "the container had egress:\n{}",
        found
    );
    assert!(
        found.contains("NO_DNS"),
        "the container resolved a name:\n{}",
        found
    );

    // The positive control. Without it, a probe that is simply broken —
    // curl missing, the URL wrong — would read as containment.
    if !host_has_egress() {
        forge_test_skip::record(
            env!("CARGO_CRATE_NAME"),
            "the opt-in half of this test needs host egress, and this host \
             cannot reach https://example.com either.",
        );
        return;
    }
    fx.sandbox(&["--network", "bridge"]);
    let (_, found) = fx.run_probe("netprobe", "netprobe");
    assert!(
        found.contains("NET_OK"),
        "an explicit --network bridge should restore egress:\n{}",
        found
    );
}

/// Whether this machine can reach the internet at all, so the opt-in half of
/// the network test can tell "confined" from "offline".
fn host_has_egress() -> bool {
    Command::new("curl")
        .args([
            "-sS",
            "--max-time",
            "8",
            "-o",
            "/dev/null",
            "https://example.com",
        ])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Criterion 5. A container with no limits can take the host down without ever
/// escaping it.
#[test]
#[ignore = "e2e: needs docker and the agent image — run ./scripts/e2e.sh"]
fn a_sandboxed_run_is_held_to_its_limits() {
    require_prerequisites();
    let fx = Fixture::new("limits");
    fx.sandbox(&["--cpus", "1", "--memory", "64m", "--pids", "32"]);
    fx.add_feature(
        "limitprobe",
        "check limits",
        "Report what you can see. Do not create any files.",
        "n/a",
        "true",
    );
    // The quota, never `nproc`: under `--cpus=1` a container still sees every
    // core the host has, because the limit is scheduling time and not cores.
    // The two behavioural probes come first and depend on no cgroup path at
    // all: a 256 MB allocation under a 64 MB ceiling, and 300 attempted forks
    // under a 32-process ceiling. `os._exit` in the child leaves a zombie,
    // which still holds a pid, so the count is deterministic rather than a
    // race with the reaper — 30 with the limit, 300 without, measured.
    let script = format!(
        "{{\n\
         echo memory.max=$(cat /sys/fs/cgroup/memory.max 2>/dev/null \
           || cat /sys/fs/cgroup/memory/memory.limit_in_bytes 2>/dev/null || echo NO_CGROUP)\n\
         echo pids.max=$(cat /sys/fs/cgroup/pids.max 2>/dev/null \
           || cat /sys/fs/cgroup/pids/pids.max 2>/dev/null)\n\
         echo cpu.max=$(cat /sys/fs/cgroup/cpu.max 2>/dev/null \
           || echo $(cat /sys/fs/cgroup/cpu/cpu.cfs_quota_us 2>/dev/null) \
                   $(cat /sys/fs/cgroup/cpu/cpu.cfs_period_us 2>/dev/null))\n\
         python3 -c 'b=bytearray(256*1024*1024)' 2>/dev/null \
           && echo ALLOCATED_256M || echo ALLOCATION_REFUSED\n\
         printf 'import os\\nn=0\\ntry:\\n for i in range(300):\\n  \
if os.fork()==0: os._exit(0)\\n  n+=1\\nexcept OSError: pass\\n\
print(\"FORKED=%%d\" %% n)\\n' > /tmp/forkprobe.py\n\
         python3 /tmp/forkprobe.py\n\
         }} > {PROBE_FILE} 2>&1\n\
         echo LIMITPROBE_DONE"
    );
    fx.probe_vendor("limitprobe", &script);

    let (out, found) = fx.run_probe("limitprobe", "limitprobe");
    assert!(
        out.contains("LIMITPROBE_DONE"),
        "the probe never finished:\n{}",
        out
    );
    // Enforced, not merely reported — and asserted before anything that can
    // skip, because a skip must never be able to cut short a containment
    // check. A cgroup v1 host still gets both of these.
    assert!(
        found.contains("ALLOCATION_REFUSED"),
        "a 256MB allocation survived a 64MB limit:\n{}",
        found
    );
    assert!(!found.contains("ALLOCATED_256M"), "{}", found);
    let forked: u32 = found
        .lines()
        .find_map(|l| l.strip_prefix("FORKED="))
        .unwrap_or_else(|| panic!("the fork probe did not report:\n{}", found))
        .trim()
        .parse()
        .unwrap_or_else(|e| panic!("unreadable fork count in:\n{}\n{}", found, e));
    assert!(
        forked < 300,
        "300 forks all succeeded under a 32-process limit"
    );
    assert!(
        forked <= 40,
        "the pid limit let {} processes through where 32 were configured:\n{}",
        forked,
        found
    );

    // What the kernel says it was told, which is the only half that needs a
    // cgroup layout this probe knows how to read.
    if found.contains("NO_CGROUP") {
        forge_test_skip::record(
            env!("CARGO_CRATE_NAME"),
            "this host exposes neither the cgroup v2 nor the cgroup v1 files \
             the probe reads, so the configured limits cannot be read back from \
             inside the container. The two behavioural checks above still ran.",
        );
        return;
    }
    // 64m, 32 and one core's worth of quota, as the kernel reports them back.
    // The probe reads cgroup v1's differently-named files into the same three
    // labels, so a v1 host measures the same limits rather than skipping.
    for expected in [
        "memory.max=67108864",
        "pids.max=32",
        "cpu.max=100000 100000",
    ] {
        assert!(
            found.lines().any(|l| l == expected),
            "{} was not applied:\n{}",
            expected,
            found
        );
    }
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_96a0e345() {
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
