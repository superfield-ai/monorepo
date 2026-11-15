//! The database probe workload of `tests/deploy_db_broker.rs`: one static binary, std only, built with rustc.
//!
//! It runs as a `melt deploy` job. First it writes what it can see to `/out/seen`: its whole environment, then the
//! bytes of every regular file under each directory `PROBE_SCAN` names (colon-separated, its mount targets). The
//! test scans that file for every database password. Then it connects to its database exactly as libpq does with
//! `host=$MELT_DB_HOST port=$MELT_DB_PORT` and no password: the Unix socket `$MELT_DB_HOST/.s.PGSQL.$MELT_DB_PORT`,
//! a protocol 3.0 startup naming `$MELT_DB_USER` and `$MELT_DB_NAME`, and `select current_user`. It writes
//! `user=<name>` or `error=<why>` to `/out/result`, and exits 0 only when the server says it is `$MELT_DB_USER`.
//!
//! `PROBE_PREFIXES` (comma-separated) names more `env_prefix`es of a `databases` list (feature
//! `melt-deploy-multiple-database-brokers`). For each prefix `P` it connects the same way with `P` before each key,
//! such as `AUDIT_MELT_DB_HOST`, and writes `/out/result-P`. It exits 0 only when every connection is its role.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

fn scan(dir: &std::path::Path, out: &mut Vec<u8>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            scan(&e.path(), out);
        } else if ft.is_file() {
            if let Ok(b) = std::fs::read(e.path()) {
                out.extend_from_slice(format!("file {}\n", e.path().display()).as_bytes());
                out.extend_from_slice(&b);
                out.push(b'\n');
            }
        }
    }
}

fn read_message(s: &mut UnixStream) -> Result<(u8, Vec<u8>), String> {
    let mut head = [0u8; 5];
    s.read_exact(&mut head).map_err(|e| format!("read: {e}"))?;
    let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
    if !(4..=1 << 20).contains(&len) {
        return Err(format!("bad message length {len}"));
    }
    let mut body = vec![0u8; len - 4];
    s.read_exact(&mut body).map_err(|e| format!("read: {e}"))?;
    Ok((head[0], body))
}

fn error_text(body: &[u8]) -> String {
    body.split(|b| *b == 0)
        .filter(|f| f.first() == Some(&b'M') || f.first() == Some(&b'C'))
        .map(|f| String::from_utf8_lossy(&f[1..]).into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

fn query_user(prefix: &str) -> Result<String, String> {
    let var = |k: &str| {
        let k = format!("{prefix}{k}");
        std::env::var(&k).map_err(|_| format!("{k} is not set"))
    };
    let (host, port, user, db) = (
        var("MELT_DB_HOST")?,
        var("MELT_DB_PORT")?,
        var("MELT_DB_USER")?,
        var("MELT_DB_NAME")?,
    );
    let path = format!("{host}/.s.PGSQL.{port}");
    let mut s = UnixStream::connect(&path).map_err(|e| format!("connect {path}: {e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let mut body = Vec::new();
    body.extend_from_slice(&196608u32.to_be_bytes());
    for (k, v) in [("user", user.as_str()), ("database", db.as_str())] {
        body.extend_from_slice(k.as_bytes());
        body.push(0);
        body.extend_from_slice(v.as_bytes());
        body.push(0);
    }
    body.push(0);
    let mut startup = ((body.len() + 4) as u32).to_be_bytes().to_vec();
    startup.extend_from_slice(&body);
    s.write_all(&startup).map_err(|e| format!("write: {e}"))?;
    loop {
        match read_message(&mut s)? {
            (b'R', b) if b.len() >= 4 && b[..4] == [0, 0, 0, 0] => {}
            (b'R', _) => return Err("the endpoint asked for a password".into()),
            (b'E', b) => return Err(error_text(&b)),
            (b'Z', _) => break,
            _ => {}
        }
    }
    let sql = b"select current_user\0";
    let mut q = vec![b'Q'];
    q.extend_from_slice(&((sql.len() + 4) as u32).to_be_bytes());
    q.extend_from_slice(sql);
    s.write_all(&q).map_err(|e| format!("write: {e}"))?;
    let mut got = None;
    loop {
        match read_message(&mut s)? {
            (b'D', b) if b.len() >= 6 => {
                let len = i32::from_be_bytes([b[2], b[3], b[4], b[5]]);
                if len >= 0 && b.len() >= 6 + len as usize {
                    got = Some(String::from_utf8_lossy(&b[6..6 + len as usize]).into_owned());
                }
            }
            (b'E', b) => return Err(error_text(&b)),
            (b'Z', _) => break,
            _ => {}
        }
    }
    let _ = s.write_all(&[b'X', 0, 0, 0, 4]);
    got.ok_or_else(|| "no row".into())
}

fn main() {
    let mut seen = Vec::new();
    for (k, v) in std::env::vars_os() {
        seen.extend_from_slice(format!("env {}={}\n", k.to_string_lossy(), v.to_string_lossy()).as_bytes());
    }
    if let Ok(dirs) = std::env::var("PROBE_SCAN") {
        for d in dirs.split(':').filter(|d| !d.is_empty()) {
            scan(std::path::Path::new(d), &mut seen);
        }
    }
    std::fs::write("/out/seen", &seen).expect("write /out/seen");
    let more = std::env::var("PROBE_PREFIXES").unwrap_or_default();
    let mut exit = 0;
    for prefix in std::iter::once("").chain(more.split(',').filter(|p| !p.is_empty())) {
        let want = std::env::var(format!("{prefix}MELT_DB_USER")).ok();
        // `PROBE_ANY_USER` is set for a rotated credential: the endpoint's role is a logical name, and the server
        // says which login of the pair it is (`melt-deploy-starts-pg-broker-in-rotation-mode`).
        let any = std::env::var_os("PROBE_ANY_USER").is_some();
        let (result, code) = match query_user(prefix) {
            Ok(u) if any || Some(u.as_str()) == want.as_deref() => (format!("user={u}"), 0),
            Ok(u) => (format!("user={u}"), 2),
            Err(e) => (format!("error={e}"), 3),
        };
        let file = if prefix.is_empty() {
            "/out/result".to_string()
        } else {
            format!("/out/result-{prefix}")
        };
        std::fs::write(&file, result).expect("write the result");
        if exit == 0 {
            exit = code;
        }
    }
    std::process::exit(exit);
}
