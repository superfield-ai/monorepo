//! Two-or-more `forgectl` nodes on one machine, wired with `file://` remotes.
//!
//! This is `multinode-test-harness` (see `docs/technical/multimaster-forge.md`
//! §4, phase 4 of the phasing table): "Two nodes on one machine = two state
//! dirs + bare repos with `file://` remotes. Built *before* sync, not after;
//! if two nodes can't be expressed cleanly here, stop and rethink." There is
//! no sync implementation yet — that lands in E5 and later — so what this
//! module offers is only the substrate: a way to build N independent nodes,
//! run any `forgectl` invocation as a chosen one, and move their plan repos'
//! bare directories out of the way to model one going offline. The one sync
//! primitive it uses to prove any of that works is `git pull` over a `file://`
//! remote, chosen because git treats `file://` as a real remote — the fetch
//! and merge code paths are the same ones a real peer over ssh will exercise,
//! with no network and no daemon to start or stop.
//!
//! Not declared in `tests/support/mod.rs`: that module is `mod`-included by
//! eleven other integration test binaries that never reference a `Node`, and
//! an unused `pub` item in a binary crate is dead code regardless of
//! visibility (confirmed against `cargo clippy --workspace --all-targets -- -D
//! warnings`, which fails on exactly that for an unused function added there).
//! A file each consuming test explicitly opts into with
//! `#[path = "support/multinode.rs"] mod multinode;` costs one line per
//! consumer and compiles into none of the other ten.
//!
//! Deliberately outside `forge_core`, too: this is fixture code for test
//! binaries that already run the real compiled binary
//! (`CARGO_BIN_EXE_forgectl`) rather than calling into the library in
//! process — the pattern every file under `tests/` already uses, and the only
//! one that can see what `forgectl` prints and what it leaves on disk.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// One simulated node: its own state (a node key), its own code repo, and its
/// own plan store — nothing shared with any other node except the filesystem
/// they happen to live under. Distinct identities come from `node-identity`
/// (`forge_core::node`): each node runs its own `forgectl node init`, so its id
/// is the fingerprint of a key nothing else holds.
pub struct Node {
    pub name: String,
    pub root: PathBuf,
    pub code_dir: PathBuf,
    pub plan_store: PathBuf,
    pub key_path: PathBuf,
    pub id: String,
}

impl Node {
    fn plan_bare(&self) -> PathBuf {
        forge_core::plan::paths::bare_dir(&self.plan_store)
    }

    /// Where `go_away` parks the bare plan repo while this node is "away".
    fn unreachable_marker(&self) -> PathBuf {
        let mut name = self.plan_bare().into_os_string();
        name.push(".unreachable");
        PathBuf::from(name)
    }

    /// Run `forgectl <args>` as this node: this node's plan store, this
    /// node's key, standing in this node's code repo. Criterion 2 — "run an
    /// arbitrary forgectl invocation as a chosen node" — is this method;
    /// nothing about it is specific to any one subcommand.
    pub fn forgectl(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_forgectl"))
            .current_dir(&self.code_dir)
            .arg("--db")
            .arg(&self.plan_store)
            .args(args)
            .env_remove("FORGECTL_CAPS")
            .env_remove("FORGECTL_AGENT")
            .env_remove("FORGECTL_TRUNK")
            .env_remove("FORGECTL_DB")
            .env("FORGECTL_NODE_KEY_PATH", &self.key_path)
            .output()
            .expect("the forgectl binary must be runnable")
    }

    /// Pull `peer`'s plan branch into this node's own checkout over a
    /// `file://` remote to `peer`'s bare plan repo — the harness's stand-in
    /// for the real sync that lands in E5+, run as `git pull` because the
    /// test plan asks only that two nodes exercise *a* sync primitive, not
    /// that this feature build one.
    ///
    /// `--allow-unrelated-histories` is required on a first sync between any
    /// two nodes: each one's plan store was bootstrapped independently
    /// (`forge_core::plan::bootstrap`), so their root commits share no
    /// ancestor and git refuses the merge without it.
    ///
    /// Errs — rather than hanging or silently no-op-ing — when `peer` is away
    /// (see [`Node::go_away`]): the `file://` URL simply does not resolve, so
    /// this fails exactly as fast as any other `git pull` against a path that
    /// is not there, with no timeout to configure and nothing to sleep for.
    pub fn sync_from(&self, peer: &Node) -> Result<(), String> {
        let url = format!("file://{}", peer.plan_bare().display());
        let pull = Command::new("git")
            .arg("-C")
            .arg(&self.plan_store)
            .args([
                "pull",
                "--quiet",
                "--no-edit",
                "--allow-unrelated-histories",
                &url,
                forge_core::plan::PLAN_BRANCH,
            ])
            .output()
            .map_err(|e| format!("could not run git pull: {e}"))?;
        if pull.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&pull.stderr).into_owned())
        }
    }

    /// Model this node going away: rename its bare plan repo aside so any
    /// peer's [`Node::sync_from`] naming this node fails exactly as it would
    /// against a host that stopped answering — no daemon to kill, no port to
    /// block, and the rename itself is a single syscall rather than a sleep.
    pub fn go_away(&self) {
        let bare = self.plan_bare();
        assert!(
            bare.is_dir(),
            "node {} has no bare plan repo to hide at {}",
            self.name,
            bare.display()
        );
        std::fs::rename(&bare, self.unreachable_marker())
            .unwrap_or_else(|e| panic!("could not hide {}'s bare plan repo: {e}", self.name));
    }

    /// The reverse of [`Node::go_away`].
    pub fn come_back(&self) {
        let marker = self.unreachable_marker();
        assert!(
            marker.is_dir(),
            "node {} was not away (no marker at {})",
            self.name,
            marker.display()
        );
        std::fs::rename(&marker, self.plan_bare())
            .unwrap_or_else(|e| panic!("could not restore {}'s bare plan repo: {e}", self.name));
    }
}

/// Build `names.len()` independent nodes under `root`, each with its own code
/// repo (a fresh git repository, one empty commit on `main`) and its own
/// bootstrapped plan store — separate state dirs, separate plan and code
/// repos, distinct identities, all of criterion 1's nouns satisfied by
/// construction rather than by convention a test could forget to follow.
///
/// The plan store is bootstrapped (`forge_core::plan::bootstrap`) up front,
/// not left for a node's first mutating command to create lazily: a
/// `sync_from` into a node that has never written anything would otherwise
/// have no local git repository to pull into at all. This mirrors nothing
/// dishonest — an empty, freshly-bootstrapped plan store is exactly what
/// `forgectl node init` followed by no other command leaves on a single node
/// today, just made explicit here instead of implicit in whichever command a
/// test happens to run first.
pub fn build(root: &Path, names: &[&str]) -> Vec<Node> {
    let _ = std::fs::remove_dir_all(root);
    names
        .iter()
        .map(|name| {
            let node_root = root.join(name);
            let code_dir = node_root.join("code");
            std::fs::create_dir_all(&code_dir).unwrap();
            init_code_repo(&code_dir);

            let plan_store = node_root.join("proj.plan");
            forge_core::plan::bootstrap(&plan_store)
                .unwrap_or_else(|e| panic!("could not bootstrap {}'s plan store: {e}", name));

            let mut node = Node {
                name: (*name).to_string(),
                root: node_root.clone(),
                code_dir,
                plan_store,
                key_path: node_root.join("node.key"),
                id: String::new(),
            };

            let init = node.forgectl(&["node", "init"]);
            assert!(
                init.status.success(),
                "node init failed for {}: {}",
                name,
                String::from_utf8_lossy(&init.stderr)
            );
            node.id = node_id(&String::from_utf8_lossy(&init.stdout));
            node
        })
        .collect()
}

/// A plain, single-commit git repository standing in for a node's code repo —
/// the same shape `plan_archive.rs`'s `ensure_worktree_reads_an_archived_...`
/// test builds by hand, because that is what `forge_git` needs to find
/// anything (a current branch, a clean worktree) when a command run as a node
/// touches the code side rather than the plan side.
fn init_code_repo(dir: &Path) {
    for args in [
        vec!["init", "-q", "-b", "main", "."],
        vec!["config", "user.name", "test"],
        vec!["config", "user.email", "test@localhost"],
        vec!["config", "commit.gpgsign", "false"],
        vec!["commit", "-q", "--allow-empty", "-m", "the code repo"],
    ] {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(&args)
            .output()
            .expect("git must be runnable");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// The node id off a `node init`/`node show` line, the same extraction
/// `tests/node_identity_commands.rs` uses.
fn node_id(printed: &str) -> String {
    printed
        .lines()
        .find_map(|l| l.strip_prefix("Node id:"))
        .unwrap_or_else(|| panic!("no `Node id:` line in:\n{printed}"))
        .trim()
        .to_string()
}
