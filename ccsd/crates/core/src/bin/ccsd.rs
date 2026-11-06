//! `ccsd`: runs the core's local Unix socket daemon.
//!
//! ```text
//! ccsd --socket PATH --allow-uid UID [--allow-uid UID ...] [--frame-deadline-ms MS]
//!      [--store DIR (--store-id HEX32 | --create-store) [--kek-dir DIR]
//!       [--admin UID ...] [--responder UID ...] [--pg-broker UID=PROVIDER ...]]
//! ```
//!
//! At least one `--allow-uid` is required; there is no default peer. The
//! daemon removes its socket file on SIGINT or SIGTERM.
//!
//! Without `--store` the daemon serves only `Ping` and the key messages, and
//! answers every control message `Unavailable`. With `--store` it attaches a
//! [`Runtime`] built from these flags and nothing else
//! (`ccsd/docs/architecture.md`, "The daemon's runtime configuration"):
//!
//! * `--store DIR` is the core-owned store directory: journal, denial latch
//!   and vault. It must be owned by this process's UID with no group or other
//!   access (ADR 0005, "core-only permissions").
//! * `--store-id HEX32` opens an existing store and must name it. A store
//!   that does not exist, or has another ID, refuses to start.
//! * `--create-store` creates a new store, with a store ID from the OS CSPRNG
//!   (ADR 0005, step 1), and prints the ID. It refuses when a store exists.
//!   Opening and creating are never implied, so a wrong path never becomes a
//!   fresh store with no denials (ADR 0010).
//! * `--kek-dir DIR` holds the software-sealed development KEK (ADR 0005).
//!   The default is `DIR/kek`. `VaultInit` creates the KEK there.
//! * `--admin UID` may apply policy, initialize the vault and store secrets.
//! * `--responder UID` may deny and confirm reconciliation (ADR 0010).
//! * `--pg-broker UID=PROVIDER` trusts that kernel UID as the Postgres
//!   static-key broker of that one provider identity (ADR 0013).
//!
//! No flag has a default that grants anything. A new store has no policy, no
//! vault and no secret, and every grant needs a policy an `--admin` applied.
//! There is no HTTP provider, adapter or monitor configuration here, so those
//! paths authorize nothing. A role UID must also be an `--allow-uid`. Every
//! refusal to start names the flag it is about and exits with status 2.
//!
//! On SIGINT or SIGTERM the daemon stops accepting, ends its connections and
//! writes the store's clean-shutdown marker. A store left unclean starts in
//! `ReconcileRequired` next time, and a responder must confirm it.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use ccsd_core::daemon::{Config, Daemon, DEFAULT_FRAME_DEADLINE};
use ccsd_core::runtime::{
    Config as RuntimeConfig, Refusal, Runtime, State, STATIC_RELEASE_PROVIDER,
};
use tokio::signal::unix::{signal, SignalKind};

const USAGE: &str = "usage: ccsd --socket PATH --allow-uid UID [--allow-uid UID ...] \
[--frame-deadline-ms MS] [--store DIR (--store-id HEX32 | --create-store) [--kek-dir DIR] \
[--admin UID ...] [--responder UID ...] [--pg-broker UID=PROVIDER ...]]";

/// Longest provider identity accepted on the command line.
const MAX_PROVIDER_LEN: usize = 128;

/// How the store is reached: an existing one by its ID, or a new one.
#[derive(Debug, PartialEq, Eq)]
enum StoreMode {
    Open([u8; 16]),
    Create,
}

/// The runtime half of the configuration, present only with `--store`.
#[derive(Debug, PartialEq, Eq)]
struct StoreArgs {
    dir: PathBuf,
    mode: StoreMode,
    kek_dir: Option<PathBuf>,
    admins: BTreeSet<u32>,
    responders: BTreeSet<u32>,
    /// Broker UID to the one Postgres provider identity it serves.
    pg_brokers: BTreeMap<u32, String>,
}

struct Args {
    daemon: Config,
    store: Option<StoreArgs>,
}

fn uid(flag: &str, v: &str) -> Result<u32, String> {
    v.parse().map_err(|_| format!("{flag}: invalid UID {v:?}"))
}

fn hex16(flag: &str, v: &str) -> Result<[u8; 16], String> {
    let bad = || format!("{flag} must be 32 hex digits");
    if v.len() != 32 || !v.is_ascii() {
        return Err(bad());
    }
    let mut out = [0u8; 16];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&v[2 * i..2 * i + 2], 16).map_err(|_| bad())?;
    }
    Ok(out)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn valid_provider(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= MAX_PROVIDER_LEN
        && p.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn parse_args(mut args: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut socket_path = None;
    let mut allowed_uids = BTreeSet::new();
    let mut frame_deadline = DEFAULT_FRAME_DEADLINE;
    let mut store_dir: Option<PathBuf> = None;
    let mut store_id = None;
    let mut create_store = false;
    let mut kek_dir = None;
    let mut admins = BTreeSet::new();
    let mut responders = BTreeSet::new();
    let mut pg_brokers = BTreeMap::new();
    // Flags that only mean something with a store, to name them if it is missing.
    let mut store_flags: Vec<&'static str> = Vec::new();
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--socket" => socket_path = Some(PathBuf::from(value()?)),
            "--allow-uid" => {
                allowed_uids.insert(uid("--allow-uid", &value()?)?);
            }
            "--frame-deadline-ms" => {
                let v = value()?;
                let ms: u64 = v.parse().map_err(|_| format!("invalid deadline {v:?}"))?;
                if ms == 0 {
                    return Err("--frame-deadline-ms must be positive".into());
                }
                frame_deadline = Duration::from_millis(ms);
            }
            "--store" => {
                if store_dir.is_some() {
                    return Err("--store is given twice".into());
                }
                let v = value()?;
                if v.is_empty() {
                    return Err("--store needs a directory".into());
                }
                store_dir = Some(PathBuf::from(v));
            }
            "--store-id" => {
                if store_id.is_some() {
                    return Err("--store-id is given twice".into());
                }
                store_id = Some(hex16("--store-id", &value()?)?);
                store_flags.push("--store-id");
            }
            "--create-store" => {
                create_store = true;
                store_flags.push("--create-store");
            }
            "--kek-dir" => {
                if kek_dir.is_some() {
                    return Err("--kek-dir is given twice".into());
                }
                let v = value()?;
                if v.is_empty() {
                    return Err("--kek-dir needs a directory".into());
                }
                kek_dir = Some(PathBuf::from(v));
                store_flags.push("--kek-dir");
            }
            "--admin" => {
                admins.insert(uid("--admin", &value()?)?);
                store_flags.push("--admin");
            }
            "--responder" => {
                responders.insert(uid("--responder", &value()?)?);
                store_flags.push("--responder");
            }
            "--pg-broker" => {
                let v = value()?;
                let (u, provider) = v
                    .split_once('=')
                    .ok_or_else(|| format!("--pg-broker must be UID=PROVIDER, got {v:?}"))?;
                let u = uid("--pg-broker", u)?;
                if u == 0 {
                    return Err("--pg-broker: a broker UID is never root (0)".into());
                }
                if !valid_provider(provider) {
                    return Err(format!(
                        "--pg-broker: invalid provider identity {provider:?} \
                         (1 to {MAX_PROVIDER_LEN} of A-Z a-z 0-9 - _ .)"
                    ));
                }
                if provider == STATIC_RELEASE_PROVIDER {
                    return Err(format!(
                        "--pg-broker: {STATIC_RELEASE_PROVIDER:?} is reserved for released \
                         static secrets"
                    ));
                }
                if pg_brokers.insert(u, provider.to_string()).is_some() {
                    return Err(format!(
                        "--pg-broker: UID {u} is given twice; a broker UID serves one provider"
                    ));
                }
                store_flags.push("--pg-broker");
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    let socket_path = socket_path.ok_or("--socket is required")?;
    if allowed_uids.is_empty() {
        return Err("at least one --allow-uid is required".into());
    }
    let store = match store_dir {
        None => {
            if let Some(flag) = store_flags.first() {
                return Err(format!("{flag} needs --store"));
            }
            None
        }
        Some(dir) => {
            let mode = match (store_id, create_store) {
                (Some(id), false) => StoreMode::Open(id),
                (None, true) => StoreMode::Create,
                (Some(_), true) => {
                    return Err("--store-id and --create-store are exclusive: \
                                a new store's ID comes from the CSPRNG"
                        .into())
                }
                (None, false) => {
                    return Err(
                        "--store needs --store-id to open a store, or --create-store".into(),
                    )
                }
            };
            for (flag, uids) in [("--admin", &admins), ("--responder", &responders)] {
                if let Some(u) = uids.iter().find(|u| !allowed_uids.contains(u)) {
                    return Err(format!("{flag} UID {u} is not an --allow-uid"));
                }
            }
            if let Some(u) = pg_brokers.keys().find(|u| !allowed_uids.contains(u)) {
                return Err(format!("--pg-broker UID {u} is not an --allow-uid"));
            }
            Some(StoreArgs {
                dir,
                mode,
                kek_dir,
                admins,
                responders,
                pg_brokers,
            })
        }
    };
    Ok(Args {
        daemon: Config {
            socket_path,
            allowed_uids,
            frame_deadline,
        },
        store,
    })
}

/// Refuses a store directory this process does not own alone.
fn check_store_dir(dir: &Path, create: bool) -> Result<(), String> {
    match std::fs::symlink_metadata(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && create => {
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(dir)
                .map_err(|e| format!("--store: cannot create {}: {e}", dir.display()))?;
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(format!(
            "--store: {} does not exist (use --create-store for a new store)",
            dir.display()
        )),
        Err(e) => Err(format!("--store: cannot read {}: {e}", dir.display())),
        Ok(m) => {
            if !m.is_dir() {
                return Err(format!("--store: {} is not a directory", dir.display()));
            }
            // SAFETY: geteuid has no preconditions.
            let me = unsafe { libc::geteuid() };
            if m.uid() != me {
                return Err(format!(
                    "--store: {} is owned by UID {}, not this process's UID {me}",
                    dir.display(),
                    m.uid()
                ));
            }
            if m.mode() & 0o077 != 0 {
                return Err(format!(
                    "--store: {} has mode {:o}; it must have no group or other access (0700)",
                    dir.display(),
                    m.mode() & 0o7777
                ));
            }
            Ok(())
        }
    }
}

fn refusal_name(r: &Refusal) -> String {
    match r {
        Refusal::WrongStore => "--store-id does not name the store in --store".into(),
        Refusal::Unavailable => {
            "its journal, latch, vault or KEK could not be read or created".into()
        }
        other => format!("{other:?}"),
    }
}

/// Builds the runtime the flags describe, or the reason it cannot start.
fn open_runtime(s: StoreArgs) -> Result<Runtime, String> {
    let create = s.mode == StoreMode::Create;
    check_store_dir(&s.dir, create)?;
    let store_id = match s.mode {
        StoreMode::Open(id) => id,
        StoreMode::Create => {
            let mut id = [0u8; 16];
            getrandom::fill(&mut id).map_err(|e| format!("no CSPRNG for a store ID: {e}"))?;
            id
        }
    };
    let mut cfg = RuntimeConfig::new(&s.dir, store_id);
    if let Some(k) = s.kek_dir {
        cfg.kek_dir = k;
    }
    cfg.admins = s.admins;
    cfg.responders = s.responders;
    cfg.pg_providers = s.pg_brokers.values().cloned().collect();
    cfg.brokers = s.pg_brokers;
    let journal = s.dir.join("journal.log");
    if create {
        if journal.exists() {
            return Err(format!(
                "--create-store: {} already holds a store; open it with --store-id",
                s.dir.display()
            ));
        }
        let rt = Runtime::bootstrap(cfg).map_err(|r| {
            format!(
                "--create-store: cannot create a store in {}: {}",
                s.dir.display(),
                refusal_name(&r)
            )
        })?;
        eprintln!(
            "ccsd: created store {} with store id {}",
            s.dir.display(),
            hex(&store_id)
        );
        return Ok(rt);
    }
    if !journal.exists() {
        return Err(format!(
            "--store: {} holds no store (use --create-store for a new store)",
            s.dir.display()
        ));
    }
    let responders = !cfg.responders.is_empty();
    let (rt, report) = Runtime::open(cfg).map_err(|r| {
        format!(
            "--store: cannot open {}: {}",
            s.dir.display(),
            refusal_name(&r)
        )
    })?;
    if report.state != State::Normal {
        if !responders {
            return Err(format!(
                "--responder: the store in {} needs reconciliation and no responder is \
                 configured to confirm it",
                s.dir.display()
            ));
        }
        eprintln!(
            "ccsd: store {} is {:?} (unclean shutdown: {}, latch newer: {}, latch unreadable: {}); \
             a responder must send ConfirmReconcile",
            s.dir.display(),
            report.state,
            report.unclean_shutdown,
            report.latch_newer_than_journal,
            report.latch_unreadable
        );
    }
    eprintln!(
        "ccsd: opened store {} with store id {}",
        s.dir.display(),
        hex(&store_id)
    );
    Ok(rt)
}

/// Serves until a signal or an accept error. Returns whether it ended on a signal.
async fn serve(daemon: Daemon) -> bool {
    let (mut sigint, mut sigterm) = match (
        signal(SignalKind::interrupt()),
        signal(SignalKind::terminate()),
    ) {
        (Ok(i), Ok(t)) => (i, t),
        (Err(e), _) | (_, Err(e)) => {
            eprintln!("ccsd: cannot install signal handlers: {e}");
            return false;
        }
    };
    tokio::select! {
        result = daemon.run() => {
            if let Err(e) = result {
                eprintln!("ccsd: accept failed: {e}");
            }
            false
        }
        _ = sigint.recv() => true,
        _ = sigterm.recv() => true,
    }
}

fn main() -> ExitCode {
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(e) => {
            eprintln!("ccsd: {e}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let runtime = match args.store.map(open_runtime).transpose() {
        Ok(rt) => rt.map(Arc::new),
        Err(e) => {
            eprintln!("ccsd: {e}");
            return ExitCode::from(2);
        }
    };
    let tokio_rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(t) => t,
        Err(e) => {
            eprintln!("ccsd: cannot start the async runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    let socket_path = args.daemon.socket_path.clone();
    let daemon = {
        let _g = tokio_rt.enter();
        match Daemon::bind(args.daemon) {
            Ok(daemon) => daemon,
            Err(e) => {
                eprintln!("ccsd: cannot bind {}: {e}", socket_path.display());
                return ExitCode::FAILURE;
            }
        }
    };
    let daemon = match &runtime {
        Some(rt) => daemon.with_runtime(Arc::clone(rt)),
        None => daemon,
    };
    eprintln!(
        "ccsd: listening on {}{}",
        socket_path.display(),
        if runtime.is_some() {
            " with a runtime"
        } else {
            " without a runtime"
        }
    );
    let signalled = tokio_rt.block_on(serve(daemon));
    let _ = std::fs::remove_file(&socket_path);
    // End every connection task, so this is the runtime's last reference.
    tokio_rt.shutdown_timeout(Duration::from_secs(5));
    let mut code = if signalled {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    };
    if let Some(rt) = runtime {
        match Arc::try_unwrap(rt) {
            Ok(rt) => match rt.shutdown_clean() {
                Ok(()) => eprintln!("ccsd: store closed cleanly"),
                Err(refused) => eprintln!("ccsd: store left for reconciliation: {:?}", refused.why),
            },
            Err(_) => {
                eprintln!("ccsd: a connection still held the store; it is left unclean");
                code = ExitCode::FAILURE;
            }
        }
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(a: &[&str]) -> Result<Args, String> {
        parse_args(a.iter().map(|s| s.to_string()))
    }

    const BASE: [&str; 4] = ["--socket", "s", "--allow-uid", "1000"];
    const ID: &str = "000102030405060708090a0b0c0d0e0f";

    fn with(extra: &[&str]) -> Result<Args, String> {
        let mut v: Vec<&str> = BASE.to_vec();
        v.extend_from_slice(extra);
        parse(&v)
    }

    fn err(extra: &[&str]) -> String {
        match with(extra) {
            Err(e) => e,
            Ok(_) => panic!("{extra:?} was accepted"),
        }
    }

    #[test]
    fn no_store_attaches_no_runtime() {
        assert!(with(&[]).unwrap().store.is_none());
    }

    #[test]
    fn a_store_grants_nothing_by_default() {
        let s = with(&["--store", "d", "--store-id", ID])
            .unwrap()
            .store
            .unwrap();
        assert_eq!(s.mode, StoreMode::Open(hex16("x", ID).unwrap()));
        assert!(s.admins.is_empty() && s.responders.is_empty() && s.pg_brokers.is_empty());
        assert_eq!(s.kek_dir, None);
    }

    #[test]
    fn every_missing_or_invalid_flag_is_refused_by_name() {
        assert!(err(&["--store", "d"]).contains("--store-id"));
        assert!(err(&["--store-id", ID]).contains("--store-id needs --store"));
        assert!(err(&["--pg-broker", "1000=pg"]).contains("--pg-broker needs --store"));
        assert!(err(&["--store", "d", "--store-id", "zz"]).contains("--store-id must be"));
        assert!(err(&["--store", "d", "--store-id", ID, "--create-store"]).contains("exclusive"));
        assert!(
            err(&["--store", "d", "--create-store", "--pg-broker", "1000"])
                .contains("UID=PROVIDER")
        );
        assert!(err(&["--store", "d", "--create-store", "--pg-broker", "0=pg"]).contains("root"));
        assert!(
            err(&["--store", "d", "--create-store", "--pg-broker", "1000=a b"])
                .contains("invalid provider")
        );
        assert!(err(&[
            "--store",
            "d",
            "--create-store",
            "--pg-broker",
            &format!("1000={STATIC_RELEASE_PROVIDER}")
        ])
        .contains("reserved"));
        assert!(err(&[
            "--store",
            "d",
            "--create-store",
            "--pg-broker",
            "1000=a",
            "--pg-broker",
            "1000=b"
        ])
        .contains("given twice"));
        assert!(
            err(&["--store", "d", "--create-store", "--pg-broker", "4242=pg"])
                .contains("--pg-broker UID 4242 is not an --allow-uid")
        );
        assert!(err(&["--store", "d", "--create-store", "--admin", "7"])
            .contains("--admin UID 7 is not an --allow-uid"));
        assert!(err(&["--store", "d", "--create-store", "--responder", "7"])
            .contains("--responder UID 7 is not an --allow-uid"));
        assert!(err(&["--store", "d", "--create-store", "--admin", "x"]).contains("--admin"));
    }

    #[test]
    fn a_pg_broker_names_its_provider_as_a_postgres_provider() {
        let s = with(&[
            "--store",
            "d",
            "--create-store",
            "--pg-broker",
            "1000=pg-app",
        ])
        .unwrap()
        .store
        .unwrap();
        assert_eq!(s.mode, StoreMode::Create);
        assert_eq!(s.pg_brokers, BTreeMap::from([(1000, "pg-app".to_string())]));
    }
}
