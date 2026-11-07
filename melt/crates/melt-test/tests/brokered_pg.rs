//! `melt_test::ccsd::BrokeredPg`, the brokered test Postgres a consumer app dev-depends on (feature `ccsd-broker`).
//!
//! Each test starts its own: a Postgres from `melt_runtime::testpg` (the helper starts it), a SCRAM role and its
//! database, a real CCSD core with the role's password in its vault, and the real CCSD Postgres broker. The client is `melt_pg::ConnectOptions::from_config` in its default
//! `ccsd-broker` mode, so the test is the path an app's own integration test takes.
//!
//! The two defeat runs turn off one property each and see access end: without session renewal the broker's access
//! ends at the 60-second session bound, and with the session bound to another UID this process's connection is
//! refused by core's peer UID check.

use std::time::Duration;

use melt_pg::{ConnectOptions, Connection, CredentialMode};
use melt_test::ccsd::{BrokeredPg, SESSION_SECS};

/// Past the session window, with margin for a loaded host.
const PAST_THE_BOUND: Duration = Duration::from_secs(SESSION_SECS + 15);

fn connect(db: &BrokeredPg) -> Result<Connection, melt_pg::PgError> {
    let mut opts = ConnectOptions::from_config(&db.config()).unwrap();
    opts.timeout = Some(Duration::from_secs(60));
    Connection::connect(&opts)
}

fn whoami(c: &mut Connection) -> Result<(String, String), melt_pg::PgError> {
    let r = c.query("select current_user, current_database()", &[])?;
    let row = &r.rows[0];
    Ok((row[0].clone().unwrap(), row[1].clone().unwrap()))
}

#[test]
fn a_brokered_connection_holds_past_the_session_window_and_no_password_reaches_the_workload() {
    let db = BrokeredPg::start("brokered_app", "brokered_appdb");
    let config = db.config();
    assert_eq!(
        CredentialMode::from_config(&config),
        Ok(CredentialMode::Broker)
    );

    // The settings, the options the client builds, this process's environment and every file the helper made hold
    // no password.
    for (key, value) in db.env() {
        assert!(!db.holds_password(value.as_bytes()), "password in {key}");
    }
    let opts = ConnectOptions::from_config(&config).unwrap();
    assert_eq!(opts.password.expose(), "", "the workload holds no password");
    assert!(!db.holds_password(format!("{opts:?}").as_bytes()));
    for (key, value) in std::env::vars_os() {
        assert!(
            !db.holds_password(value.as_encoded_bytes()),
            "password in the environment variable {key:?}"
        );
    }
    for dir in [db.store(), db.endpoint()] {
        assert_eq!(
            db.files_holding_password(dir),
            Vec::<std::path::PathBuf>::new(),
            "password in a file under {}",
            dir.display()
        );
    }

    let (allowed, _) = db.db_connects();
    let mut c = connect(&db).expect("connect through the broker");
    assert_eq!(
        whoami(&mut c).unwrap(),
        ("brokered_app".to_string(), "brokered_appdb".to_string())
    );
    c.batch_execute("create table t (n int); insert into t values (1)")
        .unwrap();

    // Hold the connection past the session window. The renewer keeps the session, so the broker's reauthorizations
    // keep passing and the open connection keeps working.
    std::thread::sleep(PAST_THE_BOUND);
    let r = c
        .query("select n from t", &[])
        .expect("the held connection");
    assert_eq!(r.rows[0][0].as_deref(), Some("1"));
    drop(c);

    // A new connection past the window is authorized too.
    let mut again = connect(&db).expect("a new connection after the window");
    assert_eq!(whoami(&mut again).unwrap().0, "brokered_app");
    drop(again);
    assert_eq!(
        db.db_connects().0,
        allowed + 2,
        "core authorized both connections and journaled them"
    );

    // Postgres takes no login of the role without the password the broker holds.
    let direct = ConnectOptions {
        host: db.upstream().ip().to_string(),
        port: db.upstream().port(),
        user: db.role().into(),
        password: melt_core::Redacted::new(String::new()),
        database: db.database().into(),
        timeout: Some(Duration::from_secs(30)),
        statement_timeout: None,
    };
    assert!(Connection::connect(&direct).is_err());
}

/// Defeat run: the same helper with the renewer off. Access ends at the session bound: the held connection is cut and
/// a new one is refused.
#[test]
fn defeat_run_without_session_renewal_access_ends_at_the_bound() {
    let db = BrokeredPg::builder("unrenewed_app", "unrenewed_appdb")
        .without_renewal()
        .start();
    let mut c = connect(&db).expect("connect inside the window");
    assert_eq!(whoami(&mut c).unwrap().0, "unrenewed_app");

    std::thread::sleep(PAST_THE_BOUND);
    assert!(
        whoami(&mut c).is_err(),
        "the held connection outlived the session"
    );
    let (_, refused) = db.db_connects();
    assert!(
        connect(&db).is_err(),
        "a new connection was authorized after the session ended"
    );
    assert!(db.db_connects().1 > refused, "core journaled the refusal");
}

/// Defeat run: the session, the policy and the password belong to another UID. This process's connection is refused
/// by core, and the refusal is journaled.
#[test]
fn defeat_run_a_connection_from_another_uid_is_refused() {
    let other = melt_test::ccsd::me().wrapping_add(1);
    let db = BrokeredPg::builder("other_app", "other_appdb")
        .workload_uid(other)
        .start();
    let e = connect(&db)
        .err()
        .expect("another UID's broker refuses this one");
    assert!(e.to_string().contains("not authorized"), "{e}");
    assert_eq!(db.db_connects(), (0, 1));
}

/// Clients that connect, ask and disconnect in a loop beside the held connection.
const OTHER_CLIENTS: usize = 4;

/// A connection held 150 seconds, past two renewals, polled every 5 seconds while other clients connect through the
/// same broker. Each new connection is a journaled authorization in core, so on a slow disk they queued ahead of the
/// held connection's reauthorization, which core then refused as stale and the broker cut the connection
/// (feature `ccsd-broker-long-held-connection-drops`). Its defeat run is ccsd-core's
/// `defeat_run_without_keep_alive_priority_a_held_connection_drops_under_load`.
#[test]
fn a_connection_held_150_s_while_other_clients_connect_keeps_working() {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;
    let db = Arc::new(BrokeredPg::start("held_app", "held_appdb"));
    let mut c = connect(&db).expect("connect through the broker");
    let stop = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicU64::new(0));
    let others: Vec<_> = (0..OTHER_CLIENTS)
        .map(|_| {
            let (db, stop, done) = (Arc::clone(&db), Arc::clone(&stop), Arc::clone(&done));
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    if let Ok(mut o) = connect(&db) {
                        if whoami(&mut o).is_ok() {
                            done.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                }
            })
        })
        .collect();
    let begun = std::time::Instant::now();
    let mut failed = None;
    while begun.elapsed() < Duration::from_secs(150) {
        std::thread::sleep(Duration::from_secs(5));
        if let Err(e) = whoami(&mut c) {
            failed = Some((begun.elapsed(), e.to_string()));
            break;
        }
    }
    stop.store(true, Ordering::SeqCst);
    for o in others {
        o.join().unwrap();
    }
    assert_eq!(failed, None, "the held connection dropped");
    assert!(done.load(Ordering::SeqCst) > 0, "no other client connected");
}

/// Clients that connect, ask and disconnect in a loop beside the held connection under host disk load.
const DISK_LOAD_CLIENTS: usize = 8;
/// One direct-IO write of the disk loader, and the file it cycles over.
const DISK_LOAD_BLOCK: usize = 1 << 20;
const DISK_LOAD_FILE: u64 = 256 << 20;

/// A writer that keeps the disk under core's journal busy with direct IO (`O_DIRECT | O_DSYNC`, so no write sits in
/// the page cache) until it drops, then removes its file. It is the host load of a workspace test run: other suites'
/// Postgres instances writing to the same disk.
struct DiskLoad {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    writer: Option<std::thread::JoinHandle<u64>>,
    path: std::path::PathBuf,
}

impl DiskLoad {
    fn start(dir: &std::path::Path) -> DiskLoad {
        use std::os::unix::fs::{FileExt, OpenOptionsExt};
        use std::sync::atomic::{AtomicBool, Ordering};
        let path = dir.join("disk-load");
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_DIRECT | libc::O_DSYNC)
            .open(&path)
            .expect("open the direct-IO load file");
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let writer = {
            let stop = std::sync::Arc::clone(&stop);
            std::thread::spawn(move || {
                // Direct IO needs a buffer aligned to the logical block size. 4096 covers every disk here.
                let layout = std::alloc::Layout::from_size_align(DISK_LOAD_BLOCK, 4096).unwrap();
                // SAFETY: the layout has a non-zero size. The buffer is zeroed, freed below, and never aliased.
                let buf = unsafe { std::alloc::alloc_zeroed(layout) };
                assert!(!buf.is_null());
                // SAFETY: `buf` is a live allocation of `DISK_LOAD_BLOCK` bytes.
                let block = unsafe { std::slice::from_raw_parts(buf, DISK_LOAD_BLOCK) };
                let (mut off, mut written) = (0u64, 0u64);
                while !stop.load(Ordering::SeqCst) {
                    if file.write_all_at(block, off).is_ok() {
                        written += 1;
                    }
                    off = (off + DISK_LOAD_BLOCK as u64) % DISK_LOAD_FILE;
                }
                // SAFETY: allocated above with the same layout, and `block` is not used past here.
                unsafe { std::alloc::dealloc(buf, layout) };
                written
            })
        };
        DiskLoad {
            stop,
            writer: Some(writer),
            path,
        }
    }

    /// Stops the writer and returns how many blocks it wrote.
    fn finish(mut self) -> u64 {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        self.writer.take().unwrap().join().unwrap()
    }
}

impl Drop for DiskLoad {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(w) = self.writer.take() {
            let _ = w.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

/// A connection held 90 seconds and polled every 5 seconds, a new connection opened every 5 seconds, while
/// [`DISK_LOAD_CLIENTS`] other clients connect in a loop and a direct-IO writer loads the disk under core's journal.
/// Then the session is revoked and the held connection is closed within three reauthorization windows.
///
/// At ff342fe3 a consumer's test like this one failed on a loaded host: a new connection was refused as
/// `Unavailable` (refusal 99) after waiting 10 s for core's state lock, and a held connection was cut. Every broker
/// call held that lock through a journal fsync of 1 to 2 seconds, so the calls ran one fsync at a time (feature
/// `ccsd-broker-connections-still-drop-under-host-load`). Core now journals under the lock and makes the record
/// durable after it lets the lock go, and every call waiting for durability shares one fsync (ccsd ADR 0013,
/// step 5). Its defeat run is ccsd-core's `defeat_run_fsync_under_the_lock_new_connections_are_refused_under_load`.
#[test]
fn a_held_connection_and_a_new_one_every_5_s_survive_8_clients_and_a_direct_io_writer() {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;
    let db = Arc::new(BrokeredPg::start("loaded_app", "loaded_appdb"));
    let mut held = connect(&db).expect("connect through the broker");
    let load = DiskLoad::start(db.store());
    let stop = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicU64::new(0));
    let others: Vec<_> = (0..DISK_LOAD_CLIENTS)
        .map(|_| {
            let (db, stop, done) = (Arc::clone(&db), Arc::clone(&stop), Arc::clone(&done));
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    if let Ok(mut o) = connect(&db) {
                        if whoami(&mut o).is_ok() {
                            done.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                }
            })
        })
        .collect();
    let begun = std::time::Instant::now();
    let mut failed = Vec::new();
    let mut opened = 0;
    while begun.elapsed() < Duration::from_secs(90) {
        std::thread::sleep(Duration::from_secs(5));
        if let Err(e) = whoami(&mut held) {
            failed.push(format!("held at {:?}: {e}", begun.elapsed()));
            break;
        }
        match connect(&db).and_then(|mut c| whoami(&mut c)) {
            Ok(_) => opened += 1,
            Err(e) => failed.push(format!("new at {:?}: {e}", begun.elapsed())),
        }
    }
    let revoked = std::time::Instant::now();
    let closed = if failed.is_empty() {
        db.revoke();
        loop {
            if whoami(&mut held).is_err() {
                break Some(revoked.elapsed());
            }
            if revoked.elapsed() > Duration::from_secs(3 * 5) {
                break None;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    } else {
        None
    };
    stop.store(true, Ordering::SeqCst);
    for o in others {
        o.join().unwrap();
    }
    let blocks = load.finish();
    assert_eq!(
        failed,
        Vec::<String>::new(),
        "a connection failed under load"
    );
    assert!(opened > 0, "no new connection was made");
    assert!(done.load(Ordering::SeqCst) > 0, "no other client connected");
    assert!(blocks > 0, "the direct-IO writer wrote nothing");
    let closed = closed.expect("the held connection outlived the revoke by three windows");
    assert!(
        closed <= Duration::from_secs(15),
        "closed {closed:?} after the revoke"
    );
}
