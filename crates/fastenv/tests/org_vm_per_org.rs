// org_vm_per_org.rs (tests/) — probes for the per-org VM lifecycle, the guest control channel and
// the cleanup operation (fastenv-ext-vm-per-org).
//
// Canonical docs: crates/fastenv/docs/ext-vm-design.md, "Evidence and its limits".
//
// ADVISORY EVIDENCE. The VMM is a STAND-IN: this test binary started again on `standin_guest`. It
// reads the real Firecracker config document, reads the identity drive with
// `ConfigDrive::read`, binds the vsock path and serves `GuestAgent` over it. No kernel boots, no
// Firecracker runs and no KVM is used, so no microVM boundary, no real guest agent and no real
// vsock is shown. What is real: processes, process identity, signals, unix sockets, file locks,
// the HMAC frames, the per-boot key and the isolation inventory.
//
// Defeat runs: `defeat_*` tests change the org lookup, the volume, the identity drive or the socket
// to another org's and require the check to name it. Each sits next to a clean control.

use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use fastenv::org_vm::{
    classify_host, missing_prerequisites, ImagePins, Launcher, OrgId, OrgVmCeilings, OrgVmConfig,
    OrgVmError, OrgVmLimits, OrgVmState, OrgVmStatus, OrgVmSupervisor, ViolationKind,
};
use fastenv::org_vm_guest::{
    write_frame, ChannelError, ChannelKey, ConfigDrive, Direction, GuestAgent, GuestChannel,
};
use fastenv::placement::{OrgVmLifecycle, OrgVmPrerequisite, PlacementIntent};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

const STANDIN_CONFIG: &str = "ORGVM_GUEST_STANDIN_CONFIG";
const PORT: u32 = 5000;

#[test]
fn standin_guest() {
    let Some(cfg) = std::env::var_os(STANDIN_CONFIG) else {
        return;
    };
    run_standin(Path::new(&cfg));
}

fn run_standin(config: &Path) -> ! {
    let doc: Value = serde_json::from_slice(&fs::read(config).expect("config")).expect("json");
    let drive_path = doc["drives"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["drive_id"] == "config")
        .map(|d| PathBuf::from(d["path_on_host"].as_str().unwrap()))
        .expect("config drive");
    let mut agent = GuestAgent::new(ConfigDrive::read(&drive_path).expect("identity drive"));
    let uds = PathBuf::from(doc["vsock"]["uds_path"].as_str().unwrap());
    let listener = UnixListener::bind(&uds).expect("bind vsock");
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        match listener.accept() {
            Ok((mut s, _)) => {
                let _ = s.set_nonblocking(false);
                let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                let mut line = String::new();
                let ok = {
                    let mut r = BufReader::new(&s);
                    r.read_line(&mut line).is_ok()
                };
                if ok {
                    if let Some(port) = line.trim().strip_prefix("CONNECT ") {
                        let _ = writeln!(s, "OK {port}");
                        // An authentication failure ends the connection. The agent keeps running.
                        let _ = agent.serve(&mut s);
                    }
                }
            }
            Err(_) => {
                if !config.exists() || Instant::now() > deadline {
                    std::process::exit(0);
                }
                thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

fn launcher() -> Launcher {
    Box::new(move |plan| {
        let mut c = Command::new(std::env::current_exe().unwrap());
        c.args(["--exact", "standin_guest", "--test-threads=1"])
            .arg(&plan.id_token)
            .env(STANDIN_CONFIG, &plan.config_file)
            .stdin(Stdio::null());
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&plan.log_file)
            .unwrap();
        c.stdout(Stdio::from(log.try_clone().unwrap()))
            .stderr(Stdio::from(log));
        c
    })
}

struct Tier {
    dir: TempDir,
    pins: ImagePins,
}

fn limits() -> OrgVmLimits {
    OrgVmLimits {
        vcpus: 1,
        mem_mib: 128,
        volume_bytes: 1 << 20,
        ingress_ports: vec![PORT],
    }
}

impl Tier {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("org-vm");
        let probe = OrgVmSupervisor::new(Self::cfg(
            &root,
            ImagePins {
                kernel_sha256: String::new(),
                rootfs_sha256: String::new(),
            },
            launcher(),
        ));
        let kernel = probe.store_image(b"approved kernel bytes").unwrap();
        let rootfs = probe.store_image(b"approved rootfs bytes").unwrap();
        Self {
            dir,
            pins: ImagePins {
                kernel_sha256: kernel,
                rootfs_sha256: rootfs,
            },
        }
    }
    fn root(&self) -> PathBuf {
        self.dir.path().join("org-vm")
    }
    fn cfg(root: &Path, pins: ImagePins, launcher: Launcher) -> OrgVmConfig {
        OrgVmConfig {
            root: root.to_path_buf(),
            pins,
            ceilings: OrgVmCeilings {
                max_vcpus: 2,
                max_mem_mib: 256,
                max_volume_bytes: 1 << 24,
            },
            boot_timeout: Duration::from_secs(20),
            stop_timeout: Duration::from_secs(5),
            launcher,
            prerequisites: Box::new(Vec::new),
        }
    }
    /// A supervisor over this tier. Building another one models a host supervisor restart.
    fn sup(&self) -> OrgVmSupervisor {
        OrgVmSupervisor::new(Self::cfg(&self.root(), self.pins.clone(), launcher()))
    }
    fn org_dir(&self, org: &str) -> PathBuf {
        self.root().join("orgs").join(org)
    }
    fn state(&self, org: &str) -> OrgVmState {
        serde_json::from_slice(&fs::read(self.org_dir(org).join("state.json")).unwrap()).unwrap()
    }
    fn drive(&self, org: &str) -> ConfigDrive {
        ConfigDrive::read(&self.org_dir(org).join("config.img")).unwrap()
    }
}

fn kind_of(e: &anyhow::Error) -> &OrgVmError {
    e.downcast_ref::<OrgVmError>()
        .unwrap_or_else(|| panic!("not an OrgVmError: {e:#}"))
}

fn kill9(pid: u32) {
    let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
}

fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn pid_of(st: &OrgVmState) -> u32 {
    st.vmm.as_ref().expect("a running VMM").pid
}

fn volume(t: &Tier, org: &str) -> PathBuf {
    t.org_dir(org).join("volume/data.img")
}

fn sha(path: &Path) -> String {
    hex::encode(Sha256::digest(fs::read(path).unwrap()))
}

// ---------------------------------------------------------------------------
// Two orgs, the authenticated channel, restart and recovery
// ---------------------------------------------------------------------------

#[test]
fn two_orgs_each_answer_only_on_their_own_authenticated_channel() {
    let t = Tier::new();
    let sup = t.sup();
    for o in ["pa-a", "pa-b"] {
        sup.provision(o, limits()).unwrap();
        sup.boot(o).unwrap();
    }
    for o in ["pa-a", "pa-b"] {
        let who = sup.guest_call(o, PORT, &json!({"op": "identity"})).unwrap();
        assert_eq!(who["org"], o);
        assert_eq!(who["generation"], 1);
        // The guest checks its own volume against the canary on its identity drive.
        let v = sup
            .guest_call(
                o,
                PORT,
                &json!({"op": "verify_volume", "path": volume(&t, o)}),
            )
            .unwrap();
        assert_eq!(v["volume"], "own", "{v}");
    }
    // The two orgs share no key, no canary and no socket.
    let (a, b) = (t.drive("pa-a"), t.drive("pa-b"));
    assert_ne!(a.key, b.key);
    assert_ne!(a.canary, b.canary);
    assert_ne!(
        t.org_dir("pa-a").join("v.sock"),
        t.org_dir("pa-b").join("v.sock")
    );
    // Org A's guest, asked to verify org B's volume, refuses it.
    let r = sup
        .guest_call(
            "pa-a",
            PORT,
            &json!({"op": "verify_volume", "path": volume(&t, "pa-b")}),
        )
        .unwrap();
    assert_eq!(
        (r["ok"].clone(), r["error"].clone()),
        (false.into(), "foreign-volume".into())
    );
    // A workload is not implemented: it is refused by name, never run.
    let r = sup
        .guest_call("pa-a", PORT, &json!({"op": "run", "argv": ["id"]}))
        .unwrap();
    assert_eq!(r["error"], "unsupported");
    // An undeclared port is refused before any connection.
    assert!(matches!(
        kind_of(
            &sup.guest_call("pa-a", 6000, &json!({"op": "ping"}))
                .unwrap_err()
        ),
        OrgVmError::IngressRefused { port: 6000, .. }
    ));
    for o in ["pa-a", "pa-b"] {
        let st = t.state(o);
        sup.stop(o, st.generation).unwrap();
    }
}

#[test]
fn a_host_supervisor_restart_keeps_the_channel_and_a_replayed_frame_is_refused() {
    let t = Tier::new();
    let first = t.sup();
    first.provision("rs-a", limits()).unwrap();
    first.boot("rs-a").unwrap();
    first
        .guest_call("rs-a", PORT, &json!({"op": "ping"}))
        .unwrap();
    drop(first);

    // A new supervisor adopts the VMM and talks to it with the key from the org's own drive.
    let second = t.sup();
    let st = second.adopt("rs-a").unwrap().expect("adopted");
    assert_eq!(
        second
            .guest_call("rs-a", PORT, &json!({"op": "identity"}))
            .unwrap()["generation"],
        st.generation
    );

    // Replay: a frame with a counter the guest already accepted, on a new connection.
    let drive = t.drive("rs-a");
    let sock = t.org_dir("rs-a").join("v.sock");
    let mut ch = GuestChannel::connect(&sock, PORT, &drive, Duration::from_secs(5)).unwrap();
    ch.call(&json!({"op": "ping"})).unwrap();
    let mut raw = std::os::unix::net::UnixStream::connect(&sock).unwrap();
    raw.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    raw.write_all(format!("CONNECT {PORT}\n").as_bytes())
        .unwrap();
    let mut line = String::new();
    BufReader::new(raw.try_clone().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert!(line.starts_with("OK"));
    write_frame(
        &mut raw,
        &drive.key,
        &drive.org,
        drive.generation,
        Direction::Request,
        1, // far below any counter the guest has accepted
        br#"{"op":"ping"}"#,
    )
    .unwrap();
    let mut reply = Vec::new();
    use std::io::Read;
    let n = raw.read_to_end(&mut reply).unwrap_or(0);
    assert_eq!(n, 0, "a replayed frame gets no reply");

    second.stop("rs-a", st.generation).unwrap();
}

#[test]
fn a_guest_crash_is_recorded_the_next_boot_rotates_the_key_and_the_other_org_is_untouched() {
    let t = Tier::new();
    let sup = t.sup();
    for o in ["gc-a", "gc-b"] {
        sup.provision(o, limits()).unwrap();
        sup.boot(o).unwrap();
    }
    let old_key_a = t.drive("gc-a");
    let b_before = sha(&volume(&t, "gc-b"));
    kill9(pid_of(&t.state("gc-a")));
    wait_until("a to die", || {
        matches!(sup.status("gc-a").unwrap(), OrgVmStatus::Dead { .. })
    });
    assert!(matches!(
        kind_of(
            &sup.guest_call("gc-a", PORT, &json!({"op": "ping"}))
                .unwrap_err()
        ),
        OrgVmError::NotRunning { .. }
    ));
    assert!(sup.adopt("gc-a").unwrap().is_none());
    assert!(matches!(
        sup.status("gc-a").unwrap(),
        OrgVmStatus::Crashed { generation: 1 }
    ));
    // B kept running and kept answering.
    assert_eq!(
        sup.guest_call("gc-b", PORT, &json!({"op": "ping"}))
            .unwrap()["ok"],
        true
    );

    let st = sup.reboot("gc-a").unwrap();
    assert_eq!(st.generation, 2);
    let new_key_a = t.drive("gc-a");
    assert_ne!(new_key_a.key, old_key_a.key, "the key is per boot");
    assert_eq!(
        new_key_a.canary, old_key_a.canary,
        "the volume keeps its identity"
    );
    assert_eq!(
        sup.guest_call("gc-a", PORT, &json!({"op": "identity"}))
            .unwrap()["generation"],
        2
    );
    // The old boot's key is useless against the new guest.
    let sock = t.org_dir("gc-a").join("v.sock");
    let stale = ConfigDrive {
        generation: 2,
        ..old_key_a
    };
    let mut ch = GuestChannel::connect(&sock, PORT, &stale, Duration::from_secs(5)).unwrap();
    assert!(matches!(
        ch.call(&json!({"op": "ping"})).unwrap_err(),
        ChannelError::Closed | ChannelError::Io(_)
    ));
    assert_eq!(
        sha(&volume(&t, "gc-b")),
        b_before,
        "org B's volume is unchanged"
    );
    for o in ["gc-a", "gc-b"] {
        sup.stop(o, t.state(o).generation).unwrap();
    }
}

#[test]
fn image_tamper_refuses_the_boot_before_a_vmm_exists() {
    let t = Tier::new();
    let sup = t.sup();
    sup.provision("it-a", limits()).unwrap();
    let kernel = t.root().join("images").join(&t.pins.kernel_sha256);
    let mut perm = fs::metadata(&kernel).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perm, 0o600);
    fs::set_permissions(&kernel, perm).unwrap();
    fs::write(&kernel, b"tampered kernel").unwrap();
    let err = sup.boot("it-a").unwrap_err();
    match kind_of(&err) {
        OrgVmError::IsolationViolation { violations, .. } => assert!(violations
            .iter()
            .any(|v| v.kind == ViolationKind::ImageNotApproved)),
        other => panic!("{other}"),
    }
    assert!(!matches!(
        sup.status("it-a").unwrap(),
        OrgVmStatus::Running { .. }
    ));
    assert!(!t.org_dir("it-a").join("v.sock").exists());
}

// ---------------------------------------------------------------------------
// Cleanup
// ---------------------------------------------------------------------------

#[test]
fn cleanup_is_refused_while_running_and_keeps_the_volume_and_the_other_org() {
    let t = Tier::new();
    let sup = t.sup();
    for o in ["cl-a", "cl-b"] {
        sup.provision(o, limits()).unwrap();
        sup.boot(o).unwrap();
    }
    assert!(matches!(
        kind_of(&sup.cleanup("cl-a").unwrap_err()),
        OrgVmError::AlreadyRunning { .. }
    ));
    assert!(t.org_dir("cl-a").join("config.img").exists());
    let (a_vol, b_vol) = (sha(&volume(&t, "cl-a")), sha(&volume(&t, "cl-b")));

    sup.stop("cl-a", 1).unwrap();
    let removed = sup.cleanup("cl-a").unwrap();
    assert!(
        removed.iter().any(|p| p.ends_with("config.img")),
        "{removed:?}"
    );
    assert!(
        !t.org_dir("cl-a").join("config.img").exists(),
        "the key does not outlive its boot"
    );
    assert!(!t.org_dir("cl-a").join("vm-config.json").exists());
    assert_eq!(
        sha(&volume(&t, "cl-a")),
        a_vol,
        "no operation deletes a volume"
    );
    assert!(t.org_dir("cl-a").join("state.json").exists());
    // B was not touched and still answers.
    assert_eq!(sha(&volume(&t, "cl-b")), b_vol);
    assert!(t.org_dir("cl-b").join("config.img").exists());
    assert_eq!(
        sup.guest_call("cl-b", PORT, &json!({"op": "ping"}))
            .unwrap()["ok"],
        true
    );
    // A boots again on the same volume as the next generation.
    let again = sup.boot("cl-a").unwrap();
    assert_eq!(again.generation, 2);
    assert_eq!(t.drive("cl-a").canary, again.canary);
    for (o, g) in [("cl-a", 2), ("cl-b", 1)] {
        sup.stop(o, g).unwrap();
    }
}

// ---------------------------------------------------------------------------
// Defeat runs
// ---------------------------------------------------------------------------

fn clean_config(t: &Tier, sup: &OrgVmSupervisor, org: &str) -> (OrgId, Value) {
    let id = OrgId::new(org).unwrap();
    let cfg = sup.vm_config(&id, &t.state(org), &sup.layout(&id));
    (id, cfg)
}

fn kinds(sup: &OrgVmSupervisor, id: &OrgId, cfg: &Value) -> Vec<ViolationKind> {
    sup.inventory_config(id, cfg)
        .unwrap()
        .violations
        .iter()
        .map(|v| v.kind)
        .collect()
}

#[test]
fn defeat_another_orgs_identity_drive_or_key_is_caught_before_boot() {
    let t = Tier::new();
    let sup = t.sup();
    sup.provision("di-a", limits()).unwrap();
    sup.provision("di-b", limits()).unwrap();
    let (id, clean) = clean_config(&t, &sup, "di-a");
    assert!(
        kinds(&sup, &id, &clean).is_empty(),
        "control: the clean config passes"
    );

    // The org lookup is changed: A's config points its identity drive at B's.
    let mut leaky = clean.clone();
    leaky["drives"][2]["path_on_host"] = json!(t.org_dir("di-b").join("config.img"));
    assert!(kinds(&sup, &id, &leaky).contains(&ViolationKind::ForeignOrgPath));

    // B's drive copied over A's path: the right path, the wrong identity.
    fs::copy(t.org_dir("di-b").join("config.img"), {
        let p = t.org_dir("di-a").join("config.img");
        let _ = fs::remove_file(&p);
        p
    })
    .unwrap();
    assert_eq!(
        kinds(&sup, &id, &clean),
        vec![ViolationKind::IdentityMismatch]
    );
    // A boot writes the org's own drive afresh, so the copied identity cannot reach a running VMM.
    let st = sup.boot("di-a").unwrap();
    let own = t.drive("di-a");
    assert_eq!(
        (own.org.as_str(), own.canary.as_str()),
        ("di-a", st.canary.as_str())
    );
    assert_ne!(own.key, t.drive("di-b").key);
    sup.stop("di-a", st.generation).unwrap();

    // The identity drive attached writable is refused.
    let mut rw = clean.clone();
    rw["drives"][2]["is_read_only"] = json!(false);
    assert!(kinds(&sup, &id, &rw).contains(&ViolationKind::WrongAccess));
    // A missing identity drive is refused.
    let mut none = clean.clone();
    none["drives"].as_array_mut().unwrap().pop();
    assert!(kinds(&sup, &id, &none).contains(&ViolationKind::Missing));
}

#[test]
fn defeat_a_channel_scoped_to_another_org_is_detected() {
    let t = Tier::new();
    let sup = t.sup();
    for o in ["ds-a", "ds-b"] {
        sup.provision(o, limits()).unwrap();
        sup.boot(o).unwrap();
    }
    let (a, b) = (t.drive("ds-a"), t.drive("ds-b"));
    let (sock_a, sock_b) = (
        t.org_dir("ds-a").join("v.sock"),
        t.org_dir("ds-b").join("v.sock"),
    );

    // Control: each org's own key on its own socket.
    for (sock, d) in [(&sock_a, &a), (&sock_b, &b)] {
        let mut ch = GuestChannel::connect(sock, PORT, d, Duration::from_secs(5)).unwrap();
        assert_eq!(ch.call(&json!({"op": "identity"})).unwrap()["org"], d.org);
    }
    // Defeat 1: org A's key and identity on org B's socket.
    let mut ch = GuestChannel::connect(&sock_b, PORT, &a, Duration::from_secs(5)).unwrap();
    assert!(ch.call(&json!({"op": "ping"})).is_err());
    // Defeat 2: org A's key, with the org field changed to B (frame names the wrong org).
    let forged = ConfigDrive {
        org: "ds-b".into(),
        generation: b.generation,
        canary: a.canary.clone(),
        key: a.key.clone(),
    };
    let mut ch = GuestChannel::connect(&sock_b, PORT, &forged, Duration::from_secs(5)).unwrap();
    assert!(
        ch.call(&json!({"op": "ping"})).is_err(),
        "B's guest refuses A's key"
    );
    // Defeat 3: a frame signed with B's key but naming org A, sent to A's guest.
    let forged = ConfigDrive {
        org: "ds-a".into(),
        generation: a.generation,
        canary: a.canary.clone(),
        key: b.key.clone(),
    };
    let mut ch = GuestChannel::connect(&sock_a, PORT, &forged, Duration::from_secs(5)).unwrap();
    assert!(
        ch.call(&json!({"op": "ping"})).is_err(),
        "A's guest refuses B's key"
    );
    // Both guests are still fine afterwards.
    for o in ["ds-a", "ds-b"] {
        assert_eq!(
            sup.guest_call(o, PORT, &json!({"op": "ping"})).unwrap()["ok"],
            true
        );
        sup.stop(o, 1).unwrap();
    }
}

// ---------------------------------------------------------------------------
// The lifecycle trait and the refusal rows
// ---------------------------------------------------------------------------

fn intent(org: &str, digest_hex: &str) -> PlacementIntent {
    let mut d = [0u8; 32];
    d.copy_from_slice(&hex::decode(digest_hex).unwrap());
    PlacementIntent::OrgVm {
        org: org.into(),
        image_digest: d,
        approved_endpoint_names: vec![],
    }
}

#[test]
fn the_lifecycle_trait_refuses_before_side_effects_and_fences_generations() {
    let t = Tier::new();
    let sup = t.sup();
    let ok = intent("lt-a", &t.pins.rootfs_sha256);

    // Only the org VM placement is this profile. Nothing falls back to another placement.
    assert!(sup
        .preflight(&PlacementIntent::DockerLocal {
            image_digest: [0; 32]
        })
        .is_err());
    // An image that is not the pinned rootfs is refused by name.
    let bad = intent("lt-a", &"11".repeat(32));
    assert_eq!(
        sup.preflight(&bad).unwrap_err(),
        vec![OrgVmPrerequisite::ApprovedGuestImage]
    );
    assert!(sup.preflight(&ok).is_ok());

    // Not provisioned: refused, no directory created.
    let one = std::num::NonZeroU64::new(1).unwrap();
    assert!(matches!(
        kind_of(&OrgVmLifecycle::boot(&sup, &ok, one).unwrap_err()),
        OrgVmError::NotProvisioned { .. }
    ));
    assert!(!t.org_dir("lt-a").exists());

    sup.provision("lt-a", limits()).unwrap();
    // A caller that expects generation 2 as the first boot holds a stale view.
    let two = std::num::NonZeroU64::new(2).unwrap();
    assert!(matches!(
        kind_of(&OrgVmLifecycle::boot(&sup, &ok, two).unwrap_err()),
        OrgVmError::StaleGeneration { .. }
    ));
    assert_eq!(t.state("lt-a").generation, 0, "no generation was spent");

    let vm = OrgVmLifecycle::boot(&sup, &ok, one).unwrap();
    assert_eq!(vm.generation, 1);
    assert!(sup.adopt("lt-a").unwrap().is_some());
    // A stale handle cannot stop a newer boot.
    let stale = OrgVmState {
        generation: 9,
        ..vm.clone()
    };
    assert!(matches!(
        kind_of(&sup.stop_and_clean(stale).unwrap_err()),
        OrgVmError::StaleGeneration { .. }
    ));
    sup.stop_and_clean(vm).unwrap();
    assert!(!t.org_dir("lt-a").join("config.img").exists());
    assert!(volume(&t, "lt-a").exists());
}

#[test]
fn this_host_never_reports_the_guest_transport_as_met_and_the_firecracker_probe_refuses() {
    // The agent exists as host code, but no handshake with an agent in a booted guest has been
    // observed. That prerequisite is never met by this code, on any host.
    let checks = classify_host(Path::new("/nonexistent/firecracker"));
    let missing = missing_prerequisites(&checks);
    assert!(missing.contains(&OrgVmPrerequisite::HostGuestTransport));
    assert!(missing.contains(&OrgVmPrerequisite::OperatorConfiguration));

    // The real profile configuration refuses a boot on this host before any side effect.
    let dir = tempfile::tempdir().unwrap();
    let sup = OrgVmSupervisor::new(OrgVmConfig::firecracker(
        dir.path().join("org-vm"),
        ImagePins {
            kernel_sha256: "00".repeat(32),
            rootfs_sha256: "11".repeat(32),
        },
        OrgVmCeilings {
            max_vcpus: 2,
            max_mem_mib: 256,
            max_volume_bytes: 1 << 24,
        },
        PathBuf::from("/nonexistent/firecracker"),
    ));
    sup.provision("fc-a", limits()).unwrap();
    match kind_of(&sup.boot("fc-a").unwrap_err()) {
        OrgVmError::PrerequisitesMissing(m) => {
            assert!(m.contains(&OrgVmPrerequisite::HostGuestTransport), "{m:?}")
        }
        other => panic!("{other}"),
    }
    let st: OrgVmState =
        serde_json::from_slice(&fs::read(dir.path().join("org-vm/orgs/fc-a/state.json")).unwrap())
            .unwrap();
    assert_eq!(st.generation, 0, "no generation was spent");
    assert_ne!(
        ChannelKey::generate().unwrap(),
        ChannelKey::generate().unwrap(),
        "keys come from the kernel and differ"
    );
}
