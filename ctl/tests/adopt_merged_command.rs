//! `forgectl adopt-merged`, driven through the real binary against a real git
//! repository and a real in-process flowd: the trunk-ancestry check is a git
//! question, and the grant is flowd's policy, the same as `merge-feature`'s
//! (`gate_authority.rs` stands flowd up the same way).

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::support;
use support::lib_helpers::{start_scratch_flowd_granting, xdg_config_home_for};

const EXIT_REFUSED: i32 = 6;

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "forgectl-adopt-merged-{}-{}",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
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

/// Run forgectl against `store`. `xdg` names the global config that points it
/// at a flowd; `None` leaves the node naming none.
fn forgectl(repo: &Path, store: &Path, xdg: Option<&Path>, args: &[&str]) -> Output {
    let mut cmd = crate::support::forgectl();
    cmd.current_dir(repo)
        .arg("--db")
        .arg(store)
        .args(args)
        .env_remove("FORGECTL_AGENT");
    match xdg {
        Some(x) => cmd.env("XDG_CONFIG_HOME", x),
        None => cmd.env_remove("XDG_CONFIG_HOME"),
    };
    cmd.output().unwrap()
}

fn out(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn feature_yaml(store: &Path, id: &str) -> String {
    std::fs::read_to_string(store.join(format!("features/{id}.yaml"))).unwrap_or_default()
}

/// A repo whose `main` holds `on_trunk`, and a side branch holding `off_trunk`.
fn setup(name: &str) -> (PathBuf, PathBuf, PathBuf, String, String) {
    let root = scratch(name);
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "base"]);
    git(
        &repo,
        &["commit", "-q", "--allow-empty", "-m", "external merge"],
    );
    let on_trunk = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "-q", "-b", "side"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "unmerged"]);
    let off_trunk = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "-q", "main"]);
    let store = root.join("proj.plan");
    for (id, branch) in [("ext", "ext"), ("dependent", "dep")] {
        let o = forgectl(&repo, &store, None, &["add-feature", id, "work", branch]);
        assert!(o.status.success(), "add-feature: {}", out(&o));
    }
    let o = forgectl(
        &repo,
        &store,
        None,
        &["add-dependency", "dependent", "--depends-on", "ext"],
    );
    assert!(o.status.success(), "add-dependency: {}", out(&o));
    (root, repo, store, on_trunk, off_trunk)
}

#[test]
fn adopt_merged_refuses_an_off_trunk_sha_and_adopts_one_on_trunk() {
    let (root, repo, store, on_trunk, off_trunk) = setup("flow");
    let (socket, _log) = start_scratch_flowd_granting(&["adopt-merged"], None);
    let xdg = xdg_config_home_for(&socket);
    let x = Some(xdg.as_path());
    let before = feature_yaml(&store, "ext");

    let refused = forgectl(
        &repo,
        &store,
        x,
        &["adopt-merged", "ext", "--commit", &off_trunk],
    );
    assert_eq!(
        refused.status.code(),
        Some(EXIT_REFUSED),
        "{}",
        out(&refused)
    );
    assert!(out(&refused).contains("not-on-trunk"), "{}", out(&refused));
    assert_eq!(before, feature_yaml(&store, "ext"));

    let unknown = forgectl(
        &repo,
        &store,
        x,
        &["adopt-merged", "ghost", "--commit", &on_trunk],
    );
    assert_eq!(
        unknown.status.code(),
        Some(EXIT_REFUSED),
        "{}",
        out(&unknown)
    );
    assert!(
        out(&unknown).contains("unknown-feature"),
        "{}",
        out(&unknown)
    );

    let adopted = forgectl(
        &repo,
        &store,
        x,
        &[
            "adopt-merged",
            "ext",
            "--commit",
            &on_trunk[..7],
            "--ci-exit",
            "2",
        ],
    );
    assert!(adopted.status.success(), "{}", out(&adopted));
    assert!(out(&adopted).contains("advisory"), "{}", out(&adopted));

    let evidence = format!("CI evidence: adopted: external CI exit 2 (advisory) at {on_trunk}");
    let shown = out(&forgectl(&repo, &store, None, &["show-feature", "ext"]));
    assert!(shown.contains("Status: merged"), "{shown}");
    assert!(shown.contains(&evidence), "{shown}");

    // A sync rewrites the feature's ci_* facts and saves; the adopted
    // evidence lives in its own field and must survive it.
    let synced = forgectl(&repo, &store, None, &["sync-branch", "ext"]);
    let shown = out(&forgectl(&repo, &store, None, &["show-feature", "ext"]));
    assert!(
        shown.contains(&evidence),
        "sync-branch cleared the evidence:\n{}\n{shown}",
        out(&synced)
    );

    let ready = out(&forgectl(
        &repo,
        &store,
        None,
        &["check-merge-ready", "ext"],
    ));
    assert!(ready.contains("already-done"), "{ready}");

    let again = forgectl(
        &repo,
        &store,
        x,
        &["adopt-merged", "ext", "--commit", &on_trunk],
    );
    assert!(again.status.success(), "idempotent: {}", out(&again));

    let status = forgectl(&repo, &store, None, &["set-status", "ext", "merged"]);
    assert_eq!(status.status.code(), Some(EXIT_REFUSED), "{}", out(&status));

    let next = out(&forgectl(&repo, &store, None, &["select-next"]));
    assert!(next.contains("dependent"), "dependent unblocks: {next}");

    let _ = std::fs::remove_dir_all(root);
}

/// adopt-merged writes the plan in this process, so it never asks flowd and
/// never starts one. A caller-chosen socket (here through the global config,
/// as `FLOWD_SOCKET` or `HOME` would) sees no connection and decides nothing
/// (CTL-N-5, CTL-N-6).
#[test]
fn a_caller_chosen_flowd_socket_is_never_contacted_by_adopt_merged() {
    let (root, repo, store, on_trunk, _) = setup("stub-socket");
    let (socket, connections) = support::lib_helpers::start_stub_flowd_socket(&root);
    let xdg = xdg_config_home_for(&socket);

    let adopted = forgectl(
        &repo,
        &store,
        Some(&xdg),
        &["adopt-merged", "ext", "--commit", &on_trunk],
    );
    assert!(adopted.status.success(), "{}", out(&adopted));
    assert_eq!(
        connections.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "adopt-merged must not contact the socket the caller chose"
    );
    let shown = out(&forgectl(&repo, &store, None, &["show-feature", "ext"]));
    assert!(shown.contains("Status: merged"), "{shown}");

    let _ = std::fs::remove_dir_all(root);
}

/// A feature whose local branch exists is adopted only at a trunk commit that
/// contains the branch tip. Trunk HEAD from before the merge is refused, and
/// the merge commit that brings the branch in is accepted.
#[test]
fn adopt_merged_refuses_a_trunk_commit_missing_the_branch_tip_then_accepts_the_merge() {
    let (root, repo, store, _, _) = setup("branch-tip");
    let (socket, _log) = start_scratch_flowd_granting(&["adopt-merged"], None);
    let xdg = xdg_config_home_for(&socket);
    let x = Some(xdg.as_path());
    git(&repo, &["checkout", "-q", "-b", "ext"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "ext work"]);
    let tip = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "-q", "main"]);
    let trunk = git(&repo, &["rev-parse", "HEAD"]);

    let refused = forgectl(
        &repo,
        &store,
        x,
        &["adopt-merged", "ext", "--commit", &trunk],
    );
    let text = out(&refused);
    assert_eq!(refused.status.code(), Some(EXIT_REFUSED), "{text}");
    assert!(text.contains("branch-not-contained"), "{text}");
    assert!(text.contains(&tip) && text.contains(&trunk), "{text}");
    let shown = out(&forgectl(&repo, &store, None, &["show-feature", "ext"]));
    assert!(!shown.contains("Status: merged"), "{shown}");

    git(&repo, &["merge", "-q", "--no-ff", "-m", "merge ext", "ext"]);
    let merged = git(&repo, &["rev-parse", "HEAD"]);
    let ok = forgectl(
        &repo,
        &store,
        x,
        &["adopt-merged", "ext", "--commit", &merged],
    );
    assert!(ok.status.success(), "{}", out(&ok));
    let shown = out(&forgectl(&repo, &store, None, &["show-feature", "ext"]));
    assert!(shown.contains("Status: merged"), "{shown}");

    let _ = std::fs::remove_dir_all(root);
}

/// The wrong adoption from before the branch check: trunk HEAD recorded while
/// the branch did not exist. A plain adoption of the real merge is blocked, a
/// `--replace` naming some other sha is refused, and `--replace` naming the
/// recorded sha swaps it and keeps the old sha in the record.
#[test]
fn adopt_merged_replace_corrects_a_wrong_adoption_and_keeps_the_old_sha() {
    let (root, repo, store, _, _) = setup("replace");
    let (socket, _log) = start_scratch_flowd_granting(&["adopt-merged"], None);
    let xdg = xdg_config_home_for(&socket);
    let x = Some(xdg.as_path());
    let wrong = git(&repo, &["rev-parse", "HEAD"]);
    let o = forgectl(
        &repo,
        &store,
        x,
        &["adopt-merged", "dependent", "--commit", &wrong],
    );
    assert!(o.status.success(), "{}", out(&o));

    git(&repo, &["checkout", "-q", "-b", "dep"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "dep work"]);
    git(&repo, &["checkout", "-q", "main"]);
    git(&repo, &["merge", "-q", "--no-ff", "-m", "merge dep", "dep"]);
    let merged = git(&repo, &["rev-parse", "HEAD"]);

    let blocked = forgectl(
        &repo,
        &store,
        x,
        &["adopt-merged", "dependent", "--commit", &merged],
    );
    assert_eq!(
        blocked.status.code(),
        Some(EXIT_REFUSED),
        "{}",
        out(&blocked)
    );
    assert!(out(&blocked).contains("already-done"), "{}", out(&blocked));

    let other = git(&repo, &["rev-parse", "dep"]);
    let mismatch = forgectl(
        &repo,
        &store,
        x,
        &[
            "adopt-merged",
            "dependent",
            "--commit",
            &merged,
            "--replace",
            &other,
        ],
    );
    assert_eq!(
        mismatch.status.code(),
        Some(EXIT_REFUSED),
        "{}",
        out(&mismatch)
    );
    assert!(
        out(&mismatch).contains("replace-mismatch"),
        "{}",
        out(&mismatch)
    );

    let fixed = forgectl(
        &repo,
        &store,
        x,
        &[
            "adopt-merged",
            "dependent",
            "--commit",
            &merged,
            "--replace",
            &wrong,
        ],
    );
    assert!(fixed.status.success(), "{}", out(&fixed));
    let shown = out(&forgectl(
        &repo,
        &store,
        None,
        &["show-feature", "dependent"],
    ));
    assert!(
        shown.contains(&format!("Superseded merge commits: {wrong}")),
        "{shown}"
    );

    let _ = std::fs::remove_dir_all(root);
}

/// A receipt `ci/flake-grade.py` wrote, graded flaky.
const FLAKY_RECEIPT: &str = include_str!("fixtures/flake_grade_receipt.json");
const FLAKY_TEST: &str = "binary::store_lock::two_writers_take_turns";

/// Open audit `audit` on `test`, owned by the repair feature `repair`. With
/// `grade` it is graded flaky, which puts the skip in force.
fn open_audit(repo: &Path, store: &Path, audit: &str, test: &str, repair: &str, grade: bool) {
    let o = forgectl(
        repo,
        store,
        None,
        &[
            "flake-audit",
            "open",
            audit,
            "--test",
            test,
            "--package",
            "forgectl",
            "--feature",
            repair,
            "--outcome",
            "pass",
            "--outcome",
            "fail",
            "--trunk-outcome",
            "pass",
        ],
    );
    assert!(o.status.success(), "open {audit}: {}", out(&o));
    if grade {
        let receipt = store.with_file_name("grade.json");
        std::fs::write(&receipt, FLAKY_RECEIPT).unwrap();
        let receipt = receipt.display().to_string();
        let o = forgectl(
            repo,
            store,
            None,
            &["flake-audit", "grade", audit, "--receipt", &receipt],
        );
        assert!(o.status.success(), "grade {audit}: {}", out(&o));
        assert!(out(&o).contains("graded flaky"), "{}", out(&o));
    }
}

fn audit_yaml(store: &Path, audit: &str) -> String {
    std::fs::read_to_string(store.join(format!("flake-audits/{audit}.yaml"))).unwrap()
}

fn audit_shown(repo: &Path, store: &Path, audit: &str) -> String {
    out(&forgectl(
        repo,
        store,
        None,
        &["flake-audit", "show", audit],
    ))
}

fn adopt(repo: &Path, store: &Path, id: &str, commit: &str) -> String {
    let o = forgectl(repo, store, None, &["adopt-merged", id, "--commit", commit]);
    assert!(o.status.success(), "adopt {id}: {}", out(&o));
    out(&o)
}

/// `adopt-merged-skips-flake-audit-merge-hook`: another feature's adoption is
/// logged on the skip in force, and the repair's adoption closes the audit
/// still being graded and lifts the skipped one, in one plan write.
#[test]
fn adopt_merged_logs_admissions_under_a_skip_and_moves_the_audits_it_repairs() {
    let (root, repo, store, on_trunk, _) = setup("flake-hook");
    open_audit(&repo, &store, "skipped", FLAKY_TEST, "ext", true);
    open_audit(&repo, &store, "grading", "binary::other::t", "ext", false);
    let ungraded = audit_yaml(&store, "grading");

    let said = adopt(&repo, &store, "dependent", &on_trunk);
    assert!(
        said.contains(&format!("flake audit skipped: logged {on_trunk}")),
        "{said}"
    );
    let shown = audit_shown(&repo, &store, "skipped");
    assert!(shown.contains("[skipped]"), "{shown}");
    assert!(
        shown.contains(&format!(
            "logged: {on_trunk} by dependent (no selection recorded (every package assumed))"
        )),
        "{shown}"
    );
    assert_eq!(ungraded, audit_yaml(&store, "grading"), "no skip, no log");

    let said = adopt(&repo, &store, "ext", &on_trunk);
    assert!(
        said.contains("flake audit grading: the repair merged before a grade"),
        "{said}"
    );
    assert!(
        said.contains("flake audit skipped: the skip lifted; 1 logged commit(s) need a recheck"),
        "{said}"
    );
    let shown = audit_shown(&repo, &store, "grading");
    assert!(shown.contains("closed: clean"), "{shown}");
    let shown = audit_shown(&repo, &store, "skipped");
    assert!(shown.contains("[rechecking]"), "{shown}");
    assert!(shown.contains("skip lifted at"), "{shown}");
    assert!(shown.contains("recheck log 1"), "{shown}");

    let written = git(&store, &["show", "--name-only", "--format=", "HEAD"]);
    for file in [
        "features/ext.yaml",
        "flake-audits/grading.yaml",
        "flake-audits/skipped.yaml",
    ] {
        assert!(written.contains(file), "one plan write: {written}");
    }

    let _ = std::fs::remove_dir_all(root);
}

/// A repeat of an adopted commit changes no audit, even one whose skip came
/// into force after the first adoption and so has not logged that commit.
#[test]
fn a_repeated_adopt_merged_of_the_same_commit_changes_no_audit() {
    let (root, repo, store, on_trunk, _) = setup("flake-repeat");
    open_audit(&repo, &store, "earlier", FLAKY_TEST, "ext", true);
    adopt(&repo, &store, "dependent", &on_trunk);
    assert!(audit_shown(&repo, &store, "earlier").contains("recheck log 1"));
    // Graded after the adoption: a hook run on the repeat would log here.
    open_audit(&repo, &store, "later", "binary::other::t", "ext", false);
    let receipt = store.with_file_name("later.json");
    std::fs::write(
        &receipt,
        FLAKY_RECEIPT.replace(FLAKY_TEST, "binary::other::t"),
    )
    .unwrap();
    let receipt = receipt.display().to_string();
    let o = forgectl(
        &repo,
        &store,
        None,
        &["flake-audit", "grade", "later", "--receipt", &receipt],
    );
    assert!(o.status.success(), "{}", out(&o));
    assert!(audit_shown(&repo, &store, "later").contains("[skipped]"));
    let before = (audit_yaml(&store, "earlier"), audit_yaml(&store, "later"));

    let again = adopt(&repo, &store, "dependent", &on_trunk);
    assert!(again.contains("Nothing changed"), "{again}");
    assert!(!again.contains("flake audit"), "{again}");
    assert_eq!(
        before,
        (audit_yaml(&store, "earlier"), audit_yaml(&store, "later"))
    );

    let _ = std::fs::remove_dir_all(root);
}
