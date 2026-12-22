//! A library consumer calls every merge verb with no cargo feature (`sharp-forge-verbs-for-library-consumers`).
//!
//! Platform links Sharp directly (owner decision, 22 December 2026, `docs/prototypes/forge-prototype-plan.md`
//! section 3). This file is such a consumer. It never names clap, and it runs each verb on a real repository. It
//! would not compile if a flag hid one of them.

#[path = "support/pushed.rs"]
mod pushed;

use pushed::{Pushed, MAIN};
use sharp::cargo_check::HostCheck;
use sharp::land::{self, Options};
use sharp::SharpError;
use sharp::{admit, changeset, diffverb, dilemma, gitlib, logverb, ops, projection_git, readverbs};

const TEXT: &str = "one\ntwo\nthree\nfour\nfive\n";
const LAND: Options = Options {
    no_push: true,
    dry_run: false,
};

#[test]
fn the_read_verbs_are_functions() {
    let p = Pushed::new(&[("src/a.txt", TEXT)]);
    p.branch(
        "feat",
        "main",
        &[("src/a.txt", &TEXT.replace("one", "ONE"))],
    );
    let repo = p.repo();

    let read = readverbs::read(&repo, "feat", "src/a.txt").unwrap();
    assert_eq!(read["content"], TEXT.replace("one", "ONE"));
    let tree = readverbs::tree(&repo, "feat", "", true).unwrap();
    assert_eq!(tree["entries"][0]["path"], "src/a.txt");
    let log = logverb::log(&repo, "feat", &["main".into()], None, &[]).unwrap();
    assert_eq!(log["count"], 1);
    let diff = diffverb::diff(&repo, "main", "feat", true, 3, &[]).unwrap();
    let patch = diff["changes"][0]["patch"].as_str().unwrap();
    assert!(patch.contains("+ONE"), "{patch}");
}

#[test]
fn the_merge_verbs_are_functions_from_changeset_to_undo() {
    let p = Pushed::new(&[("a.txt", TEXT)]);
    let feat = p.branch("feat", "main", &[("a.txt", &TEXT.replace("one", "FEAT"))]);
    let main = p.advance_main(&[("a.txt", &TEXT.replace("one", "MAIN"))]);
    let repo = p.repo();

    // `admit`: the branch is in flight on the path.
    let verdict = admit::admit(&repo, "t", "main", Some(vec!["a.txt".into()])).unwrap();
    assert_eq!(verdict["verdict"], "deny");

    // `projection` and `dilemma`: both sides rewrote line one.
    let open = projection_git::compute_with(&repo, "feat", "main", &HostCheck).unwrap();
    assert!(!open.is_clean());
    let terms = dilemma::dilemma(&repo, "feat", "main", &HostCheck).unwrap();
    assert_eq!(
        terms["terms"][0]["theirs"]["content"],
        TEXT.replace("one", "MAIN")
    );

    // `resolve`, then `land`, then `undo`.
    let term = open.note.terms[0].term.clone();
    let answer = TEXT.replace("one", "BOTH").into_bytes();
    let done = dilemma::resolve(&repo, &term, answer, Some("feat"), None, &HostCheck).unwrap();
    assert_eq!(done["status"], "clean", "{done}");
    let landed = land::land_with(&repo, "feat", "main", &LAND, &HostCheck).unwrap();
    assert_eq!(landed["status"], "landed");
    assert_eq!(p.show("main", "a.txt"), TEXT.replace("one", "BOTH"));
    ops::undo(&repo, None).unwrap();
    assert_eq!(p.tip(MAIN), Some(main));

    // `write-changeset`: a commit, and no branch.
    let branches = |p: &Pushed| -> Vec<String> {
        let mut refs = p.refs();
        refs.retain(|r| r.starts_with("refs/heads/"));
        refs
    };
    let before = branches(&p);
    let file = changeset::FileInput {
        path: "b.txt".into(),
        mode: "100644".into(),
        bytes: b"new\n".to_vec(),
    };
    let w = changeset::write_changeset(
        &repo,
        pushed::oid(&feat),
        &[file],
        &[],
        "add b",
        &changeset::Provenance::default(),
        vec![],
    )
    .unwrap();
    assert_eq!(w.footprint.writes, ["b.txt"]);
    assert_eq!(branches(&p), before);
}

/// A refused landing hands its report back. It is not only on the command line's stdout.
#[test]
fn a_stopped_landing_returns_its_report() {
    let p = Pushed::new(&[("a.txt", TEXT)]);
    p.branch("feat", "main", &[("a.txt", &TEXT.replace("one", "FEAT"))]);
    p.advance_main(&[("a.txt", &TEXT.replace("one", "MAIN"))]);

    let stop = land::land_report(&p.repo(), "feat", "main", &LAND, &HostCheck).unwrap_err();
    assert!(matches!(stop.error, SharpError::Dilemma(_)));
    let report = stop.report.expect("the terms come back");
    assert_eq!(report["terms"][0]["path"], "a.txt");

    let stop = land::fission_report(&p.repo(), "feat", "main", &LAND, &HostCheck).unwrap_err();
    let report = stop.report.expect("the deferral comes back");
    assert_eq!(report["status"], "nothing-landed");
    assert!(gitlib::ref_target(&p.repo(), "refs/heads/feat-deferred")
        .unwrap()
        .is_some());
}

/// The library prints nothing: a server that links Sharp owns its stdout. libtest hides a passing test's output, so
/// this test runs the one above in a child process that shows it.
#[test]
fn the_library_prints_nothing() {
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "a_stopped_landing_returns_its_report",
            "--nocapture",
        ])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("1 passed"), "the child ran the test: {text}");
    assert!(!text.contains('{'), "the library printed: {text}");
}
