//! The off-host copy of a backup (`platform/docs/operator-runbook.md`, "Backup", step 5): the real Platform
//! binary copies a backup to a second directory, verifies it by digest, and a restore from the fetched copy
//! returns the same refs as a restore from the local backup. The second directory stands in for an off-host
//! destination. No second host and no network are involved.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::acceptance::restore::{backup_key, must_succeed, platform, refs, repo, text};

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let d = std::env::temp_dir().join(format!(
            "platform-offhost-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn git_ok(args: &[&str]) {
    let out = Command::new("git")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .args(["-c", "user.email=t@example.com", "-c", "user.name=T"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

/// A data directory with one repository that has two commits, a branch and a tag.
fn data_dir(tmp: &Dir) -> PathBuf {
    let data = tmp.0.join("data");
    let work = tmp.0.join("work");
    git_ok(&["init", "--quiet", "-b", "main", s(&work)]);
    for (i, body) in ["first", "second"].iter().enumerate() {
        std::fs::write(work.join("README.md"), body.repeat(4000)).unwrap();
        git_ok(&["-C", s(&work), "add", "README.md"]);
        git_ok(&["-C", s(&work), "commit", "--quiet", "-m", &i.to_string()]);
    }
    git_ok(&["-C", s(&work), "tag", "v1"]);
    git_ok(&["-C", s(&work), "branch", "feature"]);
    let bare = repo(&data, "acme", "app");
    std::fs::create_dir_all(bare.parent().unwrap()).unwrap();
    git_ok(&["clone", "--quiet", "--bare", s(&work), s(&bare)]);
    data
}

fn copy_cmd(cmd: &str, args: &[&str]) -> Output {
    Command::new(
        &*std::env::var("CARGO_BIN_EXE_superfield-platform")
            .unwrap()
            .leak(),
    )
    .arg(cmd)
    .args(args)
    .output()
    .unwrap()
}

#[test]
fn a_restore_from_the_off_host_copy_matches_a_restore_from_the_local_backup() {
    let tmp = Dir::new("roundtrip");
    let data = data_dir(&tmp);
    let backup = tmp.0.join("backup-0000000000001");
    must_succeed(platform("backup", &data, &backup));
    let dest = format!("dir:{}", tmp.0.join("offsite").display());

    let out = must_succeed(copy_cmd("backup-copy", &[s(&backup), &dest]));
    assert!(out.contains("off-host copy complete"), "{out}");
    let copied = tmp.0.join("offsite/backup-0000000000001");
    assert!(copied.join("offhost.json").is_file());
    assert!(copied.join("manifest.sig").is_file());

    // The local backup is gone, as after a host loss. Only the copy remains.
    let fetched = tmp.0.join("fetched/backup-0000000000001");
    let out = must_succeed(copy_cmd(
        "backup-fetch",
        &[&dest, "backup-0000000000001", s(&fetched)],
    ));
    assert!(out.contains("off-host fetch complete"), "{out}");
    // The key is the backup's own, kept outside it: `<backup>.key.pem` beside the original directory.
    let key = backup_key(&backup);
    std::fs::rename(&backup, tmp.0.join("local-backup")).unwrap();
    let restored_local = tmp.0.join("restored-local");
    let restored_remote = tmp.0.join("restored-remote");
    for (dir, target) in [
        (tmp.0.join("local-backup"), &restored_local),
        (fetched.clone(), &restored_remote),
    ] {
        let out = Command::new(
            &*std::env::var("CARGO_BIN_EXE_superfield-platform")
                .unwrap()
                .leak(),
        )
        .args(["restore", s(&dir)])
        .env("PLATFORM_DATA_DIR", target)
        .env("PLATFORM_BACKUP_KEY", &key)
        .output()
        .unwrap();
        let t = must_succeed(out);
        assert!(t.contains("restore complete:"), "{t}");
    }
    let want = refs(&repo(&data, "acme", "app"));
    assert!(want.len() >= 3, "main, feature and v1: {want:?}");
    assert_eq!(refs(&repo(&restored_local, "acme", "app")), want);
    assert_eq!(refs(&repo(&restored_remote, "acme", "app")), want);
}

#[test]
fn defeat_corrupted_copied_bytes_are_refused_and_no_restore_follows() {
    let tmp = Dir::new("defeat");
    let data = data_dir(&tmp);
    let backup = tmp.0.join("backup-0000000000002");
    must_succeed(platform("backup", &data, &backup));
    let dest = format!("dir:{}", tmp.0.join("offsite").display());
    must_succeed(copy_cmd("backup-copy", &[s(&backup), &dest]));

    let bundle = tmp
        .0
        .join("offsite/backup-0000000000002/repos/acme/app.bundle");
    let mut bytes = std::fs::read(&bundle).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0x01;
    std::fs::write(&bundle, bytes).unwrap();

    let fetched = tmp.0.join("fetched");
    let out = copy_cmd(
        "backup-fetch",
        &[&dest, "backup-0000000000002", s(&fetched)],
    );
    assert!(!out.status.success(), "a damaged copy was accepted");
    let t = text(&out);
    assert!(
        t.contains("is damaged") && t.contains("Nothing was placed"),
        "{t}"
    );
    assert!(!fetched.exists(), "a refused fetch placed a directory");
}

#[test]
fn a_destination_that_is_not_built_is_refused_by_name() {
    let tmp = Dir::new("scheme");
    let data = data_dir(&tmp);
    let backup = tmp.0.join("backup-0000000000003");
    must_succeed(platform("backup", &data, &backup));
    let out = copy_cmd("backup-copy", &[s(&backup), "s3://bucket/backups"]);
    assert!(!out.status.success());
    assert!(text(&out).contains("not built"), "{}", text(&out));
}
