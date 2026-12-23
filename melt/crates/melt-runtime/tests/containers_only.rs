//! Guards that Postgres tests use containers and never a Postgres on the bare host.

use std::fs;
use std::path::{Path, PathBuf};

fn workspace_root() -> PathBuf {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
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

/// Hosts that put `HOST_PG_PORT` on the machine the tests run on. A port right after one of these is always a host
/// reference, even inside a health probe.
const HOST_NAMES: [&str; 4] = [
    "localhost:",
    "127.0.0.1:",
    "host.docker.internal:",
    "[::1]:",
];

/// True when the `HOST_PG_PORT` that comes right after `head` is the `port:` of a `health:` probe in a service spec,
/// such as `health: {kind: pg, port: 5432}`. That probe reaches the container's own Postgres, not a Postgres on the
/// host. The port must sit in the probe's own mapping: no `}` and no line break (a real one or a `\n` escape in a
/// string literal) between `health:` and `port:`.
fn is_a_health_probe_port(head: &str) -> bool {
    let Some(h) = head.rfind("health:") else {
        return false;
    };
    let probe = &head[h..];
    !probe.contains('}')
        && !probe.contains('\n')
        && !probe.contains("\\n")
        && probe.trim_end().ends_with("port:")
}

/// True when `line` names `HOST_PG_PORT` as a port or a whole number, so `localhost:5432` and `port = 5432` match
/// while a hex span id that happens to hold the digits does not. A container's own port in a `health:` probe does
/// not match unless a host name comes right before it.
fn names_host_pg_port(line: &str) -> bool {
    let bytes = line.as_bytes();
    line.match_indices(HOST_PG_PORT).any(|(i, m)| {
        let before = i.checked_sub(1).map(|j| bytes[j]);
        let after = bytes.get(i + m.len()).copied();
        let whole = !before.is_some_and(|b| b.is_ascii_alphanumeric())
            && !after.is_some_and(|b| b.is_ascii_alphanumeric());
        let head = &line[..i];
        whole && (HOST_NAMES.iter().any(|h| head.ends_with(h)) || !is_a_health_probe_port(head))
    })
}

/// What the scan bans. The port goes through `names_host_pg_port`. Every other entry is a plain substring.
const BANNED: [&str; 7] = [
    HOST_PG_PORT,
    "DATABASE_URL",
    "PGHOST",
    "PGPORT",
    "PGPASSWORD",
    "postgres://",
    "localhost:",
];

/// The banned entries `line` names. A comment, or a `forbid(&["DATABASE_URL", ...])` refusal list, names none.
fn banned_in(line: &str) -> Vec<&'static str> {
    if line.contains("forbid") || line.trim_start().starts_with("//") {
        return Vec::new();
    }
    BANNED
        .into_iter()
        .filter(|b| {
            if *b == HOST_PG_PORT {
                names_host_pg_port(line)
            } else {
                line.contains(b)
            }
        })
        .collect()
}

/// The port matcher still catches a real host Postgres reference and ignores digits inside a longer id.
#[test]
fn the_port_scan_matches_a_port_and_not_a_hex_id() {
    for hit in [
        "localhost:5432",
        "\"127.0.0.1:5432\"",
        "let port = 5432;",
        "host=db port=5432 user=x",
        "health: {kind: pg, host: localhost:5432}",
        "health: {kind: pg, port: 127.0.0.1:5432}",
        "health: {kind: pg, port: host.docker.internal:5432}",
        r"health: {kind: pg, port: 8080}\n    port: 5432",
        "health: {kind: pg}, port: 5432",
        "health: {kind: pg, user: x}\n port: 5432",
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
        "health: {kind: pg, port: 5432, user: postgres, database: app}",
        r#"    health: {{kind: pg, port: 5432, user: postgres}}\n  - name: api\n"#,
    ] {
        assert!(!names_host_pg_port(miss), "false hit on: {miss}");
    }
}

/// The defeat runs from the test plan, kept as a test: each planted host Postgres reference is caught by the line
/// check the scan uses, and the `deploy.rs` health probe fixture is not.
#[test]
fn the_scan_catches_planted_host_references_and_not_a_health_probe() {
    for (planted, ban) in [
        (r#"let url = "localhost:5432";"#, HOST_PG_PORT),
        (r#"let url = "localhost:5432";"#, "localhost:"),
        (r#"let url = "postgres://localhost/app";"#, "postgres://"),
        (r#"let h = "host.docker.internal:5432";"#, HOST_PG_PORT),
        (r#"let h = "127.0.0.1:5432";"#, HOST_PG_PORT),
        ("let port = 5432;", HOST_PG_PORT),
        (r#"std::env::var("DATABASE_URL")"#, "DATABASE_URL"),
        (
            r#"cmd.args(&args).env("PGPASSWORD", password);"#,
            "PGPASSWORD",
        ),
    ] {
        assert!(
            banned_in(planted).contains(&ban),
            "the scan missed {ban} in: {planted}"
        );
    }
    let fixture = r#"            "services:\n  - name: db\n    user: \"999\"\n    health: {{kind: pg, port: 5432, user: postgres, database: app, password_secret: pgpass}}\n  - name: api\n    health: {{kind: http, port: 8080, path: /healthz}}\n""#;
    assert!(
        banned_in(fixture).is_empty(),
        "false hit on the health probe fixture: {:?}",
        banned_in(fixture)
    );
}

/// The ways the passkey origin tests spell a web origin on `localhost`, or a near miss of one. None reaches a database.
const WEB_ORIGINS: [&str; 8] = [
    "http://localhost:",
    "http://user@localhost:",
    "https://localhost:",
    "ws://localhost:",
    "HTTP://localhost:",
    "http:/localhost:",
    "http:localhost:",
    "\"localhost:8094\"",
];

/// `line` with every spelling in `WEB_ORIGINS` taken out. The scan reads this, for the `localhost:` entry alone, in the
/// passkey tests alone.
fn without_web_origins(line: &str) -> String {
    WEB_ORIGINS
        .iter()
        .fold(line.to_string(), |l, origin| l.replace(origin, ""))
}

/// Taking the web origins out hides no other `localhost:` reference.
#[test]
fn taking_web_origins_out_keeps_a_database_reference() {
    for planted in [
        r#"let url = "postgresql://localhost:6432/app";"#,
        r#"let h = "localhost:6432";"#,
        r#"let h = format!("localhost:{port}");"#,
        r#"let o = ("http://localhost:8094", "localhost:6432");"#,
    ] {
        assert!(
            banned_in(&without_web_origins(planted)).contains(&"localhost:"),
            "the scan missed: {planted}"
        );
    }
    assert!(
        banned_in(&without_web_origins(r#"let o = "http://localhost:5432";"#))
            .contains(&HOST_PG_PORT)
    );
    assert!(banned_in(&without_web_origins(r#"    "http://localhost:8094","#)).is_empty());
}

/// No source file may hard-code a Postgres port, a database URL, or a libpq host variable.
/// Only `testpg.rs` (which publishes 5432 from inside the container, and hands a client tool the container cluster's
/// libpq login through `TestDb::client_env`) and this file may. A test that runs `pg_dump` or `psql` against the
/// container takes its login from `client_env` and so names no libpq variable itself.
#[test]
fn no_source_points_at_a_host_postgres() {
    let root = workspace_root();
    let mut files = Vec::new();
    rust_files(&root.join("crates"), &mut files);
    rust_files(&root.join("examples"), &mut files);
    let mut offenders = Vec::new();
    for f in files {
        let rel = f.strip_prefix(&root).unwrap().to_string_lossy().to_string();
        // testpg.rs is the container helper: its references point at the container it started. The rest hold
        // refusal lists (keys a process must NOT be started with). They never connect.
        let allowed = rel.ends_with("melt-runtime/src/testpg.rs")
            || rel.ends_with("melt-runtime/tests/containers_only.rs")
            || rel.ends_with("melt-runtime/tests/testpg_harness_marker.rs")
            || rel.ends_with("melt-core/src/config.rs")
            || rel.ends_with("melt-worker/src/config.rs");
        if allowed {
            continue;
        }
        let names_web_origins = rel == "crates/melt-auth/tests/passkey.rs";
        let text = fs::read_to_string(&f).unwrap_or_default();
        for b in BANNED {
            let named = |l: &str| {
                if names_web_origins && b == "localhost:" {
                    banned_in(&without_web_origins(l)).contains(&b)
                } else {
                    banned_in(l).contains(&b)
                }
            };
            if text.lines().any(named) {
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
