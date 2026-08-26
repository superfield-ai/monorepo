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
//! binaries that run the real compiled binary (`CARGO_BIN_EXE_forgectl`)
//! rather than calling into the library in process. That is how most of
//! `tests/` works, not all of it: of the 19 top-level files in `tests/*.rs`,
//! 16 spawn `CARGO_BIN_EXE_forgectl` directly (`grep -l
//! CARGO_BIN_EXE_forgectl tests/*.rs`), and this module's own consumer,
//! `multinode_harness.rs`, reaches it indirectly through here, making 17.
//! Two files do neither: `plugin_version_check.rs` runs
//! `scripts/check-plugin-version.sh`, a shell script, never the `forgectl`
//! binary; `single_binary_name.rs` does static analysis of tracked files and
//! spawns no process at all. So this is the majority pattern in `tests/`,
//! not a universal one — chosen here because it is the only pattern that can
//! see what `forgectl` prints and what it leaves on disk.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// One simulated node: its own state (a node key), its own code repo, and its
/// own plan store — nothing shared with any other node except the filesystem
/// they happen to live under. Distinct identities come from `node-identity`
/// (`forge_core::node`): each node runs its own `forgectl node init`, so its id
/// is the fingerprint of a key nothing else holds.
pub struct Node {
    /// See `root`'s own comment just below on why this carries
    /// `#[allow(dead_code)]` too: a consumer that identifies its nodes by
    /// position (`nodes[0]`, `nodes[1]`) rather than by printing which is
    /// which never reads this back.
    #[allow(dead_code)]
    pub name: String,
    /// Not every consumer of this fixture reads this field back — `dead_code`
    /// is evaluated per test binary, since each `#[path = "support/multinode.rs"]
    /// mod multinode;` is its own separate compiland, so a consumer that never
    /// needs this node's scratch root on its own (it already has `code_dir`
    /// and `plan_store`) would otherwise fail clippy over a field genuinely
    /// used elsewhere, just not here.
    #[allow(dead_code)]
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
    ///
    /// `#[allow(dead_code)]`, same reasoning as the `root` field above: a
    /// consumer whose scenarios never take a node offline never calls
    /// `go_away`/`come_back`, so never calls this either —
    /// `protocol_version_negotiation.rs` only varies what a peer
    /// *announces*, never whether it answers at all, and pairing/roster sync
    /// does not touch liveness either. Each is its own compiland via
    /// `#[path = "support/multinode.rs"]`, so "the only caller" is
    /// per-consumer, not global.
    #[allow(dead_code)]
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

    /// [`Node::forgectl`], backgrounded — for `node pair`, which blocks
    /// accepting connections until its TTL or a successful coded claim.
    /// stdout/stderr are piped so a caller can read the printed address and
    /// code off the child's stdout before it exits.
    #[allow(dead_code)]
    pub fn forgectl_spawn(&self, args: &[&str]) -> std::process::Child {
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
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("the forgectl binary must be runnable")
    }

    /// [`Node::forgectl`], with extra environment variables layered on top
    /// of the usual ones. The one thing `Node::forgectl` alone cannot vary
    /// is the git commit `forgectl` makes underneath a mutating command —
    /// its time and author/committer identity come from whatever the
    /// process's own environment and git config already say. This exists so
    /// a test can force that: `GIT_AUTHOR_DATE`/`GIT_COMMITTER_DATE` and
    /// `GIT_AUTHOR_EMAIL`/`GIT_COMMITTER_EMAIL` are all real git environment
    /// variables that override config, set here for one call, needed to
    /// reproduce the case a synthetic `MergeContext` cannot:
    /// two independent nodes whose commits happen to share both a commit
    /// time and a committer identity (the realistic default, since node id
    /// in `plan-merge-driver` is just the committer email, and nothing gives
    /// two simulated nodes distinct git identities on its own).
    ///
    /// `#[allow(dead_code)]`: only `plan_merge_driver.rs` needs this today.
    #[allow(dead_code)]
    pub fn forgectl_with_env(&self, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_forgectl"));
        cmd.current_dir(&self.code_dir)
            .arg("--db")
            .arg(&self.plan_store)
            .args(args)
            .env_remove("FORGECTL_CAPS")
            .env_remove("FORGECTL_AGENT")
            .env_remove("FORGECTL_TRUNK")
            .env_remove("FORGECTL_DB")
            .env("FORGECTL_NODE_KEY_PATH", &self.key_path);
        for (key, value) in extra_env {
            cmd.env(key, value);
        }
        cmd.output().expect("the forgectl binary must be runnable")
    }

    /// A throwaway `authorized_keys` path under this node's own scratch
    /// root — never `~/.ssh/authorized_keys` (see `--authorized-keys`'s own
    /// doc comment in `src/lib.rs` for why that file has no default).
    #[allow(dead_code)]
    pub fn authorized_keys_path(&self) -> PathBuf {
        self.root.join("authorized_keys")
    }

    /// Pull `peer`'s plan branch into this node's own checkout over a
    /// `file://` remote to `peer`'s bare plan repo — the harness's stand-in
    /// for the real sync that lands in E5+, run as `git pull` because the
    /// test plan asks only that two nodes exercise *a* sync primitive, not
    /// that this feature build one.
    ///
    /// `--allow-unrelated-histories` is required on most first syncs between
    /// two nodes: each one's plan store is bootstrapped independently
    /// (`forge_core::plan::bootstrap`), from a commit with no parent, so two
    /// nodes' root commits usually share no ancestor and git refuses the
    /// merge without it. "Usually", not "never": bootstrap's commit is
    /// built from an empty tree with a fixed message and no explicit
    /// timestamp, so two nodes bootstrapped in the same wall-clock second
    /// produce byte-identical root commits, which need no such flag —
    /// harmless to pass regardless, since a fast-forward ignores it.
    ///
    /// `--no-rebase` is required unconditionally, not just for the
    /// unrelated-histories case above: whenever the two branches actually
    /// diverge (each has a commit the other lacks — normal once `peer` has
    /// added anything past its own bootstrap commit), a bare `git pull`
    /// asks the caller's `pull.rebase`/`pull.ff` config how to reconcile
    /// them, and fails outright ("Need to specify how to reconcile
    /// divergent branches") on any machine that has not set one — confirmed
    /// by running the pull this harness builds with that flag removed,
    /// against a plain `git config --global --get pull.rebase` returning
    /// empty on this machine: it fails every time the two nodes' bootstrap
    /// commits land in different seconds, and never when they land in the
    /// same one, so this is a real, machine- and timing-dependent bug this
    /// flag closes rather than a flake.
    ///
    /// Errs — rather than hanging or silently no-op-ing — when `peer` is away
    /// (see [`Node::go_away`]): the `file://` URL simply does not resolve, so
    /// this fails exactly as fast as any other `git pull` against a path that
    /// is not there, with no timeout to configure and nothing to sleep for.
    ///
    /// `#[allow(dead_code)]`: a consumer that drives its own two-way protocol
    /// directly against a peer's plan store (rather than through the
    /// harness's own stand-in for sync) never calls this — see the struct's
    /// `root` field for why that is not a `dead_code` bug.
    #[allow(dead_code)]
    pub fn sync_from(&self, peer: &Node) -> Result<(), String> {
        let url = format!("file://{}", peer.plan_bare().display());
        let pull = Command::new("git")
            .arg("-C")
            .arg(&self.plan_store)
            .args([
                "pull",
                "--quiet",
                "--no-edit",
                "--no-rebase",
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
    ///
    /// `#[allow(dead_code)]`: see [`Node::unreachable_marker`] for which
    /// consumers skip this.
    #[allow(dead_code)]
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
    #[allow(dead_code)]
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
