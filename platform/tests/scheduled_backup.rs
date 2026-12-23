//! The scheduled backup (`platform/docs/operator-runbook.md`, "Backup", step 3): the real Platform binary with its
//! sweep on a one second interval, real Postgres for the audit log, and the real `git` client. The sweep takes a
//! backup on its own, each run is audited, and the backup restores with the documented
//! `superfield-platform restore` command. No host, no timer, and no melt-runtime are involved.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use common::acceptance::restore::backup_key;
use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{TestPg, USER};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const DB: &str = "scheduledbackup";

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let d = std::env::temp_dir().join(format!(
            "platform-sched-backup-{tag}-{}-{}",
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

struct Api {
    child: Child,
    port: u16,
}

impl Drop for Api {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn app_role(pg: &TestPg, db: &str) -> Connection {
    Connection::connect(&ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: USER.into(),
        password: Redacted::new(pg.password.clone()),
        database: db.into(),
        timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
        statement_timeout: None,
    })
    .unwrap()
}

fn platform(data: &Path) -> Command {
    let mut cmd = Command::new(
        &*std::env::var("CARGO_BIN_EXE_superfield-platform")
            .unwrap()
            .leak(),
    );
    cmd.env("PLATFORM_TOKEN", TOKEN)
        .env("PLATFORM_DATA_DIR", data)
        .env("PLATFORM_GIT_PUSH_BURST", "100000")
        .env_remove("PLATFORM_BACKUP_INTERVAL_SECS")
        .env_remove("PLATFORM_BACKUP_DIR")
        .env_remove("PLATFORM_BACKUP_KEEP")
        .env_remove("PLATFORM_BACKUP_KEY")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

fn with_db<'a>(cmd: &'a mut Command, pg: &TestPg) -> &'a mut Command {
    cmd.env("MELT_DB_HOST", pg.host)
        .env("MELT_DB_PORT", pg.port.to_string())
        .env("MELT_DB_USER", USER)
        .env("MELT_DB_CREDENTIALS", "ccsd-env-lower-security")
        .env("MELT_DB_NAME", DB)
        .env("MELT_DB_PASSWORD", &pg.password)
        .env(
            "PLATFORM_DB_TIMEOUT_SECS",
            melt_runtime::testpg::CLIENT_TIMEOUT.as_secs().to_string(),
        )
}

fn start(cmd: &mut Command) -> Api {
    let (child, port) = common::spawn_ready(cmd);
    Api { child, port }
}

fn http_post(port: u16, path: &str, body: &str) -> String {
    http_post_as(port, TOKEN, path, body)
}

/// A token the bootstrap token minted, with the scopes a repository and a push need.
fn mint(port: u16) -> String {
    let body = r#"{"sub":"backup","scopes":["repo:create","git:read","git:write"]}"#;
    let res = http_post(port, "/v1/tokens", body);
    assert!(res.starts_with("HTTP/1.1 201"), "{res}");
    let start = res.find("\"token\":\"").expect("a token in the reply") + 9;
    res[start..].split('"').next().unwrap().to_string()
}

fn http_post_as(port: u16, token: &str, path: &str, body: &str) -> String {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(
        s,
        "POST {path} HTTP/1.1\r\nHost: t\r\nConnection: close\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    out
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Create `acme/app` on the server and push one commit. Returns the commit.
fn push_a_commit(api: &Api, work: &Path) -> String {
    let token = mint(api.port);
    let res = http_post_as(
        api.port,
        &token,
        "/v1/repos",
        r#"{"owner":"acme","name":"app"}"#,
    );
    assert!(res.starts_with("HTTP/1.1 201"), "{res}");
    std::fs::create_dir_all(work).unwrap();
    git(work, &["init", "-b", "main"]);
    std::fs::write(work.join("README.md"), "scheduled\n").unwrap();
    git(work, &["add", "."]);
    git(work, &["commit", "-m", "one"]);
    let url = format!("http://127.0.0.1:{}/git/acme/app.git", api.port);
    let header = format!("http.extraHeader=Authorization: Bearer {token}");
    git(work, &["-c", &header, "push", &url, "main"]);
    git(work, &["rev-parse", "HEAD"])
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis()
}

/// The complete backups in `dir` (a directory with a manifest), oldest first.
fn backups(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .map(|it| {
            it.flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("backup-"))
                .filter(|e| e.path().join("manifest.json").is_file())
                .filter_map(|e| e.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

fn wait_for<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(60);
    while Instant::now() < end {
        if let Some(v) = f() {
            return v;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    panic!("timed out waiting for {what}");
}

fn ms_of(label: &str) -> u128 {
    label.strip_prefix("backup-").unwrap().parse().unwrap()
}

#[test]
fn the_sweep_takes_a_backup_audits_each_run_and_the_backup_restores() {
    let tmp = Dir::new("sweep");
    let data = tmp.0.join("data");
    let out = tmp.0.join("backups");
    let pg = melt_runtime::testpg::start();
    pg.psql(&format!("create database {DB}")).unwrap();
    let seeded = with_db(&mut platform(&data), &pg)
        .arg("seed")
        .output()
        .unwrap();
    assert!(
        seeded.status.success(),
        "{}",
        String::from_utf8_lossy(&seeded.stderr)
    );

    let key = backup_key(&tmp.0.join("key"));
    let api = start(
        with_db(&mut platform(&data), &pg)
            .env("PLATFORM_BACKUP_INTERVAL_SECS", "1")
            .env("PLATFORM_BACKUP_DIR", &out)
            .env("PLATFORM_BACKUP_KEEP", "2")
            .env("PLATFORM_BACKUP_KEY", &key),
    );
    let commit = push_a_commit(&api, &tmp.0.join("work"));
    let pushed_at = now_ms();

    // A backup the sweep took after the push, and two more, so the retention has acted.
    let label = wait_for("a backup taken after the push", || {
        backups(&out).into_iter().find(|l| ms_of(l) > pushed_at)
    });
    wait_for("the retention to remove the oldest", || {
        let log = std::fs::read_to_string(out.join("backups.jsonl")).ok()?;
        (log.lines()
            .filter(|l| l.contains("\"removed\":[\"backup-"))
            .count()
            >= 1)
            .then_some(())
    });
    drop(api);

    // Retention: at most two complete backups.
    assert!(backups(&out).len() <= 2, "{:?}", backups(&out));

    // Every run is audited. The row for the first post-push backup names it and says it was taken.
    let rows = app_role(&pg, DB)
        .query(
            "select action, actor_kind, resource_type, detail::text from audit_log
             where resource_type = 'platform_backup' and at is not null order by id",
            &[],
        )
        .unwrap()
        .rows;
    assert!(rows.len() >= 2, "one audit row per run, got {}", rows.len());
    for r in &rows {
        assert_eq!(r[0].as_deref(), Some("backup.scheduled"));
        assert_eq!(r[1].as_deref(), Some("system"));
    }
    let own = app_role(&pg, DB)
        .query(
            "select detail::text from audit_log where resource_type = 'platform_backup' and resource_id = $1",
            &[Some(label.as_str())],
        )
        .unwrap()
        .rows;
    assert_eq!(own.len(), 1);
    let detail: serde_json::Value = serde_json::from_str(own[0][0].as_deref().unwrap()).unwrap();
    assert_eq!(detail["outcome"], "taken");

    // The documented restore command restores it, and its evidence line passes. The backup may have been
    // removed by the retention while the server ran, so restore the newest kept one that has the push.
    let newest = backups(&out).pop().unwrap();
    assert!(ms_of(&newest) >= ms_of(&label));
    let restored = tmp.0.join("restored");
    let r = Command::new(
        &*std::env::var("CARGO_BIN_EXE_superfield-platform")
            .unwrap()
            .leak(),
    )
    .args(["restore", out.join(&newest).to_str().unwrap()])
    .env("PLATFORM_DATA_DIR", &restored)
    .env("PLATFORM_BACKUP_KEY", &key)
    .output()
    .unwrap();
    let text = String::from_utf8_lossy(&r.stdout).to_string();
    assert!(
        r.status.success(),
        "{text}{}",
        String::from_utf8_lossy(&r.stderr)
    );
    assert!(
        text.lines()
            .last()
            .unwrap()
            .starts_with("restore complete: "),
        "{text}"
    );
    let repo = restored.join("repos/acme/app.git");
    let head = git(&repo, &["rev-parse", "refs/heads/main"]);
    assert_eq!(head, commit, "the restored ref is the pushed commit");
}

/// Defeat run: the same server with the sweep binding off (no interval) takes no backup, writes no log, and
/// writes no audit row, however long it runs.
#[test]
fn defeat_without_the_sweep_binding_no_backup_appears() {
    let tmp = Dir::new("defeat");
    let data = tmp.0.join("data");
    let out = tmp.0.join("backups");
    let key = backup_key(&tmp.0.join("key"));
    let api = start(
        platform(&data)
            .env("PLATFORM_BACKUP_DIR", &out)
            .env("PLATFORM_BACKUP_KEY", &key),
    );
    push_a_commit(&api, &tmp.0.join("work"));
    std::thread::sleep(Duration::from_secs(4));
    drop(api);
    assert!(backups(&out).is_empty());
    assert!(!out.join("backups.jsonl").exists());
}

/// A run that fails is recorded as failed, leaves no backup and no partial directory, and the server keeps
/// serving.
#[test]
fn a_failed_run_is_recorded_leaves_no_backup_and_the_server_keeps_serving() {
    let tmp = Dir::new("failed");
    let data = tmp.0.join("data");
    let out = tmp.0.join("backups");
    let key = backup_key(&tmp.0.join("key"));
    // A repository directory that is not a repository: its bundle cannot be made. It is there before the server
    // starts, so the first run (one second after start) cannot take a good backup before it exists.
    std::fs::create_dir_all(data.join("repos/acme/broken.git")).unwrap();
    let api = start(
        platform(&data)
            .env("PLATFORM_BACKUP_INTERVAL_SECS", "1")
            .env("PLATFORM_BACKUP_DIR", &out)
            .env("PLATFORM_BACKUP_KEY", &key),
    );
    let line = wait_for("a failed run in the log", || {
        std::fs::read_to_string(out.join("backups.jsonl"))
            .ok()?
            .lines()
            .find(|l| l.contains("\"outcome\":\"failed\""))
            .map(str::to_string)
    });
    let v: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert!(v["error"].as_str().is_some_and(|e| !e.is_empty()));
    assert!(backups(&out).is_empty());
    assert!(std::fs::read_dir(&out)
        .unwrap()
        .flatten()
        .all(|e| !e.file_name().to_string_lossy().starts_with("backup-")));
    // Still serving.
    let res = http_post_as(
        api.port,
        &mint(api.port),
        "/v1/repos",
        r#"{"owner":"acme","name":"after"}"#,
    );
    assert!(res.starts_with("HTTP/1.1 201"), "{res}");
}

/// A sweep without a directory, or without the key, stops the server at startup.
#[test]
fn a_sweep_with_a_missing_setting_is_refused_at_startup() {
    let tmp = Dir::new("refused");
    let key = backup_key(&tmp.0.join("key"));
    let no_dir = platform(&tmp.0.join("a"))
        .env("PLATFORM_BACKUP_INTERVAL_SECS", "5")
        .env("PLATFORM_BACKUP_KEY", &key)
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(!no_dir.status.success());
    assert!(String::from_utf8_lossy(&no_dir.stderr).contains("PLATFORM_BACKUP_DIR"));
    let no_key = platform(&tmp.0.join("b"))
        .env("PLATFORM_BACKUP_INTERVAL_SECS", "5")
        .env("PLATFORM_BACKUP_DIR", tmp.0.join("o"))
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(!no_key.status.success());
    assert!(String::from_utf8_lossy(&no_key.stderr).contains("PLATFORM_BACKUP_KEY"));
}
