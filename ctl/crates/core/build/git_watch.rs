// `forge-core-build-script-watches-real-paths`: what cargo watches so the
// version stamp follows the checkout. Included by `build.rs`, and by the tests
// in `build/git_watch_tests.rs`, which build a scratch crate with this build
// script. It lives outside `src/` because it spawns `git`, and `forge-core`'s
// library code spawns no process.
//
// Cargo reruns a build script on every build when a watched path does not
// exist, so only existing paths are returned. `git rev-parse --git-path`
// answers for a worktree too, where `.git` is a file: `HEAD` is the
// worktree's own, refs are in the shared git directory.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The paths to name in `cargo:rerun-if-changed` for the package in
/// `manifest_dir`: `HEAD`, the ref it points at, and the workspace
/// `Cargo.lock`. A path that cannot be found is left out.
pub fn watched_paths(manifest_dir: &Path) -> Vec<PathBuf> {
    let ask = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(manifest_dir)
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    let git_path =
        |name: &str| ask(&["rev-parse", "--git-path", name]).map(|path| manifest_dir.join(path));

    let mut paths: Vec<PathBuf> = git_path("HEAD").into_iter().collect();
    // Fails on a detached HEAD, where `HEAD` itself holds the commit.
    if let Some(loose) = ask(&["symbolic-ref", "-q", "HEAD"]).and_then(|name| git_path(&name)) {
        if loose.exists() {
            paths.push(loose);
        } else {
            // The ref is packed, or has no commit yet. The next commit creates
            // the loose file, which changes the nearest directory above it.
            paths.extend(git_path("packed-refs"));
            paths.extend(
                loose
                    .ancestors()
                    .find(|p| p.is_dir())
                    .map(Path::to_path_buf),
            );
        }
    }
    paths.extend(
        manifest_dir
            .ancestors()
            .map(|dir| dir.join("Cargo.lock"))
            .find(|lock| lock.is_file()),
    );
    paths.retain(|path| path.exists());
    paths
}
