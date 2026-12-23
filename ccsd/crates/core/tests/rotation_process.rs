//! The manual rotation job over the real daemon, broker and ctl binaries
//! (ADR 0007, wire types 102 to 111, features `ccsd-m4-rotation-wire-and-ctl` and
//! `ccsd-m4-rotation-candidate-activation`).
//!
//! HONEST SCOPE. The provider is a FIXTURE: a thread of this test that speaks
//! a plain TCP line protocol on a loopback address (`rotation_fixture.rs`). No
//! real provider, key, host or credential rotation API was used. What runs for
//! real: the shipped `ccsd` daemon, the real `ccsd-provider-broker` binary in
//! its test-only fixture rotation mode, and the real `ccsd-ctl` binary, all as
//! child processes that talk over core's Unix socket. Core decides from the
//! socket's kernel peer UID.
//!
//! The UIDs. The development host has one UID. Every process runs as this
//! test's UID, and a "wrong UID" scenario changes the UID core trusts (for
//! example `--admin 4242`, or a broker UID of 4242 with no broker process), so
//! a refusal is a refusal of a real kernel UID. Not proven: a separation
//! between an administrator account and a broker account that both exist on
//! one host, and any provider that really rotates a credential.
//!
//! What is issued is read the way a broker reads it: `ccsd-ctl session bind`
//! and a raw `ReleaseToBroker` from this process, whose kernel UID is the
//! broker UID core trusts. The fixture provider's staged value is the new root
//! itself: the broker sends it to core (type 111), core seals it as a
//! non-issuing candidate, and a scan of argv, environment, files, logs and
//! outputs finds it nowhere. A kill is `SIGKILL` of the daemon between steps,
//! not at an exact instruction: the window between the stage report and its
//! journal record is covered by the library test with a failing journal
//! append (`rotation_vault_tests.rs`).
//!
//! - `a_secret_rotates_through_every_step_with_the_real_binaries`: start,
//!   stage, canary, activate and retire, each read back with `rotation show`,
//!   the journal's step sequence and the audit chain, and a scan of argv,
//!   environment, files, logs and outputs for the planted secret and the
//!   provider's candidate handle.
//! - `a_failed_canary_leaves_the_old_version_active_and_the_candidate_is_retired`
//! - `a_non_administrator_is_refused_and_starts_nothing`
//! - `an_authorize_only_policy_has_no_rotate_rule`
//! - `a_second_job_for_one_path_is_refused`
//! - `a_report_or_a_poll_from_a_uid_that_is_not_the_broker_changes_nothing`
//! - `a_provider_that_is_not_on_the_rotation_flag_is_unsupported`
//! - `the_daemon_refuses_an_unknown_rotation_provider_at_start`
//! - `a_tier_2_path_is_refused`
//! - `an_administrator_aborts_a_job_before_activation`
//! - `the_broker_binary_refuses_to_start_as_another_uid`
//! - `a_cut_connection_reports_ambiguous_and_the_job_is_outcome_unknown` and
//!   `a_provider_timeout_reports_ambiguous_and_the_job_is_outcome_unknown`
//! - `defeat_run_without_the_rotate_check_a_non_administrator_starts_a_job`
//! - `defeat_run_a_broker_that_reports_a_lost_connection_as_failed_ends_the_job`
//! - `defeat_run_the_secret_scan_finds_a_planted_value`
//! - `activation_serves_the_new_bytes_and_a_refused_activation_serves_the_old`
//! - `a_daemon_killed_with_a_stage_in_flight_restarts_on_the_old_version_with_no_candidate`
//! - `a_daemon_killed_after_activation_restarts_on_the_new_version`
//! - `defeat_run_skipping_the_vault_flip_serves_the_old_bytes_after_activation`
//! - `defeat_run_a_candidate_in_a_log_line_is_found_by_the_secret_scan`
//! - Reconcile of an unknown outcome (`ccsd-m4-rotation-unknown-outcome-reconciliation`,
//!   wire type 112, `ccsd-ctl rotation reconcile`): the fixture provider also
//!   answers `INSPECT` and `SECRET` from the operation ids it acted on. See the
//!   `reconcile` section at the end of this file. The fixture's operation
//!   lookup is a fixture, not a claim that any real provider has one.

// The software seal is retired from every supported path (feature
// `ccsd-software-seal-retired`). This test starts `ccsd` on the software KEK
// with `--test-software-seal`, which only a `test-software-seal` build has.
#![cfg(feature = "test-software-seal")]

mod support;

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use support::LISTEN_WAIT;

use ccsd_core::audit::{Action as AuditAction, AuditRecord, OUTCOME_ALLOWED};
use ccsd_core::journal::Event;
use ccsd_protocol::{read_frame, write_frame, Frame, Message};

const OTHER: u32 = 4242;
const PATH: &str = "/db/app_rw";
const PROV: &str = "fixture-prov";
const OTHER_PROV: &str = "other-prov";
/// The planted secret the administrator imports. No process but core's vault
/// may ever hold it.
const SECRET: &str = "plantedRotationSecret-9Zq41x-do-not-leak";
/// The candidate the provider stages: the new root. It reaches core once, over
/// the socket from the broker, and only core's sealed vault holds it.
const CANDIDATE: &[u8] = b"CANDIDATE-SECRET-MARK-7f3a9c-0001";
const DESTINATION: &str = "127.0.0.1:5432";

fn me() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex16(s: &str) -> [u8; 16] {
    assert_eq!(s.len(), 32, "{s:?}");
    let mut out = [0u8; 16];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap();
    }
    out
}

fn private_dir() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

// ---- the fixture provider ---------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Ok,
    /// Reads the request and closes the connection with no reply. Nothing
    /// was created.
    Cut,
    /// Creates the candidate, then closes the connection with no reply.
    CutCreated,
}

/// How the provider answers an `INSPECT` or a `SECRET` lookup.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Insp {
    /// Answers from what it did.
    Ok,
    /// Answers `INSPECT` truthfully and `SECRET` with `NO`: a found candidate
    /// whose bytes the adapter cannot recover.
    NoBytes,
    /// Reads the request and says nothing until the broker gives up.
    Hang,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Canary {
    Pass,
    Fail,
    /// Reads the request and says nothing until the broker gives up.
    Hang,
}

#[derive(Clone, Copy)]
struct Behave {
    stage: Stage,
    canary: Canary,
    inspect: Insp,
}

struct Provider {
    addr: SocketAddr,
    seen: Arc<Mutex<Vec<String>>>,
    /// Operation id (hex) to the handle (hex) of what the provider did.
    acted: Arc<Mutex<BTreeMap<String, String>>>,
    stop: Arc<AtomicBool>,
}

impl Provider {
    fn start(b: Behave) -> Provider {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let acted = Arc::new(Mutex::new(BTreeMap::new()));
        let (s, st) = (Arc::clone(&seen), Arc::clone(&stop));
        let a = Arc::clone(&acted);
        std::thread::spawn(move || {
            while !st.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((conn, _)) => {
                        let s = Arc::clone(&s);
                        let st = Arc::clone(&st);
                        let a = Arc::clone(&a);
                        std::thread::spawn(move || serve(conn, b, &s, &a, &st));
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(10)),
                }
            }
        });
        Provider {
            addr,
            seen,
            acted,
            stop,
        }
    }

    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

impl Drop for Provider {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn serve(
    conn: std::net::TcpStream,
    b: Behave,
    seen: &Mutex<Vec<String>>,
    acted: &Mutex<BTreeMap<String, String>>,
    stop: &AtomicBool,
) {
    conn.set_nonblocking(false).unwrap();
    let mut line = String::new();
    let mut r = BufReader::new(conn.try_clone().unwrap());
    if r.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let line = line.trim().to_string();
    seen.lock().unwrap().push(line.clone());
    let mut w = conn;
    let parts: Vec<&str> = line.split(' ').collect();
    let hang = || {
        let until = Instant::now() + Duration::from_secs(5);
        while Instant::now() < until && !stop.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let reply = match parts[0] {
        "STAGE" => match b.stage {
            Stage::Ok => {
                acted
                    .lock()
                    .unwrap()
                    .insert(parts[2].to_string(), hex(CANDIDATE));
                format!("STAGED {}", hex(CANDIDATE))
            }
            Stage::Cut => return,
            Stage::CutCreated => {
                acted
                    .lock()
                    .unwrap()
                    .insert(parts[2].to_string(), hex(CANDIDATE));
                return;
            }
        },
        "INSPECT" => match b.inspect {
            Insp::Hang => {
                hang();
                return;
            }
            _ => match acted.lock().unwrap().get(parts[1]) {
                Some(h) => format!("ISSUED {h}"),
                None => "NONE".to_string(),
            },
        },
        "SECRET" => match (b.inspect, acted.lock().unwrap().get(parts[1])) {
            (Insp::Ok, Some(h)) => format!("SECRET {h}"),
            _ => "NO".to_string(),
        },
        "CANARY" => match b.canary {
            Canary::Pass => "PASS".to_string(),
            Canary::Fail => "FAIL".to_string(),
            Canary::Hang => {
                let until = Instant::now() + Duration::from_secs(5);
                while Instant::now() < until && !stop.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(20));
                }
                return;
            }
        },
        "RETIRE" => {
            acted
                .lock()
                .unwrap()
                .insert(parts[4].to_string(), hex(b"done"));
            "DONE".to_string()
        }
        _ => "FAIL".to_string(),
    };
    let _ = w.write_all(format!("{reply}\n").as_bytes());
}

// ---- processes --------------------------------------------------------------

struct Proc {
    child: Child,
    stderr: Arc<Mutex<String>>,
}

impl Proc {
    fn spawn(mut cmd: Command, ready: Option<&str>) -> Proc {
        let mut child = cmd
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn");
        let stderr = Arc::new(Mutex::new(String::new()));
        let (tx, rx) = std::sync::mpsc::channel();
        let mut reader = BufReader::new(child.stderr.take().unwrap());
        let sink = Arc::clone(&stderr);
        let wants_ready = ready.is_some();
        let ready = ready.map(str::to_string);
        std::thread::spawn(move || {
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                sink.lock().unwrap().push_str(&line);
                if ready.as_deref().is_some_and(|r| line.contains(r)) {
                    let _ = tx.send(());
                }
                line.clear();
            }
        });
        if wants_ready && rx.recv_timeout(LISTEN_WAIT).is_err() {
            let _ = child.kill();
            let _ = child.wait();
            panic!("did not start: {}", stderr.lock().unwrap());
        }
        Proc { child, stderr }
    }

    fn log(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn stop(&mut self) {
        // SAFETY: kill on the pid of our own child.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "a child did not stop");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn ctl_cmd(args: &[&str], stdin: &[u8]) -> Output {
    let mut child = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak())
        .args(args)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run ccsd-ctl");
    let mut input = child.stdin.take().unwrap();
    let _ = input.write_all(stdin);
    drop(input);
    child.wait_with_output().unwrap()
}

fn text(o: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

/// `name value` lines of one job, the first job of the output.
fn fields(out: &str) -> BTreeMap<String, String> {
    out.lines()
        .take_while(|l| !l.is_empty())
        .filter_map(|l| l.split_once(' '))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

// ---- the world --------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Policy {
    Rotate,
    AuthorizeOnly,
}

struct Opts {
    /// The one `--admin` of the final daemon.
    admin: u32,
    /// The UID core trusts as the broker of [`PROV`].
    broker_uid: u32,
    policy: Policy,
    tier: u8,
    /// The provider the secret is imported for.
    secret_provider: &'static str,
    /// The providers on `--rotation-provider`.
    rotation_providers: &'static [&'static str],
    defeat_policy: bool,
    defeat_flip: bool,
    defeat_log: bool,
    behave: Behave,
    /// Start the broker process, with these extra flags.
    broker: Option<&'static [&'static str]>,
}

impl Opts {
    fn default() -> Opts {
        Opts {
            admin: me(),
            broker_uid: me(),
            policy: Policy::Rotate,
            tier: 1,
            secret_provider: PROV,
            rotation_providers: &[PROV],
            defeat_policy: false,
            defeat_flip: false,
            defeat_log: false,
            behave: Behave {
                stage: Stage::Ok,
                canary: Canary::Pass,
                inspect: Insp::Ok,
            },
            broker: Some(&[]),
        }
    }
}

struct World {
    sock_dir: tempfile::TempDir,
    store: tempfile::TempDir,
    ccsd: Proc,
    broker: Option<Proc>,
    provider: Provider,
    store_id: [u8; 16],
    /// The daemon's arguments, to start it again over the same store.
    ccsd_args: Vec<String>,
    /// How the broker was started, if it was.
    broker_flags: Option<&'static [&'static str]>,
    /// What a refused import said, empty when it landed.
    import_err: String,
    /// Every output the tests saw, for the secret scan.
    seen_text: Mutex<Vec<String>>,
}

fn policy_json(id: &[u8; 16], policy: Policy) -> String {
    let actions = match policy {
        Policy::Rotate => "rotate",
        Policy::AuthorizeOnly => "authorize",
    };
    // The second rule lets this UID's session have PATH released to its
    // broker (action authorize, delivery ccsd-proxy), so a test can read what
    // is issued. It does not allow rotation.
    let issue = match policy {
        Policy::Rotate => format!(
            r#",{{"id":"issue","kind":"allow","actions":["authorize"],"uids":[{}],"paths":["{PATH}"],"tiers":[1],"max_local_lifetime_secs":60,"destinations":["{DESTINATION}"],"delivery_modes":["ccsd-proxy"]}}"#,
            me()
        ),
        Policy::AuthorizeOnly => String::new(),
    };
    format!(
        r#"{{"store_id":"{}","policy_epoch":1,"roster_epoch":1,"rules":[{{"id":"rot","kind":"allow","actions":["{actions}"],"uids":[{}],"paths":["{PATH}"],"tiers":[1]}}{issue}]}}"#,
        hex(id),
        me()
    )
}

fn ccsd_args(store: &Path, extra: &[String]) -> Vec<String> {
    let mut a = vec![
        "--allow-uid".to_string(),
        me().to_string(),
        "--allow-uid".to_string(),
        OTHER.to_string(),
        "--test-software-seal".to_string(),
        "--store".to_string(),
        store.join("s").display().to_string(),
    ];
    a.extend(extra.iter().cloned());
    a
}

fn spawn_broker(sock: &Path, provider: SocketAddr, flags: &[&str]) -> Proc {
    let mut cmd = Command::new(
        &*std::env::var("CARGO_BIN_EXE_ccsd-provider-broker")
            .unwrap()
            .leak(),
    );
    cmd.arg("--core-socket")
        .arg(sock)
        .arg("--broker-uid")
        .arg(me().to_string())
        .arg("--rotation-fixture-addr")
        .arg(provider.to_string())
        .arg("--poll-ms")
        .arg("50")
        .args(flags);
    let b = Proc::spawn(cmd, None);
    std::thread::sleep(Duration::from_millis(300));
    b
}

fn start_ccsd(sock: &Path, args: &[String]) -> Proc {
    let mut cmd = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak());
    cmd.arg("--socket").arg(sock).args(args);
    Proc::spawn(cmd, Some("listening on"))
}

impl World {
    fn socket(&self) -> PathBuf {
        self.sock_dir.path().join("core.sock")
    }

    fn new(o: Opts) -> World {
        let (sock_dir, store) = (private_dir(), private_dir());
        let sock = sock_dir.path().join("core.sock");
        // Phase one: this UID is the administrator, imports the secret and
        // applies the policy. Phase two is the daemon under test.
        let mut first = start_ccsd(
            &sock,
            &ccsd_args(
                store.path(),
                &["--create-store".into(), "--admin".into(), me().to_string()],
            ),
        );
        let line = first.log();
        let created = line
            .lines()
            .find(|l| l.contains("created store"))
            .unwrap_or_else(|| panic!("no created store line: {line}"));
        let store_id = unhex16(created.rsplit(' ').next().unwrap());
        let s = sock.to_str().unwrap();
        let pf = store.path().join("policy.json");
        std::fs::write(&pf, policy_json(&store_id, o.policy)).unwrap();
        let applied = ctl_cmd(
            &["--socket", s, "policy", "apply", pf.to_str().unwrap()],
            b"",
        );
        assert!(applied.status.success(), "{:?}", text(&applied));
        let imported = ctl_cmd(
            &[
                "--socket",
                s,
                "vault",
                "import",
                "--path",
                PATH,
                "--owner-uid",
                &me().to_string(),
                "--tier",
                &o.tier.to_string(),
                "--provider",
                o.secret_provider,
            ],
            format!("{SECRET}\n").as_bytes(),
        );
        let import_err = text(&imported).1;
        if o.tier != 2 {
            assert!(imported.status.success(), "{:?}", text(&imported));
        }
        first.stop();

        let mut extra = vec![
            "--store-id".to_string(),
            hex(&store_id),
            "--admin".to_string(),
            o.admin.to_string(),
            "--pg-broker".to_string(),
            format!("{}={PROV}", o.broker_uid),
        ];
        if o.secret_provider != PROV || o.rotation_providers.contains(&OTHER_PROV) {
            extra.push("--pg-broker".into());
            extra.push(format!("{OTHER}={OTHER_PROV}"));
        }
        for p in o.rotation_providers {
            extra.push("--rotation-provider".into());
            extra.push((*p).to_string());
        }
        if o.defeat_policy {
            extra.push("--test-defeat-rotation-policy".into());
        }
        if o.defeat_flip {
            extra.push("--test-defeat-rotation-vault-flip".into());
        }
        if o.defeat_log {
            extra.push("--test-defeat-rotation-log".into());
        }
        let args = ccsd_args(store.path(), &extra);
        let ccsd = start_ccsd(&sock, &args);
        let provider = Provider::start(o.behave);
        let broker = o
            .broker
            .map(|flags| spawn_broker(&sock, provider.addr, flags));
        World {
            ccsd_args: args,
            broker_flags: o.broker,
            sock_dir,
            store,
            ccsd,
            broker,
            provider,
            store_id,
            import_err: if o.tier == 2 {
                import_err
            } else {
                String::new()
            },
            seen_text: Mutex::new(Vec::new()),
        }
    }

    fn ctl(&self, args: &[&str]) -> Output {
        let sock = self.socket();
        let mut full = vec!["--socket", sock.to_str().unwrap()];
        full.extend_from_slice(args);
        let o = ctl_cmd(&full, b"");
        let (out, err) = text(&o);
        let mut seen = self.seen_text.lock().unwrap();
        seen.push(out);
        seen.push(err);
        o
    }

    fn start_job(&self) -> (String, BTreeMap<String, String>) {
        let o = self.ctl(&[
            "rotation",
            "start",
            PATH,
            "--deadline-secs",
            "600",
            "--overlap-secs",
            "3600",
        ]);
        let (out, err) = text(&o);
        assert!(o.status.success(), "rotation start: {out}{err}");
        let f = fields(&out);
        (f["job"].clone(), f)
    }

    fn advance(&self, job: &str, step: &str) -> BTreeMap<String, String> {
        let o = self.ctl(&["rotation", "advance", job, step]);
        let (out, err) = text(&o);
        assert!(o.status.success(), "rotation advance {step}: {out}{err}");
        fields(&out)
    }

    fn show(&self, job: &str) -> BTreeMap<String, String> {
        let o = self.ctl(&["rotation", "show", job]);
        let (out, err) = text(&o);
        assert!(o.status.success(), "rotation show: {out}{err}");
        fields(&out)
    }

    /// Polls `rotation show` until `done` holds, or panics with the last view.
    fn wait(
        &self,
        job: &str,
        what: &str,
        done: impl Fn(&BTreeMap<String, String>) -> bool,
    ) -> BTreeMap<String, String> {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let f = self.show(job);
            if done(&f) {
                return f;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}: {f:?}\nbroker: {}",
                self.broker.as_ref().map(Proc::log).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn journal_steps(&self) -> Vec<(u32, u8, u8)> {
        let mut out = Vec::new();
        ccsd_core::journal::replay_readonly(&self.store.path().join("s/journal.log"), |e, _| {
            if let Event::RotationStep {
                actor_uid,
                intent,
                state,
                ..
            } = e
            {
                out.push((*actor_uid, *intent, *state));
            }
            Ok(())
        })
        .unwrap();
        out
    }

    /// Every audit record of `RotationStep`, with the chain checked: each
    /// record names the hash of the one before it.
    fn audit_rotation(&self) -> Vec<AuditRecord> {
        let mut all = Vec::new();
        ccsd_core::journal::replay_readonly(&self.store.path().join("s/journal.log"), |_, a| {
            if let Some(sa) = a {
                all.push((AuditRecord::decode(&sa.bytes).unwrap(), sa.hash()));
            }
            Ok(())
        })
        .unwrap();
        // A restart begins a new incarnation, so the chain is checked inside one.
        for w in all.windows(2) {
            if (w[0].0.incarnation, w[0].0.stream_epoch)
                == (w[1].0.incarnation, w[1].0.stream_epoch)
            {
                assert_eq!(w[1].0.prev_hash, w[0].1, "the audit chain is broken");
                assert_eq!(w[1].0.sequence, w[0].0.sequence + 1);
            }
        }
        all.into_iter()
            .map(|(r, _)| r)
            .filter(|r| r.action == AuditAction::RotationStep as u8)
            .collect()
    }

    /// A raw request as this process, whose UID core sees.
    fn call(&self, message: Message) -> Message {
        let mut s = UnixStream::connect(self.socket()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(300))).unwrap();
        write_frame(
            &mut s,
            &Frame {
                request_id: [9; 16],
                message,
            },
        )
        .unwrap();
        read_frame(&mut s).unwrap().message
    }

    /// What a broker is issued for [`PATH`] now: the version and the bytes.
    /// A new session is bound by `ccsd-ctl session bind` and released by a
    /// raw `ReleaseToBroker` from this process, whose UID is the broker UID.
    fn issued(&self) -> (u64, Vec<u8>) {
        let digest = format!("sha256:{}", hex(&[7u8; 32]));
        let o = self.ctl(&[
            "session",
            "bind",
            "--workload",
            "rotation-test",
            "--uid",
            &me().to_string(),
            "--path",
            PATH,
            "--destination",
            DESTINATION,
            "--digest",
            &digest,
        ]);
        let (out, err) = text(&o);
        assert!(o.status.success(), "session bind: {out}{err}");
        let words: Vec<&str> = out.split_whitespace().collect();
        let [_, s, _, i] = words.as_slice() else {
            panic!("unexpected bind output {out:?}")
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        match self.call(Message::ReleaseToBroker {
            session_id: unhex16(s),
            path: PATH.into(),
            scopes: Vec::new(),
            destination: Some(DESTINATION.into()),
            incarnation_id: unhex16(i),
            observed_at: now,
        }) {
            Message::BrokerRelease {
                version, secret, ..
            } => (version, secret),
            other => panic!("release refused: {other:?}"),
        }
    }

    /// Kills the daemon with `SIGKILL`, starts it again over the same store
    /// and confirms the reconcile a crash requires. The broker (which keeps
    /// polling) is not touched.
    fn kill_and_restart(&mut self) {
        // SAFETY: kill on the pid of our own child.
        unsafe { libc::kill(self.ccsd.pid() as i32, libc::SIGKILL) };
        let _ = self.ccsd.child.wait();
        // A killed daemon leaves its socket file behind.
        let _ = std::fs::remove_file(self.socket());
        let mut args = self.ccsd_args.clone();
        args.push("--responder".into());
        args.push(me().to_string());
        self.ccsd = start_ccsd(&self.socket(), &args);
        match self.call(Message::ConfirmReconcile) {
            Message::ControlOk => {}
            other => panic!("reconcile refused: {other:?}"),
        }
    }

    fn start_broker(&mut self) {
        let flags = self.broker_flags.unwrap_or(&[]);
        self.broker = Some(spawn_broker(&self.socket(), self.provider.addr, flags));
    }

    /// What holds `needle` now: store and socket files, argv and environment of
    /// the live processes, logs and every ctl output.
    fn holders(&self, needle: &[u8]) -> Vec<String> {
        let mut texts = self.seen_text.lock().unwrap().clone();
        texts.push(self.ccsd.log());
        if let Some(b) = &self.broker {
            texts.push(b.log());
        }
        let mut pids = vec![("ccsd", self.ccsd.pid())];
        if let Some(b) = &self.broker {
            pids.push(("broker", b.pid()));
        }
        holders_of(
            &[self.store.path(), self.sock_dir.path()],
            &texts,
            &pids,
            needle,
        )
    }
}

fn holders_of(
    dirs: &[&Path],
    texts: &[String],
    pids: &[(&str, u32)],
    needle: &[u8],
) -> Vec<String> {
    let has = |b: &[u8]| b.windows(needle.len()).any(|w| w == needle);
    let mut out = Vec::new();
    let mut stack: Vec<PathBuf> = dirs.iter().map(|d| d.to_path_buf()).collect();
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            let Ok(meta) = std::fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.is_dir() {
                stack.push(p);
            } else if meta.is_file() && std::fs::read(&p).is_ok_and(|b| has(&b)) {
                out.push(p.display().to_string());
            }
        }
    }
    for (i, t) in texts.iter().enumerate() {
        if has(t.as_bytes()) {
            out.push(format!("text {i}"));
        }
    }
    for (name, pid) in pids {
        for part in ["cmdline", "environ"] {
            let mut buf = Vec::new();
            if let Ok(mut f) = std::fs::File::open(format!("/proc/{pid}/{part}")) {
                let _ = f.read_to_end(&mut buf);
            }
            if has(&buf) {
                out.push(format!("{name} {part}"));
            }
        }
    }
    out
}

// ---- the tests --------------------------------------------------------------

#[test]
fn a_secret_rotates_through_every_step_with_the_real_binaries() {
    let w = World::new(Opts::default());
    let (job, f) = w.start_job();
    for (k, v) in [
        ("state", "requested"),
        ("old_version", "1"),
        ("new_version", "2"),
        ("activated", "false"),
        ("rotated", "false"),
        ("cleanup_unconfirmed", "false"),
        ("provider_status", "none"),
        ("in_flight", "none"),
        ("candidate", "none"),
        ("path", PATH),
        ("provider", PROV),
    ] {
        assert_eq!(f[k], v, "start: {k} in {f:?}");
    }

    // Stage: core journals the intent, the broker polls it, calls the provider
    // and reports the digest of the handle.
    assert_eq!(w.advance(&job, "stage")["in_flight"], "stage");
    let f = w.wait(&job, "staged", |f| {
        f["state"] == "staged" && f["in_flight"] == "none"
    });
    assert_ne!(f["candidate"], "none");
    assert!(f["candidate"].ends_with("..."), "{f:?}");
    assert_eq!(f["activated"], "false");
    assert_eq!(f["old_version"], "1");

    assert_eq!(w.advance(&job, "canary")["in_flight"], "canary");
    let f = w.wait(&job, "canary_passed", |f| f["state"] == "canary_passed");
    assert_eq!(f["activated"], "false");

    // Activate is core's own step: no provider call.
    let f = w.advance(&job, "activate");
    assert_eq!(f["state"], "active");
    assert_eq!(f["activated"], "true");
    assert_eq!(f["rotated"], "false");

    assert_eq!(w.advance(&job, "retire")["state"], "retiring");
    let f = w.wait(&job, "complete", |f| f["state"] == "complete");
    assert_eq!(f["rotated"], "true");
    assert_eq!(f["activated"], "true");
    assert_eq!(f["provider_status"], "confirmed");
    assert_eq!(f["cleanup_unconfirmed"], "false");

    // `show` with no job lists it.
    let listed = w.ctl(&["rotation", "show"]);
    assert!(text(&listed).0.contains(&format!("job {job}")));

    // The provider saw exactly the order the job asked for.
    let seen = w.provider.seen();
    let kinds: Vec<&str> = seen.iter().map(|l| l.split(' ').next().unwrap()).collect();
    assert_eq!(kinds, ["STAGE", "CANARY", "RETIRE"], "{seen:?}");
    assert!(seen[2].contains(" old "), "{seen:?}");
    assert!(seen.iter().all(|l| l.contains(&job)), "{seen:?}");

    // The journal: every transition, in order, under the right actor.
    let steps = w.journal_steps();
    let states: Vec<(u8, u8)> = steps.iter().map(|s| (s.1, s.2)).collect();
    assert_eq!(
        states,
        [
            (0, 1), // requested
            (1, 1), // stage intent
            (0, 2), // staged
            (2, 2), // canary intent
            (0, 3), // canary_passed
            (0, 4), // active
            (4, 5), // retire intent, retiring
            (0, 6), // complete
        ],
        "{steps:?}"
    );
    assert!(steps.iter().all(|s| s.0 == me()));
    // The audit chain holds one allowed record per transition.
    let audit = w.audit_rotation();
    assert_eq!(audit.len(), 8, "{audit:?}");
    assert!(audit.iter().all(|r| r.outcome == OUTCOME_ALLOWED));
    assert!(audit.iter().all(|r| r.detail != [0; 32]));

    // No secret anywhere: not the planted value, not the provider's handle.
    for needle in [SECRET.as_bytes(), CANDIDATE, hex(CANDIDATE).as_bytes()] {
        let found = w.holders(needle);
        assert!(found.is_empty(), "a secret is in {found:?}");
    }
    let _ = w.store_id;
}

#[test]
fn a_failed_canary_leaves_the_old_version_active_and_the_candidate_is_retired() {
    let mut o = Opts::default();
    o.behave.canary = Canary::Fail;
    let w = World::new(o);
    let (job, _) = w.start_job();
    w.advance(&job, "stage");
    w.wait(&job, "staged", |f| {
        f["state"] == "staged" && f["in_flight"] == "none"
    });
    w.advance(&job, "canary");
    // The job fails, the old version stays active, and the broker retires the
    // candidate when core orders the cleanup.
    let f = w.wait(&job, "cleanup", |f| {
        f["state"] == "failed" && f["cleanup_unconfirmed"] == "false"
    });
    assert_eq!(f["activated"], "false");
    assert_eq!(f["rotated"], "false");
    assert_eq!(f["failed_from"], "staged");
    assert_eq!(f["provider_status"], "confirmed");
    let seen = w.provider.seen();
    assert!(
        seen.iter()
            .any(|l| l.starts_with("RETIRE") && l.contains(" cand ")),
        "{seen:?}"
    );
    assert!(!seen.iter().any(|l| l.contains(" old ")), "{seen:?}");
    // A failed job cannot be advanced.
    let o = w.ctl(&["rotation", "advance", &job, "activate"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(text(&o).1.contains("BadState"), "{:?}", text(&o));
}

/// Core in which `OTHER` is the only administrator, so this UID is not one.
/// Returns an error when the start was not refused, or changed anything.
fn unauthorized_actor(defeat: bool) -> Result<(), String> {
    let mut o = Opts::default();
    o.admin = OTHER;
    o.broker = None;
    o.defeat_policy = defeat;
    let w = World::new(o);
    let r = w.ctl(&[
        "rotation",
        "start",
        PATH,
        "--deadline-secs",
        "600",
        "--overlap-secs",
        "3600",
    ]);
    let (out, err) = text(&r);
    if r.status.success() {
        return Err(format!("a non-administrator started a job: {out}"));
    }
    if !err.contains("Unauthorized") || !err.contains("nothing changed") {
        return Err(format!("the refusal is not named: {err}"));
    }
    if !w.journal_steps().is_empty() {
        return Err("a refused start changed the journal".into());
    }
    let refused = w
        .audit_rotation()
        .iter()
        .any(|r| r.principal_uid == me() && r.outcome != OUTCOME_ALLOWED);
    if !refused {
        return Err("the refusal was not audited".into());
    }
    // A non-administrator cannot read jobs either.
    let shown = w.ctl(&["rotation", "show"]);
    if shown.status.success() {
        return Err("a non-administrator listed jobs".into());
    }
    Ok(())
}

#[test]
fn a_non_administrator_is_refused_and_starts_nothing() {
    unauthorized_actor(false).unwrap();
}

#[test]
fn defeat_run_without_the_rotate_check_a_non_administrator_starts_a_job() {
    // The daemon skips the check on RotationStart: the same caller starts a
    // job, so the refusal test above would fail.
    let e = unauthorized_actor(true).unwrap_err();
    assert!(e.contains("a non-administrator started a job"), "{e}");
}

#[test]
fn an_authorize_only_policy_has_no_rotate_rule() {
    let mut o = Opts::default();
    o.policy = Policy::AuthorizeOnly;
    o.broker = None;
    let w = World::new(o);
    // This UID is an administrator. Policy has no Rotate rule for it.
    let r = w.ctl(&[
        "rotation",
        "start",
        PATH,
        "--deadline-secs",
        "600",
        "--overlap-secs",
        "3600",
    ]);
    let (out, err) = text(&r);
    assert_eq!(r.status.code(), Some(1), "{out}{err}");
    assert!(
        err.contains("Policy(") && err.contains("nothing changed"),
        "{err}"
    );
    assert!(w.journal_steps().is_empty());
    let audit = w.audit_rotation();
    assert!(
        audit.iter().any(|r| r.outcome != OUTCOME_ALLOWED),
        "{audit:?}"
    );
    assert!(audit.iter().all(|r| r.outcome != OUTCOME_ALLOWED));
}

#[test]
fn a_second_job_for_one_path_is_refused() {
    let mut o = Opts::default();
    o.broker = None;
    let w = World::new(o);
    let (job, _) = w.start_job();
    let r = w.ctl(&[
        "rotation",
        "start",
        PATH,
        "--deadline-secs",
        "600",
        "--overlap-secs",
        "3600",
    ]);
    assert_eq!(r.status.code(), Some(1));
    assert!(text(&r).1.contains("ConcurrentRotation"), "{:?}", text(&r));
    // One job, unchanged.
    let listed = text(&w.ctl(&["rotation", "show"])).0;
    assert_eq!(
        listed.matches("\njob ").count() + usize::from(listed.starts_with("job ")),
        1,
        "{listed}"
    );
    assert_eq!(w.show(&job)["state"], "requested");
    assert_eq!(w.journal_steps().len(), 1);
}

#[test]
fn a_report_or_a_poll_from_a_uid_that_is_not_the_broker_changes_nothing() {
    // Core trusts OTHER as the broker of the provider. No broker runs, and
    // this UID is the administrator, not the broker.
    let mut o = Opts::default();
    o.broker_uid = OTHER;
    o.broker = None;
    let w = World::new(o);
    let (job, _) = w.start_job();
    assert_eq!(w.advance(&job, "stage")["in_flight"], "stage");
    let before = w.journal_steps();
    let id = unhex16(&job);
    let refused = |m: Message| match m {
        Message::RuntimeRefused { reason, .. } => reason,
        other => panic!("expected a refusal, got {other:?}"),
    };
    assert_eq!(
        refused(w.call(Message::RotationOrdersRequest)),
        "Unauthorized"
    );
    assert_eq!(
        refused(w.call(Message::RotationReport {
            job_id: id,
            kind: ccsd_protocol::rotation_wire::ROTATION_REPORT_STAGED,
            candidate: [7; 32],
            outcome: 0,
        })),
        "Unauthorized"
    );
    assert_eq!(w.journal_steps(), before);
    let f = w.show(&job);
    assert_eq!(f["state"], "requested");
    assert_eq!(f["in_flight"], "stage");
    assert_eq!(f["candidate"], "none");
}

#[test]
fn a_provider_that_is_not_on_the_rotation_flag_is_unsupported() {
    // The secret is held for PROV, and only OTHER_PROV is on the flag.
    let mut o = Opts::default();
    o.rotation_providers = &[OTHER_PROV];
    o.broker = None;
    let w = World::new(o);
    let r = w.ctl(&[
        "rotation",
        "start",
        PATH,
        "--deadline-secs",
        "600",
        "--overlap-secs",
        "3600",
    ]);
    assert_eq!(r.status.code(), Some(1));
    assert!(
        text(&r).1.contains("Rotation(Unsupported)"),
        "{:?}",
        text(&r)
    );
    assert!(w.journal_steps().is_empty());
}

#[test]
fn the_daemon_refuses_an_unknown_rotation_provider_at_start() {
    let (sock_dir, store) = (private_dir(), private_dir());
    let run = |extra: &[&str]| {
        let mut args = vec![
            "--socket".to_string(),
            sock_dir.path().join("core.sock").display().to_string(),
            "--allow-uid".to_string(),
            me().to_string(),
            "--test-software-seal".to_string(),
            "--store".to_string(),
            store.path().join("s").display().to_string(),
            "--create-store".to_string(),
        ];
        args.extend(extra.iter().map(|s| s.to_string()));
        Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak())
            .args(args)
            .env_clear()
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    let o = run(&[
        "--pg-broker",
        &format!("{}={PROV}", me()),
        "--rotation-provider",
        "nobody",
    ]);
    assert_eq!(o.status.code(), Some(2), "{:?}", text(&o));
    let err = text(&o).1;
    assert!(
        err.contains("--rotation-provider") && err.contains("nobody"),
        "{err}"
    );
    // No store was created by the refused start.
    assert!(!store.path().join("s").exists());
    // Without a store the flag has nothing to fill.
    let o = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak())
        .args([
            "--socket",
            "/nonexistent/x.sock",
            "--allow-uid",
            &me().to_string(),
            "--rotation-provider",
            PROV,
        ])
        .env_clear()
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(2));
    assert!(text(&o).1.contains("needs --store"), "{:?}", text(&o));
}

#[test]
fn a_tier_2_secret_cannot_exist_to_be_rotated() {
    // `vault import` refuses Tier 2, so no Tier 2 path can be in the vault of
    // a daemon built from these flags. A rotation of that path finds no
    // secret. The runtime's own Tier 2 refusal (`TierNotSupported`) is proven
    // in `rotation_tests.rs`, not through the binaries.
    let mut o = Opts::default();
    o.tier = 2;
    o.broker = None;
    let w = World::new(o);
    assert!(w.import_err.contains("UnsupportedTier"), "{}", w.import_err);
    let r = w.ctl(&[
        "rotation",
        "start",
        PATH,
        "--deadline-secs",
        "600",
        "--overlap-secs",
        "3600",
    ]);
    assert_eq!(r.status.code(), Some(1));
    assert!(text(&r).1.contains("NoSuchSecret"), "{:?}", text(&r));
    assert!(w.journal_steps().is_empty());
}

#[test]
fn an_administrator_aborts_a_job_before_activation() {
    let mut o = Opts::default();
    o.broker = None;
    let w = World::new(o);
    let (job, _) = w.start_job();
    let o = w.ctl(&["rotation", "abort", &job]);
    let f = fields(&text(&o).0);
    assert!(o.status.success(), "{:?}", text(&o));
    assert_eq!(f["state"], "failed");
    assert_eq!(f["failed_from"], "requested");
    assert_eq!(f["activated"], "false");
    // Aborting again, or advancing, is refused by name and changes nothing.
    let again = w.ctl(&["rotation", "abort", &job]);
    assert_eq!(again.status.code(), Some(1));
    assert!(
        text(&again).1.contains("NotAbortable"),
        "{:?}",
        text(&again)
    );
    let adv = w.ctl(&["rotation", "advance", &job, "stage"]);
    assert_eq!(adv.status.code(), Some(1));
    assert_eq!(w.journal_steps().len(), 2);
    // A new job for the path may start now that the first is terminal.
    assert!(w
        .ctl(&[
            "rotation",
            "start",
            PATH,
            "--deadline-secs",
            "600",
            "--overlap-secs",
            "3600"
        ])
        .status
        .success());
}

#[test]
fn the_ctl_refuses_a_bad_command_line_before_it_asks_core() {
    let sock = "/nonexistent/core.sock";
    for args in [
        vec!["rotation", "start", PATH],
        vec!["rotation", "start", PATH, "--deadline-secs", "soon"],
        vec!["rotation", "advance", "00", "stage"],
        vec![
            "rotation",
            "advance",
            "00000000000000000000000000000000",
            "rotate",
        ],
        vec!["rotation", "abort"],
        vec!["rotation", "show", "xyz"],
        vec!["rotation", "frobnicate"],
    ] {
        let mut full = vec!["--socket", sock];
        full.extend(args.iter().copied());
        let o = ctl_cmd(&full, b"");
        assert_eq!(o.status.code(), Some(2), "{args:?}: {:?}", text(&o));
    }
}

#[test]
fn the_broker_binary_refuses_to_start_as_another_uid() {
    let sock_dir = private_dir();
    let o = Command::new(
        &*std::env::var("CARGO_BIN_EXE_ccsd-provider-broker")
            .unwrap()
            .leak(),
    )
    .args([
        "--core-socket",
        sock_dir.path().join("core.sock").to_str().unwrap(),
        "--broker-uid",
        &OTHER.to_string(),
        "--rotation-fixture-addr",
        "127.0.0.1:9",
    ])
    .env_clear()
    .output()
    .unwrap();
    assert_eq!(o.status.code(), Some(2), "{:?}", text(&o));
    assert!(text(&o).1.contains(&OTHER.to_string()), "{:?}", text(&o));
}

/// A stage whose connection is cut, or a canary the provider never answers.
/// The job must end `outcome_unknown`, never `failed`.
fn ambiguous_outcome(
    _defeat: bool,
    behave: Behave,
    flags: &'static [&'static str],
    to_canary: bool,
) -> Result<(), String> {
    let mut o = Opts::default();
    o.behave = behave;
    o.broker = Some(flags);
    let w = World::new(o);
    let (job, _) = w.start_job();
    w.advance(&job, "stage");
    let settled = |f: &BTreeMap<String, String>| {
        f["in_flight"] == "none" && f["state"] != "requested"
            || f["state"] == "failed"
            || f["state"] == "outcome_unknown"
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut f;
    if to_canary {
        loop {
            f = w.show(&job);
            if f["state"] == "staged" && f["in_flight"] == "none" {
                break;
            }
            if Instant::now() > deadline {
                return Err(format!("stage never settled: {f:?}"));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        w.advance(&job, "canary");
    }
    loop {
        f = w.show(&job);
        if settled(&f) && f["in_flight"] == "none" && (!to_canary || f["state"] != "staged") {
            break;
        }
        if Instant::now() > deadline {
            return Err(format!("the job never settled: {f:?}"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if f["state"] != "outcome_unknown" {
        return Err(format!(
            "a lost connection did not end the job outcome_unknown: {f:?}"
        ));
    }
    if f["activated"] != "false" || f["rotated"] != "false" {
        return Err(format!("an unknown outcome activated or rotated: {f:?}"));
    }
    // Nothing retried it: one provider call for the step, and the job stays.
    std::thread::sleep(Duration::from_millis(400));
    let again = w.show(&job);
    if again["state"] != "outcome_unknown" {
        return Err(format!("the unknown outcome changed by itself: {again:?}"));
    }
    let calls = w
        .provider
        .seen()
        .iter()
        .filter(|l| l.starts_with(if to_canary { "CANARY" } else { "STAGE" }))
        .count();
    if calls != 1 {
        return Err(format!("the provider call was retried: {calls}"));
    }
    Ok(())
}

const CUT_STAGE: Behave = Behave {
    stage: Stage::Cut,
    canary: Canary::Pass,
    inspect: Insp::Ok,
};

#[test]
fn a_cut_connection_reports_ambiguous_and_the_job_is_outcome_unknown() {
    ambiguous_outcome(false, CUT_STAGE, &[], false).unwrap();
}

#[test]
fn a_provider_timeout_reports_ambiguous_and_the_job_is_outcome_unknown() {
    let hang = Behave {
        stage: Stage::Ok,
        canary: Canary::Hang,
        inspect: Insp::Ok,
    };
    ambiguous_outcome(false, hang, &["--provider-timeout-ms", "300"], true).unwrap();
}

#[test]
fn defeat_run_a_broker_that_reports_a_lost_connection_as_failed_ends_the_job() {
    // The broker reports the cut as Failed: the job ends `failed`, so the
    // ambiguous-outcome tests above would fail.
    let e =
        ambiguous_outcome(true, CUT_STAGE, &["--test-defeat-ambiguous-report"], false).unwrap_err();
    assert!(e.contains("did not end the job outcome_unknown"), "{e}");
    assert!(e.contains("failed"), "{e}");
}

#[test]
fn defeat_run_the_secret_scan_finds_a_planted_value() {
    let mut o = Opts::default();
    o.broker = None;
    let w = World::new(o);
    assert!(w.holders(SECRET.as_bytes()).is_empty());
    // Planted in a store file, a log line and a ctl output, the scan finds each.
    let planted = w.store.path().join("s/planted");
    std::fs::write(&planted, format!("x{SECRET}x")).unwrap();
    w.seen_text.lock().unwrap().push(format!("shown {SECRET}"));
    let found = w.holders(SECRET.as_bytes());
    assert!(found.contains(&planted.display().to_string()), "{found:?}");
    assert!(found.iter().any(|f| f.starts_with("text ")), "{found:?}");
    // And in the argv of a live process.
    let mut child = Command::new("sh")
        .arg("-c")
        .arg("sleep 30")
        .arg(SECRET)
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let hit = holders_of(&[], &[], &[("sleep", child.id())], SECRET.as_bytes());
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(hit, ["sleep cmdline"]);
}

// ---- candidate activation (ccsd-m4-rotation-candidate-activation) -------------

/// Drives a job to `canary_passed`.
fn to_canary_passed(w: &World, job: &str) {
    w.advance(job, "stage");
    w.wait(job, "staged", |f| {
        f["state"] == "staged" && f["in_flight"] == "none"
    });
    w.advance(job, "canary");
    w.wait(job, "canary_passed", |f| f["state"] == "canary_passed");
}

/// Everything the activation tests check about what is issued, as an error
/// naming the first thing wrong, so a defeat run can show the check fails.
fn issuance_follows_activation(w: &World) -> Result<String, String> {
    let (job, f) = w.start_job();
    if f["issued_version"] != "1" {
        return Err(format!("a new job issues version 1: {f:?}"));
    }
    let (v, b) = w.issued();
    if (v, b.as_slice()) != (1, SECRET.as_bytes()) {
        return Err(format!("before staging, version {v} is issued"));
    }
    to_canary_passed(w, &job);
    // Staged and canaried: the candidate is sealed in core and never issued.
    let f = w.show(&job);
    if f["issued_version"] != "1" || f["old_retiring"] != "false" {
        return Err(format!("a candidate changed what is issued: {f:?}"));
    }
    let (v, b) = w.issued();
    if (v, b.as_slice()) != (1, SECRET.as_bytes()) {
        return Err(format!("a staged candidate was issued: version {v}"));
    }
    let f = w.advance(&job, "activate");
    if f["state"] != "active" || f["issued_version"] != "2" || f["old_retiring"] != "true" {
        return Err(format!("the view after activation: {f:?}"));
    }
    let (v, b) = w.issued();
    if b != CANDIDATE {
        return Err(format!(
            "the old bytes are still issued after activation (version {v})"
        ));
    }
    if v != 2 {
        return Err(format!("the new bytes are issued as version {v}"));
    }
    Ok(job)
}

#[test]
fn activation_serves_the_new_bytes_and_a_refused_activation_serves_the_old() {
    let w = World::new(Opts::default());
    let job = issuance_follows_activation(&w).unwrap();
    // Retire: the old key is erased only once the provider confirms.
    w.advance(&job, "retire");
    let f = w.wait(&job, "complete", |f| f["state"] == "complete");
    assert_eq!(
        (f["issued_version"].as_str(), f["old_retiring"].as_str()),
        ("2", "false")
    );
    let (v, b) = w.issued();
    assert_eq!((v, b.as_slice()), (2, CANDIDATE));
    // The candidate is nowhere in clear: not in argv, environment, store files
    // (the vault holds it sealed), the journal, the audit chain, a log or an
    // output.
    for needle in [CANDIDATE, hex(CANDIDATE).as_bytes(), SECRET.as_bytes()] {
        let found = w.holders(needle);
        assert!(found.is_empty(), "a secret is in {found:?}");
    }

    // An activate that core refuses leaves the old bytes served.
    let w = World::new(Opts::default());
    let (job, _) = w.start_job();
    w.advance(&job, "stage");
    w.wait(&job, "staged", |f| {
        f["state"] == "staged" && f["in_flight"] == "none"
    });
    let o = w.ctl(&["rotation", "advance", &job, "activate"]);
    assert!(
        !o.status.success(),
        "activate before the canary was allowed"
    );
    assert_eq!(w.show(&job)["issued_version"], "1");
    let (v, b) = w.issued();
    assert_eq!((v, b.as_slice()), (1, SECRET.as_bytes()));
}

#[test]
fn a_daemon_killed_with_a_stage_in_flight_restarts_on_the_old_version_with_no_candidate() {
    let mut o = Opts::default();
    o.broker = None;
    let mut w = World::new(o);
    let (job, _) = w.start_job();
    // The intent is durable, no broker ever reports, and the daemon is killed.
    assert_eq!(w.advance(&job, "stage")["in_flight"], "stage");
    w.kill_and_restart();
    let f = w.show(&job);
    assert_eq!(f["state"], "outcome_unknown", "{f:?}");
    assert_eq!(f["issued_version"], "1");
    let (v, b) = w.issued();
    assert_eq!((v, b.as_slice()), (1, SECRET.as_bytes()));
    // No candidate survived: a new job stages one (a leftover candidate would
    // make core refuse a second) and activates it.
    let o = w.ctl(&["rotation", "abort", &job]);
    assert!(o.status.success(), "{:?}", text(&o));
    w.broker_flags = Some(&[]);
    w.start_broker();
    let (job2, _) = w.start_job();
    to_canary_passed(&w, &job2);
    w.advance(&job2, "activate");
    let (v, b) = w.issued();
    assert_eq!((v, b.as_slice()), (2, CANDIDATE));
    assert!(w.holders(CANDIDATE).is_empty());
}

#[test]
fn a_daemon_killed_after_activation_restarts_on_the_new_version() {
    let mut w = World::new(Opts::default());
    let (job, _) = w.start_job();
    to_canary_passed(&w, &job);
    // Killed before the activation record: still the old version.
    w.kill_and_restart();
    let f = w.show(&job);
    assert_eq!(
        (f["state"].as_str(), f["issued_version"].as_str()),
        ("canary_passed", "1")
    );
    let (v, b) = w.issued();
    assert_eq!((v, b.as_slice()), (1, SECRET.as_bytes()));
    // Killed after it: the new version, and the old key is kept as retiring.
    w.advance(&job, "activate");
    w.kill_and_restart();
    let f = w.show(&job);
    assert_eq!(f["state"], "active", "{f:?}");
    assert_eq!(
        (f["issued_version"].as_str(), f["old_retiring"].as_str()),
        ("2", "true")
    );
    let (v, b) = w.issued();
    assert_eq!((v, b.as_slice()), (2, CANDIDATE));
}

#[test]
fn defeat_run_skipping_the_vault_flip_serves_the_old_bytes_after_activation() {
    let mut o = Opts::default();
    o.defeat_flip = true;
    let w = World::new(o);
    let e = issuance_follows_activation(&w).unwrap_err();
    assert!(e.contains("the old bytes are still issued"), "{e}");
}

#[test]
fn defeat_run_a_candidate_in_a_log_line_is_found_by_the_secret_scan() {
    let mut o = Opts::default();
    o.defeat_log = true;
    let w = World::new(o);
    let (job, _) = w.start_job();
    w.advance(&job, "stage");
    w.wait(&job, "staged", |f| {
        f["state"] == "staged" && f["in_flight"] == "none"
    });
    let found = w.holders(CANDIDATE);
    assert!(found.iter().any(|f| f.starts_with("text ")), "{found:?}");
}

// ---- reconcile of an unknown outcome -----------------------------------------

const CUT_CREATED: Behave = Behave {
    stage: Stage::CutCreated,
    canary: Canary::Pass,
    inspect: Insp::Ok,
};

fn with_behave(b: Behave, flags: &'static [&'static str]) -> World {
    let mut o = Opts::default();
    o.behave = b;
    o.broker = Some(flags);
    World::new(o)
}

impl World {
    /// Starts a job and stages it until the (lost) reply leaves it unknown.
    fn unknown_stage(&self) -> String {
        let (job, _) = self.start_job();
        self.advance(&job, "stage");
        let f = self.wait(&job, "outcome_unknown", |f| {
            f["state"] == "outcome_unknown" && f["in_flight"] == "none"
        });
        assert_eq!(
            f["cleanup_unconfirmed"], "true",
            "a candidate may exist: {f:?}"
        );
        assert_eq!(f["candidate"], "none");
        job
    }

    fn reconcile(&self, job: &str) -> BTreeMap<String, String> {
        let o = self.ctl(&["rotation", "reconcile", job]);
        let (out, err) = text(&o);
        assert!(o.status.success(), "rotation reconcile: {out}{err}");
        fields(&out)
    }

    fn count(&self, prefix: &str) -> usize {
        self.provider
            .seen()
            .iter()
            .filter(|l| l.starts_with(prefix))
            .count()
    }

    /// The operation id of the newest journaled step with `intent`.
    fn intent_op(&self, intent: u8) -> [u8; 16] {
        let mut op = [0u8; 16];
        ccsd_core::journal::replay_readonly(&self.store.path().join("s/journal.log"), |e, _| {
            if let Event::RotationStep {
                intent: i,
                operation_id,
                ..
            } = e
            {
                if *i == intent {
                    op = *operation_id;
                }
            }
            Ok(())
        })
        .unwrap();
        op
    }
}

/// A stage whose reply was lost after the candidate was created: the reconcile
/// must find it and stage it. Returns the first thing wrong.
fn found_and_staged(flags: &'static [&'static str]) -> Result<(), String> {
    let w = with_behave(CUT_CREATED, flags);
    let job = w.unknown_stage();
    let r = w.reconcile(&job);
    if r["state"] != "outcome_unknown" || r["in_flight"] != "inspect" {
        return Err(format!("the reconcile did not order an inspect: {r:?}"));
    }
    let deadline = Instant::now() + Duration::from_secs(6);
    let f = loop {
        let f = w.show(&job);
        if f["state"] == "staged" {
            break f;
        }
        if Instant::now() > deadline {
            return Err(format!(
                "the orphan candidate was never found or staged: {f:?} (the provider created it: {})",
                w.provider.acted.lock().unwrap().len()
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    if f["candidate"] == "none" || f["cleanup_unconfirmed"] != "false" || f["activated"] != "false"
    {
        return Err(format!("the found candidate is not staged cleanly: {f:?}"));
    }
    // A staged candidate is the vault's own, not issued until activation.
    w.advance(&job, "canary");
    w.wait(&job, "canary_passed", |f| f["state"] == "canary_passed");
    w.advance(&job, "activate");
    let (v, b) = w.issued();
    if (v, b.as_slice()) != (2, CANDIDATE) {
        return Err(format!("the recovered candidate was not issued: {v}"));
    }
    if w.count("STAGE") != 1 {
        return Err(format!("the stage was repeated: {:?}", w.provider.seen()));
    }
    if !w.journal_steps().contains(&(me(), 5, 8)) {
        return Err("no inspect intent was journaled".into());
    }
    if !w.holders(CANDIDATE).is_empty() {
        return Err(format!("the candidate leaked: {:?}", w.holders(CANDIDATE)));
    }
    Ok(())
}

#[test]
fn a_stage_reply_lost_after_the_candidate_was_created_is_found_and_staged() {
    found_and_staged(&[]).unwrap();
}

#[test]
fn defeat_run_with_the_inspect_call_disabled_the_orphan_candidate_stays_live_and_unfound() {
    let e = found_and_staged(&["--test-defeat-no-inspect"]).unwrap_err();
    assert!(e.contains("never found or staged"), "{e}");
    // The provider holds the candidate and nothing in core knows its digest.
    assert!(e.contains("the provider created it: 1"), "{e}");
}

/// A stage the provider never created, and the stage is never repeated.
fn never_created_fails_cleanly(flags: &'static [&'static str]) -> Result<(), String> {
    let w = with_behave(CUT_STAGE, flags);
    let job = w.unknown_stage();
    w.reconcile(&job);
    let deadline = Instant::now() + Duration::from_secs(4);
    let f = loop {
        let f = w.show(&job);
        if f["state"] == "failed" {
            break f;
        }
        if Instant::now() > deadline {
            return Err(format!("the job did not fail: {f:?}"));
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    if f["failed_from"] != "outcome_unknown"
        || f["cleanup_unconfirmed"] != "false"
        || f["candidate"] != "none"
        || f["activated"] != "false"
    {
        return Err(format!("not a clean failure: {f:?}"));
    }
    std::thread::sleep(Duration::from_millis(400));
    if w.count("STAGE") != 1 {
        return Err(format!(
            "reconcile retried the stage: {:?}",
            w.provider.seen()
        ));
    }
    if w.count("RETIRE") != 0 || w.count("INSPECT") != 1 {
        return Err(format!(
            "unexpected provider calls: {:?}",
            w.provider.seen()
        ));
    }
    let (v, b) = w.issued();
    if (v, b.as_slice()) != (1, SECRET.as_bytes()) {
        return Err(format!("the old version is not still issued: {v}"));
    }
    Ok(())
}

#[test]
fn a_stage_the_provider_never_created_fails_the_job_cleanly_and_is_not_retried() {
    never_created_fails_cleanly(&[]).unwrap();
}

#[test]
fn defeat_run_a_reconcile_that_retries_the_stage_is_caught_by_the_forbidden_retry_check() {
    let e = never_created_fails_cleanly(&["--test-defeat-reconcile-retry"]).unwrap_err();
    assert!(
        e.contains("the job did not fail") || e.contains("retried the stage"),
        "{e}"
    );
}

#[test]
fn a_found_candidate_the_adapter_cannot_give_bytes_for_fails_the_job_and_is_retired() {
    let b = Behave {
        inspect: Insp::NoBytes,
        ..CUT_CREATED
    };
    let w = with_behave(b, &[]);
    let job = w.unknown_stage();
    w.reconcile(&job);
    let f = w.wait(&job, "failed", |f| f["state"] == "failed");
    assert_eq!(f["failed_from"], "outcome_unknown", "{f:?}");
    assert_ne!(
        f["candidate"], "none",
        "the digest of the found candidate is kept"
    );
    assert_eq!(f["activated"], "false");
    // The broker retires the orphan it found, and the job says so.
    let f = w.wait(&job, "cleanup confirmed", |f| {
        f["cleanup_unconfirmed"] == "false"
    });
    assert_eq!(f["provider_status"], "confirmed", "{f:?}");
    assert!(
        w.provider
            .seen()
            .iter()
            .any(|l| l.starts_with("RETIRE") && l.contains(" cand ")),
        "{:?}",
        w.provider.seen()
    );
    assert_eq!(w.count("STAGE"), 1);
    let (v, b) = w.issued();
    assert_eq!((v, b.as_slice()), (1, SECRET.as_bytes()));
}

#[test]
fn an_inspect_that_times_out_leaves_the_job_unknown_and_the_candidate_unconfirmed() {
    let b = Behave {
        inspect: Insp::Hang,
        ..CUT_CREATED
    };
    let w = with_behave(b, &["--provider-timeout-ms", "300"]);
    let job = w.unknown_stage();
    w.reconcile(&job);
    // Wait for the broker's report of "nothing learned".
    let deadline = Instant::now() + Duration::from_secs(10);
    while w.count("INSPECT") == 0 {
        assert!(Instant::now() < deadline, "no inspect was asked");
        std::thread::sleep(Duration::from_millis(50));
    }
    let f = w.wait(&job, "inspect settled", |f| f["in_flight"] == "none");
    assert_eq!(f["state"], "outcome_unknown", "{f:?}");
    assert_eq!(f["cleanup_unconfirmed"], "true");
    assert_eq!(f["candidate"], "none");
    std::thread::sleep(Duration::from_millis(500));
    // No retry of anything: one stage, one inspect.
    assert_eq!(
        (w.count("STAGE"), w.count("INSPECT")),
        (1, 1),
        "{:?}",
        w.provider.seen()
    );
    // A human may still abort, and the job fails with the candidate unconfirmed.
    let o = w.ctl(&["rotation", "abort", &job]);
    let f = fields(&text(&o).0);
    assert!(o.status.success(), "{:?}", text(&o));
    assert_eq!(f["state"], "failed");
    assert_eq!(f["cleanup_unconfirmed"], "true");
}

#[test]
fn a_retire_in_flight_at_a_crash_is_reconciled_and_completes_the_job() {
    let mut w = with_behave(CUT_STAGE_OK, &[]);
    let (job, _) = w.start_job();
    to_canary_passed(&w, &job);
    w.advance(&job, "activate");
    // No broker is polling when the retire is ordered. The provider retires
    // the old key (this test plays the broker's call) and core crashes.
    w.broker.take().unwrap().stop();
    assert_eq!(w.advance(&job, "retire")["in_flight"], "retire");
    let op = hex(&w.intent_op(4));
    let cand = w.show(&job)["candidate"].clone();
    assert_ne!(cand, "none");
    let mut s = std::net::TcpStream::connect(w.provider.addr).unwrap();
    s.write_all(format!("RETIRE {job} old {} {op}\n", "00".repeat(32)).as_bytes())
        .unwrap();
    let mut reply = String::new();
    BufReader::new(s).read_line(&mut reply).unwrap();
    assert_eq!(reply.trim(), "DONE");
    w.kill_and_restart();
    let f = w.show(&job);
    assert_eq!(f["state"], "outcome_unknown", "{f:?}");
    assert_eq!(f["activated"], "true");
    assert_eq!(f["old_retiring"], "true");
    // An activated job is never aborted: reconcile is the only way out.
    let o = w.ctl(&["rotation", "abort", &job]);
    assert!(
        !o.status.success() && text(&o).1.contains("NotAbortable"),
        "{:?}",
        text(&o)
    );
    w.broker_flags = Some(&[]);
    w.start_broker();
    w.reconcile(&job);
    let f = w.wait(&job, "complete", |f| f["state"] == "complete");
    assert_eq!(f["rotated"], "true", "{f:?}");
    assert_eq!(f["provider_status"], "confirmed");
    assert_eq!(f["old_retiring"], "false");
    let (v, b) = w.issued();
    assert_eq!((v, b.as_slice()), (2, CANDIDATE));
    assert_eq!(w.count("RETIRE"), 1, "the retire was never repeated");
    assert!(w.holders(CANDIDATE).is_empty());
}

const CUT_STAGE_OK: Behave = Behave {
    stage: Stage::Ok,
    canary: Canary::Pass,
    inspect: Insp::Ok,
};

#[test]
fn a_restart_in_the_middle_of_a_reconcile_leaves_the_job_unknown_and_it_is_asked_again() {
    let mut o = Opts::default();
    o.broker = None;
    let mut w = World::new(o);
    let (job, _) = w.start_job();
    assert_eq!(w.advance(&job, "stage")["in_flight"], "stage");
    w.kill_and_restart();
    assert_eq!(w.show(&job)["state"], "outcome_unknown");
    // The reconcile is journaled and no broker answers. Core dies again.
    let r = w.reconcile(&job);
    assert_eq!(r["in_flight"], "inspect", "{r:?}");
    w.kill_and_restart();
    let f = w.show(&job);
    assert_eq!(f["state"], "outcome_unknown", "{f:?}");
    assert_eq!(f["in_flight"], "none");
    assert_eq!(f["cleanup_unconfirmed"], "true");
    // The broker comes up. The provider never saw a stage: the job fails clean.
    w.broker_flags = Some(&[]);
    w.start_broker();
    w.reconcile(&job);
    let f = w.wait(&job, "failed", |f| f["state"] == "failed");
    assert_eq!(f["cleanup_unconfirmed"], "false", "{f:?}");
    assert_eq!(f["candidate"], "none");
    assert_eq!(w.count("STAGE"), 0, "{:?}", w.provider.seen());
    assert_eq!(w.count("INSPECT"), 1);
    let (v, b) = w.issued();
    assert_eq!((v, b.as_slice()), (1, SECRET.as_bytes()));
}

#[test]
fn the_ctl_refuses_a_reconcile_without_a_job_or_for_a_job_that_is_not_unknown() {
    let w = with_behave(CUT_STAGE_OK, &[]);
    let o = w.ctl(&["rotation", "reconcile"]);
    assert_eq!(o.status.code(), Some(2), "{:?}", text(&o));
    let (job, _) = w.start_job();
    let o = w.ctl(&["rotation", "reconcile", &job]);
    assert!(
        !o.status.success() && text(&o).1.contains("BadState"),
        "{:?}",
        text(&o)
    );
    assert_eq!(w.show(&job)["state"], "requested");
    let o = w.ctl(&["rotation", "reconcile", &"ab".repeat(16)]);
    assert!(
        !o.status.success() && text(&o).1.contains("UnknownJob"),
        "{:?}",
        text(&o)
    );
}
