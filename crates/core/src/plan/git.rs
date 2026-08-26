//! The plan store's own `git -C <dir>` shim.
//!
//! This duplicates a sliver of `forge-git` on purpose, and the reason is
//! structural rather than stylistic: `crates/git/Cargo.toml` declares
//! `forge-core = { path = "../core" }`, so forge-core depending on forge-git
//! would be a dependency cycle. The alternative — lifting the store into a new
//! `forge-plan` crate that sits above both — only works by moving
//! `Database::load`/`save` out of forge-core, which is the one rewrite this
//! whole feature is shaped to avoid. So the store carries its own shim, and it
//! stays deliberately small: spawn `git`, capture both pipes, hand back the
//! text. No branch logic, no parsing, no policy.
//!
//! Two properties matter more than the size:
//!
//! - **stdin is `/dev/null`.** Every call here runs on a path an agent may be
//!   driving headlessly. A git subcommand that decides to prompt — for a
//!   passphrase, a credential, an editor — must see EOF and fail, not hang
//!   forever holding a `Database` in memory. `mktree` also *depends* on this:
//!   the bootstrap builds the empty tree by feeding it nothing at all.
//! - **stderr comes back verbatim.** When a commit fails, git's own message is
//!   the only thing that explains why, and reformatting it into
//!   `format!("git failed: {e}")` is how a hook-blocking mystery gets born.

use std::cell::Cell;
use std::path::Path;
use std::process::{Command, Stdio};

/// The environment variables git reads *instead of* obeying `-C <dir>`.
///
/// Every one of these is stronger than the directory we point git at, and
/// every one of them is set for us, without asking, by the ordinary ways a
/// forgectl command gets run: a `pre-commit`/`post-commit` hook, `git rebase
/// -x`, `git bisect run`, `git filter-branch`, an agent driven from a
/// `commit-msg` hook. Inheriting them turned `git -C <store> add` into an
/// operation on the **code** repository: the reviewer ran one `forgectl set-risk`
/// with `GIT_DIR`/`GIT_INDEX_FILE` pointing at a code repo — exactly what a
/// hook provides — and the code repo gained a commit named after an forgectl
/// command and was left holding a plan path it believed it tracked and could
/// not find, while the plan store kept the write and never got the commit.
/// Exit code 0, no diagnostic, and nothing in the plan store's own state
/// hinting that its history had gone somewhere else.
///
/// So the shim clears all six before every spawn, and `-C <dir>` becomes
/// authoritative. This is deliberately *not* done in `forge-git`: that crate's
/// calls are meant to see the caller's repository, ambient environment
/// included.
pub(crate) const INHERITED_REPOSITORY_ENV: [&str; 6] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_COMMON_DIR",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
];

thread_local! {
    /// How many `git` processes this thread has spawned against a plan store.
    ///
    /// Two things about this are deliberate.
    ///
    /// It is compiled **unconditionally**, not behind `#[cfg(test)]`, because
    /// the assertion it exists for lives in another crate: "`forgectl status` makes
    /// zero git subprocess calls against the plan repo" is a claim about the
    /// `forgectl` binary, and forge-core is built *without* `cfg(test)` for
    /// that crate's test binary, so a test-only counter here would simply not
    /// exist where it is needed. The cost is one non-atomic increment per
    /// `fork`/`exec`, which is not measurable next to the thing it is counting.
    ///
    /// It is **thread-local** rather than a global atomic because `cargo test`
    /// runs tests in parallel threads inside one process: a global counter
    /// would be incremented by whatever other test happened to be bootstrapping
    /// a store at the time, and a "spawned nothing" assertion that flakes is
    /// worse than no assertion. `Command::output()` runs on the calling thread,
    /// so a per-thread count is exactly "what this call did".
    static SPAWNS: Cell<usize> = const { Cell::new(0) };
}

/// How many plan-store `git` processes the current thread has spawned so far.
///
/// Monotonic for the life of the thread, so callers compare a *delta* rather
/// than expecting zero: the interesting question is never "has this process
/// ever run git" but "did this operation run any".
pub fn spawn_count() -> usize {
    SPAWNS.with(|c| c.get())
}

/// What one `git` invocation produced. Mirrors `forge_git::CmdResult`'s shape
/// so a reader moving between the two is not re-learning field names.
pub struct GitOutput {
    /// True when git exited 0.
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Run `git -C <dir> <args...>` and capture both pipes.
///
/// Never returns an error of its own: a git that cannot even be spawned comes
/// back as `ok: false` with the spawn failure in `stderr`, so callers have one
/// shape to handle rather than two.
pub fn run(dir: &Path, args: &[&str]) -> GitOutput {
    run_with_index(dir, None, args)
}

/// [`run`], with the index git should use named explicitly.
///
/// `Some(path)` sets `GIT_INDEX_FILE` for this one call — the per-save private
/// index the save path stages into. See [`crate::plan`]'s `commit` for why a
/// save never touches the checkout's shared index.
///
/// The variable is set *after* the inherited environment is cleared, so an
/// ambient `GIT_INDEX_FILE` cannot survive into a call that wanted its own,
/// and cannot leak into a call that wanted the checkout's.
pub fn run_with_index(dir: &Path, index: Option<&Path>, args: &[&str]) -> GitOutput {
    SPAWNS.with(|c| c.set(c.get() + 1));
    // The pairing below resolves `dir` twice, so a relative one names two
    // different directories: the child lands in `./p` and git then tries to
    // change into `./p` from there. Every mutating command against a relative
    // store died that way — `forgectl --db ./p add-feature x` said "Added feature
    // x" and then `fatal: cannot change to ./p` — and the store had looked
    // healthy until then because reads never spawn git. Absolutizing here
    // would paper over the one layer that still knows what the path was
    // relative *to*, so `paths::anchored` does it at resolution and this only
    // refuses to let a relative one back in.
    //
    // Two exemptions, both of them load-bearing. `.` is the one relative name
    // meant literally: the callers that ask git about the current directory
    // rather than about a store spell it exactly that way, and it is the one
    // name that survives being resolved twice. And an unreadable working
    // directory is the single case in which `paths::anchored` hands a name
    // back unanchored, on purpose — there is no anchor to be had, and the
    // deliberate choice to let git report that must not be overruled here by a
    // panic. Testing `current_dir()` is how the guard says "the invariant is
    // that anchoring happened", not "paths are absolute by luck"; it costs a
    // syscall in debug builds only.
    debug_assert!(
        dir.is_absolute() || dir == Path::new(".") || std::env::current_dir().is_err(),
        "git {} was handed the relative directory {}; a store path is absolute \
         from `paths::resolve_plan_path` onward",
        args.join(" "),
        dir.display()
    );
    let mut command = Command::new("git");
    // Both `-C` and `current_dir`, deliberately. `-C` is what git acts on;
    // `current_dir` is what the *child process* starts in, and without it the
    // child inherits whatever the calling process's directory happens to be —
    // which in a test binary is a directory another test may have just
    // deleted, and git says "Unable to read current working directory" before
    // it ever looks at `-C`.
    command.arg("-C").arg(dir).current_dir(dir).args(args);
    for name in INHERITED_REPOSITORY_ENV {
        command.env_remove(name);
    }
    if let Some(index) = index {
        command.env("GIT_INDEX_FILE", index);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    match command.output() {
        Ok(out) => GitOutput {
            ok: out.status.success(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        },
        Err(e) => GitOutput {
            ok: false,
            stdout: String::new(),
            stderr: format!("failed to run git {}: {}", args.join(" "), e),
        },
    }
}

/// Run `git -C <dir> <args...>` and require success, yielding trimmed stdout.
///
/// The error names the command that failed and then carries git's own output
/// unaltered, on its own lines. Callers surface this string to a human as-is;
/// the plumbing sequences in this module are exactly the kind of thing where
/// "which of the eight commands broke, and what did git say" is the entire
/// content of a useful report.
pub fn output(dir: &Path, args: &[&str]) -> Result<String, String> {
    output_with_index(dir, None, args)
}

/// [`output`], with the index git should use named explicitly. See
/// [`run_with_index`].
pub fn output_with_index(
    dir: &Path,
    index: Option<&Path>,
    args: &[&str],
) -> Result<String, String> {
    let result = run_with_index(dir, index, args);
    if result.ok {
        return Ok(result.stdout.trim().to_string());
    }
    let mut detail = result.stderr.trim().to_string();
    if detail.is_empty() {
        // Some plumbing (`symbolic-ref` on a missing ref, for one) says its
        // piece on stdout and exits non-zero with nothing on stderr.
        detail = result.stdout.trim().to_string();
    }
    if detail.is_empty() {
        detail = "git exited non-zero with no output".to_string();
    }
    Err(format!(
        "git {} failed in {}:\n{}",
        args.join(" "),
        dir.display(),
        detail
    ))
}

/// Whether `git -C <dir> <args...>` exits 0, ignoring what it printed.
///
/// For the plumbing whose whole answer *is* the exit code — `rev-parse
/// --verify --quiet <ref>` on the bootstrap path being the one that matters,
/// since a ref that does not resolve is a state to branch on rather than a
/// failure to report.
pub fn succeeds(dir: &Path, args: &[&str]) -> bool {
    run(dir, args).ok
}

/// Turn a path into the `&str` git's argv needs, or say why it cannot.
///
/// A store path that is not valid UTF-8 is not a case worth supporting — but
/// it is very much a case worth *naming*, because the alternative is a
/// `to_string_lossy()` that silently points git at a different directory than
/// the one the caller asked for.
pub fn arg(path: &Path) -> Result<&str, String> {
    path.to_str().ok_or_else(|| {
        format!(
            "plan store path is not valid UTF-8 and cannot be passed to git: {}",
            path.display()
        )
    })
}

// --- Ephemeral refs (`docs/technical/multimaster-forge.md` §2) ---
//
// Claims and CI-in-progress churn too often for a commit each, so they live
// as bare refs pointing straight at a blob — no tree, no parent, no history.
// The four functions below are the whole surface `forge_core::claim_ack`
// needs on top of the plumbing above, and every one of them takes the
// directory as a plain argument rather than assuming "the plan store this
// process was started against": the peer-ack protocol reads and writes a
// *peer's* checkout as directly as it reads and writes its own, which is
// what standing in for a not-yet-built ssh channel (see `claim_ack`'s module
// docs) requires.

use std::sync::atomic::{AtomicU64, Ordering};

/// Disambiguates two blobs written by this process in the same process-clock
/// tick, so two ref writes in a tight loop (a test claiming several tasks in
/// a row, say) never race each other for the same temp file name.
static NEXT_BLOB_TMP_ID: AtomicU64 = AtomicU64::new(0);

/// Write `content` as a git blob in `dir`'s object store and point `ref_name`
/// at it, `--force` (a blob has no ancestry a fast-forward check could use,
/// so git refuses a plain update to an existing ref of this shape — confirmed
/// by writing the same ref twice with different content and watching a
/// force-less `update-ref` succeed for the *first* write and a subsequent
/// plain `push` of the second refuse with "cannot update ... non-commit
/// object" until `--force` is added).
///
/// Goes through a temp file rather than piping the content over `stdin`:
/// every call in this module leaves `stdin` as `/dev/null` on purpose (see
/// the module docs on why a headless caller must never let git wait on a
/// prompt), and adding a second stdin-bearing code path for one caller was
/// more to get wrong than writing a few bytes to disk first and deleting them
/// after.
pub fn write_ref_blob(dir: &Path, ref_name: &str, content: &str) -> Result<(), String> {
    let id = NEXT_BLOB_TMP_ID.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = std::env::temp_dir().join(format!(
        "forgectl-ref-blob-{}-{nanos}-{id}.tmp",
        std::process::id()
    ));
    std::fs::write(&tmp, content)
        .map_err(|e| format!("could not write temp blob file {}: {e}", tmp.display()))?;
    let tmp_arg = arg(&tmp);
    let hashed = tmp_arg.and_then(|t| output(dir, &["hash-object", "-w", "--", t]));
    let _ = std::fs::remove_file(&tmp);
    let sha = hashed?;
    output(dir, &["update-ref", "--", ref_name, &sha]).map(|_| ())
}

/// Read the blob `ref_name` points at in `dir`, or `None` when the ref does
/// not resolve there — the ordinary state of a namespace this repository has
/// never fetched, not a failure to report.
pub fn read_ref_blob(dir: &Path, ref_name: &str) -> Option<String> {
    let result = run(dir, &["cat-file", "-p", ref_name]);
    if result.ok {
        Some(result.stdout)
    } else {
        None
    }
}

/// Every ref name in `dir` matching the glob `pattern` — the fold every node
/// runs over `refs/forge/*/claim/<task>` to see every namespace at once
/// (§2's "every node reads all namespaces"). Empty, not an error, when
/// `pattern` matches nothing or `dir` cannot be asked at all.
pub fn list_refs(dir: &Path, pattern: &str) -> Vec<String> {
    let result = run(dir, &["for-each-ref", "--format=%(refname)", pattern]);
    if !result.ok {
        return Vec::new();
    }
    result
        .stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

/// Delete `ref_name` in `dir`. `git update-ref -d` on a ref that is already
/// gone exits 0 (confirmed against the git on this machine — deleting a ref
/// that was never there is not an error), so this is `true` both when this
/// call removed it and when it was already absent, and `false` only when
/// `dir` itself could not be asked.
pub fn delete_ref(dir: &Path, ref_name: &str) -> bool {
    output(dir, &["update-ref", "-d", ref_name]).is_ok()
}

/// Push the one refspec `spec` (e.g. `<ref>:<ref>` or `:<ref>` to delete a
/// remote ref) from `dir` to `url`, `--force`d for the same non-commit-object
/// reason [`write_ref_blob`] documents. Used only to reach *another* node's
/// repository — `dir` never pushes to itself.
pub fn push_refspec(dir: &Path, url: &str, spec: &str) -> Result<(), String> {
    output(dir, &["push", "--quiet", "--force", url, spec]).map(|_| ())
}

/// Fetch and merge `branch` from `url` into `dir`'s checkout — the real,
/// production twin of what `tests/support/multinode.rs`'s `Node::sync_from`
/// does by hand for the harness. `--allow-unrelated-histories` and
/// `--no-rebase` carry the same reasoning `Node::sync_from`'s doc comment
/// gives: two independently-bootstrapped plan stores usually share no
/// ancestor, and a bare `git pull` asks the caller's `pull.rebase`/`pull.ff`
/// config how to reconcile divergent branches rather than assuming, which
/// fails outright on a machine that has never set one.
///
/// Callers that need a compatibility gate in front of this (`node sync-plan`)
/// are expected to have already checked `crate::protocol::compatible` before
/// calling it — this function performs the merge unconditionally, so nothing
/// about a version mismatch is enforced here.
pub fn pull(dir: &Path, url: &str, branch: &str) -> Result<(), String> {
    output(
        dir,
        &[
            "pull",
            "--quiet",
            "--no-edit",
            "--no-rebase",
            "--allow-unrelated-histories",
            url,
            branch,
        ],
    )
    .map(|_| ())
}

/// Whether `dir` is currently a git repository this process can talk to —
/// the harness's stand-in for the liveness probe §5 answers over
/// `peer-status`: [`crate::claim_ack`]'s module docs explain why a direct
/// probe of the repository, rather than of a running peer process, is what
/// this feature has to use in place of a channel that has not been built
/// yet. A repo `Node::go_away` has renamed aside answers `false` here exactly
/// as fast as `rev-parse` on any other missing path — no timeout to
/// configure, nothing to poll.
pub fn repo_reachable(dir: &Path) -> bool {
    run(dir, &["rev-parse", "--git-dir"]).ok
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory that exists but is not a repository: git has an opinion,
    /// and the shim must hand it over rather than swallowing it.
    #[test]
    fn a_failing_command_carries_gits_own_words() {
        let dir = std::env::temp_dir();
        let err = output(&dir, &["rev-parse", "--verify", "refs/heads/no-such-ref"])
            .expect_err("rev-parse of a missing ref should fail");
        assert!(
            err.contains("rev-parse --verify refs/heads/no-such-ref"),
            "the failing command is not named: {err}"
        );
        assert!(
            err.contains(&dir.display().to_string()),
            "the directory is not named: {err}"
        );
    }

    /// `mktree` reading EOF immediately is what makes the bootstrap's empty
    /// tree possible, and it is only true because stdin is `/dev/null`. If
    /// this ever hangs, the shim stopped nulling stdin.
    #[test]
    fn stdin_is_closed_so_mktree_reads_an_empty_tree() {
        let dir = std::env::temp_dir().join(format!(
            "forgectl-plan-git-shim-mktree-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        output(&dir, &["init", "-q", "--bare", "."]).unwrap();

        let tree = output(&dir, &["mktree"]).unwrap();
        assert_eq!(
            tree, "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
            "expected git's well-known empty tree"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The counter is the whole basis of "`forgectl status` spawns nothing against
    /// the plan repo", and a counter that quietly stopped counting would make
    /// that assertion pass by saying nothing. So: it moves, once per call.
    #[test]
    fn every_spawn_is_counted() {
        let dir = std::env::temp_dir();
        let before = spawn_count();
        let _ = run(&dir, &["rev-parse", "--git-dir"]);
        let _ = run(&dir, &["rev-parse", "--git-dir"]);
        assert_eq!(spawn_count(), before + 2);

        // And a call that spawns nothing must not move it.
        let before = spawn_count();
        let _ = arg(Path::new("/tmp/plain"));
        assert_eq!(spawn_count(), before);
    }

    /// The repository variables this test sets, removed again however the
    /// test ends.
    struct InheritedEnv([&'static str; 3]);

    impl InheritedEnv {
        fn set(pairs: [(&'static str, std::path::PathBuf); 3]) -> Self {
            let names = pairs.each_ref().map(|(name, _)| *name);
            for (name, value) in pairs {
                std::env::set_var(name, value);
            }
            InheritedEnv(names)
        }
    }

    impl Drop for InheritedEnv {
        fn drop(&mut self) {
            for name in self.0 {
                std::env::remove_var(name);
            }
        }
    }

    /// `-C <dir>` is not enough on its own, and the environment that proves it
    /// is the one a git hook hands us.
    ///
    /// `GIT_DIR` and friends override `-C`, so a forgectl mutation run from a
    /// `post-commit` hook, a `git rebase -x` or a `git bisect run` used to
    /// stage and commit the *plan store's* files into the **code**
    /// repository — leaving that repo with a commit named after an forgectl
    /// command and a plan path it believed it tracked and could not find, and
    /// leaving the plan store's own change written but never committed. Exit
    /// code 0, no diagnostic.
    ///
    /// The assertion is deliberately about `--absolute-git-dir` rather than
    /// about any forgectl behaviour: it is the shortest question that has a
    /// different answer before and after, and it is the exact question every
    /// other call in this module implicitly asks.
    #[test]
    fn an_inherited_git_dir_cannot_redirect_a_call() {
        let _guard = crate::plan::test_support::lock_process_env();
        let root =
            std::env::temp_dir().join(format!("forgectl-plan-git-shim-env-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let aimed_at = root.join("aimed-at");
        let inherited = root.join("inherited");
        for dir in [&aimed_at, &inherited] {
            std::fs::create_dir_all(dir).unwrap();
            output(dir, &["init", "-q", "."]).unwrap();
        }

        // Removed on the way out by a guard rather than by the three lines
        // that used to follow the call, because these are *process*-global and
        // a panic between setting and unsetting them leaks them into every
        // later git in the run — including the ones that build fixtures for
        // other tests, which would then be built in the repository named here
        // instead of the one they name. The mutex above stops two tests
        // overlapping; only this stops one test poisoning the rest.
        let planted = InheritedEnv::set([
            ("GIT_DIR", inherited.join(".git")),
            ("GIT_WORK_TREE", inherited.clone()),
            ("GIT_INDEX_FILE", inherited.join(".git/index")),
        ]);
        let answered = output(&aimed_at, &["rev-parse", "--absolute-git-dir"]);
        drop(planted);

        let answered = answered.expect("rev-parse must work in a repository");
        assert!(
            answered.starts_with(aimed_at.to_str().unwrap()),
            "`-C` was overridden by the inherited environment: {answered}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The guard on the `-C`/`current_dir` pairing, checked rather than
    /// merely commented.
    ///
    /// It is what makes every other test in the workspace an assertion that no
    /// store path reaches git relative: a resolution that forgot to anchor one
    /// would trip this in whichever test first spawned git against it, instead
    /// of shipping a build whose every save fails at the last step. Debug only,
    /// because that is where `debug_assert!` exists — the fix a user relies on
    /// is the anchoring in `paths::resolve_plan_path`, not this.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "relative directory")]
    fn a_relative_directory_is_refused_in_debug_builds() {
        let _ = run(Path::new("some/store.plan"), &["rev-parse", "--git-dir"]);
    }

    /// `.` is the exception, and it has to keep working: the callers that ask
    /// git about the current directory rather than about a store spell it
    /// exactly that way, and it is the one relative name that means the same
    /// thing after being resolved twice.
    ///
    /// Asked in a repository of this test's own making, and asserted against
    /// *that* repository, because the two weaker versions of this test are
    /// both worthless. Reading whatever directory the test binary happens to
    /// run in is a test of somebody's checkout, and turns the suite red for
    /// the wrong reason. Asserting only "git either answered or complained" is
    /// satisfied by every possible outcome, including the exemption being
    /// deleted and the guard firing in a release build. Naming the repo pins
    /// both halves at once: the guard let `.` through, and git acted on the
    /// current directory rather than on some other one.
    #[test]
    fn the_current_directory_is_still_a_directory_git_may_be_asked_about() {
        let _guard = crate::plan::test_support::lock_process_env();
        let root = std::env::temp_dir().join(crate::plan::test_support::scratch_name(
            "forgectl-plan-git-shim-dot",
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        output(&root, &["init", "-q", "."]).unwrap();

        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&root).unwrap();
        let asked = run(Path::new("."), &["rev-parse", "--absolute-git-dir"]);
        std::env::set_current_dir(previous).unwrap();

        assert!(asked.ok, "`.` was not asked about at all: {}", asked.stderr);
        let answered = std::fs::canonicalize(asked.stdout.trim()).unwrap();
        assert_eq!(
            answered,
            std::fs::canonicalize(root.join(".git")).unwrap(),
            "`.` reached git as some directory other than the current one"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_non_utf8_path_is_refused_rather_than_mangled() {
        assert_eq!(arg(Path::new("/tmp/plain")).unwrap(), "/tmp/plain");

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let bad = std::path::PathBuf::from(std::ffi::OsStr::from_bytes(b"/tmp/\xff"));
            let err = arg(&bad).expect_err("a non-UTF-8 path should be refused");
            assert!(err.contains("not valid UTF-8"), "{err}");
        }
    }
}
