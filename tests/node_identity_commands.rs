//! `forgectl node init` / `forgectl node show`, and the identity every other command
//! acts under, seen from outside the process.
//!
//! Two things here cannot be seen by a unit test through `execute_command`.
//!
//! The `node` subcommands are a whole CLI surface whose effect is a file on
//! disk and text on stdout; nothing in-process types them. And `run` is where
//! the agent id is resolved at all — `caller_identity(&config)`, whose `id`
//! becomes the `agent` every command arm is handed — so a unit test that builds
//! its own ids proves the *claim* logic and nothing about the resolution
//! feeding it. Revert those two lines to a bare `agent_name` and only a test
//! out here notices.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A scratch root nothing else will touch.
///
/// Pid-stamped for the reason the sibling test files are: several test binaries
/// run at once, and a fixed path under the shared temp directory is how tests
/// in this repo have collided before.
fn scratch(name: &str) -> PathBuf {
    let root = {
        sweep_dead_scratch_dirs_e5384410();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-node-identity-{}-{}",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// Run `forgectl --db <store> <args…>` as `agent`, standing in `root`.
///
/// `FORGECTL_NODE_KEY_PATH` is pinned into the scratch root for the same reason
/// `--db` is never omitted: the default is the operator's own
/// `~/.config/forgectl/node.key`, and this file is the one that runs
/// `node init`, which would otherwise mint this machine's real node identity as
/// a side effect of `cargo test`.
fn forgectl(root: &Path, agent: Option<&str>, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_forgectl"));
    cmd.current_dir(root)
        .arg("--db")
        .arg(store_of(root))
        .args(args)
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_TRUNK")
        .env_remove("FORGECTL_DB")
        .env("FORGECTL_NODE_KEY_PATH", key_of(root));
    if let Some(agent) = agent {
        cmd.env("FORGECTL_AGENT", agent);
    }
    cmd.output().expect("the forgectl binary must be runnable")
}

fn store_of(root: &Path) -> PathBuf {
    root.join("proj.plan")
}

fn key_of(root: &Path) -> PathBuf {
    root.join("node.key")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The node id off a `node init`/`node show` line, so a later assertion can
/// hold a claim to the id this node actually has rather than to a shape.
fn node_id(printed: &str) -> String {
    printed
        .lines()
        .find_map(|l| l.strip_prefix("Node id:"))
        .unwrap_or_else(|| panic!("no `Node id:` line in:\n{printed}"))
        .trim()
        .to_string()
}

/// Criterion 1 and criterion 4 at the CLI boundary, two-phase: `node show`
/// reports *no* key first — and a fresh checkout is expected to be in that
/// state — then `node init` makes one and both commands report the same id.
///
/// The refusal-shaped assertions are the point of the first phase. Stub the
/// `Init` arm out and phase 1 still passes; phase 2 is what fails, because no
/// key appears and `node show` goes on saying there is none.
#[test]
fn node_init_makes_the_key_node_show_reports() {
    let root = scratch("init-and-show");

    // Phase 1: nothing there, and that is an answer rather than an error.
    let before = forgectl(&root, None, &["node", "show"]);
    assert!(
        before.status.success(),
        "having no node key is the ordinary state of single-player: {}",
        String::from_utf8_lossy(&before.stderr)
    );
    let said = stdout(&before);
    assert!(
        said.contains("This node has no key at"),
        "`node show` has to say there is no key:\n{said}"
    );
    assert!(!said.contains("Node id:"), "{said}");
    assert!(!key_of(&root).exists(), "`node show` created a key");

    // Phase 2: `node init` makes one, and says what it made.
    let init = forgectl(&root, None, &["node", "init"]);
    assert!(
        init.status.success(),
        "node init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    let made = stdout(&init);
    assert!(made.contains("Generated this node's key at"), "{made}");
    assert!(key_of(&root).is_file(), "no private key was written");
    assert!(
        root.join("node.key.pub").is_file(),
        "no public key was written"
    );

    let id = node_id(&made);
    assert_eq!(id.len(), 64, "a node id is a 64-hex fingerprint: {id}");
    assert!(
        id.chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
        "a node id has to survive being a path segment: {id}"
    );
    assert!(
        made.contains("Fingerprint:  SHA256:"),
        "both spellings are printed so an operator can match ssh-keygen -lf:\n{made}"
    );
    assert!(
        made.contains("Public key:   ssh-ed25519 "),
        "the key is the Ed25519 key a peer authorises:\n{made}"
    );
    // Criterion 5: the caller is told this, not merely told it in a constant.
    assert!(
        made.contains("attribution, not defense"),
        "`node init` has to print the signing note:\n{made}"
    );
    assert!(
        made.contains("trusted by admission"),
        "…and why: peers are admitted, not verified:\n{made}"
    );

    // `node init` writes a file, not the plan — the architecture table's own
    // words for this row. A dirty outcome here would bootstrap a plan store on
    // a command whose whole effect is one file under ~/.config.
    assert!(
        !store_of(&root).exists(),
        "node init created a plan store: {}",
        store_of(&root).display()
    );

    // Phase 3: `node show` now reports that same identity, read fresh by a new
    // process — nothing cached in the first one is what makes the id stable.
    let after = forgectl(&root, None, &["node", "show"]);
    assert!(after.status.success());
    let shown = stdout(&after);
    assert_eq!(node_id(&shown), id, "node show reported a different id");
    assert!(
        shown.contains("attribution, not defense"),
        "`node show` has to print the signing note too:\n{shown}"
    );

    // And it is idempotent: a second init keeps the identity it found.
    let again = forgectl(&root, None, &["node", "init"]);
    assert!(again.status.success());
    let kept = stdout(&again);
    assert!(kept.contains("already has a key"), "{kept}");
    assert_eq!(node_id(&kept), id, "a second init re-identified this node");

    let _ = std::fs::remove_dir_all(&root);
}

/// Criterion 2 where it reaches a user: the agent id a claim records is the one
/// `run` resolves — `<node-id>/<agent-name>` — and not the bare `agent_name`
/// key it used to be.
///
/// Both halves are asserted against facts this test gathered separately: the
/// node id comes off `node init`'s own output, and the name half is the
/// `$FORGECTL_AGENT` this test set. Revert `run` to
/// `Some(config.agent_name.value)` and the node half disappears from the
/// `Claimed …` line.
#[test]
fn a_claim_records_this_nodes_id_and_the_callers_name() {
    let root = scratch("claim-records-agent-id");
    let init = forgectl(&root, None, &["node", "init"]);
    assert!(init.status.success());
    let id = node_id(&stdout(&init));

    let added = forgectl(
        &root,
        None,
        &["add-feature", "auth", "a problem", "feature/auth"],
    );
    assert!(
        added.status.success(),
        "add-feature failed: {}",
        String::from_utf8_lossy(&added.stderr)
    );

    let claimed = forgectl(&root, Some("worker-1"), &["claim", "auth"]);
    assert!(
        claimed.status.success(),
        "claim failed: {}",
        String::from_utf8_lossy(&claimed.stderr)
    );
    let line = stdout(&claimed);
    assert!(
        line.contains(&format!("Claimed auth for {id}/worker-1")),
        "a claim records <node-id>/<agent-name>:\n{line}"
    );

    // Read back through a second process, so the assertion is on the store and
    // not on the sentence the claiming process happened to print.
    let shown = stdout(&forgectl(
        &root,
        Some("worker-1"),
        &["show-feature", "auth"],
    ));
    assert!(
        shown.contains(&format!("{id}/worker-1")),
        "the store has to hold the full agent id:\n{shown}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// The gap this feature closed, at the boundary that used to leak it: two
/// processes that name no agent are two callers.
///
/// Two-phase. Phase 1 is the same process's own claim being refreshable, so a
/// pass cannot come from the feature being unclaimable. Phase 2 is a second
/// process — a genuinely separate `forgectl`, which is what makes the nonce
/// different — being refused. Under the old `unidentified` fallback phase 2
/// succeeded, and two sessions worked one feature.
#[test]
fn two_unnamed_processes_do_not_share_a_claim() {
    let root = scratch("unnamed-processes");
    let init = forgectl(&root, None, &["node", "init"]);
    assert!(init.status.success());
    let id = node_id(&stdout(&init));

    let added = forgectl(
        &root,
        None,
        &["add-feature", "auth", "a problem", "feature/auth"],
    );
    assert!(added.status.success());

    let first = forgectl(&root, None, &["claim", "auth"]);
    assert!(
        first.status.success(),
        "an unnamed caller must still be able to claim: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    let took = stdout(&first);
    assert!(
        took.contains(&format!("Claimed auth for {id}/anon-")),
        "an unnamed caller claims under a generated name on this node:\n{took}"
    );

    let second = forgectl(&root, None, &["claim", "auth"]);
    assert_eq!(
        second.status.code(),
        Some(6),
        "a second unnamed process must be refused, not handed the same feature: {}{}",
        stdout(&second),
        String::from_utf8_lossy(&second.stderr)
    );
    // Whichever stream the refusal chose, it has to name the holder it found —
    // an unnamed caller that saw itself in `claimed_by` would be the bug back.
    let refusal = format!(
        "{}{}",
        stdout(&second),
        String::from_utf8_lossy(&second.stderr)
    );
    assert!(
        refusal.contains(&format!("{id}/anon-")),
        "the refusal has to name the holder it found:\n{refusal}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// A reviewer's finding: a lone unnamed user's own follow-up commands are
/// refused exactly like a stranger's, because every process mints its own
/// `anon-…` name, and a bare refusal cannot tell the two situations apart.
/// This is the disclosure half of that finding — the CLI has to name the
/// shape of the problem, not just refuse.
///
/// Delete the `is_generated_name` check around the hint in `Commands::Claim`
/// (or make `is_generated_name` always return `false`) and the refusal itself
/// still fires — `two_unnamed_processes_do_not_share_a_claim` above already
/// covers that — but the hint text this test looks for disappears, which is
/// what isolates this test from that one.
#[test]
fn a_second_unnamed_claim_names_the_generated_name_shape() {
    let root = scratch("unnamed-claim-hint");
    let init = forgectl(&root, None, &["node", "init"]);
    assert!(init.status.success());

    let added = forgectl(
        &root,
        None,
        &["add-feature", "auth", "a problem", "feature/auth"],
    );
    assert!(added.status.success());

    let first = forgectl(&root, None, &["claim", "auth"]);
    assert!(first.status.success());

    let second = forgectl(&root, None, &["claim", "auth"]);
    assert_eq!(second.status.code(), Some(6));
    let refusal = format!(
        "{}{}",
        stdout(&second),
        String::from_utf8_lossy(&second.stderr)
    );
    assert!(
        refusal.contains("generated names") && refusal.contains("FORGECTL_AGENT"),
        "an unnamed caller refused by another unnamed caller has to be told both ids are generated and how to stop it recurring:\n{refusal}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Criterion 4's sharp edge, made concrete: a lone unnamed user cannot release
/// the claim their own previous invocation took, because `release-claim`
/// compares agent ids and every unnamed invocation mints a new one. Two-phase:
/// phase 1 is the refusal — and the explanation that makes `--force` the
/// ordinary way out here, not a stuck-peer escape hatch — and phase 2 is
/// `--force` actually giving the claim back.
///
/// Stub the hint out the same way as the test above and phase 1's status-code
/// assertion still passes; only the message assertion fails. Revert
/// `ReleaseClaim`'s `by != caller` guard to compare names only (dropping the
/// node half, or ignoring the generated prefix) and phase 1 fails outright —
/// the release would succeed with no `--force`, which is the regression this
/// whole test exists to keep pinned rather than silently "fixed" back to the
/// pre-node-identity collision.
#[test]
fn an_unnamed_caller_needs_force_to_release_its_own_claim() {
    let root = scratch("unnamed-release-needs-force");
    let init = forgectl(&root, None, &["node", "init"]);
    assert!(init.status.success());

    let added = forgectl(
        &root,
        None,
        &["add-feature", "auth", "a problem", "feature/auth"],
    );
    assert!(added.status.success());

    let claimed = forgectl(&root, None, &["claim", "auth"]);
    assert!(claimed.status.success());

    // Phase 1: refused, and told why — the process this runs in is not the
    // process that claimed a moment ago, and nothing about being unnamed
    // excuses that.
    let bare = forgectl(&root, None, &["release-claim", "auth"]);
    assert_eq!(
        bare.status.code(),
        Some(6),
        "an unnamed caller's own claim from an earlier process must still require --force to release: {}{}",
        stdout(&bare),
        String::from_utf8_lossy(&bare.stderr)
    );
    let refusal = format!("{}{}", stdout(&bare), String::from_utf8_lossy(&bare.stderr));
    assert!(
        refusal.contains("generated names") && refusal.contains("--force"),
        "the refusal has to explain that --force is the ordinary way out here, not just a stuck-peer escape hatch:\n{refusal}"
    );

    // Phase 2: --force actually works, because nothing here is protecting a
    // second, distinct caller from this one.
    let forced = forgectl(&root, None, &["release-claim", "auth", "--force"]);
    assert!(
        forced.status.success(),
        "--force must be able to release an unnamed caller's own claim: {}",
        String::from_utf8_lossy(&forced.stderr)
    );
    let released = stdout(&forgectl(&root, None, &["show-feature", "auth"]));
    assert!(
        released.contains("Claim: none"),
        "the claim should be gone after --force:\n{released}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_e5384410() {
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
