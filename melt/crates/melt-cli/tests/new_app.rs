//! `melt new` run end to end against a git source: the generated app builds with `--locked` and passes `cargo deny`.
//! The melt source is this checkout's committed HEAD, so the test checks the committed melt tree, not uncommitted edits.
//! It needs the network for the crates.io index and `cargo-deny` on PATH, so it is ignored by default:
//! `cargo test -p melt-cli --test new_app -- --ignored`.
//! The `--backend-only`, `--adopt` and dev deployment tests run the real binary offline and are never ignored. The
//! last run the four steps of the scaffolded `runbooks/deployment-dev.yaml` through `melt runbook step`, with a
//! `melt` stub on `PATH` in place of the commands the steps call (feature `melt-new-deployment-runbook`).

use fastenv::relay::{Declarations, Declared};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

#[allow(dead_code)]
#[path = "../src/dev_plan.rs"]
mod dev_plan;

fn git(args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .args(args)
        .output()
        .expect("git is required for this test");
    assert!(out.status.success(), "git {args:?} failed");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("melt-new-app-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Scaffolds `demo` under `dir` from this checkout's HEAD and returns the app root.
fn scaffold(dir: &Path) -> PathBuf {
    let repo = git(&["rev-parse", "--show-toplevel"]);
    let rev = git(&["rev-parse", "HEAD"]);
    let status = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
        .current_dir(dir)
        .args([
            "new",
            "demo",
            "--melt-git",
            &format!("file://{repo}"),
            "--melt-rev",
            &rev,
        ])
        .status()
        .unwrap();
    assert!(status.success(), "melt new failed");
    dir.join("demo")
}

fn cargo(app: &Path, args: &[&str]) -> std::process::Output {
    Command::new("cargo")
        .current_dir(app)
        .args(args)
        .output()
        .unwrap()
}

#[test]
#[ignore = "needs the network and cargo-deny; run with --ignored"]
fn scaffolded_app_builds_locked_and_passes_deny() {
    let dir = scratch("build");
    let app = scaffold(&dir);
    // The deploy spec and the first-deploy guide are part of every generated app.
    for p in [
        "deploy/deploy.yaml",
        "deploy/database.yaml",
        "docs/deploy.md",
    ] {
        assert!(app.join(p).is_file(), "{p} is missing");
    }

    let build = cargo(&app, &["build", "--locked"]);
    assert!(
        build.status.success(),
        "cargo build --locked failed:\n{}",
        String::from_utf8_lossy(&build.stderr)
    );

    let deny = cargo(&app, &["deny", "check"]);
    assert!(
        deny.status.success(),
        "cargo deny check failed:\n{}{}",
        String::from_utf8_lossy(&deny.stdout),
        String::from_utf8_lossy(&deny.stderr)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Defeat run: a dependency that inherits from a workspace the app does not have must fail `--locked`.
#[test]
#[ignore = "needs the network; run with --ignored"]
fn workspace_inheritance_the_app_lacks_fails_the_build() {
    let dir = scratch("defeat");
    let app = scaffold(&dir);
    let core = app.join("crates/core/Cargo.toml");
    let text = std::fs::read_to_string(&core).unwrap();
    let broken = text.replace(
        "[dependencies]\n",
        "[dependencies]\nserde = { workspace = true }\n",
    );
    std::fs::write(&core, broken).unwrap();

    let build = cargo(&app, &["build", "--locked"]);
    let stderr = String::from_utf8_lossy(&build.stderr);
    assert!(
        !build.status.success(),
        "a workspace-inherited dependency built"
    );
    // A network or index failure also exits non-zero, so the cause must be the inheritance error itself.
    assert!(
        stderr.contains("inheriting `serde` from workspace root manifest"),
        "build failed for another reason:\n{stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

const GOLDEN: &str = include_str!("golden/scaffold-paths.txt");

fn default_paths() -> Vec<String> {
    GOLDEN.lines().map(String::from).collect()
}

fn backend_paths() -> Vec<String> {
    default_paths()
        .into_iter()
        .filter(|p| !p.starts_with("crates/web/"))
        .collect()
}

/// Runs `melt` in `cwd` with the network off for cargo, so a stray lockfile step fails fast instead of fetching.
fn melt(cwd: &Path, args: &[&str]) -> Output {
    Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
        .current_dir(cwd)
        .env("CARGO_NET_OFFLINE", "true")
        .args(args)
        .output()
        .unwrap()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// Every file under `root` with the SHA-256 of its bytes, keyed by its `/`-separated relative path.
fn hashes(root: &Path) -> BTreeMap<String, String> {
    fn go(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                go(root, &p, out);
            } else {
                let rel = p
                    .strip_prefix(root)
                    .unwrap()
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                let digest = Sha256::digest(std::fs::read(&p).unwrap());
                out.insert(
                    rel,
                    digest
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect::<String>(),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    go(root, root, &mut out);
    out
}

fn tree(root: &Path) -> Vec<String> {
    hashes(root).into_keys().collect()
}

/// The lines under the `skipped:` heading, trimmed, or `None` when there is no heading.
fn skipped(out: &str) -> Option<Vec<String>> {
    let mut lines = out.lines().skip_while(|l| *l != "skipped:");
    lines.next()?;
    Some(
        lines
            .take_while(|l| l.starts_with("  "))
            .map(|l| l.trim().to_string())
            .collect(),
    )
}

/// Package names of every crate manifest in the app.
fn packages(app: &Path) -> Vec<String> {
    let mut names = Vec::new();
    for e in std::fs::read_dir(app.join("crates")).unwrap() {
        let text = std::fs::read_to_string(e.unwrap().path().join("Cargo.toml")).unwrap();
        let line = text.lines().find(|l| l.starts_with("name = ")).unwrap();
        names.push(
            line.trim_start_matches("name = ")
                .trim_matches('"')
                .to_string(),
        );
    }
    assert!(!names.is_empty());
    names
}

fn assert_prefix(app: &Path, prefix: &str) {
    for p in packages(app) {
        assert!(p.starts_with(prefix), "{p} lacks {prefix}");
    }
}

const PRE: [(&str, &str); 4] = [
    ("Cargo.toml", "[workspace]\nmembers = [\"svc\"]\n"),
    ("docs/prd.md", "# Our own PRD\n"),
    ("docs/architecture.md", "# Our own architecture\n"),
    (".gitignore", "/target\n/secrets\n"),
];

fn pre_written(root: &Path, files: &[(&str, &str)]) {
    for (rel, body) in files {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }
}

#[test]
fn backend_only_scaffold_has_no_web_crate() {
    let dir = scratch("backend-only");
    let repo = git(&["rev-parse", "--show-toplevel"]);
    let rev = git(&["rev-parse", "HEAD"]);
    let out = melt(
        &dir,
        &[
            "new",
            "demo",
            "--backend-only",
            "--melt-git",
            &format!("file://{repo}"),
            "--melt-rev",
            &rev,
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let app = dir.join("demo");
    assert!(!app.join("crates/web").exists());
    let ws = std::fs::read_to_string(app.join("Cargo.toml")).unwrap();
    let members = ws.lines().find(|l| l.starts_with("members = ")).unwrap();
    assert!(!members.contains("crates/web"), "{members}");
    let tc = std::fs::read_to_string(app.join("rust-toolchain.toml")).unwrap();
    assert!(!tc.contains("wasm32"), "{tc}");
    let arch = std::fs::read_to_string(app.join("docs/architecture.md")).unwrap();
    assert!(!arch.lines().any(|l| l.contains("crates/web")), "{arch}");
    assert!(app.join("deploy/deploy.yaml").is_file());
    let mut walked = tree(&app);
    walked.retain(|p| p != "Cargo.lock");
    assert_eq!(walked, backend_paths());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn adopt_keeps_existing_files_and_reports_them() {
    let dir = scratch("adopt-keep");
    let app = dir.join("acme");
    pre_written(&app, &PRE);
    let before = hashes(&app);
    let out = melt(&dir, &["new", "--adopt", app.to_str().unwrap()]);
    assert!(out.status.success(), "{}", stderr(&out));
    let after = hashes(&app);
    for (rel, _) in PRE {
        assert_eq!(before[rel], after[rel], "{rel} changed");
    }
    assert_eq!(tree(&app), default_paths());
    let mut skip = skipped(&stdout(&out)).expect("no skipped heading");
    skip.sort();
    let mut want: Vec<String> = PRE.iter().map(|(r, _)| r.to_string()).collect();
    want.sort();
    assert_eq!(skip, want);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn adopt_writes_no_lockfile_and_says_how_to_make_one() {
    let dir = scratch("adopt-lock");
    let app = dir.join("acme");
    pre_written(&app, &PRE);
    let out = melt(&dir, &["new", "--adopt", app.to_str().unwrap()]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(!app.join("Cargo.lock").exists());
    let text = stdout(&out);
    assert!(!skipped(&text).unwrap().iter().any(|p| p == "Cargo.lock"));
    let last = text.lines().last().unwrap();
    assert!(last.contains("cargo generate-lockfile"), "{text}");
    // lock_new_app warns when it cannot write Cargo.lock, so a call shows here even when cargo fails offline.
    assert!(!stderr(&out).contains("Cargo.lock"), "{}", stderr(&out));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn adopt_an_empty_dir_takes_its_name_or_name_flag() {
    let dir = scratch("adopt-empty");
    let app = dir.join("acme");
    std::fs::create_dir_all(&app).unwrap();
    let out = melt(&dir, &["new", "--adopt", app.to_str().unwrap()]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_prefix(&app, "acme-");
    assert_eq!(tree(&app), default_paths());
    assert!(skipped(&stdout(&out)).is_none(), "{}", stdout(&out));

    let beta = dir.join("other");
    std::fs::create_dir_all(&beta).unwrap();
    let out = melt(
        &dir,
        &["new", "--adopt", beta.to_str().unwrap(), "--name", "beta"],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert_prefix(&beta, "beta-");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn adopt_dot_and_a_trailing_slash_take_the_real_dir_name() {
    let dir = scratch("adopt-dot");
    let app = dir.join("acme");
    std::fs::create_dir_all(&app).unwrap();
    let out = melt(&app, &["new", "--adopt", "."]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_prefix(&app, "acme-");

    let dir2 = scratch("adopt-slash");
    let app2 = dir2.join("acme");
    std::fs::create_dir_all(&app2).unwrap();
    let out = melt(&dir2, &["new", "--adopt", &format!("{}/", app2.display())]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_prefix(&app2, "acme-");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir2);
}

#[test]
fn adopt_refuses_an_invalid_dir_name_unless_name_is_given() {
    let dir = scratch("adopt-badname");
    let app = dir.join("Bad_Name");
    std::fs::create_dir_all(&app).unwrap();
    let out = melt(&dir, &["new", "--adopt", app.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(2));
    let err = stderr(&out);
    assert!(err.contains("Bad_Name"), "{err}");
    assert!(
        err.contains("lowercase letters, digits, and dashes, starting with a letter"),
        "{err}"
    );
    assert!(tree(&app).is_empty());

    let out = melt(
        &dir,
        &[
            "new",
            "--adopt",
            app.to_str().unwrap(),
            "--name",
            "Bad_Name",
        ],
    );
    assert_eq!(out.status.code(), Some(2));
    assert!(tree(&app).is_empty());

    let out = melt(
        &dir,
        &["new", "--adopt", app.to_str().unwrap(), "--name", "good"],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert_prefix(&app, "good-");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn name_flag_without_adopt_is_a_usage_error() {
    let dir = scratch("name-only");
    let out = melt(&dir, &["new", "--name", "x"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("usage"), "{}", stderr(&out));
    assert!(tree(&dir).is_empty());
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_positional_name_with_adopt_is_refused() {
    let dir = scratch("name-and-adopt");
    let app = dir.join("acme");
    pre_written(&app, &PRE[..1]);
    let before = hashes(&app);
    let out = melt(&dir, &["new", "demo", "--adopt", app.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(2));
    let err = stderr(&out);
    assert!(err.contains("demo") && err.contains("--adopt"), "{err}");
    assert_eq!(hashes(&app), before);
    assert!(!dir.join("demo").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn adopt_backend_only_keeps_cargo_toml_and_has_no_web() {
    let dir = scratch("adopt-backend");
    let app = dir.join("acme");
    pre_written(&app, &PRE[..1]);
    let before = hashes(&app);
    let out = melt(
        &dir,
        &["new", "--adopt", app.to_str().unwrap(), "--backend-only"],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(!app.join("crates/web").exists());
    assert_eq!(hashes(&app)["Cargo.toml"], before["Cargo.toml"]);
    assert_eq!(skipped(&stdout(&out)).unwrap(), ["Cargo.toml"]);
    // Cargo.toml is in scaffold_paths(true) already, so the tree is exactly that list.
    assert_eq!(tree(&app), backend_paths());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_second_adopt_changes_nothing_and_skips_everything() {
    let dir = scratch("adopt-twice");
    let app = dir.join("acme");
    std::fs::create_dir_all(&app).unwrap();
    let first = melt(&dir, &["new", "--adopt", app.to_str().unwrap()]);
    assert!(first.status.success(), "{}", stderr(&first));
    let before = hashes(&app);
    let second = melt(&dir, &["new", "--adopt", app.to_str().unwrap()]);
    assert!(second.status.success(), "{}", stderr(&second));
    assert_eq!(hashes(&app), before);
    let mut skip = skipped(&stdout(&second)).unwrap();
    skip.sort();
    assert_eq!(skip, default_paths());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn adopt_refuses_a_missing_dir_and_a_file() {
    let dir = scratch("adopt-missing");
    let missing = dir.join("missing");
    let out = melt(&dir, &["new", "--adopt", missing.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("error"), "{}", stderr(&out));
    assert!(!missing.exists());

    let file = dir.join("file");
    std::fs::write(&file, "x").unwrap();
    let out = melt(&dir, &["new", "--adopt", file.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("error"), "{}", stderr(&out));
    assert_eq!(tree(&dir), ["file"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn new_over_an_existing_dir_is_refused() {
    let dir = scratch("exists");
    std::fs::create_dir_all(dir.join("demo")).unwrap();
    let out = melt(&dir, &["new", "demo"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("already exists"), "{}", stderr(&out));
    assert!(tree(&dir.join("demo")).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- the dev deployment runbook -----------------------------------------------------------------

/// `melt new demo` under `dir`, and the app root.
fn new_demo(dir: &Path) -> PathBuf {
    let out = melt(dir, &["new", "demo"]);
    assert!(out.status.success(), "{}", stderr(&out));
    dir.join("demo")
}

#[test]
fn scaffolded_dev_spec_plans_with_no_refusal() {
    let dir = scratch("dev-spec");
    let app = new_demo(&dir);
    let read = |rel: &str| std::fs::read_to_string(app.join(rel)).unwrap();
    let spec: Value = serde_saphyr::from_str(&read("deploy/dev.yaml")).unwrap();
    let relay = read("deploy/dev.relay.json");
    let declared: Vec<Declared> = serde_json::from_str(&relay).unwrap();
    Declarations::load(declared.clone()).expect("the relay file is a table a server loads");
    assert_eq!(spec["provider"], "fastenv");
    dev_plan::plan(&spec, &declared).expect("a plan with no refusal");
    // A readiness probe reaches a job only through a health endpoint on its port that scopes its path. The plan
    // does not check that, and the server refuses the deploy without it.
    let services = spec["services"].as_array().unwrap();
    assert_eq!(services.len(), 1);
    assert_eq!(services[0]["name"], "server");
    let health = &services[0]["health"];
    let endpoints: Vec<Value> = serde_json::from_str(&relay).unwrap();
    let probed: Vec<&Value> = endpoints
        .iter()
        .filter(|e| e["class"] == "health")
        .collect();
    assert_eq!(probed.len(), 1, "{relay}");
    assert_eq!(probed[0]["to"]["port"], health["port"]);
    assert_eq!(
        probed[0]["health_paths"],
        Value::from(vec![health["path"].clone()])
    );
    // The shipped command reads, renders and plans the two files too: its first refusal is the launcher, which is not
    // there.
    let out = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
        .current_dir(&app)
        .args(["dev", "check", "deploy/dev.yaml", "--relay"])
        .arg("deploy/dev.relay.json")
        .env("FASTENV_THROWAWAY_NS", app.join("no-launcher"))
        .env_remove("TARGET_DIGEST")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("(launcher-unreadable)"),
        "{}",
        stderr(&out)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `melt new demo` with no `--host-dir` puts the host paths under the user's home (`docs/design/new.md`,
/// "The host dir").
#[test]
fn the_default_host_dir_is_under_home() {
    // A short name: the host dir under it must fit the socket limit.
    let dir = std::env::temp_dir().join(format!("h{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let home = dir.join("home");
    let out = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
        .current_dir(&dir)
        .env("CARGO_NET_OFFLINE", "true")
        .env("HOME", &home)
        .args(["new", "demo"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let text = std::fs::read_to_string(dir.join("demo/deploy/deploy.yaml")).unwrap();
    let spec: Value = serde_saphyr::from_str(&text).unwrap();
    let want = format!("{}/.local/state/melt/demo/melt", home.display());
    assert_eq!(spec["runtime"]["root"], want.as_str());
    let _ = std::fs::remove_dir_all(&dir);
}

/// The host dir the runbook tests scaffold with. Nothing is made there.
const HOST_DIR: &str = "/home/op/.local/state/melt/demo";

/// The steps of `runbooks/deployment-dev.yaml`, in order, each with the words its `melt` stub must get.
const DEV_STEPS: [(&str, &[&str]); 4] = [
    (
        "dev:image-provenance",
        &[
            "image",
            "verify",
            "/home/op/.local/state/melt/demo/dev/layouts/server",
        ],
    ),
    (
        "dev:preflight",
        &[
            "dev",
            "check",
            "deploy/dev.yaml",
            "--relay",
            "deploy/dev.relay.json",
        ],
    ),
    (
        "dev:deploy",
        &[
            "dev",
            "up",
            "deploy/dev.yaml",
            "--root",
            "/home/op/.local/state/melt/demo/dev/run",
            "--relay",
            "deploy/dev.relay.json",
        ],
    ),
    (
        "dev:verify-postflight",
        &["dev", "status", "/home/op/.local/state/melt/demo/dev/run"],
    ),
];

/// The line the stub records for the words of one call.
fn call(words: &[&str]) -> String {
    words.iter().map(|w| format!("{w}|")).collect()
}

/// A new app whose runbook steps run through the shipped `melt runbook`, with a `melt` on `PATH` that records its
/// words and starts nothing. Nothing is made at the paths the runbook names.
struct DevRun {
    dir: PathBuf,
    app: PathBuf,
}

impl DevRun {
    fn new(tag: &str) -> DevRun {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch(tag);
        let out = melt(&dir, &["new", "demo", "--host-dir", HOST_DIR]);
        assert!(out.status.success(), "{}", stderr(&out));
        let app = dir.join("demo");
        // The state sits beside the root of a run, as in the guide, so a stopped run keeps its records.
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::create_dir_all(dir.join("run")).unwrap();
        let key = dir.join("keys");
        std::fs::write(&key, format!("1:{}\n", "5a".repeat(32))).unwrap();
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
        // The stub fails the call whose words start with the ones in `fail`. A step passes it `PATH` and no other
        // variable of this test, so its files are named in it.
        let at = dir.display();
        let stub = format!(
            "#!/bin/sh\nline=$(printf '%s|' \"$@\")\necho \"$line\" >> '{at}/calls'\n\
             if [ -e '{at}/fail' ]; then\n  read -r failing < '{at}/fail'\n  \
             case \"$line\" in \"$failing\"*) echo 'stub melt fails' >&2; exit 1 ;; esac\nfi\nexit 0\n"
        );
        // A child `sh` writes it, so this process never holds a write descriptor on a file another test runs.
        let bin = dir.join("bin/melt");
        let wrote = Command::new("/bin/sh")
            .args(["-c", "printf '%s' \"$1\" > \"$2\"", "sh", &stub])
            .arg(&bin)
            .status()
            .unwrap();
        assert!(wrote.success());
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        DevRun { dir, app }
    }

    /// `melt runbook <args>` from the app root, as the operator runs it.
    fn runbook(&self, args: &[&str]) -> Output {
        Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
            .current_dir(&self.app)
            .arg("runbook")
            .args(args)
            .env_clear()
            .env("PATH", self.dir.join("bin"))
            .env("MELT_ENV", "dev")
            .env("MELT_RUNBOOK", "runbooks/deployment-dev.yaml")
            .env("MELT_DIGEST", format!("sha256:{}", "a".repeat(64)))
            .env("MELT_KEYFILE", self.dir.join("keys"))
            .env("MELT_STATE_DIR", self.dir.join("runbook-state"))
            .output()
            .unwrap()
    }

    /// Run the four steps in order. Each passes.
    fn pass_every_step(&self) {
        for (id, _) in DEV_STEPS {
            let out = self.runbook(&["step", id]);
            assert_eq!(out.status.code(), Some(0), "{id}: {}", stderr(&out));
            assert_eq!(stdout(&out), "passed\n", "{id}");
        }
    }

    /// The calls the stub got since the last time, one line each.
    fn calls(&self) -> Vec<String> {
        let path = self.dir.join("calls");
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let _ = std::fs::remove_file(path);
        text.lines().map(String::from).collect()
    }

    fn fail(&self, words: &[&str]) {
        std::fs::write(self.dir.join("fail"), format!("{}\n", call(words))).unwrap();
    }

    /// `melt runbook status`, as the step and its state.
    fn states(&self) -> Vec<(String, String)> {
        let out = self.runbook(&["status"]);
        stdout(&out)
            .lines()
            .map(|l| {
                let (step, state) = l.split_once(' ').unwrap();
                (step.to_string(), state.trim().to_string())
            })
            .collect()
    }
}

impl Drop for DevRun {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn states(state: [&str; 4]) -> Vec<(String, String)> {
    DEV_STEPS
        .iter()
        .zip(state)
        .map(|((id, _), s)| (id.to_string(), s.to_string()))
        .collect()
}

#[test]
fn scaffolded_deployment_dev_runbook_runs_every_step_in_order() {
    let run = DevRun::new("dev-steps");
    assert_eq!(run.states(), states(["waiting"; 4]));
    run.pass_every_step();
    let expected: Vec<String> = DEV_STEPS.iter().map(|(_, words)| call(words)).collect();
    assert_eq!(run.calls(), expected);
    let status = run.runbook(&["status"]);
    assert_eq!(status.status.code(), Some(0), "{}", stderr(&status));
    assert_eq!(run.states(), states(["passed"; 4]));
}

#[test]
fn defeat_a_wrong_digest_fails_dev_image_provenance() {
    let run = DevRun::new("dev-digest");
    run.fail(&["image", "verify"]);
    let out = run.runbook(&["step", "dev:image-provenance"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(
        stderr(&out).starts_with("failed: ") && stderr(&out).contains("stub melt fails"),
        "{}",
        stderr(&out)
    );
    let out = run.runbook(&["step", "dev:preflight"]);
    assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
    assert_eq!(
        stderr(&out),
        "refused: dev:image-provenance has not passed for this digest, so dev:preflight cannot start\n"
    );
    // The refused step ran nothing.
    assert_eq!(run.calls(), [call(DEV_STEPS[0].1)]);
}

#[test]
fn defeat_a_failing_dev_bring_up_stops_the_deployment_runbook_before_verify_postflight() {
    let run = DevRun::new("dev-up");
    run.fail(&["dev", "up"]);
    for (id, code) in [
        ("dev:image-provenance", 0),
        ("dev:preflight", 0),
        ("dev:deploy", 1),
    ] {
        let out = run.runbook(&["step", id]);
        assert_eq!(out.status.code(), Some(code), "{id}: {}", stderr(&out));
    }
    let out = run.runbook(&["step", "dev:verify-postflight"]);
    assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
    assert_eq!(
        stderr(&out),
        "refused: dev:deploy has not passed for this digest, so dev:verify-postflight cannot start\n"
    );
    let tried: Vec<String> = DEV_STEPS[..3].iter().map(|(_, w)| call(w)).collect();
    assert_eq!(run.calls(), tried, "verify-postflight ran");
    // The bring-up works now. The rerun runs the two checks again, then the deploy.
    std::fs::remove_file(run.dir.join("fail")).unwrap();
    run.pass_every_step();
    let expected: Vec<String> = DEV_STEPS.iter().map(|(_, words)| call(words)).collect();
    assert_eq!(run.calls(), expected);
    assert_eq!(run.states(), states(["passed"; 4]));
}
