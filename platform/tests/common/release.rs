//! Cutting and checking a signed `sf` release in a test: git with signing off, an openssl-made release
//! key, the real release tool, and verification with the `openssl` binary alone.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// Run a command that must succeed, and return its output.
pub fn run(cmd: &mut Command) -> Output {
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// `git -C repo ...`, with a throwaway identity and no commit or tag signing.
pub fn git(repo: &Path, args: &[&str]) {
    run(Command::new("git")
        .arg("-C")
        .arg(repo)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "tag.gpgsign=false",
        ])
        .args(args));
}

/// Make `repo` a fresh repository with one commit tagged `tag`, and return that commit.
///
/// The release tool reads only the tag and its commit, and the artifact comes from `--artifact`, so a
/// one-file tree is enough. The repository is built from nothing. It never clones or reads the
/// checkout's own git, because CI mounts a worktree whose `.git` file names a host path that does not
/// exist inside the CI container.
pub fn tagged_repo(repo: &Path, tag: &str) -> String {
    std::fs::create_dir_all(repo).unwrap();
    git(repo, &["init", "-q"]);
    std::fs::write(repo.join("README"), "release test\n").unwrap();
    git(repo, &["add", "README"]);
    git(repo, &["commit", "-q", "-m", "one"]);
    git(repo, &["tag", tag]);
    let head = run(Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "HEAD"]));
    String::from_utf8(head.stdout).unwrap().trim().to_string()
}

/// A P-256 release key made by openssl at `path`, owner-only.
pub fn openssl_key(path: &Path) -> PathBuf {
    run(Command::new("openssl")
        .args([
            "genpkey",
            "-algorithm",
            "EC",
            "-pkeyopt",
            "ec_paramgen_curve:P-256",
            "-out",
        ])
        .arg(path));
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    path.to_path_buf()
}

/// The release tool on `repo`, with the `sf` this test run built as the artifact.
pub fn release_tool(repo: &Path, version: &str, key: &Path, out: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_superfield-platform"))
        .arg("release")
        .args(["--version", version, "--key"])
        .arg(key)
        .arg("--out")
        .arg(out)
        .arg("--repo")
        .arg(repo)
        .arg("--artifact")
        .arg(env!("CARGO_BIN_EXE_sf"))
        .output()
        .unwrap()
}

/// `openssl dgst -sha256 -verify key.pem -signature manifest.sig manifest.json` in `dir`.
pub fn openssl_verifies(dir: &Path) -> bool {
    Command::new("openssl")
        .args([
            "dgst",
            "-sha256",
            "-verify",
            "key.pem",
            "-signature",
            "manifest.sig",
            "manifest.json",
        ])
        .current_dir(dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success()
}

/// `openssl dgst -sha256 -r`, the lowercase hex digest of a file.
pub fn openssl_sha256(file: &Path) -> String {
    let out = run(Command::new("openssl")
        .args(["dgst", "-sha256", "-r"])
        .arg(file));
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .unwrap()
        .to_string()
}
