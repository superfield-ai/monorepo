//! A conflict answered once stays answered for every later ticket (`sharp-forge-server-resolutions`).

#[path = "support/pushed.rs"]
mod pushed;

use pushed::{git, try_git, Pushed, MAIN};
use sharp::cargo_check::HostCheck;
use sharp::forge::{
    self, Answer, CandidateMember, CandidateReport, CandidateRequest, ForgeError, ForgeUnsupported,
    MemberOutcome, OpenTerm,
};
use sharp::projection_git;

const TEXT: &str = "one\ntwo\nthree\nfour\nfive\n";

/// Trunk moved line one, and so did `feat`.
fn conflicted() -> Pushed {
    let p = Pushed::new(&[("a.txt", TEXT)]);
    forge::prepare_plain_push(&p.bare()).unwrap();
    p.branch("feat", "main", &[("a.txt", &TEXT.replace("one", "FEAT"))]);
    p.advance_main(&[("a.txt", &TEXT.replace("one", "MAIN"))]);
    p
}

fn compose(p: &Pushed, branches: &[&str]) -> CandidateReport {
    let request = CandidateRequest {
        repo: p.bare(),
        trunk_ref: MAIN.into(),
        trunk_oid: p.tip(MAIN).unwrap(),
        members: branches
            .iter()
            .map(|b| CandidateMember {
                ticket: b.to_string(),
                branch_ref: format!("refs/heads/{b}"),
                head_oid: p.tip(&format!("refs/heads/{b}")).unwrap(),
            })
            .collect(),
    };
    forge::compose_candidate(&request, &HostCheck).unwrap()
}

fn question(r: &CandidateReport, member: usize) -> OpenTerm {
    match &r.members[member].1 {
        MemberOutcome::Question { terms } => terms[0].clone(),
        other => panic!("not a question: {other:?}"),
    }
}

fn said(term: &OpenTerm, text: &str) -> Answer {
    Answer {
        term: term.clone(),
        content: text.into(),
        answered_by: "agent-7".into(),
    }
}

fn heads(p: &Pushed) -> Vec<String> {
    let mut refs = p.refs();
    refs.retain(|r| r.starts_with("refs/heads/"));
    refs
}

#[test]
fn an_answer_holds_for_every_later_ticket_and_moves_no_branch() {
    let p = conflicted();
    let term = question(&compose(&p, &["feat"]), 0);
    let before = heads(&p);
    let both = TEXT.replace("one", "BOTH");
    let blob = forge::answer(&p.bare(), &said(&term, &both)).unwrap();
    assert_eq!(git(&p.bare(), &["cat-file", "blob", &blob]), both.trim());
    assert_eq!(heads(&p), before);

    let r = compose(&p, &["feat"]);
    assert_eq!(r.members[0].1, MemberOutcome::Merged);
    assert_eq!(p.show(&r.candidate_oid.unwrap(), "a.txt"), both);

    // A later ticket of another agent, on a branch of its own, meets the same three sides. Nobody is asked.
    p.branch(
        "later",
        "feat~1",
        &[("a.txt", &TEXT.replace("one", "FEAT")), ("b.txt", "x\n")],
    );
    let r = compose(&p, &["later"]);
    assert_eq!(r.members[0].1, MemberOutcome::Merged);
    let c = r.candidate_oid.unwrap();
    assert_eq!(p.show(&c, "a.txt"), both);
    assert_eq!(p.show(&c, "b.txt"), "x\n");

    // Another text on the branch is another term, so it is another question.
    p.branch(
        "other",
        "feat~1",
        &[("a.txt", &TEXT.replace("one", "OTHER"))],
    );
    assert_ne!(question(&compose(&p, &["other"]), 0).term, term.term);
}

/// The store is the bare repository itself. It outlives the branch that asked and git's own housekeeping.
#[test]
fn an_answer_outlives_its_branch_and_a_prune() {
    let p = conflicted();
    let term = question(&compose(&p, &["feat"]), 0);
    let both = TEXT.replace("one", "BOTH");
    forge::answer(&p.bare(), &said(&term, &both)).unwrap();
    let feat = p.tip("refs/heads/feat").unwrap();
    git(&p.work(), &["push", "-q", "origin", ":feat"]);
    git(&p.bare(), &["gc", "-q", "--prune=now"]);
    p.fsck();
    // The defeat run of the last line: the branch's own commit is gone after this gc.
    assert!(!try_git(&p.bare(), &["cat-file", "-e", &feat])
        .status
        .success());

    p.branch("later", "feat", &[("b.txt", "x\n")]);
    let r = compose(&p, &["later"]);
    assert_eq!(r.members[0].1, MemberOutcome::Merged);
    assert_eq!(p.show(&r.candidate_oid.unwrap(), "a.txt"), both);
}

#[test]
fn the_first_answer_stands_and_names_who_gave_it() {
    let p = conflicted();
    let term = question(&compose(&p, &["feat"]), 0);
    let first = TEXT.replace("one", "FIRST");
    forge::answer(&p.bare(), &said(&term, &first)).unwrap();
    forge::answer(&p.bare(), &said(&term, &first)).unwrap();
    let e = forge::answer(&p.bare(), &said(&term, "second\n")).unwrap_err();
    let already = ForgeUnsupported::AlreadyAnswered {
        term: term.term.clone(),
    };
    assert_eq!(e, ForgeError::Unsupported(already));
    let c = compose(&p, &["feat"]).candidate_oid.unwrap();
    assert_eq!(p.show(&c, "a.txt"), first);

    let repo = p.repo();
    let key = projection_git::term_key(&repo, &term.term).unwrap();
    let memo = git(
        &p.bare(),
        &[
            "notes",
            "--ref",
            projection_git::RESOLUTION_NOTES,
            "show",
            &key.to_hex(),
        ],
    );
    assert!(memo.contains("agent-7"), "{memo}");
}

/// Two agents answer at once. One answer stands, whoever wins, and the loser is told.
#[test]
fn of_two_answers_at_once_one_stands() {
    let p = conflicted();
    let term = question(&compose(&p, &["feat"]), 0);
    let texts = ["left\n", "right\n"];
    let start = std::sync::Barrier::new(2);
    let results: Vec<_> = std::thread::scope(|s| {
        let run = |text: &'static str| {
            let (bare, answer, start) = (p.bare(), said(&term, text), &start);
            move || {
                start.wait();
                forge::answer(&bare, &answer)
            }
        };
        let all = texts.map(|t| s.spawn(run(t)));
        all.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let won: Vec<usize> = (0..2).filter(|i| results[*i].is_ok()).collect();
    assert_eq!(won.len(), 1, "{results:?}");
    let c = compose(&p, &["feat"]).candidate_oid.unwrap();
    assert_eq!(p.show(&c, "a.txt"), texts[won[0]]);
}

#[test]
fn an_answer_that_does_not_fit_its_question_is_refused() {
    let p = conflicted();
    let term = question(&compose(&p, &["feat"]), 0);
    let refused = |a: Answer| forge::answer(&p.bare(), &a).unwrap_err();

    // Another ticket's sides under this id, and an id under these sides.
    let mut swapped = said(&term, "x\n");
    std::mem::swap(&mut swapped.term.ours_oid, &mut swapped.term.theirs_oid);
    assert!(matches!(refused(swapped), ForgeError::Request(_)));
    // A side that is a commit, as a submodule's is.
    let mut commit = said(&term, "x\n");
    commit.term.ours_oid = p.tip(MAIN);
    assert!(matches!(refused(commit), ForgeError::Request(_)));
    let mut nobody = said(&term, "x\n");
    nobody.answered_by = " ".into();
    assert!(matches!(refused(nobody), ForgeError::Request(_)));
    // A gate question is about the whole tree.
    for class in ["gate", "resource:migrations"] {
        let mut whole = said(&term, "x\n");
        whole.term.classification = class.into();
        assert_eq!(
            refused(whole),
            ForgeError::Unsupported(ForgeUnsupported::NotAnsweredByText(class.into()))
        );
    }
    // None of them left an answer behind.
    assert_eq!(question(&compose(&p, &["feat"]), 0), term);
}

/// A push cannot plant an answer, and a repository that lets it is refused.
#[test]
fn a_pushed_answer_is_refused() {
    let p = conflicted();
    let term = question(&compose(&p, &["feat"]), 0);
    let local = sharp::gitlib::open(Some(&p.work().join(".git"))).unwrap();
    let blob = sharp::gitlib::write_blob(&local, b"planted\n").unwrap();
    projection_git::memo_set(&local, &term.term, blob, "100644").unwrap();
    let push = try_git(
        &p.work(),
        &[
            "push",
            "-q",
            "origin",
            "refs/notes/sharp/*:refs/notes/sharp/*",
        ],
    );
    assert!(!push.status.success());
    assert_eq!(question(&compose(&p, &["feat"]), 0), term);

    git(&p.bare(), &["config", "--unset-all", "receive.hideRefs"]);
    let e = forge::answer(&p.bare(), &said(&term, "x\n")).unwrap_err();
    assert!(matches!(e, ForgeError::Unsupported(_)), "{e}");
}
