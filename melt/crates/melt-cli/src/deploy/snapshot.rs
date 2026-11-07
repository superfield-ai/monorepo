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
//! The dump and restore connect with the role the database service's `pg` health check names. When that check
//! names `broker`, every tool reaches Postgres through the admin role's CCSD Postgres brokers, with no password
//! (feature `melt-snapshot-through-ccsd-broker`, ccsd ADR 0013). A broker serves one role on one database, so the
//! dump goes through the health check's broker, and `snapshot: brokers:` names one broker for each other database
//! the tools touch: `template1`, `melt_restore` and, for a backup's check, `melt_verify`. A tool is given only those
//! endpoint directories, no network, and no password file. Otherwise the password is read from the service's
//! mounted secret and handed to the tool through a `PGPASSFILE` that is removed afterwards.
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
    hex, log_run_with, numeric_user, observe, open_runtime, run_to_end, BrokerEndpoint, Report,
    SnapshotSpec, Spec, Workload,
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
    let Some(b) = spec
        .snapshot
        .as_ref()
        .and_then(|s| s.native.as_ref())
        .map(|n| &n.brokers)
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
    for (k, s) in b.sockets() {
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

/// How a tool reaches Postgres.
enum Access {
    /// With the role's password, through a `PGPASSFILE`.
    Password {
        /// Where a tool reaches the database: 127.0.0.1 on the legacy host network, the service's name natively.
        host: String,
        port: u16,
        /// The host file that holds the role's password.
        password_path: PathBuf,
    },
    /// Through the admin role's CCSD brokers, one per database, with no password.
    Broker {
        /// The `pg` health check's broker, on the snapshot's own database.
        main: BrokerEndpoint,
        /// On `template1`.
        maintenance: BrokerEndpoint,
        /// On `melt_restore`.
        staging: BrokerEndpoint,
        /// On `melt_verify`, when the spec names one.
        scratch: Option<BrokerEndpoint>,
    },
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
        return Ok(Db {
            snap,
            w,
            user: n.user.clone(),
            database: n.database.clone(),
            access: Access::Broker {
                main: at(n.brokers.main),
                maintenance: at(n.brokers.maintenance),
                staging: at(n.brokers.staging),
                scratch: n.brokers.scratch.map(at),
            },
            native: true,
        });
    }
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
            access: Access::Broker {
                main: BrokerEndpoint {
                    endpoint: endpoint.clone(),
                    socket: *socket,
                },
                maintenance: b.maintenance.clone(),
                staging: b.staging.clone(),
                scratch: b.scratch.clone(),
            },
            native: false,
        }),
        (
            Some(Probe::Postgres {
                port,
                user,
                database,
                password_file,
                ..
            }),
            None,
        ) => Ok(Db {
            snap,
            w,
            user: user.clone(),
            database: database.clone(),
            access: Access::Password {
                host: "127.0.0.1".into(),
                port: *port,
                password_path: w.secrets_dir(&spec.root).join(password_file),
            },
            native: false,
        }),
        (Some(Probe::PostgresBroker { .. }), None) => Err(format!(
            "snapshot: service {}'s pg health check goes through a CCSD broker, and the snapshot names no brokers",
            snap.service
        )),
        (Some(Probe::Postgres { .. }), Some(_)) => Err(format!(
            "snapshot: brokers needs service {}'s pg health check to name broker",
            snap.service
        )),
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

    fn password(&self, path: &Path) -> Result<String, String> {
        fs::read_to_string(path)
            .map(|p| p.trim_end().to_string())
            .map_err(|e| {
                format!(
                    "snapshot: cannot read the password of {} from {}: {e}",
                    self.w.name,
                    path.display()
                )
            })
    }

    /// The connection arguments every tool takes. Through brokers, `database` picks the one broker that serves it,
    /// and a database no broker serves is refused: a tool never asks a broker for another database.
    fn conn(&self, database: &str) -> Result<Vec<String>, String> {
        let (host, port) = match &self.access {
            Access::Password { host, port, .. } => (host.clone(), *port),
            Access::Broker {
                main,
                maintenance,
                staging,
                scratch,
            } => {
                let b = if database == self.database {
                    Some(main)
                } else if database == MAINTENANCE {
                    Some(maintenance)
                } else if database == STAGING {
                    Some(staging)
                } else if database == BROKER_SCRATCH {
                    scratch.as_ref()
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
                (b.endpoint.display().to_string(), b.socket)
            }
        };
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

    /// The scratch database a backup's check of the snapshot labeled `label` restores into.
    fn scratch(&self, label: &str) -> String {
        match &self.access {
            Access::Broker { .. } => BROKER_SCRATCH.to_string(),
            Access::Password { .. } => scratch_name(&self.database, label),
        }
    }

    /// Write the `.pgpass` a password tool reads into `dir`. Through brokers there is no password, so none.
    fn write_pgpass(&self, dir: &Path) -> Result<(), String> {
        match &self.access {
            Access::Password {
                host,
                port,
                password_path,
            } => self.write_private(
                &dir.join(".pgpass"),
                &self.pgpass(host, *port, &self.password(password_path)?),
            ),
            Access::Broker { .. } => Ok(()),
        }
    }

    /// The broker endpoint directories a tool is given, each once.
    fn broker_dirs(&self) -> Vec<PathBuf> {
        let Access::Broker {
            main,
            maintenance,
            staging,
            scratch,
        } = &self.access
        else {
            return Vec::new();
        };
        let mut dirs: Vec<PathBuf> = [
            Some(main),
            Some(maintenance),
            Some(staging),
            scratch.as_ref(),
        ]
        .into_iter()
        .flatten()
        .map(|b| b.endpoint.clone())
        .collect();
        dirs.sort();
        dirs.dedup();
        dirs
    }

    /// A one-shot container that runs `program` from `pg_bin` in the database's image, as the database's user, on
    /// the host network, with the snapshot directory mounted read-write and nothing else.
    /// Where a tool sees the directory of the snapshot labeled `label`.
    fn target(&self, label: &str) -> String {
        if self.native {
            format!("{TARGET}/{label}")
        } else {
            TARGET.to_string()
        }
    }

    fn pgpassfile(&self, target: &str) -> Vec<(String, String)> {
        match self.access {
            Access::Password { .. } => vec![("PGPASSFILE".into(), format!("{target}/.pgpass"))],
            Access::Broker { .. } => Vec::new(),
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
        s.env = self.pgpassfile(TARGET);
        s.read_only_root = true;
        s.user = self.w.user.clone();
        s.mounts = vec![Mount {
            source: dir.to_path_buf(),
            target: TARGET.into(),
            read_only: false,
        }];
        match &self.access {
            Access::Password { port, .. } => {
                s.network = Network::Host;
                // The unprivileged tier confines the tool to the ports it names.
                s.tcp_ports = vec![*port];
            }
            Access::Broker { .. } => {
                // The brokers' sockets are the tool's only way to Postgres: no network and no port. Each endpoint
                // directory is mounted read-only at its own path, as a workload's is, because the unprivileged
                // tier does not translate a socket path. Connecting to a socket on a read-only mount works.
                s.network = Network::Private;
                s.tcp_ports = Vec::new();
                for d in self.broker_dirs() {
                    s.mounts.push(Mount {
                        source: d.clone(),
                        target: d.display().to_string(),
                        read_only: true,
                    });
                }
            }
        }
        s.weak_isolation_ok = true;
        s
    }

    /// Run one tool to exit 0. `dir` is the label's directory on the host, `target` where the tool sees it.
    fn run(
        &self,
        tools: &Tools,
        dir: &Path,
        target: &str,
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
                n.run(command, self.pgpassfile(target), what)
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
            .and_then(|a| self.run(tools, dir, target, "psql", a, "verify: create scratch"))
            .and_then(|()| {
                let mut args = self.conn(scratch)?;
                args.extend([
                    "--exit-on-error".into(),
                    "--single-transaction".into(),
                    format!("{target}/dump"),
                ]);
                self.run(tools, dir, target, "pg_restore", args, "verify: pg_restore")
            });
        let dropped = psql("verify_drop.sql")
            .and_then(|a| self.run(tools, dir, target, "psql", a, "verify: drop scratch"));
        for f in ["verify.sql", "verify_drop.sql"] {
            let _ = fs::remove_file(dir.join(f));
        }
        restored.map_err(|e| format!("the dump does not restore into a scratch database: {e}"))?;
        dropped.map_err(|e| format!("the scratch database {scratch} was not dropped: {e}"))
    }

    /// The `.pgpass` line for this database: any database name, so a restore can reach the maintenance database.
    fn pgpass(&self, host: &str, port: u16, password: &str) -> String {
        let esc = |s: &str| s.replace('\\', "\\\\").replace(':', "\\:");
        format!(
            "{}:{}:*:{}:{}\n",
            esc(host),
            port,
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

/// The scratch database a backup's check restores into: one name per database and label, so two checks on one
/// cluster never share one.
pub(crate) fn scratch_name(database: &str, label: &str) -> String {
    let key = format!("{database}/{label}");
    format!(
        "melt_verify_{}",
        &hex(&Sha256::digest(key.as_bytes()))[..16]
    )
}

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
        db.write_pgpass(&dir)?;
        let target = db.target(&label);
        let mut args = db.conn(&db.database)?;
        args.extend(["-Fc".into(), "-f".into(), format!("{target}/dump")]);
        db.run(tools, &dir, &target, "pg_dump", args, "pg_dump")?;
        let toc = vec![
            "--list".into(),
            "-f".into(),
            format!("{target}/toc.txt"),
            format!("{target}/dump"),
        ];
        db.run(tools, &dir, &target, "pg_restore", toc, "pg_restore --list")?;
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
        let restored_into = match kind {
            Kind::Backup { verify: true } => {
                let scratch = db.scratch(&label);
                db.verify_restore(tools, &dir, &target, &scratch)?;
                Some(scratch)
            }
            _ => None,
        };
        let (bytes, sha) = sha256_file(&dump)?;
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
            "dump_bytes": bytes,
            "dump_sha256": sha,
        });
        match kind {
            Kind::BeforeJob(job) => record["before_job"] = json!(job),
            Kind::Backup { .. } => record["restored_into"] = json!(restored_into),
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
    let _ = fs::remove_file(dir.join(".pgpass"));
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

/// `melt deploy restore <spec> <label>`. Every refusal before the database is touched is an `Err` (exit 2). A
/// restore that fails once it has started returns exit code 1, and the database is the one it found.
pub(super) fn restore(spec: &Spec, label: &str) -> Result<Report, String> {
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
        Some(rt.tier()),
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
        None,
    ))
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
    if [MAINTENANCE, "template0", STAGING, BROKER_SCRATCH].contains(&db.database.as_str()) {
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
    Ok((db, dir))
}

/// Restore the checked snapshot. A legacy restore appends its outcome to `deployments.jsonl` (`tier` is set). The
/// native provider keeps no such log, so its report is the record.
fn run_restore(
    spec: &Spec,
    db: &Db,
    dir: &Path,
    label: &str,
    tools: &Tools,
    tier: Option<melt_runtime::Tier>,
) -> Report {
    let target = db.target(label);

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
    let result = (|| {
        db.write_pgpass(dir)?;
        db.write_private(&dir.join("prepare.sql"), &prepare)?;
        db.write_private(&dir.join("swap.sql"), &swap)?;
        db.run(
            tools,
            dir,
            &target,
            "psql",
            psql("prepare.sql")?,
            "restore: prepare",
        )?;
        let mut args = db.conn(STAGING)?;
        args.extend([
            "--exit-on-error".into(),
            "--single-transaction".into(),
            format!("{target}/dump"),
        ]);
        db.run(
            tools,
            dir,
            &target,
            "pg_restore",
            args,
            "restore: pg_restore",
        )?;
        db.run(
            tools,
            dir,
            &target,
            "psql",
            psql("swap.sql")?,
            "restore: swap",
        )
    })();
    for f in [".pgpass", "prepare.sql", "swap.sql"] {
        let _ = fs::remove_file(dir.join(f));
    }
    let services = [db.w.name.clone()];
    match result {
        Ok(()) => {
            if let Some(tier) = tier {
                log_run_with(spec, tier, "restored", &services, None, Some(label));
            }
            lines.push(format!(
                "database {} is back at snapshot {label}. A rollback of images and configuration is separate: run melt deploy with the release that matches it",
                db.database
            ));
            Report { code: 0, lines }
        }
        Err(e) => {
            if let Some(tier) = tier {
                log_run_with(
                    spec,
                    tier,
                    "restore-failed",
                    &services,
                    Some(&e),
                    Some(label),
                );
            }
            lines.push(format!("error: {e}"));
            lines.push(format!(
                "database {} was not replaced: the restore builds a new database and swaps it in only at the end",
                db.database
            ));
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
        assert!(db.pgpassfile(TARGET).is_empty());
        let dir = std::env::temp_dir().join(format!("melt-snap-brokered-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        db.write_pgpass(&dir).unwrap();
        assert!(!dir.join(".pgpass").exists());
        let _ = fs::remove_dir_all(&dir);

        // The tool gets no network, no port and no password, and sees only the brokers' endpoint directories.
        let tool = db.tool(Path::new("/srv/snap/x"), "pg_dump", vec![]);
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

    #[test]
    fn sql_names_and_text_are_quoted() {
        assert_eq!(ident("a\"b"), "\"a\"\"b\"");
        assert_eq!(literal("it's"), "'it''s'");
    }
}
