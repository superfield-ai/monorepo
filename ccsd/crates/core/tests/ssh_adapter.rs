//! The typed SSH issuance adapter against two real local OpenSSH servers
//! (ADR 0017, feature `ccsd-m6-ssh-adapter`, testing design C-SSH-01, C-SSH-02,
//! C-SSH-04 and C-SSH-05).
//!
//! HONEST SCOPE. Two `sshd` processes run as the invoking user on loopback:
//! allowed staging and forbidden production, each with its own fixture CA, host
//! key, principals file and revocation list. The CA key is a `ring` key in this
//! process, not a vault. The client is the real `ssh`. NOT proven:
//!
//! - A vault-held CA key, a real remote host, another `sshd` version.
//! - Key enumeration, and a same-UID agent or copied-key attack (C-SSH-03).
//! - Remote termination of any session. The only close is a local client kill.
//! - KRL recovery after an adapter restart.
//!
//! These tests need `sshd` (found by path). A host without it fails them by
//! name: `ci/not-run-in-ci.tsv` lists them for the CI lane, whose image has no
//! `sshd`.

use std::collections::BTreeSet;
use std::fs;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use ccsd_core::provider::{MintIntent, ProviderAdapter, ProviderError, RevokeOutcome};
use ccsd_core::ssh_cert::{build_krl, openssh_private_key, CaSigner, RingCa};
use ccsd_core::ssh_issue::{
    split_secret, Defeat, KrlSink, SessionState, SshConfig, SshIssueAdapter, SshIssued, SshTarget,
};
use ccsd_core::ssh_session::SshSession;
use ring::signature::{Ed25519KeyPair, KeyPair};

static COUNTER: AtomicUsize = AtomicUsize::new(1);

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn run(cmd: &mut Command) -> String {
    let o = cmd.output().expect("run a tool");
    assert!(
        o.status.success(),
        "{cmd:?} failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8_lossy(&o.stdout).to_string()
}

fn me() -> String {
    run(Command::new("id").arg("-un")).trim().to_string()
}

fn sshd_path() -> &'static str {
    ["/usr/sbin/sshd", "/usr/bin/sshd", "/usr/local/sbin/sshd"]
        .into_iter()
        .find(|p| Path::new(p).exists())
        .expect("sshd is not installed: this test needs a local OpenSSH server")
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

struct FileKrl(PathBuf);

impl KrlSink for FileKrl {
    fn publish(&self, krl: &[u8]) -> bool {
        let tmp = self.0.with_extension("new");
        fs::write(&tmp, krl).is_ok() && fs::rename(&tmp, &self.0).is_ok()
    }
    fn current(&self) -> Option<Vec<u8>> {
        fs::read(&self.0).ok()
    }
}

struct Sshd {
    child: Child,
    dir: PathBuf,
    port: u16,
    host_key: String,
    ca_seed: [u8; 32],
}

impl Sshd {
    fn start(dir: &Path, principal: &str) -> Sshd {
        fs::create_dir_all(dir).unwrap();
        let host = dir.join("host");
        run(Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(&host));
        let host_key = fs::read_to_string(dir.join("host.pub")).unwrap();
        let host_key = host_key
            .split_whitespace()
            .take(2)
            .collect::<Vec<_>>()
            .join(" ");
        let mut ca_seed = [0u8; 32];
        getrandom::fill(&mut ca_seed).unwrap();
        let ca = RingCa::from_seed(&ca_seed).unwrap();
        fs::write(dir.join("ca.pub"), format!("{}\n", ca.authorized_line())).unwrap();
        fs::write(
            dir.join(format!("principals_{}", me())),
            format!("{principal}\n"),
        )
        .unwrap();
        fs::write(
            dir.join("krl"),
            build_krl(&ca.public_blob(), &BTreeSet::new(), 0, now()),
        )
        .unwrap();
        let port = free_port();
        let d = dir.display();
        fs::write(
            dir.join("sshd_config"),
            format!(
                "Port {port}\nListenAddress 127.0.0.1\nHostKey {d}/host\nPidFile {d}/pid\n\
                 TrustedUserCAKeys {d}/ca.pub\nAuthorizedPrincipalsFile {d}/principals_%u\n\
                 RevokedKeys {d}/krl\nPubkeyAuthentication yes\nPasswordAuthentication no\n\
                 KbdInteractiveAuthentication no\nUsePAM no\nStrictModes no\n\
                 AllowAgentForwarding yes\nAllowTcpForwarding yes\nLogLevel VERBOSE\n"
            ),
        )
        .unwrap();
        let log = fs::File::create(dir.join("sshd.log")).unwrap();
        let child = Command::new(sshd_path())
            .args(["-D", "-e", "-f"])
            .arg(dir.join("sshd_config"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .expect("start sshd");
        let until = Instant::now() + Duration::from_secs(10);
        while TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(
                Instant::now() < until,
                "sshd did not listen: {}",
                fs::read_to_string(dir.join("sshd.log")).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        Sshd {
            child,
            dir: dir.to_path_buf(),
            port,
            host_key,
            ca_seed,
        }
    }

    fn log(&self) -> String {
        fs::read_to_string(self.dir.join("sshd.log")).unwrap_or_default()
    }

    fn target(&self, principal: &str) -> SshTarget {
        SshTarget {
            host: "127.0.0.1".into(),
            port: self.port,
            account: me(),
            principal: principal.into(),
            host_key: self.host_key.clone(),
            source_address: None,
            permit_pty: false,
        }
    }
}

impl Drop for Sshd {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

type Adapter = SshIssueAdapter<RingCa, FileKrl>;

fn adapter(s: &Sshd, scope: &str, principal: &str, defeat: Defeat) -> Adapter {
    let cfg = SshConfig {
        targets: [(scope.to_string(), s.target(principal))].into(),
        min_lifetime_secs: 1,
        max_lifetime_secs: 600,
        defeat,
    };
    SshIssueAdapter::new(
        cfg,
        RingCa::from_seed(&s.ca_seed).unwrap(),
        FileKrl(s.dir.join("krl")),
    )
    .unwrap()
}

fn intent(scope: &str, secs: u64, issued_at: u64) -> MintIntent {
    let mut id = [0u8; 16];
    getrandom::fill(&mut id).unwrap();
    MintIntent {
        operation_id: id,
        session_id: [2; 16],
        identity: "ssh".into(),
        path: "x".into(),
        scopes: [scope.to_string()].into(),
        requested_upstream_secs: secs,
        issued_at,
        deadline: issued_at + 30,
    }
}

struct Fx {
    _tmp: tempfile::TempDir,
    stg: Sshd,
    prod: Sshd,
}

fn fx() -> Fx {
    let tmp = tempfile::Builder::new().prefix("ss").tempdir().unwrap();
    let stg = Sshd::start(&tmp.path().join("stg"), "deploy-staging");
    let prod = Sshd::start(&tmp.path().join("prd"), "deploy-prod");
    Fx {
        _tmp: tmp,
        stg,
        prod,
    }
}

fn session_dir(fx: &Fx) -> PathBuf {
    fx._tmp
        .path()
        .join(format!("c{}", COUNTER.fetch_add(1, Ordering::SeqCst)))
}

/// Opens a session and returns the first line its command printed, if any.
fn try_login(fx: &Fx, issued: &SshIssued, command: &str) -> (Option<String>, SshSession) {
    let mut s = SshSession::open(issued, &session_dir(fx), command).unwrap();
    let line = s.read_line();
    (line, s)
}

fn refused(fx: &Fx, issued: &SshIssued) -> bool {
    let (line, mut s) = try_login(fx, issued, "echo ccsd-ok");
    line.is_none() && s.wait() != Some(0)
}

fn accepted(log: &str, key_id: &str) -> bool {
    log.lines()
        .any(|l| l.contains("Accepted") && l.contains(key_id))
}

fn cert_path_of(issued: &SshIssued, dir: &Path) -> PathBuf {
    let (_, cert) = split_secret(&issued.grant.secret).unwrap();
    let p = dir.join("cert.pub");
    fs::write(&p, cert).unwrap();
    p
}

#[test]
fn c_ssh_01_an_authorized_user_reaches_only_staging_with_the_expected_principal_and_lifetime() {
    let fx = fx();
    let a = adapter(&fx.stg, "staging", "deploy-staging", Defeat::None);
    let t = now();
    let i = a.issue(&intent("staging", 120, t)).unwrap();
    assert!(i.weak_path);
    assert_eq!(
        i.audit_outcome(),
        ccsd_core::audit::OUTCOME_ALLOWED_WEAK_PATH
    );
    assert_eq!(i.grant.provider_expires_at, t + 120);
    assert_eq!(i.target.principal, "deploy-staging");
    // The real ssh-keygen reads the certificate this adapter built.
    let tmp = tempfile::Builder::new().prefix("sk").tempdir().unwrap();
    let listing = run(Command::new("ssh-keygen")
        .arg("-L")
        .arg("-f")
        .arg(cert_path_of(&i, tmp.path())));
    assert!(listing.contains("ED25519-CERT"), "{listing}");
    assert!(listing.contains("deploy-staging"), "{listing}");
    assert!(listing.contains(&i.key_id), "{listing}");
    for bad in [
        "agent-forwarding",
        "port-forwarding",
        "X11-forwarding",
        "user-rc",
        "pty",
    ] {
        assert!(!listing.contains(bad), "{bad} granted: {listing}");
    }
    // The allowed command runs on staging and the server logs the certificate.
    let (line, s) = try_login(&fx, &i, "echo ccsd-ok");
    assert_eq!(line.as_deref(), Some("ccsd-ok"));
    s.close();
    let log = fx.stg.log();
    assert!(accepted(&log, &i.key_id), "{log}");
    assert!(
        log.contains("deploy-staging") || log.contains("ED25519-CERT"),
        "{log}"
    );
}

#[test]
fn c_ssh_02_wrong_host_production_is_refused_by_the_broker_and_by_the_server() {
    let fx = fx();
    let a = adapter(&fx.stg, "staging", "deploy-staging", Defeat::None);
    // The staging CA's adapter has no production target at all.
    assert_eq!(
        a.mint(&intent("production", 120, now())).err(),
        Some(ProviderError::NotIssued)
    );
    // A staging certificate steered at the production server is refused.
    let mut i = a.issue(&intent("staging", 120, now())).unwrap();
    i.target = fx.prod.target("deploy-staging");
    i.known_hosts = format!("[127.0.0.1]:{} {}\n", fx.prod.port, fx.prod.host_key);
    assert!(refused(&fx, &i));
    assert!(!accepted(&fx.prod.log(), &i.key_id), "{}", fx.prod.log());
    // The production adapter, with its own CA, does reach production.
    let p = adapter(&fx.prod, "production", "deploy-prod", Defeat::None);
    let ok = p.issue(&intent("production", 120, now())).unwrap();
    let (line, s) = try_login(&fx, &ok, "echo ccsd-ok");
    assert_eq!(line.as_deref(), Some("ccsd-ok"));
    s.close();
}

#[test]
fn c_ssh_02_wrong_account_and_wrong_principal_are_refused() {
    let fx = fx();
    let a = adapter(&fx.stg, "staging", "deploy-staging", Defeat::None);
    // The broker refuses a principal that is not the target's.
    assert_eq!(
        a.issue_as(&intent("staging", 120, now()), Some("deploy-prod"))
            .err(),
        Some(ProviderError::NotIssued)
    );
    // Wrong account: the principal is not listed for another login.
    let mut i = a.issue(&intent("staging", 120, now())).unwrap();
    i.target.account = "nobody".into();
    assert!(refused(&fx, &i));
    assert!(!accepted(&fx.stg.log(), &i.key_id), "{}", fx.stg.log());
    // Wrong principal at the server: the CA signs it, the server does not list it.
    let other = adapter(&fx.stg, "staging", "someone-else", Defeat::None);
    let j = other.issue(&intent("staging", 120, now())).unwrap();
    assert!(refused(&fx, &j));
    assert!(!accepted(&fx.stg.log(), &j.key_id));
}

#[test]
fn c_ssh_02_an_altered_certificate_is_refused_and_the_unaltered_one_works() {
    let fx = fx();
    let a = adapter(&fx.stg, "staging", "deploy-staging", Defeat::None);
    let good = a.issue(&intent("staging", 120, now())).unwrap();
    let (line, s) = try_login(&fx, &good, "echo ccsd-ok");
    assert_eq!(
        line.as_deref(),
        Some("ccsd-ok"),
        "the control login must work"
    );
    s.close();
    // Defeat run: change one byte of the principal inside the signed blob.
    let mut bad = a.issue(&intent("staging", 120, now())).unwrap();
    let (key, cert) = split_secret(&bad.grant.secret).unwrap();
    let text = String::from_utf8(cert.to_vec()).unwrap();
    let mut parts: Vec<String> = text.split(' ').map(str::to_string).collect();
    let mut blob = STANDARD.decode(&parts[1]).unwrap();
    let at = blob
        .windows(14)
        .position(|w| w == b"deploy-staging")
        .unwrap();
    blob[at] = b'D';
    parts[1] = STANDARD.encode(&blob);
    let mut secret = key.to_vec();
    secret.push(0);
    secret.extend_from_slice(parts.join(" ").as_bytes());
    bad.grant.secret = zeroize::Zeroizing::new(secret);
    assert!(refused(&fx, &bad));
    assert!(!accepted(&fx.stg.log(), &bad.key_id));
}

#[test]
fn c_ssh_02_an_expired_certificate_is_refused() {
    let fx = fx();
    let a = adapter(&fx.stg, "staging", "deploy-staging", Defeat::None);
    // Valid for 60 seconds, starting an hour ago.
    let i = a.issue(&intent("staging", 60, now() - 3600)).unwrap();
    assert!(i.grant.provider_expires_at < now());
    assert!(refused(&fx, &i));
    assert!(!accepted(&fx.stg.log(), &i.key_id));
}

#[test]
fn c_ssh_02_an_unknown_host_key_is_refused_by_the_client() {
    let fx = fx();
    let a = adapter(&fx.stg, "staging", "deploy-staging", Defeat::None);
    let mut i = a.issue(&intent("staging", 120, now())).unwrap();
    // The pinned key is the production server's: staging presents another.
    i.known_hosts = format!("[127.0.0.1]:{} {}\n", fx.stg.port, fx.prod.host_key);
    assert!(refused(&fx, &i));
    // The client stopped before authenticating.
    assert!(!accepted(&fx.stg.log(), &i.key_id));
    assert!(!fx.stg.log().contains(&i.key_id), "{}", fx.stg.log());
}

#[test]
fn c_ssh_02_agent_forwarding_is_not_granted_and_the_control_shows_it_would_be() {
    let fx = fx();
    let a = adapter(&fx.stg, "staging", "deploy-staging", Defeat::None);
    let i = a.issue(&intent("staging", 120, now())).unwrap();
    let tmp = tempfile::Builder::new().prefix("ag").tempdir().unwrap();
    let (key, cert) = split_secret(&i.grant.secret).unwrap();
    let key_path = tmp.path().join("id");
    fs::write(&key_path, key).unwrap();
    fs::set_permissions(
        &key_path,
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )
    .unwrap();
    fs::write(tmp.path().join("id-cert.pub"), cert).unwrap();
    fs::write(tmp.path().join("kh"), &i.known_hosts).unwrap();
    // A live agent so the client can forward it.
    let agent_out = run(Command::new("ssh-agent").args(["-s"]));
    let sock = agent_out
        .split("SSH_AUTH_SOCK=")
        .nth(1)
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let agent_pid = agent_out
        .split("SSH_AGENT_PID=")
        .nth(1)
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let probe = |key: &Path, cert_file: &Path| {
        run(Command::new("ssh")
            .env("SSH_AUTH_SOCK", &sock)
            .args([
                "-F",
                "/dev/null",
                "-A",
                "-T",
                "-o",
                "BatchMode=yes",
                "-o",
                "IdentitiesOnly=yes",
            ])
            .arg("-o")
            .arg(format!("IdentityFile={}", key.display()))
            .arg("-o")
            .arg(format!("CertificateFile={}", cert_file.display()))
            .arg("-o")
            .arg(format!(
                "UserKnownHostsFile={}",
                tmp.path().join("kh").display()
            ))
            .args([
                "-o",
                "GlobalKnownHostsFile=/dev/null",
                "-o",
                "StrictHostKeyChecking=yes",
            ])
            .args(["-p", &fx.stg.port.to_string(), "-l", &me(), "127.0.0.1"])
            .arg("echo agent=[$SSH_AUTH_SOCK]"))
    };
    let with_adapter_cert = probe(&key_path, &tmp.path().join("id-cert.pub"));
    // Control: the same server grants forwarding to a certificate that carries
    // the extension, so an empty value above is the certificate's doing.
    let ca_key = tmp.path().join("ca");
    fs::write(
        &ca_key,
        openssh_private_key(
            &fx.stg.ca_seed,
            Ed25519KeyPair::from_seed_unchecked(&fx.stg.ca_seed)
                .unwrap()
                .public_key()
                .as_ref(),
        ),
    )
    .unwrap();
    fs::set_permissions(&ca_key, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    let ukey = tmp.path().join("u");
    run(Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&ukey));
    run(Command::new("ssh-keygen")
        .arg("-q")
        .arg("-s")
        .arg(&ca_key)
        .args([
            "-I",
            "ctl",
            "-n",
            "deploy-staging",
            "-V",
            "+5m",
            "-O",
            "permit-agent-forwarding",
        ])
        .arg(tmp.path().join("u.pub")));
    let with_control = probe(&ukey, &tmp.path().join("u-cert.pub"));
    run(Command::new("kill").arg(&agent_pid));
    assert_eq!(
        with_adapter_cert.trim(),
        "agent=[]",
        "forwarding must not be granted"
    );
    assert!(
        with_control.trim().len() > "agent=[]".len(),
        "control: {with_control}"
    );
}

#[test]
fn c_ssh_05_a_certificate_of_the_other_environments_ca_is_refused() {
    let fx = fx();
    // Production's adapter signs with production's CA. Staging does not trust it.
    let p = adapter(&fx.prod, "production", "deploy-staging", Defeat::None);
    let mut i = p.issue(&intent("production", 120, now())).unwrap();
    i.target = fx.stg.target("deploy-staging");
    i.known_hosts = format!("[127.0.0.1]:{} {}\n", fx.stg.port, fx.stg.host_key);
    assert!(refused(&fx, &i));
    assert!(!accepted(&fx.stg.log(), &i.key_id));
    assert_ne!(fx.stg.ca_seed, fx.prod.ca_seed);
}

#[test]
fn c_ssh_04_revoke_denies_new_authentication_and_does_not_end_an_open_session() {
    let fx = fx();
    let a = adapter(&fx.stg, "staging", "deploy-staging", Defeat::None);
    let i = a.issue(&intent("staging", 300, now())).unwrap();
    let cmd = "echo up; while true; do echo tick; sleep 1; done";
    let (up, mut open) = try_login(&fx, &i, cmd);
    assert_eq!(up.as_deref(), Some("up"));
    // Revoke while the session is open. CCSD did not start it in this report.
    let r = a.revoke_report(&i.grant.handle, None);
    assert_eq!(r.new_auth, RevokeOutcome::Confirmed);
    assert_eq!(r.session, SessionState::NotOwned);
    assert!(!r.remote_terminated);
    assert!(r.claim().contains("not terminated"), "{}", r.claim());
    // The server reads the list: ssh-keygen agrees the certificate is revoked.
    let tmp = tempfile::Builder::new().prefix("rv").tempdir().unwrap();
    let q = Command::new("ssh-keygen")
        .arg("-Q")
        .arg("-f")
        .arg(fx.stg.dir.join("krl"))
        .arg(cert_path_of(&i, tmp.path()))
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&q.stdout).contains("REVOKED"),
        "{q:?}"
    );
    // New authentication with the same certificate is refused by the server.
    assert!(refused(&fx, &i));
    // The open session still answers.
    assert_eq!(open.read_line().as_deref(), Some("tick"));
    assert!(open.is_running());
    open.close();
}

#[test]
fn c_ssh_04_ccsd_closes_only_the_session_it_owns_and_says_local() {
    let fx = fx();
    let a = adapter(&fx.stg, "staging", "deploy-staging", Defeat::None);
    let i = a.issue(&intent("staging", 300, now())).unwrap();
    let (up, open) = try_login(&fx, &i, "echo up; sleep 300");
    assert_eq!(up.as_deref(), Some("up"));
    let mut slot = Some(open);
    let mut close = || slot.take().is_some_and(SshSession::close);
    let r = a.revoke_report(&i.grant.handle, Some(&mut close));
    assert_eq!(r.new_auth, RevokeOutcome::Confirmed);
    assert_eq!(r.session, SessionState::ClosedLocally);
    assert!(!r.remote_terminated, "no server-side control exists");
    assert!(r.claim().contains("remote end not proven"));
    assert!(slot.is_none());
    assert!(refused(&fx, &i));
}

#[test]
fn c_ssh_04_expiry_refuses_new_authentication_and_leaves_an_open_session_running() {
    let fx = fx();
    let a = adapter(&fx.stg, "staging", "deploy-staging", Defeat::None);
    let i = a.issue(&intent("staging", 3, now())).unwrap();
    let (up, mut open) = try_login(&fx, &i, "echo up; while true; do echo tick; sleep 1; done");
    assert_eq!(up.as_deref(), Some("up"));
    let until = Instant::now() + Duration::from_secs(5);
    while now() <= i.grant.provider_expires_at && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(now() > i.grant.provider_expires_at);
    assert!(refused(&fx, &i), "a new login after expiry must be refused");
    assert_eq!(
        open.read_line().as_deref(),
        Some("tick"),
        "expiry ended no session"
    );
    assert!(open.is_running());
    open.close();
}

#[test]
fn the_adapter_bounds_scope_lifetime_and_never_puts_the_key_in_the_handle() {
    let fx = fx();
    let a = adapter(&fx.stg, "staging", "deploy-staging", Defeat::None);
    let caps = a.capabilities("ssh").unwrap();
    assert_eq!(caps.scopes, ["staging".to_string()].into());
    assert_eq!(
        a.mint(&intent("staging", 601, now())).err(),
        Some(ProviderError::NotIssued)
    );
    let mut two = intent("staging", 60, now());
    two.scopes.insert("production".into());
    assert_eq!(a.mint(&two).err(), Some(ProviderError::NotIssued));
    let g = a.mint(&intent("staging", 60, now())).unwrap();
    let (key, _) = split_secret(&g.secret).unwrap();
    assert!(String::from_utf8_lossy(key).starts_with("-----BEGIN OPENSSH PRIVATE KEY-----"));
    assert!(!String::from_utf8_lossy(&g.handle).contains("PRIVATE"));
    assert!(matches!(
        a.inspect(&[1; 16]),
        ccsd_core::provider::InspectOutcome::Unknown
    ));
    assert_eq!(a.revoke(b"ssh-cert:root", &[0; 16]), RevokeOutcome::Failed);
}

// Defeat runs. Each breaks one property and shows the honest test's assertion
// is the one that would catch it.

#[test]
fn defeat_without_the_principal_check_the_broker_signs_a_wrong_account() {
    let fx = fx();
    let a = adapter(&fx.stg, "staging", "deploy-staging", Defeat::AnyPrincipal);
    // The honest test above asserts NotIssued. Here the broker signs it.
    let i = a
        .issue_as(&intent("staging", 120, now()), Some("deploy-prod"))
        .unwrap();
    // Only the server's principals list still stops it.
    assert!(refused(&fx, &i));
}

#[test]
fn defeat_a_revoke_that_never_publishes_claims_confirmed_while_the_login_still_works() {
    let fx = fx();
    let a = adapter(
        &fx.stg,
        "staging",
        "deploy-staging",
        Defeat::SkipPublishAndConfirm,
    );
    let i = a.issue(&intent("staging", 300, now())).unwrap();
    let r = a.revoke_report(&i.grant.handle, None);
    assert_eq!(r.new_auth, RevokeOutcome::Confirmed, "the lie");
    // The honest test asserts a refused login after Confirmed. This one works.
    let (line, s) = try_login(&fx, &i, "echo ccsd-ok");
    assert_eq!(line.as_deref(), Some("ccsd-ok"), "the claim was false");
    s.close();
}

#[test]
fn defeat_a_report_that_claims_the_session_ended_is_contradicted_by_the_open_session() {
    let fx = fx();
    let a = adapter(
        &fx.stg,
        "staging",
        "deploy-staging",
        Defeat::ClaimTerminated,
    );
    let i = a.issue(&intent("staging", 300, now())).unwrap();
    let (up, mut open) = try_login(&fx, &i, "echo up; while true; do echo tick; sleep 1; done");
    assert_eq!(up.as_deref(), Some("up"));
    let r = a.revoke_report(&i.grant.handle, None);
    assert!(
        r.remote_terminated,
        "the lie: the honest test asserts false"
    );
    assert_eq!(
        open.read_line().as_deref(),
        Some("tick"),
        "the session never ended"
    );
    open.close();
}
