//! The seal client authenticates the service (ADR 0038, review finding M2).
//!
//! The fake service here binds the socket path first, speaks the real wire and
//! records every frame it is sent. It answers through its own `SealService`
//! with its own key, so it can serve a client that does not check who it is
//! talking to. One UID runs the whole test, by design: a wrong-UID case is a
//! client that expects another UID, or a service that allows another UID, and
//! the same-UID impostor is stopped by the pinned key. The kernel's DAC rule on
//! the socket path against another account is not ccsd code and is not tested.

use super::*;
use crate::runtime::{Config, Refusal, Runtime};
use crate::vault::VaultFault;
use std::collections::BTreeSet;
use std::sync::atomic::AtomicUsize;

const STORE: [u8; 16] = [1; 16];
const KEY: &[u8] = b"SYNTHETIC-DATA-KEY-0123456789abcdef-leak-me";

fn me() -> u32 {
    // SAFETY: getuid cannot fail.
    unsafe { libc::getuid() }
}

fn private_dir(tag: &str) -> tempfile::TempDir {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    fs::create_dir_all(&base).unwrap();
    let d = tempfile::Builder::new()
        .prefix(&format!("osk-{tag}-"))
        .tempdir_in(&base)
        .unwrap();
    fs::set_permissions(d.path(), fs::Permissions::from_mode(0o700)).unwrap();
    d
}

/// A seal service of its own (own directory, own key) on `socket`.
fn real(dir: &Path, socket: &Path) -> (ServiceHandle, [u8; 32]) {
    let svc = SealService::open_or_create(dir).unwrap();
    let key = svc.public_key();
    (spawn(Arc::new(svc), socket, me()).unwrap(), key)
}

/// Binds `socket` and records every frame body it reads. It answers like a
/// service would, with no UID check, so what it receives is what a client that
/// does not authenticate would hand over.
struct Impostor {
    frames: Arc<Mutex<Vec<Vec<u8>>>>,
    connections: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    socket: PathBuf,
}

impl Impostor {
    fn bind(dir: &Path, socket: &Path) -> Impostor {
        let svc = Arc::new(SealService::open_or_create(dir).unwrap());
        let _ = fs::remove_file(socket);
        let listener = UnixListener::bind(socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let frames = Arc::new(Mutex::new(Vec::new()));
        let connections = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (f, c, st) = (frames.clone(), connections.clone(), stop.clone());
        let thread = std::thread::spawn(move || {
            while !st.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut s, _)) => {
                        c.fetch_add(1, Ordering::SeqCst);
                        let _ = s.set_nonblocking(false);
                        let _ = s.set_read_timeout(Some(Duration::from_millis(500)));
                        for _ in 0..2 {
                            let Ok(req) = read_frame(&mut s) else { break };
                            f.lock().unwrap().push(req.clone());
                            if write_frame(&mut s, &svc.handle(&req)).is_err() || !is_hello(&req) {
                                break;
                            }
                        }
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
        });
        Impostor {
            frames,
            connections,
            stop,
            thread: Some(thread),
            socket: socket.to_path_buf(),
        }
    }

    /// Everything the impostor has read, once it has finished with every
    /// connection made.
    fn seen(&self) -> Vec<Vec<u8>> {
        std::thread::sleep(Duration::from_millis(700));
        self.frames.lock().unwrap().clone()
    }

    fn op_of(frame: &[u8]) -> u8 {
        let v = codec::decode_canonical(frame, MAX_FRAME).unwrap();
        Fields::new(&v).unwrap().u8().unwrap()
    }
}

impl Drop for Impostor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = fs::remove_file(&self.socket);
    }
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

fn binding(s: &OperatorSeal) -> Binding {
    Binding {
        store_id: STORE,
        store_incarnation: 1,
        key_id: [9; 16],
        epoch: s.epoch(),
        config_digest: s.config_digest(),
    }
}

#[test]
fn a_socket_held_by_another_uid_is_refused_before_any_byte_is_sent() {
    let root = private_dir("uid");
    let sock = root.path().join("s.sock");
    let fake = Impostor::bind(&root.path().join("fake"), &sock);
    // Core expects a service UID that is not the one holding the socket.
    let other = me() + 1;
    let r = OperatorSeal::connect_unix(&sock, [1; 16], other);
    assert_eq!(r.unwrap_err(), SealError::ServiceNotAuthenticated);
    assert!(
        fake.seen().is_empty(),
        "a request body reached the impostor"
    );
    // It did connect: the refusal came from the credential, not from no socket.
    assert_eq!(fake.connections.load(Ordering::SeqCst), 1);
    // The right UID is accepted, so the refusal above is the UID check.
    assert!(OperatorSeal::connect_unix(&sock, [1; 16], me()).is_ok());
}

#[test]
fn the_service_answers_only_its_allowed_uid() {
    let root = private_dir("allow");
    let sock = root.path().join("s.sock");
    let svc = Arc::new(SealService::open_or_create(&root.path().join("svc")).unwrap());
    // The service allows a UID that is not ours: it hangs up unanswered.
    let handle = spawn(svc.clone(), &sock, me() + 1).unwrap();
    assert_eq!(
        OperatorSeal::connect_unix(&sock, [1; 16], me()).unwrap_err(),
        SealError::Unavailable
    );
    handle.stop();
    // The same service allowing our UID answers, so the refusal is the check.
    let _handle = spawn(svc, &sock, me()).unwrap();
    assert!(OperatorSeal::connect_unix(&sock, [1; 16], me()).is_ok());
}

#[test]
fn the_kernel_credential_is_that_of_the_process_that_bound_the_socket() {
    let root = private_dir("cred");
    let sock = root.path().join("s.sock");
    let _fake = Impostor::bind(&root.path().join("fake"), &sock);
    let s = UnixStream::connect(&sock).unwrap();
    assert_eq!(ccsd_peercred::peer_credentials(&s).unwrap().uid, me());
}

#[test]
fn a_same_uid_impostor_without_the_pinned_key_gets_only_a_nonce() {
    let root = private_dir("key");
    let sock = root.path().join("s.sock");
    let (handle, pinned) = real(&root.path().join("svc"), &sock);
    let peer = SealPeer {
        uid: me(),
        key: Some(pinned),
    };
    let seal = OperatorSeal::connect_peer(&sock, [1; 16], &peer).unwrap();
    seal.register(STORE, 1).unwrap();
    let b = binding(&seal);
    let blob = seal.seal(KEY, &b).unwrap();
    assert_eq!(
        &seal.unseal(&blob, &b, &UnsealAuth::core()).unwrap()[..],
        KEY
    );
    // The service goes down and another process of the same UID binds the path.
    handle.stop();
    let fake = Impostor::bind(&root.path().join("fake"), &sock);
    assert_eq!(seal.seal(KEY, &b), Err(SealError::ServiceNotAuthenticated));
    assert_eq!(
        seal.unseal(&blob, &b, &UnsealAuth::core()),
        Err(SealError::ServiceNotAuthenticated)
    );
    assert_eq!(
        OperatorSeal::connect_peer(&sock, [1; 16], &peer).unwrap_err(),
        SealError::ServiceNotAuthenticated
    );
    let seen = fake.seen();
    assert!(!seen.is_empty());
    for f in &seen {
        assert_eq!(Impostor::op_of(f), OP_HELLO, "only the nonce may be sent");
        assert!(!contains(f, KEY));
    }
}

#[test]
fn a_replayed_hello_answer_does_not_pass_because_the_nonce_is_fresh() {
    let root = private_dir("replay");
    let sock = root.path().join("s.sock");
    let (handle, pinned) = real(&root.path().join("svc"), &sock);
    // Capture one genuine signed answer for a nonce of our own.
    let mut c = UnixStream::connect(&sock).unwrap();
    let hello = codec::encode(&codec::array(vec![
        codec::uint(u64::from(OP_HELLO)),
        codec::bytes(&[1; 16]),
        codec::bytes(&[7; 32]),
    ]));
    write_frame(&mut c, &hello).unwrap();
    let answer = read_frame(&mut c).unwrap();
    drop(c);
    handle.stop();
    // A fake that replays it to the hello.
    let listener = UnixListener::bind(&sock).unwrap();
    let t = std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let _ = read_frame(&mut s);
        let _ = write_frame(&mut s, &answer);
        let _ = read_frame(&mut s);
    });
    let peer = SealPeer {
        uid: me(),
        key: Some(pinned),
    };
    assert_eq!(
        OperatorSeal::connect_peer(&sock, [1; 16], &peer).unwrap_err(),
        SealError::ServiceNotAuthenticated
    );
    t.join().unwrap();
}

#[test]
fn the_pinned_service_is_accepted_and_another_service_key_is_not() {
    let root = private_dir("pin");
    let sock = root.path().join("s.sock");
    let (handle, pinned) = real(&root.path().join("svc"), &sock);
    let ok = SealPeer {
        uid: me(),
        key: Some(pinned),
    };
    assert!(OperatorSeal::connect_peer(&sock, [1; 16], &ok).is_ok());
    // The key is kept: a restart of the service is the same service.
    handle.stop();
    let (handle, again) = real(&root.path().join("svc"), &sock);
    assert_eq!(again, pinned);
    assert!(OperatorSeal::connect_peer(&sock, [1; 16], &ok).is_ok());
    let wrong = SealPeer {
        uid: me(),
        key: Some([5; 32]),
    };
    assert_eq!(
        OperatorSeal::connect_peer(&sock, [1; 16], &wrong).unwrap_err(),
        SealError::ServiceNotAuthenticated
    );
    // Without a pinned key a client still works: the key is the hardened rule.
    assert!(OperatorSeal::connect_unix(&sock, [1; 16], me()).is_ok());
    drop(handle);
}

#[test]
fn a_service_key_file_others_can_read_is_refused() {
    let root = private_dir("mode");
    let dir = root.path().join("svc");
    drop(SealService::open_or_create(&dir).unwrap());
    let k = dir.join(SERVICE_KEY_FILE);
    assert_eq!(fs::metadata(&k).unwrap().permissions().mode() & 0o077, 0);
    fs::set_permissions(&k, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(SealService::open_or_create(&dir).is_err());
}

#[test]
fn the_socket_mode_is_0600_or_0660_for_a_named_group() {
    use std::os::unix::fs::MetadataExt;
    let root = private_dir("grp");
    let sock = root.path().join("s.sock");
    let (_h, _) = real(&root.path().join("svc"), &sock);
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&sock), 0o600);
    // SAFETY: getgid cannot fail.
    let gid = unsafe { libc::getgid() };
    set_socket_access(&sock, Some(gid)).unwrap();
    assert_eq!(mode(&sock), 0o660);
    assert_eq!(fs::metadata(&sock).unwrap().gid(), gid);
    set_socket_access(&sock, None).unwrap();
    assert_eq!(mode(&sock), 0o600);
    // Finding I6: a symlink planted at the path is refused, never followed.
    let target = root.path().join("target");
    fs::write(&target, b"").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
    let link = root.path().join("link.sock");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert!(set_socket_access(&link, Some(gid)).is_err());
    assert!(set_socket_access(&link, None).is_err());
    assert_eq!(mode(&target), 0o640);
}

/// A rule that lets `uid` release `/db/role` over the socket.
fn release_rule(uid: u32) -> crate::policy::Rule {
    crate::policy::Rule {
        id: "r".into(),
        kind: crate::policy::RuleKind::Allow,
        selectors: crate::policy::Selectors {
            actions: BTreeSet::from([crate::policy::Action::Release]),
            uids: BTreeSet::from([uid]),
            paths: BTreeSet::from(["/db/role".to_string()]),
            tiers: BTreeSet::from([0]),
        },
        constraints: crate::policy::Constraints {
            delivery_modes: Some(BTreeSet::from([crate::policy::DeliveryMode::SocketRelease])),
            ..Default::default()
        },
    }
}

/// Core with a pinned seal service, then an impostor takes the path.
#[test]
fn core_refuses_and_audits_a_service_that_is_replaced() {
    let root = private_dir("rt");
    let sock = root.path().join("s.sock");
    let (handle, pinned) = real(&root.path().join("svc"), &sock);
    let store = root.path().join("store");
    fs::create_dir(&store).unwrap();
    fs::set_permissions(&store, fs::Permissions::from_mode(0o700)).unwrap();
    const ADMIN: u32 = 2;
    const APP: u32 = 1000;
    let mut cfg = Config::new(&store, STORE);
    cfg.admins = BTreeSet::from([ADMIN]);
    cfg.brokers = [(3000, "static-release".to_string())].into_iter().collect();
    cfg.seal_service = Some(sock.clone());
    cfg.seal_peer = SealPeer {
        uid: me(),
        key: Some(pinned),
    };
    let rt = Runtime::bootstrap(cfg).unwrap();
    let rule = release_rule(APP);
    let mut pol = crate::policy::tests::policy(vec![rule]);
    pol.store_id = STORE;
    pol.policy_epoch = 1;
    rt.apply_policy(ADMIN, &pol.encode()).unwrap();
    rt.init_vault(ADMIN).unwrap();
    let pw = || Zeroizing::new(b"SYNTHETIC-PASSWORD-seal-peer".to_vec());
    assert_eq!(rt.store_static_secret(ADMIN, APP, "/db/role", pw()), Ok(1));
    assert!(rt.release_static_secret(APP, "/db/role").is_ok());
    // The service is replaced by one that is not the pinned one.
    handle.stop();
    let fake = Impostor::bind(&root.path().join("fake"), &sock);
    let why = rt.release_static_secret(APP, "/db/role").unwrap_err();
    let named = Refusal::Vault(VaultFault::Seal(SealError::ServiceNotAuthenticated));
    assert_eq!(why, named);
    assert_eq!(why.code(), 24);
    assert!(format!("{why:?}").contains("ServiceNotAuthenticated"));
    for f in fake.seen() {
        assert_eq!(Impostor::op_of(&f), OP_HELLO);
    }
    rt.verify_audit().unwrap();
    rt.shutdown_clean().unwrap();
    let mut records = Vec::new();
    crate::journal::replay_readonly(&store.join("journal.log"), |_, a| {
        if let Some(sa) = a {
            records.push(crate::audit::AuditRecord::decode(&sa.bytes).unwrap());
        }
        Ok(())
    })
    .unwrap();
    let refused: Vec<_> = records
        .iter()
        .filter(|r| r.action == crate::audit::Action::SealServiceRefused as u8)
        .collect();
    assert_eq!(refused.len(), 1);
    assert_eq!(refused[0].principal_uid, APP);
    assert_eq!(refused[0].outcome, crate::audit::OUTCOME_DENIED_BASE + 42);
}

/// ADR 0010 and ADR 0038: with the journal failing, a release and the key
/// load that meet a replaced service are `JournalFault`, and the refusal's
/// record is owed.
#[test]
fn a_replaced_service_met_under_a_journal_fault_is_journal_fault_and_owed() {
    for load_keys in [false, true] {
        let root = private_dir(if load_keys { "jk" } else { "jr" });
        let sock = root.path().join("s.sock");
        let (handle, pinned) = real(&root.path().join("svc"), &sock);
        let store = root.path().join("store");
        fs::create_dir(&store).unwrap();
        fs::set_permissions(&store, fs::Permissions::from_mode(0o700)).unwrap();
        const ADMIN: u32 = 2;
        const APP: u32 = 1000;
        let mut cfg = Config::new(&store, STORE);
        cfg.admins = BTreeSet::from([ADMIN]);
        cfg.seal_service = Some(sock.clone());
        cfg.seal_peer = SealPeer {
            uid: me(),
            key: Some(pinned),
        };
        let rt = Runtime::bootstrap(cfg).unwrap();
        let mut pol = crate::policy::tests::policy(vec![release_rule(APP)]);
        pol.store_id = STORE;
        pol.policy_epoch = 1;
        rt.apply_policy(ADMIN, &pol.encode()).unwrap();
        rt.init_vault(ADMIN).unwrap();
        let pw = Zeroizing::new(b"SYNTHETIC-PASSWORD-seal-peer".to_vec());
        rt.store_static_secret(ADMIN, APP, "/db/role", pw).unwrap();
        let keys = crate::keys::KeyStore::default();
        rt.signing_key_create(ADMIN, APP, "release", 1, &keys)
            .unwrap();
        handle.stop();
        let _fake = Impostor::bind(&root.path().join("fake"), &sock);
        let got = if load_keys {
            rt.journal_appends_left(0);
            rt.load_signing_keys(&keys).err()
        } else {
            // The release's own record is written, and the refusal's is not.
            rt.journal_appends_left(1);
            rt.release_static_secret(APP, "/db/role").err()
        };
        assert_eq!(got, Some(Refusal::JournalFault), "load keys {load_keys}");
        rt.journal_appends_left(u64::MAX);
        rt.require_recorded().unwrap();
        let mut refused = 0;
        crate::journal::replay_readonly(&store.join("journal.log"), |_, a| {
            if let Some(sa) = a {
                let r = crate::audit::AuditRecord::decode(&sa.bytes).unwrap();
                refused += usize::from(r.action == crate::audit::Action::SealServiceRefused as u8);
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(refused, 1, "load keys {load_keys}");
    }
}

#[cfg(feature = "test-defeat-seal-peer-check")]
mod defeat {
    use super::*;

    /// A client expecting another UID and a key the impostor does not hold
    /// seals a data key. What the impostor read is returned.
    fn leak(defeat: bool) -> Vec<Vec<u8>> {
        let root = private_dir(if defeat { "dd" } else { "dn" });
        let sock = root.path().join("s.sock");
        let fake = Impostor::bind(&root.path().join("fake"), &sock);
        #[allow(unused_mut)]
        let mut t = UnixTransport::new(
            &sock,
            SealPeer {
                uid: me() + 1,
                key: Some([5; 32]),
            },
        );
        t.defeat_peer_check = defeat;
        if let Ok(seal) = OperatorSeal::connect(Box::new(t), [1; 16]) {
            seal.register(STORE, 1).unwrap();
            let _ = seal.seal(KEY, &binding(&seal));
        }
        fake.seen()
    }

    #[test]
    fn with_the_checks_on_the_impostor_reads_no_key() {
        assert!(leak(false).iter().all(|f| !contains(f, KEY)));
    }

    #[test]
    fn defeat_run_with_the_peer_check_skipped_the_impostor_reads_the_data_key() {
        // The refusal tests above fail here: the plaintext key is on the wire.
        assert!(leak(true).iter().any(|f| contains(f, KEY)));
    }
}

// ---- the client's two reply bounds (testing-design.md, "Time bounds under disk stall") ----

/// A real service on a socket, and a client registered with it.
fn service_and_client(
    root: &tempfile::TempDir,
) -> (Arc<SealService>, ServiceHandle, PathBuf, OperatorSeal) {
    let sock = root.path().join("s.sock");
    let svc = Arc::new(SealService::open_or_create(&root.path().join("svc")).unwrap());
    let handle = spawn(Arc::clone(&svc), &sock, me()).unwrap();
    let seal = OperatorSeal::connect_unix(&sock, [1; 16], me()).unwrap();
    seal.register(STORE, 1).unwrap();
    (svc, handle, sock, seal)
}

#[test]
fn only_the_operations_that_write_before_they_answer_get_the_durable_bound() {
    assert_eq!(IO_TIMEOUT, Duration::from_secs(5));
    assert_eq!(DURABLE_TIMEOUT, Duration::from_secs(30));
    let durable: Vec<u8> = (0..=u8::MAX).filter(|op| writes_first(*op)).collect();
    assert_eq!(
        durable,
        [
            OP_REGISTER,
            OP_REBIND,
            OP_REVOKE,
            OP_REGISTER_RESTORE,
            OP_STAGE,
            OP_MARK,
            OP_PROMOTE,
            OP_ERASE_RETIRED
        ]
    );
}

#[test]
fn a_reply_from_memory_that_takes_over_five_seconds_is_refused_by_name() {
    let root = private_dir("slow-read");
    let (svc, _handle, _sock, seal) = service_and_client(&root);
    let b = binding(&seal);
    svc.stall(OP_SEAL, Duration::from_secs(20));
    let begun = Instant::now();
    assert_eq!(seal.seal(KEY, &b), Err(SealError::Unavailable));
    let waited = begun.elapsed();
    assert!(
        waited >= IO_TIMEOUT && waited < Duration::from_secs(20),
        "refused after {waited:?}"
    );
}

#[test]
fn a_slow_durable_write_delays_the_answer_instead_of_refusing_it() {
    let root = private_dir("slow-write");
    let (svc, _handle, _sock, seal) = service_and_client(&root);
    svc.stall(OP_REVOKE, Duration::from_secs(8));
    let begun = Instant::now();
    assert_eq!(seal.revoke(), Ok(()));
    assert!(begun.elapsed() >= Duration::from_secs(8));
}

#[test]
fn a_durable_write_past_thirty_seconds_is_refused_by_name() {
    let root = private_dir("lost-write");
    let (svc, _handle, _sock, seal) = service_and_client(&root);
    svc.stall(OP_REVOKE, Duration::from_secs(60));
    let begun = Instant::now();
    assert_eq!(seal.revoke(), Err(SealError::Unavailable));
    let waited = begun.elapsed();
    assert!(
        waited >= DURABLE_TIMEOUT && waited < Duration::from_secs(60),
        "refused after {waited:?}"
    );
}

#[test]
fn under_a_live_vault_even_a_durable_write_is_refused_after_five_seconds() {
    let root = private_dir("live");
    let (svc, _handle, sock, _seal) = service_and_client(&root);
    let live = OperatorSeal::connect_under_live_vault(&sock, [2; 16], &SealPeer::own()).unwrap();
    svc.stall(OP_REGISTER, Duration::from_secs(20));
    let begun = Instant::now();
    assert_eq!(live.register(STORE, 2), Err(SealError::Unavailable));
    let waited = begun.elapsed();
    assert!(
        waited >= IO_TIMEOUT && waited < Duration::from_secs(20),
        "refused after {waited:?}"
    );
}
