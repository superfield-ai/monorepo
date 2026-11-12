//! A replica reads its queue API identity, and any named secret scope, from a real melt-cred lease socket
//! (feature `melt-worker-replica-identity-from-lease`). Each read takes one lease and revokes it.
//!
//! The server is melt-cred's, a dev-dependency only: the worker itself links the client crate melt-lease.
//! The socket lives under `$XDG_RUNTIME_DIR` or `$HOME/tmp`, never in a root directory.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use melt_cred::kms::{Kms, KEY_LEN};
use melt_cred::lease::{LeasePolicy, LeaseStore, SystemClock};
use melt_cred::socket::{LeaseServer, ServerHandle, ServerOptions};
use melt_worker::replica_lease::{
    identity_from_lease, ReplicaLease, CRED_SCOPE, ENV_CRED_SCOPE, ENV_CRED_SOCKET,
};
use serde_json::json;

const MODEL_SCOPE: &str = "model-api-key";
const MODEL_KEY: &[u8] = b"model-key-canary-5d21e8";

fn me() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

fn socket_base() -> PathBuf {
    if let Some(d) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) {
        if d.is_dir() {
            return d;
        }
    }
    let d = PathBuf::from(std::env::var_os("HOME").expect("HOME is set")).join("tmp");
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A self-signed P-256 certificate and its key, made with openssl in `dir`.
fn self_signed(dir: &Path) -> (String, String) {
    let out = Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
            "-keyout",
            "replica.key",
            "-out",
            "replica.pem",
            "-days",
            "2",
            "-subj",
            "/CN=melt-worker-replica-lease-test",
        ])
        .current_dir(dir)
        .output()
        .expect("openssl runs");
    assert!(
        out.status.success(),
        "openssl: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let read = |f: &str| std::fs::read_to_string(dir.join(f)).unwrap();
    (read("replica.pem"), read("replica.key"))
}

// Fields drop in order: the server stops before its directory is removed.
struct Rig {
    server: ServerHandle,
    store: Arc<LeaseStore>,
    log: Arc<Mutex<Vec<String>>>,
    cert_pem: String,
    key_pem: String,
    _dir: tempfile::TempDir,
}

impl Rig {
    /// A socket that serves `bundle` under the credential scope and a model key under its own scope, to this
    /// process's uid only, as the scheduler serves a replica.
    fn new(bundle: impl FnOnce(&str, &str) -> serde_json::Value) -> Rig {
        let dir = tempfile::Builder::new()
            .prefix("mwl")
            .tempdir_in(socket_base())
            .unwrap();
        let (cert_pem, key_pem) = self_signed(dir.path());
        let kms = Kms::new(vec![(1, [7u8; KEY_LEN])]).unwrap();
        let policy = LeasePolicy::new()
            .allow(me(), CRED_SCOPE, Duration::from_secs(60))
            .allow(me(), MODEL_SCOPE, Duration::from_secs(60));
        let store = Arc::new(LeaseStore::new(kms, policy, Arc::new(SystemClock)));
        store
            .put(
                CRED_SCOPE,
                bundle(&cert_pem, &key_pem).to_string().as_bytes(),
            )
            .unwrap();
        store.put(MODEL_SCOPE, MODEL_KEY).unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        let sink = log.clone();
        let server = LeaseServer::bind(
            &dir.path().join("cred.sock"),
            store.clone(),
            ServerOptions::default(),
        )
        .unwrap()
        .with_log(Arc::new(move |l: &str| {
            sink.lock().unwrap().push(l.to_string())
        }))
        .spawn()
        .unwrap();
        Rig {
            server,
            store,
            log,
            cert_pem,
            key_pem,
            _dir: dir,
        }
    }

    fn full() -> Rig {
        Rig::new(|cert, key| json!({"cert_pem": cert, "key_pem": key, "ca_pem": cert}))
    }

    fn lease(&self) -> ReplicaLease {
        let socket = self.server.path().display().to_string();
        ReplicaLease::from_lookup(|k| (k == ENV_CRED_SOCKET).then(|| socket.clone()))
            .expect("the environment names a socket")
    }

    /// Every lease this socket issued has been revoked: none is live.
    fn assert_all_revoked(&self) {
        assert!(
            self.store.live().is_empty(),
            "a lease is still live after the read: {:?}",
            self.store.live()
        );
    }

    fn ops(&self) -> Vec<String> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter_map(|l| {
                l.split_ascii_whitespace()
                    .find_map(|w| w.strip_prefix("op="))
                    .map(str::to_string)
            })
            .collect()
    }
}

#[test]
fn a_replica_reads_its_identity_and_ca_once_and_the_lease_is_revoked() {
    let rig = Rig::full();
    let lease = rig.lease();
    assert_eq!(
        lease.scope, CRED_SCOPE,
        "no scope named means the queue scope"
    );

    let (identity, _trust) = lease.identity().unwrap();
    let expected = melt_quic::Identity::from_pem(rig.cert_pem.as_bytes(), rig.key_pem.as_bytes())
        .unwrap()
        .fingerprint();
    assert_eq!(identity.fingerprint(), expected);
    rig.assert_all_revoked();
    assert_eq!(rig.ops(), ["issue", "read", "revoke"]);
}

#[test]
fn the_free_function_reads_the_same_identity() {
    let rig = Rig::full();
    let (identity, _trust) = identity_from_lease(rig.server.path(), CRED_SCOPE).unwrap();
    assert!(!identity.fingerprint().is_empty());
    rig.assert_all_revoked();
}

#[test]
fn a_named_secret_scope_reads_from_the_same_socket_and_is_revoked() {
    let rig = Rig::full();
    let secret = rig.lease().read_secret(MODEL_SCOPE).unwrap();
    assert_eq!(secret.expose(), MODEL_KEY);
    assert!(!format!("{secret:?}").contains("canary"));
    rig.assert_all_revoked();
}

#[test]
fn a_bundle_missing_a_field_is_refused_by_name() {
    for missing in ["cert_pem", "key_pem", "ca_pem"] {
        let rig = Rig::new(|cert, key| {
            let mut b = json!({"cert_pem": cert, "key_pem": key, "ca_pem": cert});
            b.as_object_mut().unwrap().remove(missing);
            b
        });
        let err = rig.lease().identity().map(|_| ()).expect_err("refused");
        assert!(
            err.contains(&format!("has no {missing}")),
            "{missing}: {err}"
        );
        rig.assert_all_revoked();
    }
}

#[test]
fn a_bundle_that_is_not_json_is_refused() {
    let rig = Rig::new(|_, _| json!("not an object"));
    let err = rig.lease().identity().map(|_| ()).expect_err("refused");
    assert!(
        err.contains(&format!("the {CRED_SCOPE} credential")),
        "{err}"
    );
    rig.assert_all_revoked();
}

#[test]
fn a_wrong_scope_is_refused_by_name() {
    let rig = Rig::full();
    // Not in the policy: the server refuses the lease for this uid.
    let err = rig.lease().read_secret("other-scope").expect_err("refused");
    assert!(err.contains("other-scope"), "{err}");
    assert!(err.contains("Forbidden"), "{err}");
    // The environment names a scope the socket does not serve.
    let socket = rig.server.path().display().to_string();
    let lease = ReplicaLease::from_lookup(|k| match k {
        ENV_CRED_SOCKET => Some(socket.clone()),
        ENV_CRED_SCOPE => Some("queue-worker-2".into()),
        _ => None,
    })
    .unwrap();
    assert_eq!(lease.scope, "queue-worker-2");
    let err = lease.identity().map(|_| ()).expect_err("refused");
    assert!(err.contains("queue-worker-2"), "{err}");
    rig.assert_all_revoked();
}

#[test]
fn an_environment_without_a_socket_is_not_a_replica() {
    assert_eq!(ReplicaLease::from_lookup(|_| None), None);
    assert_eq!(
        ReplicaLease::from_lookup(|k| (k == ENV_CRED_SOCKET).then(String::new)),
        None
    );
}
