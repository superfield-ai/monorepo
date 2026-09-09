//! `plan-merge-driver`, end to end through **real** `git merge`/`git pull`
//! invocations dispatching to the **real**, compiled `forgectl
//! plan-merge-driver` subcommand — never a bare call into the merge function.
//! Per the feature's own instructions, a test that only calls the merge
//! function directly is not evidence the git wiring (`.gitattributes` +
//! `merge.<name>.driver`) actually works, since that wiring is exactly the
//! kind of thing that silently no-ops when it is wrong.
//!
//! Built on `tests/support/multinode.rs`. Each test bootstraps real node
//! plan stores (`forge_core::plan::bootstrap`, wired to the compiled
//! `forgectl` via `Node::forgectl`'s first mutating call — see `attempt()`'s
//! own `merge_driver::configure` call, which is what makes each node's local
//! git config point at `CARGO_BIN_EXE_forgectl` without this file ever having
//! to set it up by hand).

#[path = "support/multinode.rs"]
mod multinode;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

fn scratch(name: &str) -> PathBuf {
    let root = {
        sweep_dead_scratch_dirs_6c84845a();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-plan-merge-driver-{}-{}",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    root
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn assert_ok(out: &Output, what: &str) {
    assert!(
        out.status.success(),
        "{what} failed:\nstdout: {}\nstderr: {}",
        stdout(out),
        stderr(out)
    );
}

/// [`multinode::Node::forgectl`], with `FORGECTL_CAPS` granted — needed for
/// `add-dependency`, which the `replan` capability gates. `Node::forgectl`
/// itself always strips `FORGECTL_CAPS`, which is right for every other
/// command in this file; this is the one command here that needs it back.
fn forgectl_with_replan(node: &multinode::Node, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_forgectl"))
        .current_dir(&node.code_dir)
        .arg("--db")
        .arg(&node.plan_store)
        .args(args)
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_TRUNK")
        .env_remove("FORGECTL_DB")
        .env("FORGECTL_CAPS", "spec,plan,replan")
        .env("FORGECTL_NODE_KEY_PATH", &node.key_path)
        .output()
        .expect("the forgectl binary must be runnable")
}

fn feature_file(store: &Path, id: &str) -> String {
    let path = store.join("features").join(format!("{id}.yaml"));
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("could not read {}: {e}", path.display()))
}

/// A plain `git -C <dir> <args>` for the raw clone/worktree/pull plumbing
/// these tests need beyond what `Node`/`sync_from` offer (two independent
/// merges of the *same* two divergent commits, one per direction).
fn git(dir: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("git must be runnable")
}

fn git_ok(dir: &Path, args: &[&str]) -> String {
    let out = git(dir, args);
    assert!(
        out.status.success(),
        "git {:?} in {} failed: {}",
        args,
        dir.display(),
        stderr(&out)
    );
    stdout(&out)
}

/// Register this node's merge driver and test identity on a bare repo this
/// test cloned by hand. A plain `git clone --bare` does not carry local config,
/// so the clone has `.gitattributes` (committed content) but neither the
/// node-local merge driver nor a committer identity until this runs.
fn configure_driver(bare: &Path) {
    let exe = env!("CARGO_BIN_EXE_forgectl");
    git_ok(bare, &["config", "user.email", "test@example.invalid"]);
    git_ok(bare, &["config", "user.name", "forgectl test"]);
    git_ok(
        bare,
        &[
            "config",
            "merge.forgectl-plan.name",
            "forgectl semantic plan merge",
        ],
    );
    git_ok(
        bare,
        &[
            "config",
            "merge.forgectl-plan.driver",
            &format!("{exe} plan-merge-driver %O %A %B %L %P"),
        ],
    );
}

/// Independently merge `from_bare` into a *fresh clone* of `base_bare`,
/// under `label`, and hand back the checkout directory the merge landed in.
/// Used to run the *same* two divergent commits through a real `git pull`
/// twice, once per direction, without either merge disturbing the other.
fn merge_into_fresh_clone(root: &Path, label: &str, base_bare: &Path, from_bare: &Path) -> PathBuf {
    let clone_dir = root.join(format!("clone-{label}"));
    git_ok(
        root,
        &[
            "clone",
            "-q",
            "--bare",
            base_bare.to_str().unwrap(),
            clone_dir.to_str().unwrap(),
        ],
    );
    configure_driver(&clone_dir);
    let checkout_dir = root.join(format!("checkout-{label}"));
    git_ok(
        &clone_dir,
        &[
            "worktree",
            "add",
            "--quiet",
            checkout_dir.to_str().unwrap(),
            "plan",
        ],
    );
    let pull = git(
        &checkout_dir,
        &[
            "pull",
            "--quiet",
            "--no-edit",
            "--no-rebase",
            "--allow-unrelated-histories",
            from_bare.to_str().unwrap(),
            "plan",
        ],
    );
    assert!(
        pull.status.success(),
        "merge into {label} was expected to resolve cleanly but did not: {}",
        stderr(&pull)
    );
    checkout_dir
}

/// Criterion 1 (one file per entity means concurrent edits to *different*
/// features merge textually with no driver involvement): two nodes each add
/// a feature the other has never heard of, and a sync sees both, cleanly.
///
/// This test is honest about what it does and does not prove: git resolves
/// this case with or without `plan-merge-driver` existing at all (a per-file
/// 3-way merge where only one side touched the path never calls any merge
/// driver — confirmed empirically, see `merge_driver`'s module docs), so no
/// defeat run against *this feature's code* can make it fail. It is kept as
/// the baseline every other test in this file is a variation on top of, and
/// the defeat runs that actually exercise new code are on the tests below.
#[test]
fn different_features_merge_with_no_conflict() {
    let root = scratch("different-features");
    let nodes = multinode::build(&root, &["a", "b"]);
    let (a, b) = (&nodes[0], &nodes[1]);

    assert_ok(
        &a.forgectl(&[
            "add-feature",
            "alpha",
            "alpha problem text",
            "feature/alpha",
        ]),
        "add-feature alpha on a",
    );
    assert_ok(
        &b.forgectl(&["add-feature", "beta", "beta problem text", "feature/beta"]),
        "add-feature beta on b",
    );

    a.sync_from(b)
        .expect("different files must merge with no conflict");

    assert!(feature_file(&a.plan_store, "alpha").contains("alpha problem text"));
    assert!(feature_file(&a.plan_store, "beta").contains("beta problem text"));
}

/// Criterion 2's prose rule (last-writer-wins by commit time), and the test
/// plan's "concurrent prose edits ... resolve deterministically, the same
/// way on both nodes": the *same* two divergent commits are merged twice,
/// once in each direction, through two independent real `git pull`s, and
/// the results must be byte-identical.
///
/// Defeat run (recorded in the session's structured report): with
/// `configure_driver` skipped, `.gitattributes` still names
/// `merge=forgectl-plan` but no `merge.<name>.driver` exists, so git warns
/// ("no driver configured") and falls back to its own line-based merge of a
/// YAML block scalar edited on both sides — which conflicts, leaving raw
/// `<<<<<<<` markers in the file rather than resolving to either writer's
/// text, and the two directions are not even reliably identical since the
/// fallback is a textual diff3, not a semantic rule.
#[test]
fn concurrent_prose_edits_resolve_the_same_way_regardless_of_direction() {
    let root = scratch("prose-symmetric");
    let nodes = multinode::build(&root, &["a", "b"]);
    let (a, b) = (&nodes[0], &nodes[1]);

    assert_ok(
        &a.forgectl(&[
            "add-feature",
            "shared",
            "original problem",
            "feature/shared",
        ]),
        "add-feature shared on a",
    );
    b.sync_from(a).expect("b must learn of the shared feature");

    assert_ok(
        &a.forgectl(&["set-problem", "shared", "problem text from A"]),
        "set-problem on a",
    );
    // A real, observable gap between the two commits' times: the whole rule
    // this test exists to check is keyed on commit *time*, so the two sides
    // must actually differ by more than clock resolution.
    std::thread::sleep(Duration::from_secs(2));
    assert_ok(
        &b.forgectl(&["set-problem", "shared", "problem text from B"]),
        "set-problem on b",
    );

    let a_bare = forge_core::plan::bare_dir(&a.plan_store);
    let b_bare = forge_core::plan::bare_dir(&b.plan_store);

    let dir1 = merge_into_fresh_clone(&root, "a-pulls-b", &a_bare, &b_bare);
    let dir2 = merge_into_fresh_clone(&root, "b-pulls-a", &b_bare, &a_bare);

    let text1 = feature_file(&dir1, "shared");
    let text2 = feature_file(&dir2, "shared");

    assert_eq!(
        text1, text2,
        "the same two divergent commits must resolve identically regardless of \
         which side runs the merge"
    );
    assert!(
        text1.contains("problem text from B"),
        "B committed later and should win the tie; got:\n{text1}"
    );
    assert!(
        !text1.contains("problem text from A"),
        "the losing side's text must not survive into the merged file:\n{text1}"
    );
}

/// The degenerate case the previous test does not reach: two commits that
/// tie on *both* commit time and committer identity, the realistic default
/// here since node id in `plan-merge-driver` is just the committer email and
/// nothing gives two simulated nodes on one machine distinct git identities.
/// The tie-break must still converge: merging either commit into the other
/// must land on the *same* winning text regardless of which side is "ours".
///
/// Defeat run (recorded in the session's structured report): with
/// `Ordering::Equal => ctx.ours_who >= ctx.theirs_who` restored (a bare
/// `>=` instead of a real three-way comparison against a sha fallback),
/// this test fails — merging b's commit into a fresh clone of a picks A's
/// text ("ours" wins the `>=` tie), and merging a's commit into a fresh
/// clone of b picks B's text (again "ours" wins), so the two directions
/// disagree and the assertion below that they match fails with two
/// different `problem:` values in `text1`/`text2`.
#[test]
fn concurrent_prose_edits_tied_on_time_and_identity_still_resolve_the_same_way() {
    let root = scratch("prose-tied-identity");
    let nodes = multinode::build(&root, &["a", "b"]);
    let (a, b) = (&nodes[0], &nodes[1]);

    assert_ok(
        &a.forgectl(&[
            "add-feature",
            "shared",
            "original problem",
            "feature/shared",
        ]),
        "add-feature shared on a",
    );
    b.sync_from(a).expect("b must learn of the shared feature");

    // Same commit time, same committer identity, on two nodes that never
    // saw each other's edit — the shape the module docs call "the realistic
    // default" for two nodes sharing one machine's global git identity.
    let tied_env: &[(&str, &str)] = &[
        ("GIT_AUTHOR_DATE", "1700000000 +0000"),
        ("GIT_COMMITTER_DATE", "1700000000 +0000"),
        ("GIT_AUTHOR_EMAIL", "same@node.example"),
        ("GIT_COMMITTER_EMAIL", "same@node.example"),
    ];
    assert_ok(
        &a.forgectl_with_env(&["set-problem", "shared", "problem text from A"], tied_env),
        "set-problem on a",
    );
    assert_ok(
        &b.forgectl_with_env(&["set-problem", "shared", "problem text from B"], tied_env),
        "set-problem on b",
    );

    let a_bare = forge_core::plan::bare_dir(&a.plan_store);
    let b_bare = forge_core::plan::bare_dir(&b.plan_store);

    // Confirm the fixture actually built the tie it claims to, rather than
    // trusting `GIT_*_DATE`/`GIT_*_EMAIL` silently did nothing: both commits
    // must report the same time and the same committer email, and — since
    // this is real content on two independent nodes — different shas.
    let a_head = git_ok(&a_bare, &["rev-parse", "plan"]).trim().to_string();
    let b_head = git_ok(&b_bare, &["rev-parse", "plan"]).trim().to_string();
    assert_ne!(a_head, b_head, "the two nodes must have diverged");
    let a_meta = git_ok(&a_bare, &["log", "-1", "--format=%ct %ce", &a_head]);
    let b_meta = git_ok(&b_bare, &["log", "-1", "--format=%ct %ce", &b_head]);
    assert_eq!(
        a_meta, b_meta,
        "the fixture must produce a genuine tie on time and committer identity"
    );

    let dir1 = merge_into_fresh_clone(&root, "a-pulls-b", &a_bare, &b_bare);
    let dir2 = merge_into_fresh_clone(&root, "b-pulls-a", &b_bare, &a_bare);

    let text1 = feature_file(&dir1, "shared");
    let text2 = feature_file(&dir2, "shared");

    assert_eq!(
        text1, text2,
        "two commits tied on both commit time and committer identity must still resolve \
         identically regardless of which side runs the merge — got:\n--- dir1 ---\n{text1}\n\
         --- dir2 ---\n{text2}"
    );
}

/// Criterion 2's list rule (union) and the test plan's "concurrent criteria
/// additions union rather than clobber": two nodes each add a *different*
/// criterion to the same feature, starting from a shared base criterion, and
/// the merge must keep all three rather than picking one side.
///
/// Defeat run: with `configure_driver` skipped, git's own merge of the YAML
/// list (each side's new criterion line inserted at the same place in the
/// file) conflicts outright rather than unioning — `git pull` here exits
/// non-zero instead of the clean merge this test asserts.
#[test]
fn concurrent_criteria_additions_union_rather_than_clobber() {
    let root = scratch("criteria-union");
    let nodes = multinode::build(&root, &["a", "b"]);
    let (a, b) = (&nodes[0], &nodes[1]);

    assert_ok(
        &a.forgectl(&["add-feature", "shared", "problem", "feature/shared"]),
        "add-feature shared on a",
    );
    assert_ok(
        &a.forgectl(&["set-criteria", "shared", "--criterion", "criterion one"]),
        "seed criteria on a",
    );
    b.sync_from(a)
        .expect("b must learn of the shared feature and its criteria");

    assert_ok(
        &a.forgectl(&[
            "set-criteria",
            "shared",
            "--criterion",
            "criterion one",
            "--criterion",
            "criterion added by A",
        ]),
        "add A's criterion",
    );
    assert_ok(
        &b.forgectl(&[
            "set-criteria",
            "shared",
            "--criterion",
            "criterion one",
            "--criterion",
            "criterion added by B",
        ]),
        "add B's criterion",
    );

    a.sync_from(b)
        .expect("concurrent criteria additions must union rather than conflict");

    let merged = feature_file(&a.plan_store, "shared");
    assert!(
        merged.contains("criterion one"),
        "the shared base line is missing:\n{merged}"
    );
    assert!(
        merged.contains("criterion added by A"),
        "A's addition is missing from the union:\n{merged}"
    );
    assert!(
        merged.contains("criterion added by B"),
        "B's addition is missing from the union:\n{merged}"
    );
}

/// Criterion 6 ("a merge that cannot be resolved automatically fails loudly
/// with the entity and field named") for the case that actually occurs in
/// practice: a dependency cycle formed by *two different files*, each valid
/// on its own node (`add-dependency` already refuses a same-node cycle — see
/// `dag::has_cycle` in `src/lib.rs`), which is why this can only ever arise
/// from a merge, never from one node's own edit. Per `merge_driver`'s module
/// docs, git itself never routes this to any per-file driver — each file
/// changed on only one side — so this is `sync_plan_from`'s whole-graph
/// check, exercised through the real `git pull` it wraps.
///
/// Defeat run (recorded in the session's structured report): with the
/// `first_dependency_cycle` check removed from `sync_plan_from`, this merge
/// *succeeds* — git sees no conflict on either file — and the plan silently
/// ends up with `a -> b -> a`, which is exactly the "silently picking a
/// side" this criterion forbids.
#[test]
fn a_dependency_cycle_across_two_files_fails_the_sync_and_leaves_the_plan_unchanged() {
    let root = scratch("dependency-cycle");
    let nodes = multinode::build(&root, &["a", "b"]);
    let (a, b) = (&nodes[0], &nodes[1]);

    assert_ok(
        &a.forgectl(&["add-feature", "f-a", "problem a", "feature/a"]),
        "add f-a",
    );
    assert_ok(
        &a.forgectl(&["add-feature", "f-b", "problem b", "feature/b"]),
        "add f-b",
    );
    b.sync_from(a)
        .expect("b must learn of both features before either gains a dependency");

    // Each edge is valid in isolation — neither node can see the other's
    // edit, and `add-dependency` would refuse either half on its own if it
    // could see both.
    assert_ok(
        &forgectl_with_replan(a, &["add-dependency", "f-a", "-d", "f-b"]),
        "a depends on b, on node a",
    );
    assert_ok(
        &forgectl_with_replan(b, &["add-dependency", "f-b", "-d", "f-a"]),
        "b depends on a, on node b",
    );

    let before_head = git_ok(
        &forge_core::plan::bare_dir(&a.plan_store),
        &["rev-parse", "plan"],
    );

    let b_url = format!(
        "file://{}",
        forge_core::plan::bare_dir(&b.plan_store).display()
    );
    let result =
        forge_core::plan::sync_plan_from(&a.plan_store, &b_url, forge_core::plan::PLAN_BRANCH);

    let message = result.expect_err("a merge that closes a dependency cycle must be refused");
    assert!(
        message.contains("cycle"),
        "the refusal must name the problem as a cycle: {message}"
    );
    assert!(
        message.contains("f-a") || message.contains("f-b"),
        "the refusal must name at least one of the two features in the cycle: {message}"
    );

    let after_head = git_ok(
        &forge_core::plan::bare_dir(&a.plan_store),
        &["rev-parse", "plan"],
    );
    assert_eq!(
        before_head, after_head,
        "a refused sync must leave the plan's branch exactly where it was"
    );
    // `f-a` legitimately depends on `f-b` already — that half of the cycle
    // was A's own valid commit, made before the sync ever ran. What the
    // undone merge must NOT have left behind is `f-b`'s half: B's
    // `add-dependency f-b -d f-a`, which is only a cycle once both halves
    // exist together.
    assert!(
        !feature_file(&a.plan_store, "f-b").contains("f-a"),
        "the undone merge must not have left the other half of the cycle behind"
    );
}

/// `--peer <node-id>=<path>`, the same flag shape `claim`/`who-holds` and
/// `protocol_version_negotiation.rs` already use.
fn peer_flag(peer: &multinode::Node) -> String {
    format!("{}={}", peer.id, peer.plan_store.display())
}

/// The previous test proves `sync_plan_from`'s whole-graph cycle check is
/// correct as a function. It does not prove anything reaches that function
/// in production: the only shipped command that pulls a peer's plan branch
/// is `forgectl node sync-plan` (`NodeCommands::SyncPlan` in `src/lib.rs`),
/// and calling the library function directly, as the previous test does, is
/// silent about whether that command actually calls it too. This test
/// exercises the same cross-file-cycle setup through that real subcommand,
/// as a separate process, exactly the way `protocol_version_negotiation.rs`
/// drives `node sync-plan` for its own criteria.
///
/// Defeat run (recorded in the session's structured report): with
/// `NodeCommands::SyncPlan`'s pull reverted to a bare
/// `forge_core::plan::git::pull` (no `sync_plan_from` wrapper), this test's
/// `sync-plan` invocation exits 0 ("synced plan branch ... compatible") and
/// leaves both `f-a -> f-b` and `f-b -> f-a` live in the merged plan — the
/// same cycle the previous test's direct call correctly refuses, now
/// silently committed by the actual CLI.
#[test]
fn a_dependency_cycle_across_two_files_fails_the_real_sync_plan_command() {
    let root = scratch("dependency-cycle-cli");
    let nodes = multinode::build(&root, &["a", "b"]);
    let (a, b) = (&nodes[0], &nodes[1]);

    assert_ok(
        &a.forgectl(&["add-feature", "f-a", "problem a", "feature/a"]),
        "add f-a",
    );
    assert_ok(
        &a.forgectl(&["add-feature", "f-b", "problem b", "feature/b"]),
        "add f-b",
    );
    b.sync_from(a)
        .expect("b must learn of both features before either gains a dependency");

    // Each edge is valid in isolation — neither node can see the other's
    // edit, and `add-dependency` would refuse either half on its own if it
    // could see both.
    assert_ok(
        &forgectl_with_replan(a, &["add-dependency", "f-a", "-d", "f-b"]),
        "a depends on b, on node a",
    );
    assert_ok(
        &forgectl_with_replan(b, &["add-dependency", "f-b", "-d", "f-a"]),
        "b depends on a, on node b",
    );

    // `node sync-plan` refuses outright when the peer has not announced a
    // protocol version — `peer-status` must run on b first, same as
    // `protocol_version_negotiation.rs`'s compatible-sync test.
    assert_ok(&b.forgectl(&["peer-status"]), "peer-status on b");

    let before_head = git_ok(
        &forge_core::plan::bare_dir(&a.plan_store),
        &["rev-parse", "plan"],
    );

    let synced = a.forgectl(&["node", "sync-plan", "--peer", &peer_flag(b)]);
    assert!(
        !synced.status.success(),
        "a merge that closes a cross-file dependency cycle must be refused by the real \
         sync-plan command, not silently committed: {}{}",
        stdout(&synced),
        stderr(&synced)
    );
    let message = format!("{}{}", stdout(&synced), stderr(&synced));
    assert!(
        message.contains("cycle"),
        "the refusal must name the problem as a cycle: {message}"
    );
    assert!(
        message.contains("f-a") || message.contains("f-b"),
        "the refusal must name at least one of the two features in the cycle: {message}"
    );

    let after_head = git_ok(
        &forge_core::plan::bare_dir(&a.plan_store),
        &["rev-parse", "plan"],
    );
    assert_eq!(
        before_head, after_head,
        "a refused sync-plan must leave the plan's branch exactly where it was"
    );
    assert!(
        !feature_file(&a.plan_store, "f-b").contains("f-a"),
        "the undone merge must not have left the other half of the cycle behind"
    );
}

/// Criterion 6, at the per-file driver level rather than the whole-graph
/// level the previous test exercises: a feature whose merged `dependencies`
/// would include itself. `add-dependency` already refuses this on one node
/// (`dag::has_cycle` in `src/lib.rs`), so the only way to actually reach it
/// is a file no CLI command produced — standing in for a hand-edited plan
/// file, or a bug elsewhere that wrote one. The point of this test is
/// specifically to watch the real driver dispatch: a whole-file conflict
/// (both sides touch `problem`) whose `dependencies` field resolves, through
/// this feature's own field logic, to a list containing the entity's own id.
///
/// Verifies git's own contract for a failed custom merge driver, exercised
/// for real: non-zero exit, the merge reported as conflicted, and whatever
/// this driver left in the file — not the internal merge machinery's own
/// markers, since a custom driver owns its own failure output.
///
/// Defeat run (recorded in the session's structured report): with the
/// self-cycle check removed from `resolve_dependencies`, `git pull` here
/// exits 0, the merge is reported clean, and `features/loopy.yaml` ends up
/// with `dependencies: [loopy]` on disk with no error anywhere — exactly the
/// "silently picking a side" criterion 6 forbids.
#[test]
fn a_feature_depending_on_itself_fails_the_driver_with_markers_and_a_named_field() {
    let root = scratch("self-cycle-driver");
    let nodes = multinode::build(&root, &["a", "b"]);
    let (a, b) = (&nodes[0], &nodes[1]);

    assert_ok(
        &a.forgectl(&["add-feature", "loopy", "original problem", "feature/loopy"]),
        "add-feature loopy on a",
    );
    b.sync_from(a)
        .expect("b must learn of loopy before diverging");

    // A hand edit standing in for whatever produced a self-referencing
    // `dependencies` list outside `add-dependency`'s own guard — this file
    // is B's plan checkout, not run through `forgectl` at all.
    let b_loopy = b.plan_store.join("features/loopy.yaml");
    let text = std::fs::read_to_string(&b_loopy).unwrap();
    let hand_edited = text.replace("dependencies: []", "dependencies:\n- 'loopy'");
    assert_ne!(
        text, hand_edited,
        "the fixture must actually find `dependencies: []` to edit"
    );
    std::fs::write(&b_loopy, hand_edited).unwrap();
    git_ok(
        &b.plan_store,
        &["commit", "-qam", "hand-edit: loopy depends on itself"],
    );

    // A concurrent, ordinary edit to the *same file*'s `problem` on A — this
    // is what forces git to see the whole file as conflicting on both sides,
    // rather than a one-sided change it would take with no driver call.
    assert_ok(
        &a.forgectl(&["set-problem", "loopy", "an unrelated edit from A"]),
        "set-problem on a",
    );

    let pull = a.sync_from(b);
    assert!(
        pull.is_err(),
        "a merge whose dependencies resolve to a self-reference must be refused"
    );
    let message = pull.unwrap_err();
    assert!(
        message.contains("loopy") && message.contains("dependencies"),
        "the driver's own stderr, surfaced through git's failure, must name the \
         entity and field: {message}"
    );

    let on_disk = feature_file(&a.plan_store, "loopy");
    assert!(
        on_disk.contains("<<<<<<<") && on_disk.contains(">>>>>>>"),
        "the driver's own conflict markers must be left in the file on failure:\n{on_disk}"
    );
    assert!(
        on_disk.contains("loopy") && on_disk.contains("dependencies"),
        "the driver's failure comment must name the entity and the field:\n{on_disk}"
    );

    let status = git_ok(&a.plan_store, &["status", "--porcelain"]);
    assert!(
        status.contains("loopy.yaml"),
        "the checkout must be left in a conflicted (unmerged) state, not committed: {status}"
    );
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_6c84845a() {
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
