//! `forgectl-merge-feature-lands-batch-local`: `batch-compose`, `batch-record`,
//! `check-merge-ready --batch` and `merge-feature --batch --no-push`, driven
//! through the real binary against a real git repository, a real plan store
//! and a real in-process flowd. A batch lands whole, in one compare-and-swap,
//! or not at all.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::support;
use support::lib_helpers::{
    plan_commit_count, seed_passing_run, start_scratch_flowd_granting, xdg_config_home_for,
};

const EXIT_REFUSED: i32 = 6;

/// Pinned, like the other run_ci end-to-end tests.
const ALPINE: &str =
    "alpine@sha256:294b683cb724975bec92580e1e685676bd4b50bda910ddb8c51d4cabeaec77e6";

struct Batch {
    root: PathBuf,
    repo: PathBuf,
    store: PathBuf,
    xdg: PathBuf,
    log_root: PathBuf,
}

impl Drop for Batch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let o = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .output()
        .unwrap();
    assert!(o.status.success(), "git {:?}: {:?}", args, o);
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

fn git_ok(dir: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap()
        .status
        .success()
}

fn out(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

const STUB_SELECTOR: &str = r#"import sys
a = sys.argv
changed = [l.strip() for l in open(a[a.index("--changed") + 1]) if l.strip()]
names = []
for c in changed:
    top = c.split("/")[0]
    if top in ("alpha", "beta"):
        if top not in names:
            names.append(top)
    else:
        print("ALL")
        sys.exit(0)
print("\n".join(names))
"#;

impl Batch {
    /// A repo whose `main` holds one commit, a branch `feature/<id>` with one
    /// commit of its own for each id, and a plan store holding each id with
    /// one ticked criterion, synced. `files` names the file each member writes.
    fn new(name: &str, members: &[(&str, &str)], selector: bool) -> Batch {
        let root = std::env::temp_dir().join(format!(
            "forgectl-batch-merge-{}-{}",
            name,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("home")).unwrap();
        std::fs::write(
            root.join("home/.gitconfig"),
            "[user]\n\tname = t\n\temail = t@t\n",
        )
        .unwrap();
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("base.txt"), "base\n").unwrap();
        if selector {
            for (file, text) in [
                ("ci/affected-packages.py", STUB_SELECTOR),
                (
                    "ci/select-packages.sh",
                    "list_ci_packages() { printf 'alpha\\nbeta\\n'; }\n",
                ),
                (".forgectl.yaml", "ci:\n  command: true\n"),
                (
                    "Cargo.toml",
                    "[workspace]\nmembers = [\"alpha\", \"beta\"]\nresolver = \"2\"\n",
                ),
                (
                    "alpha/Cargo.toml",
                    "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
                ),
                ("alpha/src/lib.rs", ""),
                (
                    "beta/Cargo.toml",
                    "[package]\nname = \"beta\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
                ),
                ("beta/src/lib.rs", ""),
            ] {
                let p = repo.join(file);
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(p, text).unwrap();
            }
        }
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "base"]);
        let (socket, log_root) = start_scratch_flowd_granting(&["merge-feature"], None);
        let xdg = xdg_config_home_for(&socket);
        let batch = Batch {
            store: root.join("proj.plan"),
            root,
            repo,
            xdg,
            log_root,
        };
        for (id, file) in members {
            batch.add_member(id, file);
        }
        batch
    }

    fn add_member(&self, id: &str, file: &str) {
        let branch = format!("feature/{id}");
        git(&self.repo, &["checkout", "-q", "-b", &branch, "main"]);
        let path = self.repo.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, format!("// {id}\n")).unwrap();
        git(&self.repo, &["add", "-A"]);
        git(&self.repo, &["commit", "-q", "-m", &format!("work {id}")]);
        git(&self.repo, &["checkout", "-q", "main"]);
        let add = [
            "add-feature",
            id,
            "work",
            branch.as_str(),
            "--acceptance-criteria",
            "it works",
        ];
        self.ok(&add);
        self.ok(&[
            "complete-checklist-item",
            id,
            "legacy-acceptance-criteria",
            "legacy-1",
            "--evidence",
            "tested",
        ]);
        self.ok(&["sync-branch", id]);
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut cmd = support::forgectl();
        cmd.current_dir(&self.repo)
            .arg("--db")
            .arg(&self.store)
            .args(args)
            .env("HOME", self.root.join("home"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env("XDG_CONFIG_HOME", &self.xdg)
            .env("FORGECTL_AGENT", "batch-test");
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let o = self.run(args);
        assert!(o.status.success(), "{args:?}: {}", out(&o));
        out(&o)
    }

    fn refused(&self, args: &[&str]) -> String {
        let o = self.run(args);
        assert_eq!(o.status.code(), Some(EXIT_REFUSED), "{args:?}: {}", out(&o));
        out(&o)
    }

    fn compose(&self, name: &str, ids: &[&str]) -> Output {
        let mut args = vec!["batch-compose", name];
        for id in ids {
            args.extend(["--feature", id]);
        }
        self.run(&args)
    }

    fn show(&self, name: &str) -> serde_json::Value {
        let o = self.run(&["show-batch", name, "--json"]);
        assert!(o.status.success(), "show-batch: {}", out(&o));
        let text = String::from_utf8_lossy(&o.stdout);
        let json = &text[text.find('{').expect("a JSON object")..];
        serde_json::from_str(json).unwrap()
    }

    fn rev(&self, rev: &str) -> String {
        git(&self.repo, &["rev-parse", rev])
    }

    fn evidence(&self, name: &str, verdict: &str, sha: &str, tree: &str, extra: &str) -> PathBuf {
        let path = self.root.join(format!("evidence-{name}-{verdict}"));
        std::fs::write(
            &path,
            format!(
                "gate-packages fail sha=old tree=old packages=x time=t\n\
                 gate-packages {verdict} sha={sha} tree={tree} packages=forgectl{extra} time=2026-12-13T00:00:00Z\n"
            ),
        )
        .unwrap();
        path
    }

    fn record_pass(&self, name: &str) {
        let tip = self.rev(&format!("integration/{name}"));
        let tree = self.rev(&format!("integration/{name}^{{tree}}"));
        let file = self.evidence(name, "pass", &tip, &tree, "");
        self.ok(&["batch-record", name, "--evidence", file.to_str().unwrap()]);
    }

    fn derived(&self) -> serde_json::Value {
        let path = forge_core::plan::sidecar::derived_path(&self.store);
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn status(&self, id: &str) -> String {
        let shown = self.ok(&["show-feature", id]);
        shown
            .lines()
            .find_map(|l| l.trim().strip_prefix("Status:"))
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    }

    fn land(&self, name: &str) -> Output {
        self.run(&["merge-feature", name, "--batch", "--no-push"])
    }

    /// The `NOT ready` lines `check-merge-ready --batch` prints equal the ones
    /// the landing refused with.
    fn assert_same_reasons(&self, name: &str, landing: &Output) {
        let check = self.run(&["check-merge-ready", name, "--batch"]);
        assert!(check.status.success(), "{}", out(&check));
        let pick = |text: &str| -> Vec<String> {
            let mut lines: Vec<String> = text
                .lines()
                .filter(|l| l.contains("NOT ready"))
                .map(str::to_string)
                .collect();
            lines.sort();
            lines
        };
        let said = pick(&String::from_utf8_lossy(&check.stdout));
        assert!(
            !said.is_empty(),
            "check-merge-ready named no reason: {}",
            out(&check)
        );
        assert_eq!(said, pick(&String::from_utf8_lossy(&landing.stderr)));
    }

    fn assert_nothing_landed(&self, trunk_before: &str, ids: &[&str]) {
        assert_eq!(self.rev("main"), trunk_before, "trunk moved");
        for id in ids {
            assert_ne!(self.status(id), "merged", "{id} reads merged");
            assert!(
                git_ok(
                    &self.repo,
                    &["rev-parse", "--verify", &format!("feature/{id}")]
                ),
                "feature/{id} was deleted"
            );
        }
    }
}

impl Batch {
    /// A bare `origin` holding `main`, and a fresh flowd whose `push:` section
    /// names it. With `reject`, the remote refuses every update.
    fn with_push(&mut self, reject: bool) -> PathBuf {
        let origin = self.root.join("origin.git");
        git(
            &self.root,
            &["init", "-q", "--bare", origin.to_str().unwrap()],
        );
        git(&origin, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        git(
            &self.repo,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        git(&self.repo, &["push", "-q", "origin", "main"]);
        if reject {
            let hook = origin.join("hooks/pre-receive");
            std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
            assert!(Command::new("chmod")
                .arg("+x")
                .arg(&hook)
                .status()
                .unwrap()
                .success());
        }
        let push = forge_flowd::config::PushConfig {
            remote: "origin".to_string(),
            key: PathBuf::from("/nonexistent/unused-for-local-remotes"),
            git_identity: "flowd <flowd@test-node>".to_string(),
        };
        let (socket, log_root) = start_scratch_flowd_granting(&["merge-feature"], Some(push));
        self.xdg = xdg_config_home_for(&socket);
        self.log_root = log_root;
        origin
    }

    /// A passing flowd ledger run for `sha` under the hash of a trunk with no
    /// `.forgectl.yaml`.
    fn seed(&self, sha: &str) {
        let hash = forge_core::config::ci_cost_workflow_hash_of(None).unwrap();
        seed_passing_run(&self.log_root, "proj", sha, &hash);
    }

    fn land_with_push(&self, name: &str) -> Output {
        self.run(&["merge-feature", name, "--batch"])
    }

    fn last_audit(&self) -> String {
        let audit = std::fs::read_to_string(self.log_root.join("gate-audit.jsonl")).unwrap();
        audit.lines().last().unwrap().to_string()
    }

    /// Write an executor trust policy into the plan store.
    fn trust_policy(&self) {
        let dir = self.store.join(forge_core::executor_trust::TRUST_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("policy.yaml"), "project_id: proj\ngeneration: 1\n").unwrap();
        git(&self.store, &["add", "-A"]);
        git(
            &self.store,
            &["commit", "-q", "-m", "executor-trust: policy"],
        );
    }

    /// An executor trust policy that trusts one receipt key, and the key file
    /// a CI run signs its receipt with (`FORGECTL_RECEIPT_KEY`).
    fn trusted_key(&self) -> PathBuf {
        let key_path = self.root.join("keys").join("node.key");
        let (key, _) =
            forge_flowd::receipt::ReceiptKey::load_or_generate(&key_path, None, "test").unwrap();
        forge_core::executor_trust::trust_executor(
            &self.store,
            "proj",
            forge_flowd_protocol::TrustedExecutor {
                key_id: key.key_id().to_string(),
                public_key: key.public_key_hex(),
                allowed_profiles: Vec::new(),
            },
            &forge_core::node::Signer::default(),
        )
        .unwrap();
        key_path
    }

    /// The flowd ledger lines for `sha`.
    fn ledger_lines(&self, sha: &str) -> Vec<serde_json::Value> {
        let text = std::fs::read_to_string(self.log_root.join("runs.jsonl")).unwrap_or_default();
        text.lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["sha"] == sha)
            .collect()
    }
}

fn remote_main(origin: &Path) -> String {
    git(origin, &["rev-parse", "main"])
}

fn three(name: &str) -> Batch {
    Batch::new(
        name,
        &[("a", "a.txt"), ("b", "b.txt"), ("c", "c.txt")],
        false,
    )
}

#[test]
fn batch_compose_stores_three_members_in_order_on_a_first_parent_chain() {
    let b = three("compose");
    let trunk = b.rev("main");
    let o = b.compose("n", &["a", "b", "c"]);
    assert!(o.status.success(), "{}", out(&o));
    let tip = b.rev("integration/n");
    let shown = b.show("n");
    assert_eq!(shown["state"], "composed");
    assert_eq!(shown["expected_trunk"], trunk.as_str());
    assert_eq!(shown["tip_commit"], tip.as_str());
    assert_eq!(shown["tip_tree"], b.rev("integration/n^{tree}").as_str());
    let members = shown["members"].as_array().unwrap();
    let ids: Vec<&str> = members.iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["a", "b", "c"]);
    for (i, m) in members.iter().enumerate() {
        assert_eq!(m["position"], i + 1);
        let branch = m["branch"].as_str().unwrap();
        assert_eq!(m["branch_sha"], b.rev(branch).as_str());
    }
    let chain = git(&b.repo, &["log", "--first-parent", "--format=%H %s", &tip]);
    let lines: Vec<&str> = chain.lines().collect();
    assert_eq!(lines.len(), 4, "{chain}");
    for (line, (id, member)) in lines
        .iter()
        .zip(["c", "b", "a"].iter().zip(members.iter().rev()))
    {
        assert!(line.ends_with(&format!(" merge: {id}")), "{chain}");
        assert!(
            line.starts_with(member["merge_commit"].as_str().unwrap()),
            "{chain}"
        );
    }
    assert!(lines[3].starts_with(&trunk), "{chain}");
    assert_eq!(b.rev("main"), trunk, "compose moves no trunk");
}

#[test]
fn batch_compose_with_a_conflicting_member_names_it_and_writes_nothing() {
    let b = Batch::new(
        "conflict",
        &[("a", "a.txt"), ("b", "same.txt"), ("c", "same.txt")],
        false,
    );
    let o = b.compose("n", &["a", "b", "c"]);
    assert_eq!(o.status.code(), Some(EXIT_REFUSED), "{}", out(&o));
    let said = out(&o);
    assert!(
        said.contains("c: merge conflicts") && said.contains("same.txt"),
        "{said}"
    );
    assert_eq!(
        b.run(&["show-batch", "n"]).status.code(),
        Some(EXIT_REFUSED)
    );
    assert!(!git_ok(
        &b.repo,
        &["rev-parse", "--verify", "integration/n"]
    ));
}

#[test]
fn batch_compose_refuses_bad_members_and_a_feature_name_writing_nothing() {
    let b = three("compose-refusals");
    b.add_member("done", "done.txt");
    b.ok(&["set-ci", "done", "--green", "true", "--executed", "1"]);
    b.ok(&["merge-feature", "done", "--no-push"]);
    assert_eq!(b.status("done"), "merged");
    b.ok(&["queue-add", "c"]);
    b.ok(&["add-dependency", "b", "--depends-on", "a"]);
    assert!(b.compose("live", &["a"]).status.success());
    let cases: [(&str, &[&str], &str); 6] = [
        ("x1", &["ghost"], "ghost: unknown feature"),
        ("x2", &["done"], "done: already done"),
        ("x3", &["a"], "a: already in the live batch live"),
        ("x4", &["c"], "c: is in the merge queue"),
        (
            "x5",
            &["b"],
            "b: depends on a, which is open and not earlier",
        ),
        ("b", &["c"], "b: is a feature id"),
    ];
    for (name, ids, why) in cases {
        let o = b.compose(name, ids);
        assert_eq!(o.status.code(), Some(EXIT_REFUSED), "{name}: {}", out(&o));
        assert!(out(&o).contains(why), "{name}: {}", out(&o));
        assert_eq!(
            b.run(&["show-batch", name]).status.code(),
            Some(EXIT_REFUSED)
        );
        assert!(!git_ok(
            &b.repo,
            &["rev-parse", "--verify", &format!("integration/{name}")]
        ));
    }
}

#[test]
fn landing_with_no_evidence_refuses_batch_not_green() {
    let b = three("not-green");
    let trunk = b.rev("main");
    assert!(b.compose("n", &["a", "b", "c"]).status.success());
    let o = b.land("n");
    assert_eq!(o.status.code(), Some(EXIT_REFUSED), "{}", out(&o));
    assert!(out(&o).contains("batch-not-green"), "{}", out(&o));
    b.assert_same_reasons("n", &o);
    b.assert_nothing_landed(&trunk, &["a", "b", "c"]);
}

#[test]
fn batch_record_refuses_a_stale_sha_or_tree_and_a_red_line() {
    let b = three("record");
    assert!(b.compose("n", &["a", "b", "c"]).status.success());
    let tip = b.rev("integration/n");
    let tree = b.rev("integration/n^{tree}");
    let trunk_tree = b.rev("main^{tree}");
    let main = b.rev("main");
    let stale_sha = b.evidence("n", "pass-sha", &main, &tree, "");
    let said = b.refused(&[
        "batch-record",
        "n",
        "--evidence",
        stale_sha.to_str().unwrap(),
    ]);
    assert!(said.contains("sha mismatch"), "{said}");
    let stale_tree = b.evidence("n", "pass-tree", &tip, &trunk_tree, "");
    let said = b.refused(&[
        "batch-record",
        "n",
        "--evidence",
        stale_tree.to_str().unwrap(),
    ]);
    assert!(said.contains("tree mismatch"), "{said}");
    assert!(
        b.show("n").get("evidence").is_none(),
        "a mismatch stores nothing"
    );
    for verdict in ["fail", "void"] {
        let file = b.evidence("n", verdict, &tip, &tree, "");
        let said = b.refused(&["batch-record", "n", "--evidence", file.to_str().unwrap()]);
        assert!(said.contains(&format!("reads {verdict}")), "{said}");
        assert_eq!(b.show("n")["verdict"], "red");
    }
    let file = b.evidence("n", "refused", &tip, &tree, " not_run=x,y reason=floor");
    let said = b.refused(&["batch-record", "n", "--evidence", file.to_str().unwrap()]);
    assert!(said.contains("not run: x, y"), "{said}");
    let o = b.land("n");
    assert!(
        out(&o).contains("batch-not-green"),
        "a red line never clears the batch"
    );
    b.record_pass("n");
    assert_eq!(b.show("n")["verdict"], "green");
    assert_eq!(b.show("n")["evidence"]["source"], "hand-run");
}

#[test]
fn batch_record_refuses_packages_that_omit_one_trunk_selects() {
    let b = Batch::new(
        "record-packages",
        &[("a", "alpha/src/a.rs"), ("b", "beta/src/b.rs")],
        true,
    );
    assert!(b.compose("n", &["a", "b"]).status.success());
    let tip = b.rev("integration/n");
    let tree = b.rev("integration/n^{tree}");
    let checkout = b.root.join("tip");
    git(
        &b.repo,
        &[
            "worktree",
            "add",
            "-q",
            checkout.to_str().unwrap(),
            "integration/n",
        ],
    );
    let line = |packages: &str| {
        let path = b.root.join(format!("evidence-{packages}"));
        std::fs::write(
            &path,
            format!("gate-packages pass sha={tip} tree={tree} packages={packages} time=t\n"),
        )
        .unwrap();
        path
    };
    let said = b.refused(&[
        "batch-record",
        "n",
        "--evidence",
        line("alpha").to_str().unwrap(),
    ]);
    assert!(
        said.contains("package selection mismatch") && said.contains("beta"),
        "{said}"
    );
    assert!(b.show("n").get("evidence").is_none());
    b.ok(&[
        "batch-record",
        "n",
        "--evidence",
        line("alpha,beta").to_str().unwrap(),
    ]);
    assert_eq!(b.show("n")["verdict"], "green");
}

#[test]
fn a_green_batch_lands_whole_in_one_plan_commit() {
    let b = three("lands");
    b.ok(&["claim", "a"]);
    assert!(b.compose("n", &["a", "b", "c"]).status.success());
    b.record_pass("n");
    let build = b.root.join("home/tmp/monorepo-ci-user/integration-n");
    std::fs::create_dir_all(build.join("target")).unwrap();
    std::fs::write(build.join("target/artifact"), "x").unwrap();
    b.ok(&[
        "build-output",
        "register",
        "--batch",
        "n",
        "--feature",
        "a",
        "--feature",
        "b",
        "--feature",
        "c",
        build.to_str().unwrap(),
        "--owner",
        "ci-user:test",
    ]);
    let tip = b.rev("integration/n");
    let members = b.show("n")["members"].clone();
    let commits_before = plan_commit_count(&b.store);
    assert!(
        !b.derived()["features"]["a"]["claimed_by"].is_null(),
        "a is claimed"
    );

    let o = b.land("n");
    assert!(o.status.success(), "{}", out(&o));
    assert_eq!(b.rev("main"), tip, "trunk is the tested commit");
    assert_eq!(
        plan_commit_count(&b.store),
        commits_before + 1,
        "atomic save: every member Merged in one plan commit"
    );
    let derived = b.derived();
    for m in members.as_array().unwrap() {
        let id = m["id"].as_str().unwrap();
        assert_eq!(
            b.status(id),
            "merged",
            "atomic save: {id} Merged in the same plan commit"
        );
        assert_eq!(
            derived["features"][id]["merge_commit"], m["merge_commit"],
            "{id}"
        );
        assert!(
            derived["features"][id]["claimed_by"].is_null(),
            "{id} claim released"
        );
        assert!(!git_ok(
            &b.repo,
            &["rev-parse", "--verify", &format!("feature/{id}")]
        ));
    }
    assert!(!git_ok(
        &b.repo,
        &["rev-parse", "--verify", "integration/n"]
    ));
    let shown = b.show("n");
    assert_eq!(shown["state"], "landed");
    assert_eq!(shown["landed"]["new_trunk"], tip.as_str());
    assert_eq!(shown["landed"]["order"], serde_json::json!(["a", "b", "c"]));
    assert!(
        !build.exists(),
        "the batch build dir is released: {}",
        out(&o)
    );
}

/// `build-output-owned-by-worktree`: the landing frees the dir of a worktree
/// that is gone and keeps the dir of a live one, with one reason for each.
#[test]
fn a_batch_landing_frees_a_gone_worktrees_dir_and_keeps_a_live_ones() {
    let b = three("worktree-dirs");
    let register = |name: &str| {
        let tree = b.root.join("trees").join(name);
        let tree = tree.to_str().unwrap();
        git(
            &b.repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                &format!("adhoc/{name}"),
                tree,
            ],
        );
        let dir = b.root.join("home/tmp/monorepo-ci-user").join(name);
        std::fs::create_dir_all(dir.join("target")).unwrap();
        std::fs::write(dir.join("target/artifact"), "x").unwrap();
        let dir_arg = dir.to_str().unwrap();
        b.ok(&["build-output", "register", "--worktree", tree, dir_arg]);
        (tree.to_string(), dir)
    };
    let (gone_tree, gone) = register("gone");
    let (_, live) = register("live");
    git(&b.repo, &["worktree", "remove", &gone_tree]);
    assert!(b.compose("n", &["a", "b", "c"]).status.success());
    b.record_pass("n");

    let o = b.land("n");
    let said = out(&o);
    assert!(o.status.success(), "{said}");
    assert!(!gone.exists(), "{said}");
    assert!(live.join("target/artifact").exists(), "{said}");
    let reasons = |dir: &Path| -> Vec<String> {
        let start = format!("  build output {}: ", dir.display());
        said.lines()
            .filter_map(|l| l.strip_prefix(&start))
            .map(str::to_string)
            .collect()
    };
    assert_eq!(reasons(&gone), vec!["freed 1 bytes"], "{said}");
    assert_eq!(reasons(&live).len(), 1, "{said}");
    assert!(
        reasons(&live)[0].starts_with("kept: its worktree"),
        "{said}"
    );
}

#[test]
fn a_moved_member_branch_refuses_batch_member_moved() {
    let b = three("member-moved");
    assert!(b.compose("n", &["a", "b", "c"]).status.success());
    b.record_pass("n");
    let trunk = b.rev("main");
    git(&b.repo, &["checkout", "-q", "feature/b"]);
    git(&b.repo, &["commit", "-q", "--allow-empty", "-m", "late"]);
    git(&b.repo, &["checkout", "-q", "main"]);
    let o = b.land("n");
    assert_eq!(o.status.code(), Some(EXIT_REFUSED), "{}", out(&o));
    assert!(out(&o).contains("batch-member-moved: b"), "{}", out(&o));
    b.assert_same_reasons("n", &o);
    b.assert_nothing_landed(&trunk, &["a", "b", "c"]);
}

#[test]
fn a_trunk_commit_after_compose_refuses_run_stale() {
    let b = three("run-stale");
    assert!(b.compose("n", &["a", "b", "c"]).status.success());
    b.record_pass("n");
    git(
        &b.repo,
        &["commit", "-q", "--allow-empty", "-m", "elsewhere"],
    );
    let trunk = b.rev("main");
    let o = b.land("n");
    assert_eq!(o.status.code(), Some(EXIT_REFUSED), "{}", out(&o));
    assert!(out(&o).contains("run-stale"), "{}", out(&o));
    b.assert_same_reasons("n", &o);
    b.assert_nothing_landed(&trunk, &["a", "b", "c"]);
}

/// The defeat run of the compare-and-swap: trunk moves between the checks and
/// the ref move. Only `update-ref`'s expected old value catches it.
#[test]
fn a_trunk_commit_racing_the_ref_move_refuses_run_stale() {
    let b = three("run-stale-race");
    assert!(b.compose("n", &["a", "b", "c"]).status.success());
    b.record_pass("n");
    let real_git = String::from_utf8(
        Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    let armed = b.root.join("armed");
    std::fs::write(&armed, "").unwrap();
    let shim = format!(
        "#!/bin/sh\n\
         if [ \"$1\" = update-ref ] && [ \"$2\" = refs/heads/main ] && [ -e '{armed}' ]; then\n\
         rm '{armed}'\n\
         '{real_git}' -C '{repo}' -c user.name=t -c user.email=t@t commit -q --allow-empty -m race || exit 1\n\
         fi\n\
         exec '{real_git}' \"$@\"\n",
        armed = armed.display(),
        repo = b.repo.display(),
    );
    support::write_executable_atomic(&b.root.join("shim/git"), shim.as_bytes());
    let path = format!(
        "{}:{}",
        b.root.join("shim").display(),
        std::env::var("PATH").unwrap()
    );
    let o = b
        .cmd(&["merge-feature", "n", "--batch", "--no-push"])
        .env("PATH", path)
        .output()
        .unwrap();
    assert!(!armed.exists(), "the race never ran: {}", out(&o));
    assert_eq!(o.status.code(), Some(EXIT_REFUSED), "{}", out(&o));
    assert!(out(&o).contains("run-stale"), "{}", out(&o));
    let trunk = b.rev("main");
    assert_eq!(git(&b.repo, &["log", "-1", "--format=%s", &trunk]), "race");
    b.assert_nothing_landed(&trunk, &["a", "b", "c"]);
}

#[test]
fn a_commit_on_the_batch_branch_refuses_batch_tip_moved() {
    let b = three("tip-moved");
    assert!(b.compose("n", &["a", "b", "c"]).status.success());
    b.record_pass("n");
    let trunk = b.rev("main");
    git(&b.repo, &["checkout", "-q", "integration/n"]);
    git(
        &b.repo,
        &["commit", "-q", "--allow-empty", "-m", "fix only here"],
    );
    git(&b.repo, &["checkout", "-q", "main"]);
    let o = b.land("n");
    assert_eq!(o.status.code(), Some(EXIT_REFUSED), "{}", out(&o));
    assert!(out(&o).contains("batch-tip-moved"), "{}", out(&o));
    b.assert_same_reasons("n", &o);
    b.assert_nothing_landed(&trunk, &["a", "b", "c"]);
}

#[test]
fn a_member_with_an_open_criterion_refuses_the_whole_batch() {
    let b = three("open-criterion");
    b.ok(&[
        "reopen-checklist-item",
        "b",
        "legacy-acceptance-criteria",
        "legacy-1",
    ]);
    assert!(b.compose("n", &["a", "b", "c"]).status.success());
    b.record_pass("n");
    let trunk = b.rev("main");
    let o = b.land("n");
    assert_eq!(o.status.code(), Some(EXIT_REFUSED), "{}", out(&o));
    assert!(
        out(&o).contains("b: NOT ready — open-criteria"),
        "{}",
        out(&o)
    );
    assert!(!out(&o).contains("a: NOT ready"), "{}", out(&o));
    b.assert_same_reasons("n", &o);
    b.assert_nothing_landed(&trunk, &["a", "b", "c"]);
}

#[test]
fn a_crash_after_promotion_is_finished_by_queue_reconcile() {
    let b = three("crash-after");
    assert!(b.compose("n", &["a", "b", "c"]).status.success());
    b.record_pass("n");
    let tip = b.rev("integration/n");
    let o = b
        .cmd(&["merge-feature", "n", "--batch", "--no-push"])
        .env("FORGECTL_CRASH_AFTER_PROMOTION", "1")
        .output()
        .unwrap();
    assert!(!o.status.success(), "{}", out(&o));
    assert_eq!(b.rev("main"), tip, "trunk moved before the crash");
    for id in ["a", "b", "c"] {
        assert_ne!(
            b.status(id),
            "merged",
            "{id}: nothing saved before the crash"
        );
    }
    let said = b.ok(&["queue-reconcile"]);
    assert!(said.contains("Reconciled: a, b, c"), "{said}");
    for id in ["a", "b", "c"] {
        assert_eq!(b.status(id), "merged", "{id}");
        assert!(!git_ok(
            &b.repo,
            &["rev-parse", "--verify", &format!("feature/{id}")]
        ));
    }
    assert!(!git_ok(
        &b.repo,
        &["rev-parse", "--verify", "integration/n"]
    ));
    assert_eq!(b.show("n")["state"], "landed");
}

#[test]
fn a_crash_before_promotion_leaves_queue_reconcile_nothing_to_do() {
    let b = three("crash-before");
    assert!(b.compose("n", &["a", "b", "c"]).status.success());
    b.record_pass("n");
    let trunk = b.rev("main");
    let o = b
        .cmd(&["merge-feature", "n", "--batch", "--no-push"])
        .env("FORGECTL_CRASH_BEFORE_PROMOTION", "1")
        .output()
        .unwrap();
    assert!(!o.status.success(), "{}", out(&o));
    let said = b.ok(&["queue-reconcile"]);
    assert!(!said.contains("Reconciled"), "{said}");
    b.assert_nothing_landed(&trunk, &["a", "b", "c"]);
    assert_eq!(b.show("n")["state"], "composed");
}

#[test]
fn queue_add_of_a_batch_member_is_refused() {
    let b = three("queue-add");
    assert!(b.compose("n", &["a", "b"]).status.success());
    let said = b.refused(&["queue-add", "a"]);
    assert!(said.contains("live batch n"), "{said}");
    b.ok(&["queue-add", "c"]);
}

#[test]
fn a_flowd_that_denies_the_caller_refuses_the_landing_and_an_allowing_one_audits_it() {
    let b = three("flowd");
    assert!(b.compose("n", &["a", "b", "c"]).status.success());
    b.record_pass("n");
    let trunk = b.rev("main");
    let (deny, _) = start_scratch_flowd_granting(&["force-close"], None);
    let o = b
        .cmd(&["merge-feature", "n", "--batch", "--no-push"])
        .env("XDG_CONFIG_HOME", xdg_config_home_for(&deny))
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(3), "{}", out(&o));
    b.assert_nothing_landed(&trunk, &["a", "b", "c"]);

    let o = b.land("n");
    assert!(o.status.success(), "{}", out(&o));
    let audit = std::fs::read_to_string(b.log_root.join("gate-audit.jsonl")).unwrap();
    let line = audit.lines().last().unwrap();
    assert!(
        line.contains("batch n") && line.contains("members a, b, c"),
        "{audit}"
    );
}

// --- `forgectl-batch-ci-through-flowd`: the push path and `run-ci --batch` ---

/// The push request carries the tip as `head_sha`: flowd's refusal names the
/// tip. A hand-run record is not a flowd run, so with no ledger line flowd
/// refuses, exit 6, and nothing lands locally or on the remote.
#[test]
fn a_batch_push_with_only_a_hand_run_record_is_refused_by_flowd_and_lands_nothing() {
    let mut b = three("push-refused");
    let origin = b.with_push(false);
    assert!(b.compose("n", &["a", "b", "c"]).status.success());
    b.record_pass("n");
    let trunk = b.rev("main");
    let tip = b.rev("integration/n");
    let o = b.land_with_push("n");
    assert_eq!(o.status.code(), Some(EXIT_REFUSED), "{}", out(&o));
    assert!(
        out(&o).contains(&format!("flowd has no passing run for {tip}")),
        "{}",
        out(&o)
    );
    b.assert_nothing_landed(&trunk, &["a", "b", "c"]);
    assert_eq!(remote_main(&origin), trunk, "nothing pushed");
    assert_eq!(b.show("n")["state"], "composed");
    assert!(b.last_audit().contains("\"refused\""), "{}", b.last_audit());
}

/// With a passing ledger run for the tip, the remote trunk becomes the tip
/// commit, every member reads Merged, and flowd's one audit line names the
/// batch and every member.
#[test]
fn a_batch_push_with_a_passing_ledger_run_moves_the_remote_trunk_to_the_tip() {
    let mut b = three("push-lands");
    let origin = b.with_push(false);
    assert!(b.compose("n", &["a", "b", "c"]).status.success());
    b.record_pass("n");
    let tip = b.rev("integration/n");
    b.seed(&tip);
    let o = b.land_with_push("n");
    assert!(o.status.success(), "{}", out(&o));
    assert_eq!(
        remote_main(&origin),
        tip,
        "the remote trunk is the tip commit"
    );
    assert_eq!(b.rev("main"), tip, "the local trunk followed");
    for id in ["a", "b", "c"] {
        assert_eq!(b.status(id), "merged", "{id}");
    }
    assert_eq!(b.show("n")["state"], "landed");
    let line = b.last_audit();
    assert!(
        line.contains("\"done\"") && line.contains("batch n") && line.contains("members a, b, c"),
        "{line}"
    );
    assert!(!b.repo.join(".git/forgectl-push-pending").exists());
}

/// A push that cannot complete leaves a pending push naming the tip. The
/// local trunk is at the tip and every member reads Merged.
#[test]
fn a_batch_push_that_fails_leaves_a_pending_push_naming_the_tip() {
    let mut b = three("push-pending");
    let origin = b.with_push(true);
    assert!(b.compose("n", &["a", "b", "c"]).status.success());
    b.record_pass("n");
    let trunk = b.rev("main");
    let tip = b.rev("integration/n");
    b.seed(&tip);
    let o = b.land_with_push("n");
    assert!(o.status.success(), "{}", out(&o));
    assert_eq!(b.rev("main"), tip);
    assert_eq!(remote_main(&origin), trunk, "the remote refused the push");
    for id in ["a", "b", "c"] {
        assert_eq!(b.status(id), "merged", "{id}");
    }
    let pending = std::fs::read_to_string(b.repo.join(".git/forgectl-push-pending")).unwrap();
    let fields: Vec<&str> = pending.trim_end().splitn(3, '\t').collect();
    assert_eq!(fields[..2], ["main", tip.as_str()], "{pending}");
}

/// Under an executor trust policy a hand-run record does not clear the batch,
/// even one recorded before the policy existed, and a new one is refused.
#[test]
fn a_hand_run_record_under_an_executor_trust_policy_leaves_the_batch_not_green() {
    let b = three("trust-hand-run");
    assert!(b.compose("n", &["a", "b", "c"]).status.success());
    b.record_pass("n");
    b.trust_policy();
    let trunk = b.rev("main");
    let o = b.land("n");
    assert_eq!(o.status.code(), Some(EXIT_REFUSED), "{}", out(&o));
    assert!(out(&o).contains("batch-not-green"), "{}", out(&o));
    assert!(out(&o).contains("only a flowd run counts"), "{}", out(&o));
    b.assert_same_reasons("n", &o);
    b.assert_nothing_landed(&trunk, &["a", "b", "c"]);
    let tip = b.rev("integration/n");
    let tree = b.rev("integration/n^{tree}");
    let file = b.evidence("n", "pass", &tip, &tree, "");
    let said = b.refused(&["batch-record", "n", "--evidence", file.to_str().unwrap()]);
    assert!(said.contains("executor trust policy"), "{said}");
}

/// `run-ci --batch` refuses before any run starts, exit 6: after a trunk
/// commit (`run-stale`), after a commit on the batch branch, and for an
/// unknown batch. No ledger line and no run id appear.
#[test]
fn run_ci_batch_refuses_a_stale_trunk_a_moved_tip_and_an_unknown_batch() {
    let b = three("run-ci-refusals");
    assert!(b.compose("n", &["a", "b"]).status.success());
    let tip = b.rev("integration/n");
    git(
        &b.repo,
        &["commit", "-q", "--allow-empty", "-m", "elsewhere"],
    );
    let said = b.refused(&["run-ci", "n", "--batch"]);
    assert!(said.contains("run-stale"), "{said}");
    assert!(!said.contains("run id"), "no run started: {said}");
    assert!(b.ledger_lines(&tip).is_empty());
    assert_eq!(b.show("n")["verdict"], "untested");

    assert!(b.compose("m", &["c"]).status.success());
    git(&b.repo, &["checkout", "-q", "integration/m"]);
    git(
        &b.repo,
        &["commit", "-q", "--allow-empty", "-m", "fix here"],
    );
    git(&b.repo, &["checkout", "-q", "main"]);
    let said = b.refused(&["run-ci", "m", "--batch"]);
    assert!(said.contains("batch-tip-moved"), "{said}");

    let said = b.refused(&["run-ci", "ghost", "--batch"]);
    assert!(said.contains("no-such-batch"), "{said}");
}

/// A batch whose trunk names a CI command and a pinned image, so `run-ci
/// --batch` has something to run in a container.
fn batch_with_ci(name: &str, command: &str) -> Batch {
    let b = Batch::new(name, &[], false);
    std::fs::write(
        b.repo.join(".forgectl.yaml"),
        format!("ci:\n  command: '{command}'\n  image: '{ALPINE}'\n"),
    )
    .unwrap();
    git(&b.repo, &["add", "-A"]);
    git(&b.repo, &["commit", "-q", "-m", "ci"]);
    for (id, file) in [("a", "a.txt"), ("b", "b.txt"), ("c", "c.txt")] {
        b.add_member(id, file);
    }
    b
}

/// The pinned image the end-to-end runs use, pulled once.
fn pull_alpine() {
    forge_ci::prefetch::ensure_pinned_image(ALPINE).unwrap_or_else(|why| panic!("{why}"));
}

/// A green `run-ci --batch` stores a green flowd verdict with the run id and
/// the tip tree, writes one passing ledger line under the tip sha, changes no
/// member's CI fields, and the batch then lands with `--no-push`.
#[test]
fn a_green_run_ci_batch_records_the_verdict_on_the_batch_and_the_batch_lands() {
    forge_test_skip::not_run_without!(
        forge_sandbox::docker_available(),
        "a Docker daemon: run-ci --batch runs a real CI container"
    );
    pull_alpine();
    let b = batch_with_ci("run-ci-green", "true");
    assert!(b.compose("n", &["a", "b", "c"]).status.success());
    let tip = b.rev("integration/n");
    let before: Vec<serde_json::Value> = ["a", "b", "c"]
        .iter()
        .map(|id| b.derived()["features"][id]["ci_checks_green"].clone())
        .collect();
    let o = b.run(&["run-ci", "n", "--batch"]);
    assert!(o.status.success(), "{}", out(&o));
    let shown = b.show("n");
    assert_eq!(shown["verdict"], "green", "{shown}");
    assert_eq!(shown["evidence"]["source"], "flowd");
    assert_eq!(shown["evidence"]["sha"], tip.as_str());
    assert_eq!(
        shown["evidence"]["tree"],
        b.rev("integration/n^{tree}").as_str()
    );
    assert!(shown["evidence"]["run_id"].is_string(), "{shown}");
    let lines = b.ledger_lines(&tip);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0]["exit_code"], 0);
    let after: Vec<serde_json::Value> = ["a", "b", "c"]
        .iter()
        .map(|id| b.derived()["features"][id]["ci_checks_green"].clone())
        .collect();
    assert_eq!(before, after, "no member's ci_checks_green changed");

    let o = b.land("n");
    assert!(o.status.success(), "{}", out(&o));
    for id in ["a", "b", "c"] {
        assert_eq!(b.status(id), "merged", "{id}");
    }
}

/// A red `run-ci --batch` stores a red verdict, leaves the batch composed and
/// every member as it was, and the landing refuses `batch-not-green`.
#[test]
fn a_red_run_ci_batch_reads_red_and_the_landing_refuses() {
    forge_test_skip::not_run_without!(
        forge_sandbox::docker_available(),
        "a Docker daemon: run-ci --batch runs a real CI container"
    );
    pull_alpine();
    let b = batch_with_ci("run-ci-red", "false");
    assert!(b.compose("n", &["a", "b", "c"]).status.success());
    let trunk = b.rev("main");
    let o = b.run(&["run-ci", "n", "--batch"]);
    assert!(o.status.success(), "{}", out(&o));
    let shown = b.show("n");
    assert_eq!(shown["verdict"], "red", "{shown}");
    assert_eq!(shown["state"], "composed");
    assert_eq!(shown["members"].as_array().unwrap().len(), 3);
    let o = b.land("n");
    assert_eq!(o.status.code(), Some(EXIT_REFUSED), "{}", out(&o));
    assert!(out(&o).contains("batch-not-green"), "{}", out(&o));
    b.assert_nothing_landed(&trunk, &["a", "b", "c"]);
}

/// Under an executor trust policy a green flowd run clears the batch.
#[test]
fn a_green_run_ci_batch_clears_the_batch_under_an_executor_trust_policy() {
    forge_test_skip::not_run_without!(
        forge_sandbox::docker_available(),
        "a Docker daemon: run-ci --batch runs a real CI container"
    );
    pull_alpine();
    let b = batch_with_ci("run-ci-trust", "true");
    assert!(b.compose("n", &["a", "b", "c"]).status.success());
    let key = b.trusted_key();
    let o = b.land("n");
    assert!(out(&o).contains("batch-not-green"), "{}", out(&o));
    // The members never ran CI alone: the receipt of the batch's own run on
    // the tip answers for them.
    let o = b
        .cmd(&["run-ci", "n", "--batch"])
        .env("FORGECTL_RECEIPT_KEY", &key)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", out(&o));
    let o = b.land("n");
    assert!(o.status.success(), "{}", out(&o));
    for id in ["a", "b", "c"] {
        assert_eq!(b.status(id), "merged", "{id}");
    }
}

// ---- `forgectl-landing-accepts-lane-proof`: a `gate-lane` line clears a batch.

/// Trunk's `.forgectl.yaml` for the lane cases. `code` comes first and also
/// covers Markdown, so a first-match reading of the list never answers `docs`.
const LANE_CONFIG: &str = "ci:\n  command: true\n  profiles:\n    \
    - name: code\n      when_only: ['**']\n      command: true\n    \
    - name: docs\n      when_only: ['**/*.md']\n      command: true\n";

/// A lane picker that calls every change docs, so only the globs stand between
/// a docs line and a code change.
const PICKER_DOCS: &str = "echo lane=docs\n";

/// A lane picker that reads the list it is handed: `held.md` is code, as a
/// document shipped code embeds is.
const PICKER_HELD: &str = r#"[ "$1" = --changed ] || exit 2
lane=docs
while read -r path; do
  [ "$path" = held.md ] && lane=code
done <"$2"
echo "lane=$lane"
[ "$lane" = docs ] || echo "held.md: embedded by src/lib.rs"
"#;

impl Batch {
    /// A batch `n` of one member `a`. Trunk holds [`LANE_CONFIG`] and
    /// `picker` as its `scripts/ci-scope.sh`. The member writes `files` in one
    /// more commit. The tip is checked out at `<root>/tip`.
    fn lane(name: &str, picker: Option<&str>, first: &str, files: &[(&str, &str)]) -> Batch {
        let b = Batch::new(name, &[], false);
        std::fs::write(b.repo.join(".forgectl.yaml"), LANE_CONFIG).unwrap();
        if let Some(text) = picker {
            std::fs::create_dir_all(b.repo.join("scripts")).unwrap();
            std::fs::write(b.repo.join("scripts/ci-scope.sh"), text).unwrap();
        }
        git(&b.repo, &["add", "-A"]);
        git(&b.repo, &["commit", "-q", "-m", "trunk config"]);
        b.add_member("a", first);
        if !files.is_empty() {
            git(&b.repo, &["checkout", "-q", "feature/a"]);
            for (file, text) in files {
                let path = b.repo.join(file);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, text).unwrap();
            }
            git(&b.repo, &["add", "-A"]);
            git(&b.repo, &["commit", "-q", "-m", "more work a"]);
            git(&b.repo, &["checkout", "-q", "main"]);
            b.ok(&["sync-branch", "a"]);
        }
        let o = b.compose("n", &["a"]);
        assert!(o.status.success(), "{}", out(&o));
        let tip = b.root.join("tip");
        git(
            &b.repo,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                tip.to_str().unwrap(),
                "integration/n",
            ],
        );
        b
    }

    /// `batch-record n` on a file that holds only `line`.
    fn record_line(&self, line: &str) -> Output {
        let path = self.root.join("evidence-lane");
        std::fs::write(&path, format!("{line}\n")).unwrap();
        self.run(&["batch-record", "n", "--evidence", path.to_str().unwrap()])
    }

    fn lane_line(&self, verdict: &str, lane: &str) -> String {
        format!(
            "gate-lane {verdict} lane={lane} sha={} tree={} time=2026-12-23T00:00:00Z",
            self.rev("integration/n"),
            self.rev("integration/n^{tree}")
        )
    }

    /// The line is refused with `why`, and nothing is written.
    fn assert_line_refused(&self, line: &str, why: &[&str]) {
        let o = self.record_line(line);
        assert_eq!(o.status.code(), Some(EXIT_REFUSED), "{line}: {}", out(&o));
        for part in why {
            assert!(out(&o).contains(part), "{line}: no {part}: {}", out(&o));
        }
        assert!(
            self.show("n").get("evidence").is_none(),
            "{line}: a refused line was stored"
        );
    }

    fn assert_lane_stored(&self, lane: &str) {
        let o = self.record_line(&self.lane_line("pass", lane));
        assert!(o.status.success(), "{}", out(&o));
        let shown = self.show("n");
        assert_eq!(shown["verdict"], "green", "{shown}");
        let evidence = &shown["evidence"];
        assert_eq!(evidence["lane"], lane, "{shown}");
        assert_eq!(evidence["packages"], serde_json::json!([]), "{shown}");
        assert_eq!(evidence["sha"], self.rev("integration/n").as_str());
        assert_eq!(evidence["tree"], self.rev("integration/n^{tree}").as_str());
    }
}

#[test]
fn a_code_lane_pass_lands_every_member_with_no_gate_packages_line() {
    let b = three("lane-code");
    assert!(b.compose("n", &["a", "b", "c"]).status.success());
    let tip = b.rev("integration/n");
    b.assert_lane_stored("code");
    let shown = b.ok(&["show-batch", "n"]);
    assert!(shown.contains("lane=code"), "{shown}");
    let check = b.ok(&["check-merge-ready", "n", "--batch"]);
    assert!(
        check.contains("READY to merge") && check.contains("lane=code"),
        "{check}"
    );
    let o = b.land("n");
    assert!(o.status.success(), "{}", out(&o));
    assert_eq!(b.rev("main"), tip);
    for id in ["a", "b", "c"] {
        assert_eq!(b.status(id), "merged", "{id}");
    }
}

#[test]
fn a_docs_lane_pass_lands_a_change_of_only_markdown() {
    let b = Batch::lane("lane-docs", Some(PICKER_HELD), "a.md", &[("d/b.md", "b\n")]);
    let tip = b.rev("integration/n");
    b.assert_lane_stored("docs");
    let o = b.land("n");
    assert!(o.status.success(), "{}", out(&o));
    assert_eq!(b.rev("main"), tip);
    assert_eq!(b.status("a"), "merged");
}

#[test]
fn a_docs_lane_pass_is_refused_for_a_change_with_a_rust_file() {
    let b = Batch::lane(
        "lane-mixed",
        Some(PICKER_DOCS),
        "a.md",
        &[("src/x.rs", "\n")],
    );
    b.assert_line_refused(
        &b.lane_line("pass", "docs"),
        &["batch-lane-mismatch", "src/x.rs"],
    );
    b.assert_lane_stored("code");
}

/// A rename is a deletion of the old path: moving code to a Markdown name does
/// not make the change a docs change.
#[test]
fn a_docs_lane_pass_is_refused_when_a_rust_file_is_renamed_to_markdown() {
    let b = Batch::lane("lane-rename", Some(PICKER_DOCS), "a.md", &[]);
    let text = "fn one() {}\nfn two() {}\nfn three() {}\n";
    std::fs::write(b.repo.join("lib.rs"), text).unwrap();
    git(&b.repo, &["add", "-A"]);
    git(&b.repo, &["commit", "-q", "-m", "trunk code"]);
    git(&b.repo, &["checkout", "-q", "feature/a"]);
    git(&b.repo, &["merge", "-q", "--no-edit", "main"]);
    git(&b.repo, &["mv", "lib.rs", "lib.md"]);
    git(&b.repo, &["commit", "-q", "-m", "rename"]);
    git(&b.repo, &["checkout", "-q", "main"]);
    b.ok(&["sync-branch", "a"]);
    assert!(b.compose("n", &["a"]).status.success());
    git(
        &b.root.join("tip"),
        &["checkout", "-q", "--detach", "integration/n"],
    );
    b.assert_line_refused(
        &b.lane_line("pass", "docs"),
        &["batch-lane-mismatch", "lib.rs"],
    );
}

#[test]
fn a_docs_lane_pass_is_refused_when_trunks_picker_calls_the_markdown_code() {
    let b = Batch::lane("lane-picker", Some(PICKER_HELD), "held.md", &[]);
    b.assert_line_refused(
        &b.lane_line("pass", "docs"),
        &["batch-lane-mismatch", "held.md"],
    );
}

/// The branch's own picker says docs: trunk's copy is the one that answers.
#[test]
fn a_branch_cannot_lighten_its_lane_with_its_own_picker() {
    let b = Batch::lane(
        "lane-own-picker",
        Some(PICKER_HELD),
        "held.md",
        &[
            ("scripts/ci-scope.sh", PICKER_DOCS),
            (
                ".forgectl.yaml",
                &LANE_CONFIG.replace("['**/*.md']", "['**']"),
            ),
        ],
    );
    b.assert_line_refused(
        &b.lane_line("pass", "docs"),
        &["batch-lane-mismatch", "scripts/ci-scope.sh"],
    );
}

#[test]
fn a_branch_cannot_lighten_its_lane_with_its_own_docs_globs() {
    let b = Batch::lane(
        "lane-globs",
        Some(PICKER_DOCS),
        "src/x.rs",
        &[(
            ".forgectl.yaml",
            &LANE_CONFIG.replace("['**/*.md']", "['**/*.rs', '.forgectl.yaml']"),
        )],
    );
    b.assert_line_refused(
        &b.lane_line("pass", "docs"),
        &["batch-lane-mismatch", "src/x.rs"],
    );
}

#[test]
fn a_docs_lane_pass_is_refused_on_a_trunk_with_no_picker() {
    let b = Batch::lane("lane-no-scope", None, "a.md", &[]);
    b.assert_line_refused(&b.lane_line("pass", "docs"), &["batch-lane-no-scope"]);
    b.assert_lane_stored("code");
}

/// A picker that fails, or answers nothing, is doubt: the change needs code.
#[test]
fn a_docs_lane_pass_is_refused_when_the_picker_fails_or_no_checkout_is_at_the_tip() {
    let b = Batch::lane("lane-doubt", Some("echo lane=docs\nexit 1\n"), "a.md", &[]);
    b.assert_line_refused(&b.lane_line("pass", "docs"), &["batch-lane-mismatch"]);
    let b = Batch::lane("lane-no-checkout", Some(PICKER_DOCS), "a.md", &[]);
    git(&b.root.join("tip"), &["checkout", "-q", "--detach", "main"]);
    b.assert_line_refused(
        &b.lane_line("pass", "docs"),
        &["no checkout is at the batch tip"],
    );
}

#[test]
fn a_stale_or_malformed_lane_line_writes_nothing_and_a_fail_reads_red() {
    let b = Batch::lane("lane-stale", Some(PICKER_DOCS), "a.md", &[]);
    let trunk = b.rev("main");
    let good = b.lane_line("pass", "code");
    let (tip, tree) = (b.rev("integration/n"), b.rev("integration/n^{tree}"));
    b.assert_line_refused(&good.replace(&tip, &trunk), &["sha mismatch"]);
    b.assert_line_refused(
        &good.replace(&tree, &b.rev("main^{tree}")),
        &["tree mismatch"],
    );
    for (line, why) in [
        (b.lane_line("pass", "other"), "batch-lane-unknown"),
        (b.lane_line("fail", "other"), "batch-lane-unknown"),
        (good.replace(" lane=code", ""), "batch-lane-unknown"),
        (format!("{good} lane=docs"), "malformed"),
        (format!("{good} packages=x"), "malformed"),
        (
            good.replace("gate-lane pass", "gate-lane void"),
            "malformed",
        ),
        (good.replace("gate-lane pass ", "gate-lane "), "malformed"),
    ] {
        b.assert_line_refused(&line, &[why]);
    }
    let o = b.record_line(&b.lane_line("fail", "code"));
    assert_eq!(o.status.code(), Some(EXIT_REFUSED), "{}", out(&o));
    assert!(out(&o).contains("reads fail"), "{}", out(&o));
    let shown = b.show("n");
    assert_eq!(shown["verdict"], "red", "{shown}");
    assert_eq!(shown["evidence"]["lane"], "code", "{shown}");
    let o = b.land("n");
    assert_eq!(o.status.code(), Some(EXIT_REFUSED), "{}", out(&o));
    assert!(out(&o).contains("batch-not-green"), "{}", out(&o));
    b.assert_nothing_landed(&trunk, &["a"]);
}

/// The last gate line counts, whichever kind it is.
#[test]
fn a_gate_packages_line_after_a_lane_line_is_the_one_that_counts() {
    let b = Batch::lane("lane-last", Some(PICKER_DOCS), "a.md", &[]);
    let (tip, tree) = (b.rev("integration/n"), b.rev("integration/n^{tree}"));
    let o = b.record_line(&format!(
        "{}\ngate-packages void sha={tip} tree={tree} packages=x time=t",
        b.lane_line("pass", "code")
    ));
    assert!(out(&o).contains("reads void"), "{}", out(&o));
    let shown = b.show("n");
    assert_eq!(shown["verdict"], "red", "{shown}");
    assert!(shown["evidence"].get("lane").is_none(), "{shown}");
    let o = b.record_line(&format!(
        "gate-packages fail sha=old tree=old packages=x time=t\n{}",
        b.lane_line("pass", "code")
    ));
    assert!(o.status.success(), "{}", out(&o));
    assert_eq!(b.show("n")["verdict"], "green");
}

#[test]
fn a_lane_line_is_refused_under_an_executor_trust_policy() {
    let b = three("lane-trust");
    assert!(b.compose("n", &["a", "b", "c"]).status.success());
    b.trust_policy();
    b.assert_line_refused(
        &b.lane_line("pass", "code"),
        &["this project has an executor trust policy, and a hand-run record carries no execution receipt"],
    );
}

/// The monorepo's own lane picker and evidence writer, against this forgectl
/// (`ci-docs-lane-without-cargo-and-docs-only-refusals`). Trunk holds the real
/// `scripts/ci-scope.sh` and `scripts/ci-gates.sh`. The docs lane fails in this
/// repository, which holds none of its checks, so the writer's line reads
/// `fail`: it parses and reads red. The same line as a pass runs the picker.
#[test]
fn the_real_picker_and_the_real_writer_agree_with_batch_record() {
    let monorepo = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .parent()
        .unwrap();
    let picker = std::fs::read_to_string(monorepo.join("scripts/ci-scope.sh")).unwrap();
    let b = Batch::lane(
        "lane-real",
        Some(&picker),
        "a.md",
        &[("held.md", "x\n"), ("d/b.md", "b\n")],
    );
    let tip = b.root.join("tip");
    let evidence = b.root.join("evidence-real");
    let o = Command::new("bash")
        .arg(monorepo.join("scripts/ci-scope.sh"))
        .current_dir(&tip)
        .env_remove("CI_LANES")
        .env("CI_TRUNK", b.rev("main"))
        .output()
        .unwrap();
    assert!(out(&o).starts_with("lane=docs"), "{}", out(&o));

    // The writer finds its repository from its own path, so it runs from a
    // clone of the tip that holds it.
    let writer = b.root.join("writer");
    git(
        &b.root,
        &[
            "clone",
            "-q",
            b.repo.to_str().unwrap(),
            writer.to_str().unwrap(),
        ],
    );
    git(&writer, &["checkout", "-q", &b.rev("integration/n")]);
    let exclude = writer.join(".git/info/exclude");
    std::fs::write(exclude, "scripts/ci-gates.sh\nscripts/blocking-stdio.sh\n").unwrap();
    for file in ["scripts/ci-gates.sh", "scripts/blocking-stdio.sh"] {
        std::fs::copy(monorepo.join(file), writer.join(file)).unwrap();
    }
    let o = Command::new("bash")
        .args(["scripts/ci-gates.sh", "lane", "--evidence"])
        .arg(&evidence)
        .current_dir(&writer)
        .env_remove("CI_LANES")
        .env_remove("CI_DOCS_READER_TESTS")
        .env("CI_TRUNK", b.rev("main"))
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(1), "{}", out(&o));
    let line = std::fs::read_to_string(&evidence).unwrap();
    let line = line.trim_end();
    assert!(line.starts_with("gate-lane fail lane=docs sha="), "{line}");
    let o = b.record_line(line);
    assert!(out(&o).contains("reads fail"), "{}", out(&o));
    let shown = b.show("n");
    assert_eq!(shown["verdict"], "red", "{shown}");
    assert_eq!(shown["evidence"]["lane"], "docs", "{shown}");
    let o = b.record_line(&line.replace("gate-lane fail", "gate-lane pass"));
    assert!(o.status.success(), "{}", out(&o));
    assert_eq!(b.show("n")["verdict"], "green");
}

/// The real picker calls a document that trunk's shipped code embeds code.
#[test]
fn the_real_picker_refuses_a_docs_pass_on_an_embedded_document() {
    let monorepo = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .parent()
        .unwrap();
    let picker = std::fs::read_to_string(monorepo.join("scripts/ci-scope.sh")).unwrap();
    let b = Batch::lane("lane-real-embed", Some(&picker), "a.md", &[]);
    std::fs::create_dir_all(b.repo.join("src")).unwrap();
    std::fs::write(
        b.repo.join("src/lib.rs"),
        "pub const A: &str = include_str!(\"../a.md\");\n",
    )
    .unwrap();
    git(&b.repo, &["add", "-A"]);
    git(&b.repo, &["commit", "-q", "-m", "trunk embeds a.md"]);
    git(&b.repo, &["checkout", "-q", "feature/a"]);
    git(&b.repo, &["merge", "-q", "--no-edit", "main"]);
    git(&b.repo, &["checkout", "-q", "main"]);
    b.ok(&["sync-branch", "a"]);
    assert!(b.compose("n", &["a"]).status.success());
    git(
        &b.root.join("tip"),
        &["checkout", "-q", "--detach", "integration/n"],
    );
    b.assert_line_refused(
        &b.lane_line("pass", "docs"),
        &["batch-lane-mismatch", "a.md"],
    );
}

#[test]
fn batch_record_help_names_the_lane_line() {
    let o = support::forgectl()
        .args(["batch-record", "--help"])
        .output()
        .unwrap();
    assert!(
        o.status.success() && out(&o).contains("gate-lane"),
        "{}",
        out(&o)
    );
}
