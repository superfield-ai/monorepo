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
    support::lib_helpers::allow_force_close(&mut cmd, args);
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

/// An empty commit on trunk, distinct from every other.
fn trunk_commit(repo: &Path, message: &str) -> String {
    git(repo, &["commit", "-q", "--allow-empty", "-m", message]);
    git(repo, &["rev-parse", "HEAD"])
}

/// Run `adopt-merged id` while another process adopts `other` between this
/// one's plan load and its save. The `git` on its `PATH` makes that second
/// adoption on the first ancestry question, which `adopt-merged` asks after
/// it has loaded the plan.
fn adopt_raced(
    root: &Path,
    repo: &Path,
    store: &Path,
    (id, commit): (&str, &str),
    (other, other_commit): (&str, &str),
) -> Output {
    let real_path = std::env::var("PATH").unwrap();
    let armed = root.join("armed");
    std::fs::write(&armed, "").unwrap();
    let forgectl_bin = crate::support::forgectl();
    let shim = format!(
        "#!/bin/sh\n\
         PATH='{real_path}'\n\
         case \" $* \" in *\" --is-ancestor \"*)\n\
         if [ -e '{armed}' ]; then\n\
         rm '{armed}'\n\
         '{bin}' --db '{store}' adopt-merged {other} --commit {other_commit} >&2 || exit 1\n\
         fi;;\n\
         esac\n\
         exec git \"$@\"\n",
        armed = armed.display(),
        bin = forgectl_bin.get_program().to_string_lossy(),
        store = store.display(),
    );
    crate::support::write_executable_atomic(&root.join("shim/git"), shim.as_bytes());
    let mut cmd = crate::support::forgectl();
    cmd.current_dir(repo)
        .arg("--db")
        .arg(store)
        .args(["adopt-merged", id, "--commit", commit])
        .env(
            "PATH",
            format!("{}:{real_path}", root.join("shim").display()),
        )
        .env_remove("FORGECTL_AGENT")
        .env_remove("XDG_CONFIG_HOME");
    let o = cmd.output().unwrap();
    assert!(!armed.exists(), "the second writer never ran: {}", out(&o));
    o
}

/// Another writer changes an audit between the load and the save: the whole
/// adoption is refused, and the rerun records it with its log entry, and for
/// the repair with the lift.
#[test]
fn a_contested_audit_refuses_the_whole_adoption_and_the_rerun_records_both() {
    let (root, repo, store, on_trunk, _) = setup("flake-race");
    for id in ["third", "fourth"] {
        let o = forgectl(&repo, &store, None, &["add-feature", id, "work", id]);
        assert!(o.status.success(), "add-feature: {}", out(&o));
    }
    let third = trunk_commit(&repo, "third");
    let repair = trunk_commit(&repo, "repair");
    let fourth = trunk_commit(&repo, "fourth");
    open_audit(&repo, &store, "skipped", FLAKY_TEST, "ext", true);

    let before = feature_yaml(&store, "dependent");
    let refused = adopt_raced(
        &root,
        &repo,
        &store,
        ("dependent", &on_trunk),
        ("third", &third),
    );
    assert_eq!(refused.status.code(), Some(4), "{}", out(&refused));
    assert!(
        out(&refused).contains("flake-audits/skipped.yaml changed on disk"),
        "{}",
        out(&refused)
    );
    assert_eq!(before, feature_yaml(&store, "dependent"));

    let said = adopt(&repo, &store, "dependent", &on_trunk);
    assert!(said.contains("Adopted dependent"), "{said}");
    let shown = audit_shown(&repo, &store, "skipped");
    assert!(shown.contains("recheck log 2"), "{shown}");
    assert!(
        shown.contains(&format!("logged: {on_trunk} by dependent")),
        "{shown}"
    );

    let before = feature_yaml(&store, "ext");
    let refused = adopt_raced(&root, &repo, &store, ("ext", &repair), ("fourth", &fourth));
    assert_eq!(refused.status.code(), Some(4), "{}", out(&refused));
    assert_eq!(before, feature_yaml(&store, "ext"));
    assert!(audit_shown(&repo, &store, "skipped").contains("[skipped]"));

    let said = adopt(&repo, &store, "ext", &repair);
    assert!(said.contains("Adopted ext"), "{said}");
    let shown = audit_shown(&repo, &store, "skipped");
    assert!(shown.contains("[rechecking]"), "{shown}");
    assert!(shown.contains("skip lifted at"), "{shown}");
    assert!(shown.contains("recheck log 3"), "{shown}");

    let _ = std::fs::remove_dir_all(root);
}

/// A `--replace` is a new record: the replacing commit is logged, and the
/// replaced one stays in the log.
#[test]
fn adopt_merged_replace_logs_the_replacing_commit() {
    let (root, repo, store, wrong, _) = setup("flake-replace");
    open_audit(&repo, &store, "skipped", FLAKY_TEST, "ext", true);
    adopt(&repo, &store, "dependent", &wrong);
    let real = trunk_commit(&repo, "the real merge");

    let o = forgectl(
        &repo,
        &store,
        None,
        &[
            "adopt-merged",
            "dependent",
            "--commit",
            &real,
            "--replace",
            &wrong,
        ],
    );
    assert!(o.status.success(), "{}", out(&o));
    let shown = audit_shown(&repo, &store, "skipped");
    assert!(shown.contains("recheck log 2"), "{shown}");
    for commit in [&wrong, &real] {
        assert!(
            shown.contains(&format!("logged: {commit} by dependent")),
            "{shown}"
        );
    }

    let _ = std::fs::remove_dir_all(root);
}

/// Record a green CI result on the synced head of `id` whose selection holds
/// only `melt`.
fn record_melt_only_run(repo: &Path, store: &Path, id: &str, head: &str) {
    use forge_core::plan::results::{
        write_step_result, StepResultFile, RESULT_FORMAT_VERSION, WORKFLOW_NAME,
    };
    let synced = forgectl(repo, store, None, &["sync-branch", id]);
    // The scratch repository has no manifest, so forgectl runs on defaults.
    let config = forge_core::config::Config::default();
    let db = forge_core::Database::load_with_config(store, config).unwrap();
    assert_eq!(
        db.features[id].branch_sha.as_deref(),
        Some(head),
        "{}",
        out(&synced)
    );
    let selection = forge_core::package_selection::PackageSelection {
        mode: "scoped".to_string(),
        selected: [("melt".to_string(), "changed".to_string())].into(),
        ..Default::default()
    };
    write_step_result(
        store,
        &StepResultFile {
            format_version: RESULT_FORMAT_VERSION,
            sha: head.to_string(),
            workflow: WORKFLOW_NAME.to_string(),
            workflow_hash: db.config().ci_cost_workflow_hash(),
            image: db.effective_ci_image().to_string(),
            step: "ci".to_string(),
            conclusion: forge_core::StepConclusion::Success,
            tests_collected: 1,
            tests_executed: 1,
            tests_skipped: 0,
            recorded_at: 1,
            receipt: None,
            selection: Vec::new(),
            profile: None,
            job_evidence: None,
            sandbox: None,
            prefetch: None,
            package_selection: Some(selection),
            trace_id: None,
            speculative_tree: None,
            speculative_entries: Vec::new(),
            per_check: Vec::new(),
            infrastructure_class: None,
            attempts: Vec::new(),
        },
    )
    .unwrap();
}

/// A recorded selection reaches the hook only when the adopted tree is the
/// tested one. A merge that also carries newer trunk work reads as every
/// package.
#[test]
fn adopt_merged_reads_a_recorded_selection_only_for_the_tested_tree() {
    let (root, repo, store, _, _) = setup("flake-selection");
    let o = forgectl(
        &repo,
        &store,
        None,
        &["add-feature", "third", "work", "third"],
    );
    assert!(o.status.success(), "add-feature: {}", out(&o));
    open_audit(&repo, &store, "skipped", FLAKY_TEST, "third", true);
    let commit_file = |name: &str| {
        std::fs::write(repo.join(name), name).unwrap();
        git(&repo, &["add", name]);
        git(&repo, &["commit", "-q", "-m", name]);
        git(&repo, &["rev-parse", "HEAD"])
    };

    git(&repo, &["checkout", "-q", "-b", "ext"]);
    let tip = commit_file("ext.txt");
    record_melt_only_run(&repo, &store, "ext", &tip);
    git(&repo, &["checkout", "-q", "main"]);
    git(&repo, &["merge", "-q", "--no-ff", "-m", "merge ext", "ext"]);
    let same_tree = git(&repo, &["rev-parse", "HEAD"]);
    let said = adopt(&repo, &store, "ext", &same_tree);
    assert!(!said.contains("logged"), "melt only: {said}");

    git(&repo, &["checkout", "-q", "-b", "dep"]);
    let tip = commit_file("dep.txt");
    record_melt_only_run(&repo, &store, "dependent", &tip);
    git(&repo, &["checkout", "-q", "main"]);
    commit_file("trunk.txt");
    git(&repo, &["merge", "-q", "--no-ff", "-m", "merge dep", "dep"]);
    let other_tree = git(&repo, &["rev-parse", "HEAD"]);
    adopt(&repo, &store, "dependent", &other_tree);
    let shown = audit_shown(&repo, &store, "skipped");
    assert!(
        shown.contains(&format!(
            "logged: {other_tree} by dependent (no selection recorded (every package assumed))"
        )),
        "{shown}"
    );
    assert!(shown.contains("recheck log 1"), "{shown}");

    let _ = std::fs::remove_dir_all(root);
}

/// The merge commit `derived.json` caches for `id`.
fn derived_merge_commit(store: &Path, id: &str) -> Option<String> {
    let path = forge_core::plan::sidecar::derived_path(store);
    let text = std::fs::read_to_string(path).unwrap();
    let cache: serde_json::Value = serde_json::from_str(&text).unwrap();
    Some(cache["features"][id]["merge_commit"].as_str()?.to_string())
}

/// Make `id` the only feature of group `solo`, so adopting it archives both.
fn solo_group(repo: &Path, store: &Path, id: &str) {
    for args in [
        &["add-group", "solo", "--name", "Solo", "--goal", "g"][..],
        &["group-add-feature", "solo", id],
    ] {
        let o = forgectl(repo, store, None, args);
        assert!(o.status.success(), "{args:?}: {}", out(&o));
    }
}

/// The only open feature of a group, contested: no merge commit is cached, the
/// group stays where it is, and the rerun records the log entry, or for the
/// repair the lift.
#[test]
fn a_contested_adoption_of_a_groups_last_feature_writes_nothing() {
    for (name, id, wanted) in [
        ("solo-other", "dependent", "by dependent"),
        ("solo-repair", "ext", "skip lifted at"),
    ] {
        let (root, repo, store, on_trunk, _) = setup(name);
        let o = forgectl(&repo, &store, None, &["add-feature", "third", "w", "third"]);
        assert!(o.status.success(), "add-feature: {}", out(&o));
        let third = trunk_commit(&repo, "third");
        open_audit(&repo, &store, "skipped", FLAKY_TEST, "ext", true);
        solo_group(&repo, &store, id);
        let group = store.join("groups/solo.yaml");
        let before = (feature_yaml(&store, id), std::fs::read(&group).unwrap());

        let refused = adopt_raced(&root, &repo, &store, (id, &on_trunk), ("third", &third));
        assert_eq!(refused.status.code(), Some(4), "{}", out(&refused));
        assert_eq!(derived_merge_commit(&store, id), None, "{}", out(&refused));
        assert_eq!(
            before,
            (
                feature_yaml(&store, id),
                std::fs::read(&group).unwrap_or_default()
            ),
            "{}",
            out(&refused)
        );

        let said = adopt(&repo, &store, id, &on_trunk);
        assert!(said.contains("Adopted"), "{said}");
        assert!(!group.exists(), "the group is complete and archived");
        let shown = audit_shown(&repo, &store, "skipped");
        assert!(shown.contains(wanted), "{shown}");

        let _ = std::fs::remove_dir_all(root);
    }
}

/// The plan commit fails after the files are written: they are put back and no
/// merge commit is cached, so the rerun records the adoption and the audit.
#[test]
fn an_adoption_whose_plan_commit_fails_writes_nothing() {
    let (root, repo, store, on_trunk, _) = setup("commit-fails");
    open_audit(&repo, &store, "skipped", FLAKY_TEST, "ext", true);
    let lock = root.join("proj.plan.git/refs/heads/plan.lock");
    std::fs::write(&lock, "").unwrap();
    let before = (feature_yaml(&store, "ext"), audit_yaml(&store, "skipped"));

    let failed = forgectl(
        &repo,
        &store,
        None,
        &["adopt-merged", "ext", "--commit", &on_trunk],
    );
    assert!(!failed.status.success(), "{}", out(&failed));
    assert_eq!(
        derived_merge_commit(&store, "ext"),
        None,
        "{}",
        out(&failed)
    );
    assert_eq!(
        before,
        (feature_yaml(&store, "ext"), audit_yaml(&store, "skipped"))
    );

    std::fs::remove_file(&lock).unwrap();
    let said = adopt(&repo, &store, "ext", &on_trunk);
    assert!(said.contains("Adopted ext"), "{said}");
    assert_eq!(derived_merge_commit(&store, "ext"), Some(on_trunk));
    let shown = audit_shown(&repo, &store, "skipped");
    assert!(shown.contains("skip lifted at"), "{shown}");

    let _ = std::fs::remove_dir_all(root);
}

/// The plan commit lands and the sidecar write then fails (a debug-only
/// fault): the cached merge commit is lost, and the next command of any kind
/// restores it, so the rerun of the adoption reports it instead of refusing it
/// as already done.
#[test]
fn a_failed_sidecar_write_is_repaired_by_the_next_command() {
    let (root, repo, store, on_trunk, _) = setup("sidecar-repair");

    let mut cmd = crate::support::forgectl();
    let failed = cmd
        .current_dir(&repo)
        .arg("--db")
        .arg(&store)
        .args(["adopt-merged", "ext", "--commit", &on_trunk])
        .env("FORGECTL_TEST_FAIL_SIDECAR_AFTER_COMMIT", "1")
        .env_remove("FORGECTL_AGENT")
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .unwrap();
    assert!(!failed.status.success(), "{}", out(&failed));
    assert!(
        feature_yaml(&store, "ext").is_empty() || !feature_yaml(&store, "ext").contains("proposed"),
        "the plan commit landed"
    );
    assert_eq!(derived_merge_commit_or_none(&store, "ext"), None);

    let shown = out(&forgectl(&repo, &store, None, &["show-feature", "ext"]));
    assert!(shown.contains("Status: merged"), "{shown}");
    assert_eq!(
        derived_merge_commit_or_none(&store, "ext"),
        Some(on_trunk.clone()),
        "the next command restores the cached merge commit: {shown}"
    );
    assert!(
        !forge_core::plan::sidecar::derived_path(&store)
            .with_file_name("repair.json")
            .exists(),
        "the repair record is spent"
    );

    let said = adopt(&repo, &store, "ext", &on_trunk);
    assert!(said.contains("already adopted at"), "{said}");

    let _ = std::fs::remove_dir_all(root);
}

/// `derived_merge_commit`, for a cache that may not exist yet.
fn derived_merge_commit_or_none(store: &Path, id: &str) -> Option<String> {
    let path = forge_core::plan::sidecar::derived_path(store);
    let text = std::fs::read_to_string(path).ok()?;
    let cache: serde_json::Value = serde_json::from_str(&text).ok()?;
    Some(cache["features"][id]["merge_commit"].as_str()?.to_string())
}

/// In `forgectl shell`, an adoption another process contested is refused, and
/// the session carries on: a later save with no conflict succeeds.
#[test]
fn a_refused_save_does_not_block_the_session() {
    use std::io::Write;
    use std::process::Stdio;

    let (root, repo, store, on_trunk, _) = setup("shell-refused");
    let o = forgectl(&repo, &store, None, &["add-feature", "third", "w", "third"]);
    assert!(o.status.success(), "add-feature: {}", out(&o));
    let third = trunk_commit(&repo, "third");
    open_audit(&repo, &store, "skipped", FLAKY_TEST, "ext", true);

    let real_path = std::env::var("PATH").unwrap();
    let armed = root.join("armed");
    std::fs::write(&armed, "").unwrap();
    let shim = format!(
        "#!/bin/sh\n\
         PATH='{real_path}'\n\
         case \" $* \" in *\" --is-ancestor \"*)\n\
         if [ -e '{armed}' ]; then\n\
         rm '{armed}'\n\
         '{bin}' --db '{store}' adopt-merged third --commit {third} >&2 || exit 1\n\
         fi;;\n\
         esac\n\
         exec git \"$@\"\n",
        armed = armed.display(),
        bin = crate::support::forgectl().get_program().to_string_lossy(),
        store = store.display(),
    );
    crate::support::write_executable_atomic(&root.join("shim/git"), shim.as_bytes());

    let mut child = crate::support::forgectl()
        .current_dir(&repo)
        .arg("--db")
        .arg(&store)
        .arg("shell")
        .env(
            "PATH",
            format!("{}:{real_path}", root.join("shim").display()),
        )
        .env_remove("FORGECTL_AGENT")
        .env_remove("XDG_CONFIG_HOME")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let script =
        format!("adopt-merged dependent --commit {on_trunk}\nadd-feature later w later\nexit\n");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    let shell = child.wait_with_output().unwrap();
    let said = out(&shell);

    assert!(!armed.exists(), "the second writer never ran: {said}");
    assert!(said.contains("changed on disk"), "{said}");
    assert_eq!(shell.status.code(), Some(0), "{said}");
    let shown = out(&forgectl(&repo, &store, None, &["show-feature", "later"]));
    assert!(
        shown.contains("later"),
        "the later save landed: {shown}\n{said}"
    );
    assert!(
        feature_yaml(&store, "dependent").contains("dependent"),
        "{said}"
    );
    assert!(
        derived_merge_commit_or_none(&store, "dependent").is_none(),
        "the refused adoption was not recorded: {said}"
    );

    let _ = std::fs::remove_dir_all(root);
}

/// `merge-feature` binds its save the way `adopt-merged` does: another writer
/// changes an audit while the merge lands, the whole save is refused, and the
/// adoption of the merge commit records the feature and the audit change.
#[test]
fn merge_feature_refuses_a_contested_audit_as_a_whole() {
    let (root, repo, store, _, _) = setup("merge-feature-race");
    let o = forgectl(&repo, &store, None, &["add-feature", "third", "w", "third"]);
    assert!(o.status.success(), "add-feature: {}", out(&o));
    let third = trunk_commit(&repo, "third");
    git(&repo, &["branch", "feature/auth", "main"]);
    git(&repo, &["checkout", "-q", "feature/auth"]);
    std::fs::write(repo.join("auth.rs"), "fn login() {}\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "auth"]);
    git(&repo, &["checkout", "-q", "main"]);

    let (socket, _log_root) = start_scratch_flowd_granting(&["set-ci", "merge-feature"], None);
    let xdg = xdg_config_home_for(&socket);
    for args in [
        vec!["add-feature", "auth", "users cannot log in", "feature/auth"],
        vec!["set-criteria", "auth", "--criterion", "login works"],
        vec!["sync-branch", "auth"],
        vec!["set-ci", "auth", "--green", "true", "--executed", "1"],
    ] {
        let o = forgectl(&repo, &store, Some(&xdg), &args);
        assert!(o.status.success(), "{args:?}: {}", out(&o));
    }
    open_audit(&repo, &store, "skipped", FLAKY_TEST, "ext", true);

    let real_path = std::env::var("PATH").unwrap();
    let armed = root.join("armed");
    std::fs::write(&armed, "").unwrap();
    let shim = format!(
        "#!/bin/sh\n\
         PATH='{real_path}'\n\
         if [ \"$1\" = merge ] && [ -e '{armed}' ]; then\n\
         rm '{armed}'\n\
         '{bin}' --db '{store}' adopt-merged third --commit {third} >&2 || exit 1\n\
         fi\n\
         exec git \"$@\"\n",
        armed = armed.display(),
        bin = crate::support::forgectl().get_program().to_string_lossy(),
        store = store.display(),
    );
    crate::support::write_executable_atomic(&root.join("shim/git"), shim.as_bytes());

    let before = feature_yaml(&store, "auth");
    let mut cmd = crate::support::forgectl();
    let refused = cmd
        .current_dir(&repo)
        .arg("--db")
        .arg(&store)
        .args(["merge-feature", "auth", "--no-push"])
        .env(
            "PATH",
            format!("{}:{real_path}", root.join("shim").display()),
        )
        .env("XDG_CONFIG_HOME", &xdg)
        .env_remove("FORGECTL_AGENT")
        .output()
        .unwrap();
    assert!(
        !armed.exists(),
        "the second writer never ran: {}",
        out(&refused)
    );
    assert_eq!(refused.status.code(), Some(4), "{}", out(&refused));
    assert_eq!(before, feature_yaml(&store, "auth"), "{}", out(&refused));
    assert_eq!(derived_merge_commit_or_none(&store, "auth"), None);
    let shown = audit_shown(&repo, &store, "skipped");
    assert!(
        shown.contains("by third"),
        "the other writer's entry stays: {shown}"
    );
    assert!(!shown.contains("by auth"), "{shown}");

    let merge = git(&repo, &["rev-parse", "HEAD"]);
    let said = adopt(&repo, &store, "auth", &merge);
    assert!(said.contains("Adopted auth"), "{said}");
    let shown = audit_shown(&repo, &store, "skipped");
    assert!(shown.contains("by auth"), "{shown}");
    assert!(shown.contains("by third"), "{shown}");

    let _ = std::fs::remove_dir_all(root);
}

/// forgectl with a private `HOME` and state directory under `root`, so the
/// build root, the ledger and the log directory belong to one test.
fn forgectl_at_home(root: &Path, repo: &Path, store: &Path, args: &[&str]) -> Output {
    crate::support::forgectl()
        .current_dir(repo)
        .arg("--db")
        .arg(store)
        .args(args)
        .env("HOME", root.join("home"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env_remove("FORGECTL_AGENT")
        .output()
        .unwrap()
}

/// A registered build folder for `ext` under the private home of `root`.
fn registered_build_dir(root: &Path, repo: &Path, store: &Path, files: &[&str]) -> PathBuf {
    // The private home has no git identity, and the plan commit needs one.
    std::fs::create_dir_all(root.join("home")).unwrap();
    std::fs::write(
        root.join("home/.gitconfig"),
        "[user]\n\tname = t\n\temail = t@t\n",
    )
    .unwrap();
    let build = root.join("home/tmp/monorepo-ci-user/wt-ext");
    for f in files {
        let path = build.join(f);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, f).unwrap();
    }
    let o = forgectl_at_home(
        root,
        repo,
        store,
        &[
            "build-output",
            "register",
            "ext",
            build.to_str().unwrap(),
            "--owner",
            "ci-user:test",
        ],
    );
    assert!(o.status.success(), "register: {}", out(&o));
    build
}

#[test]
fn adopt_merged_keeps_the_logs_and_removes_the_build_folder() {
    use std::os::unix::fs::PermissionsExt;
    let (root, repo, store, on_trunk, _) = setup("keeps-logs");
    let logs = [
        "logs/ci.log",
        "target/forge-test-skips.tsv",
        "target/ci-report.json",
        "target/nextest/ci/junit.xml",
    ];
    let mut files = logs.to_vec();
    files.push("target/debug/artifact");
    let build = registered_build_dir(&root, &repo, &store, &files);
    // A read-only tree, as a run leaves one.
    std::fs::set_permissions(build.join("logs"), std::fs::Permissions::from_mode(0o555)).unwrap();

    let adopted = forgectl_at_home(
        &root,
        &repo,
        &store,
        &["adopt-merged", "ext", "--commit", &on_trunk],
    );
    let said = out(&adopted);
    assert!(adopted.status.success(), "{said}");
    assert!(!build.exists(), "the build folder is gone: {said}");
    let kept = root.join("state/forgectl/proj/logs/adopted/ext");
    for f in logs {
        assert_eq!(
            std::fs::read_to_string(kept.join("wt-ext").join(f))
                .unwrap_or_else(|e| panic!("{f}: {e}\n{said}")),
            f
        );
    }
    assert!(!kept.join("wt-ext/target/debug").exists(), "{said}");
    let path = kept.display().to_string();
    assert!(said.contains(&path), "the path is printed: {said}");
    let shown = out(&forgectl_at_home(
        &root,
        &repo,
        &store,
        &["show-feature", "ext"],
    ));
    assert!(shown.contains("adopt-merged] Build logs"), "{shown}");
    assert!(shown.contains(&path), "{shown}");
    // The plan's own commit holds the note, so it outlives the node caches.
    assert!(
        git(&store, &["grep", "-c", "adopt-merged] Build logs", "HEAD"]).contains("ext.yaml"),
        "the plan records the note"
    );

    let _ = std::fs::remove_dir_all(root);
}

/// The log directory stays under its cap through `adopt-merged`: the oldest
/// file is dropped. Sparse files, so the test writes almost nothing.
#[test]
fn adopt_merged_drops_the_oldest_logs_to_stay_under_the_cap() {
    use forge_core::build_logs::LOG_CAP_BYTES;
    use std::time::{Duration, SystemTime};
    let (root, repo, store, on_trunk, _) = setup("log-cap");
    let adopted_logs = root.join("state/forgectl/proj/logs/adopted");
    let build = registered_build_dir(&root, &repo, &store, &["logs/new.log"]);
    let old = adopted_logs.join("earlier/wt/logs/old.log");
    let newer = adopted_logs.join("earlier/wt/logs/newer.log");
    std::fs::create_dir_all(old.parent().unwrap()).unwrap();
    for (path, age) in [(&old, 1_000), (&newer, 2_000)] {
        let file = std::fs::File::create(path).unwrap();
        file.set_len(LOG_CAP_BYTES / 2).unwrap();
        file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(age))
            .unwrap();
    }

    let adopted = forgectl_at_home(
        &root,
        &repo,
        &store,
        &["adopt-merged", "ext", "--commit", &on_trunk],
    );
    let said = out(&adopted);
    assert!(adopted.status.success(), "{said}");
    assert!(!build.exists(), "{said}");
    assert!(!old.exists(), "the oldest log is dropped: {said}");
    assert!(newer.exists(), "{said}");
    assert!(
        adopted_logs.join("ext/wt-ext/logs/new.log").exists(),
        "{said}"
    );
    assert!(said.contains("dropped the 1 oldest"), "{said}");

    let _ = std::fs::remove_dir_all(root);
}

/// A save that fails after the folder is gone loses no log, and the rerun
/// records where they are.
#[test]
fn a_rerun_after_a_failed_save_records_the_kept_logs() {
    let (root, repo, store, on_trunk, _) = setup("logs-rerun");
    let build = registered_build_dir(&root, &repo, &store, &["logs/ci.log"]);
    let args = ["adopt-merged", "ext", "--commit", on_trunk.as_str()];
    // Without an identity the plan commit fails, so the save is refused.
    let identity = root.join("home/.gitconfig");
    let kept_identity = std::fs::read_to_string(&identity).unwrap();
    std::fs::write(&identity, "[user]\n\tuseConfigOnly = true\n").unwrap();
    let failed = forgectl_at_home(&root, &repo, &store, &args);
    assert!(!failed.status.success(), "{}", out(&failed));
    assert!(!build.exists(), "{}", out(&failed));
    let kept = root.join("state/forgectl/proj/logs/adopted/ext");
    assert!(
        kept.join("wt-ext/logs/ci.log").is_file(),
        "{}",
        out(&failed)
    );

    std::fs::write(&identity, kept_identity).unwrap();
    let again = forgectl_at_home(&root, &repo, &store, &args);
    assert!(again.status.success(), "{}", out(&again));
    let shown = out(&forgectl_at_home(
        &root,
        &repo,
        &store,
        &["show-feature", "ext"],
    ));
    assert!(shown.contains(&kept.display().to_string()), "{shown}");

    let _ = std::fs::remove_dir_all(root);
}

/// Adopt `ext` with no folder registered, then register one: the feature is
/// merged, so `build-output release` may free the folder by hand.
fn merged_with_registered_build_dir(
    name: &str,
    files: &[&str],
) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
    let (root, repo, store, on_trunk, _) = setup(name);
    std::fs::create_dir_all(root.join("home")).unwrap();
    std::fs::write(
        root.join("home/.gitconfig"),
        "[user]\n\tname = t\n\temail = t@t\n",
    )
    .unwrap();
    let adopted = forgectl_at_home(
        &root,
        &repo,
        &store,
        &["adopt-merged", "ext", "--commit", &on_trunk],
    );
    assert!(adopted.status.success(), "{}", out(&adopted));
    let build = registered_build_dir(&root, &repo, &store, files);
    (root, repo, store, build)
}

/// `build-logs-kept-on-every-cleanup-path`, criterion 2: a manual release moves
/// the logs like `adopt-merged` does, prints the path and notes it.
#[test]
fn build_output_release_keeps_the_logs_before_it_removes_the_folder() {
    let (root, repo, store, build) = merged_with_registered_build_dir(
        "release-keeps-logs",
        &[
            "logs/ci.log",
            "target/nextest/ci/junit.xml",
            "target/debug/artifact",
        ],
    );
    let released = forgectl_at_home(&root, &repo, &store, &["build-output", "release", "ext"]);
    let said = out(&released);
    assert!(released.status.success(), "{said}");
    assert!(!build.exists(), "the folder is freed: {said}");
    let kept = root.join("state/forgectl/proj/logs/adopted/ext");
    for f in ["logs/ci.log", "target/nextest/ci/junit.xml"] {
        assert_eq!(
            std::fs::read_to_string(kept.join("wt-ext").join(f))
                .unwrap_or_else(|e| panic!("{f}: {e}\n{said}")),
            f
        );
    }
    assert!(!kept.join("wt-ext/target/debug").exists(), "{said}");
    let path = kept.display().to_string();
    assert!(said.contains(&path), "the path is printed: {said}");
    let shown = out(&forgectl_at_home(
        &root,
        &repo,
        &store,
        &["show-feature", "ext"],
    ));
    assert!(shown.contains("adopt-merged] Build logs"), "{shown}");
    assert!(shown.contains(&path), "{shown}");

    let _ = std::fs::remove_dir_all(root);
}

/// A dry run moves nothing and notes nothing.
#[test]
fn a_dry_run_release_moves_no_logs() {
    let (root, repo, store, build) =
        merged_with_registered_build_dir("release-dry-run", &["logs/ci.log"]);
    let said = out(&forgectl_at_home(
        &root,
        &repo,
        &store,
        &["build-output", "release", "ext", "--dry-run"],
    ));
    assert!(build.join("logs/ci.log").is_file(), "{said}");
    assert!(!root.join("state/forgectl/proj/logs").exists(), "{said}");

    let _ = std::fs::remove_dir_all(root);
}

/// Criterion 3: a symlink in the log directory is refused by name, nothing is
/// created through it, the folder and its record stay, and the handoff names
/// no path. Both release paths.
#[test]
fn a_symlink_in_the_log_directory_is_refused_by_name_on_both_release_paths() {
    for (n, via_release) in [true, false].into_iter().enumerate() {
        let (root, repo, store, build) = if via_release {
            merged_with_registered_build_dir(&format!("link-release-{n}"), &["logs/ci.log"])
        } else {
            let (root, repo, store, _, _) = setup(&format!("link-adopt-{n}"));
            let build = registered_build_dir(&root, &repo, &store, &["logs/ci.log"]);
            (root, repo, store, build)
        };
        let outside = root.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let adopted = root.join("state/forgectl/proj/logs/adopted");
        std::fs::create_dir_all(&adopted).unwrap();
        std::os::unix::fs::symlink(&outside, adopted.join("ext")).unwrap();

        let o = if via_release {
            forgectl_at_home(&root, &repo, &store, &["build-output", "release", "ext"])
        } else {
            let on_trunk = git(&repo, &["rev-parse", "HEAD"]);
            forgectl_at_home(
                &root,
                &repo,
                &store,
                &["adopt-merged", "ext", "--commit", &on_trunk],
            )
        };
        let said = out(&o);
        assert!(
            said.contains(&adopted.join("ext").display().to_string()) && said.contains("symlink"),
            "the link is named: {said}"
        );
        assert!(
            build.join("logs/ci.log").is_file(),
            "the folder stays: {said}"
        );
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0, "{said}");
        let shown = out(&forgectl_at_home(
            &root,
            &repo,
            &store,
            &["show-feature", "ext"],
        ));
        assert!(!shown.contains("Build logs of this node"), "{shown}");
        let listed = out(&forgectl_at_home(
            &root,
            &repo,
            &store,
            &["build-output", "list"],
        ));
        assert!(listed.contains("wt-ext"), "the record stays: {listed}");

        let _ = std::fs::remove_dir_all(root);
    }
}

/// A batch build folder under the private home of `root`, not yet registered.
fn batch_build_dir(root: &Path, name: &str) -> PathBuf {
    std::fs::create_dir_all(root.join("home")).unwrap();
    std::fs::write(
        root.join("home/.gitconfig"),
        "[user]\n\tname = t\n\temail = t@t\n",
    )
    .unwrap();
    let build = root.join("home/tmp/monorepo-ci-user").join(name);
    std::fs::create_dir_all(build.join("target/debug")).unwrap();
    std::fs::write(build.join("target/debug/artifact"), "x").unwrap();
    build
}

fn register_batch(
    root: &Path,
    repo: &Path,
    store: &Path,
    build: &Path,
    members: &[&str],
) -> Output {
    let mut args = vec!["build-output", "register", "--batch", "integration-b1"];
    for m in members {
        args.extend(["--feature", m]);
    }
    args.extend([build.to_str().unwrap(), "--owner", "ci-user:test"]);
    forgectl_at_home(root, repo, store, &args)
}

/// `forgectl-build-output-owns-batch-dirs`: `register --batch` with two plan
/// features owns the dir and names both. A batch with an unknown member, with
/// no member, or named like a plan feature is refused and writes nothing.
#[test]
fn register_batch_owns_a_dir_for_two_plan_features_and_refuses_an_unknown_one() {
    let (root, repo, store, _, _) = setup("batch-register");
    let build = batch_build_dir(&root, "integration-b1");

    for (members, why) in [
        (
            vec!["ext", "not-in-plan"],
            "feature not-in-plan is not in the plan",
        ),
        (vec![], "names no member feature"),
    ] {
        let o = register_batch(&root, &repo, &store, &build, &members);
        assert_eq!(o.status.code(), Some(EXIT_REFUSED), "{}", out(&o));
        assert!(out(&o).contains(why), "{}", out(&o));
    }
    let o = forgectl_at_home(
        &root,
        &repo,
        &store,
        &[
            "build-output",
            "register",
            "--batch",
            "ext",
            "--feature",
            "dependent",
            build.to_str().unwrap(),
            "--owner",
            "ci-user:test",
        ],
    );
    assert_eq!(o.status.code(), Some(EXIT_REFUSED), "{}", out(&o));
    assert!(out(&o).contains("is a plan feature id"), "{}", out(&o));
    let listed = out(&forgectl_at_home(
        &root,
        &repo,
        &store,
        &["build-output", "list"],
    ));
    assert!(
        !listed.contains("integration-b1"),
        "a refused register writes nothing: {listed}"
    );

    let o = register_batch(&root, &repo, &store, &build, &["ext", "dependent"]);
    assert!(o.status.success(), "{}", out(&o));
    let listed = out(&forgectl_at_home(
        &root,
        &repo,
        &store,
        &["build-output", "list"],
    ));
    assert!(
        listed.contains("integration-b1\t") && listed.contains("batch of ext,dependent"),
        "the record names the batch and both members: {listed}"
    );

    let _ = std::fs::remove_dir_all(root);
}

/// `adopt-merged` of the first member keeps the batch dir. `adopt-merged` of
/// the last member frees it.
#[test]
fn adopt_merged_frees_a_batch_dir_only_after_its_last_member() {
    let (root, repo, store, on_trunk, _) = setup("batch-adopt");
    let build = batch_build_dir(&root, "integration-b1");
    let o = register_batch(&root, &repo, &store, &build, &["ext", "dependent"]);
    assert!(o.status.success(), "{}", out(&o));

    let first = forgectl_at_home(
        &root,
        &repo,
        &store,
        &["adopt-merged", "ext", "--commit", &on_trunk],
    );
    let said = out(&first);
    assert!(first.status.success(), "{said}");
    assert!(
        build.exists(),
        "a member is still active, so the dir stays: {said}"
    );
    assert!(
        said.contains("kept: feature is not merged or abandoned"),
        "{said}"
    );

    let last = forgectl_at_home(
        &root,
        &repo,
        &store,
        &["adopt-merged", "dependent", "--commit", &on_trunk],
    );
    let said = out(&last);
    assert!(last.status.success(), "{said}");
    assert!(
        !build.exists(),
        "every member is merged, so the dir is freed: {said}"
    );
    let listed = out(&forgectl_at_home(
        &root,
        &repo,
        &store,
        &["build-output", "list"],
    ));
    assert!(
        !listed.contains("integration-b1"),
        "the record is dropped: {listed}"
    );

    let _ = std::fs::remove_dir_all(root);
}

/// `setup`, with two acceptance criteria on `ext` and its branch merged into
/// `main`. Returns the merge commit.
fn setup_with_criteria(name: &str) -> (PathBuf, PathBuf, PathBuf, String) {
    let (root, repo, store, _, _) = setup(name);
    set_two_criteria(&repo, &store);
    let merged = merge_ext(&repo);
    (root, repo, store, merged)
}

fn set_two_criteria(repo: &Path, store: &Path) {
    ok(
        repo,
        store,
        &[
            "set-criteria",
            "ext",
            "--criterion",
            "the build passes",
            "--criterion",
            "three passes on main",
        ],
    );
}

/// Merge a new `ext` branch into `main` and return the merge commit.
fn merge_ext(repo: &Path) -> String {
    git(repo, &["checkout", "-q", "-b", "ext"]);
    git(repo, &["commit", "-q", "--allow-empty", "-m", "ext work"]);
    git(repo, &["checkout", "-q", "main"]);
    git(repo, &["merge", "-q", "--no-ff", "-m", "merge: ext", "ext"]);
    git(repo, &["rev-parse", "HEAD"])
}

fn ok(repo: &Path, store: &Path, args: &[&str]) -> String {
    let o = forgectl(repo, store, None, args);
    assert!(o.status.success(), "{args:?}: {}", out(&o));
    out(&o)
}

fn tick(repo: &Path, store: &Path, item: &str) -> String {
    ok(
        repo,
        store,
        &[
            "complete-checklist-item",
            "ext",
            "legacy-acceptance-criteria",
            item,
            "--evidence",
            "seen",
        ],
    )
}

/// `adopt-merged-respects-open-criteria`, criterion 1: the merge is recorded,
/// the feature is not complete, the open item is named, and nothing that reads
/// "done" treats it as done.
#[test]
fn adopt_merged_with_an_open_criterion_records_the_merge_and_leaves_it_not_complete() {
    let (root, repo, store, merged) = setup_with_criteria("open-criterion");
    tick(&repo, &store, "legacy-1");

    let said = ok(&repo, &store, &["adopt-merged", "ext", "--commit", &merged]);
    assert!(said.contains(&merged), "{said}");
    assert!(said.contains("ext is not complete"), "{said}");
    assert!(
        said.contains("[ ] legacy-acceptance-criteria/legacy-2 \u{2014} three passes on main"),
        "{said}"
    );
    assert!(
        !said.contains("legacy-acceptance-criteria/legacy-1"),
        "{said}"
    );

    // Recorded in the plan file, which stays active at the pending version.
    let yaml = feature_yaml(&store, "ext");
    assert!(
        yaml.contains(&format!("pending_merge: '{merged}'")),
        "{yaml}"
    );
    assert!(
        yaml.starts_with("format_version: '7 upgrade forgectl past 0.23.0:"),
        "{yaml}"
    );
    assert!(!yaml.contains("outcome:"), "{yaml}");
    // No other file takes the newer version.
    assert!(feature_yaml(&store, "dependent").contains("format_version: 6"));

    let shown = ok(&repo, &store, &["show-feature", "ext"]);
    assert!(shown.contains("Status: merged-pending-criteria"), "{shown}");
    assert!(
        shown.contains(&format!(
            "Merge recorded: {merged} (not complete; open: legacy-acceptance-criteria/legacy-2)"
        )),
        "{shown}"
    );

    // `show` lists it as merged with criteria open, not ready and not done,
    // and its dependent still waits on it.
    let plan = ok(&repo, &store, &["show"]);
    assert!(plan.contains("1 merged with criteria open"), "{plan}");
    assert!(plan.contains("MERGED, CRITERIA OPEN (1)"), "{plan}");
    assert!(plan.contains("? ext [merged-pending-criteria]"), "{plan}");
    assert!(plan.contains("waits on: ext"), "{plan}");
    assert!(plan.contains("0 done"), "{plan}");
    let ready = ok(&repo, &store, &["show", "--ready"]);
    assert!(!ready.contains("ext ["), "{ready}");
    let next = ok(&repo, &store, &["next", "-n", "5"]);
    assert!(
        !next.contains("ext [") && !next.contains("dependent ["),
        "{next}"
    );
    let done = ok(&repo, &store, &["show", "--completed"]);
    assert!(!done.contains("ext ["), "{done}");

    let ready_to_merge = out(&forgectl(
        &repo,
        &store,
        None,
        &["check-merge-ready", "ext"],
    ));
    assert!(
        ready_to_merge.contains("merged-pending-criteria"),
        "{ready_to_merge}"
    );

    // A sync that finds the branch gone and the `merge: ext` marker on trunk
    // must not complete it.
    git(&repo, &["branch", "-q", "-D", "ext"]);
    ok(&repo, &store, &["sync-branch", "ext"]);
    let shown = ok(&repo, &store, &["show-feature", "ext"]);
    assert!(shown.contains("Status: merged-pending-criteria"), "{shown}");

    // The record is not in the cache: losing it loses nothing.
    let sidecar = {
        let mut p = store.as_os_str().to_os_string();
        p.push(".git/forgectl/derived.json");
        PathBuf::from(p)
    };
    std::fs::remove_file(&sidecar).unwrap();
    let shown = ok(&repo, &store, &["show-feature", "ext"]);
    assert!(
        shown.contains("Status: merged-pending-criteria") && shown.contains(&merged),
        "{shown}"
    );

    // A repeat changes nothing; another commit needs --replace.
    let again = ok(&repo, &store, &["adopt-merged", "ext", "--commit", &merged]);
    assert!(again.contains("Nothing changed"), "{again}");
    assert!(again.contains("legacy-2"), "{again}");
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "later"]);
    let later = git(&repo, &["rev-parse", "HEAD"]);
    let refused = forgectl(
        &repo,
        &store,
        None,
        &["adopt-merged", "ext", "--commit", &later],
    );
    assert_eq!(
        refused.status.code(),
        Some(EXIT_REFUSED),
        "{}",
        out(&refused)
    );
    assert!(
        out(&refused).contains("merge-already-recorded"),
        "{}",
        out(&refused)
    );
    let replaced = ok(
        &repo,
        &store,
        &[
            "adopt-merged",
            "ext",
            "--commit",
            &later,
            "--replace",
            &merged,
        ],
    );
    assert!(replaced.contains("ext is not complete"), "{replaced}");
    let yaml = feature_yaml(&store, "ext");
    assert!(
        yaml.contains(&format!("pending_merge: '{later}'")),
        "{yaml}"
    );

    let _ = std::fs::remove_dir_all(root);
}

/// Criterion 2: ticking the last open criterion completes the feature at the
/// recorded commit, archives it and unblocks its dependent. An earlier tick
/// does not.
#[test]
fn adopt_merged_completes_the_feature_when_the_last_criterion_is_ticked() {
    let (root, repo, store, merged) = setup_with_criteria("last-tick");
    let said = ok(&repo, &store, &["adopt-merged", "ext", "--commit", &merged]);
    assert!(
        said.contains("legacy-1") && said.contains("legacy-2"),
        "{said}"
    );

    let first = tick(&repo, &store, "legacy-1");
    assert!(first.contains("ext is not complete"), "{first}");
    assert!(first.contains("legacy-2"), "{first}");
    let shown = ok(&repo, &store, &["show-feature", "ext"]);
    assert!(shown.contains("Status: merged-pending-criteria"), "{shown}");

    let last = tick(&repo, &store, "legacy-2");
    assert!(
        last.contains(&format!(
            "Every checklist item is complete: ext is merged at {merged}."
        )),
        "{last}"
    );
    assert_eq!(feature_yaml(&store, "ext"), "", "the active file is gone");
    let archived = git(&store, &["ls-files", "archive"]);
    assert!(archived.contains("ext.yaml"), "{archived}");
    let text = std::fs::read_to_string(store.join(archived.lines().next().unwrap())).unwrap();
    assert!(text.contains("outcome: 'merged'"), "{text}");
    assert!(!text.contains("pending_merge"), "{text}");
    assert!(text.contains("format_version: 6"), "{text}");

    let shown = ok(&repo, &store, &["show-feature", "ext"]);
    assert!(shown.contains("Status: merged\n"), "{shown}");
    let ready = ok(&repo, &store, &["show", "--ready"]);
    assert!(ready.contains("dependent ["), "{ready}");
    // The recorded commit is now the merge commit.
    let again = ok(&repo, &store, &["adopt-merged", "ext", "--commit", &merged]);
    assert!(again.contains("already adopted"), "{again}");

    let _ = std::fs::remove_dir_all(root);
}

/// The build folder of a feature with an open criterion is kept: it is not
/// complete. The last tick releases it and keeps its logs, as adoption of a
/// complete feature does.
#[test]
fn adopt_merged_keeps_the_build_folder_until_the_last_criterion_is_ticked() {
    let (root, repo, store, on_trunk, _) = setup("pending-build");
    ok(
        &repo,
        &store,
        &["set-criteria", "ext", "--criterion", "three passes on main"],
    );
    let build = registered_build_dir(&root, &repo, &store, &["logs/ci.log"]);

    let said = out(&forgectl_at_home(
        &root,
        &repo,
        &store,
        &["adopt-merged", "ext", "--commit", &on_trunk],
    ));
    assert!(said.contains("ext is not complete"), "{said}");
    assert!(build.join("logs/ci.log").exists(), "{said}");

    let ticked = forgectl_at_home(
        &root,
        &repo,
        &store,
        &[
            "complete-checklist-item",
            "ext",
            "legacy-acceptance-criteria",
            "legacy-1",
        ],
    );
    let said = out(&ticked);
    assert!(ticked.status.success(), "{said}");
    assert!(!build.exists(), "the build folder is gone: {said}");
    let kept = root.join("state/forgectl/proj/logs/adopted/ext");
    assert!(kept.join("wt-ext/logs/ci.log").exists(), "{said}");
    assert!(
        git(&store, &["grep", "-c", "adopt-merged] Build logs", "HEAD"]).contains("ext.yaml"),
        "the plan records the note: {said}"
    );

    let _ = std::fs::remove_dir_all(root);
}

/// `ext` is still held open after a reload, and its dependent still waits.
fn assert_still_pending(repo: &Path, store: &Path) {
    let shown = ok(repo, store, &["show-feature", "ext"]);
    assert!(shown.contains("Status: merged-pending-criteria"), "{shown}");
    assert!(
        shown.contains("legacy-acceptance-criteria/legacy-1"),
        "{shown}"
    );
    let plan = ok(repo, store, &["show"]);
    assert!(plan.contains("waits on: ext"), "{plan}");
}

/// A group of the feature's own never hides unticked criteria. A group added
/// before the criteria leaves them with no group of their own, here with all of
/// its items done. An empty group added after adoption changes nothing either.
#[test]
fn adopt_merged_keeps_criteria_open_beside_a_group_of_the_features_own() {
    for before in [true, false] {
        let name = if before {
            "group-before"
        } else {
            "group-after"
        };
        let (root, repo, store, _, _) = setup(name);
        let add = ["add-checklist-group", "ext", "extra", "--title", "Extra"];
        if before {
            ok(&repo, &store, &add);
            ok(
                &repo,
                &store,
                &["add-checklist-item", "ext", "extra", "one", "done"],
            );
            ok(
                &repo,
                &store,
                &["complete-checklist-item", "ext", "extra", "one"],
            );
        }
        set_two_criteria(&repo, &store);
        let merged = merge_ext(&repo);
        let said = ok(&repo, &store, &["adopt-merged", "ext", "--commit", &merged]);
        assert!(said.contains("ext is not complete"), "{said}");
        if !before {
            ok(&repo, &store, &add);
        }
        // A write after the reload, so a false completion would be archived.
        ok(
            &repo,
            &store,
            &["add-checklist-group", "ext", "more", "--title", "More"],
        );
        assert_still_pending(&repo, &store);
        tick(&repo, &store, "legacy-1");
        let last = tick(&repo, &store, "legacy-2");
        assert!(last.contains("ext is merged at"), "{last}");
        let _ = std::fs::remove_dir_all(root);
    }
}

/// Removing every criterion is not a way to complete the feature.
#[test]
fn adopt_merged_pending_refuses_set_criteria_with_no_criterion() {
    let (root, repo, store, merged) = setup_with_criteria("empty-criteria");
    ok(&repo, &store, &["adopt-merged", "ext", "--commit", &merged]);
    let refused = forgectl(&repo, &store, None, &["set-criteria", "ext"]);
    assert!(!refused.status.success(), "{}", out(&refused));
    assert!(
        out(&refused).contains("with nothing ticked"),
        "{}",
        out(&refused)
    );
    assert_still_pending(&repo, &store);
    let _ = std::fs::remove_dir_all(root);
}

/// An empty `legacy-acceptance-criteria` group added by hand hides nothing:
/// criteria are counted from items. Each gets an item that can be ticked.
#[test]
fn adopt_merged_keeps_criteria_open_under_an_empty_legacy_group() {
    let (root, repo, store, _, _) = setup("empty-legacy");
    let group = |id: &str| {
        ok(
            &repo,
            &store,
            &["add-checklist-group", "ext", id, "--title", "T"],
        );
    };
    // A group of the feature's own first, so the criteria get no group.
    group("extra");
    set_two_criteria(&repo, &store);
    group("legacy-acceptance-criteria");
    let merged = merge_ext(&repo);

    let said = ok(&repo, &store, &["adopt-merged", "ext", "--commit", &merged]);
    assert!(said.contains("ext is not complete"), "{said}");
    assert!(
        said.contains("legacy-1") && said.contains("legacy-2"),
        "{said}"
    );
    let shown = ok(&repo, &store, &["show-feature", "ext"]);
    assert!(shown.contains("0/2 complete"), "{shown}");
    tick(&repo, &store, "legacy-1");
    assert_still_pending_on(&repo, &store, "legacy-2");
    let last = tick(&repo, &store, "legacy-2");
    assert!(last.contains("ext is merged at"), "{last}");
    let _ = std::fs::remove_dir_all(root);
}

fn assert_still_pending_on(repo: &Path, store: &Path, item: &str) {
    let shown = ok(repo, store, &["show-feature", "ext"]);
    assert!(shown.contains("Status: merged-pending-criteria"), "{shown}");
    assert!(
        shown.contains(&format!("open: legacy-acceptance-criteria/{item})")),
        "{shown}"
    );
}

/// `adopt-merged` with the sidecar write after its plan commit failing.
fn adopt_with_a_failed_sidecar_write(repo: &Path, store: &Path, args: &[&str]) {
    let mut cmd = crate::support::forgectl();
    let failed = cmd
        .current_dir(repo)
        .arg("--db")
        .arg(store)
        .args(["adopt-merged", "ext"])
        .args(args)
        .env("FORGECTL_TEST_FAIL_SIDECAR_AFTER_COMMIT", "1")
        .env_remove("FORGECTL_AGENT")
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .unwrap();
    assert!(!failed.status.success(), "{}", out(&failed));
    assert!(out(&failed).contains("injected fault"), "{}", out(&failed));
}

/// A waiting feature's CI exit code and replaced commit live only in the local
/// cache. A cache write that fails after the plan commit is repaired by the
/// next command.
#[test]
fn a_failed_sidecar_write_keeps_a_waiting_features_ci_exit_and_replaced_commit() {
    let (root, repo, store, merged) = setup_with_criteria("pending-sidecar");

    adopt_with_a_failed_sidecar_write(&repo, &store, &["--commit", &merged, "--ci-exit", "3"]);
    let shown = ok(&repo, &store, &["show-feature", "ext"]);
    assert!(shown.contains("Status: merged-pending-criteria"), "{shown}");
    assert!(
        shown.contains(&format!("external CI exit 3 (advisory) at {merged}")),
        "{shown}"
    );

    let later = trunk_commit(&repo, "later");
    adopt_with_a_failed_sidecar_write(&repo, &store, &["--commit", &later, "--replace", &merged]);
    let shown = ok(&repo, &store, &["show-feature", "ext"]);
    assert!(
        shown.contains(&format!("Superseded merge commits: {merged}")),
        "{shown}"
    );
    assert!(
        !forge_core::plan::sidecar::derived_path(&store)
            .with_file_name("repair.json")
            .exists(),
        "the repair record is spent"
    );
    let _ = std::fs::remove_dir_all(root);
}

/// A stale queue entry that `queue-reconcile` drops stays dropped.
#[test]
fn queue_reconcile_saves_the_removal_of_a_waiting_features_entry() {
    let (root, repo, store, merged) = setup_with_criteria("stale-entry");
    ok(&repo, &store, &["adopt-merged", "ext", "--commit", &merged]);
    ok(&repo, &store, &["queue-add", "ext"]);
    let local = forge_core::plan::sidecar::local_path(&store);
    let read = || -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(&local).unwrap()).unwrap()
    };
    let mut state = read();
    state["merge_queue"][0]["speculative_commit"] = serde_json::json!(merged);
    std::fs::write(&local, serde_json::to_string(&state).unwrap()).unwrap();

    let said = ok(&repo, &store, &["queue-reconcile"]);
    assert!(said.contains("Removed 1 stale queue entry"), "{said}");
    assert_eq!(read()["merge_queue"], serde_json::json!([]), "{said}");
    let shown = ok(&repo, &store, &["show-feature", "ext"]);
    assert!(shown.contains("Status: merged-pending-criteria"), "{shown}");
    let again = ok(&repo, &store, &["queue-reconcile"]);
    assert!(again.contains("No queued features to reconcile"), "{again}");
    let _ = std::fs::remove_dir_all(root);
}

/// A waiting feature dropped as wontfix comes back waiting, and `reopen` says
/// so.
#[test]
fn reopen_returns_a_dropped_waiting_feature_to_waiting_and_says_so() {
    let (root, repo, store, merged) = setup_with_criteria("reopen-waiting");
    ok(&repo, &store, &["adopt-merged", "ext", "--commit", &merged]);
    ok(
        &repo,
        &store,
        &["force-close", "ext", "--wontfix", "--reason", "test"],
    );
    assert_eq!(feature_yaml(&store, "ext"), "", "it is archived");

    let said = ok(&repo, &store, &["reopen", "ext"]);
    assert!(
        said.contains("ext is back in the active set as merged-pending-criteria"),
        "{said}"
    );
    assert!(!said.contains("as proposed"), "{said}");
    assert!(said.contains("legacy-1"), "{said}");
    assert_still_pending(&repo, &store);
    tick(&repo, &store, "legacy-1");
    let last = tick(&repo, &store, "legacy-2");
    assert!(last.contains("ext is merged at"), "{last}");
    let _ = std::fs::remove_dir_all(root);
}

/// A dropped waiting feature whose items were all ticked meanwhile comes back
/// complete: `reopen` says so, and its file is archived as merged.
#[test]
fn reopen_completes_a_dropped_waiting_feature_with_nothing_left_open() {
    let (root, repo, store, merged) = setup_with_criteria("reopen-ticked");
    ok(&repo, &store, &["adopt-merged", "ext", "--commit", &merged]);
    ok(
        &repo,
        &store,
        &["force-close", "ext", "--wontfix", "--reason", "test"],
    );
    tick(&repo, &store, "legacy-1");
    tick(&repo, &store, "legacy-2");

    let said = ok(&repo, &store, &["reopen", "ext"]);
    assert!(
        said.contains(&format!(
            "Every checklist item is complete: ext is merged at {merged}."
        )),
        "{said}"
    );
    let shown = ok(&repo, &store, &["show-feature", "ext"]);
    assert!(shown.contains("Status: merged\n"), "{shown}");
    let archived = git(&store, &["ls-files", "archive"]);
    let text = std::fs::read_to_string(store.join(archived.lines().next().unwrap())).unwrap();
    assert!(text.contains("outcome: 'merged'"), "{text}");
    assert!(!text.contains("pending_merge"), "{text}");
    let ready = ok(&repo, &store, &["show", "--ready"]);
    assert!(ready.contains("dependent ["), "{ready}");
    let _ = std::fs::remove_dir_all(root);
}

/// A feature completed by a tick long after its merge is dated by the tick,
/// not by the merge commit.
#[test]
fn a_late_completion_records_its_own_date() {
    let (root, repo, store, _, _) = setup("late-date");
    set_two_criteria(&repo, &store);
    let o = Command::new("git")
        .current_dir(&repo)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(["commit", "-q", "--allow-empty", "-m", "merge: ext"])
        .env("GIT_COMMITTER_DATE", "2020-03-04T05:06:07Z")
        .output()
        .unwrap();
    assert!(o.status.success(), "{o:?}");
    let merged = git(&repo, &["rev-parse", "HEAD"]);
    // The branch is not there: the commit is adopted on its own.
    ok(&repo, &store, &["adopt-merged", "ext", "--commit", &merged]);

    let now = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    };
    let before = now();
    tick(&repo, &store, "legacy-1");
    tick(&repo, &store, "legacy-2");
    let archived = git(&store, &["ls-files", "archive"]);
    assert!(!archived.contains("archive/2020/"), "{archived}");
    let text = std::fs::read_to_string(store.join(archived.lines().next().unwrap())).unwrap();
    let at: u64 = text
        .lines()
        .find_map(|line| line.strip_prefix("completed_at: "))
        .expect(&text)
        .parse()
        .unwrap();
    assert!((before..=now()).contains(&at), "{at} {text}");
    assert!(!text.contains("completion_guessed: true"), "{text}");
    let _ = std::fs::remove_dir_all(root);
}
