//! The remote identity gate and the ADR 0003 failure cases as processes
//! (feature `ccsd-m5-identity-gateway-failure-tests`). Evidence tier: advisory,
//! "local two-process".
//!
//! REAL: the `ccsd` binary's start line for remote identity, and the
//! `ccsd-idgw-fixture` process, which serves the gateway sockets and a guard
//! socket and runs the admission checks of `ccsd_core::identity_gateway`. The
//! test is the second process. Each case starts its own fixture process.
//!
//! FIXTURE: the SVID source is a file (it stands in for the SPIFFE Workload
//! API). A gateway socket stands in for one gateway identity.
//!
//! ONE UID: every process here runs as this test's UID. The probe below records
//! whether `sudo -n` could run a command as another user. It was not used.
//!
//! NOT PROVEN: a real gateway, mTLS, the SPIFFE Workload API, X.509-SVID
//! validation, core's own accept loop admitting an envelope, a real two-host
//! network, separate machines. The gateway is not selected (ADR 0003).

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const SECRET: &str = "FIXTURE-PRIVATE-KEY-7c1d9e";
const GW_A: &str = "spiffe://t.example/gw/a";
const GW_B: &str = "spiffe://t.example/gw/b";
const CI: &str = "spiffe://t.example/ci";

fn config(gateways: &[&str], domains: &[&str], ids: &[&str]) -> String {
    let q = |v: &[&str]| {
        v.iter()
            .map(|s| format!("\"{s}\""))
            .collect::<Vec<_>>()
            .join(",")
    };
    format!(
        "{{\"gateways\":[{}],\"trust_domains\":[{}],\"allowed_ids\":[{}]}}",
        q(gateways),
        q(domains),
        q(ids)
    )
}

fn source(now: u64, connected: bool, not_after: u64, bundles: &str) -> String {
    format!(
        "now={now}\nconnected={connected}\nsvid_id={GW_A}\nsvid_not_after={not_after}\n\
bundles={bundles}\nprivate_key={SECRET}\n"
    )
}

struct Fx {
    dir: PathBuf,
    child: Child,
    log: Arc<Mutex<String>>,
    replies: String,
}

struct Conn {
    s: UnixStream,
    r: BufReader<UnixStream>,
    id: u64,
}

impl Fx {
    fn start(cfg: &str, src: &str, defeat: bool) -> Fx {
        let dir = tempfile::Builder::new()
            .prefix("idgw")
            .tempdir()
            .unwrap()
            .keep();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(dir.join("c"), cfg).unwrap();
        std::fs::write(dir.join("s"), src).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ccsd-idgw-fixture"));
        cmd.arg("--config")
            .arg(dir.join("c"))
            .arg("--source")
            .arg(dir.join("s"))
            .arg("--gateway-socket")
            .arg(format!("{GW_A}={}", dir.join("a").display()))
            .arg("--gateway-socket")
            .arg(format!("{GW_B}={}", dir.join("b").display()))
            .arg("--guard-socket")
            .arg(dir.join("g"));
        if defeat {
            cmd.arg("--test-defeat-gateway-binding");
        }
        let mut child = cmd
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let log = Arc::new(Mutex::new(String::new()));
        let (tx, rx) = std::sync::mpsc::channel();
        let mut rd = BufReader::new(child.stderr.take().unwrap());
        let sink = Arc::clone(&log);
        std::thread::spawn(move || {
            let mut line = String::new();
            while rd.read_line(&mut line).unwrap_or(0) > 0 {
                sink.lock().unwrap().push_str(&line);
                if line.contains("ready") {
                    let _ = tx.send(());
                }
                line.clear();
            }
        });
        rx.recv_timeout(Duration::from_secs(20))
            .expect("fixture ready");
        Fx {
            dir,
            child,
            log,
            replies: String::new(),
        }
    }

    fn connect(&self, name: &str) -> Conn {
        let s = UnixStream::connect(self.dir.join(name)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let mut l = String::new();
        r.read_line(&mut l).unwrap();
        let id = l.trim().strip_prefix("CONN ").unwrap().parse().unwrap();
        Conn { s, r, id }
    }

    /// Sends one envelope, naming `cid` as its connection.
    fn send(&mut self, c: &mut Conn, id: &str, td: &str, na: u64, cid: u64) -> String {
        writeln!(c.s, "ENV {id} {td} FP-aa11 {na} {cid} 1").unwrap();
        let mut l = String::new();
        c.r.read_line(&mut l).unwrap();
        self.replies.push_str(&l);
        l.trim().to_string()
    }

    fn set_source(&self, text: &str) {
        std::fs::write(self.dir.join("s"), text).unwrap();
    }

    fn set_config(&self, text: &str) {
        std::fs::write(self.dir.join("c"), text).unwrap();
    }

    /// Stops the process and proves no secret reached any output.
    fn finish(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        std::thread::sleep(Duration::from_millis(50));
        let log = self.log.lock().unwrap().clone();
        assert!(!log.contains(SECRET), "secret in the log: {log}");
        assert!(!self.replies.contains(SECRET), "secret in a reply");
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn std_cfg() -> String {
    config(&[GW_A, GW_B], &["t.example"], &[CI])
}

fn std_src() -> String {
    source(1000, true, 5000, "t.example")
}

fn ccsd(extra: &[&str]) -> String {
    let o = Command::new(env!("CARGO_BIN_EXE_ccsd"))
        .args(["--socket", "/nonexistent-dir/s", "--allow-uid", "1000"])
        .args(extra)
        .output()
        .unwrap();
    String::from_utf8_lossy(&o.stderr).to_string()
}

#[test]
fn the_daemon_reports_remote_identity_disabled_without_a_gateway_and_a_trust_policy() {
    let d = tempfile::tempdir().unwrap();
    let write = |n: &str, t: &str| {
        let p = d.path().join(n);
        std::fs::write(&p, t).unwrap();
        p.display().to_string()
    };
    let none = ccsd(&[]);
    assert!(
        none.contains("remote identity: disabled, no gateway and no trust policy"),
        "{none}"
    );
    let no_gw = ccsd(&[
        "--remote-identity",
        &write("a", &config(&[], &["t.example"], &[CI])),
    ]);
    assert!(
        no_gw.contains("disabled, no gateway identity is configured"),
        "{no_gw}"
    );
    let no_policy = ccsd(&["--remote-identity", &write("b", &config(&[GW_A], &[], &[]))]);
    assert!(
        no_policy.contains("disabled, no trust policy is configured"),
        "{no_policy}"
    );
    let bad = ccsd(&["--remote-identity", &write("c", "not json")]);
    assert!(
        bad.contains("disabled, the config could not be read"),
        "{bad}"
    );
    // Complete: still no admission, and the line says why.
    let full = ccsd(&["--remote-identity", &write("d", &std_cfg())]);
    assert!(
        full.contains("remote identity: configured, but no gateway process is shipped"),
        "{full}"
    );
    assert!(!full.contains(SECRET));
}

#[test]
fn a_fixture_with_no_gateway_refuses_even_a_valid_envelope() {
    let mut fx = Fx::start(&config(&[], &["t.example"], &[CI]), &std_src(), false);
    assert!(fx
        .log
        .lock()
        .unwrap()
        .contains("disabled, no gateway identity"));
    let mut c = fx.connect("a");
    let id = c.id;
    assert_eq!(
        fx.send(&mut c, CI, "t.example", 4000, id),
        "REFUSE remote_identity_disabled"
    );
    fx.finish();
}

#[test]
fn a_valid_identity_is_admitted_and_a_wrong_trust_domain_is_refused() {
    let mut fx = Fx::start(&std_cfg(), &std_src(), false);
    let mut c = fx.connect("a");
    let id = c.id;
    assert_eq!(fx.send(&mut c, CI, "t.example", 4000, id), "ADMIT");
    assert_eq!(
        fx.send(&mut c, "spiffe://evil.example/ci", "evil.example", 4000, id),
        "REFUSE wrong_trust_domain"
    );
    // The envelope claims a permitted domain for an ID of another domain.
    assert_eq!(
        fx.send(&mut c, "spiffe://evil.example/ci", "t.example", 4000, id),
        "REFUSE envelope_inconsistent"
    );
    fx.finish();
}

#[test]
fn a_spiffe_id_that_does_not_match_policy_exactly_is_refused() {
    let mut fx = Fx::start(&std_cfg(), &std_src(), false);
    let mut c = fx.connect("a");
    let id = c.id;
    for other in [
        "spiffe://t.example/ci2",
        "spiffe://t.example/ci/x",
        "spiffe://t.example/",
    ] {
        assert_eq!(
            fx.send(&mut c, other, "t.example", 4000, id),
            "REFUSE policy_mismatch",
            "{other}"
        );
    }
    fx.finish();
}

#[test]
fn identity_expiry_on_a_live_connection_stops_the_next_request() {
    let mut fx = Fx::start(&std_cfg(), &std_src(), false);
    let mut c = fx.connect("a");
    let id = c.id;
    assert_eq!(fx.send(&mut c, CI, "t.example", 1500, id), "ADMIT");
    fx.set_source(&source(1500, true, 5000, "t.example"));
    assert_eq!(
        fx.send(&mut c, CI, "t.example", 1500, id),
        "REFUSE identity_expired"
    );
    // The gateway's own identity expiring stops every request on it.
    fx.set_source(&source(5000, true, 5000, "t.example"));
    assert_eq!(
        fx.send(&mut c, CI, "t.example", 9000, id),
        "REFUSE gateway_identity_expired"
    );
    fx.finish();
}

#[test]
fn bundle_removal_stops_the_next_request() {
    let mut fx = Fx::start(&std_cfg(), &std_src(), false);
    let mut c = fx.connect("a");
    let id = c.id;
    assert_eq!(fx.send(&mut c, CI, "t.example", 4000, id), "ADMIT");
    fx.set_source(&source(1000, true, 5000, ""));
    assert_eq!(
        fx.send(&mut c, CI, "t.example", 4000, id),
        "REFUSE trust_bundle_unavailable"
    );
    fx.finish();
}

#[test]
fn a_workload_api_disconnect_uses_cached_material_only_until_expiry() {
    let mut fx = Fx::start(&std_cfg(), &std_src(), false);
    let mut c = fx.connect("a");
    let id = c.id;
    assert_eq!(fx.send(&mut c, CI, "t.example", 4000, id), "ADMIT");
    fx.set_source(&source(1000, false, 0, ""));
    assert_eq!(fx.send(&mut c, CI, "t.example", 4000, id), "ADMIT");
    fx.set_source(&source(5000, false, 0, ""));
    assert_eq!(
        fx.send(&mut c, CI, "t.example", 9000, id),
        "REFUSE source_unavailable"
    );
    fx.finish();
    // A process that never reached the source has no cache.
    let mut fx = Fx::start(&std_cfg(), &source(1000, false, 0, ""), false);
    let mut c = fx.connect("a");
    let id = c.id;
    assert_eq!(
        fx.send(&mut c, CI, "t.example", 4000, id),
        "REFUSE source_unavailable"
    );
    fx.finish();
}

#[test]
fn a_forged_envelope_from_a_guard_is_refused_and_so_is_a_replay_on_another_connection() {
    let mut fx = Fx::start(&std_cfg(), &std_src(), false);
    let mut gw = fx.connect("a");
    let gid = gw.id;
    assert_eq!(fx.send(&mut gw, CI, "t.example", 4000, gid), "ADMIT");
    // A guard copies the gateway's connection id into its own envelope.
    let mut guard = fx.connect("g");
    assert_eq!(
        fx.send(&mut guard, CI, "t.example", 4000, gid),
        "REFUSE not_gateway_connection"
    );
    let own = guard.id;
    assert_eq!(
        fx.send(&mut guard, CI, "t.example", 4000, own),
        "REFUSE not_gateway_connection"
    );
    // The other gateway's connection replays the first one's binding.
    let mut other = fx.connect("b");
    assert_eq!(
        fx.send(&mut other, CI, "t.example", 4000, gid),
        "REFUSE connection_mismatch"
    );
    fx.finish();
}

#[test]
fn defeat_run_skipping_the_connection_binding_lets_the_forged_envelope_pass() {
    let mut fx = Fx::start(&std_cfg(), &std_src(), true);
    let mut guard = fx.connect("g");
    // The same forged envelope the real run refuses is wrongly admitted.
    assert_eq!(fx.send(&mut guard, CI, "t.example", 4000, 9999), "ADMIT");
    fx.finish();
}

#[test]
fn a_gateway_restart_leaves_the_old_connection_binding_useless() {
    let mut fx = Fx::start(&std_cfg(), &std_src(), false);
    let mut first = fx.connect("a");
    let old = first.id;
    assert_eq!(fx.send(&mut first, CI, "t.example", 4000, old), "ADMIT");
    drop(first);
    let mut second = fx.connect("a");
    assert_ne!(second.id, old);
    assert_eq!(
        fx.send(&mut second, CI, "t.example", 4000, old),
        "REFUSE connection_mismatch"
    );
    let new = second.id;
    assert_eq!(fx.send(&mut second, CI, "t.example", 4000, new), "ADMIT");
    fx.finish();
}

#[test]
fn removing_a_gateway_identity_from_the_trust_list_stops_its_next_request() {
    let mut fx = Fx::start(&std_cfg(), &std_src(), false);
    let mut a = fx.connect("a");
    let mut b = fx.connect("b");
    let (ia, ib) = (a.id, b.id);
    assert_eq!(fx.send(&mut a, CI, "t.example", 4000, ia), "ADMIT");
    assert_eq!(fx.send(&mut b, CI, "t.example", 4000, ib), "ADMIT");
    fx.set_config(&config(&[GW_B], &["t.example"], &[CI]));
    assert_eq!(
        fx.send(&mut a, CI, "t.example", 4000, ia),
        "REFUSE gateway_not_trusted"
    );
    assert_eq!(fx.send(&mut b, CI, "t.example", 4000, ib), "ADMIT");
    // Putting it back restores it: the list, not the connection, decides.
    fx.set_config(&std_cfg());
    assert_eq!(fx.send(&mut a, CI, "t.example", 4000, ia), "ADMIT");
    fx.finish();
}

#[test]
fn the_second_user_probe_is_recorded() {
    let ok = Command::new("sudo")
        .args(["-n", "-u", "nobody", "true"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    eprintln!("sudo -n could run a command as another user: {ok}; not used, the run is one UID");
}
