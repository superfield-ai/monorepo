//! `fctl claim` and `fctl release-claim`, seen from outside the process.
//!
//! Two of this feature's five criteria are about things a unit test through
//! `execute_command` cannot see. The refusal has to *name* the holder and say
//! how much of the lease is left, and "silently did nothing" is
//! indistinguishable from "refused with a reason" to a test that only reads
//! the outcome. And the claim has to land in the store the operator was
//! hand-editing — `<store>.git/forgectl/derived.json` — which only a real
//! save writes.
//!
//! The last one runs a real `git worktree`. `worktree-status` reads the
//! process's own working directory through `git worktree list`, so there is no
//! way to hand it a fixture: the worktree has to exist.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A scratch root nothing else will touch.
///
/// Pid-stamped for the reason the sibling test files are: several test
/// binaries run at once, and a fixed path under the shared temp directory is
/// how tests in this repo have collided before.
fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "forgectl-claim-release-{}-{}",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// Run `fctl --db <store> <args…>` as `agent`, standing in `cwd`.
///
/// `--db` is never omitted and `$FORGECTL_AGENT` is never inherited: the
/// default store is this project's own live plan, and the ambient agent name
/// is what these tests are varying.
fn fctl_as(cwd: &Path, store: &Path, agent: Option<&str>, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_fctl"));
    cmd.current_dir(cwd)
        .arg("--db")
        .arg(store)
        .args(args)
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT");
    if let Some(agent) = agent {
        cmd.env("FORGECTL_AGENT", agent);
    }
    cmd.output().expect("the fctl binary must be runnable")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A store with two features, neither in any group — which is where every
/// newly added feature starts, and the position all three of the features
/// worked in parallel on 2026-08-24 were in.
fn store_with_two_loose_features(name: &str) -> (PathBuf, PathBuf) {
    let root = scratch(name);
    let store = root.join("proj.plan");
    for (id, problem) in [("aa", "the first thing"), ("bb", "the second thing")] {
        let out = fctl_as(
            &root,
            &store,
            None,
            &[
                "add-feature",
                id,
                problem,
                &format!("feature/{}", id),
                "--risk",
                "3",
            ],
        );
        assert!(out.status.success(), "add-feature failed: {}", stdout(&out));
    }
    (root, store)
}

/// The node-local sidecar the operator was hand-editing before this command
/// existed. Claims are derived state and never reach a plan file, so this is
/// the only place a claim can be read back off disk.
fn derived_json(store: &Path) -> String {
    let path = store
        .with_file_name(format!(
            "{}.git",
            store.file_name().unwrap().to_string_lossy()
        ))
        .join("forgectl/derived.json");
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("no derived sidecar at {}: {}", path.display(), e))
}

/// Criterion 2, end to end. `select-next`/`select-batch` take no id and would
/// have handed out `aa`; the point of this command is that the operator gets
/// `bb` because they asked for `bb`, and that the record lands in the sidecar
/// they were otherwise editing by hand.
#[test]
fn claim_records_the_feature_named_by_id_in_the_store() {
    let (root, store) = store_with_two_loose_features("claim-by-id");

    let next = stdout(&fctl_as(&root, &store, Some("agent-1"), &["select-next"]));
    assert!(
        next.contains("Next: aa"),
        "fixture assumption: the selectors prefer aa: {}",
        next
    );

    let out = fctl_as(&root, &store, Some("agent-1"), &["claim", "bb"]);
    assert!(out.status.success(), "{}", stdout(&out));
    assert!(
        stdout(&out).contains("Claimed bb for agent-1"),
        "the claim was not confirmed: {}",
        stdout(&out)
    );

    let shown = stdout(&fctl_as(
        &root,
        &store,
        Some("agent-1"),
        &["show-feature", "bb"],
    ));
    assert!(
        shown.contains("Claim: claimed by agent-1"),
        "the claim did not reach the ledger: {}",
        shown
    );
    let sidecar = derived_json(&store);
    assert!(
        sidecar.contains("\"claimed_by\": \"agent-1\""),
        "the claim did not reach the derived sidecar: {}",
        sidecar
    );

    let untouched = stdout(&fctl_as(
        &root,
        &store,
        Some("agent-1"),
        &["show-feature", "aa"],
    ));
    assert!(
        !untouched.contains("claimed by"),
        "claiming bb disturbed the feature the selectors preferred: {}",
        untouched
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Criterion 1, end to end, as a two-phase assertion: `bb` is held, and then
/// it is not — with no merge and no four-hour wait in between.
#[test]
fn release_claim_gives_a_live_claim_back() {
    let (root, store) = store_with_two_loose_features("release");

    fctl_as(&root, &store, Some("agent-1"), &["claim", "bb"]);
    let held = stdout(&fctl_as(
        &root,
        &store,
        Some("agent-2"),
        &["show-feature", "bb"],
    ));
    assert!(
        held.contains("Claim: claimed by agent-1"),
        "nothing was holding bb to begin with: {}",
        held
    );

    let out = fctl_as(&root, &store, Some("agent-1"), &["release-claim", "bb"]);
    assert!(out.status.success(), "{}", stdout(&out));
    assert!(
        stdout(&out).contains("Released the claim agent-1 held on bb"),
        "the release was not confirmed: {}",
        stdout(&out)
    );

    let freed = stdout(&fctl_as(
        &root,
        &store,
        Some("agent-2"),
        &["show-feature", "bb"],
    ));
    assert!(
        !freed.contains("claimed by agent-1"),
        "the claim outlived its release: {}",
        freed
    );
    // The other half of "released": the next caller can actually take it.
    let taken = fctl_as(&root, &store, Some("agent-2"), &["claim", "bb"]);
    assert!(
        taken.status.success(),
        "a released feature still refused the next caller: {}",
        stdout(&taken)
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Criterion 3. The refusal is only useful if it says who to wait for and how
/// long, so both halves are asserted, along with exit 6 — the code that means
/// the command checked, refused, and wrote nothing.
#[test]
fn claiming_what_another_session_holds_names_the_holder_and_the_time_left() {
    let (root, store) = store_with_two_loose_features("contended");

    fctl_as(&root, &store, Some("agent-1"), &["claim", "bb"]);

    let out = fctl_as(&root, &store, Some("agent-2"), &["claim", "bb"]);
    let said = stdout(&out);
    assert_eq!(out.status.code(), Some(6), "{}", said);
    assert!(
        said.contains("claimed by agent-1"),
        "the refusal does not say who holds it: {}",
        said
    );
    // The remaining lease is asserted as a real duration, not merely as the
    // phrase around it. The claim was taken a second ago against a four-hour
    // lease, so the honest answer is `4.0h` (`3.9h` if this test is having a
    // very slow day) — and a fallback that printed `0s` would satisfy the
    // sentence while telling the operator to give up and wait for nothing.
    assert!(
        said.contains("h of the lease still to run"),
        "the refusal does not say how long is left: {}",
        said
    );
    assert!(
        !said.contains("0s of the lease"),
        "the refusal reports a lease with no time left on a claim taken a second ago: {}",
        said
    );
    assert!(
        said.contains("release-claim bb"),
        "the refusal does not say what would free it: {}",
        said
    );

    let still = stdout(&fctl_as(
        &root,
        &store,
        Some("agent-1"),
        &["show-feature", "bb"],
    ));
    assert!(
        still.contains("Claim: claimed by agent-1"),
        "the refused caller took the feature anyway: {}",
        still
    );

    // The same protection over releasing: agent-2 must not be able to hand
    // agent-1's live feature to itself the long way round.
    let out = fctl_as(&root, &store, Some("agent-2"), &["release-claim", "bb"]);
    assert_eq!(out.status.code(), Some(6), "{}", stdout(&out));
    assert!(
        stdout(&out).contains("--force"),
        "the refusal does not name the way through: {}",
        stdout(&out)
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Criterion 4. `show-plan` is the view an agent is told to read first, and an
/// ungrouped feature appeared in it only through READY NOW — which filters out
/// anything another caller holds. So a claimed ungrouped feature was named in
/// no section at all, and the plan view could not tell a second session that
/// somebody was already working the feature it was about to start.
#[test]
fn show_plan_renders_an_ungrouped_features_claim() {
    let (root, store) = store_with_two_loose_features("show-plan");

    let before = stdout(&fctl_as(&root, &store, Some("agent-2"), &["show-plan"]));
    assert!(
        !before.contains("claimed by"),
        "nothing should be held yet: {}",
        before
    );

    fctl_as(&root, &store, Some("agent-1"), &["claim", "bb"]);

    let after = stdout(&fctl_as(&root, &store, Some("agent-2"), &["show-plan"]));
    assert!(
        after.contains("claimed by agent-1"),
        "show-plan hides who holds an ungrouped feature: {}",
        after
    );
    let held_line = after
        .lines()
        .find(|l| l.contains("claimed by agent-1"))
        .unwrap_or_default();
    assert!(
        held_line.contains("bb"),
        "the claim is printed against no feature: {}",
        after
    );
    assert!(
        !after.contains("READY NOW (2)"),
        "fixture assumption: a feature agent-1 holds is not offered to agent-2: {}",
        after
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Criterion 5, with a real worktree, because `worktree-status` reads git in
/// the process's own directory and cannot be handed a fixture.
///
/// Two-phase, and the first phase is the one that matters: a worktree exists,
/// nobody has claimed the feature, and that is the state the operator hit on
/// 2026-08-24 without any single command being able to show it. It also pins
/// the operator's ruling from that day — `ensure-worktree` is a git operation
/// and takes no claim — since a worktree that claimed on creation would make
/// the first assertion impossible.
#[test]
fn worktree_status_names_the_claim_state_of_each_worktrees_feature() {
    let root = scratch("worktree-status");
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let script = "git init -q -b main . && git config user.email t@example.com && \
                  git config user.name t && echo seed > seed.txt && git add . && \
                  git commit -qm init";
    let out = Command::new("sh")
        .args(["-c", script])
        .current_dir(&repo)
        .output()
        .expect("failed to run shell");
    assert!(
        out.status.success(),
        "repo setup failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let store = root.join("proj.plan");
    let added = fctl_as(
        &repo,
        &store,
        None,
        &[
            "add-feature",
            "aa",
            "the first thing",
            "feature/aa",
            "--risk",
            "3",
        ],
    );
    assert!(added.status.success(), "{}", stdout(&added));

    let made = fctl_as(&repo, &store, Some("agent-1"), &["ensure-worktree", "aa"]);
    assert!(made.status.success(), "{}", stdout(&made));

    let before = stdout(&fctl_as(
        &repo,
        &store,
        Some("agent-1"),
        &["worktree-status"],
    ));
    let row = before
        .lines()
        .find(|l| l.contains("[aa]"))
        .unwrap_or_else(|| panic!("no row for aa: {}", before))
        .to_string();
    assert!(
        row.contains("UNCLAIMED"),
        "a worktree nobody claimed reads as though it were fine: {}",
        row
    );

    fctl_as(&repo, &store, Some("agent-1"), &["claim", "aa"]);

    let after = stdout(&fctl_as(
        &repo,
        &store,
        Some("agent-1"),
        &["worktree-status"],
    ));
    let row = after
        .lines()
        .find(|l| l.contains("[aa]"))
        .unwrap_or_else(|| panic!("no row for aa: {}", after))
        .to_string();
    assert!(
        row.contains("claimed by agent-1"),
        "the worktree's row does not name the holder: {}",
        row
    );
    assert!(
        !row.contains("UNCLAIMED"),
        "the two states read alike: {}",
        row
    );

    let _ = std::fs::remove_dir_all(&root);
}
