//! The labeled database snapshot before a migration, and `melt deploy restore` (docs/design/deploy.md, "Snapshot
//! before a migration"). Blueprint DEPLOY-P-017 and DEPLOY-C-034.
//!
//! A spec with `snapshot:` names a Postgres service and the jobs it guards. Before the first guarded job of a run,
//! `melt deploy` runs `pg_dump` from the database service's own image, as the service's user, with no network,
//! into `<root>/deploy/snapshots/<label>/dump`. It then reads the dump back with `pg_restore --list`, checks its
//! header, and only then writes `snapshot.json`, the record that makes the label restorable. A snapshot that cannot
//! be taken or checked stops the run before the job starts.
//!
//! `melt deploy restore <spec> <label>` restores the dump into a new database, and only when that has finished in
//! one transaction does it swap the new database in for the old one. A restore that fails part way leaves the
//! database as it was.
//!
//! `snapshot: databases:` names the other databases of the same server a snapshot covers, each with the admin role's
//! broker on it (feature `melt-snapshot-covers-several-databases`). One label holds every dump: the snapshot's own at
//! `<label>/dump`, each other at `<label>/databases/<name>/dump`, and the record lists them all. A restore builds every
//! database before it swaps any in, so a failed build of any leaves all as they were.
//!
//! The dump and restore connect with the role the database service's `pg` health check names, and that check
//! must name `broker`: every tool reaches Postgres through the admin role's CCSD Postgres brokers, with no password
//! (feature `melt-snapshot-through-ccsd-broker`, ccsd ADR 0013). A broker serves one role on one database, so the
//! dump goes through the health check's broker, and `snapshot: brokers:` names one broker for each other database
//! the tools touch: `template1`, `melt_restore` and, for a backup's check, `melt_verify`. A tool is given only those
//! endpoint directories, no network, and no password file. A snapshot of a database whose `pg` health check names
//! `password_secret` is refused by name (feature `melt-snapshot-password-secret-refused-and-grant-run`): no tool
//! reads a password, and no `.pgpass` or `PGPASSFILE` is ever written.
//!
//! On the native provider (`provider: fastenv`) the same code takes and restores the snapshot. Only the tool runner
//! differs ([`Tools`]): each tool is a one-shot provider job from the database's image that writes to the snapshot
//! volume, whose host directory holds the labeled snapshots. It reaches Postgres only through the admin role's CCSD
//! brokers, one per database as above, whose sockets are in `broker_volume`, a provider volume of their own that the
//! job mounts read-only at [`BROKERS_TARGET`] (ccsd ADR 0013, step 12). It has no egress, no password and no
//! `PGPASSFILE`. The connection comes from the `snapshot:` section's native fields, because the native provider maps
//! no `pg` check. A native snapshot that names `password_secret` or `port` is refused by name.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{chown, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use melt_runtime::{HealthCheck, Mount, Network, Probe, Runtime, ServiceSpec};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};

use super::{
    hex, numeric_user, observe, open_runtime, run_to_end, BrokerEndpoint, Report,
    SnapshotDatabaseBroker, SnapshotSpec, Spec, Workload,
};

/// Where a tool container sees the snapshot's directory. On the native provider the snapshot volume is mounted
/// here, and a label's directory is `<TARGET>/<label>`.
pub(crate) const TARGET: &str = "/run/snapshot";

/// Where a native tool job sees the admin role's broker sockets: the broker volume, mounted read-only.
pub(crate) const BROKERS_TARGET: &str = "/run/pg-brokers";

/// Why a native snapshot's brokers are not ready, before any change: the broker volume's directory must hold only
/// sockets (a broker volume holds nothing else), and a broker must listen on each socket the snapshot names. Empty
/// for a spec with no native snapshot.
pub(crate) fn native_broker_refusals(spec: &Spec) -> Vec<String> {
    let Some((snap, b)) = spec
        .snapshot
        .as_ref()
        .and_then(|s| s.native.as_ref().map(|n| (s, &n.brokers)))
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    match fs::read_dir(&b.volume_dir) {
        Err(e) => out.push(format!(
            "snapshot: broker_volume volume_dir {}: {e}. It is the directory the admin role's brokers listen in",
            b.volume_dir.display()
        )),
        Ok(rd) => {
            for e in rd.flatten() {
                let socket = fs::symlink_metadata(e.path())
                    .map(|m| std::os::unix::fs::FileTypeExt::is_socket(&m.file_type()))
                    .unwrap_or(false);
                if !socket {
                    out.push(format!(
                        "snapshot: broker_volume volume_dir {} holds {}, which is not a socket. A broker volume holds only the admin role's broker sockets",
                        b.volume_dir.display(),
                        e.file_name().to_string_lossy()
                    ));
                }
            }
        }
    }
    let listed = snap.databases.iter().filter_map(|d| match d.broker {
        SnapshotDatabaseBroker::Socket(s) => Some((format!("of databases {}", d.name), s)),
        SnapshotDatabaseBroker::Endpoint(_) => None,
    });
    for (k, s) in b
        .sockets()
        .into_iter()
        .map(|(k, s)| (k.to_string(), s))
        .chain(listed)
    {
        let path = b.volume_dir.join(format!(".s.PGSQL.{s}"));
        let listening = fs::symlink_metadata(&path)
            .map(|m| std::os::unix::fs::FileTypeExt::is_socket(&m.file_type()))
            .unwrap_or(false);
        if !listening {
            out.push(format!(
                "snapshot: broker_volume {k}: no CCSD Postgres broker listens at {}. Start ccsd-pg-broker for the admin role on that socket first",
                path.display()
            ));
        }
    }
    out
}

/// How a native deploy runs one snapshot tool: a one-shot provider job from the database's image, with the snapshot
/// volume mounted at [`TARGET`], that must exit 0 within the section's `timeout_secs`. Built in `native_deploy.rs`.
pub(crate) trait NativeTools {
    /// Run `command` (a program of the database's image and its arguments) with `env` to exit 0.
    fn run(
        &self,
        command: Vec<String>,
        env: Vec<(String, String)>,
        what: &str,
    ) -> Result<(), String>;
    /// Whether the database service runs and its readiness probe passes, as the provider observes it.
    fn db_healthy(&self) -> Result<bool, String>;
}

/// Who runs the snapshot's tools: the legacy launcher's runtime, or the native provider.
pub(crate) enum Tools<'a> {
    Legacy(&'a Runtime),
    Native(&'a dyn NativeTools),
}
/// The database a restore builds before it swaps it in.
const STAGING: &str = "melt_restore";
/// The database a restore connects to while it drops and renames the others.
const MAINTENANCE: &str = "template1";
/// The database a backup's check restores into when the tools go through brokers. A broker is configured for one
/// database name, so the name is fixed, as `melt_restore` is.
pub(crate) const BROKER_SCRATCH: &str = "melt_verify";
/// A custom-format `pg_dump` archive starts with these bytes.
const DUMP_MAGIC: &[u8] = b"PGDMP";

#[cfg(test)]
thread_local! {
    /// DEFEAT HOOK (test build only): cover only the snapshot's own database, as before `snapshot: databases:`, so
    /// the several-database test must fail on the database left out.
    pub(crate) static DUMP_ONLY_OWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// How a tool reaches Postgres: through the admin role's CCSD brokers, one per database, with no password. There
/// is no other way: a snapshot never reads a password.
struct Access {
    /// The `pg` health check's broker, on the snapshot's own database.
    main: BrokerEndpoint,
    /// On `template1`.
    maintenance: BrokerEndpoint,
    /// On `melt_restore`.
    staging: BrokerEndpoint,
    /// On `melt_verify`, when the spec names one.
    scratch: Option<BrokerEndpoint>,
    /// On each other database the snapshot covers (`snapshot: databases:`), in spec order.
    others: Vec<(String, BrokerEndpoint)>,
}

/// The database service and what its `pg` health check says about how to reach it.
struct Db<'a> {
    snap: &'a SnapshotSpec,
    w: &'a Workload,
    user: String,
    database: String,
    access: Access,
    native: bool,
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
    if let Some(n) = &snap.native {
        // Every broker is a socket in the one broker volume, which the tool job mounts read-only at BROKERS_TARGET.
        let at = |socket: u16| BrokerEndpoint {
            endpoint: PathBuf::from(BROKERS_TARGET),
            socket,
        };
        let others = snap
            .databases
            .iter()
            .map(|d| match d.broker {
                SnapshotDatabaseBroker::Socket(s) => Ok((d.name.clone(), at(s))),
                SnapshotDatabaseBroker::Endpoint(_) => Err(format!(
                    "snapshot: databases {} names broker, and the native provider takes socket",
                    d.name
                )),
            })
            .collect::<Result<Vec<_>, String>>()?;
        return Ok(Db {
            snap,
            w,
            user: n.user.clone(),
            database: n.database.clone(),
            access: Access {
                main: at(n.brokers.main),
                maintenance: at(n.brokers.maintenance),
                staging: at(n.brokers.staging),
                scratch: n.brokers.scratch.map(at),
                others,
            },
            native: true,
        });
    }
    let others = snap
        .databases
        .iter()
        .map(|d| match &d.broker {
            SnapshotDatabaseBroker::Endpoint(e) => Ok((d.name.clone(), e.clone())),
            SnapshotDatabaseBroker::Socket(_) => Err(format!(
                "snapshot: databases {} names socket, and the legacy launcher takes broker {{endpoint, socket}}",
                d.name
            )),
        })
        .collect::<Result<Vec<_>, String>>()?;
    match (w.health.as_ref().map(|h| &h.probe), &snap.brokers) {
        (
            Some(Probe::PostgresBroker {
                endpoint,
                socket,
                user,
                database,
            }),
            Some(b),
        ) => Ok(Db {
            snap,
            w,
            user: user.clone(),
            database: database.clone(),
            access: Access {
                // The dump broker when the spec names one (the tools' own principal, ccsd ADR 0013, step 13),
                // else the health check's.
                main: b.dump.clone().unwrap_or(BrokerEndpoint {
                    endpoint: endpoint.clone(),
                    socket: *socket,
                }),
                maintenance: b.maintenance.clone(),
                staging: b.staging.clone(),
                scratch: b.scratch.clone(),
                others,
            },
            native: false,
        }),
        // The password path is refused by name, never taken: a tool would read the password from a file.
        (Some(Probe::Postgres { .. }), _) => Err(super::snapshot_password_refused(&snap.service)),
        (Some(Probe::PostgresBroker { .. }), None) => Err(format!(
            "snapshot: service {}'s pg health check goes through a CCSD broker, and the snapshot names no brokers",
            snap.service
        )),
        _ => Err(format!(
            "snapshot: service {} is not a database",
            snap.service
        )),
    }
}

impl Db<'_> {
    /// Every database the snapshot covers, the snapshot's own first, each with the directory of its dump in the
    /// label: `""` for the snapshot's own (so a label taken before several databases restores as it did), and
    /// `databases/<name>/` for each other.
    fn covered(&self) -> Vec<(String, String)> {
        #[cfg(test)]
        if DUMP_ONLY_OWN.with(|d| d.get()) {
            return vec![(self.database.clone(), String::new())];
        }
        std::iter::once((self.database.clone(), String::new()))
            .chain(
                self.access
                    .others
                    .iter()
                    .map(|(n, _)| (n.clone(), format!("databases/{n}/"))),
            )
            .collect()
    }

    /// Whether the spec names several databases (`snapshot: databases:`). A spec that names none keeps every step,
    /// record field and line it had before.
    fn several(&self) -> bool {
        !self.access.others.is_empty()
    }

    fn owner(&self) -> Option<(u32, u32)> {
        self.w.user.as_deref().and_then(numeric_user)
    }

    /// The connection arguments every tool takes. Through brokers, `database` picks the one broker that serves it,
    /// and a database no broker serves is refused: a tool never asks a broker for another database.
    fn conn(&self, database: &str) -> Result<Vec<String>, String> {
        let a = &self.access;
        let b = if database == self.database {
            Some(&a.main)
        } else if let Some((_, b)) = a.others.iter().find(|(n, _)| n == database) {
            Some(b)
        } else if database == MAINTENANCE {
            Some(&a.maintenance)
        } else if database == STAGING {
            Some(&a.staging)
        } else if database == BROKER_SCRATCH {
            a.scratch.as_ref()
        } else {
            None
        };
        let b = b.ok_or_else(|| {
            format!(
                "snapshot: no broker of the snapshot serves the database {database}{}",
                if database == BROKER_SCRATCH && self.native {
                    ". A backup's check restores into it, so name broker_volume: scratch, the socket of the admin role's broker on melt_verify"
                } else if database == BROKER_SCRATCH {
                    ". A backup's check restores into it, so name brokers: scratch, the admin role's broker on melt_verify"
                } else {
                    ""
                }
            )
        })?;
        let (host, port) = (b.endpoint.display().to_string(), b.socket);
        Ok(vec![
            "-h".into(),
            host,
            "-p".into(),
            port.to_string(),
            "-U".into(),
            self.user.clone(),
            "-d".into(),
            database.into(),
            "-w".into(),
        ])
    }

    /// The scratch database a backup's check of any label restores into: the one database the scratch broker
    /// serves, whatever the label.
    fn scratch(&self, _label: &str) -> String {
        BROKER_SCRATCH.to_string()
    }

    /// The broker endpoint directories a tool is given, each once.
    fn broker_dirs(&self) -> Vec<PathBuf> {
        let a = &self.access;
        let mut dirs: Vec<PathBuf> = [
            Some(&a.main),
            Some(&a.maintenance),
            Some(&a.staging),
            a.scratch.as_ref(),
        ]
        .into_iter()
        .flatten()
        .chain(a.others.iter().map(|(_, b)| b))
        .map(|b| b.endpoint.clone())
        .collect();
        dirs.sort();
        dirs.dedup();
        dirs
    }

    /// A one-shot container that runs `program` from `pg_bin` in the database's image, as the database's user, with
    /// no network, the snapshot directory mounted read-write and the brokers' endpoint directories read-only.
    /// Where a tool sees the directory of the snapshot labeled `label`.
    fn target(&self, label: &str) -> String {
        if self.native {
            format!("{TARGET}/{label}")
        } else {
            TARGET.to_string()
        }
    }

    fn tool(&self, dir: &Path, program: &str, args: Vec<String>) -> ServiceSpec {
        let mut s = ServiceSpec::new(
            &self.snap.tool_name(),
            self.w.digest(),
            HealthCheck::http(1, "/"),
        );
        s.entrypoint = Some(vec![format!("{}/{program}", self.snap.pg_bin)]);
        s.args = Some(args);
        // No PGPASSFILE and no password of any kind: the brokers log in for the tool.
        s.env = Vec::new();
        s.read_only_root = true;
        s.user = self.w.user.clone();
        s.mounts = vec![Mount {
            source: dir.to_path_buf(),
            target: TARGET.into(),
            read_only: false,
        }];
        // The brokers' sockets are the tool's only way to Postgres: no network and no port. Each endpoint
        // directory is mounted read-only at its own path, as a workload's is, because the unprivileged tier does
        // not translate a socket path. Connecting to a socket on a read-only mount works.
        s.network = Network::Private;
        s.tcp_ports = Vec::new();
        for d in self.broker_dirs() {
            s.mounts.push(Mount {
                source: d.clone(),
                target: d.display().to_string(),
                read_only: true,
            });
        }
        s.weak_isolation_ok = true;
        s
    }

    /// Run one tool to exit 0. `dir` is the label's directory on the host, `target` where the tool sees it.
    fn run(
        &self,
        tools: &Tools,
        dir: &Path,
        program: &str,
        args: Vec<String>,
        what: &str,
    ) -> Result<(), String> {
        match tools {
            Tools::Legacy(rt) => run_to_end(
                rt,
                &self.tool(dir, program, args),
                self.snap.timeout_secs,
                what,
            ),
            Tools::Native(n) => {
                let mut command = vec![format!("{}/{program}", self.snap.pg_bin)];
                command.extend(args);
                // No PGPASSFILE and no password: the brokers log in for the tool.
                n.run(command, Vec::new(), what)
            }
        }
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

    /// Restore the dump into the scratch database `scratch`, then drop it: a backup that cannot be restored is not
    /// a backup. The scratch database is dropped whether the restore worked or not.
    fn verify_restore(
        &self,
        tools: &Tools,
        dir: &Path,
        target: &str,
        scratch: &str,
        dump: &str,
    ) -> Result<(), String> {
        let drop = format!("drop database if exists {} with (force);\n", ident(scratch));
        let create = format!(
            "{drop}create database {} template template0;\n",
            ident(scratch)
        );
        let psql = |file: &str| -> Result<Vec<String>, String> {
            let mut a = self.conn(MAINTENANCE)?;
            a.extend([
                "-X".into(),
                "-v".into(),
                "ON_ERROR_STOP=1".into(),
                "-f".into(),
                format!("{target}/{file}"),
            ]);
            Ok(a)
        };
        // Every broker the check needs is named before anything is created.
        self.conn(scratch)?;
        self.write_private(&dir.join("verify.sql"), &create)?;
        self.write_private(&dir.join("verify_drop.sql"), &drop)?;
        let restored = psql("verify.sql")
            .and_then(|a| self.run(tools, dir, "psql", a, "verify: create scratch"))
            .and_then(|()| {
                let mut args = self.conn(scratch)?;
                args.extend([
                    "--exit-on-error".into(),
                    "--single-transaction".into(),
                    format!("{target}/{dump}"),
                ]);
                self.run(tools, dir, "pg_restore", args, "verify: pg_restore")
            });
        let dropped = psql("verify_drop.sql")
            .and_then(|a| self.run(tools, dir, "psql", a, "verify: drop scratch"));
        for f in ["verify.sql", "verify_drop.sql"] {
            let _ = fs::remove_file(dir.join(f));
        }
        restored.map_err(|e| format!("the dump does not restore into a scratch database: {e}"))?;
        dropped.map_err(|e| format!("the scratch database {scratch} was not dropped: {e}"))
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

/// What a snapshot is for. The record keeps it as `kind`, and the backup retention removes `backup` snapshots only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind<'a> {
    /// The snapshot before the guarded job named here (`kind: pre-migration`).
    BeforeJob(&'a str),
    /// A scheduled backup (`kind: backup`). With `verify`, the dump is restored into a scratch database before the
    /// record is written. `verify: false` exists only for the defeat run that shows the check matters.
    Backup { verify: bool },
}

/// The record's `kind` of a snapshot taken before a guarded job.
pub(crate) const KIND_PRE_MIGRATION: &str = "pre-migration";
/// The record's `kind` of a scheduled backup.
pub(crate) const KIND_BACKUP: &str = "backup";

/// Take the labeled snapshot of the database before `job`, and return its label. The record (`snapshot.json`) is
/// written only once the dump has been read back, so a label that has one is restorable.
pub(crate) fn take(tools: &Tools, spec: &Spec, job: &str) -> Result<String, String> {
    take_kind(tools, spec, Kind::BeforeJob(job))
}

/// Take a labeled snapshot of `kind`, with the same dump, read-back and record as the snapshot before a migration.
/// A backup's label is `<release>-backup-<UTC time>`, and its dump is also restored into a scratch database, which
/// is dropped again, before the record is written.
pub(crate) fn take_kind(tools: &Tools, spec: &Spec, kind: Kind) -> Result<String, String> {
    let db = database(spec)?;
    let started_ms = now_ms();
    let base = spec.snapshots_dir();
    fs::create_dir_all(&base).map_err(|e| format!("snapshot: {}: {e}", base.display()))?;
    fs::set_permissions(&base, fs::Permissions::from_mode(0o711))
        .map_err(|e| format!("snapshot: {}: {e}", base.display()))?;
    let stem = match kind {
        Kind::BeforeJob(_) => format!("{}-{}", spec.release, utc_stamp(started_ms)),
        Kind::Backup { .. } => format!("{}-backup-{}", spec.release, utc_stamp(started_ms)),
    };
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
        let target = db.target(&label);
        let several = db.several();
        let mut entries: Vec<Value> = Vec::new();
        let mut restored_into = None;
        for (name, rel) in db.covered() {
            // With several databases each error names its database, so a failed second dump says which one.
            let named = |e: String| {
                if several {
                    format!("database {name}: {e}")
                } else {
                    e
                }
            };
            let entry = (|| {
                if !rel.is_empty() {
                    for d in [dir.join("databases"), dir.join(&rel)] {
                        if !d.exists() {
                            fs::create_dir(&d).map_err(|e| format!("{}: {e}", d.display()))?;
                        }
                        fs::set_permissions(&d, fs::Permissions::from_mode(0o700))
                            .map_err(|e| format!("{}: {e}", d.display()))?;
                        db.give(&d)?;
                    }
                }
                let mut args = db.conn(&name)?;
                args.extend(["-Fc".into(), "-f".into(), format!("{target}/{rel}dump")]);
                db.run(tools, &dir, "pg_dump", args, "pg_dump")?;
                let toc = vec![
                    "--list".into(),
                    "-f".into(),
                    format!("{target}/{rel}toc.txt"),
                    format!("{target}/{rel}dump"),
                ];
                db.run(tools, &dir, "pg_restore", toc, "pg_restore --list")?;
                let dump = dir.join(format!("{rel}dump"));
                let head = fs::read(&dump).map_err(|e| format!("the dump is not readable: {e}"))?;
                if !head.starts_with(DUMP_MAGIC) {
                    return Err("the dump is not a pg_dump custom archive".to_string());
                }
                let toc = fs::read_to_string(dir.join(format!("{rel}toc.txt")))
                    .map_err(|e| format!("the dump's table of contents is not readable: {e}"))?;
                if toc.trim().is_empty() {
                    return Err("the dump's table of contents is empty".to_string());
                }
                if let Kind::Backup { verify: true } = kind {
                    let scratch = db.scratch(&label);
                    db.verify_restore(tools, &dir, &target, &scratch, &format!("{rel}dump"))?;
                    restored_into = Some(scratch);
                }
                let (bytes, sha) = sha256_file(&dump)?;
                Ok(json!({
                    "database": name,
                    "dump": format!("{rel}dump"),
                    "dump_bytes": bytes,
                    "dump_sha256": sha,
                }))
            })()
            .map_err(named)?;
            entries.push(entry);
        }
        // The record is written only once every database is dumped and checked. Its top-level fields are the
        // snapshot's own database, as before, so no reader of a one-database record breaks.
        let mut record = json!({
            "label": label,
            "kind": match kind {
                Kind::BeforeJob(_) => KIND_PRE_MIGRATION,
                Kind::Backup { .. } => KIND_BACKUP,
            },
            "release": spec.release,
            "service": db.w.name,
            "database": db.database,
            "image": db.w.digest().to_string(),
            "started_ms": started_ms as u64,
            "verified_ms": now_ms() as u64,
            "dump_bytes": entries[0]["dump_bytes"],
            "dump_sha256": entries[0]["dump_sha256"],
        });
        match kind {
            Kind::BeforeJob(job) => record["before_job"] = json!(job),
            Kind::Backup { .. } => record["restored_into"] = json!(restored_into),
        }
        if several {
            record["databases"] = Value::Array(entries);
        }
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
    match result {
        Ok(()) => Ok(label),
        Err(e) => {
            // A snapshot that is not whole is not kept, so no label without a record is left to mislead.
            let _ = fs::remove_dir_all(&dir);
            Err(match kind {
                Kind::BeforeJob(job) => format!(
                    "snapshot of {} before job {job} could not be taken, so the job did not run: {e}",
                    db.w.name
                ),
                Kind::Backup { .. } => {
                    format!("backup of {} could not be taken: {e}", db.w.name)
                }
            })
        }
    }
}

fn ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

fn literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// `melt deploy restore <spec> <label>`. It is refused while a `melt deploy stop` runs. Every refusal before the database is touched is an `Err` (exit 2). A
/// restore that fails once it has started returns exit code 1, and the database is the one it found.
pub(super) fn restore(spec: &Spec, label: &str) -> Result<Report, String> {
    super::unless_stopping(spec, "melt deploy restore", || restore_held(spec, label))
}

fn restore_held(spec: &Spec, label: &str) -> Result<Report, String> {
    if spec.provider.is_some() {
        return crate::native_deploy::restore(spec, label);
    }
    let (db, dir) = checked(spec, label)?;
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
    Ok(run_restore(
        spec,
        &db,
        &dir,
        label,
        &Tools::Legacy(rt),
        Some(rt.tier().as_str()),
    ))
}

/// The restore on the native provider, with the provider's own tool runner. The deploy calls it after a guarded
/// job failed, and `melt deploy restore` calls it for a native spec.
pub(crate) fn restore_native(
    spec: &Spec,
    label: &str,
    tools: &dyn NativeTools,
) -> Result<Report, String> {
    let (db, dir) = checked(spec, label)?;
    if !tools.db_healthy()? {
        return Err(format!(
            "snapshot: restore needs {} running and healthy. Deploy the spec first",
            db.w.name
        ));
    }
    Ok(run_restore(
        spec,
        &db,
        &dir,
        label,
        &Tools::Native(tools),
        Some(crate::deploy::NATIVE_TIER),
    ))
}

/// The snapshot's database service and every database a restore replaces, the snapshot's own first, for the
/// restart that follows a restore on the native provider.
pub(crate) fn database_of(spec: &Spec) -> Result<(String, Vec<String>), String> {
    let db = database(spec)?;
    Ok((
        db.w.name.clone(),
        db.covered().into_iter().map(|(n, _)| n).collect(),
    ))
}

/// The databases a backup of `spec` covers when the spec names several (`snapshot: databases:`), the snapshot's
/// own first. Empty when it names none, so the backup's report keeps its one line.
pub(crate) fn listed_databases(spec: &Spec) -> Vec<String> {
    match database(spec) {
        Ok(db) if db.several() => db.covered().into_iter().map(|(n, _)| n).collect(),
        _ => Vec::new(),
    }
}

/// The restore's checks of a label, for a test that shows a snapshot is restorable as any other.
#[cfg(test)]
pub(crate) fn checked_for_test(spec: &Spec, label: &str) -> Result<(), String> {
    checked(spec, label).map(|_| ())
}

/// Every refusal of a restore before the database is touched: the label, its record, and its dump.
fn checked<'a>(spec: &'a Spec, label: &str) -> Result<(Db<'a>, PathBuf), String> {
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
    let covered = db.covered();
    for (name, _) in &covered {
        if super::snapshot_reserved_database(name) {
            return Err(format!(
                "snapshot: restore cannot replace the database {name}"
            ));
        }
    }
    // The record lists every database the label covers. One written before several databases lists none: it
    // covers the snapshot's own alone. A label that does not cover exactly the spec's databases is refused by name.
    let listed: Vec<Value> = match record.get("databases") {
        None => vec![json!({
            "database": db.database,
            "dump": "dump",
            "dump_bytes": record["dump_bytes"],
            "dump_sha256": record["dump_sha256"],
        })],
        Some(Value::Array(a)) => a.clone(),
        Some(_) => {
            return Err(format!(
                "snapshot {label}: {} is not valid: databases is not a list",
                record_path.display()
            ))
        }
    };
    let entry = |name: &str| listed.iter().find(|e| e["database"] == json!(name));
    if let Some((name, _)) = covered.iter().find(|(n, _)| entry(n).is_none()) {
        return Err(format!(
            "snapshot {label} does not cover database {name}, which this spec names. A restore replaces every database of the spec, so restore an older label with the spec it was taken with"
        ));
    }
    if let Some(extra) = listed
        .iter()
        .map(|e| e["database"].as_str().unwrap_or_default().to_string())
        .find(|n| !covered.iter().any(|(c, _)| c == n))
    {
        return Err(format!(
            "snapshot {label} also covers database {extra}, which this spec does not name. A restore replaces every database of the label, so restore it with the spec it was taken with"
        ));
    }
    // Every dump is checked against its record before any database is touched.
    for (name, rel) in &covered {
        let e = entry(name).expect("checked above");
        let path = format!("{rel}dump");
        if e["dump"] != json!(path) {
            return Err(format!(
                "snapshot {label}: the record puts the dump of database {name} at {}, and it is at {path}",
                e["dump"]
            ));
        }
        let (bytes, sha) =
            sha256_file(&dir.join(&path)).map_err(|e| format!("snapshot {label}: {e}"))?;
        if json!(bytes) != e["dump_bytes"] || json!(sha) != e["dump_sha256"] {
            return Err(if db.several() {
                format!(
                    "snapshot {label} is damaged: the dump of database {name} ({path}) does not match the sha256 recorded when it was taken"
                )
            } else {
                format!(
                    "snapshot {label} is damaged: its dump does not match the sha256 recorded when it was taken"
                )
            });
        }
    }
    Ok((db, dir))
}

/// Restore the checked snapshot. Either provider appends its outcome to `deployments.jsonl`. `tier` is the legacy
/// tier name or the native provider's.
fn run_restore(
    spec: &Spec,
    db: &Db,
    dir: &Path,
    label: &str,
    tools: &Tools,
    tier: Option<&str>,
) -> Report {
    let target = db.target(label);
    let covered = db.covered();
    let several = db.several();
    let names = covered
        .iter()
        .map(|(n, _)| n.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let mut lines = vec![if several {
        format!(
            "snapshot {label}: restoring databases {names} of {}",
            db.w.name
        )
    } else {
        format!(
            "snapshot {label}: restoring database {} of {}",
            db.database, db.w.name
        )
    }];
    // Each database is built in `melt_restore`, created from template0 with the owner, encoding and locale of the
    // current one (or the server's defaults when it no longer exists), then moved aside to `melt_restore_<n>` while
    // the next is built. The last one built stays in `melt_restore`. Only when every one is built are they swapped
    // in, so a pg_restore that fails for any database leaves every database as it was. One database is built and
    // swapped exactly as before several databases.
    let prepare = |name: &str| {
        format!(
            "drop database if exists {staging} with (force);\n\
             select format('create database %I template template0 owner %I encoding %L lc_collate %L lc_ctype %L', {staging_lit}, pg_get_userbyid(datdba), pg_encoding_to_char(encoding), datcollate, datctype) from pg_database where datname = {db_lit} \
             union all select format('create database %I template template0', {staging_lit}) where not exists (select 1 from pg_database where datname = {db_lit}) \\gexec\n",
            staging = ident(STAGING),
            staging_lit = literal(STAGING),
            db_lit = literal(name),
        )
    };
    let staged = |n: usize| format!("{STAGING}_{n}");
    let stage = |n: usize| {
        format!(
            "drop database if exists {aside} with (force);\nalter database {staging} rename to {aside};\n",
            aside = ident(&staged(n)),
            staging = ident(STAGING),
        )
    };
    let last = covered.len() - 1;
    let swap: String = covered
        .iter()
        .enumerate()
        .map(|(i, (name, _))| {
            let from = if i == last {
                STAGING.to_string()
            } else {
                staged(i + 1)
            };
            format!(
                "drop database if exists {db} with (force);\nalter database {from} rename to {db};\n",
                db = ident(name),
                from = ident(&from),
            )
        })
        .collect();
    let cleanup: String = std::iter::once(STAGING.to_string())
        .chain((1..=last).map(staged))
        .map(|d| format!("drop database if exists {} with (force);\n", ident(&d)))
        .collect();
    let psql = |file: &str| -> Result<Vec<String>, String> {
        let mut a = db.conn(MAINTENANCE)?;
        a.extend([
            "-X".into(),
            "-v".into(),
            "ON_ERROR_STOP=1".into(),
            "-f".into(),
            format!("{target}/{file}"),
        ]);
        Ok(a)
    };
    let mut swapping = false;
    let result = (|| {
        for (i, (name, rel)) in covered.iter().enumerate() {
            let named = |e: String| {
                if several {
                    format!("database {name}: {e}")
                } else {
                    e
                }
            };
            (|| {
                db.write_private(&dir.join("prepare.sql"), &prepare(name))?;
                db.run(tools, dir, "psql", psql("prepare.sql")?, "restore: prepare")?;
                let mut args = db.conn(STAGING)?;
                args.extend([
                    "--exit-on-error".into(),
                    "--single-transaction".into(),
                    format!("{target}/{rel}dump"),
                ]);
                db.run(tools, dir, "pg_restore", args, "restore: pg_restore")?;
                if i < last {
                    db.write_private(&dir.join("stage.sql"), &stage(i + 1))?;
                    db.run(tools, dir, "psql", psql("stage.sql")?, "restore: stage")?;
                }
                Ok(())
            })()
            .map_err(named)?;
        }
        db.write_private(&dir.join("swap.sql"), &swap)?;
        swapping = true;
        db.run(tools, dir, "psql", psql("swap.sql")?, "restore: swap")
    })();
    // A restore of several databases that failed before the swap drops every database it built. One that failed
    // in the swap leaves them, because a staged database may be the only copy of one already dropped.
    let mut cleaned = None;
    if result.is_err() && several && !swapping {
        cleaned = Some(
            db.write_private(&dir.join("cleanup.sql"), &cleanup)
                .and_then(|()| psql("cleanup.sql"))
                .and_then(|a| db.run(tools, dir, "psql", a, "restore: clean up")),
        );
    }
    for f in ["prepare.sql", "stage.sql", "swap.sql", "cleanup.sql"] {
        let _ = fs::remove_file(dir.join(f));
    }
    let services = [db.w.name.clone()];
    match result {
        Ok(()) => {
            if let Some(tier) = tier {
                crate::deploy::log_line(spec, tier, "restored", &services, None, Some(label));
            }
            for (i, (name, _)) in covered.iter().enumerate() {
                lines.push(if i == last {
                    format!(
                        "database {name} is back at snapshot {label}. A rollback of images and configuration is separate: run melt deploy with the release that matches it"
                    )
                } else {
                    format!("database {name} is back at snapshot {label}")
                });
            }
            Report { code: 0, lines }
        }
        Err(e) => {
            if let Some(tier) = tier {
                crate::deploy::log_line(
                    spec,
                    tier,
                    "restore-failed",
                    &services,
                    Some(&e),
                    Some(label),
                );
            }
            lines.push(format!("error: {e}"));
            if let Some(Err(c)) = cleaned {
                lines.push(format!(
                    "error: the databases the restore built were not all dropped: {c}. Drop {STAGING} and {STAGING}_<n> through the admin role's broker on template1"
                ));
            }
            lines.push(if !several {
                format!(
                    "database {} was not replaced: the restore builds a new database and swaps it in only at the end",
                    db.database
                )
            } else if swapping {
                format!(
                    "the swap of databases {names} failed part way, and the databases it built were kept: a database that was dropped is in {STAGING} or {STAGING}_<n>"
                )
            } else {
                format!(
                    "databases {names} were not replaced: the restore builds every database first and swaps them in only at the end"
                )
            });
            Report { code: 1, lines }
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

    /// A tool runner that succeeds or fails every step, and says whether the database is healthy.
    struct Stub {
        fail: bool,
        healthy: bool,
    }

    impl NativeTools for Stub {
        fn run(&self, _: Vec<String>, _: Vec<(String, String)>, what: &str) -> Result<(), String> {
            if self.fail {
                Err(format!("{what}: exited 1"))
            } else {
                Ok(())
            }
        }
        fn db_healthy(&self) -> Result<bool, String> {
            Ok(self.healthy)
        }
    }

    /// A brokered spec rooted at a fresh directory holding one snapshot `lbl`, whose dump on disk is `dump` and
    /// whose record names the sha256 of `PGDMP real`. Returns the spec and the path of its `deployments.jsonl`.
    fn restorable(name: &str, dump: &[u8]) -> (Spec, PathBuf) {
        let root = PathBuf::from(
            std::env::var("CARGO_TARGET_TMPDIR")
                .unwrap_or_else(|_| format!("{}/tmp", std::env::var("HOME").unwrap())),
        )
        .join(format!("melt-restore-line-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let digest = "sha256:0000000000000000000000000000000000000000000000000000000000000001";
        let spec = Spec::parse(&format!(
            "release: r7\nruntime:\n  root: {}\n  cgroup: /sys/fs/cgroup/melt\nsnapshot: {{service: db, before: seed, pg_bin: /pg/bin, brokers: {{maintenance: {{endpoint: /run/ccsd/m, socket: 11}}, staging: {{endpoint: /run/ccsd/m, socket: 12}}}}}}\njobs:\n  - name: seed\n    image: db@{digest}\n    after: db\nservices:\n  - name: db\n    image: db@{digest}\n    health: {{kind: pg, port: 6570, user: postgres, database: app, broker: {{endpoint: /run/ccsd/h, socket: 10}}}}\n",
            root.display()
        ))
        .unwrap();
        let dir = spec.snapshots_dir().join("lbl");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("dump"), b"PGDMP real").unwrap();
        let (bytes, sha) = sha256_file(&dir.join("dump")).unwrap();
        fs::write(
            dir.join("snapshot.json"),
            json!({"service": "db", "database": "app", "dump_bytes": bytes, "dump_sha256": sha})
                .to_string(),
        )
        .unwrap();
        fs::write(dir.join("dump"), dump).unwrap();
        let log = spec.state_dir().join("deployments.jsonl");
        (spec, log)
    }

    fn lines(log: &Path) -> Vec<Value> {
        fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[test]
    fn a_native_restore_appends_restored_with_the_label_and_the_native_tier() {
        let (spec, log) = restorable("ok", b"PGDMP real");
        let tools = Stub {
            fail: false,
            healthy: true,
        };
        let r = restore_native(&spec, "lbl", &tools).unwrap();
        assert_eq!(r.code, 0, "{:?}", r.lines);
        let l = lines(&log);
        assert_eq!(l.len(), 1, "{l:?}");
        assert_eq!(l[0]["outcome"], "restored");
        assert_eq!(l[0]["snapshot"], "lbl");
        assert_eq!(l[0]["release"], "r7");
        assert_eq!(l[0]["services"], json!(["db"]));
        assert_eq!(l[0]["tier"], "native");
        assert_eq!(l[0]["reason"], Value::Null);
        let _ = fs::remove_dir_all(spec.snapshots_dir().parent().unwrap());
    }

    #[test]
    fn a_native_restore_that_fails_appends_restore_failed_with_the_reason_and_label() {
        let (spec, log) = restorable("fail", b"PGDMP real");
        let tools = Stub {
            fail: true,
            healthy: true,
        };
        let r = restore_native(&spec, "lbl", &tools).unwrap();
        assert_eq!(r.code, 1, "{:?}", r.lines);
        let l = lines(&log);
        assert_eq!(l.len(), 1, "{l:?}");
        assert_eq!(l[0]["outcome"], "restore-failed");
        assert_eq!(l[0]["snapshot"], "lbl");
        assert_eq!(l[0]["tier"], "native");
        let reason = l[0]["reason"].as_str().unwrap();
        assert!(reason.contains("exited 1"), "{:?}", l[0]);
        let _ = fs::remove_dir_all(spec.snapshots_dir().parent().unwrap());
    }

    #[test]
    fn a_native_restore_refused_before_the_database_is_touched_appends_nothing() {
        let (spec, log) = restorable("refuse", b"PGDMP damaged");
        let ok = Stub {
            fail: false,
            healthy: true,
        };
        let Err(e) = restore_native(&spec, "lbl", &ok) else {
            panic!("a damaged dump was restored");
        };
        assert!(e.contains("damaged"), "{e}");
        assert!(restore_native(&spec, "nope", &ok).is_err());
        let down = Stub {
            fail: false,
            healthy: false,
        };
        assert!(restore_native(&spec, "lbl", &down).is_err());
        assert!(!log.exists(), "a refusal wrote a line: {:?}", lines(&log));
        let _ = fs::remove_dir_all(spec.snapshots_dir().parent().unwrap());
    }

    /// A spec whose database `db` is reached through the admin role's brokers: the health check's on `app`, and
    /// the section's on `template1`, `melt_restore` and, with `scratch`, `melt_verify`.
    fn brokered(scratch: bool) -> Spec {
        let digest = "sha256:0000000000000000000000000000000000000000000000000000000000000001";
        let scratch = if scratch {
            ", scratch: {endpoint: /run/ccsd/v, socket: 13}"
        } else {
            ""
        };
        Spec::parse(&format!(
            "release: r1\nruntime:\n  root: /srv/melt\n  cgroup: /sys/fs/cgroup/melt\nsnapshot: {{service: db, before: seed, pg_bin: /pg/bin, brokers: {{maintenance: {{endpoint: /run/ccsd/m, socket: 11}}, staging: {{endpoint: /run/ccsd/m, socket: 12}}{scratch}}}}}\njobs:\n  - name: seed\n    image: db@{digest}\n    after: db\nservices:\n  - name: db\n    image: db@{digest}\n    health: {{kind: pg, port: 6570, user: postgres, database: app, broker: {{endpoint: /run/ccsd/h, socket: 10}}}}\n"
        ))
        .unwrap()
    }

    /// Each database goes to the one broker that serves it, and a database no broker serves is refused, so a tool
    /// never asks a broker for another database. No password is named anywhere.
    #[test]
    fn through_brokers_each_database_has_its_own_broker_and_no_other_is_reached() {
        let spec = brokered(true);
        let db = database(&spec).unwrap();
        let at = |database: &str| {
            let a = db.conn(database).unwrap();
            assert_eq!(a[4..], ["-U", "postgres", "-d", database, "-w"], "{a:?}");
            (a[1].clone(), a[3].clone())
        };
        assert_eq!(at("app"), ("/run/ccsd/h".into(), "10".into()));
        assert_eq!(at(MAINTENANCE), ("/run/ccsd/m".into(), "11".into()));
        assert_eq!(at(STAGING), ("/run/ccsd/m".into(), "12".into()));
        assert_eq!(at(BROKER_SCRATCH), ("/run/ccsd/v".into(), "13".into()));
        for other in ["postgres", "template0", "melt_verify_0123456789abcdef"] {
            let e = db.conn(other).unwrap_err();
            assert!(e.contains("no broker of the snapshot serves"), "{e}");
        }
        assert_eq!(db.scratch("any-label"), BROKER_SCRATCH);
        // The tool gets no network, no port and no password, and sees only the brokers' endpoint directories.
        let tool = db.tool(Path::new("/srv/snap/x"), "pg_dump", vec![]);
        // No password path is left to write a `.pgpass` or name a `PGPASSFILE`: the tool's environment is empty.
        assert!(tool.env.is_empty(), "{:?}", tool.env);
        assert_eq!(tool.network, Network::Private);
        assert!(tool.tcp_ports.is_empty());
        assert!(
            tool.env.iter().all(|(k, _)| k != "PGPASSFILE"),
            "{:?}",
            tool.env
        );
        let mounts: Vec<(String, String, bool)> = tool
            .mounts
            .iter()
            .map(|m| {
                (
                    m.source.display().to_string(),
                    m.target.clone(),
                    m.read_only,
                )
            })
            .collect();
        assert_eq!(
            mounts,
            [
                ("/srv/snap/x".into(), TARGET.into(), false),
                ("/run/ccsd/h".into(), "/run/ccsd/h".into(), true),
                ("/run/ccsd/m".into(), "/run/ccsd/m".into(), true),
                ("/run/ccsd/v".into(), "/run/ccsd/v".into(), true),
            ]
        );

        // Without a scratch broker, a backup's check is refused by name before anything is created.
        let spec = brokered(false);
        let db = database(&spec).unwrap();
        let e = db.conn(BROKER_SCRATCH).unwrap_err();
        assert!(e.contains("name brokers: scratch"), "{e}");
    }

    /// ccsd ADR 0013, step 13: with a dump broker the dump goes through it, never the health check's, and the tool
    /// is not given the health check's endpoint at all.
    #[test]
    fn with_a_dump_broker_the_dump_never_reaches_the_health_checks_broker() {
        let mut spec = brokered(true);
        spec.snapshot
            .as_mut()
            .unwrap()
            .brokers
            .as_mut()
            .unwrap()
            .dump = Some(BrokerEndpoint {
            endpoint: PathBuf::from("/run/ccsd/d"),
            socket: 9,
        });
        let db = database(&spec).unwrap();
        let a = db.conn("app").unwrap();
        assert_eq!(
            (a[1].as_str(), a[3].as_str()),
            ("/run/ccsd/d", "9"),
            "{a:?}"
        );
        let tool = db.tool(Path::new("/srv/snap/x"), "pg_dump", vec![]);
        let sources: Vec<String> = tool
            .mounts
            .iter()
            .map(|m| m.source.display().to_string())
            .collect();
        assert!(sources.contains(&"/run/ccsd/d".to_string()), "{sources:?}");
        assert!(!sources.contains(&"/run/ccsd/h".to_string()), "{sources:?}");
    }

    /// Feature `melt-snapshot-password-secret-refused-and-grant-run`, criterion 1: a legacy snapshot of a database
    /// whose `pg` health check names `password_secret` is refused by name, before any tool runs. `database` is the
    /// one way every take and restore reaches the connection, so this is the refusal both see, even for a spec
    /// built without the parse-time check.
    #[test]
    fn a_legacy_snapshot_of_a_password_secret_health_check_is_refused_by_name() {
        let digest = "sha256:0000000000000000000000000000000000000000000000000000000000000001";
        let text = format!(
            "release: r1\nruntime:\n  root: /srv/melt\n  cgroup: /sys/fs/cgroup/melt\njobs:\n  - name: seed\n    image: db@{digest}\n    after: db\nservices:\n  - name: db\n    image: db@{digest}\n    network: host\n    secrets: {{pgpass: /srv/pgpass}}\n    health: {{kind: pg, port: 6570, user: postgres, database: app, password_secret: pgpass}}\n"
        );
        let mut spec = Spec::parse(&text).unwrap();
        // The section is set after the parse, so the parse-time refusal in `check_snapshot` is not what stops it.
        spec.snapshot = brokered(false).snapshot;
        // With the section's brokers and without them: neither makes the password path acceptable.
        for brokers in [true, false] {
            if !brokers {
                spec.snapshot.as_mut().unwrap().brokers = None;
            }
            let e = database(&spec)
                .err()
                .expect("a password snapshot is refused");
            assert!(e.contains("snapshot: password_secret is refused"), "{e}");
            assert!(e.contains("service db's pg health check names it"), "{e}");
        }
    }

    #[test]
    fn sql_names_and_text_are_quoted() {
        assert_eq!(ident("a\"b"), "\"a\"\"b\"");
        assert_eq!(literal("it's"), "'it''s'");
    }
}
