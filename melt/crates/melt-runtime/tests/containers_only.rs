//! Guards that Postgres tests use containers and never a Postgres on the bare host.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        let name = p.file_name().unwrap().to_string_lossy().to_string();
        if p.is_dir() {
            if name != "target" && !name.starts_with('.') {
                rust_files(&p, out);
            }
        } else if name.ends_with(".rs") {
            out.push(p);
        }
    }
}

/// No source file may hard-code a Postgres port, a database URL, or a libpq host variable.
/// Only `testpg.rs` (which publishes 5432 from inside the container) and this file may.
#[test]
fn no_source_points_at_a_host_postgres() {
    let root = workspace_root();
    let mut files = Vec::new();
    rust_files(&root.join("crates"), &mut files);
    rust_files(&root.join("examples"), &mut files);
    let banned = [
        "5432",
        "DATABASE_URL",
        "PGHOST",
        "PGPORT",
        "PGPASSWORD",
        "postgres://",
        "localhost:",
    ];
    let mut offenders = Vec::new();
    for f in files {
        let rel = f.strip_prefix(&root).unwrap().to_string_lossy().to_string();
        // These files hold refusal lists (keys a process must NOT be started with) or manifest rules. They never connect.
        let allowed = rel.ends_with("melt-runtime/src/testpg.rs")
            || rel.ends_with("melt-runtime/tests/containers_only.rs")
            || rel.ends_with("melt-core/src/config.rs")
            || rel.ends_with("melt-worker/src/config.rs")
            // Kubernetes manifests name the database port in policy, and the checker keeps a list of database
            // settings the worker must not be given. Neither connects to anything.
            || rel.ends_with("melt-cli/src/manifests.rs");
        if allowed {
            continue;
        }
        let text = fs::read_to_string(&f).unwrap_or_default();
        for b in banned {
            // `forbid(&["DATABASE_URL", ...])` in worker config is a refusal list, not a connection.
            let hits = text
                .lines()
                .filter(|l| {
                    l.contains(b) && !l.contains("forbid") && !l.trim_start().starts_with("//")
                })
                .count();
            if hits > 0 {
                offenders.push(format!("{rel}: {b}"));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "host Postgres references found: {offenders:?}"
    );
}

/// Every test that needs Postgres gets it from `melt_runtime::testpg`.
#[test]
fn postgres_tests_use_the_container_helper() {
    let root = workspace_root();
    let mut files = Vec::new();
    rust_files(&root.join("crates"), &mut files);
    for f in files {
        let rel = f.strip_prefix(&root).unwrap().to_string_lossy().to_string();
        if !rel.contains("/tests/") || rel.ends_with("containers_only.rs") {
            continue;
        }
        let text = fs::read_to_string(&f).unwrap_or_default();
        if text.contains("Connection::connect") || text.contains("Pool::new") {
            assert!(
                text.contains("melt_runtime::testpg"),
                "{rel} opens Postgres connections without melt_runtime::testpg"
            );
        }
    }
}

/// The server the tests talk to really is inside a running, labelled container, published on loopback only.
#[test]
fn the_server_is_a_loopback_only_labelled_container() {
    let pg = melt_runtime::testpg::start();
    let ps = Command::new("docker")
        .args([
            "ps",
            "--filter",
            &format!("label={}", melt_runtime::testpg::LABEL),
            "--format",
            "{{.Image}}|{{.Ports}}",
        ])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&ps.stdout).to_string();
    let mine = format!("127.0.0.1:{}->5432/tcp", pg.port);
    let line = text
        .lines()
        .find(|l| l.contains(&mine))
        .unwrap_or_else(|| panic!("no labelled container publishes {mine}: {text}"));
    assert!(line.starts_with("postgres:16|"), "{line}");
    assert!(
        !line.contains("0.0.0.0"),
        "must not listen on every interface: {line}"
    );
}
