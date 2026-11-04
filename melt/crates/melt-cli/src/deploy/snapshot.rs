//! The labeled database snapshot before a migration, and `melt deploy restore` (docs/design/deploy.md, "Snapshot
//! before a migration"). Blueprint DEPLOY-P-017 and DEPLOY-C-034.
//!
//! A spec with `snapshot:` names a Postgres service and the jobs it guards. Before the first guarded job of a run,
//! `melt deploy` runs `pg_dump` from the database service's own image, as the service's user, on the host network,
//! into `<root>/deploy/snapshots/<label>/dump`. It then reads the dump back with `pg_restore --list`, checks its
//! header, and only then writes `snapshot.json`, the record that makes the label restorable. A snapshot that cannot
//! be taken or checked stops the run before the job starts.
//!
//! `melt deploy restore <spec> <label>` restores the dump into a new database, and only when that has finished in
//! one transaction does it swap the new database in for the old one. A restore that fails part way leaves the
//! database as it was.
//!
//! The dump and restore connect with the role the database service's `pg` health check names, its password read
//! from the service's mounted secret and handed to the tool through a `PGPASSFILE` that is removed afterwards.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{chown, OpenOptionsExt, PermissionsExt};
use std::path::Path;

use melt_runtime::{HealthCheck, Mount, Network, Probe, Runtime, ServiceSpec};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};

use super::{
    hex, log_run_with, numeric_user, observe, open_runtime, run_to_end, Report, SnapshotSpec, Spec,
    Workload,
};

/// Where a tool container sees the snapshot's directory.
const TARGET: &str = "/run/snapshot";
/// The database a restore builds before it swaps it in.
const STAGING: &str = "melt_restore";
/// The database a restore connects to while it drops and renames the others.
const MAINTENANCE: &str = "template1";
/// A custom-format `pg_dump` archive starts with these bytes.
const DUMP_MAGIC: &[u8] = b"PGDMP";

/// The database service and what its `pg` health check says about how to reach it.
struct Db<'a> {
    snap: &'a SnapshotSpec,
    w: &'a Workload,
    port: u16,
    user: String,
    database: String,
    password_file: String,
}

fn database(spec: &Spec) -> Result<Db<'_>, String> {
    let snap = spec.snapshot.as_ref().ok_or(
        "this spec has no snapshot section, so it names no database to snapshot or restore",
    )?;
    let w = spec
        .services
        .iter()
        .find(|w| w.name == snap.service)
        .ok_or_else(|| format!("snapshot: service {} is not in the spec", snap.service))?;
    match w.health.as_ref().map(|h| &h.probe) {
        Some(Probe::Postgres {
            port,
            user,
            database,
            password_file,
            ..
        }) => Ok(Db {
            snap,
            w,
            port: *port,
            user: user.clone(),
            database: database.clone(),
            password_file: password_file.clone(),
        }),
        _ => Err(format!(
            "snapshot: service {} is not a database",
            snap.service
        )),
    }
}

impl Db<'_> {
    fn owner(&self) -> Option<(u32, u32)> {
        self.w.user.as_deref().and_then(numeric_user)
    }

    fn password(&self, root: &Path) -> Result<String, String> {
        let path = self.w.secrets_dir(root).join(&self.password_file);
        fs::read_to_string(&path)
            .map(|p| p.trim_end().to_string())
            .map_err(|e| {
                format!(
                    "snapshot: cannot read the password of {} from {}: {e}",
                    self.w.name,
                    path.display()
                )
            })
    }

    /// The connection arguments every tool takes.
    fn conn(&self, database: &str) -> Vec<String> {
        vec![
            "-h".into(),
            "127.0.0.1".into(),
            "-p".into(),
            self.port.to_string(),
            "-U".into(),
            self.user.clone(),
            "-d".into(),
            database.into(),
            "-w".into(),
        ]
    }

    /// A one-shot container that runs `program` from `pg_bin` in the database's image, as the database's user, on
    /// the host network, with the snapshot directory mounted read-write and nothing else.
    fn tool(&self, dir: &Path, program: &str, args: Vec<String>) -> ServiceSpec {
        let mut s = ServiceSpec::new(
            &self.snap.tool_name(),
            self.w.digest(),
            HealthCheck::http(1, "/"),
        );
        s.entrypoint = Some(vec![format!("{}/{program}", self.snap.pg_bin)]);
        s.args = Some(args);
        s.env = vec![("PGPASSFILE".into(), format!("{TARGET}/.pgpass"))];
        s.network = Network::Host;
        s.read_only_root = true;
        s.user = self.w.user.clone();
        s.mounts = vec![Mount {
            source: dir.to_path_buf(),
            target: TARGET.into(),
            read_only: false,
        }];
        // The unprivileged tier confines the tool to the ports it names.
        s.tcp_ports = vec![self.port];
        s.weak_isolation_ok = true;
        s
    }

    fn run(
        &self,
        rt: &Runtime,
        dir: &Path,
        program: &str,
        args: Vec<String>,
        what: &str,
    ) -> Result<(), String> {
        run_to_end(
            rt,
            &self.tool(dir, program, args),
            self.snap.timeout_secs,
            what,
        )
    }

    /// Write a file the tool reads, owned by the database's user and readable by nobody else.
    fn write_private(&self, path: &Path, text: &str) -> Result<(), String> {
        let _ = fs::remove_file(path);
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        f.write_all(text.as_bytes())
            .and_then(|()| f.sync_all())
            .map_err(|e| format!("{}: {e}", path.display()))?;
        self.give(path)
    }

    fn give(&self, path: &Path) -> Result<(), String> {
        if let Some((uid, gid)) = self.owner() {
            chown(path, Some(uid), Some(gid))
                .map_err(|e| format!("cannot give {} to {uid}: {e}", path.display()))?;
        }
        Ok(())
    }

    /// The `.pgpass` line for this database: any database name, so a restore can reach the maintenance database.
    fn pgpass(&self, password: &str) -> String {
        let esc = |s: &str| s.replace('\\', "\\\\").replace(':', "\\:");
        format!(
            "127.0.0.1:{}:*:{}:{}\n",
            self.port,
            esc(&self.user),
            esc(password)
        )
    }
}

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// `YYYYMMDDTHHMMSSZ` in UTC for a time in milliseconds since the epoch.
pub(crate) fn utc_stamp(ms: u128) -> String {
    let secs = (ms / 1000) as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (h, m, s) = (rem / 3600, rem % 3600 / 60, rem % 60);
    // Days to a civil date (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(mo <= 2);
    format!("{y:04}{mo:02}{d:02}T{h:02}{m:02}{s:02}Z")
}

/// A label names one directory under the snapshots directory, and nothing else.
pub(crate) fn valid_label(label: &str) -> bool {
    (1..=200).contains(&label.len())
        && !label.starts_with('.')
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn sha256_file(path: &Path) -> Result<(u64, String), String> {
    let bytes = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok((bytes.len() as u64, hex(&Sha256::digest(&bytes))))
}

/// Take the labeled snapshot of the database before `job`, and return its label. The record (`snapshot.json`) is
/// written only once the dump has been read back, so a label that has one is restorable.
pub(super) fn take(rt: &Runtime, spec: &Spec, job: &str) -> Result<String, String> {
    let db = database(spec)?;
    let started_ms = now_ms();
    let base = spec.snapshots_dir();
    fs::create_dir_all(&base).map_err(|e| format!("snapshot: {}: {e}", base.display()))?;
    fs::set_permissions(&base, fs::Permissions::from_mode(0o711))
        .map_err(|e| format!("snapshot: {}: {e}", base.display()))?;
    let stem = format!("{}-{}", spec.release, utc_stamp(started_ms));
    let (label, dir) = (1..)
        .map(|n| {
            let label = if n == 1 {
                stem.clone()
            } else {
                format!("{stem}-{n}")
            };
            let dir = base.join(&label);
            (label, dir)
        })
        .find(|(_, dir)| !dir.exists())
        .expect("a free label");
    fs::create_dir(&dir).map_err(|e| format!("snapshot {label}: {}: {e}", dir.display()))?;
    let result = (|| {
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("{}: {e}", dir.display()))?;
        db.give(&dir)?;
        db.write_private(&dir.join(".pgpass"), &db.pgpass(&db.password(&spec.root)?))?;
        let mut args = db.conn(&db.database);
        args.extend(["-Fc".into(), "-f".into(), format!("{TARGET}/dump")]);
        db.run(rt, &dir, "pg_dump", args, "pg_dump")?;
        let toc = vec![
            "--list".into(),
            "-f".into(),
            format!("{TARGET}/toc.txt"),
            format!("{TARGET}/dump"),
        ];
        db.run(rt, &dir, "pg_restore", toc, "pg_restore --list")?;
        let dump = dir.join("dump");
        let head = fs::read(&dump).map_err(|e| format!("the dump is not readable: {e}"))?;
        if !head.starts_with(DUMP_MAGIC) {
            return Err("the dump is not a pg_dump custom archive".to_string());
        }
        let toc = fs::read_to_string(dir.join("toc.txt"))
            .map_err(|e| format!("the dump's table of contents is not readable: {e}"))?;
        if toc.trim().is_empty() {
            return Err("the dump's table of contents is empty".to_string());
        }
        let (bytes, sha) = sha256_file(&dump)?;
        let record = json!({
            "label": label,
            "release": spec.release,
            "service": db.w.name,
            "database": db.database,
            "image": db.w.digest().to_string(),
            "before_job": job,
            "started_ms": started_ms as u64,
            "verified_ms": now_ms() as u64,
            "dump_bytes": bytes,
            "dump_sha256": sha,
        });
        let tmp = dir.join("snapshot.json.new");
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| format!("{}: {e}", tmp.display()))?;
        f.write_all(format!("{record:#}\n").as_bytes())
            .and_then(|()| f.sync_all())
            .map_err(|e| format!("{}: {e}", tmp.display()))?;
        fs::rename(&tmp, dir.join("snapshot.json")).map_err(|e| format!("snapshot.json: {e}"))
    })();
    let _ = fs::remove_file(dir.join(".pgpass"));
    match result {
        Ok(()) => Ok(label),
        Err(e) => {
            // A snapshot that is not whole is not kept, so no label without a record is left to mislead.
            let _ = fs::remove_dir_all(&dir);
            Err(format!(
                "snapshot of {} before job {job} could not be taken, so the job did not run: {e}",
                db.w.name
            ))
        }
    }
}

fn ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

fn literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// `melt deploy restore <spec> <label>`. Every refusal before the database is touched is an `Err` (exit 2). A
/// restore that fails once it has started returns exit code 1, and the database is the one it found.
pub(super) fn restore(spec: &Spec, label: &str) -> Result<Report, String> {
    let db = database(spec)?;
    let base = spec.snapshots_dir();
    if !valid_label(label) {
        return Err(format!(
            "no snapshot labeled {label:?}: a label is 1 to 200 of letters, digits, '.', '_' and '-'"
        ));
    }
    let dir = base.join(label);
    let record_path = dir.join("snapshot.json");
    let text = match fs::read_to_string(&record_path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!(
                "no snapshot labeled {label} under {}",
                base.display()
            ))
        }
        Err(e) => return Err(format!("{}: {e}", record_path.display())),
    };
    let record: Value = serde_json::from_str(&text).map_err(|e| {
        format!(
            "snapshot {label}: {} is not valid: {e}",
            record_path.display()
        )
    })?;
    if record["service"] != json!(db.w.name) || record["database"] != json!(db.database) {
        return Err(format!(
            "snapshot {label} is of service {} database {}, and this spec names service {} database {}",
            record["service"], record["database"], db.w.name, db.database
        ));
    }
    if [MAINTENANCE, "template0", STAGING].contains(&db.database.as_str()) {
        return Err(format!(
            "snapshot: restore cannot replace the database {}",
            db.database
        ));
    }
    let dump = dir.join("dump");
    let (bytes, sha) = sha256_file(&dump).map_err(|e| format!("snapshot {label}: {e}"))?;
    if json!(bytes) != record["dump_bytes"] || json!(sha) != record["dump_sha256"] {
        return Err(format!(
            "snapshot {label} is damaged: its dump does not match the sha256 recorded when it was taken"
        ));
    }
    let hold = open_runtime(spec, true)?;
    let rt = hold.rt();
    let healthy =
        observe(rt, &db.w.name).is_some_and(|o| o.health == melt_runtime::Health::Healthy);
    if !healthy {
        return Err(format!(
            "snapshot: restore needs {} running and healthy. Deploy the spec first",
            db.w.name
        ));
    }

    let mut lines = vec![format!(
        "snapshot {label}: restoring database {} of {}",
        db.database, db.w.name
    )];
    let prepare = format!(
        "drop database if exists {staging} with (force);\n\
         select format('create database %I template template0 owner %I encoding %L lc_collate %L lc_ctype %L', {staging_lit}, pg_get_userbyid(datdba), pg_encoding_to_char(encoding), datcollate, datctype) from pg_database where datname = {db_lit} \\gexec\n",
        staging = ident(STAGING),
        staging_lit = literal(STAGING),
        db_lit = literal(&db.database),
    );
    let swap = format!(
        "drop database {db} with (force);\nalter database {staging} rename to {db};\n",
        db = ident(&db.database),
        staging = ident(STAGING),
    );
    let psql = |file: &str| {
        let mut a = db.conn(MAINTENANCE);
        a.extend([
            "-X".into(),
            "-v".into(),
            "ON_ERROR_STOP=1".into(),
            "-f".into(),
            format!("{TARGET}/{file}"),
        ]);
        a
    };
    let result = (|| {
        db.write_private(&dir.join(".pgpass"), &db.pgpass(&db.password(&spec.root)?))?;
        db.write_private(&dir.join("prepare.sql"), &prepare)?;
        db.write_private(&dir.join("swap.sql"), &swap)?;
        db.run(rt, &dir, "psql", psql("prepare.sql"), "restore: prepare")?;
        let mut args = db.conn(STAGING);
        args.extend([
            "--exit-on-error".into(),
            "--single-transaction".into(),
            format!("{TARGET}/dump"),
        ]);
        db.run(rt, &dir, "pg_restore", args, "restore: pg_restore")?;
        db.run(rt, &dir, "psql", psql("swap.sql"), "restore: swap")
    })();
    for f in [".pgpass", "prepare.sql", "swap.sql"] {
        let _ = fs::remove_file(dir.join(f));
    }
    let services = [db.w.name.clone()];
    match result {
        Ok(()) => {
            log_run_with(spec, rt.tier(), "restored", &services, None, Some(label));
            lines.push(format!(
                "database {} is back at snapshot {label}. A rollback of images and configuration is separate: run melt deploy with the release that matches it",
                db.database
            ));
            Ok(Report { code: 0, lines })
        }
        Err(e) => {
            log_run_with(
                spec,
                rt.tier(),
                "restore-failed",
                &services,
                Some(&e),
                Some(label),
            );
            lines.push(format!("error: {e}"));
            lines.push(format!(
                "database {} was not replaced: the restore builds a new database and swaps it in only at the end",
                db.database
            ));
            Ok(Report { code: 1, lines })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_label_stamp_is_utc_and_sorts_by_time() {
        assert_eq!(utc_stamp(0), "19700101T000000Z");
        assert_eq!(utc_stamp(1_700_000_000_000), "20231114T221320Z");
        assert_eq!(utc_stamp(951_782_400_000), "20000229T000000Z");
        assert!(utc_stamp(1_700_000_000_000) < utc_stamp(1_700_000_001_000));
    }

    #[test]
    fn a_label_names_one_directory_and_nothing_else() {
        assert!(valid_label("pg-20231114T221320Z"));
        assert!(valid_label("pg-20231114T221320Z-2"));
        for bad in ["", ".", "..", "../x", "a/b", ".hidden", "a b"] {
            assert!(!valid_label(bad), "{bad:?}");
        }
    }

    #[test]
    fn sql_names_and_text_are_quoted() {
        assert_eq!(ident("a\"b"), "\"a\"\"b\"");
        assert_eq!(literal("it's"), "'it''s'");
    }
}
