//! The remote operator seal over an ssh-forwarded Unix socket, between two
//! containers with real OpenSSH (feature `ccsd-operator-seal-remote-over-ssh`,
//! profile `operator-seal-remote-ssh`, ADR 0022 item 8). A hand run: it starts
//! Docker containers, which the CI image refuses (no nested containers), so
//! `ci/not-run-in-ci.tsv` names every test here. The CI half is
//! `remote_seal_relay_process.rs`.
//!
//! ```sh
//! cargo test -p ccsd-core --test remote_seal_ssh_process -- --ignored --nocapture --test-threads=1
//! ```
//!
//! HOST TIER: `two-container-local` over ssh, on the harness of
//! `two_host_process.rs` (`support/two_host.rs`): two containers, each with its
//! own network, mount and UTS namespace, address, 0700 directory (its disk) and
//! host identity, checked by `two_host_evidence` on every run. ONE KERNEL IS
//! SHARED, so host root is not contained.
//!
//! THE PROFILE. Host A runs `ccsd` and its store, and `sshd` (from the pinned
//! image `tests/fixtures/ssh-seal/Dockerfile`, as the invoking UID, with
//! `StreamLocalBindUnlink yes` and `StreamLocalBindMask 0177`). Host B, the
//! operator's control host, runs `ccsd-seal-service` and
//! `ssh -N -o ExitOnForwardFailure=yes -o ServerAliveInterval=5
//! -o ServerAliveCountMax=3 -o StrictHostKeyChecking=yes -R A_SOCK:B_SOCK` to
//! A's sshd. Nothing else joins them: core on A reaches the service only
//! through the forwarded socket. `ccsd` on A starts with `--seal-service
//! A_SOCK --seal-service-uid <the ssh login UID> --seal-service-key <the
//! service's public key>`. The pinned key makes the ssh hop an untrusted
//! transport (ADR 0038).
//!
//! ONE UID: the host has one usable account, so the ssh login user on A, the
//! ssh client on B, the service and core are all the invoking UID. The UID
//! check is shown by a core that names another UID and refuses to start.
//!
//! NOT PROVEN: separate machines or kernels, a second UID, a real switch, a
//! hardware seal, resistance to root on host A (none is claimed).

// The software seal is retired from every supported path (feature
// `ccsd-software-seal-retired`). This test starts `ccsd` on the software KEK
// with `--test-software-seal`, which only a `test-software-seal` build has.
#![cfg(feature = "test-software-seal")]

mod support;
#[path = "support/two_host.rs"]
mod two_host;

use std::collections::BTreeSet;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use support::LISTEN_WAIT;
use two_host::{
    bin, contains, dk, docker, files, hex, me, private, unhex16, wait_for, Host, Pair, PairSpec,
    Proc,
};

use ccsd_core::operator_seal::{OperatorSeal, SealPeer, UnixTransport};
use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_core::seal::{Binding, SealBackend};
use ccsd_protocol::{read_frame, write_frame, Frame, Message, SecretBytes};

/// Built from `tests/fixtures/ssh-seal/Dockerfile` when missing.
const IMAGE: &str = "ccsd-ssh-seal:1";
/// The image ID the recorded hand run used (`ccsd/docs/hand-runs/remote-seal-ssh-2026-12-12.log`).
/// A rebuild gets another ID (apt is not reproducible); the run prints the ID it used.
const HAND_RUN_IMAGE_ID: &str =
    "sha256:5df8caf07d6006980aa96ae08630469d7f1f7a5bf17e341d2d8e8a3e8dd0c85c";
const SSH_PORT: u16 = 2222;
const PW: &[u8] = b"SYNTHETIC-REMOTE-SEAL-SSH-SECRET-0c5d7e";
const ROLE: &str = "/db/app/role";
/// IO_TIMEOUT (5 s) and DURABLE_TIMEOUT (30 s) of `operator_seal.rs`, each
/// with 2 s of margin.
const READ_BOUND: Duration = Duration::from_secs(7);
const DURABLE_BOUND: Duration = Duration::from_secs(32);
/// The data key the in-host client seals in the impostor runs.
const DATA_KEY: &[u8] = b"SYNTHETIC-DATA-KEY-FOR-THE-IMPOSTOR-9";

fn image() {
    static BUILD: std::sync::Once = std::sync::Once::new();
    BUILD.call_once(|| {
        if !docker(&["image", "inspect", IMAGE]).status.success() {
            let dir = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
                .join("tests/fixtures/ssh-seal");
            dk(&["build", "-t", IMAGE, &dir.display().to_string()]);
        }
        let id = dk(&["image", "inspect", "--format", "{{.Id}}", IMAGE]);
        println!(
            "image {IMAGE} id {id} (the recorded hand run used {HAND_RUN_IMAGE_ID}{})",
            if id == HAND_RUN_IMAGE_ID {
                ", the same"
            } else {
                ", a rebuild"
            }
        );
    });
}

// ---- the wire ----------------------------------------------------------------

fn call(socket: &Path, message: Message) -> Option<Message> {
    let mut s = UnixStream::connect(socket).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(300))).ok()?;
    write_frame(
        &mut s,
        &Frame {
            request_id: [3; 16],
            message,
        },
    )
    .ok()?;
    read_frame(&mut s).ok().map(|f| f.message)
}

fn must(socket: &Path, message: Message) -> Message {
    call(socket, message).unwrap_or_else(|| panic!("no answer on {}", socket.display()))
}

fn policy(store: [u8; 16]) -> Vec<u8> {
    Policy {
        store_id: store,
        policy_epoch: 1,
        roster_epoch: 1,
        mode: Mode::Development,
        rules: vec![Rule {
            id: "release".into(),
            kind: RuleKind::Allow,
            selectors: Selectors {
                actions: BTreeSet::from([Action::Release]),
                uids: BTreeSet::from([me()]),
                paths: BTreeSet::from(["/db/**".to_string()]),
                tiers: BTreeSet::from([0, 1]),
            },
            constraints: Constraints {
                delivery_modes: Some(BTreeSet::from([DeliveryMode::SocketRelease])),
                ..Default::default()
            },
        }],
        sources: Default::default(),
    }
    .encode()
}

fn release(socket: &Path) -> Option<Message> {
    call(socket, Message::SecretRelease { path: ROLE.into() })
}

fn timed_release(socket: &Path) -> (Option<Message>, Duration) {
    let t = Instant::now();
    let m = release(socket);
    (m, t.elapsed())
}

fn released(m: &Option<Message>) -> bool {
    matches!(m, Some(Message::SecretReleased { secret, .. }) if secret.expose() == PW)
}

fn refused_with(m: &Option<Message>, why: &str) -> bool {
    matches!(m, Some(Message::RuntimeRefused { reason, .. }) if reason.contains(why))
}

// ---- the in-host seal client -----------------------------------------------------

/// Client mode of this test binary, run inside host A by [`client`]: core's
/// own seal client library on the forwarded socket. With no `RSS_CLIENT` it
/// does nothing, so a plain `--ignored` run passes it.
///
/// `RSS_CLIENT=durable`: connects while the forward runs, prints `connected`,
/// waits for the file `RSS_GO`, then makes one durable call (register) and
/// prints `durable <ms> <result>`.
///
/// `RSS_CLIENT=impostor`: connects as core does (`RSS_UID`, `RSS_KEY`), and
/// when connected registers and seals [`DATA_KEY`]. `RSS_DEFEAT=1` skips the
/// peer UID and key checks (`test-defeat-seal-peer-check`). Prints
/// `impostor accepted` when the data key was sealed by whoever holds the
/// socket, else `impostor refused <error>`.
#[test]
#[ignore = "client mode of the remote seal ssh hand run: runs only inside host A with RSS_CLIENT set"]
fn seal_client_entry() {
    let Ok(op) = std::env::var("RSS_CLIENT") else {
        return;
    };
    let sock = PathBuf::from(std::env::var("RSS_SOCK").unwrap());
    let uid: u32 = std::env::var("RSS_UID").unwrap().parse().unwrap();
    let key = std::env::var("RSS_KEY")
        .ok()
        .filter(|k| !k.is_empty())
        .map(|k| {
            let mut b = [0u8; 32];
            for (i, x) in b.iter_mut().enumerate() {
                *x = u8::from_str_radix(&k[2 * i..2 * i + 2], 16).unwrap();
            }
            b
        });
    let peer = SealPeer { uid, key };
    match op.as_str() {
        "durable" => {
            let mut instance = [0u8; 16];
            getrandom::fill(&mut instance).unwrap();
            let seal = OperatorSeal::connect_peer(&sock, instance, &peer).unwrap();
            println!("connected");
            let go = PathBuf::from(std::env::var("RSS_GO").unwrap());
            wait_for("the go file", Duration::from_secs(600), || {
                go.exists().then_some(())
            });
            let t = Instant::now();
            let r = seal.register([0xee; 16], 1);
            println!("durable {} {r:?}", t.elapsed().as_millis());
        }
        "impostor" => {
            #[allow(unused_mut)]
            let mut t = UnixTransport::new(&sock, peer);
            t.defeat_peer_check = std::env::var("RSS_DEFEAT").is_ok_and(|v| v == "1");
            match OperatorSeal::connect(Box::new(t), [0xa1; 16]) {
                Err(e) => println!("impostor refused {e:?}"),
                Ok(s) => {
                    let store = [0xa2; 16];
                    let r = s.register(store, 1).and_then(|_| {
                        s.seal(
                            DATA_KEY,
                            &Binding {
                                store_id: store,
                                store_incarnation: 1,
                                key_id: [9; 16],
                                epoch: s.epoch(),
                                config_digest: s.config_digest(),
                            },
                        )
                    });
                    match r {
                        Ok(_) => println!("impostor accepted: it sealed a data key"),
                        Err(e) => println!("impostor refused {e:?}"),
                    }
                }
            }
        }
        other => panic!("unknown RSS_CLIENT {other}"),
    }
    println!("client done");
}

/// Starts [`seal_client_entry`] in host `h`.
fn client(h: &Host, name: &str, env: &[(&str, &str)]) -> Proc {
    let exe = std::env::current_exe().unwrap().display().to_string();
    h.spawn(
        name,
        &[
            exe,
            "--exact".into(),
            "seal_client_entry".into(),
            "--ignored".into(),
            "--nocapture".into(),
            "--test-threads=1".into(),
        ],
        env,
    )
}

// ---- the two hosts over ssh -----------------------------------------------------------

struct World {
    p: Pair,
    sshd: Proc,
    svc: Proc,
    tunnel: Option<Proc>,
    /// The service's public key, hex.
    key: String,
    /// The forwarded socket on host A, and the service socket on host B.
    a_sock: PathBuf,
    b_sock: PathBuf,
}

impl World {
    fn new(tag: &str) -> World {
        image();
        let p = match Pair::create(&spec(tag, false)) {
            Ok(p) => p,
            Err(e) => panic!("not two hosts: {}", e.1.join("; ")),
        };
        println!(
            "tier {} over ssh: core in {} ({}), seal service in {} ({})",
            p.tier, p.a.container, p.a.ip, p.b.container, p.b.ip
        );
        // Host A: its host key, made inside it, and sshd as the invoking UID.
        let sshd_dir = private(&p.a.p("sshd"));
        let (ok, t) = p.a.sh(&format!(
            "ssh-keygen -q -t ed25519 -N '' -f '{}'",
            sshd_dir.join("hostkey").display()
        ));
        assert!(ok, "host key: {t}");
        // Host B: the client key, made inside it.
        let ssh_dir = private(&p.b.p("ssh"));
        let (ok, t) = p.b.sh(&format!(
            "ssh-keygen -q -t ed25519 -N '' -f '{}'",
            ssh_dir.join("id").display()
        ));
        assert!(ok, "client key: {t}");
        // The controller trusts each side to the other: B's public key in A's
        // authorized_keys, A's host key in B's known_hosts.
        let auth = sshd_dir.join("authorized_keys");
        std::fs::copy(ssh_dir.join("id.pub"), &auth).unwrap();
        std::fs::set_permissions(&auth, std::fs::Permissions::from_mode(0o600)).unwrap();
        let host_pub = std::fs::read_to_string(sshd_dir.join("hostkey.pub")).unwrap();
        let host_pub: Vec<&str> = host_pub.split_whitespace().take(2).collect();
        std::fs::write(
            ssh_dir.join("known_hosts"),
            format!("[{}]:{SSH_PORT} {}\n", p.a.ip, host_pub.join(" ")),
        )
        .unwrap();
        let cfg = sshd_dir.join("sshd_config");
        std::fs::write(
            &cfg,
            format!(
                "Port {SSH_PORT}\nListenAddress 0.0.0.0\nHostKey {d}/hostkey\nPidFile {d}/sshd.pid\n\
                 AuthorizedKeysFile {d}/authorized_keys\nPasswordAuthentication no\n\
                 KbdInteractiveAuthentication no\nUsePAM no\nStrictModes no\nPermitTTY no\n\
                 X11Forwarding no\nAllowAgentForwarding no\n\
                 # OpenSSH refuses a streamlocal forward unless TCP forwarding is allowed\n\
                 # in the same direction.\n\
                 AllowTcpForwarding remote\nAllowStreamLocalForwarding remote\n\
                 StreamLocalBindUnlink yes\nStreamLocalBindMask 0177\nLogLevel DEBUG1\n",
                d = sshd_dir.display()
            ),
        )
        .unwrap();
        let sshd = p.a.spawn(
            "sshd",
            &[
                "/usr/sbin/sshd".into(),
                "-D".into(),
                "-e".into(),
                "-f".into(),
                cfg.display().to_string(),
            ],
            &[],
        );
        sshd.wait_line("Server listening")
            .unwrap_or_else(|e| panic!("sshd: {e}"));
        // Host B: the seal service, allowing the UID its ssh client runs as.
        let b_sock = p.b.p("seal.sock");
        let svc = p.b.spawn(
            "seal",
            &[
                bin("ccsd-seal-service"),
                "--dir".into(),
                private(&p.b.p("seal")).display().to_string(),
                "--socket".into(),
                b_sock.display().to_string(),
                "--allow-uid".into(),
                me().to_string(),
            ],
            &[],
        );
        svc.wait_line("listening on")
            .unwrap_or_else(|e| panic!("seal service: {e}"));
        let key = svc
            .log()
            .lines()
            .find_map(|l| l.split("public key ").nth(1))
            .unwrap()
            .trim()
            .to_string();
        let mut w = World {
            a_sock: p.a.p("seal.sock"),
            b_sock,
            p,
            sshd,
            svc,
            tunnel: None,
            key,
        };
        w.connect();
        w
    }

    /// Starts the ssh client on host B and waits until the forwarded socket
    /// on host A answers.
    fn connect(&mut self) {
        let d = self.p.b.p("ssh");
        let argv: Vec<String> = [
            "ssh",
            "-N",
            "-F",
            "none",
            "-i",
            &d.join("id").display().to_string(),
            "-o",
            &format!("UserKnownHostsFile={}", d.join("known_hosts").display()),
            "-o",
            "StrictHostKeyChecking=yes",
            "-o",
            "BatchMode=yes",
            "-o",
            "ExitOnForwardFailure=yes",
            "-o",
            "ServerAliveInterval=5",
            "-o",
            "ServerAliveCountMax=3",
            "-p",
            &SSH_PORT.to_string(),
            "-R",
            &format!("{}:{}", self.a_sock.display(), self.b_sock.display()),
            &format!("tester@{}", self.p.a.ip),
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        // A fresh listener, not a stale socket file or the listener of a
        // session whose network was cut: sshd logs each one it opens.
        let before = self.forwards();
        let tunnel = self.p.b.spawn("ssh", &argv, &[]);
        wait_for("the forwarded socket", LISTEN_WAIT, || {
            assert!(tunnel.alive(), "ssh exited: {}", tunnel.log());
            (self.forwards() > before && UnixStream::connect(&self.a_sock).is_ok()).then_some(())
        });
        self.tunnel = Some(tunnel);
    }

    /// How many forwarded socket listeners sshd on host A has opened.
    fn forwards(&self) -> usize {
        self.sshd
            .log()
            .matches("Local forwarding listening on path")
            .count()
    }

    /// The ssh client on host B dies.
    fn drop_tunnel(&mut self) {
        if let Some(t) = self.tunnel.take() {
            t.kill();
        }
    }

    fn seal_flags(&self, uid: u32) -> Vec<String> {
        vec![
            "--seal-service".into(),
            self.a_sock.display().to_string(),
            "--seal-service-uid".into(),
            uid.to_string(),
            "--seal-service-key".into(),
            self.key.clone(),
        ]
    }

    fn core_sock(&self) -> PathBuf {
        self.p.a.p("core.sock")
    }

    fn store(&self) -> PathBuf {
        self.p.a.p("store")
    }

    /// Starts `ccsd` on host A with `extra` after the common flags.
    fn core(&self, name: &str, extra: &[String]) -> Result<Proc, String> {
        let sock = self.core_sock();
        let _ = std::fs::remove_file(&sock);
        let uid = me().to_string();
        let mut argv = vec![
            bin("ccsd"),
            "--socket".into(),
            sock.display().to_string(),
            "--allow-uid".into(),
            uid.clone(),
            "--admin".into(),
            uid.clone(),
            "--responder".into(),
            uid,
            "--store".into(),
            self.store().display().to_string(),
        ];
        if !extra.iter().any(|a| a == "--seal-service") {
            argv.push("--test-software-seal".into());
        }
        argv.extend(extra.iter().cloned());
        let proc = self.p.a.spawn(name, &argv, &[]);
        proc.wait_line("listening on")?;
        Ok(proc)
    }

    /// A new store on host A through the forward, with a policy, an
    /// initialized vault and [`PW`] at [`ROLE`]: the daemon and the store ID.
    fn new_store(&self) -> (Proc, [u8; 16]) {
        let d = self
            .core(
                "ccsd",
                &[vec!["--create-store".to_string()], self.seal_flags(me())].concat(),
            )
            .unwrap_or_else(|e| panic!("core on host A: {e}"));
        let id = stock(&self.core_sock(), &d);
        (d, id)
    }

    fn reopen_flags(&self, id: [u8; 16]) -> Vec<String> {
        [
            vec!["--store-id".to_string(), hex(&id)],
            self.seal_flags(me()),
        ]
        .concat()
    }

    /// The bytes of the service's KEK on host B (the 32 key bytes after the
    /// 16-byte header of `software.kek`).
    fn service_kek(&self) -> Vec<u8> {
        let k = std::fs::read(self.p.b.p("seal/software.kek")).unwrap();
        assert_eq!(k.len(), 48);
        k[16..].to_vec()
    }

    /// No file on host A's disk holds `kek`, and no KEK file is anywhere in
    /// host A's own view.
    fn no_kek_on_a(&self, kek: &[u8], what: &str) {
        for f in files(&self.p.a.root) {
            let b = std::fs::read(&f).unwrap_or_default();
            assert!(!contains(&b, kek), "{what} is on host A: {}", f.display());
        }
        let (_, found) = self
            .p
            .a
            .sh("find / -xdev -name 'software.kek*' 2>/dev/null");
        assert!(found.trim().is_empty(), "a KEK file on host A: {found}");
        // The byte scan finds what is there: a planted copy is found.
        let marker = self.p.a.p("scan-marker");
        std::fs::write(&marker, kek).unwrap();
        assert!(
            files(&self.p.a.root)
                .iter()
                .any(|f| contains(&std::fs::read(f).unwrap_or_default(), kek)),
            "the byte scan of host A finds nothing at all"
        );
        std::fs::remove_file(&marker).unwrap();
        println!(
            "byte scan of host A ({} files): no copy of {what}",
            files(&self.p.a.root).len()
        );
    }
}

fn spec(tag: &str, one_namespace: bool) -> PairSpec<'_> {
    PairSpec {
        prefix: "rss",
        tag,
        image: IMAGE,
        one_namespace,
        passwd: true,
    }
}

fn store_id_of(d: &Proc) -> [u8; 16] {
    let log = d.log();
    let line = log
        .lines()
        .find(|l| l.contains("created store"))
        .unwrap_or_else(|| panic!("no created store line: {log}"));
    unhex16(line.rsplit(' ').next().unwrap())
}

/// Policy, vault and [`PW`] on a just-created store; returns its ID.
fn stock(sock: &Path, d: &Proc) -> [u8; 16] {
    let id = store_id_of(d);
    assert!(matches!(
        must(sock, Message::PolicyApply { policy: policy(id) }),
        Message::PolicyApplied { .. }
    ));
    assert_eq!(must(sock, Message::VaultInit), Message::ControlOk);
    assert!(matches!(
        must(
            sock,
            Message::SecretStore {
                owner_uid: me(),
                path: ROLE.into(),
                secret: SecretBytes::new(PW.to_vec()),
            }
        ),
        Message::VaultVersion { .. }
    ));
    assert!(released(&release(sock)), "no release after the store");
    id
}

/// `ccsd-ctl` on host A against its core.
fn ctl(w: &World, args: &[&str]) -> (bool, String) {
    let mut argv = vec![
        bin("ccsd-ctl"),
        "--socket".into(),
        w.core_sock().display().to_string(),
    ];
    argv.extend(args.iter().map(|s| s.to_string()));
    w.p.a.run(&argv, None)
}

/// The defeat runs pass only because their switch disables a check. With
/// `RSS_SWITCH_OFF=1` each runs with its switch removed and must fail: that
/// is the run the test plan asks for.
fn switch_on() -> bool {
    let on = std::env::var_os("RSS_SWITCH_OFF").is_none();
    if !on {
        println!("RSS_SWITCH_OFF: the defeat switch is removed; this defeat run must fail");
    }
    on
}

fn no_secret_in(said: &[String]) {
    let pw = std::str::from_utf8(PW).unwrap();
    for s in said {
        assert!(!s.contains(pw), "the secret is in output: {s}");
    }
}

// ---- the tests ----------------------------------------------------------------

#[test]
#[ignore = "remote seal ssh hand run: starts Docker containers (no nested containers in CI)"]
fn remote_seal_over_ssh_inits_the_vault_and_releases_through_the_forward() {
    let w = World::new("init");
    let m = std::fs::symlink_metadata(&w.a_sock).unwrap();
    println!(
        "forwarded socket {} on host A: mode {:o}, owner UID {}",
        w.a_sock.display(),
        m.permissions().mode() & 0o7777,
        m.uid()
    );
    let (d, id) = w.new_store();
    assert!(released(&release(&w.core_sock())));
    println!(
        "store {} on host A: VaultInit, store and release through the ssh forward",
        hex(&id)
    );
    assert!(!w.store().join("kek").exists(), "a software KEK dir on A");
    w.no_kek_on_a(&w.service_kek(), "the service's KEK");
    let hits = w.p.a.grep_all(PW);
    assert!(hits.is_empty(), "plaintext on host A: {hits}");
    no_secret_in(&[d.log(), w.svc.log(), w.sshd.log()]);
    println!("PASS remote_seal_over_ssh_inits_the_vault_and_releases_through_the_forward");
}

#[test]
#[ignore = "remote seal ssh hand run: starts Docker containers (no nested containers in CI)"]
fn remote_seal_over_ssh_migrates_a_software_sealed_store_and_erase_retired_leaves_no_kek_on_a() {
    let w = World::new("migrate");
    // A store on host A with the software seal: no --seal-service, so the KEK
    // sits in the store's own kek directory (the development default).
    let d = w
        .core("ccsd", &["--create-store".to_string()])
        .unwrap_or_else(|e| panic!("software-sealed core: {e}"));
    let id = stock(&w.core_sock(), &d);
    let old = std::fs::read(w.store().join("kek/software.kek")).unwrap();
    assert_eq!(old.len(), 48);
    let old_kek = old[16..].to_vec();
    let pid = d.pid().unwrap();

    // The move to the service on host B, over the forward.
    let (ok, t) = ctl(&w, &["seal", "migrate", &w.a_sock.display().to_string()]);
    assert!(ok, "seal migrate: {t}");
    println!("seal migrate {}: {}", w.a_sock.display(), t.trim());
    // The same process serves right after the move: no restart to serve.
    assert!(
        released(&release(&w.core_sock())),
        "no release after the move"
    );
    assert!(d.alive() && d.pid().unwrap() == pid);
    println!(
        "after the move: the same ccsd process (pid {pid}) serves; no restart was needed to serve"
    );

    // The old command line (no --seal-service) no longer starts: the restart
    // that changes the flags IS needed before the next start.
    d.stop();
    let e = w
        .core("ccsd-software", &["--store-id".to_string(), hex(&id)])
        .err()
        .expect("the software-sealed command line started after the move");
    println!(
        "restart with the old flags refused: {}",
        e.lines().last().unwrap_or("")
    );
    let d = w
        .core("ccsd", &w.reopen_flags(id))
        .unwrap_or_else(|e| panic!("restart with --seal-service: {e}"));
    assert!(released(&release(&w.core_sock())));
    println!("restart with --seal-service over the forward: serves");

    // The old KEK is erased, and no copy is left on host A.
    let (ok, t) = ctl(&w, &["seal", "erase-retired"]);
    assert!(ok, "seal erase-retired: {t}");
    println!("seal erase-retired: {}", t.trim());
    assert!(!w.store().join("kek/software.kek").exists());
    assert!(
        released(&release(&w.core_sock())),
        "the secret stored before the move"
    );
    w.no_kek_on_a(&old_kek, "the old software KEK");
    w.no_kek_on_a(&w.service_kek(), "the service's KEK");
    no_secret_in(&[d.log(), w.svc.log(), t]);
    println!("PASS remote_seal_over_ssh_migrates_a_software_sealed_store_and_erase_retired_leaves_no_kek_on_a");
}

#[test]
#[ignore = "remote seal ssh hand run: starts Docker containers (no nested containers in CI)"]
fn a_dropped_tunnel_is_unavailable_with_no_local_fallback_and_recovers_on_reconnect() {
    let mut w = World::new("drop");
    let (d, _) = w.new_store();
    let pid = d.pid().unwrap();
    w.drop_tunnel();
    let (m, took) = timed_release(&w.core_sock());
    println!("ssh client on host B killed: release refused after {took:?}: {m:?}");
    assert!(refused_with(&m, "Unavailable"), "{m:?}");
    assert!(took < READ_BOUND, "refused after {took:?}");
    assert!(!w.store().join("kek").exists(), "a local KEK appeared");
    w.connect();
    let (m, _) = timed_release(&w.core_sock());
    assert!(released(&m), "after ssh reconnected: {m:?}");
    assert!(d.alive() && d.pid().unwrap() == pid, "ccsd was restarted");
    println!("ssh reconnected: the next release succeeds in the same ccsd process (pid {pid}); no restart is needed");
    no_secret_in(&[d.log()]);
    println!(
        "PASS a_dropped_tunnel_is_unavailable_with_no_local_fallback_and_recovers_on_reconnect"
    );
}

#[test]
#[ignore = "remote seal ssh hand run: starts Docker containers (no nested containers in CI)"]
fn a_cut_network_holds_the_5_and_30_second_bounds_over_ssh() {
    let mut w = World::new("cut");
    let (d, _) = w.new_store();
    let pid = d.pid().unwrap();
    // Two durable clients on host A, connected while the forward runs: one
    // pinned to the service key as core is, one with no pinned key, which
    // sends its request at once and waits the durable bound.
    let go = w.p.a.p("go");
    let uid = me().to_string();
    let (sock, gos) = (w.a_sock.display().to_string(), go.display().to_string());
    let mut clients = vec![];
    for (name, key) in [("durable-pinned", w.key.as_str()), ("durable-bare", "")] {
        let c = client(
            &w.p.a,
            name,
            &[
                ("RSS_CLIENT", "durable"),
                ("RSS_SOCK", &sock),
                ("RSS_UID", &uid),
                ("RSS_KEY", key),
                ("RSS_GO", &gos),
            ],
        );
        c.wait_line("connected")
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        clients.push((name, c));
    }
    // Host B leaves the network. Its ssh client still runs.
    w.p.b.cut(&w.p.net);
    let cut_at = Instant::now();
    assert!(w.tunnel.as_ref().unwrap().alive(), "ssh died at the cut");
    std::fs::write(&go, "go").unwrap();
    let (m, took) = timed_release(&w.core_sock());
    println!("network cut (host B disconnected, ssh still running): release refused after {took:?}: {m:?}");
    assert!(refused_with(&m, "Unavailable"), "{m:?}");
    assert!(took < READ_BOUND, "refused after {took:?}");
    for (name, c) in &clients {
        c.wait_line("client done")
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let log = c.log();
        let line = log
            .lines()
            .find_map(|l| l.find("durable ").map(|i| l[i..].to_string()))
            .unwrap_or_else(|| panic!("{name}: no durable line: {log}"));
        let mut parts = line.splitn(3, ' ');
        parts.next();
        let ms: u64 = parts.next().unwrap().parse().unwrap();
        let result = parts.next().unwrap();
        println!("network cut: durable register ({name}) refused after {ms} ms: {result}");
        assert_eq!(result, "Err(Unavailable)", "{name}");
        assert!(Duration::from_millis(ms) < DURABLE_BOUND, "{name}: {ms} ms");
    }
    // The repair: host B rejoins. ServerAlive ends a client whose server went
    // silent (5 s x 3); a supervisor starts it again, as here.
    w.p.b.heal(&w.p.net);
    let ssh_alive = w.tunnel.as_ref().unwrap().alive();
    println!(
        "repair after {:?}: ssh client {}",
        cut_at.elapsed(),
        if ssh_alive {
            "still running"
        } else {
            "had exited (ServerAlive)"
        }
    );
    w.drop_tunnel();
    w.connect();
    let (m, _) = timed_release(&w.core_sock());
    assert!(released(&m), "after the repair: {m:?}");
    assert!(d.alive() && d.pid().unwrap() == pid, "ccsd was restarted");
    println!("repaired: the next release succeeds in the same ccsd process (pid {pid})");
    println!("PASS a_cut_network_holds_the_5_and_30_second_bounds_over_ssh");
}

#[test]
#[ignore = "remote seal ssh hand run: starts Docker containers (no nested containers in CI)"]
fn the_uid_check_holds_for_a_forwarded_socket() {
    let w = World::new("uid");
    let m = std::fs::symlink_metadata(&w.a_sock).unwrap();
    assert_eq!(m.uid(), me(), "the forwarded socket's owner");
    assert_eq!(
        m.permissions().mode() & 0o777,
        0o600,
        "StreamLocalBindMask 0177"
    );
    println!(
        "forwarded socket owned by UID {} (the ssh login user), mode 0600",
        m.uid()
    );
    let (d, id) = w.new_store();
    println!("ccsd with --seal-service-uid {} serves", me());
    d.stop();
    let other = me() + 1;
    let e = w
        .core(
            "ccsd-other-uid",
            &[
                vec!["--store-id".to_string(), hex(&id)],
                w.seal_flags(other),
            ]
            .concat(),
        )
        .err()
        .expect("ccsd started with another --seal-service-uid");
    assert!(
        e.contains("--seal-service-uid"),
        "the flag is not named: {e}"
    );
    println!(
        "ccsd with --seal-service-uid {other} refused to start: {}",
        e.lines()
            .find(|l| l.contains("--seal-service-uid"))
            .unwrap_or("")
    );
    let d = w
        .core("ccsd", &w.reopen_flags(id))
        .unwrap_or_else(|e| panic!("reopen: {e}"));
    assert!(released(&release(&w.core_sock())));
    no_secret_in(&[d.log()]);
    println!("PASS the_uid_check_holds_for_a_forwarded_socket");
}

/// A same-UID process on host A takes the forwarded path with a seal service
/// of its own key. Returns the world, core and the impostor.
fn impostor(tag: &str) -> (World, Proc, Proc) {
    let w = World::new(tag);
    let (d, _) = w.new_store();
    // While the tunnel runs, a process of the same UID unlinks the forwarded
    // socket and binds its own service there.
    std::fs::remove_file(&w.a_sock).unwrap();
    let fake = w.p.a.spawn(
        "impostor",
        &[
            bin("ccsd-seal-service"),
            "--dir".into(),
            private(&w.p.a.p("fake")).display().to_string(),
            "--socket".into(),
            w.a_sock.display().to_string(),
            "--allow-uid".into(),
            me().to_string(),
        ],
        &[],
    );
    fake.wait_line("listening on")
        .unwrap_or_else(|e| panic!("impostor: {e}"));
    let fake_key = fake
        .log()
        .lines()
        .find_map(|l| l.split("public key ").nth(1))
        .unwrap()
        .trim()
        .to_string();
    assert_ne!(fake_key, w.key);
    println!(
        "impostor service on host A at {} with its own key {fake_key}",
        w.a_sock.display()
    );
    (w, d, fake)
}

/// The in-host client against the impostor, as core connects: what it printed.
fn impostor_client(w: &World, defeat: bool) -> String {
    let c = client(
        &w.p.a,
        if defeat { "client-defeat" } else { "client" },
        &[
            ("RSS_CLIENT", "impostor"),
            ("RSS_SOCK", &w.a_sock.display().to_string()),
            ("RSS_UID", &me().to_string()),
            ("RSS_KEY", &w.key),
            ("RSS_DEFEAT", if defeat { "1" } else { "0" }),
        ],
    );
    c.wait_line("client done")
        .unwrap_or_else(|e| panic!("client: {e}"));
    // libtest may print its `test ... ` prefix on the same line.
    let log = c.log();
    log.lines()
        .find_map(|l| l.find("impostor ").map(|i| l[i..].to_string()))
        .unwrap_or_else(|| panic!("no impostor line: {log}"))
}

#[test]
#[ignore = "remote seal ssh hand run: starts Docker containers (no nested containers in CI)"]
fn an_impostor_service_on_the_forwarded_path_is_refused() {
    let (w, d, fake) = impostor("imp");
    let m = release(&w.core_sock());
    println!("release under the impostor: {m:?}");
    assert!(refused_with(&m, "ServiceNotAuthenticated"), "{m:?}");
    assert!(!released(&m));
    let said = impostor_client(&w, false);
    println!("core's seal client, checks on: {said}");
    assert!(said.contains("refused ServiceNotAuthenticated"), "{said}");
    // A restart under the impostor does not start, and says why.
    let id = store_id_of(&d);
    d.stop();
    let e = w
        .core("ccsd-again", &w.reopen_flags(id))
        .err()
        .expect("ccsd started under the impostor");
    assert!(e.contains("ServiceNotAuthenticated"), "{e}");
    println!(
        "restart under the impostor refused: {}",
        e.lines().last().unwrap_or("")
    );
    no_secret_in(&[d.log(), fake.log()]);
    println!("PASS an_impostor_service_on_the_forwarded_path_is_refused");
}

#[test]
#[ignore = "remote seal ssh hand run: starts Docker containers (no nested containers in CI)"]
fn defeat_run_a_core_without_the_peer_check_accepts_the_impostor() {
    let (w, _d, _fake) = impostor("impd");
    let said = impostor_client(&w, switch_on());
    println!("core's seal client, peer check skipped: {said}");
    // The refusal of the test above fails here: the impostor sealed the key.
    assert!(said.contains("impostor accepted"), "{said}");
    println!("PASS defeat_run_a_core_without_the_peer_check_accepts_the_impostor");
}

/// A running core whose tunnel is down, with a copy of the service's KEK
/// planted in its store's kek directory (`DIR/kek`), where a
/// careless move might leave one. Returns the world, core and store ID.
fn planted(tag: &str) -> (World, Proc, [u8; 16]) {
    let mut w = World::new(tag);
    let (d, id) = w.new_store();
    w.drop_tunnel();
    let dir = private(&w.store().join("kek"));
    let f = dir.join("software.kek");
    std::fs::copy(w.p.b.p("seal/software.kek"), &f).unwrap();
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
    println!("tunnel down; the service's KEK planted at {}", f.display());
    (w, d, id)
}

#[test]
#[ignore = "remote seal ssh hand run: starts Docker containers (no nested containers in CI)"]
fn a_planted_kek_on_a_is_never_used() {
    let (w, d, id) = planted("plant");
    let m = release(&w.core_sock());
    println!("running ccsd, tunnel down, KEK planted: {m:?}");
    assert!(refused_with(&m, "Unavailable"), "{m:?}");
    d.stop();
    let e = w
        .core("ccsd-again", &w.reopen_flags(id))
        .err()
        .expect("ccsd started with its seal service unreachable");
    println!(
        "restart with --seal-service, tunnel down, KEK planted: refused: {}",
        e.lines().last().unwrap_or("")
    );
    no_secret_in(&[d.log(), e]);
    println!("PASS a_planted_kek_on_a_is_never_used");
}

#[test]
#[ignore = "remote seal ssh hand run: starts Docker containers (no nested containers in CI)"]
fn defeat_run_a_core_with_the_local_fallback_opens_the_vault_with_the_planted_kek() {
    let (w, d, id) = planted("plantd");
    d.stop();
    let mut flags = w.reopen_flags(id);
    if switch_on() {
        flags.push("--test-defeat-seal-fallback".to_string());
    }
    let _d = w
        .core("ccsd-fallback", &flags)
        .unwrap_or_else(|e| panic!("the defeat run did not start with the tunnel down: {e}"));
    let _ = call(&w.core_sock(), Message::ConfirmReconcile);
    let m = release(&w.core_sock());
    // The refusals of the test above fail here: the planted KEK opened it.
    assert!(released(&m), "the defeat run did not release: {m:?}");
    println!("defeat run: with the fallback switch ccsd started with the tunnel down and released the secret from the planted KEK");
    println!("PASS defeat_run_a_core_with_the_local_fallback_opens_the_vault_with_the_planted_kek");
}

#[test]
#[ignore = "remote seal ssh hand run: starts Docker containers (no nested containers in CI)"]
fn defeat_run_one_network_namespace_is_refused_as_two_container_evidence() {
    image();
    let why = match Pair::create(&spec("onens", switch_on())) {
        Ok(p) => panic!("one namespace was accepted as two hosts at tier {}", p.tier),
        Err(e) => e.1.clone(),
    };
    let all = why.join("; ");
    for want in [
        "network namespace",
        "network address",
        "host identity",
        "disk",
    ] {
        assert!(all.contains(want), "no refusal for {want}: {all}");
    }
    println!("PASS defeat_run_one_network_namespace_is_refused_as_two_container_evidence");
}
