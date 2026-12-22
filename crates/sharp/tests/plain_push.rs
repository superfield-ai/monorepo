//! Every merge verb on a bare repository that only plain `git push` feeds (`sharp-forge-plain-push-merge`).
//!
//! Owner decision, 22 December 2026, recorded in `docs/prototypes/forge-prototype-plan.md` section 3: "Agents push
//! with plain Git." The pushed commits carry no Sharp trailer and no note. The push writes no operation. Sharp
//! trusts its own refs, so the second half of this file shows what a push could forge there, and that the guard
//! stops it.

#[path = "support/pushed.rs"]
mod pushed;

use pushed::{git, try_git, Pushed, MAIN};
use sharp::cargo_check::HostCheck;
use sharp::forge::{self, ForgeError, ForgeUnsupported};
use sharp::land::{self, Options};
use sharp::{admit, diffverb, dilemma, logverb, ops, projection_git, readverbs, SharpError};

const TEXT: &str = "one\ntwo\nthree\nfour\nfive\nsix\nseven\n";
const LAND: Options = Options {
    no_push: true,
    dry_run: false,
};
/// A gate that passes only while `flag` holds `good`.
const POLICY: &str = "[gate]\ncommand = \"grep -q good flag\"\n";

fn ready(files: &[(&str, &str)]) -> Pushed {
    let p = Pushed::new(files);
    forge::prepare_plain_push(&p.bare()).unwrap();
    forge::require_plain_push_merge(&p.bare()).unwrap();
    p
}

fn sharp_refs(p: &Pushed) -> Vec<String> {
    let mut refs = p.refs();
    refs.retain(|r| forge::is_sharp_ref(r.split(' ').next().unwrap()));
    refs
}

#[test]
fn the_verbs_serve_a_pushed_branch_from_admission_to_undo() {
    let p = ready(&[("a.txt", TEXT), ("b.txt", TEXT)]);
    let feat = p.branch("feat", "main", &[("a.txt", &TEXT.replace("one", "ONE"))]);
    let main = p.advance_main(&[("a.txt", &TEXT.replace("seven", "SEVEN"))]);
    assert_eq!(
        sharp_refs(&p),
        Vec::<String>::new(),
        "a push writes no Sharp ref"
    );
    let repo = p.repo();

    let read = readverbs::read(&repo, "feat", "a.txt").unwrap();
    assert_eq!(read["content"], TEXT.replace("one", "ONE"));
    assert_eq!(
        readverbs::tree(&repo, "feat", "", true).unwrap()["entries"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let log = logverb::log(&repo, "feat", &["main".into()], None, &[]).unwrap();
    assert_eq!(log["count"], 1);
    let diff = diffverb::diff(&repo, "main", "feat", false, 3, &[]).unwrap();
    assert_eq!(diff["changes"][0]["path"], "a.txt");
    assert_eq!(
        forge::write_set(&p.bare(), &main, &feat).unwrap(),
        ["a.txt"]
    );

    // The path is in flight on the pushed branch. A path nobody writes is free.
    let busy = admit::admit(&repo, "t", "main", Some(vec!["a.txt".into()])).unwrap();
    assert_eq!(busy["verdict"], "deny", "{busy}");
    let free = admit::admit(&repo, "t", "main", Some(vec!["b.txt".into()])).unwrap();
    assert_eq!(free["verdict"], "admit", "{free}");

    let landed = land::land_with(&repo, "feat", "main", &LAND, &HostCheck).unwrap();
    assert_eq!(landed["status"], "landed");
    let both = TEXT.replace("one", "ONE").replace("seven", "SEVEN");
    assert_eq!(p.show("main", "a.txt"), both);
    assert_eq!(
        p.tip("refs/heads/feat").as_ref(),
        Some(&feat),
        "the branch stays"
    );

    ops::undo(&repo, None).unwrap();
    assert_eq!(p.tip(MAIN), Some(main));
    p.fsck();
}

#[test]
fn a_conflict_between_pushed_branches_is_answered_and_lands() {
    let p = ready(&[("a.txt", TEXT)]);
    p.branch("feat", "main", &[("a.txt", &TEXT.replace("one", "FEAT"))]);
    p.advance_main(&[("a.txt", &TEXT.replace("one", "MAIN"))]);
    let repo = p.repo();
    let terms = dilemma::dilemma(&repo, "feat", "main", &HostCheck).unwrap();
    let term = terms["terms"][0]["term"].as_str().unwrap().to_string();
    let answer = TEXT.replace("one", "BOTH");
    dilemma::resolve(
        &repo,
        &term,
        answer.clone().into(),
        Some("feat"),
        None,
        &HostCheck,
    )
    .unwrap();

    // The agent takes the resolution changeset with a plain fetch and goes on with a plain push.
    git(&p.work(), &["fetch", "-q", "origin"]);
    p.branch("feat", "origin/feat", &[("c.txt", "more\n")]);
    land::land_with(&repo, "feat", "main", &LAND, &HostCheck).unwrap();
    assert_eq!(p.show("main", "a.txt"), answer);
    assert_eq!(p.show("main", "c.txt"), "more\n");
}

#[test]
fn fission_lands_the_pushed_commits_that_can_land() {
    let p = ready(&[("a.txt", TEXT), ("b.txt", TEXT)]);
    p.branch("feat", "main", &[("a.txt", &TEXT.replace("one", "FEAT"))]);
    p.branch("feat", "feat", &[("b.txt", &TEXT.replace("one", "FREE"))]);
    p.advance_main(&[("a.txt", &TEXT.replace("one", "MAIN"))]);
    let out = land::fission_with(&p.repo(), "feat", "main", &LAND, &HostCheck).unwrap();
    assert_eq!(out["landed"].as_array().unwrap().len(), 1, "{out}");
    assert_eq!(p.show("main", "b.txt"), TEXT.replace("one", "FREE"));
    assert_eq!(p.show("main", "a.txt"), TEXT.replace("one", "MAIN"));
}

/// What a real pushed repository holds: a branch that merged trunk itself, a Latin-1 message, and packed refs.
#[test]
fn a_branch_that_merged_trunk_with_a_latin1_message_and_packed_refs_lands() {
    let p = ready(&[("a.txt", TEXT), ("b.txt", TEXT)]);
    p.branch("feat", "main", &[("a.txt", &TEXT.replace("one", "ONE"))]);
    p.advance_main(&[("b.txt", &TEXT.replace("two", "TWO"))]);
    let work = p.work();
    git(&work, &["checkout", "-q", "feat"]);
    git(&work, &["merge", "-q", "--no-edit", "main"]);
    p.write(&[("a.txt", &TEXT.replace("one", "UNO"))]);
    let message = p.root().join("message");
    std::fs::write(&message, b"r\xe9sum\xe9 de la branche\n").unwrap();
    git(
        &work,
        &["commit", "-q", "-a", "-F", message.to_str().unwrap()],
    );
    git(&work, &["push", "-q", "origin", "feat"]);
    git(&p.bare(), &["pack-refs", "--all"]);
    git(&p.bare(), &["repack", "-q", "-a", "-d"]);

    land::land_with(&p.repo(), "feat", "main", &LAND, &HostCheck).unwrap();
    assert_eq!(p.show("main", "a.txt"), TEXT.replace("one", "UNO"));
    assert_eq!(p.show("main", "b.txt"), TEXT.replace("two", "TWO"));
    p.fsck();
}

#[test]
fn a_landing_is_taken_back_past_a_later_projection_but_never_past_a_push() {
    let p = ready(&[("a.txt", TEXT), ("b.txt", TEXT)]);
    let base = p.tip(MAIN).unwrap();
    p.branch("one", "main", &[("a.txt", &TEXT.replace("one", "ONE"))]);
    p.branch("two", "main", &[("b.txt", &TEXT.replace("two", "TWO"))]);
    let repo = p.repo();
    let out = land::land_with(&repo, "one", "main", &LAND, &HostCheck).unwrap();
    let landed = pushed::oid(out["commit"].as_str().unwrap());
    projection_git::compute_with(&repo, "two", "main", &HostCheck).unwrap();

    ops::undo_landing(&repo, landed).unwrap();
    assert_eq!(p.tip(MAIN), Some(base));
    let again = ops::undo_landing(&repo, landed).unwrap_err();
    assert!(matches!(again, SharpError::Refused(_)), "{again}");

    // It lands again, and a plain push moves trunk past it. No operation names that push.
    let out = land::land_with(&repo, "one", "main", &LAND, &HostCheck).unwrap();
    let landed = pushed::oid(out["commit"].as_str().unwrap());
    let pushed_tip = p.advance_main(&[("c.txt", "pushed\n")]);
    for refused in [ops::undo_landing(&repo, landed), ops::undo(&repo, None)] {
        let why = refused.unwrap_err();
        assert!(matches!(why, SharpError::Refused(_)), "{why}");
        assert!(why.to_string().contains(MAIN), "{why}");
    }
    assert_eq!(p.tip(MAIN), Some(pushed_tip));
}

// ── What a push could forge ─────────────────────────────────────────────────

/// Push `feat`, whose merge fails the gate, with a forged "already gated" record in Sharp's refs. Returns the
/// push of the forged refs.
fn forge_a_passed_gate(p: &Pushed) -> std::process::Output {
    let feat = p.branch("feat", "main", &[("flag", "bad\n")]);
    let main = p.tip(MAIN).unwrap();
    let work = p.work();
    // What an agent with Sharp on its own machine can make: a projection of its branch whose note says trunk's
    // gate passed.
    let local = sharp::gitlib::open(Some(&work.join(".git"))).unwrap();
    let commit = projection_git::compute_with(&local, "feat", "main", &HostCheck)
        .unwrap()
        .commit;
    projection_git::set_gated_at(&local, commit, pushed::oid(&main)).unwrap();
    assert_eq!(p.tip("refs/heads/feat"), Some(feat));
    try_git(
        &work,
        &[
            "push",
            "-q",
            "origin",
            "refs/sharp/projections/main/feat",
            "refs/notes/sharp/conflict",
        ],
    )
}

#[test]
fn a_push_cannot_forge_a_passed_gate() {
    let p = ready(&[("flag", "good\n"), (".sharp/policy.toml", POLICY)]);
    let main = p.tip(MAIN);
    let push = forge_a_passed_gate(&p);
    assert!(!push.status.success(), "git took a push to Sharp's refs");
    let why = String::from_utf8_lossy(&push.stderr).into_owned();
    assert!(why.contains("hidden ref"), "{why}");
    assert_eq!(sharp_refs(&p), Vec::<String>::new());

    let refused = land::land_with(&p.repo(), "feat", "main", &LAND, &HostCheck).unwrap_err();
    assert!(
        matches!(refused, SharpError::MergeRefused { .. }),
        "{refused}"
    );
    assert_eq!(p.tip(MAIN), main);
}

/// The defeat run of the guard, kept as a test: with no guard the same push lands code the gate refuses.
#[test]
fn without_the_guard_the_forged_gate_lands_and_the_check_says_so() {
    let p = Pushed::new(&[("flag", "good\n"), (".sharp/policy.toml", POLICY)]);
    let unready = forge::require_plain_push_merge(&p.bare()).unwrap_err();
    assert_eq!(
        unready,
        ForgeError::Unsupported(ForgeUnsupported::PushMayWriteSharpRefs)
    );
    assert!(forge_a_passed_gate(&p).status.success());
    land::land_with(&p.repo(), "feat", "main", &LAND, &HostCheck).unwrap();
    assert_eq!(p.show("main", "flag"), "bad\n");

    // Too late to close it: the refs are there, and nobody can say who wrote them.
    let late = forge::prepare_plain_push(&p.bare()).unwrap_err();
    assert!(
        matches!(
            late,
            ForgeError::Unsupported(ForgeUnsupported::SharpRefsBeforeGuard(_))
        ),
        "{late}"
    );
    assert!(forge::require_plain_push_merge(&p.bare()).is_err());
}

/// A footprint note adds reads and resources. It cannot hide a write, so the incremental gate still runs.
#[test]
fn a_footprint_note_cannot_hide_a_write() {
    let p = ready(&[("a.txt", TEXT)]);
    let feat = pushed::oid(&p.branch("feat", "main", &[("a.txt", "x\n")]));
    let repo = p.repo();
    let lie = br#"{"writes":["z.txt"],"reads":["r.txt"],"resources":[]}"#;
    sharp::gitlib::notes_set(&repo, sharp::changeset::FOOTPRINT_NOTES, feat, lie).unwrap();
    let fp = sharp::changeset::footprint_of(&repo, feat).unwrap();
    assert_eq!(fp.writes, ["a.txt", "z.txt"]);
    assert_eq!(fp.reads, ["r.txt"]);
}

#[test]
fn the_guard_holds_beside_other_settings_and_a_value_that_reopens_it_is_seen() {
    let p = Pushed::new(&[("a.txt", TEXT)]);
    let set = |key: &str, value: &str| {
        git(&p.bare(), &["config", "--add", key, value]);
    };
    set("receive.maxInputSize", "123456789");
    set("receive.hideRefs", "refs/pull");
    forge::prepare_plain_push(&p.bare()).unwrap();
    forge::prepare_plain_push(&p.bare()).unwrap();
    assert_eq!(
        git(&p.bare(), &["config", "receive.maxInputSize"]),
        "123456789"
    );
    let hidden = git(&p.bare(), &["config", "--get-all", "receive.hideRefs"]);
    assert_eq!(hidden, "refs/pull\nrefs/sharp\nrefs/notes/sharp");
    // An ordinary branch and an ordinary note still go in.
    p.branch("feat", "main", &[("a.txt", "x\n")]);
    git(&p.work(), &["notes", "add", "-m", "mine", "HEAD"]);
    git(&p.work(), &["push", "-q", "origin", "refs/notes/commits"]);

    set("transfer.hideRefs", "!refs/sharp");
    assert!(forge::require_plain_push_merge(&p.bare()).is_err());
}

#[test]
fn only_sharps_own_refs_are_sharp_refs() {
    for name in ["refs/sharp/ops", "refs/notes/sharp/conflict", "refs/sharp"] {
        assert!(forge::is_sharp_ref(name), "{name}");
    }
    for name in [
        "refs/heads/sharp/x",
        "refs/sharpen",
        "refs/notes/sharpest",
        "refs/notes/commits",
    ] {
        assert!(!forge::is_sharp_ref(name), "{name}");
    }
}
