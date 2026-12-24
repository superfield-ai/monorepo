//! The CCSD settings files `melt new` writes, and the deploy guide's commands that use them (feature
//! `melt-new-deploy-guide-uses-melt-cred`).
//!
//! REAL: the `melt` program scaffolds the app, then runs the guide's own `sh` blocks from the app's directory. The seal
//! service, the audit sink, the verifier and core are processes of that `melt`. Nothing of CCSD is a double.
//! STANDS IN: `ssh`. The guide's forward becomes a link from the serving host's seal socket path to the control host's
//! socket, on one host.
//!
//! NOT PROVEN (evidence tier: advisory): one host and one UID, no real ssh, no Postgres and no broker.
//!
//! Defeat runs, by hand. Write `audit-sink`'s `--dir` in `templates/cred.yaml` outside the host dir, or take the
//! placeholder check out of `src/init_host/cred_stage.rs`, and `the_scaffold_writes_both_settings_files` fails.

mod support_ccsd;
// Shared with the deploy tests: not every item is used here.
#[allow(dead_code)]
mod support_ccsd_proc;

use std::fs::{self, File, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use support_ccsd::{me, Dir};
use support_ccsd_proc::text;

static MELT: std::sync::LazyLock<&str> =
    std::sync::LazyLock::new(|| std::env::var("CARGO_BIN_EXE_melt").unwrap().leak());
const CRED: &str = "deploy/cred.yaml";
const SEAL: &str = "deploy/cred-seal.yaml";
const ISSUER: &str = "FILL-IN-RECEIPT-ISSUER-KEY";
/// The host is busy, so a wait for a process is long. A test that passes never waits this long.
const LONG: Duration = Duration::from_secs(120);

/// `ssh -N -R REMOTE:LOCAL HOST` for one host: REMOTE becomes a link to LOCAL, and the process stays up.
const SSH: &str = r#"#!/bin/bash
set -e
while [[ $# -gt 0 ]]; do
  if [[ "$1" == "-R" ]]; then forward=$2; shift; fi
  shift
done
ln -sfn "${forward#*:}" "${forward%%:*}"
exec sleep 100000
"#;

/// A scaffolded app `a/`, the host dir `h`, the control host's home `home` and a `bin` with `melt` and [`SSH`].
struct App {
    dir: Dir,
    /// The guide's forward loop, in a process group of its own.
    forward: Option<Child>,
}

impl Drop for App {
    fn drop(&mut self) {
        for file in [CRED, SEAL] {
            let _ = self.melt(&["init-host", "--cred-stop", "--settings", file]);
        }
        if let Some(mut child) = self.forward.take() {
            // SAFETY: the group of a child this test started and has not reaped.
            unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
            let _ = child.wait();
        }
    }
}

impl App {
    fn new() -> App {
        let app = App {
            dir: Dir::new("ncs"),
            forward: None,
        };
        for d in ["a", "home", "bin"] {
            fs::create_dir(app.path(d)).unwrap();
        }
        std::os::unix::fs::symlink(*MELT, app.path("bin/melt")).unwrap();
        fs::write(app.path("bin/ssh"), SSH).unwrap();
        fs::set_permissions(app.path("bin/ssh"), Permissions::from_mode(0o755)).unwrap();
        let o = app.melt(&[
            "new",
            "--adopt",
            ".",
            "--name",
            "demo",
            "--host-dir",
            app.path("h").to_str().unwrap(),
        ]);
        assert_eq!(o.status.code(), Some(0), "{:?}", text(&o));
        app
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.0.join(name)
    }

    fn read(&self, name: &str) -> String {
        let path = self.path("a").join(name);
        fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    }

    /// `program` in the app's directory, with nothing of this test's environment.
    fn command(&self, program: &Path) -> Command {
        let mut cmd = Command::new(program);
        cmd.current_dir(self.path("a"))
            .env_clear()
            .env("HOME", self.path("home"))
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.path("bin").display()),
            )
            .stdin(Stdio::null());
        cmd
    }

    fn melt(&self, args: &[&str]) -> Output {
        self.command(Path::new(*MELT)).args(args).output().unwrap()
    }

    /// Runs one block of the guide to its end and returns its standard output.
    fn sh(&self, block: &str) -> String {
        let o = self
            .command(Path::new("/bin/bash"))
            .args(["-c", &format!("set -e\n{block}")])
            .output()
            .unwrap();
        let (out, err) = text(&o);
        assert_eq!(o.status.code(), Some(0), "{block}\n{out}{err}");
        out
    }

    /// The one `sh` block of the guide that holds `mark`, without its indent.
    fn block(&self, mark: &str) -> String {
        let guide = self.read("docs/deploy.md");
        let mut found: Vec<String> = Vec::new();
        let mut open: Option<(usize, String)> = None;
        for line in guide.lines() {
            match (&mut open, line.trim()) {
                (None, "```sh") => open = Some((line.len() - 5, String::new())),
                (Some(_), "```") => found.extend(open.take().map(|b| b.1)),
                (Some((indent, block)), _) => {
                    block.push_str(line.get(*indent..).unwrap_or_default());
                    block.push('\n');
                }
                _ => {}
            }
        }
        found.retain(|b| b.contains(mark));
        assert_eq!(found.len(), 1, "blocks with {mark:?}: {found:?}");
        found.remove(0)
    }

    /// Writes the scaffolded `file` as `name` beside it, with every placeholder replaced but those of `keep`.
    fn filled(&self, file: &str, name: &str, keep: &[&str]) -> String {
        let me = me().to_string();
        let home = self.path("home").display().to_string();
        let mut out = self.read(file);
        for (placeholder, value) in [
            ("FILL-IN-OPERATOR-UID", me),
            ("FILL-IN-SEAL-KEY", "ab".repeat(32)),
            ("FILL-IN-VERIFIER-KEY-ID", "cd".repeat(16)),
            (ISSUER, format!("{}:{}", "cd".repeat(16), "ef".repeat(32))),
            ("FILL-IN-HOME", home),
        ] {
            if !keep.contains(&placeholder) {
                out = out.replace(placeholder, &value);
            }
        }
        let path = self.path("a").join(name);
        fs::write(&path, &out).unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
        // The comments name the mark alone.
        let left = out.lines().filter(|l| !l.starts_with('#'));
        let left = left.filter(|l| l.contains("FILL-IN-")).count();
        assert_eq!(left > 0, !keep.is_empty(), "{out}");
        name.to_string()
    }

    /// `melt cred --settings FILE --show ROLE`.
    fn show(&self, file: &str, role: &str) -> Output {
        self.melt(&["cred", "--settings", file, "--show", role])
    }
}

/// Every text of `v` that is an absolute path.
fn paths(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::String(s) if s.starts_with('/') => out.push(s.clone()),
        Value::Array(items) => items.iter().for_each(|v| paths(v, out)),
        Value::Object(map) => map.values().for_each(|v| paths(v, out)),
        _ => {}
    }
}

#[test]
fn the_scaffold_writes_both_settings_files() {
    let app = App::new();

    // Every path of the serving host is under the host dir, those in `start` included.
    let doc: Value = serde_saphyr::from_str(&app.read(CRED)).unwrap();
    let mut found = Vec::new();
    paths(&doc, &mut found);
    let prefix = format!("{}/ccsd/", app.path("h").display());
    assert_eq!(found.len(), 11, "{found:?}");
    for path in &found {
        assert!(path.starts_with(&prefix), "{path} is not under {prefix}");
    }

    // With every placeholder replaced, each file parses.
    let cred = app.filled(CRED, "deploy/full.yaml", &[]);
    let o = app.show(&cred, "core");
    assert_eq!(o.status.code(), Some(0), "{:?}", text(&o));
    let core = text(&o).0;
    for (flag, value) in [
        ("--socket", format!("{prefix}core.sock")),
        ("--seal-service", format!("{prefix}seal.sock")),
        ("--pg-broker", format!("{}=melt-pg", me())),
    ] {
        assert!(core.contains(&format!("{flag}\n{value}\n")), "{core}");
    }
    let seal = app.filled(SEAL, "deploy/full-seal.yaml", &[]);
    let o = app.show(&seal, "seal-service");
    assert_eq!(o.status.code(), Some(0), "{:?}", text(&o));
    let home = app.path("home").display().to_string();
    assert_eq!(
        text(&o).0,
        format!("--dir\n{home}/ccsd-seal/demo/key\n--socket\n{home}/ccsd-seal/demo/seal.sock\n")
    );

    // A UID or a key that still holds its placeholder is refused by the reader, which names the key.
    for (placeholder, key) in [
        ("FILL-IN-OPERATOR-UID", "users: allow"),
        ("FILL-IN-SEAL-KEY", "seal: key"),
    ] {
        let file = app.filled(CRED, "deploy/left.yaml", &[placeholder]);
        let o = app.show(&file, "core");
        let (out, err) = text(&o);
        assert_eq!(o.status.code(), Some(2), "{placeholder}: {out}{err}");
        assert!(err.contains(key) && err.contains(placeholder), "{err}");
    }

    // One in `args` stops the start before anything is made.
    for (placeholder, role, flag) in [
        (ISSUER, "core", "--receipt-issuer-key"),
        ("FILL-IN-VERIFIER-KEY-ID", "audit-verifier", "--key-id"),
    ] {
        let file = app.filled(CRED, "deploy/left.yaml", &[placeholder]);
        let o = app.melt(&["init-host", "--cred-only", "--settings", &file]);
        let (out, err) = text(&o);
        assert_eq!(o.status.code(), Some(2), "{placeholder}: {out}{err}");
        assert!(err.contains(role) && err.contains(flag), "{err}");
        assert_eq!(out, "");
        assert!(!app.path("h").exists(), "{placeholder}: made a directory");
        let settings = app.path("a").join(&file).display().to_string();
        assert_eq!(processes(&settings), 0, "{placeholder}: started a role");
    }
    // `core`'s responder is an argument too.
    let one_left = app.read("deploy/full.yaml").replace(
        &format!("\"--responder\", \"{}\"", me()),
        "\"--responder\", \"FILL-IN-OPERATOR-UID\"",
    );
    fs::write(app.path("a/deploy/left.yaml"), one_left).unwrap();
    let o = app.melt(&["init-host", "--cred-only", "--settings", "deploy/left.yaml"]);
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(2), "{out}{err}");
    assert!(err.contains("core: --responder"), "{err}");
    assert!(!app.path("h").exists());
}

/// How many processes name `file` on their command line.
fn processes(file: &str) -> usize {
    fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter_map(|e| fs::read(e.path().join("cmdline")).ok())
        .filter(|line| line.split(|b| *b == 0).any(|word| word == file.as_bytes()))
        .count()
}

#[test]
fn the_scaffolded_settings_start_ccsd() {
    let mut app = App::new();
    app.sh(&app.block("# On the serving host.\nmkdir -p"));

    // The control host: the seal service, then the forward.
    let out = app.sh(&app.block(SEAL));
    let key = out.lines().last().unwrap().to_string();
    assert!(
        key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()),
        "{out}"
    );
    let log = File::create(app.path("forward.log")).unwrap();
    let forward = app
        .block("ssh -N")
        .replace("SERVING_HOST", "serving.example");
    let child = app
        .command(Path::new("/bin/bash"))
        .args(["-c", &format!("{forward}\nwait")])
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .process_group(0)
        .spawn()
        .unwrap();
    app.forward = Some(child);
    let deadline = Instant::now() + LONG;
    while UnixStream::connect(app.path("h/ccsd/seal.sock")).is_err() {
        assert!(
            Instant::now() < deadline,
            "no forwarded seal socket: {}",
            fs::read_to_string(app.path("forward.log")).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    // The serving host: the settings, the verifier's key, then the roles.
    app.sh(&app.block("SERVICE_KEY").replace("SERVICE_KEY", &key));
    app.sh(&app.block("verifier-key create"));
    let start = "# On the serving host.\nmelt init-host --cred-only\n";
    assert_eq!(app.block(start), start);
    let out = app.sh(start);
    let started: Vec<&str> = out
        .lines()
        .filter_map(|l| l.split(" started ").next())
        .collect();
    assert_eq!(started, ["audit-sink", "audit-verifier", "core"], "{out}");

    // The guide's policy, with the store id the guide names.
    let id = fs::read_to_string(app.path("h/ccsd/state/store-id")).unwrap();
    let policy = app
        .block("policy apply")
        .replace("STORE_ID", id.trim())
        .replace("OPERATOR_UID", &me().to_string());
    app.sh(&policy);

    for (file, roles) in [(CRED, 3), (SEAL, 1)] {
        let o = app.melt(&["init-host", "--cred-status", "--settings", file]);
        let (out, err) = text(&o);
        assert_eq!(o.status.code(), Some(0), "{file}: {out}{err}");
        assert_eq!(out.matches(" running (pid ").count(), roles, "{out}");
    }
}
