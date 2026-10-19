//! Repository backup and restore, end to end (`docs/architecture.md`, "Repository backup and restore"): the
//! real Platform binary without a database, the real `git` client over smart HTTP, and throwaway data
//! directories. A restore returns the refs at the backup point. A backup taken while pushes run restores to
//! complete history. A damaged, tampered, or partial backup is reported as a failure and places nothing.

mod common;

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sha2::{Digest, Sha256};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let d = std::env::temp_dir().join(format!(
            "platform-backup-{tag}-{}-{}",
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

struct Server {
    child: Child,
    port: u16,
    token: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    fn start(data: &Path) -> Server {
        let (child, port) = common::spawn_ready(
            Command::new(env!("CARGO_BIN_EXE_superfield-platform"))
                .env("PLATFORM_TOKEN", TOKEN)
                .env("PLATFORM_DATA_DIR", data)
                // The busy test pushes for as long as its backups run. Slow backups let it pass the default
                // burst of 20, and the edge then answers 429. The push rate cap is not under test here
                // (`git_quotas.rs` tests it).
                .env("PLATFORM_GIT_PUSH_BURST", "100000")
                .stderr(Stdio::null()),
        );
        let mut server = Server {
            child,
            port,
            token: String::new(),
        };
        let body = r#"{"sub":"backup","scopes":["repo:create","git:read","git:write"]}"#;
        let res = server.post("/v1/tokens", TOKEN, body);
        assert!(res.starts_with("HTTP/1.1 201"), "{res}");
        let start = res.find("\"token\":\"").expect("a token in the reply") + 9;
        server.token = res[start..].split('"').next().unwrap().to_string();
        server
    }

    fn post(&self, path: &str, bearer: &str, body: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        write!(
            s,
            "POST {path} HTTP/1.1\r\nHost: t\r\nConnection: close\r\nAuthorization: Bearer {bearer}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        out
    }

    fn create_repo(&self, owner: &str, name: &str) {
        let body = format!(r#"{{"owner":"{owner}","name":"{name}"}}"#);
        let res = self.post("/v1/repos", &self.token, &body);
        assert!(res.starts_with("HTTP/1.1 201"), "{res}");
    }

    fn url(&self, owner: &str, name: &str) -> String {
        format!("http://127.0.0.1:{}/git/{owner}/{name}.git", self.port)
    }

    fn auth(&self) -> String {
        format!("http.extraHeader=Authorization: Bearer {}", self.token)
    }
}

/// `git` with no inherited repository: every call names its directory with `-C` or `--git-dir`, always a
/// temporary one, so no test ever touches the repository checkout.
fn git(args: &[&str]) -> Output {
    let mut cmd = Command::new("git");
    for var in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
    ] {
        cmd.env_remove(var);
    }
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .args(["-c", "user.email=test@example.com", "-c", "user.name=Test"])
        .args(args)
        .output()
        .unwrap()
}

fn git_ok(args: &[&str]) -> String {
    let out = git(args);
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

/// A working clone of `owner/name` on `server`.
fn clone(server: &Server, owner: &str, name: &str, into: &Path) {
    git_ok(&[
        "-c",
        &server.auth(),
        "clone",
        "--quiet",
        &server.url(owner, name),
        s(into),
    ]);
}

/// Commit `content` to `file` in the working clone and push it. Returns the new commit.
fn push(server: &Server, work: &Path, file: &str, content: &str) -> String {
    std::fs::write(work.join(file), content).unwrap();
    git_ok(&["-C", s(work), "add", file]);
    git_ok(&["-C", s(work), "commit", "--quiet", "-m", file]);
    let sha = git_ok(&["-C", s(work), "rev-parse", "HEAD"]);
    git_ok(&[
        "-C",
        s(work),
        "-c",
        &server.auth(),
        "push",
        "--quiet",
        "origin",
        "HEAD:main",
    ]);
    sha
}

fn refs(bare: &Path) -> BTreeMap<String, String> {
    git_ok(&[
        "--git-dir",
        s(bare),
        "for-each-ref",
        "--format=%(refname) %(objectname)",
    ])
    .lines()
    .filter_map(|l| l.split_once(' '))
    .map(|(r, o)| (r.to_string(), o.to_string()))
    .collect()
}

fn repo(data: &Path, owner: &str, name: &str) -> PathBuf {
    data.join("repos").join(owner).join(format!("{name}.git"))
}

fn platform(cmd: &str, data: &Path, dir: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_superfield-platform"))
        .args([cmd, s(dir)])
        .env("PLATFORM_DATA_DIR", data)
        .output()
        .unwrap()
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn must_succeed(out: Output) -> String {
    assert!(out.status.success(), "{}", text(&out));
    text(&out)
}

fn must_fail(out: Output) -> String {
    let t = text(&out);
    assert!(!out.status.success(), "a failure reported success: {t}");
    assert!(
        !t.contains("backup complete") && !t.contains("restore complete"),
        "a failure claimed completion: {t}"
    );
    t
}

#[test]
fn a_restore_returns_the_refs_at_the_backup_point() {
    let tmp = Dir::new("point");
    let data = tmp.0.join("data");
    let server = Server::start(&data);
    for (owner, name) in [
        ("acme", "app"),
        ("acme", "lib"),
        ("acme", "blank"),
        ("beta", "tool"),
    ] {
        server.create_repo(owner, name);
    }
    let app = tmp.0.join("app");
    clone(&server, "acme", "app", &app);
    push(&server, &app, "README.md", "first");
    let at_backup = push(&server, &app, "README.md", "second");
    git_ok(&["-C", s(&app), "tag", "v1"]);
    git_ok(&[
        "-C",
        s(&app),
        "-c",
        &server.auth(),
        "push",
        "--quiet",
        "origin",
        "v1",
    ]);
    git_ok(&["-C", s(&app), "branch", "feature"]);
    git_ok(&[
        "-C",
        s(&app),
        "-c",
        &server.auth(),
        "push",
        "--quiet",
        "origin",
        "feature",
    ]);
    for (owner, name) in [("acme", "lib"), ("beta", "tool")] {
        let work = tmp.0.join(name);
        clone(&server, owner, name, &work);
        push(&server, &work, "src.txt", name);
    }
    let names = [
        ("acme", "app"),
        ("acme", "lib"),
        ("acme", "blank"),
        ("beta", "tool"),
    ];
    let expected: Vec<_> = names
        .iter()
        .map(|(o, n)| refs(&repo(&data, o, n)))
        .collect();
    assert!(expected[2].is_empty(), "blank stays empty");

    let backup = tmp.0.join("backup");
    let out = must_succeed(platform("backup", &data, &backup));
    assert!(out.contains("backup complete: 4 repositories"), "{out}");

    // Pushes after the backup point must not appear in the restore.
    let later = push(&server, &app, "README.md", "third");
    assert_ne!(
        refs(&repo(&data, "acme", "app"))["refs/heads/main"],
        at_backup
    );

    let fresh = tmp.0.join("fresh");
    let out = must_succeed(platform("restore", &fresh, &backup));
    assert!(out.contains("restore complete: 4 repositories"), "{out}");
    for ((owner, name), want) in names.iter().zip(&expected) {
        assert_eq!(&refs(&repo(&fresh, owner, name)), want, "{owner}/{name}");
    }
    assert_eq!(
        refs(&repo(&fresh, "acme", "app"))["refs/heads/main"],
        at_backup
    );

    // The restored data directory serves Git: clone the backup point, then push to it.
    drop(server);
    let restored = Server::start(&fresh);
    let copy = tmp.0.join("copy");
    clone(&restored, "acme", "app", &copy);
    assert_eq!(
        std::fs::read_to_string(copy.join("README.md")).unwrap(),
        "second"
    );
    let pushed = push(&restored, &copy, "README.md", "after restore");
    assert_ne!(pushed, later);
    assert_eq!(
        refs(&repo(&fresh, "acme", "app"))["refs/heads/main"],
        pushed
    );
    let blank = tmp.0.join("blank");
    clone(&restored, "acme", "blank", &blank);
    push(
        &restored,
        &blank,
        "README.md",
        "first in a restored empty repository",
    );
}

#[test]
fn a_backup_taken_while_pushes_run_restores_complete_history() {
    let tmp = Dir::new("busy");
    let data = tmp.0.join("data");
    let server = Arc::new(Server::start(&data));
    server.create_repo("acme", "busy");
    let work = tmp.0.join("work");
    clone(&server, "acme", "busy", &work);
    // Every commit the pusher makes, in order, recorded before its push starts.
    let chain = Arc::new(Mutex::new(vec![push(&server, &work, "f.txt", "0")]));
    let stop = Arc::new(AtomicBool::new(false));
    let pusher = {
        let (server, chain, stop, work) =
            (server.clone(), chain.clone(), stop.clone(), work.clone());
        std::thread::spawn(move || {
            let mut i = 1;
            while !stop.load(Ordering::SeqCst) {
                let blob = format!("{i}\n{}\n", uuid::Uuid::new_v4()).repeat(2000);
                std::fs::write(work.join("f.txt"), &blob).unwrap();
                git_ok(&["-C", s(&work), "add", "f.txt"]);
                git_ok(&["-C", s(&work), "commit", "--quiet", "-m", &i.to_string()]);
                chain
                    .lock()
                    .unwrap()
                    .push(git_ok(&["-C", s(&work), "rev-parse", "HEAD"]));
                git_ok(&[
                    "-C",
                    s(&work),
                    "-c",
                    &server.auth(),
                    "push",
                    "--quiet",
                    "origin",
                    "HEAD:main",
                ]);
                i += 1;
            }
        })
    };
    while chain.lock().unwrap().len() < 3 {
        std::thread::sleep(Duration::from_millis(10));
    }
    let before = chain.lock().unwrap().len();
    let mut backups = Vec::new();
    for i in 0..6 {
        let dir = tmp.0.join(format!("backup-{i}"));
        must_succeed(platform("backup", &data, &dir));
        backups.push(dir);
        std::thread::sleep(Duration::from_millis(30));
    }
    let after = chain.lock().unwrap().len();
    stop.store(true, Ordering::SeqCst);
    pusher
        .join()
        .expect("every push succeeded during the backups");
    assert!(
        after > before,
        "pushes ran during the backups ({before} then {after})"
    );

    let chain = chain.lock().unwrap().clone();
    let mut seen = std::collections::BTreeSet::new();
    for (i, dir) in backups.iter().enumerate() {
        let fresh = tmp.0.join(format!("fresh-{i}"));
        must_succeed(platform("restore", &fresh, dir));
        let bare = repo(&fresh, "acme", "busy");
        let main = refs(&bare)["refs/heads/main"].clone();
        let pos = chain
            .iter()
            .position(|c| *c == main)
            .unwrap_or_else(|| panic!("backup {i} holds a commit nobody pushed: {main}"));
        // The whole chain up to that commit is there, and Git finds nothing missing.
        let count = git_ok(&[
            "--git-dir",
            s(&bare),
            "rev-list",
            "--count",
            "refs/heads/main",
        ]);
        assert_eq!(count, (pos + 1).to_string(), "backup {i}");
        git_ok(&["--git-dir", s(&bare), "fsck", "--full", "--no-progress"]);
        seen.insert(main);
    }
    assert!(!seen.is_empty());
}

/// One backup of one repository with two commits, for the failure cases.
fn one_backup(tmp: &Dir) -> (PathBuf, PathBuf) {
    let data = tmp.0.join("data");
    let server = Server::start(&data);
    server.create_repo("acme", "app");
    let work = tmp.0.join("work");
    clone(&server, "acme", "app", &work);
    push(&server, &work, "README.md", &"first\n".repeat(5000));
    push(&server, &work, "README.md", "second");
    let backup = tmp.0.join("backup");
    must_succeed(platform("backup", &data, &backup));
    (data, backup)
}

fn bundle(backup: &Path) -> PathBuf {
    backup.join("repos/acme/app.bundle")
}

fn manifest(backup: &Path) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(backup.join("manifest.json")).unwrap()).unwrap()
}

fn set_manifest(backup: &Path, doc: &serde_json::Value) {
    std::fs::write(backup.join("manifest.json"), doc.to_string()).unwrap();
}

fn assert_nothing_placed(fresh: &Path) {
    assert!(
        !repo(fresh, "acme", "app").exists(),
        "a failed restore placed a repository"
    );
    let leftovers: Vec<_> = std::fs::read_dir(fresh)
        .map(|d| d.flatten().map(|e| e.file_name()).collect())
        .unwrap_or_default();
    assert!(
        !leftovers
            .iter()
            .any(|n| n.to_string_lossy().starts_with(".restore-")),
        "staging was left behind: {leftovers:?}"
    );
}

#[test]
fn a_damaged_or_partial_backup_is_reported_as_a_failure() {
    let tmp = Dir::new("damaged");
    let (_data, backup) = one_backup(&tmp);
    let original = std::fs::read(bundle(&backup)).unwrap();
    let doc = manifest(&backup);

    // The control: this backup restores.
    must_succeed(platform("restore", &tmp.0.join("control"), &backup));

    // One flipped byte in the bundle: the digest check refuses it.
    let mut bad = original.clone();
    let mid = bad.len() / 2;
    bad[mid] ^= 0x55;
    std::fs::write(bundle(&backup), &bad).unwrap();
    let fresh = tmp.0.join("flipped");
    let t = must_fail(platform("restore", &fresh, &backup));
    assert!(t.contains("acme/app") && t.contains("SHA-256"), "{t}");
    assert_nothing_placed(&fresh);

    // The same damage with a manifest that agrees with it: Git's own object checks still refuse it.
    let mut forged = doc.clone();
    let digest: String = Sha256::digest(&bad)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    forged["repositories"][0]["sha256"] = digest.into();
    set_manifest(&backup, &forged);
    let fresh = tmp.0.join("forged");
    let t = must_fail(platform("restore", &fresh, &backup));
    assert!(t.contains("acme/app"), "{t}");
    assert_nothing_placed(&fresh);

    // A truncated bundle, as from a backup cut short, with a matching digest.
    let cut = &original[..original.len() / 2];
    std::fs::write(bundle(&backup), cut).unwrap();
    let mut forged = doc.clone();
    let digest: String = Sha256::digest(cut)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    forged["repositories"][0]["sha256"] = digest.into();
    set_manifest(&backup, &forged);
    let fresh = tmp.0.join("truncated");
    must_fail(platform("restore", &fresh, &backup));
    assert_nothing_placed(&fresh);

    // An intact bundle whose manifest names other refs: the ref comparison refuses it.
    std::fs::write(bundle(&backup), &original).unwrap();
    let mut forged = doc.clone();
    forged["repositories"][0]["refs"]["refs/heads/main"] = "0".repeat(40).into();
    set_manifest(&backup, &forged);
    let fresh = tmp.0.join("refs");
    let t = must_fail(platform("restore", &fresh, &backup));
    assert!(t.contains("do not match the manifest"), "{t}");
    assert_nothing_placed(&fresh);

    // A bundle that is missing.
    set_manifest(&backup, &doc);
    std::fs::remove_file(bundle(&backup)).unwrap();
    let fresh = tmp.0.join("missing");
    must_fail(platform("restore", &fresh, &backup));
    assert_nothing_placed(&fresh);

    // No manifest: a partial backup. Restore refuses it.
    std::fs::write(bundle(&backup), &original).unwrap();
    std::fs::remove_file(backup.join("manifest.json")).unwrap();
    let fresh = tmp.0.join("partial");
    let t = must_fail(platform("restore", &fresh, &backup));
    assert!(t.contains("manifest"), "{t}");
    assert_nothing_placed(&fresh);
}

#[test]
fn a_restore_never_overwrites_a_repository() {
    let tmp = Dir::new("overwrite");
    let (data, backup) = one_backup(&tmp);
    let before = refs(&repo(&data, "acme", "app"));
    let t = must_fail(platform("restore", &data, &backup));
    assert!(t.contains("already exists"), "{t}");
    assert_eq!(refs(&repo(&data, "acme", "app")), before);
}

#[test]
fn a_backup_that_cannot_read_a_repository_fails_without_a_manifest() {
    let tmp = Dir::new("unreadable");
    let (data, _) = one_backup(&tmp);
    // Lose every object in the repository, so its refs point at nothing.
    let objects = repo(&data, "acme", "app").join("objects");
    std::fs::remove_dir_all(&objects).unwrap();
    std::fs::create_dir_all(objects.join("pack")).unwrap();
    std::fs::create_dir_all(objects.join("info")).unwrap();
    let backup = tmp.0.join("second");
    let t = must_fail(platform("backup", &data, &backup));
    assert!(t.contains("backup failed") && t.contains("acme/app"), "{t}");
    assert!(!backup.join("manifest.json").exists());
    // What it left behind is refused as a backup.
    let t = must_fail(platform("restore", &tmp.0.join("fresh"), &backup));
    assert!(t.contains("manifest"), "{t}");

    // A stray file where a repository should be is a failure too, never a silent skip.
    let tmp = Dir::new("stray");
    let (data, _) = one_backup(&tmp);
    std::fs::write(data.join("repos/acme/notes.txt"), "x").unwrap();
    let backup = tmp.0.join("second");
    let t = must_fail(platform("backup", &data, &backup));
    assert!(t.contains("is not a repository"), "{t}");
    assert!(!backup.join("manifest.json").exists());

    // A backup refuses a directory that already holds files, so it never mixes two backups.
    std::fs::remove_file(data.join("repos/acme/notes.txt")).unwrap();
    let busy = tmp.0.join("busy");
    std::fs::create_dir_all(&busy).unwrap();
    std::fs::write(busy.join("old"), "x").unwrap();
    must_fail(platform("backup", &data, &busy));
}
