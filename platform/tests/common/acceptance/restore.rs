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

// SCOUT(platform-backup-covers-snapshots-and-artifacts) EDIT: this scenario runs platform("backup", ..) then platform("restore", ..)
// into a fresh data dir; if restore needs the manifest key, supply it here. It is Stage 3 criterion 4's caller
// (tests/stage3_acceptance.rs), so the deployed-edge restore changes too.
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
    // SCOUT(platform-backup-covers-snapshots-and-artifacts) EDIT: this asserts the exact completion text; backup.rs
    // run_cli's `backup complete: {n} repositories` message changes if snapshots and artifacts are counted (see the
    // backup.rs run_cli marker). Stage 3 criterion 4 (tests/stage3_acceptance.rs) runs this too.
    assert!(out.contains("backup complete: 4 repositories"), "{out}");

    // Pushes after the backup point must not appear in the restore.
    let later = push(source, &agent, &app, "README.md", "third");
    assert_ne!(
        refs(&repo(data_dir, "acme", "app"))["refs/heads/main"],
        at_backup
    );

    let fresh = scratch.join("fresh");
    let out = must_succeed(platform("restore", &fresh, &backup));
    // SCOUT(platform-backup-covers-snapshots-and-artifacts) EDIT: this asserts the exact completion text; backup.rs
    // run_cli's `restore complete` message changes if snapshots and artifacts are counted (see the backup.rs run_cli
    // marker).
    assert!(out.contains("restore complete: 4 repositories"), "{out}");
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

// SCOUT(platform-backup-covers-snapshots-and-artifacts) EDIT: this is the one helper every backup and restore test goes
// through (git_backup.rs busy test, damaged-backup test, overwrite test, restore scenario). Restore needs the manifest
// key and the fresh restore data dir has no signing.key, so pass the key (flag or env) here, for restore and backup
// alike.
/// Run `superfield-platform <cmd> <dir>` with `data` as its data directory.
pub fn platform(cmd: &str, data: &Path, dir: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_superfield-platform"))
        .args([cmd, s(dir)])
        .env("PLATFORM_DATA_DIR", data)
        .output()
        .unwrap()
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
