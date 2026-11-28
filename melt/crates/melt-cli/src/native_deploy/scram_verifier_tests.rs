//! A native `initdb` job gets CCSD's SCRAM verifier at its activation (feature
//! `melt-deploy-native-provider-scram-verifier`, `docs/design/deploy.md`, "The one password file left"; ccsd ADR 0013
//! step 10, "At activation").
//!
//! The mapping and preflight tests read the spec only. The deploy tests run `deploy` itself, in this process, against
//! the same harness as `env_opt_in_tests`:
//!
//! - REAL: a `fastenv::wire_server::Server` on a real journal behind its real socket grant gate, with CCSD's receipt
//!   key enrolled, launching through the installed fastenv-ns named by `FASTENV_THROWAWAY_NS` (with `barrier`,
//!   `relay` and `release-env`). With it unset each deploy test prints `not run:` and returns. The ccsd daemon on its
//!   real Unix socket with a real store, its verifier watcher being `FastenvWatch::bind_with_verifier` enrolled from
//!   real files, as `ccsd --fastenv` does. `melt deploy` reaches both through its own clients.
//! - DOUBLE: CCSD for the skipped job is a bare listener on CCSD's socket path that counts connections.
//! - FIXTURE: fastenv's cgroup host. One process, one UID: administrator, deployer, entry owner and workload.
//!   Advisory, development host.
//!
//! The scan looks for any SCRAM-SHA-256 verifier (`SCRAM-SHA-256$`) and for the admin password, in the run's report,
//! every file under melt's runtime root (its release record), fastenv's state (its `specs/` and journal) and CCSD's
//! store. The job's own workspace, where the test job writes what it saw, is not scanned.
//!
//! - `a_native_job_with_scram_verifier_maps_as_ccsd_proxy_and_its_spec_holds_no_verifier`
//! - `the_scram_verifier_session_request_names_the_destination_from_the_spec` (CCSD here is a double that records
//!   each request)
//! - `a_native_scram_verifier_job_the_provider_cannot_bind_is_refused_by_field`
//! - `a_native_scram_verifier_job_whose_ccsd_socket_is_missing_is_refused_before_any_change`
//! - `a_native_initdb_sees_the_verifier_only_after_activation_and_no_record_file_or_line_holds_it`
//! - `defeat_run_a_verifier_put_in_the_wire_spec_fails_the_no_copy_scan`

use std::cell::Cell;
use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ccsd_core::daemon::{Config as DaemonConfig, Daemon};
use ccsd_core::fastenv_watch::{self, FastenvWatch, RENEW_PERIOD};
use ccsd_core::policy::{
    Action as PolicyAction, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_core::runtime::{system_clock, Config as RuntimeConfig, Runtime};
use ccsd_protocol::{read_frame, write_frame, Frame, Message};

use super::env_opt_in_tests::{
    contains, fastenv_for, files_under, grant_host, me, Checked, Dir, Fastenv, CHECK, CHECKED,
    DEPLOYMENT, DIGEST, PORT,
};
use super::*;

thread_local! {
    /// DEFEAT (test build only): `map_as` asks CCSD's socket for the verifier and puts it in the wire spec.
    pub(super) static VERIFIER_IN_SPEC: Cell<bool> = const { Cell::new(false) };
}

/// The marker every SCRAM-SHA-256 verifier starts with (RFC 5803 as Postgres stores it).
const VERIFIER_MARK: &[u8] = b"SCRAM-SHA-256$";
const PW: &[u8] = b"SYNTHETIC-ADMIN-PASSWORD-melt-native-initdb-5a90";
const ADMIN_PATH: &str = "/melt/db/postgres";
const PROVIDER: &str = "melt-pg";
const STORE: [u8; 16] = [0x5f; 16];
const JOB: &str = "initdb";
const SERVICE: &str = "web";

// ---- the mapping -----------------------------------------------------------------------

const NATIVE_TOP: &str = "provider: fastenv\ntier: grant\nfastenv: {socket: /srv/fastenv.sock, token_file: /srv/fastenv.token, deployment: shop}\n";

fn job_spec(job_extra: &str) -> String {
    format!(
        "release: r1\n{NATIVE_TOP}runtime:\n  root: /srv/melt\n  cgroup: /sys/fs/cgroup/melt\njobs:\n  - name: initdb\n    image: registry.example/db:1@{DIGEST}\n    entrypoint: [/init]\n    profile: native-worker\n    run_once: true\n    limits: {{cpu_millis: 500, disk_mb: 256}}\n    scram_verifier: {{ccsd_socket: /run/ccsd/core.sock, path: /melt/db/postgres}}\n{job_extra}services:\n  - name: web\n    image: registry.example/web:1@{DIGEST}\n    entrypoint: [/web]\n    health: {{kind: tcp, port: 8080}}\n    profile: native-service\n    limits: {{cpu_millis: 500, disk_mb: 256}}\n"
    )
}

#[test]
fn a_native_job_with_scram_verifier_maps_as_ccsd_proxy_and_its_spec_holds_no_verifier() {
    let spec = Spec::parse(&job_spec("")).unwrap();
    let d = desired(&spec).unwrap();
    let job = &d.jobs[0].spec;
    // fastenv holds a ccsd-proxy job at its barrier until CCSD's receipt, which carries the verifier.
    assert_eq!(job.credentials.mode, "ccsd-proxy");
    // The wire spec, which fastenv writes to its `specs/` directory and melt keeps in its release record, never holds
    // the variable.
    assert!(!job.env.contains_key(SCRAM_VERIFIER_ENV));
    assert!(job.files.is_empty());
    assert_eq!(
        scram_verifier_jobs(&spec).get(JOB),
        Some(&ScramVerifierSpec {
            ccsd_socket: PathBuf::from("/run/ccsd/core.sock"),
            path: ADMIN_PATH.into(),
            destination: None,
        })
    );
    // The service names no verifier, and is bound by nothing.
    assert_eq!(d.services[0].spec.credentials.mode, "none");
    assert!(!scram_verifier_jobs(&spec).contains_key(SERVICE));
    // An explicit ccsd-proxy is accepted as it is.
    let explicit = Spec::parse(&job_spec("    credentials: {mode: ccsd-proxy}\n")).unwrap();
    assert_eq!(
        desired(&explicit).unwrap().jobs[0].spec.credentials.mode,
        "ccsd-proxy"
    );
}

/// A CCSD double on `socket`, for one connection: it records each request, answers the session prepare with a session
/// and the verifier bind with `ControlOk`.
fn recording_ccsd(socket: &Path) -> std::thread::JoinHandle<Vec<Message>> {
    let l = std::os::unix::net::UnixListener::bind(socket).unwrap();
    std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        let mut got = Vec::new();
        while let Ok(frame) = read_frame(&mut s) {
            let reply = match frame.message {
                Message::SessionPrepare { .. } => Message::SessionPrepared {
                    session_id: [7; 16],
                },
                _ => Message::ControlOk,
            };
            got.push(frame.message);
            let reply = Frame {
                request_id: frame.request_id,
                message: reply,
            };
            write_frame(&mut s, &reply).unwrap();
        }
        got
    })
}

/// The session `melt deploy` prepares for a `scram_verifier` job, as CCSD receives it: made by the deploy's own step
/// after fastenv's `attest`, from a parsed spec. Only the `attest` record is made here.
#[test]
fn the_scram_verifier_session_request_names_the_destination_from_the_spec() {
    let record = serde_json::json!({
        "domain": "d", "deployment": "shop", "service_id": "01".repeat(16), "generation": 2,
        "incarnation": "02".repeat(16), "digest": "04".repeat(32), "nonce": "03".repeat(16),
    });
    for destination in [Some("127.0.0.1:5432"), Some("db.internal:6543"), None] {
        let dir = Dir::new("svn");
        let socket = dir.0.join("core.sock");
        let mut text = job_spec("").replace("/run/ccsd/core.sock", &socket.display().to_string());
        if let Some(d) = destination {
            text = text.replace(
                "path: /melt/db/postgres}",
                &format!("path: /melt/db/postgres, destination: '{d}'}}"),
            );
        }
        let jobs = scram_verifier_jobs(&Spec::parse(&text).unwrap());
        let ccsd = recording_ccsd(&socket);
        bind_verifier_session(JOB, &jobs[JOB], &record).unwrap();
        let got = ccsd.join().unwrap();
        let [Message::SessionPrepare {
            path,
            destination: named,
            ..
        }, Message::WatcherSessionBindScramVerifier { .. }] = got.as_slice()
        else {
            panic!("a session prepare and a verifier bind, not {got:?}");
        };
        assert_eq!(path, ADMIN_PATH);
        assert_eq!(named.as_deref(), destination);
    }
}

#[test]
fn a_native_scram_verifier_job_the_provider_cannot_bind_is_refused_by_field() {
    // Another credential mode would let the job run without CCSD's receipt.
    let e =
        desired(&Spec::parse(&job_spec("    credentials: {mode: none}\n")).unwrap()).unwrap_err();
    assert!(
        e.iter().any(|r| r.starts_with("jobs.initdb.credentials.mode: scram_verifier needs ccsd-proxy")),
        "{e:?}"
    );
    // One incarnation gets one bind: the environment opt-in and the verifier on one job are refused by field.
    let both = job_spec(
        "    database: {role: app_rw, name: app, credentials: ccsd-env-lower-security, host: 127.0.0.1, port: 6543, ccsd_socket: /run/ccsd/core.sock}\n",
    );
    let e = desired(&Spec::parse(&both).unwrap()).unwrap_err();
    assert!(
        e.iter()
            .any(|r| r.starts_with("jobs.initdb.scram_verifier:")),
        "{e:?}"
    );
    // The spec still cannot name the variable, and a service still cannot name scram_verifier.
    let e = Spec::parse(&job_spec("    env: {MELT_PG_ADMIN_VERIFIER: x}\n")).unwrap_err();
    assert!(
        e.contains("MELT_PG_ADMIN_VERIFIER is set by melt deploy from CCSD"),
        "{e}"
    );
    let svc = job_spec("").replace(
        "    health: {kind: tcp, port: 8080}\n",
        "    health: {kind: tcp, port: 8080}\n    scram_verifier: {ccsd_socket: /run/ccsd/core.sock, path: /melt/db/postgres}\n",
    );
    let e = Spec::parse(&svc).unwrap_err();
    assert!(e.contains("scram_verifier is for jobs"), "{e}");
}

#[test]
fn a_native_scram_verifier_job_whose_ccsd_socket_is_missing_is_refused_before_any_change() {
    let dir = Dir::new("svs");
    let missing = dir.0.join("core.sock");
    let text = job_spec("")
        .replace("/run/ccsd/core.sock", &missing.display().to_string())
        .replace(
            "/srv/fastenv.sock",
            &dir.0.join("fe.sock").display().to_string(),
        );
    let spec = Spec::parse(&text).unwrap();
    for report in [
        deploy(&spec).unwrap(),
        plan(&spec, Reach::ReadOnly).unwrap(),
    ] {
        assert_eq!(report.code, 2, "{:?}", report.lines);
        assert!(
            report.lines.iter().any(|l| l
                == &format!(
                    "refused: job initdb: scram_verifier: no CCSD socket at {}. CCSD holds the admin password, and initdb gets only its verifier from there",
                    missing.display()
                )),
            "{:?}",
            report.lines
        );
    }
}

// ---- the daemon, in process -------------------------------------------------------------

struct Core {
    store: PathBuf,
    socket: PathBuf,
    watch: Arc<FastenvWatch>,
    tokio: Option<tokio::runtime::Runtime>,
}

impl Drop for Core {
    fn drop(&mut self) {
        self.watch.stop_renewal();
        if let Some(t) = self.tokio.take() {
            t.shutdown_background();
        }
    }
}

/// A store holding the admin password as a Tier 1 `melt-pg` entry this UID owns, as `ccsd-ctl vault import` stores
/// it, under the two rules ADR 0013 step 10 names: `Authorize` with ccsd-proxy (session prepare) and `Release` naming
/// scram-verifier. The daemon serves type 75 through the enrolled watcher, as `ccsd --fastenv FILE` does.
fn core(dir: &Path, fe: &Fastenv) -> Core {
    let store = dir.join("store");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut cfg = RuntimeConfig::new(&store, STORE);
    cfg.admins = BTreeSet::from([me()]);
    cfg.pg_providers = BTreeSet::from([PROVIDER.to_string()]);
    let rt = Arc::new(Runtime::bootstrap(cfg).unwrap());
    let rule = |id: &str, action: PolicyAction, mode: DeliveryMode, lifetime: Option<u64>| Rule {
        id: id.into(),
        kind: RuleKind::Allow,
        selectors: Selectors {
            actions: BTreeSet::from([action]),
            uids: BTreeSet::from([me()]),
            paths: BTreeSet::from([ADMIN_PATH.to_string()]),
            tiers: BTreeSet::from([crate::init_host::BROKER_TIER]),
        },
        constraints: Constraints {
            max_local_lifetime_secs: lifetime,
            delivery_modes: Some(BTreeSet::from([mode])),
            ..Default::default()
        },
    };
    let policy = Policy {
        store_id: STORE,
        policy_epoch: 1,
        roster_epoch: 1,
        mode: Mode::Development,
        rules: vec![
            rule(
                "initdb-session",
                PolicyAction::Authorize,
                DeliveryMode::CcsdProxy,
                Some(60),
            ),
            rule(
                "initdb-verifier",
                PolicyAction::Release,
                DeliveryMode::ScramVerifier,
                None,
            ),
        ],
        sources: Default::default(),
    };
    rt.apply_policy(me(), &policy.encode()).unwrap();
    rt.init_vault(me()).unwrap();
    rt.import_secret(
        me(),
        me(),
        ADMIN_PATH,
        crate::init_host::BROKER_TIER,
        PROVIDER,
        zeroize::Zeroizing::new(PW.to_vec()),
    )
    .unwrap();

    let socket = dir.join("core.sock");
    let tokio = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let daemon = {
        let _g = tokio.enter();
        Daemon::bind(DaemonConfig {
            socket_path: socket.clone(),
            allowed_uids: BTreeSet::from([me()]),
            frame_deadline: Duration::from_secs(5),
        })
        .unwrap()
    }
    .with_runtime(Arc::clone(&rt));
    let enrolled = fastenv_watch::enroll(&fe.enrollment, system_clock()).expect("enroll");
    let watch = Arc::new(enrolled.start(Arc::clone(&rt), RENEW_PERIOD).unwrap());
    let w = Arc::clone(&watch);
    let daemon = daemon.with_verifier_watcher(Arc::new(
        move |rt: &Runtime, i: &_, variable: &str, path: &str| {
            w.bind_with_verifier(rt, i, variable, path)
        },
    ));
    tokio.spawn(daemon.run());
    Core {
        store,
        socket,
        watch,
        tokio: Some(tokio),
    }
}

// ---- the deploy ------------------------------------------------------------------------

/// The `run_once` initdb job records `$MELT_PG_ADMIN_VERIFIER` the moment it runs and exits 0. The service serves
/// its readiness port.
fn deploy_spec(dir: &Path, fe: &Fastenv, ccsd_socket: &Path) -> Spec {
    std::fs::write(
        fe.job.join("initdb.sh"),
        format!(
            "printf '%s' \"${{{SCRAM_VERIFIER_ENV}-<none>}}\" > /workspace/env-initdb.tmp\nmv /workspace/env-initdb.tmp /workspace/env-initdb\n"
        ),
    )
    .unwrap();
    std::fs::write(
        fe.job.join("web.sh"),
        format!(
            "exec python3 -c 'import socket\ns = socket.socket()\ns.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)\ns.bind((\"0.0.0.0\", {PORT}))\ns.listen(16)\nwhile True:\n    c, _ = s.accept()\n    c.close()\n'\n"
        ),
    )
    .unwrap();
    let profile = fastenv::conformance::CORE_PROFILE;
    let text = format!(
        "release: r1\nprovider: fastenv\ntier: grant\nfastenv: {{socket: {}, token_file: {}, deployment: {DEPLOYMENT}}}\nruntime:\n  root: {}\n  cgroup: /sys/fs/cgroup/melt\njobs:\n  - name: {JOB}\n    image: registry.example/web:1@{DIGEST}\n    entrypoint: [/bin/sh, /workspace/initdb.sh]\n    profile: {profile}\n    run_once: true\n    timeout_secs: 60\n    limits: {{cpu_millis: 1000, disk_mb: 64, memory_mb: 256, pids: 64}}\n    scram_verifier: {{ccsd_socket: {}, path: {ADMIN_PATH}}}\nservices:\n  - name: {SERVICE}\n    image: registry.example/web:1@{DIGEST}\n    entrypoint: [/bin/sh, /workspace/web.sh]\n    health: {{kind: tcp, port: {PORT}, deadline_secs: 60}}\n    profile: {profile}\n    stop_grace_secs: 1\n    limits: {{cpu_millis: 1000, disk_mb: 64, memory_mb: 256, pids: 64}}\n",
        fe.sock.display(),
        fe.deploy_token.display(),
        dir.join("melt").display(),
        ccsd_socket.display(),
    );
    Spec::parse(&text).unwrap()
}

fn seen_now(fe: &Fastenv) -> Option<Vec<u8>> {
    std::fs::read(fe.job.join("env-initdb")).ok()
}

fn seen(fe: &Fastenv) -> Option<Vec<u8>> {
    let end = Instant::now() + Duration::from_secs(10);
    while Instant::now() < end {
        if let Some(b) = seen_now(fe) {
            return Some(b);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

/// Every place outside the job that holds a verifier or the admin password: the report, and each file under `dirs`.
/// Empty when none does.
fn holders(lines: &[String], dirs: &[&Path]) -> Vec<String> {
    let mut out = Vec::new();
    let report = lines.join("\n");
    if contains(report.as_bytes(), VERIFIER_MARK) || contains(report.as_bytes(), PW) {
        out.push("the run's report".to_owned());
    }
    for d in dirs {
        for f in files_under(d) {
            let b = std::fs::read(&f).unwrap_or_default();
            if contains(&b, VERIFIER_MARK) || contains(&b, PW) {
                out.push(f.display().to_string());
            }
        }
    }
    out
}

/// A copy of `fe` the check before activation can own.
fn probe_of(fe: &Fastenv) -> Fastenv {
    Fastenv {
        server: Arc::clone(&fe.server),
        sock: fe.sock.clone(),
        deploy_token: fe.deploy_token.clone(),
        enrollment: fe.enrollment.clone(),
        job: fe.job.clone(),
        state: fe.state.clone(),
        melt_root: fe.melt_root.clone(),
    }
}

/// Run the deploy with the before-activation check armed: the job has not run, and no environment in its held
/// process chain holds a verifier. Returns the report and what the check found.
fn deploy_checked(fe: &Fastenv, spec: &Spec) -> (Report, Checked) {
    let probe = probe_of(fe);
    CHECK.with(|c| {
        *c.borrow_mut() = Some(Box::new(move |_: &str, inc: &IncarnationId| {
            std::thread::sleep(Duration::from_millis(200));
            if seen_now(&probe).is_some() {
                return Err("code ran before activation".into());
            }
            let chain = probe.held_chain(inc);
            if chain.is_empty() {
                return Err("no held process".into());
            }
            for pid in chain {
                let environ = std::fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
                if contains(&environ, VERIFIER_MARK) {
                    return Err(format!(
                        "held process {pid} had a verifier before its activation"
                    ));
                }
            }
            Ok(())
        }))
    });
    CHECKED.with(|c| c.borrow_mut().clear());
    let report = deploy(spec).expect("the deploy runs");
    CHECK.with(|c| *c.borrow_mut() = None);
    (report, CHECKED.with(|c| c.borrow_mut().drain(..).collect()))
}

/// A CCSD double on `socket`: a bare listener that counts the connections it is offered and answers none.
fn counting_listener(socket: &Path) -> Arc<AtomicUsize> {
    let _ = std::fs::remove_file(socket);
    let l = std::os::unix::net::UnixListener::bind(socket).unwrap();
    let n = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&n);
    std::thread::spawn(move || {
        for s in l.incoming() {
            seen.fetch_add(1, Ordering::SeqCst);
            drop(s);
        }
    });
    n
}

#[test]
fn a_native_initdb_sees_the_verifier_only_after_activation_and_no_record_file_or_line_holds_it() {
    let test = "a_native_initdb_sees_the_verifier_only_after_activation_and_no_record_file_or_line_holds_it";
    if !grant_host(test) {
        return;
    }
    let dir = Dir::new("svr");
    let fe = fastenv_for(&dir.0, &[JOB, SERVICE]);
    let c = core(&dir.0, &fe);
    let spec = deploy_spec(&dir.0, &fe, &c.socket);
    let (report, checked) = deploy_checked(&fe, &spec);
    assert_eq!(report.code, 0, "{:?}", report.lines);
    // Bound between prepare and activate, and the held job had nothing then.
    assert_eq!(checked, vec![(JOB.to_owned(), Ok(()))]);
    // After activation the job has a SCRAM-SHA-256 verifier with 4,096 iterations, never the password.
    let got = seen(&fe).expect("the job ran");
    assert!(
        got.starts_with(b"SCRAM-SHA-256$4096:"),
        "{}",
        String::from_utf8_lossy(&got)
    );
    assert!(!contains(&got, PW));
    // No report line, release record, fastenv spec or journal, or CCSD store file holds a verifier or the password.
    let held = holders(&report.lines, &[&fe.melt_root, &fe.state, &c.store]);
    assert!(held.is_empty(), "{held:?}");

    // A second deploy skips the run_once job, and the skipped job never reaches CCSD: its socket is now a double
    // that counts connections.
    drop(c);
    let calls = counting_listener(&dir.0.join("core.sock"));
    let again = deploy(&spec).expect("the deploy runs");
    let _ = super::stop(&spec);
    assert_eq!(again.code, 0, "{:?}", again.lines);
    assert!(
        again
            .lines
            .iter()
            .any(|l| l.starts_with("job initdb: skipped")),
        "{:?}",
        again.lines
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "the skipped job reached CCSD"
    );
}

#[test]
fn defeat_run_a_verifier_put_in_the_wire_spec_fails_the_no_copy_scan() {
    let test = "defeat_run_a_verifier_put_in_the_wire_spec_fails_the_no_copy_scan";
    if !grant_host(test) {
        return;
    }
    let dir = Dir::new("svd");
    let fe = fastenv_for(&dir.0, &[JOB, SERVICE]);
    let c = core(&dir.0, &fe);
    let spec = deploy_spec(&dir.0, &fe, &c.socket);
    // The legacy delivery on the native provider: the verifier is asked for over CCSD's socket and rides in the
    // wire spec. The same scan must then name the release record.
    VERIFIER_IN_SPEC.with(|d| d.set(true));
    let report = deploy(&spec).expect("the deploy runs");
    VERIFIER_IN_SPEC.with(|d| d.set(false));
    let _ = super::stop(&spec);
    let held = holders(&report.lines, &[&fe.melt_root, &fe.state, &c.store]);
    assert!(
        held.iter()
            .any(|h| h.starts_with(&fe.melt_root.display().to_string())),
        "the defeat must be caught in melt's release record: {held:?} {:?}",
        report.lines
    );
}
