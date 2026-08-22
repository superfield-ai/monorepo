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

thread_local! {
    /// How many `git` processes this thread has spawned against a plan store.
    ///
    /// Two things about this are deliberate.
    ///
    /// It is compiled **unconditionally**, not behind `#[cfg(test)]`, because
    /// the assertion it exists for lives in another crate: "`fctl status` makes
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
    SPAWNS.with(|c| c.set(c.get() + 1));
    let mut command = Command::new("git");
    command.arg("-C").arg(dir).args(args);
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
    let result = run(dir, args);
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
/// For the plumbing whose whole answer *is* the exit code — `diff --cached
/// --quiet` on the save path being the one that matters, since exit 0 there
/// means "nothing is staged" and must never read as a failure.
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
        let dir = std::env::temp_dir().join("forgectl-plan-git-shim-mktree");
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

    /// The counter is the whole basis of "`fctl status` spawns nothing against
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
