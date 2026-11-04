//! Guards that Postgres tests use containers and never a Postgres on the bare host.

use std::fs;
use std::path::{Path, PathBuf};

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

/// The host Postgres port as a whole number: not part of a longer hex id or number like `fedcba9876543210`.
const HOST_PG_PORT: &str = "5432";

/// True when `line` names `HOST_PG_PORT` as a port or a whole number, so `localhost:5432` and `port = 5432` match
/// while a hex span id that happens to hold the digits does not.
fn names_host_pg_port(line: &str) -> bool {
    let bytes = line.as_bytes();
    line.match_indices(HOST_PG_PORT).any(|(i, m)| {
        let before = i.checked_sub(1).map(|j| bytes[j]);
        let after = bytes.get(i + m.len()).copied();
        !before.is_some_and(|b| b.is_ascii_alphanumeric())
            && !after.is_some_and(|b| b.is_ascii_alphanumeric())
    })
}

/// The port matcher still catches a real host Postgres reference and ignores digits inside a longer id.
#[test]
fn the_port_scan_matches_a_port_and_not_a_hex_id() {
    for hit in [
        "localhost:5432",
        "\"127.0.0.1:5432\"",
        "let port = 5432;",
        "host=db port=5432 user=x",
    ] {
        assert!(
            names_host_pg_port(hit),
            "missed a host Postgres port: {hit}"
        );
    }
    for miss in [
        "\"parentSpanId\": \"fedcba9876543210\"",
        "54329",
        "154320",
        "0x5432ab",
        "no port here",
    ] {
        assert!(!names_host_pg_port(miss), "false hit on: {miss}");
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
        HOST_PG_PORT,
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
        // These files hold refusal lists (keys a process must NOT be started with). They never connect.
        let allowed = rel.ends_with("melt-runtime/src/testpg.rs")
            || rel.ends_with("melt-runtime/tests/containers_only.rs")
            || rel.ends_with("melt-runtime/tests/testpg_harness_marker.rs")
            || rel.ends_with("melt-core/src/config.rs")
            || rel.ends_with("melt-worker/src/config.rs");
        if allowed {
            continue;
        }
        let text = fs::read_to_string(&f).unwrap_or_default();
        for b in banned {
            // `forbid(&["DATABASE_URL", ...])` in worker config is a refusal list, not a connection.
            let hits = text
                .lines()
                .filter(|l| {
                    let named = if b == HOST_PG_PORT {
                        names_host_pg_port(l)
                    } else {
                        l.contains(b)
                    };
                    named && !l.contains("forbid") && !l.trim_start().starts_with("//")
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

/// The server the tests talk to really is a container the melt launcher started from the pinned image, and its port
/// is open on loopback only. No Docker is involved.
#[test]
fn the_server_is_a_loopback_only_container_of_the_pinned_image() {
    assert!(
        melt_runtime::testpg::IMAGE.contains("/postgres:16@sha256:"),
        "the image must be postgres 16, pinned by digest: {}",
        melt_runtime::testpg::IMAGE
    );
    let before = melt_runtime::testpg::running();
    let pg = melt_runtime::testpg::start();
    assert_eq!(melt_runtime::testpg::running(), before + 1);
    let listeners: Vec<String> = fs::read_to_string("/proc/net/tcp")
        .unwrap()
        .lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            (f.get(3) == Some(&"0A")).then(|| f[1].to_string())
        })
        .collect();
    let port = format!(":{:04X}", pg.port);
    let mine: Vec<&String> = listeners.iter().filter(|a| a.ends_with(&port)).collect();
    assert_eq!(
        mine,
        vec![&format!("0100007F{port}")],
        "must listen on 127.0.0.1 only, and not on every interface"
    );
}

/// Nothing in the crate shells out to the Docker CLI.
#[test]
fn no_source_runs_the_docker_cli() {
    let root = workspace_root();
    let mut files = Vec::new();
    rust_files(&root.join("crates/melt-runtime/src"), &mut files);
    rust_files(&root.join("crates/melt-runtime/tests"), &mut files);
    let mut offenders = Vec::new();
    for f in files {
        let rel = f.strip_prefix(&root).unwrap().to_string_lossy().to_string();
        // docker_conformance.rs is the one exception: it exercises the optional Docker backend
        // (`fastenv-docker-backend`, feature `docker` of fastenv) against a real engine, so it must ask
        // the engine which image it holds. Nothing else in the crate may.
        if rel.ends_with("containers_only.rs") || rel.ends_with("tests/docker_conformance.rs") {
            continue;
        }
        let text = fs::read_to_string(&f).unwrap_or_default();
        for (n, l) in text.lines().enumerate() {
            let code = l.trim_start();
            if !code.starts_with("//")
                && (code.contains("Command::new(\"docker") || code.contains("\"docker\""))
            {
                offenders.push(format!("{rel}:{}", n + 1));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "the Docker CLI is used: {offenders:?}"
    );
}
