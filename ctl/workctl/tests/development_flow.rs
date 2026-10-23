//! The committed development flow, `flows/monorepo-development.yaml`
//! (`workctl-project-development-flow`): registered into a scratch plan store
//! through the real `workctl` binary and dry-run against a feature the real
//! `forgectl` added, so the file on trunk is proven to parse through
//! `workctl flow register` and to render every `{{feature.*}}` placeholder it
//! uses — identity, criteria, test plan, touchpoints, handoff, blockers, CI
//! status and CI output — for both a first pass and a retry after failed CI.
//!
//! A dry run spawns no agent and claims nothing, so none of this needs Docker
//! or a live vendor; it runs in plain `cargo test --workspace`.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn workctl() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_workctl"))
}

/// `forgectl` is another package's binary, built beside this test binary.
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

/// The committed flow file, by its path in this checkout: the test is about
/// *that* file, not a copy of its text.
fn committed_flow() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../flows/monorepo-development.yaml")
}

const FEATURE: &str = "demo-feat";
const FLOW: &str = "monorepo-development";
const VENDOR: &str = "never-spawned";

struct Fixture {
    root: PathBuf,
    repo: PathBuf,
    db: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "workctl-development-flow-{}-{}",
            name,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("create scratch root");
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

    fn run(&self, bin: PathBuf, args: &[&str]) -> Output {
        Command::new(bin)
            .arg("--db")
            .arg(&self.db)
            .args(args)
            .current_dir(&self.repo)
            .env_remove("FORGECTL_AGENT")
            .output()
            .expect("binary must be runnable")
    }

    fn must(&self, bin: PathBuf, args: &[&str]) -> Output {
        let out = self.run(bin, args);
        assert!(
            out.status.success(),
            "{:?} failed:\nstdout:\n{}\nstderr:\n{}",
            args,
            stdout_of(&out),
            stderr_of(&out)
        );
        out
    }

    /// A specced feature with every field the flow binds, through the real
    /// `forgectl`, plus a vendor that would fail loudly if it were spawned
    /// and the committed flow registered under its own name.
    fn populate(&self) {
        self.must(
            forgectl(),
            &[
                "add-feature",
                FEATURE,
                "the demo command drops its last argument",
                "feature/demo-feat",
                "--status",
                "specced",
                "--acceptance-criteria",
                "the last argument is kept, even with a comma, in it",
                "--acceptance-criteria",
                "a test covers the trailing argument",
                "--test-plan",
                "unit test the argument parser",
                "--agent-handoff",
                "start in src/args.rs",
                "--risk",
                "3",
            ],
        );
        self.must(forgectl(), &["set-touchpoints", FEATURE, "src/args.rs"]);
        self.must(
            workctl(),
            &[
                "vendor",
                "register",
                VENDOR,
                "--binary",
                "false",
                "--prompt-via",
                "stdin",
            ],
        );
        let flow = committed_flow();
        self.must(
            workctl(),
            &["flow", "register", FLOW, "--file", flow.to_str().unwrap()],
        );
    }

    fn dry_run(&self, flow: &str) -> Output {
        self.run(
            workctl(),
            &[
                "work",
                "--dry-run",
                "--no-worktree",
                "--debug-no-sandbox",
                "--vendor",
                VENDOR,
                "--flow",
                flow,
                "--feature",
                FEATURE,
            ],
        )
    }

    fn load(&self) -> forge_core::Database {
        forge_core::Database::load(&self.db).expect("load plan store")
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

fn stderr_of(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Every piece of the prompt the criteria name must come from the feature,
/// not from the YAML, and nothing may be left as a literal placeholder.
fn assert_fully_rendered(prompt: &str) {
    assert!(
        !prompt.contains("{{"),
        "an unrendered placeholder reached the prompt:\n{prompt}"
    );
    for expected in [
        &format!("Feature: {FEATURE}"),
        "Branch: feature/demo-feat",
        "Status: specced",
        "Problem: the demo command drops its last argument",
        "- the last argument is kept, even with a comma, in it",
        "- a test covers the trailing argument",
        "- unit test the argument parser",
        "- src/args.rs",
        "start in src/args.rs",
        "Current merge blockers:",
        "Latest CI status:",
        "Latest CI output:",
    ] {
        assert!(
            prompt.contains(expected),
            "missing {expected:?} in:\n{prompt}"
        );
    }
    assert_json_reply_overrides_style(prompt);
}

/// The headless agent also loads the operator's response-style rules, which
/// ask for short prose and a closing summary. The machine-read reply must say
/// the JSON format wins over those, so a round is not counted unclean.
fn assert_json_reply_overrides_style(prompt: &str) {
    for expected in [
        "this reply is machine-read. This JSON format overrides",
        "any response-style or summary instruction you have loaded,",
        "required closing summary sentence.",
        "Prose may appear only inside",
        "the \"notes\" field.",
    ] {
        assert!(
            prompt.contains(expected),
            "missing {expected:?} in:\n{prompt}"
        );
    }
}

#[test]
fn the_committed_flow_registers_and_renders_a_first_pass() {
    let fx = Fixture::new("first-pass");
    fx.populate();

    let shown = fx.must(workctl(), &["flow", "show", FLOW]);
    assert!(
        stdout_of(&shown).contains("Step: implement"),
        "{}",
        stdout_of(&shown)
    );

    let out = fx.dry_run(FLOW);
    assert!(
        out.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout_of(&out),
        stderr_of(&out)
    );
    let prompt = stdout_of(&out);
    assert_fully_rendered(&prompt);
    assert!(
        prompt.contains("(CI has not run yet)"),
        "a first pass must say CI has not run:\n{prompt}"
    );
    assert!(
        prompt.contains("Latest CI status: failing"),
        "no recorded CI run is not a passing one:\n{prompt}"
    );

    let db = fx.load();
    assert!(
        db.features[FEATURE].claimed_by.is_none(),
        "a dry run must not claim the feature"
    );
    assert!(
        db.flow_executions.is_empty(),
        "a dry run must not start an execution"
    );
}

#[test]
fn a_retry_renders_the_recorded_ci_output_and_blockers() {
    let fx = Fixture::new("retry");
    fx.populate();

    // What forgectl's sync leaves behind after a failed confined CI run.
    let mut db = fx.load();
    {
        let f = db.get_feature_mut(FEATURE).expect("feature");
        f.ci_checks_green = false;
        f.ci_output = Some("error[E0308]: mismatched types in src/args.rs:42".to_string());
    }
    db.save(&fx.db).expect("save ci output");

    let out = fx.dry_run(FLOW);
    assert!(
        out.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout_of(&out),
        stderr_of(&out)
    );
    let prompt = stdout_of(&out);
    assert_fully_rendered(&prompt);
    assert!(
        prompt.contains("error[E0308]: mismatched types in src/args.rs:42"),
        "the retry must see the CI output:\n{prompt}"
    );
    assert!(
        !prompt.contains("(CI has not run yet)"),
        "a retry must not read as a first pass:\n{prompt}"
    );
    assert!(prompt.contains("Latest CI status: failing"), "{prompt}");
    // A specced feature with no branch is not mergeable, so the forge's
    // blockers are real text, not the ready-to-merge placeholder.
    assert!(
        !prompt.contains("(none — this feature is ready to merge)"),
        "{prompt}"
    );
}

#[test]
fn an_unknown_placeholder_fails_the_dry_run_by_name() {
    let fx = Fixture::new("unknown-placeholder");
    fx.populate();

    let mut text = std::fs::read_to_string(committed_flow()).expect("read committed flow");
    text.push_str("      Owner: {{feature.owner}}\n");
    // Appending to the block scalar only works if the prompt is the last
    // key; make sure the edit landed inside the prompt, not after `output`.
    let text = text.replace(
        "    expect: json\n    output: report\n      Owner: {{feature.owner}}\n",
        "      Owner: {{feature.owner}}\n    expect: json\n    output: report\n",
    );
    let broken = fx.root.join("broken.yaml");
    std::fs::write(&broken, text).expect("write broken flow");
    fx.must(
        workctl(),
        &[
            "flow",
            "register",
            "broken",
            "--file",
            broken.to_str().unwrap(),
        ],
    );

    let out = fx.dry_run("broken");
    assert!(
        !out.status.success(),
        "an unknown placeholder must fail the dry run:\n{}",
        stdout_of(&out)
    );
    let all = format!("{}{}", stdout_of(&out), stderr_of(&out));
    assert!(
        all.contains("unknown placeholder") && all.contains("feature.owner"),
        "{all}"
    );
}
