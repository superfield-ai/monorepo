//! Cutting and checking a signed `sf` release in a test: git with signing off, an openssl-made release
//! key, the real release tool, and verification with the `openssl` binary alone.
//!
//! The release tool builds `sf` from a clean clone of the tag, so every tagged repository here must build.
//! None of them is cloned from the checkout's own git, because CI mounts a worktree whose `.git` file
//! names a host path that does not exist inside the CI container.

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

/// What the small `sf` of [`tagged_repo`] prints. A released artifact that prints it was built from the
/// tagged commit.
pub const SMALL_SF_SAYS: &str = "small sf built from the tagged commit";

/// The variable an ignored local Cargo config sets in [`tagged_repo`]. The small `sf` prints its value
/// when the build saw it. A release built in place, not from a clean clone, gives itself away.
pub const LEAK_VAR: &str = "SF_RELEASE_TEST_LEAK";

fn commit_and_tag(repo: &Path, tag: &str) -> String {
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", "one"]);
    git(repo, &["tag", tag]);
    let head = run(Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "HEAD"]));
    String::from_utf8(head.stdout).unwrap().trim().to_string()
}

/// Make `repo` a fresh repository with one commit tagged `tag`, and return that commit.
///
/// The commit holds a small package named `superfield-platform`. Its `sf` prints [`SMALL_SF_SAYS`]. A
/// release of it builds in about a second. The repository also has an ignored `.cargo/config.toml` that
/// sets [`LEAK_VAR`]. `git status` calls the tree clean. A build in place would still see the setting.
pub fn tagged_repo(repo: &Path, tag: &str) -> String {
    std::fs::create_dir_all(repo.join(".cargo")).unwrap();
    git(repo, &["init", "-q"]);
    std::fs::write(
        repo.join("Cargo.toml"),
        "[workspace]\n\n[package]\nname = \"superfield-platform\"\nversion = \"0.0.1\"\nedition = \"2021\"\n\n\
         [[bin]]\nname = \"sf\"\npath = \"sf.rs\"\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("Cargo.lock"),
        "version = 4\n\n[[package]]\nname = \"superfield-platform\"\nversion = \"0.0.1\"\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("sf.rs"),
        format!(
            "fn main() {{\n    println!(\"{SMALL_SF_SAYS}\");\n    \
             if let Some(v) = option_env!(\"{LEAK_VAR}\") {{\n        println!(\"leaked: {{v}}\");\n    }}\n}}\n"
        ),
    )
    .unwrap();
    std::fs::write(repo.join(".gitignore"), "/target/\n/.cargo/\n").unwrap();
    std::fs::write(
        repo.join(".cargo/config.toml"),
        format!("[env]\n{LEAK_VAR} = \"from an ignored local config\"\n"),
    )
    .unwrap();
    commit_and_tag(repo, tag)
}

/// Make `repo` a fresh repository whose one commit, tagged `tag`, holds a copy of this monorepo's source
/// tree. Return that commit. The release tool builds the real `sf` from it.
///
/// The copy walks the files on disk and skips `.git`, `target`, `node_modules`, and `.forge-tmp`. It never runs git
/// against the checkout. It also skips any directory that holds `repo`: when `TMPDIR` is inside the tree (flowd
/// sets it to `<workspace>/.forge-tmp` in CI), the copy would otherwise descend into itself until a name passes
/// the 255 byte limit.
pub fn tagged_source_repo(repo: &Path, tag: &str) -> String {
    let root = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("..");
    std::fs::create_dir_all(repo).unwrap();
    let dest = repo.canonicalize().unwrap();
    copy_tree(&root, repo, &dest);
    git(repo, &["init", "-q"]);
    commit_and_tag(repo, tag)
}

fn copy_tree(from: &Path, to: &Path, dest: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        if [".git", "target", "node_modules", ".forge-tmp"].contains(&&*name.to_string_lossy()) {
            continue;
        }
        let (src, dst) = (entry.path(), to.join(&name));
        let kind = entry.file_type().unwrap();
        if kind.is_dir() && dest.starts_with(src.canonicalize().unwrap()) {
            continue;
        }
        if kind.is_symlink() {
            std::os::unix::fs::symlink(std::fs::read_link(&src).unwrap(), &dst).unwrap();
        } else if kind.is_dir() {
            copy_tree(&src, &dst, dest);
        } else if kind.is_file() {
            std::fs::copy(&src, &dst).unwrap();
        }
    }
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

/// The release tool on `repo`, ready to run. It builds `sf` from a clean clone of the tag.
pub fn release_command(repo: &Path, version: &str, key: &Path, out: &Path) -> Command {
    let mut cmd = Command::new(
        &*std::env::var("CARGO_BIN_EXE_superfield-platform")
            .unwrap()
            .leak(),
    );
    cmd.arg("release")
        .args(["--version", version, "--key"])
        .arg(key)
        .arg("--out")
        .arg(out)
        .arg("--repo")
        .arg(repo);
    cmd
}

/// The release tool on `repo`, run to the end.
pub fn release_tool(repo: &Path, version: &str, key: &Path, out: &Path) -> Output {
    release_command(repo, version, key, out).output().unwrap()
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
