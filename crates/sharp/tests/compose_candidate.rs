//! One candidate commit from trunk plus several pushed branches (`sharp-forge-compose-candidate`).
//!
//! Every repository here is a real bare one that plain `git push` fed. The gate commands are real processes. They
//! run through [`HostCheck`], the runner a caller names for a tree it trusts.

#[path = "support/pushed.rs"]
mod pushed;

use pushed::{git, Pushed, MAIN};
use sharp::cargo_check::{CheckRunner, HostCheck, SandboxedCheck};
use sharp::forge::{
    self, CandidateMember, CandidateReport, CandidateRequest, ForgeError, MemberOutcome, OpenTerm,
};

const TEXT: &str = "one\ntwo\nthree\nfour\nfive\nsix\nseven\n";
/// Passes while no file of the tree is called `bad`.
const NO_BAD: &str = "[gate]\ncommand = \"test ! -e bad\"\n";

fn ready(files: &[(&str, &str)]) -> Pushed {
    let p = Pushed::new(files);
    forge::prepare_plain_push(&p.bare()).unwrap();
    p
}

/// Ask for `branches` in order, each at its tip now.
fn request(p: &Pushed, branches: &[&str]) -> CandidateRequest {
    CandidateRequest {
        repo: p.bare(),
        trunk_ref: MAIN.into(),
        trunk_oid: p.tip(MAIN).unwrap(),
        members: branches
            .iter()
            .map(|b| CandidateMember {
                ticket: format!("ticket-{b}"),
                branch_ref: format!("refs/heads/{b}"),
                head_oid: p.tip(&format!("refs/heads/{b}")).unwrap(),
            })
            .collect(),
    }
}

fn compose(p: &Pushed, branches: &[&str]) -> CandidateReport {
    forge::compose_candidate(&request(p, branches), &HostCheck).unwrap()
}

fn outcomes(r: &CandidateReport) -> Vec<&'static str> {
    r.members
        .iter()
        .map(|(_, o)| match o {
            MemberOutcome::Merged => "merged",
            MemberOutcome::Question { .. } => "question",
            MemberOutcome::Moved { .. } => "moved",
            MemberOutcome::NoCommonAncestor => "unrelated",
        })
        .collect()
}

fn terms(r: &CandidateReport, member: usize) -> &[OpenTerm] {
    match &r.members[member].1 {
        MemberOutcome::Question { terms } => terms,
        other => panic!("not a question: {other:?}"),
    }
}

#[test]
fn a_branch_with_a_question_is_left_out_and_the_ones_behind_it_continue() {
    let p = ready(&[("a.txt", TEXT), ("b.txt", TEXT)]);
    p.branch("first", "main", &[("a.txt", &TEXT.replace("one", "FIRST"))]);
    let clash = TEXT.replace("one", "CLASH");
    p.branch("clash", "main", &[("a.txt", &clash), ("left-out", "x\n")]);
    p.branch(
        "third",
        "main",
        &[("a.txt", &TEXT.replace("seven", "THIRD"))],
    );
    p.branch(
        "fourth",
        "main",
        &[("b.txt", &TEXT.replace("two", "FOURTH"))],
    );
    let before = p.refs();

    let r = compose(&p, &["first", "clash", "third", "fourth"]);
    assert_eq!(outcomes(&r), ["merged", "question", "merged", "merged"]);
    let names: Vec<&str> = r.members.iter().map(|(t, _)| t.as_str()).collect();
    assert_eq!(
        names,
        [
            "ticket-first",
            "ticket-clash",
            "ticket-third",
            "ticket-fourth"
        ]
    );

    // The question names the file and holds three readable sides.
    let [term] = terms(&r, 1) else {
        panic!("one term expected")
    };
    assert_eq!(
        (term.path.as_str(), term.classification.as_str()),
        ("a.txt", "both-modified")
    );
    let side = |oid: &Option<String>| git(&p.bare(), &["cat-file", "blob", oid.as_ref().unwrap()]);
    assert_eq!(side(&term.base_oid), TEXT.trim());
    assert_eq!(side(&term.ours_oid), clash.trim());
    assert_eq!(side(&term.theirs_oid), TEXT.replace("one", "FIRST").trim());

    // The candidate holds the three members and nothing of the fourth.
    let c = r.candidate_oid.clone().unwrap();
    let a = TEXT.replace("one", "FIRST").replace("seven", "THIRD");
    assert_eq!(p.show(&c, "a.txt"), a);
    assert_eq!(p.show(&c, "b.txt"), TEXT.replace("two", "FOURTH"));
    assert_eq!(
        git(&p.bare(), &["ls-tree", "--name-only", &c]),
        "a.txt\nb.txt"
    );
    for (branch, inside) in [
        ("first", true),
        ("clash", false),
        ("third", true),
        ("fourth", true),
    ] {
        let head = p.tip(&format!("refs/heads/{branch}")).unwrap();
        let is_in = pushed::try_git(&p.bare(), &["merge-base", "--is-ancestor", &head, &c]);
        assert_eq!(is_in.status.success(), inside, "{branch}");
    }
    // Trunk names no gate.
    assert!(!r.gated);
    // No branch moved, trunk did not move, and Sharp logged and kept nothing.
    assert_eq!(p.refs(), before);
    p.fsck();
}

#[test]
fn the_same_request_gives_the_same_candidate_and_the_order_matters() {
    let p = ready(&[("a.txt", TEXT)]);
    p.branch("one", "main", &[("a.txt", &TEXT.replace("one", "ONE"))]);
    p.branch("uno", "main", &[("a.txt", &TEXT.replace("one", "UNO"))]);
    let r = compose(&p, &["one", "uno"]);
    assert_eq!(compose(&p, &["one", "uno"]), r);
    assert_eq!(outcomes(&r), ["merged", "question"]);
    let other = compose(&p, &["uno", "one"]);
    assert_eq!(outcomes(&other), ["merged", "question"]);
    assert_ne!(other.candidate_oid, r.candidate_oid);
}

/// The candidate is a fast-forward of trunk, so a queue lands it by compare-and-swap with plain Git.
#[test]
fn the_candidate_fast_forwards_trunk() {
    let p = ready(&[("a.txt", TEXT)]);
    p.branch("one", "main", &[("a.txt", &TEXT.replace("one", "ONE"))]);
    let r = compose(&p, &["one"]);
    let c = r.candidate_oid.unwrap();
    git(&p.bare(), &["update-ref", MAIN, &c, &r.trunk_oid]);
    // A later request finds the member in trunk already: nothing to add, so no candidate.
    let again = compose(&p, &["one"]);
    assert_eq!(outcomes(&again), ["merged"]);
    assert_eq!(again.candidate_oid, None);
}

/// A branch cut from another queued branch meets no conflict with that branch's own work.
#[test]
fn a_branch_stacked_on_a_queued_branch_merges_over_it() {
    let p = ready(&[("a.txt", TEXT)]);
    p.branch("low", "main", &[("a.txt", &TEXT.replace("one", "LOW"))]);
    p.branch("high", "low", &[("a.txt", &TEXT.replace("one", "HIGH"))]);
    let r = compose(&p, &["low", "high"]);
    assert_eq!(outcomes(&r), ["merged", "merged"]);
    assert_eq!(
        p.show(&r.candidate_oid.unwrap(), "a.txt"),
        TEXT.replace("one", "HIGH")
    );
}

/// Two branches that merge by text and break the build together: the second one is the question.
#[test]
fn the_member_that_breaks_the_gate_is_the_question() {
    let manifest = "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    let lock = "version = 3\n\n[[package]]\nname = \"demo\"\nversion = \"0.1.0\"\n";
    let p = ready(&[
        ("Cargo.toml", manifest),
        ("Cargo.lock", lock),
        ("src/lib.rs", "pub mod a;\npub mod b;\npub mod c;\n"),
        ("src/a.rs", "pub fn width() -> u32 {\n    1\n}\n"),
        ("src/b.rs", "pub fn b() {}\n"),
        ("src/c.rs", "pub fn c() {}\n"),
    ]);
    p.branch(
        "change",
        "main",
        &[(
            "src/a.rs",
            "pub fn width(scale: u32) -> u32 {\n    scale\n}\n",
        )],
    );
    p.branch(
        "caller",
        "main",
        &[(
            "src/b.rs",
            "pub fn b() -> u32 {\n    crate::a::width()\n}\n",
        )],
    );
    p.branch(
        "free",
        "main",
        &[("src/c.rs", "pub fn c() -> u32 {\n    3\n}\n")],
    );
    // Text alone sees no problem.
    let preview = forge::preview_candidate(&request(&p, &["change", "caller", "free"])).unwrap();
    assert!(preview
        .members
        .iter()
        .all(|(_, o)| *o == forge::PreviewOutcome::MergesByText));

    let r = compose(&p, &["change", "caller", "free"]);
    assert_eq!(outcomes(&r), ["merged", "question", "merged"], "{r:?}");
    assert!(r.gated);
    let term = &terms(&r, 1)[0];
    assert_eq!(
        (term.path.as_str(), term.classification.as_str()),
        ("src/b.rs", "gate")
    );
    let detail = term.detail.as_ref().unwrap();
    assert!(
        detail.contains("E0061") && !detail.contains("Trunk alone"),
        "{detail}"
    );
    let c = r.candidate_oid.unwrap();
    assert_eq!(p.show(&c, "src/b.rs"), "pub fn b() {}\n");
}

/// The policy is trunk's. A member that rewrites it is gated by the old one (SUITE-9).
#[test]
fn a_member_cannot_weaken_the_gate_or_the_hook() {
    let p = ready(&[("a.txt", TEXT), (".sharp/policy.toml", NO_BAD)]);
    let weak = "[gate]\ncommand = \"true\"\n";
    p.branch("weak", "main", &[(".sharp/policy.toml", weak)]);
    p.branch("bad", "weak", &[("bad", "x\n")]);
    p.branch("good", "main", &[("good", "x\n")]);
    let r = compose(&p, &["weak", "bad", "good"]);
    assert_eq!(outcomes(&r), ["merged", "question", "merged"]);
    assert!(r.gated);
    assert_eq!(terms(&r, 1)[0].path, "bad");
}

#[test]
fn trunks_hook_vetoes_the_member_that_offends_it() {
    let p = ready(&[("a.txt", TEXT)]);
    let hook = p.work().join(".sharp/hooks/pre-merge/no-bad");
    p.write(&[(
        ".sharp/hooks/pre-merge/no-bad",
        "#!/bin/sh\ntest ! -e bad || { echo no bad file >&2; exit 1; }\n",
    )]);
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    p.commit("hook");
    git(&p.work(), &["push", "-q", "origin", "main"]);
    p.branch("bad", "main", &[("bad", "x\n")]);
    p.branch("good", "main", &[("good", "x\n")]);
    let r = compose(&p, &["bad", "good"]);
    assert_eq!(outcomes(&r), ["question", "merged"]);
    let detail = terms(&r, 0)[0].detail.clone().unwrap();
    assert!(
        detail.contains("no-bad") && detail.contains("no bad file"),
        "{detail}"
    );
    // A hook is not a gate command.
    assert!(!r.gated);
}

#[test]
fn a_broken_trunk_is_named_and_the_member_that_repairs_it_merges() {
    let p = ready(&[("bad", "x\n"), (".sharp/policy.toml", NO_BAD)]);
    p.branch("late", "main", &[("late", "x\n")]);
    git(&p.work(), &["checkout", "-q", "-B", "repair", "main"]);
    git(&p.work(), &["rm", "-q", "bad"]);
    git(&p.work(), &["commit", "-q", "-m", "repair"]);
    git(&p.work(), &["push", "-q", "origin", "repair"]);
    let r = compose(&p, &["late"]);
    let detail = terms(&r, 0)[0].detail.clone().unwrap();
    assert!(detail.contains("Trunk alone fails too"), "{detail}");
    assert_eq!(r.candidate_oid, None);
    assert_eq!(
        outcomes(&compose(&p, &["repair", "late"])),
        ["merged", "merged"]
    );
}

/// Member code never runs on the host by default, and a gate that cannot start blames nobody.
#[test]
fn no_sandbox_or_no_gate_program_is_a_refusal_of_the_whole_call() {
    let marker_policy = "[gate]\ncommand = \"touch ran\"\n";
    let p = ready(&[("a.txt", TEXT), (".sharp/policy.toml", marker_policy)]);
    p.branch("one", "main", &[("a.txt", &TEXT.replace("one", "ONE"))]);
    let none: &dyn CheckRunner = &SandboxedCheck::new(None, std::time::Duration::from_secs(60));
    let e = forge::compose_candidate(&request(&p, &["one"]), none).unwrap_err();
    assert!(matches!(e, ForgeError::NoSandbox(_)), "{e}");

    let missing = "[gate]\ncommand = \"no-such-program-here\"\n";
    p.advance_main(&[(".sharp/policy.toml", missing)]);
    let e = forge::compose_candidate(&request(&p, &["one"]), &HostCheck).unwrap_err();
    assert!(matches!(e, ForgeError::GateDidNotRun(_)), "{e}");
}

#[test]
fn a_moved_ref_a_gone_ref_and_an_unrelated_branch_are_named() {
    let p = ready(&[("a.txt", TEXT)]);
    p.branch("moves", "main", &[("a.txt", "x\n")]);
    p.branch("goes", "main", &[("g.txt", "x\n")]);
    p.branch("stays", "main", &[("s.txt", "x\n")]);
    let work = p.work();
    git(&work, &["checkout", "-q", "--orphan", "alien"]);
    p.write(&[("alien.txt", "x\n")]);
    p.commit("alien");
    git(&work, &["push", "-q", "origin", "alien"]);
    let asked = request(&p, &["moves", "goes", "alien", "stays"]);
    let now = p.branch("moves", "moves", &[("m.txt", "x\n")]);
    git(&work, &["push", "-q", "origin", ":goes"]);

    let r = forge::compose_candidate(&asked, &HostCheck).unwrap();
    assert_eq!(outcomes(&r), ["moved", "moved", "unrelated", "merged"]);
    let observed = |i: usize| match &r.members[i].1 {
        MemberOutcome::Moved { observed_oid } => observed_oid.clone(),
        other => panic!("{other:?}"),
    };
    assert_eq!((observed(0), observed(1)), (Some(now), None));

    // A moved trunk refuses the whole call: every answer would be about another trunk.
    p.advance_main(&[("t.txt", "x\n")]);
    let e = forge::compose_candidate(&asked, &HostCheck).unwrap_err();
    assert!(matches!(e, ForgeError::Request(_)), "{e}");
}

#[test]
fn a_repository_where_a_push_can_forge_an_answer_is_refused() {
    let p = Pushed::new(&[("a.txt", TEXT)]);
    p.branch("one", "main", &[("a.txt", "x\n")]);
    let e = forge::compose_candidate(&request(&p, &["one"]), &HostCheck).unwrap_err();
    assert!(matches!(e, ForgeError::Unsupported(_)), "{e}");
}

/// A branch cannot take trunk's gate away or swap it for another one (`docs/git-backed-design.md` §7).
#[test]
fn a_member_that_changes_the_detected_gate_is_the_question_and_cannot_land() {
    use sharp::land;
    let cargo = "[package]\nname = \"d\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\npath = \"l.rs\"\n";
    let p = Pushed::new(&[("tsconfig.json", "{}\n"), ("l.rs", "")]);
    forge::prepare_plain_push(&p.bare()).unwrap();
    p.branch("swaps", "main", &[("Cargo.toml", cargo)]);
    pushed::git(&p.work(), &["checkout", "-q", "-b", "drops", "main"]);
    pushed::git(&p.work(), &["rm", "-q", "tsconfig.json"]);
    pushed::git(&p.work(), &["commit", "-q", "-m", "drop the gate"]);
    pushed::git(&p.work(), &["push", "-q", "origin", "drops"]);
    let tip = |name: &str| p.tip(name).unwrap();
    let member = |b: &str| forge::CandidateMember {
        ticket: b.into(),
        branch_ref: format!("refs/heads/{b}"),
        head_oid: tip(&format!("refs/heads/{b}")),
    };
    let request = forge::CandidateRequest {
        repo: p.bare(),
        trunk_ref: pushed::MAIN.into(),
        trunk_oid: tip(pushed::MAIN),
        members: vec![member("swaps"), member("drops")],
    };
    let host = sharp::cargo_check::HostCheck;
    let r = forge::compose_candidate(&request, &host).unwrap();
    assert_eq!(r.candidate_oid, None);
    for (i, path) in ["Cargo.toml", "tsconfig.json"].iter().enumerate() {
        let forge::MemberOutcome::Question { terms } = &r.members[i].1 else {
            panic!("{r:?}")
        };
        assert_eq!(
            (terms[0].path.as_str(), terms[0].classification.as_str()),
            (*path, "gate")
        );
        assert!(terms[0]
            .detail
            .as_deref()
            .unwrap()
            .contains("changes its own gate"));
    }
    let before = tip(pushed::MAIN);
    let options = land::Options {
        no_push: true,
        dry_run: false,
    };
    for branch in ["swaps", "drops"] {
        let e = land::land_with(&p.repo(), branch, "main", &options, &host).unwrap_err();
        assert!(e.to_string().contains("gate changed"), "{e}");
    }
    assert_eq!(tip(pushed::MAIN), before);
}
