//! `forgectl-merge-feature-lands-batch-local`: `batch-compose`, `batch-record`,
//! `check-merge-ready --batch` and `merge-feature --batch --no-push`, driven
//! through the real binary against a real git repository, a real plan store
//! and a real in-process flowd. A batch lands whole, in one compare-and-swap,
//! or not at all.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::support;
use support::lib_helpers::{plan_commit_count, start_scratch_flowd_granting, xdg_config_home_for};

const EXIT_REFUSED: i32 = 6;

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
    let (deny, _) = start_scratch_flowd_granting(&["release-tag"], None);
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

#[test]
fn a_batch_landing_with_a_push_is_not_built() {
    let b = three("push");
    assert!(b.compose("n", &["a", "b", "c"]).status.success());
    b.record_pass("n");
    let trunk = b.rev("main");
    let said = b.refused(&["merge-feature", "n", "--batch"]);
    assert!(said.contains("batch-push-not-built"), "{said}");
    b.assert_nothing_landed(&trunk, &["a", "b", "c"]);
}
