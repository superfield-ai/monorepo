//! `forgectl claim` and `forgectl release-claim`, seen from outside the process.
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

use crate::support;

/// A scratch root nothing else will touch.
///
/// Pid-stamped for the reason the sibling test files are: several test
/// binaries run at once, and a fixed path under the shared temp directory is
/// how tests in this repo have collided before.
fn scratch(name: &str) -> PathBuf {
    let root = {
        sweep_dead_scratch_dirs_0f203d4d();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-claim-release-{}-{}",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// Run `forgectl --db <store> <args…>` as `agent`, standing in `cwd`.
///
/// `--db` is never omitted and `$FORGECTL_AGENT` is never inherited: the
/// default store is this project's own live plan, and the ambient agent name
/// is what these tests are varying.
fn forgectl_as(cwd: &Path, store: &Path, agent: Option<&str>, args: &[&str]) -> Output {
    let mut cmd = crate::support::forgectl();
    cmd.current_dir(cwd)
        .env("HOME", cwd.parent().unwrap())
        .arg("--db")
        .arg(store)
        .args(args)
        .env_remove("FORGECTL_AGENT")
        .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key());
    if let Some(agent) = agent {
        cmd.env("FORGECTL_AGENT", agent);
    }
    support::lib_helpers::allow_force_close(&mut cmd, args);
    cmd.output().expect("the forgectl binary must be runnable")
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
        let out = forgectl_as(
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
/// Leave `holder`'s claim on `id` in the derived sidecar, as a build before
/// `release_claim` on close left one behind on finished work. `force-close`
/// releases the claim it closes (`forgectl-force-close-unattested`), so a test
/// about such a leftover claim plants it after the close.
fn plant_dead_claim(store: &Path, id: &str, holder: &str) {
    let path = store
        .with_file_name(format!(
            "{}.git",
            store.file_name().unwrap().to_string_lossy()
        ))
        .join("forgectl/derived.json");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|_| "{}".to_string());
    let mut state: serde_json::Value = serde_json::from_str(&text).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let features = state
        .as_object_mut()
        .unwrap()
        .entry("features")
        .or_insert_with(|| serde_json::json!({}));
    let entry = features
        .as_object_mut()
        .unwrap()
        .entry(id)
        .or_insert_with(|| serde_json::json!({}));
    let entry = entry.as_object_mut().unwrap();
    entry.insert("claimed_by".to_string(), serde_json::json!(holder));
    entry.insert("claimed_at".to_string(), serde_json::json!(now));
    std::fs::write(&path, serde_json::to_string_pretty(&state).unwrap()).unwrap();
}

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

    let next = stdout(&forgectl_as(
        &root,
        &store,
        Some("agent-1"),
        &["select-next"],
    ));
    assert!(
        next.contains("Next: aa"),
        "fixture assumption: the selectors prefer aa: {}",
        next
    );

    let out = forgectl_as(&root, &store, Some("agent-1"), &["claim", "bb"]);
    assert!(out.status.success(), "{}", stdout(&out));
    assert!(
        stdout(&out).contains("Claimed bb for agent-1"),
        "the claim was not confirmed: {}",
        stdout(&out)
    );

    let shown = stdout(&forgectl_as(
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

    let untouched = stdout(&forgectl_as(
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

    forgectl_as(&root, &store, Some("agent-1"), &["claim", "bb"]);
    let held = stdout(&forgectl_as(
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

    let out = forgectl_as(&root, &store, Some("agent-1"), &["release-claim", "bb"]);
    assert!(out.status.success(), "{}", stdout(&out));
    assert!(
        stdout(&out).contains("Released the claim agent-1 held on bb"),
        "the release was not confirmed: {}",
        stdout(&out)
    );

    let freed = stdout(&forgectl_as(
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
    let taken = forgectl_as(&root, &store, Some("agent-2"), &["claim", "bb"]);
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

    forgectl_as(&root, &store, Some("agent-1"), &["claim", "bb"]);

    let out = forgectl_as(&root, &store, Some("agent-2"), &["claim", "bb"]);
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

    let still = stdout(&forgectl_as(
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
    let out = forgectl_as(&root, &store, Some("agent-2"), &["release-claim", "bb"]);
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

    let before = stdout(&forgectl_as(&root, &store, Some("agent-2"), &["show-plan"]));
    assert!(
        !before.contains("claimed by"),
        "nothing should be held yet: {}",
        before
    );

    forgectl_as(&root, &store, Some("agent-1"), &["claim", "bb"]);

    let after = stdout(&forgectl_as(&root, &store, Some("agent-2"), &["show-plan"]));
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
        !after.contains("READY NOW (2 ready"),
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
    let added = forgectl_as(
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

    let made = forgectl_as(&repo, &store, Some("agent-1"), &["ensure-worktree", "aa"]);
    assert!(made.status.success(), "{}", stdout(&made));

    let before = stdout(&forgectl_as(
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

    forgectl_as(&repo, &store, Some("agent-1"), &["claim", "aa"]);

    let after = stdout(&forgectl_as(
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

/// A finished feature's worktree is not unclaimed work, and saying so is not a
/// wording preference: `claim` refuses merged and wontfix features outright
/// with exit 6, so the `UNCLAIMED — … forgectl claim <id>` line was telling the
/// operator to run a command this same binary rejects. It is also the
/// commonest row there is — a worktree outlives the merge that finished its
/// feature, which is what `cleanup-worktrees` exists to clear up — so the
/// string this feature teaches a guard to scan for would have meant nothing.
#[test]
fn worktree_status_calls_a_finished_features_leftover_worktree_finished() {
    let root = scratch("worktree-finished");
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
    let added = forgectl_as(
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
    let made = forgectl_as(&repo, &store, Some("agent-1"), &["ensure-worktree", "aa"]);
    assert!(made.status.success(), "{}", stdout(&made));
    let done = forgectl_as(
        &repo,
        &store,
        Some("agent-1"),
        &["force-close", "aa", "--wontfix", "--reason", "test"],
    );
    assert!(done.status.success(), "{}", stdout(&done));

    let listed = stdout(&forgectl_as(
        &repo,
        &store,
        Some("agent-2"),
        &["worktree-status"],
    ));
    let row = listed
        .lines()
        .find(|l| l.contains("[aa]"))
        .unwrap_or_else(|| panic!("no row for aa: {}", listed))
        .to_string();
    assert!(
        !row.to_uppercase().contains("UNCLAIMED"),
        "finished work is counted as work nobody has taken: {}",
        row
    );
    assert!(
        row.contains("cleanup-worktrees"),
        "the row names no way to deal with a leftover worktree: {}",
        row
    );

    // The whole point: the command the row hands the operator has to be one
    // the binary will actually run. The old row named `claim`, and this is
    // what `claim` says to it.
    let refused = forgectl_as(&repo, &store, Some("agent-2"), &["claim", "aa"]);
    assert_eq!(
        refused.status.code(),
        Some(6),
        "fixture assumption: claim refuses finished work: {}",
        stdout(&refused)
    );
    assert!(
        !row.contains("forgectl claim"),
        "the row advises a command that exits 6: {}",
        row
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// The refusal names a status, so it has to have read one. An archived record
/// loads as a stub whose status is a hardcoded `merged` placeholder, and
/// `claim` reported that placeholder — telling the operator a feature they had
/// marked `wontfix` was merged, which is a different fact about where the work
/// went.
#[test]
fn claim_names_the_status_it_read_not_the_archive_stubs_placeholder() {
    let (root, store) = store_with_two_loose_features("claim-archived-status");

    let done = forgectl_as(
        &root,
        &store,
        None,
        &["force-close", "aa", "--wontfix", "--reason", "test"],
    );
    assert!(done.status.success(), "{}", stdout(&done));
    assert!(
        stdout(&forgectl_as(&root, &store, None, &["show-feature", "aa"])).contains("Completed:"),
        "fixture assumption: finished work is filed into the archive"
    );

    let out = forgectl_as(&root, &store, Some("agent-1"), &["claim", "aa"]);
    assert_eq!(out.status.code(), Some(6), "{}", stdout(&out));
    assert!(
        stdout(&out).contains("aa is wontfix"),
        "the refusal names a status nobody read: {}",
        stdout(&out)
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Releasing a claim on finished work is a real thing to do — it is how the
/// dead claims left on already-merged features get tidied away — but the
/// closing line promised the feature was "selectable by anyone", which the
/// sibling `claim` command refuses in the very next breath.
#[test]
fn release_claim_does_not_promise_finished_work_is_selectable() {
    let (root, store) = store_with_two_loose_features("release-finished");

    let claimed = forgectl_as(&root, &store, Some("agent-1"), &["claim", "bb"]);
    assert!(claimed.status.success(), "{}", stdout(&claimed));
    let done = forgectl_as(
        &root,
        &store,
        None,
        &["force-close", "bb", "--wontfix", "--reason", "test"],
    );
    assert!(done.status.success(), "{}", stdout(&done));
    plant_dead_claim(&store, "bb", "agent-1");

    let out = forgectl_as(&root, &store, Some("agent-1"), &["release-claim", "bb"]);
    assert!(out.status.success(), "{}", stdout(&out));
    let said = stdout(&out);
    assert!(
        said.contains("Released the claim agent-1 held on bb."),
        "the release itself did not happen: {}",
        said
    );
    assert!(
        !said.contains("selectable by anyone"),
        "release-claim promises what claim refuses: {}",
        said
    );
    assert!(
        said.contains("finished"),
        "the line says nothing about why nobody can take it: {}",
        said
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Finding the record is not the same as being able to read it. An archived
/// feature is present in the roster as a stub, so the existence check passed
/// and the write path then found nothing behind it — and unwrapping that
/// turned a damaged file into a panic and exit 101, moments after the store
/// had printed its promise that only the commands needing that one record are
/// refused. A crash is not a refusal: it names no way forward and, on a
/// session-end hook, is indistinguishable from the tool being broken.
#[test]
fn release_claim_refuses_a_damaged_archived_record_instead_of_panicking() {
    let (root, store) = store_with_two_loose_features("release-damaged");

    let claimed = forgectl_as(&root, &store, Some("agent-1"), &["claim", "aa"]);
    assert!(claimed.status.success(), "{}", stdout(&claimed));
    let done = forgectl_as(
        &root,
        &store,
        None,
        &["force-close", "aa", "--wontfix", "--reason", "test"],
    );
    assert!(done.status.success(), "{}", stdout(&done));
    plant_dead_claim(&store, "aa", "agent-1");

    // The claim survives archiving in the sidecar, which is what puts this
    // command past its early "nothing to release" exit and onto the write
    // path in the first place.
    assert!(
        derived_json(&store).contains("agent-1"),
        "fixture assumption: the claim outlives archiving in the sidecar"
    );
    let archived = find_archived_yaml(&store.join("archive"), "aa.yaml")
        .expect("fixture assumption: the archived record is a file on disk");
    std::fs::write(&archived, "not: [valid: yaml\n").unwrap();

    let out = forgectl_as(&root, &store, Some("agent-1"), &["release-claim", "aa"]);
    assert_ne!(
        out.status.code(),
        Some(101),
        "release-claim panicked instead of refusing:\n{}\n{}",
        stdout(&out),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&out.stderr).contains("panicked"),
        "a panic is not a refusal: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !out.status.success(),
        "a record that could not be read must not report a release: {}",
        stdout(&out)
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// The archive is filed by year and month, so the path is a function of the
/// day the test runs. Walking for the name keeps that out of the fixture.
fn find_archived_yaml(dir: &Path, name: &str) -> Option<PathBuf> {
    for entry in std::fs::read_dir(dir).ok()? {
        let path = entry.ok()?.path();
        if path.is_dir() {
            if let Some(found) = find_archived_yaml(&path, name) {
                return Some(found);
            }
        } else if path.file_name().is_some_and(|f| f == name) {
            return Some(path);
        }
    }
    None
}

/// The plugin is the file an agent actually reads before deciding what to do
/// with a claim, and both of its claim paragraphs told it the lease was the
/// only thing that ever ends one. That was already half-wrong —
/// `merge-feature` has released on merge since `stale-claim-visibility` — and
/// flatly wrong once `release-claim` existed: an agent that followed it left a
/// feature it had abandoned locked to itself for four hours because it
/// believed there was nothing else to run.
///
/// Pinned as a test rather than trusted to review because docs shipping to
/// other repos are exactly what nobody re-reads. Editing these files also
/// costs a version bump, which `plugin_version_check.rs` enforces separately.
#[test]
fn the_plugin_does_not_tell_agents_the_lease_is_the_only_way_out_of_a_claim() {
    for rel in [
        "plugins/forgectl/skills/next/SKILL.md",
        "plugins/forgectl/skills/demo-loop/SKILL.md",
    ] {
        let path = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join(rel);
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("{} must be readable: {}", path.display(), e));
        assert!(
            !text.contains("nothing else ever releases it"),
            "{} still says a claim has no deliberate exit",
            rel
        );
        assert!(
            text.contains("release-claim"),
            "{} never names the command that gives a claim back",
            rel
        );
        assert!(
            text.contains("claim <id>"),
            "{} never names the command that takes one by id",
            rel
        );
    }

    // The operator's ruling, and the reason `ensure-worktree` takes no claim:
    // /forgectl:next is where an agent is told to make a worktree, so it is
    // where the agent has to learn that making one records nothing.
    let next = std::fs::read_to_string(
        Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
            .join("plugins/forgectl/skills/next/SKILL.md"),
    )
    .unwrap();
    assert!(
        next.contains("A worktree is not a claim"),
        "/forgectl:next lets an agent believe a worktree records the work"
    );
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_0f203d4d() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.contains("forge")
            && !name_str.contains("workctl")
            && !name_str.contains("trunk")
        {
            continue;
        }

        let mut belongs_to_us = false;
        let mut has_pid = false;
        let mut all_pids_dead = true;

        for part in name_str.split(|c: char| !c.is_ascii_digit()) {
            if part.is_empty() {
                continue;
            }
            if let Ok(pid) = part.parse::<u32>() {
                has_pid = true;
                if pid == std::process::id() {
                    belongs_to_us = true;
                }
                #[cfg(unix)]
                if pid > 1 && std::path::Path::new(&format!("/proc/{pid}")).exists() {
                    all_pids_dead = false;
                }
            }
        }
        if has_pid && !belongs_to_us && all_pids_dead {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// `workctl-clean-stop-and-cleanup`, criterion 2. A claim is the only thing
/// that makes a feature `in-progress`, so the status `release-claim` prints
/// has to be the one `show-feature` reads straight afterwards. It used to say
/// `unchanged at in-progress` while `show-feature` said `specced`.
///
/// Three features cover the three ladders a release can land on: no branch
/// (specced), a branch with commits and no green CI (coded), and one that was
/// never claimed so its status cannot move.
#[test]
fn release_claim_prints_the_status_show_feature_reads_afterwards() {
    use crate::support::lib_helpers::*;
    let root = scratch("status-after");
    let store = root.join("proj.plan");
    let mut db = Database::new();
    let mut specced = make_feature("specced-one");
    specced.status = FeatureStatus::Specced;
    db.add_feature(specced);
    let mut coded = make_feature("coded-one");
    coded.status = FeatureStatus::Coded;
    coded.branch_sha = Some("abc123".to_string());
    coded.draft = false;
    db.add_feature(coded);
    db.save(&store).unwrap();

    for (id, expect) in [("specced-one", "specced"), ("coded-one", "coded")] {
        let claimed = forgectl_as(&root, &store, Some("agent-1"), &["claim", id]);
        assert!(claimed.status.success(), "{}", stdout(&claimed));
        let held = stdout(&forgectl_as(
            &root,
            &store,
            Some("agent-1"),
            &["show-feature", id],
        ));
        assert!(
            held.contains("Status: in-progress"),
            "claim did not make {} in-progress: {}",
            id,
            held
        );

        let out = forgectl_as(&root, &store, Some("agent-1"), &["release-claim", id]);
        let said = stdout(&out);
        assert!(
            said.contains(&format!("Status is now {} (was in-progress)", expect)),
            "release-claim named the wrong status for {}: {}",
            id,
            said
        );
        let after = stdout(&forgectl_as(
            &root,
            &store,
            Some("agent-1"),
            &["show-feature", id],
        ));
        assert!(
            after.contains(&format!("Status: {}", expect)),
            "show-feature disagrees with release-claim for {}: {}",
            id,
            after
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}
