//! `melt new` run end to end against a git source: the generated app builds with `--locked` and passes `cargo deny`.
//! The melt source is this checkout's committed HEAD, so the test checks the committed melt tree, not uncommitted edits.
//! It needs the network for the crates.io index and `cargo-deny` on PATH, so it is ignored by default:
//! `cargo test -p melt-cli --test new_app -- --ignored`.
//! The `--backend-only` and `--adopt` tests run the real binary offline and are never ignored.

use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn git(args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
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
    let status = Command::new(env!("CARGO_BIN_EXE_melt"))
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
    Command::new(env!("CARGO_BIN_EXE_melt"))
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
