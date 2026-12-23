//! `forgectl-adopt-merged-removed`: `adopt-merged` is gone (owner decision,
//! 12 December 2026), one release after ctl 0.24.0 printed its deprecation
//! line.
//!
//! What is proved here:
//!
//! - the hidden stub exits 6, prints the removed-command line naming
//!   `merge-feature` and `force-close`, and leaves the plan store byte for byte
//!   as it was;
//! - `forgectl --help` lists no `adopt-merged`;
//! - the module and the three test files are gone, and no Rust source under
//!   `ctl/` calls the old core function;
//! - old records still load: a store written by ctl 0.23.0 whose feature
//!   carries `adopted_ci_evidence` and `superseded_merge_commits` reads Merged
//!   and prints its adopted CI line, and a store written by ctl 0.24.0 (the
//!   first release that writes `pending_merge`) whose feature waits on one open
//!   item reads `MergedPendingCriteria` and reads Merged once that item is
//!   ticked;
//! - `CHANGELOG.md` lists the removal after a released deprecation entry.
//!
//! The two fixture stores under `tests/fixtures/ctl-<version>/` were written
//! by forgectl binaries built from the tags `v0.23.0` and `v0.24.0` in scratch
//! worktrees, by `import` of a one-feature export: `plan/` is the plan
//! checkout's files (`.gitattributes` kept as `dot-gitattributes`, so it does
//! not apply inside the monorepo) and `sidecar/` is the bare repo's
//! `forgectl/` directory. [`Fixture::load`] rebuilds the store around those
//! bytes and the code repo whose two commits the records name.
//!
//! Run with `cargo test -p forgectl --test binary removed_adopt_merged::`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::support;

/// The line the stub prints on stderr.
const REMOVED: &str = "adopt-merged was removed: land with merge-feature, or close plan debris \
     with force-close (owner only)";

/// The exit code of a refusal (`forge_core::exit::EXIT_REFUSED`).
const EXIT_REFUSED: i32 = 6;

/// The two commits of the fixture code repo, as [`code_repo`] makes them.
/// The 0.23.0 record was merged at `C1`, then corrected to `C2`.
const C1: &str = "1bfd820120aa3973b0f8a6a0895c114b95e333a7";
const C2: &str = "8eb8dbe52e4e8b56a70ad82e49ff0d06f12ed3d8";

fn root(name: &str) -> PathBuf {
    let root = support::scratch_home().join(format!("removed-adopt-merged-{name}"));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// git with a fixed identity, fixed dates and no user config, so the fixture
/// commits come out with the same shas on every machine.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "fx")
        .env("GIT_AUTHOR_EMAIL", "fx@example.invalid")
        .env("GIT_COMMITTER_NAME", "fx")
        .env("GIT_COMMITTER_EMAIL", "fx@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-12-14T12:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-12-14T12:00:00Z")
        .output()
        .expect("git must be runnable");
    assert!(
        out.status.success(),
        "git {args:?} in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// The code repo the fixture records name: `main` with the commits `C1` and
/// `C2`, made exactly as they were when the fixtures were written.
fn code_repo(root: &Path) -> PathBuf {
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join(".forgectl.yaml"), "ci:\n  command: 'true'\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "one"]);
    std::fs::write(repo.join("two"), "two\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "two"]);
    assert_eq!(git(&repo, &["rev-parse", "HEAD~1"]), C1);
    assert_eq!(git(&repo, &["rev-parse", "HEAD"]), C2);
    repo
}

fn forgectl(repo: &Path, store: &Path, args: &[&str]) -> Output {
    support::forgectl()
        .current_dir(repo)
        .arg("--db")
        .arg(store)
        .args(args)
        .env("FORGECTL_AGENT", "removed-adopt-merged-test")
        .env_remove("FORGECTL_DB")
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_CI_COMMAND")
        .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key())
        .output()
        .expect("the forgectl binary must be runnable")
}

fn text(out: &Output) -> String {
    format!(
        "exit {:?}\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn ok(out: &Output) -> String {
    assert_eq!(out.status.code(), Some(0), "{}", text(out));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Every file under `dirs`, by path, with its bytes. The bare repo is
/// included, so a commit or a sidecar write would change the snapshot.
fn snapshot(dirs: &[&Path]) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else {
                out.insert(path.clone(), std::fs::read(&path).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    for dir in dirs {
        walk(dir, &mut out);
    }
    out
}

/// The bare repo beside a store (`<store>.git`).
fn bare_of(store: &Path) -> PathBuf {
    let mut name = store.as_os_str().to_owned();
    name.push(".git");
    PathBuf::from(name)
}

#[test]
fn the_stub_exits_6_names_the_replacements_and_leaves_the_store_unchanged() {
    let root = root("stub");
    let repo = code_repo(&root);
    let store = root.join("proj.plan");
    ok(&forgectl(
        &repo,
        &store,
        &["add-feature", "x", "a problem", "feature/x"],
    ));
    let bare = bare_of(&store);
    let before = snapshot(&[&store, &bare]);
    assert!(!before.is_empty());
    for args in [
        vec!["adopt-merged", "x", "--commit", C2],
        vec![
            "adopt-merged",
            "x",
            "--commit",
            C2,
            "--ci-exit",
            "-1",
            "--replace",
            C1,
        ],
        vec!["adopt-merged"],
    ] {
        let out = forgectl(&repo, &store, &args);
        assert_eq!(out.status.code(), Some(EXIT_REFUSED), "{}", text(&out));
        let stderr = String::from_utf8_lossy(&out.stderr);
        let line = stderr
            .lines()
            .find(|l| l.contains("adopt-merged was removed"))
            .unwrap_or_else(|| panic!("no removed-command line: {}", text(&out)));
        assert_eq!(line, REMOVED);
        assert!(
            line.contains("merge-feature") && line.contains("force-close"),
            "{line}"
        );
        assert!(
            !String::from_utf8_lossy(&out.stdout).contains("Adopted"),
            "{}",
            text(&out)
        );
        assert_eq!(
            snapshot(&[&store, &bare]),
            before,
            "`forgectl {}` changed the store",
            args.join(" ")
        );
    }
    // It reads no plan: a store that does not exist is not created.
    let absent = root.join("absent.plan");
    let out = forgectl(&repo, &absent, &["adopt-merged", "x", "--commit", C2]);
    assert_eq!(out.status.code(), Some(EXIT_REFUSED), "{}", text(&out));
    assert!(!absent.exists(), "the stub created {}", absent.display());
    assert!(!bare_of(&absent).exists());
}

#[test]
fn help_lists_no_removed_command() {
    let root = root("help");
    let out = support::forgectl()
        .current_dir(&root)
        .arg("--help")
        .output()
        .expect("the forgectl binary must be runnable");
    let help = ok(&out);
    assert!(help.contains("force-close"), "{help}");
    let found: Vec<&str> = help
        .lines()
        .filter(|l| l.contains("adopt-merged"))
        .collect();
    assert!(found.is_empty(), "--help still lists it: {found:?}");
}

/// A fixture store rebuilt in a scratch dir: the plan checkout holds the
/// fixture's bytes on branch `plan`, the bare repo holds its sidecars.
struct Fixture {
    repo: PathBuf,
    store: PathBuf,
}

impl Fixture {
    fn load(version: &str) -> Fixture {
        let root = root(&format!("fixture-{version}"));
        let repo = code_repo(&root);
        let fixture = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
            .join("tests/fixtures")
            .join(format!("ctl-{version}"));
        let staging = root.join("staging");
        copy_tree(&fixture.join("plan"), &staging);
        std::fs::rename(
            staging.join("dot-gitattributes"),
            staging.join(".gitattributes"),
        )
        .unwrap();
        let store = root.join("proj.plan");
        let bare = bare_of(&store);
        git(&root, &["init", "--bare", "-q", bare.to_str().unwrap()]);
        git(&bare, &["symbolic-ref", "HEAD", "refs/heads/plan"]);
        let work = format!("--work-tree={}", staging.display());
        git(&bare, &[&work, "add", "-A"]);
        git(&bare, &[&work, "commit", "-qm", "fixture"]);
        git(
            &bare,
            &[
                "worktree",
                "add",
                "--quiet",
                store.to_str().unwrap(),
                "plan",
            ],
        );
        copy_tree(&fixture.join("sidecar"), &bare.join("forgectl"));
        Fixture { repo, store }
    }

    fn run(&self, args: &[&str]) -> Output {
        forgectl(&self.repo, &self.store, args)
    }

    /// The feature as `export` writes it.
    fn exported(&self, id: &str) -> serde_json::Value {
        let out = ok(&self.run(&["export"]));
        let all: serde_json::Value = serde_json::from_str(&out).expect("export is JSON");
        all["db"]["features"][id].clone()
    }
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        let path = entry.path();
        let dest = to.join(entry.file_name());
        if path.is_dir() {
            copy_tree(&path, &dest);
        } else {
            std::fs::copy(&path, &dest).unwrap();
        }
    }
}

#[test]
fn a_store_written_by_ctl_0_23_0_with_adopted_evidence_reads_merged_and_prints_the_adopted_line() {
    let fx = Fixture::load("0.23.0");
    let shown = ok(&fx.run(&["show-feature", "ext"]));
    assert!(shown.contains("Status: merged\n"), "{shown}");
    assert!(
        shown.contains(&format!(
            "CI evidence: adopted: external CI exit 1 (advisory) at {C2}"
        )),
        "{shown}"
    );
    assert!(
        shown.contains(&format!("Superseded merge commits: {C1}")),
        "{shown}"
    );
    let f = fx.exported("ext");
    assert_eq!(f["status"], "Merged", "{f}");
    assert_eq!(f["merge_commit"], C2, "{f}");
    assert_eq!(f["adopted_ci_evidence"]["exit_code"], 1, "{f}");
    assert_eq!(
        f["superseded_merge_commits"],
        serde_json::json!([C1]),
        "{f}"
    );
}

#[test]
fn a_store_written_by_ctl_0_24_0_with_a_pending_merge_completes_on_its_last_tick() {
    let fx = Fixture::load("0.24.0");
    let shown = ok(&fx.run(&["show-feature", "ext"]));
    assert!(shown.contains("Status: merged-pending-criteria"), "{shown}");
    assert!(
        shown.contains(&format!(
            "Merge recorded: {C2} (not complete; open: legacy-acceptance-criteria/legacy-1)"
        )),
        "{shown}"
    );
    let f = fx.exported("ext");
    assert_eq!(f["status"], "MergedPendingCriteria", "{f}");

    let ticked = ok(&fx.run(&[
        "complete-checklist-item",
        "ext",
        "legacy-acceptance-criteria",
        "legacy-1",
        "--evidence",
        "three passes on main",
    ]));
    assert!(
        ticked.contains("Every checklist item is complete"),
        "{ticked}"
    );
    let shown = ok(&fx.run(&["show-feature", "ext"]));
    assert!(shown.contains("Status: merged\n"), "{shown}");
    let f = fx.exported("ext");
    assert_eq!(f["status"], "Merged", "{f}");
    assert_eq!(f["merge_commit"], C2, "{f}");
}

#[test]
fn the_module_and_its_three_test_files_are_gone_and_nothing_calls_the_old_function() {
    let ctl = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak());
    for gone in [
        "crates/core/src/adopt.rs",
        "tests/adopt_merged_command.rs",
        "crates/workflow/src/tests/adopted_evidence.rs",
        "crates/flowd-proto-grpc/tests/gate_action_adopt_merged.rs",
    ] {
        assert!(!ctl.join(gone).exists(), "{gone} still exists");
    }
    // Spelled in two halves so this file does not match itself.
    let call = format!("{}{}", "adopt_merged", "(");
    let mut found = Vec::new();
    rust_files_calling(ctl, &call, &mut found);
    assert!(found.is_empty(), "{call} is still called in {found:?}");
}

fn rust_files_calling(dir: &Path, needle: &str, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if path.is_dir() {
            if name != "target" && name != ".git" && name != "node_modules" {
                rust_files_calling(&path, needle, found);
            }
        } else if path.extension().is_some_and(|e| e == "rs")
            && std::fs::read_to_string(&path).is_ok_and(|t| t.contains(needle))
        {
            found.push(path);
        }
    }
}

/// Where the removal sits relative to the deprecation in a changelog. `Ok`
/// only when the deprecation entry is under a released version heading and
/// the removal entry is under `Unreleased` or a later version, which a
/// newest-first changelog places above it.
fn removal_follows_deprecation(changelog: &str) -> Result<(), String> {
    const DEPRECATION: &str = "- `adopt-merged` prints a deprecation line";
    const REMOVAL: &str = "- `adopt-merged` is removed";
    let mut heading: Option<(usize, &str)> = None;
    let mut deprecation = None;
    let mut removal = None;
    for (i, line) in changelog.lines().enumerate() {
        if let Some(name) = line.strip_prefix("## ") {
            heading = Some((i, name.trim()));
        } else if line.starts_with(DEPRECATION) && deprecation.is_none() {
            deprecation = heading;
        } else if line.starts_with(REMOVAL) && removal.is_none() {
            removal = heading;
        }
    }
    let version = |name: &str| -> Option<Vec<u64>> {
        let parts: Option<Vec<u64>> = name.split('.').map(|p| p.parse().ok()).collect();
        parts.filter(|p| p.len() == 3)
    };
    let (dep_at, dep_name) = deprecation.ok_or("no deprecation entry under any heading")?;
    let dep_version = version(dep_name).ok_or(format!(
        "the deprecation is under `{dep_name}`, not a release"
    ))?;
    let (rem_at, rem_name) = removal.ok_or("no removal entry under any heading")?;
    let later = rem_name == "Unreleased" || version(rem_name).is_some_and(|v| v > dep_version);
    if !later {
        return Err(format!(
            "the removal is under `{rem_name}`, not Unreleased or a version after {dep_name}"
        ));
    }
    if rem_at >= dep_at {
        return Err(format!(
            "the removal heading `{rem_name}` is not above the deprecation heading `{dep_name}`"
        ));
    }
    Ok(())
}

#[test]
fn the_changelog_lists_the_removal_after_a_released_deprecation() {
    let changelog = std::fs::read_to_string(
        Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("CHANGELOG.md"),
    )
    .unwrap();
    removal_follows_deprecation(&changelog).unwrap();
}

/// The check itself refuses every order that is not removal-after-release.
#[test]
fn the_changelog_check_refuses_a_removal_that_does_not_follow_a_released_deprecation() {
    let dep = "- `adopt-merged` prints a deprecation line on stderr.";
    let rem = "- `adopt-merged` is removed.";
    let good = format!("## Unreleased\n\n{rem}\n\n## 0.24.0\n\n{dep}\n");
    assert_eq!(removal_follows_deprecation(&good), Ok(()));
    let later = format!("## 0.25.0\n\n{rem}\n\n## 0.24.0\n\n{dep}\n");
    assert_eq!(removal_follows_deprecation(&later), Ok(()));
    for bad in [
        format!("## 0.24.0\n\n{rem}\n{dep}\n"),
        format!("## 0.24.0\n\n{dep}\n\n## 0.23.0\n\n{rem}\n"),
        format!("## Unreleased\n\n{rem}\n{dep}\n"),
        format!("## 0.24.0\n\n{dep}\n"),
        format!("## Unreleased\n\n{rem}\n"),
    ] {
        assert!(removal_follows_deprecation(&bad).is_err(), "{bad}");
    }
}

/// One `gate` request over the socket, as the pre-v2 client frames it.
fn send_gate(socket: &Path, command: &str) -> forge_core::bound::wire::GateResponse {
    use forge_core::bound::wire;
    let mut stream = std::os::unix::net::UnixStream::connect(socket).unwrap();
    let request = wire::GateRequest {
        protocol: wire::PROTOCOL_VERSION,
        kind: "gate".to_string(),
        command: command.to_string(),
        project: "ctl".to_string(),
        feature_id: "x".to_string(),
        repo: std::env::temp_dir().display().to_string(),
        args: serde_json::json!({"project": "ctl", "commit": C2}),
        session_token: None,
        admitted_session_id: None,
    };
    wire::write_frame(&mut stream, &serde_json::to_vec(&request).unwrap()).unwrap();
    serde_json::from_slice(&wire::read_frame(&mut stream).unwrap()).unwrap()
}

/// A scratch flowd whose policy even names `adopt-merged` refuses a gate
/// request for it as an unknown command, and audits the refusal. `set-ci`,
/// which it still answers, gets `done` from the same daemon.
#[test]
fn a_scratch_flowd_refuses_an_adopt_merged_gate_request_as_an_unknown_command() {
    use forge_core::bound::wire::GateResponse;
    let (socket, log_root) =
        support::lib_helpers::start_scratch_flowd_granting(&["adopt-merged", "set-ci"], None);
    match send_gate(&socket, "adopt-merged") {
        GateResponse::Refused { reason, fix } => {
            assert!(reason.starts_with("unknown-command: flowd "), "{reason}");
            assert!(reason.contains("'adopt-merged'"), "{reason}");
            let fix = fix.unwrap_or_default();
            assert!(
                fix.contains("merge-feature") && fix.contains("force-close"),
                "{fix}"
            );
        }
        other => panic!("expected an unknown-command refusal, got {other:?}"),
    }
    assert!(
        matches!(send_gate(&socket, "set-ci"), GateResponse::Done { .. }),
        "the same daemon still answers a known command"
    );
    let audit = std::fs::read_to_string(log_root.join("gate-audit.jsonl")).unwrap();
    let first: serde_json::Value = serde_json::from_str(audit.lines().next().unwrap()).unwrap();
    assert_eq!(first["command"], "adopt-merged", "{audit}");
    assert_eq!(first["outcome"], "refused", "{audit}");
}
