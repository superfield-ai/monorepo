//! The committed development flow of this repository's loop,
//! `ci/workctl-flows/develop-feature.yaml` (`ctl-retire-monorepo-development-flow`):
//! registered into a scratch plan store through the real `workctl` binary and
//! dry-run against a feature the real `forgectl` added, so the file on trunk is
//! proven to parse through `workctl flow register` and to render every
//! `{{feature.*}}` placeholder it uses — identity, branch, problem, criteria,
//! test plan, touchpoints and handoff.
//!
//! The flow lives outside `ctl/` because it is the monorepo's flow, not ctl's:
//! ctl's own pre-import flow, `ctl/flows/monorepo-development.yaml`, was
//! retired on 23 October 2026 (`docs/engineering-strategy.md`, section 3, "One
//! development flow for the monorepo loop"). ctl's work is driven by the same
//! flow as every other product's, so this is the file ctl must keep parsing.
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
/// *that* file, not a copy of its text. `CARGO_MANIFEST_DIR` is
/// `ctl/workctl`, so the repository root is two levels up.
fn committed_flow() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../ci/workctl-flows/develop-feature.yaml")
}

/// The nested reviewer `develop-feature`'s review step runs, in the same
/// directory (`develop-feature-flow-feedback-precheck-review`).
fn committed_review_flow() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../ci/workctl-flows/develop-feature-review.yaml")
}

const FEATURE: &str = "demo-feat";
const FLOW: &str = "develop-feature";
const REVIEW_FLOW: &str = "develop-feature-review";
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
        let review = committed_review_flow();
        self.must(
            workctl(),
            &[
                "flow",
                "register",
                REVIEW_FLOW,
                "--file",
                review.to_str().unwrap(),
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
        &format!("feature `{FEATURE}`"),
        "on branch `feature/demo-feat`",
        "Problem: the demo command drops its last argument",
        "- the last argument is kept, even with a comma, in it",
        "- a test covers the trailing argument",
        "- unit test the argument parser",
        "- src/args.rs",
        "start in src/args.rs",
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
        stdout_of(&shown).contains("Step: build"),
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

/// The cost `docs/engineering-strategy.md` section 3 records under "What
/// retiring it costs" was that `develop-feature` bound none of the CI facts, so
/// a retry after failed CI rendered the prompt the first pass rendered.
/// `develop-feature-flow-feedback-precheck-review` binds them: the build prompt
/// now carries the CI status, the blockers and the CI digest, so a round after
/// a red run names what failed.
#[test]
fn a_retry_after_failed_ci_renders_the_failure_into_the_prompt() {
    let fx = Fixture::new("retry");
    fx.populate();

    let first = fx.dry_run(FLOW);
    assert!(
        first.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout_of(&first),
        stderr_of(&first)
    );
    let first_prompt = stdout_of(&first);
    assert_fully_rendered(&first_prompt);
    assert!(
        first_prompt.contains("(CI has not run yet)"),
        "a first round has no CI output yet:\n{first_prompt}"
    );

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
        "the CI output must reach the build prompt:\n{prompt}"
    );
    assert!(
        prompt.contains("CI status: failing"),
        "the CI status must reach the build prompt:\n{prompt}"
    );
    assert_ne!(
        prompt, first_prompt,
        "a recorded CI failure must change the prompt of the next round"
    );
}

/// The route the flow takes, read back from the registered flow: the build
/// step feeds a deterministic `run:` precheck, which falls to the fix step on
/// `.success == false`; the review is a nested flow whose failure also falls to
/// the fix step; and the last step declares the `report` output the merge hold
/// reads. A step that lost its branch would let a red precheck reach review.
#[test]
fn the_registered_flow_prechecks_reviews_and_reports() {
    let fx = Fixture::new("route");
    fx.populate();

    let shown = stdout_of(&fx.must(workctl(), &["flow", "show", FLOW]));
    for expected in [
        "Step: build",
        "Step: precheck",
        "Step: fix-checks",
        "Step: review",
        "Step: fix-review",
        "Step: report",
        ".success == false => fix-checks",
        ".pass == false => fix-review",
        ".status == BLOCKED => report",
    ] {
        assert!(
            shown.contains(expected),
            "missing {expected:?} in:\n{shown}"
        );
    }

    let db = fx.load();
    let flow = db.flow_get(FLOW).expect("registered flow");
    let step = |id: &str| flow.steps.iter().find(|s| s.id == id).expect(id);
    assert_eq!(step("precheck").kind(), forge_core::StepKind::Run);
    assert!(
        step("precheck")
            .run
            .join("\n")
            .contains("bash scripts/ci-gates.sh fast"),
        "the precheck must run the fast gate"
    );
    assert!(
        step("review")
            .prompt
            .contains("@skill:develop-feature-review"),
        "the review step must run the nested reviewer"
    );
    assert_eq!(
        step("report").output.as_deref(),
        Some("report"),
        "the final step must declare the report the merge hold reads"
    );
    let reviewer = db.flow_get(REVIEW_FLOW).expect("registered reviewer");
    assert!(
        reviewer.vendor.is_some() && reviewer.vendor != flow.vendor,
        "the reviewer must name its own vendor, not the author's"
    );
    // The reviewer is independent in the way that matters
    // (`workctl-independent-reviewer-readonly-verdict`): its worktree is a
    // read-only mount, and the author's is not. A reviewer that lost the key
    // would run in the author's writable sandbox and could delete a test.
    let parsed = |raw: &str| {
        forge_flow::parse_flow_yaml_named(raw, "registered").expect("registered flow parses")
    };
    assert_eq!(
        parsed(&reviewer.raw_yaml).worktree,
        forge_flow::WorktreeAccess::ReadOnly,
        "the reviewer must declare `worktree: read-only`"
    );
    assert_eq!(
        parsed(&flow.raw_yaml).worktree,
        forge_flow::WorktreeAccess::ReadWrite,
        "the author flow edits its worktree"
    );
    // A failing verdict reaches the next fix round with its citations: the
    // reviewer is told to cite, and the fix step reads the verdict it gave.
    let reviewer_prompt = &reviewer.steps[0].prompt;
    assert!(
        reviewer_prompt.contains("\"cites\"")
            && reviewer_prompt.contains("A finding with no citation is not a finding"),
        "the reviewer must be told every finding cites a criterion or rule"
    );
    assert!(step("fix-review")
        .prompt
        .contains("Each of its `findings` cites a criterion or a rule"));
    // The hand-offs are bindings, not files
    // (`workctl-step-output-binding-max-visits-ci-event-wait`): each fix step
    // reads the step that failed, and the untracked review file is gone.
    assert!(step("fix-checks")
        .prompt
        .contains("{{steps.precheck.output}}"));
    assert!(step("fix-review")
        .prompt
        .contains("{{steps.review.output}}"));
    assert_eq!(step("precheck").max_visits, Some(4));
    assert_eq!(
        step("precheck").max_visits_outcome.as_deref(),
        Some("fix-loop-exhausted")
    );
    for file in [committed_flow(), committed_review_flow()] {
        let text = std::fs::read_to_string(&file).expect("read flow");
        assert!(
            !text.contains(".flow-review.json"),
            "{} still hands findings over in an untracked file",
            file.display()
        );
    }
}

#[test]
fn an_unknown_placeholder_fails_the_dry_run_by_name() {
    let fx = Fixture::new("unknown-placeholder");
    fx.populate();

    let text = std::fs::read_to_string(committed_flow()).expect("read committed flow");
    // Insert the bad placeholder inside the build prompt, the first prompt
    // block, just before its `expect:` line.
    let marker = "    expect: json\n    branches:\n      - condition: .status == BLOCKED\n";
    assert!(
        text.contains(marker),
        "the build step no longer ends in the expected shape, so the broken \
         copy this test builds is not the flow plus one bad placeholder:\n{text}"
    );
    let text = text.replacen(
        marker,
        &format!("      Owner: {{{{feature.owner}}}}\n{marker}"),
        1,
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

/// The defeat run for `ctl-retire-monorepo-development-flow`: restoring
/// `ctl/flows/monorepo-development.yaml` must not make ctl carry a second
/// development flow again. `ctl/flows/` holds `meta-improve.yaml` and nothing
/// else that drives feature work.
#[test]
fn ctl_ships_no_development_flow_of_its_own() {
    let flows = Path::new(env!("CARGO_MANIFEST_DIR")).join("../flows");
    let mut names: Vec<String> = std::fs::read_dir(&flows)
        .expect("read ctl/flows")
        .map(|e| {
            e.expect("dir entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec!["meta-improve.yaml".to_string()],
        "ctl's development loop runs {FLOW} from {}; ctl/flows/ holds only the \
         meta-improve flow (docs/engineering-strategy.md section 3, \"One \
         development flow for the monorepo loop\")",
        committed_flow().display()
    );
}
