//! `forgectl force-close` (`forgectl-force-close-unattested`), driven through
//! the real binary against a real git repository and a real in-process flowd:
//! the trunk check is a git question, and who may close without a gated merge
//! is flowd's policy, as for `merge-feature`.
//!
//! One test per acceptance criterion, in the order the feature lists them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::support;
use support::lib_helpers::{start_scratch_flowd_granting, xdg_config_home_for};

const EXIT_USAGE: i32 = 2;
const EXIT_CAPABILITY: i32 = 3;
const EXIT_REFUSED: i32 = 6;

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "forgectl-force-close-{}-{}",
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

/// One scratch repository and its plan store, with the flowd every command
/// here is pointed at.
struct Fixture {
    root: PathBuf,
    repo: PathBuf,
    store: PathBuf,
    xdg: PathBuf,
    log_root: PathBuf,
}

impl Fixture {
    /// `main` holds `on_trunk`; the branch `side` holds one more commit.
    /// `base-x` (branch `feature/base-x`) and `dep-y`, which depends on it.
    /// flowd grants `grants`.
    fn new(name: &str, grants: &[&str]) -> Fixture {
        let root = scratch(name);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("README.md"), "start\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "base"]);
        let (socket, log_root) = start_scratch_flowd_granting(grants, None);
        let xdg = xdg_config_home_for(&socket);
        let fx = Fixture {
            store: root.join("proj.plan"),
            root,
            repo,
            xdg,
            log_root,
        };
        fx.ok(&["add-feature", "base-x", "the base work", "feature/base-x"]);
        fx.ok(&[
            "add-feature",
            "dep-y",
            "the dependent work",
            "feature/dep-y",
        ]);
        fx.ok(&["add-dependency", "dep-y", "--depends-on", "base-x"]);
        fx
    }

    fn run_as(&self, agent: Option<&str>, args: &[&str]) -> Output {
        let mut cmd = support::forgectl();
        cmd.current_dir(&self.repo)
            .arg("--db")
            .arg(&self.store)
            .args(args)
            .env_remove("FORGECTL_AGENT")
            .env("XDG_CONFIG_HOME", &self.xdg);
        if let Some(agent) = agent {
            cmd.env("FORGECTL_AGENT", agent);
        }
        cmd.output().unwrap()
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_as(Some("owner"), args)
    }

    fn ok(&self, args: &[&str]) -> String {
        let o = self.run(args);
        assert!(o.status.success(), "{args:?}: {}", text(&o));
        text(&o)
    }

    /// Commit on `branch`, cut from `main`, and return its sha. `main` is
    /// checked out again afterwards.
    fn commit_on(&self, branch: &str, file: &str) -> String {
        git(&self.repo, &["checkout", "-q", "-B", branch, "main"]);
        std::fs::write(self.repo.join(file), "work\n").unwrap();
        git(&self.repo, &["add", "-A"]);
        git(&self.repo, &["commit", "-q", "-m", file]);
        let sha = git(&self.repo, &["rev-parse", "HEAD"]);
        git(&self.repo, &["checkout", "-q", "main"]);
        sha
    }

    /// Merge `branch` into `main` and return the merge commit.
    fn land(&self, branch: &str) -> String {
        git(
            &self.repo,
            &["merge", "-q", "--no-ff", "-m", "land", branch],
        );
        git(&self.repo, &["rev-parse", "HEAD"])
    }

    fn export(&self) -> serde_json::Value {
        let o = self.run(&["export"]);
        assert!(o.status.success(), "export: {}", text(&o));
        serde_json::from_slice(&o.stdout).unwrap()
    }

    fn feature(&self, id: &str) -> serde_json::Value {
        self.export()["db"]["features"][id].clone()
    }

    /// The ids `next` offers, up to ten.
    fn offered(&self) -> Vec<String> {
        let o = self.run_as(Some("reader"), &["next", "-n", "10", "--json"]);
        assert!(o.status.success(), "next: {}", text(&o));
        let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
        v["picks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["id"].as_str().unwrap().to_string())
            .collect()
    }

    /// Every file under the plan store, so a refusal can be shown to have
    /// written nothing.
    fn snapshot(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut out = BTreeMap::new();
        walk(&self.store, &self.store, &mut out);
        out
    }

    fn audit(&self) -> String {
        std::fs::read_to_string(self.log_root.join("gate-audit.jsonl")).unwrap_or_default()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            walk(root, &path, out);
        } else if let Ok(bytes) = std::fs::read(&path) {
            out.insert(path.strip_prefix(root).unwrap().to_path_buf(), bytes);
        }
    }
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

/// Criterion 1: a `--merged` close with a commit on trunk reads Merged, says
/// UNATTESTED with the caller and the reason, exports `force-merged`, and
/// releases the claim.
#[test]
fn force_close_merged_on_trunk_reads_merged_unattested_and_releases_the_claim() {
    let fx = Fixture::new("merged", &["force-close"]);
    fx.commit_on("feature/base-x", "x.rs");
    let landed = fx.land("feature/base-x");
    let claimed = fx.run_as(Some("worker"), &["claim", "base-x"]);
    assert!(claimed.status.success(), "{}", text(&claimed));

    let o = fx.run(&[
        "force-close",
        "base-x",
        "--merged",
        "--commit",
        &landed,
        "--reason",
        "plan cleanup",
    ]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o));

    let shown = fx.ok(&["show-feature", "base-x"]);
    assert!(shown.contains("Status: merged\n"), "{shown}");
    let line = shown
        .lines()
        .find(|l| l.contains("UNATTESTED: force-closed (force-merged)"))
        .unwrap_or_else(|| panic!("no UNATTESTED line: {shown}"));
    assert!(line.contains("by owner"), "{line}");
    assert!(line.ends_with(": plan cleanup"), "{line}");
    assert!(!shown.contains("Claim: claimed"), "{shown}");

    let f = fx.feature("base-x");
    assert_eq!(f["completion_outcome"], "force-merged", "{f}");
    assert!(f["claimed_by"].is_null(), "{f}");
}

/// Criterion 2: a commit off trunk, or one on trunk that does not contain the
/// local branch tip, exits 6 and changes nothing.
#[test]
fn force_close_merged_refuses_a_commit_off_trunk_or_missing_the_branch_tip() {
    let fx = Fixture::new("not-landed", &["force-close"]);
    let off = fx.commit_on("side", "side.rs");
    fx.commit_on("feature/base-x", "x.rs");
    std::fs::write(fx.repo.join("other.rs"), "other\n").unwrap();
    git(&fx.repo, &["add", "-A"]);
    git(&fx.repo, &["commit", "-q", "-m", "unrelated"]);
    let on_trunk = git(&fx.repo, &["rev-parse", "HEAD"]);
    let before = fx.snapshot();

    for (commit, reason) in [(&off, "not-on-trunk"), (&on_trunk, "branch-not-contained")] {
        let o = fx.run(&[
            "force-close",
            "base-x",
            "--merged",
            "--commit",
            commit,
            "--reason",
            "plan cleanup",
        ]);
        assert_eq!(o.status.code(), Some(EXIT_REFUSED), "{}", text(&o));
        assert!(text(&o).contains(reason), "{}", text(&o));
        assert_eq!(fx.snapshot(), before, "a refusal writes nothing");
    }
    // Without --commit the branch tip itself is the commit, and it is not on
    // trunk either.
    let o = fx.run(&["force-close", "base-x", "--merged", "--reason", "r"]);
    assert_eq!(o.status.code(), Some(EXIT_REFUSED), "{}", text(&o));
    assert_eq!(fx.snapshot(), before);
    assert!(
        fx.audit().is_empty(),
        "nothing reached flowd: {}",
        fx.audit()
    );
}

/// Criterion 3: argument parsing refuses a missing, empty or blank reason,
/// both kinds, and neither kind. The plan is unchanged.
#[test]
fn force_close_without_a_reason_or_exactly_one_kind_is_refused_by_parsing() {
    let fx = Fixture::new("parsing", &["force-close"]);
    let before = fx.snapshot();
    for args in [
        vec!["force-close", "base-x", "--wontfix"],
        vec!["force-close", "base-x", "--wontfix", "--reason", ""],
        vec!["force-close", "base-x", "--wontfix", "--reason", "   "],
        vec![
            "force-close",
            "base-x",
            "--merged",
            "--wontfix",
            "--reason",
            "r",
        ],
        vec!["force-close", "base-x", "--reason", "r"],
    ] {
        let o = fx.run(&args);
        assert_eq!(o.status.code(), Some(EXIT_USAGE), "{args:?}: {}", text(&o));
        assert_eq!(fx.snapshot(), before, "{args:?} wrote to the plan");
    }
}

/// Criterion 4: a `--merged` close with an open criterion reads Merged, not
/// `merged-pending-criteria`; the criterion stays open; no CI field changes.
#[test]
fn force_close_merged_leaves_open_criteria_open_and_ci_fields_untouched() {
    let fx = Fixture::new("open-criteria", &["force-close"]);
    fx.ok(&["set-criteria", "base-x", "--criterion", "it works"]);
    fx.commit_on("feature/base-x", "x.rs");
    fx.ok(&["sync-branch", "base-x"]);
    fx.ok(&["set-ci", "base-x", "--green", "false", "--executed", "3"]);
    fx.land("feature/base-x");
    let ci = |f: &serde_json::Value| -> BTreeMap<String, serde_json::Value> {
        f.as_object()
            .unwrap()
            .iter()
            .filter(|(k, _)| k.starts_with("ci_"))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    };
    let before = ci(&fx.feature("base-x"));

    let o = fx.run(&[
        "force-close",
        "base-x",
        "--merged",
        "--reason",
        "plan cleanup",
    ]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o));

    let shown = fx.ok(&["show-feature", "base-x"]);
    assert!(shown.contains("Status: merged\n"), "{shown}");
    assert!(!shown.contains("merged-pending-criteria"), "{shown}");
    assert!(
        shown.contains("[ ] legacy-1"),
        "the criterion stays open: {shown}"
    );
    assert_eq!(ci(&fx.feature("base-x")), before, "no CI field changes");
}

/// Criterion 5: a dependent becomes selectable after either kind of close.
#[test]
fn force_close_of_either_kind_unblocks_the_dependent() {
    for kind in ["--wontfix", "--merged"] {
        let fx = Fixture::new(&format!("dependents{kind}"), &["force-close"]);
        assert!(!fx.offered().contains(&"dep-y".to_string()), "{kind}");
        if kind == "--merged" {
            fx.commit_on("feature/base-x", "x.rs");
            fx.land("feature/base-x");
        }
        let o = fx.run(&["force-close", "base-x", kind, "--reason", "r"]);
        assert_eq!(o.status.code(), Some(0), "{kind}: {}", text(&o));
        let expected = if kind == "--merged" {
            "force-merged"
        } else {
            "force-wontfix"
        };
        assert_eq!(fx.feature("base-x")["completion_outcome"], expected);
        assert!(
            fx.offered().contains(&"dep-y".to_string()),
            "{kind}: {:?}",
            fx.offered()
        );
    }
}

/// Criterion 6: `reopen` after a force-wontfix succeeds, keeps the fact in the
/// history `show-feature` prints, and blocks the dependent again.
#[test]
fn reopen_after_force_wontfix_keeps_the_history_and_blocks_the_dependent_again() {
    let fx = Fixture::new("reopen", &["force-close"]);
    fx.ok(&[
        "force-close",
        "base-x",
        "--wontfix",
        "--reason",
        "dropped by mistake",
    ]);
    assert!(fx.offered().contains(&"dep-y".to_string()));

    fx.ok(&["reopen", "base-x"]);
    let shown = fx.ok(&["show-feature", "base-x"]);
    assert!(
        shown.contains("Force-close history: force-wontfix by owner at "),
        "{shown}"
    );
    assert!(shown.contains("dropped by mistake"), "{shown}");
    assert!(
        !shown.contains("UNATTESTED:"),
        "it no longer stands: {shown}"
    );
    assert!(!fx.offered().contains(&"dep-y".to_string()));
}

/// Criterion 7: `archive-status` counts a `merge-feature` landing and a
/// force-close apart; `--month` and `show --completed` mark the force-closed
/// row UNATTESTED.
#[test]
fn archive_status_counts_a_gated_merge_and_a_force_close_apart() {
    let fx = Fixture::new("archive", &["force-close", "merge-feature"]);
    // A gated landing of dep-y's sibling `gated`.
    fx.ok(&["add-feature", "gated", "the gated work", "feature/gated"]);
    fx.ok(&["set-criteria", "gated", "--criterion", "it works"]);
    fx.commit_on("feature/gated", "gated.rs");
    fx.ok(&["sync-branch", "gated"]);
    fx.ok(&["set-ci", "gated", "--green", "true", "--executed", "1"]);
    fx.ok(&[
        "complete-checklist-item",
        "gated",
        "legacy-acceptance-criteria",
        "legacy-1",
        "--evidence",
        "seen",
    ]);
    fx.ok(&["merge-feature", "gated", "--no-push"]);
    // A force-closed one.
    fx.commit_on("feature/base-x", "x.rs");
    fx.land("feature/base-x");
    fx.ok(&[
        "force-close",
        "base-x",
        "--merged",
        "--reason",
        "plan cleanup",
    ]);

    let status = fx.ok(&["archive-status"]);
    let line = |label: &str| {
        status
            .lines()
            .find(|l| l.trim_start().starts_with(label))
            .unwrap_or_else(|| panic!("no {label} line: {status}"))
            .split_whitespace()
            .nth(1)
            .unwrap()
            .to_string()
    };
    assert_eq!(line("merged "), "1", "{status}");
    assert_eq!(line("force-closed "), "1", "{status}");

    let month = fx.feature("base-x")["completed_at"].as_u64().unwrap();
    let month =
        forge_core::plan::schema::month_label(forge_core::plan::schema::utc_year_month(month));
    let listed = fx.ok(&["archive-status", "--month", &month]);
    let row = |text: &str, id: &str| {
        text.lines()
            .find(|l| l.contains(id))
            .unwrap_or_else(|| panic!("no {id} row: {text}"))
            .to_string()
    };
    assert!(row(&listed, "base-x").contains("UNATTESTED"), "{listed}");
    assert!(!row(&listed, "gated").contains("UNATTESTED"), "{listed}");

    let completed = fx.ok(&["show", "--completed"]);
    assert!(
        row(&completed, "base-x").contains("UNATTESTED"),
        "{completed}"
    );
    assert!(
        !row(&completed, "gated").contains("UNATTESTED"),
        "{completed}"
    );
}

/// Criterion 8: flowd's policy decides. Denied, exit 3 and nothing changes;
/// allowed, one audit line names the id, the kind, the caller and the reason.
#[test]
fn flowd_policy_decides_force_close_and_audits_the_kind_caller_and_reason() {
    let denied = Fixture::new("policy-denied", &["merge-feature"]);
    let before = denied.snapshot();
    let o = denied.run(&[
        "force-close",
        "base-x",
        "--wontfix",
        "--reason",
        "plan cleanup",
    ]);
    assert_eq!(o.status.code(), Some(EXIT_CAPABILITY), "{}", text(&o));
    assert_eq!(denied.snapshot(), before, "a denial writes nothing");

    let allowed = Fixture::new("policy-allowed", &["force-close"]);
    allowed.ok(&[
        "force-close",
        "base-x",
        "--wontfix",
        "--reason",
        "plan cleanup",
    ]);
    let audit = allowed.audit();
    let lines: Vec<&str> = audit.lines().collect();
    assert_eq!(lines.len(), 1, "{audit}");
    let line: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(line["command"], "force-close", "{line}");
    assert_eq!(line["feature_id"], "base-x", "{line}");
    assert_eq!(line["outcome"], "done", "{line}");
    let detail = line["detail"].as_str().unwrap();
    for part in ["kind=force-wontfix", "caller=owner", "reason=plan cleanup"] {
        assert!(detail.contains(part), "{part} missing from {detail}");
    }

    use support::lib_helpers::{gate_commands, is_gate_command, Commands};
    assert!(is_gate_command(&Commands::ForceClose {
        id: "a".into(),
        merged: false,
        wontfix: true,
        commit: None,
        reason: "r".into(),
    }));
    assert!(gate_commands().contains(&"force-close".to_string()));
}

/// Criterion 9: `set-status x wontfix` is refused and names `force-close`.
#[test]
fn set_status_wontfix_is_refused_and_names_force_close() {
    let fx = Fixture::new("set-status", &["force-close"]);
    let before = fx.snapshot();
    let o = fx.run(&["set-status", "base-x", "wontfix"]);
    assert_eq!(o.status.code(), Some(EXIT_REFUSED), "{}", text(&o));
    assert!(
        text(&o).contains("force-close base-x --wontfix --reason"),
        "{}",
        text(&o)
    );
    assert_eq!(fx.snapshot(), before);
}

/// Criterion 10: `adopt-merged` still records the merge with its old exit
/// code and stdout, and says on stderr that it is deprecated.
#[test]
fn adopt_merged_still_records_and_prints_the_deprecation_line_on_stderr() {
    let fx = Fixture::new("adopt-deprecated", &["force-close"]);
    let landed = git(&fx.repo, &["rev-parse", "HEAD"]);
    let o = fx.run(&["adopt-merged", "base-x", "--commit", &landed]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o));
    let stdout = String::from_utf8_lossy(&o.stdout);
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert!(
        stdout.contains(&format!("Adopted base-x as merged at {landed} (on main).")),
        "{stdout}"
    );
    assert!(
        !stdout.contains("deprecated"),
        "stdout is unchanged: {stdout}"
    );
    let line = stderr
        .lines()
        .find(|l| l.contains("adopt-merged is deprecated"))
        .unwrap_or_else(|| panic!("no deprecation line: {stderr}"));
    assert!(
        line.contains("merge-feature") && line.contains("force-close"),
        "{line}"
    );
    assert_eq!(fx.feature("base-x")["status"], "Merged");
}
