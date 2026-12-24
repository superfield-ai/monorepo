//! The restore scenario: a restore returns the refs at the backup point, against any Platform Target.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use super::Target;

/// What the scenario's agent may do: create a repository, clone it, and push to it.
const AGENT_SCOPES: &[&str] = &["repo:create", "git:read", "git:write"];

/// The repositories the scenario creates, as `(owner, name)`.
const REPOS: [(&str, &str); 4] = [
    ("acme", "app"),
    ("acme", "lib"),
    ("acme", "blank"),
    ("beta", "tool"),
];

/// A restore returns the refs at the backup point.
///
/// `source` is the running Platform whose repositories live under `data_dir` (`data_dir/repos/<owner>/<name>.git`).
/// `scratch` holds the backup, the restore output, and the working clones. `restored` starts a Platform on the
/// restore output directory. It returns the Platform's Target and the data directory that Platform writes to. The
/// two differ on a deployed edge, whose volume is a copy of the restore output. The caller keeps that Platform's
/// guard alive. The source Platform stays running while the restore is checked, because the scenario must read
/// its repositories first.
pub fn restore_returns_refs_at_backup_point(
    source: &Target,
    data_dir: &Path,
    scratch: &Path,
    restored: &mut dyn FnMut(&Path) -> (Target, PathBuf),
) {
    let agent = source.mint("backup", AGENT_SCOPES);
    for (owner, name) in REPOS {
        source.create_repo(&agent, owner, name);
    }
    let app = scratch.join("app");
    clone(source, &agent, scratch, "acme", "app", &app);
    push(source, &agent, &app, "README.md", "first");
    let at_backup = push(source, &agent, &app, "README.md", "second");
    source.git_ok(None, &app, &["tag", "v1"]);
    source.git_ok(Some(&agent), &app, &["push", "--quiet", "origin", "v1"]);
    source.git_ok(None, &app, &["branch", "feature"]);
    source.git_ok(
        Some(&agent),
        &app,
        &["push", "--quiet", "origin", "feature"],
    );
    for (owner, name) in [("acme", "lib"), ("beta", "tool")] {
        let work = scratch.join(name);
        clone(source, &agent, scratch, owner, name, &work);
        push(source, &agent, &work, "src.txt", name);
    }
    let expected: Vec<_> = REPOS
        .iter()
        .map(|(o, n)| refs(&repo(data_dir, o, n)))
        .collect();
    assert!(expected[2].is_empty(), "blank stays empty");

    let backup = scratch.join("backup");
    let out = must_succeed(platform("backup", data_dir, &backup));
    assert!(
        out.contains("backup complete: 4 repositories, 0 snapshots, and 0 artifact files"),
        "{out}"
    );

    // Pushes after the backup point must not appear in the restore.
    let later = push(source, &agent, &app, "README.md", "third");
    assert_ne!(
        refs(&repo(data_dir, "acme", "app"))["refs/heads/main"],
        at_backup
    );

    let fresh = scratch.join("fresh");
    let out = must_succeed(platform("restore", &fresh, &backup));
    assert!(
        out.contains("restore complete: 4 repositories, 0 snapshots, and 0 artifact files"),
        "{out}"
    );
    for ((owner, name), want) in REPOS.iter().zip(&expected) {
        assert_eq!(&refs(&repo(&fresh, owner, name)), want, "{owner}/{name}");
    }
    assert_eq!(
        refs(&repo(&fresh, "acme", "app"))["refs/heads/main"],
        at_backup
    );

    // The restored data directory serves Git: clone the backup point, then push to it.
    let (target, served) = restored(&fresh);
    let agent = target.mint("backup", AGENT_SCOPES);
    let copy = scratch.join("copy");
    clone(&target, &agent, scratch, "acme", "app", &copy);
    assert_eq!(
        std::fs::read_to_string(copy.join("README.md")).unwrap(),
        "second"
    );
    let pushed = push(&target, &agent, &copy, "README.md", "after restore");
    assert_ne!(pushed, later);
    assert_eq!(
        refs(&repo(&served, "acme", "app"))["refs/heads/main"],
        pushed
    );
    let blank = scratch.join("blank");
    clone(&target, &agent, scratch, "acme", "blank", &blank);
    push(
        &target,
        &agent,
        &blank,
        "README.md",
        "first in a restored empty repository",
    );
}

/// Clone `owner/name` from `target` into `into`, as the agent holding `token`. `scratch` is the directory
/// `git` runs in, since `into` does not exist yet.
fn clone(target: &Target, token: &str, scratch: &Path, owner: &str, name: &str, into: &Path) {
    target.git_ok(
        Some(token),
        scratch,
        &["clone", "--quiet", &target.git_url(owner, name), s(into)],
    );
}

/// Commit `content` to `file` in the working clone `work` and push it to `main`. Returns the new commit.
fn push(target: &Target, token: &str, work: &Path, file: &str, content: &str) -> String {
    std::fs::write(work.join(file), content).unwrap();
    target.git_ok(None, work, &["add", file]);
    target.git_ok(None, work, &["commit", "--quiet", "-m", file]);
    let sha = target
        .git_ok(None, work, &["rev-parse", "HEAD"])
        .trim()
        .to_string();
    target.git_ok(
        Some(token),
        work,
        &["push", "--quiet", "origin", "HEAD:main"],
    );
    sha
}

/// The refs of the bare repository at `bare`, as name to object id.
pub fn refs(bare: &Path) -> BTreeMap<String, String> {
    let out = Command::new("git")
        .arg("--git-dir")
        .arg(bare)
        .args(["for-each-ref", "--format=%(refname) %(objectname)"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "for-each-ref {}: {}",
        bare.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.split_once(' '))
        .map(|(r, o)| (r.to_string(), o.to_string()))
        .collect()
}

/// The bare repository `owner/name` under a data directory.
pub fn repo(data: &Path, owner: &str, name: &str) -> PathBuf {
    data.join("repos").join(owner).join(format!("{name}.git"))
}

/// Run `superfield-platform <cmd> <dir>` with `data` as its data directory and the backup's own key
/// ([`backup_key`]) as `PLATFORM_BACKUP_KEY`.
pub fn platform(cmd: &str, data: &Path, dir: &Path) -> Output {
    Command::new(
        &*std::env::var("CARGO_BIN_EXE_superfield-platform")
            .unwrap()
            .leak(),
    )
    .args([cmd, s(dir)])
    .env("PLATFORM_DATA_DIR", data)
    .env("PLATFORM_BACKUP_KEY", backup_key(dir))
    .output()
    .unwrap()
}

/// The backup key for the backup at `dir`: `<dir>.key.pem` beside it, outside the backup, mode 0600. It is made
/// on first use, so a backup and its restores share it.
pub fn backup_key(dir: &Path) -> PathBuf {
    use p256::pkcs8::{EncodePrivateKey, LineEnding};
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let path = dir.with_extension("key.pem");
    if !path.exists() {
        let key = melt_auth::token::generate_signing_key().unwrap();
        let pem = key.to_pkcs8_pem(LineEnding::LF).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .unwrap()
            .write_all(pem.as_bytes())
            .unwrap();
    }
    path
}

/// Sign the backup at `dir`'s `manifest.json` again with its key, as an attacker who holds the key could.
pub fn resign(dir: &Path) {
    use p256::ecdsa::signature::Signer;
    use p256::ecdsa::{Signature, SigningKey};
    use p256::pkcs8::DecodePrivateKey;
    let pem = std::fs::read_to_string(backup_key(dir)).unwrap();
    let key = SigningKey::from_pkcs8_pem(&pem).unwrap();
    let sig: Signature = key.sign(&std::fs::read(dir.join("manifest.json")).unwrap());
    std::fs::write(dir.join("manifest.sig"), sig.to_der().as_bytes()).unwrap();
}

/// The stdout and stderr of a command, together.
pub fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// The command must succeed. Returns its output text.
pub fn must_succeed(out: Output) -> String {
    assert!(out.status.success(), "{}", text(&out));
    text(&out)
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}
