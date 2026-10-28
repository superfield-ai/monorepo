// org_vm.rs (tests/) — probes for the bounded org VM prototype (fastenv-ext-vm-design).
//
// Canonical docs: crates/fastenv/docs/ext-vm-design.md, section "Evidence and its limits".
//
// The VMM here is a STAND-IN: this test binary, started again on `standin_vmm`, with the org's
// Firecracker `--config-file` document in its environment. It reads the document, bumps a boot
// counter in the data drive (the stand-in for a guest writing its disk), binds the document's
// vsock path and answers Firecracker's host-initiated vsock handshake. It boots no kernel and
// needs no KVM. These tests therefore prove the host-side supervisor and the isolation
// inventory against real processes, real unix sockets and real files. They do not prove a
// microVM boundary, a guest, or Firecracker itself.
//
// Defeat runs: `defeat_*` tests hand the VMM a host control socket, another org's volume or a
// copy of it, and require the inventory or the canary to name the violation. Each one runs next
// to a clean control that the same check passes.

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use fastenv::org_vm::{
    ImagePins, Launcher, OrgId, OrgVmCeilings, OrgVmConfig, OrgVmError, OrgVmLimits, OrgVmState,
    OrgVmStatus, OrgVmSupervisor, Phase, ViolationKind,
};
use fastenv::placement::{
    org_vm_design_record, require_org_vm_design, OrgVmDesignAnswer, OrgVmDesignQuestion,
    OrgVmPrerequisite, ORG_VM_DESIGN_QUESTIONS,
};
use serde_json::{json, Value};
use tempfile::TempDir;

const STANDIN_CONFIG: &str = "ORGVM_STANDIN_CONFIG";
const STANDIN_ID: &str = "ORGVM_STANDIN_ID";
/// The stand-in keeps its boot counter here, inside the data drive, after the canary header.
const COUNTER_OFFSET: u64 = 4096;

// ---------------------------------------------------------------------------
// The stand-in VMM
// ---------------------------------------------------------------------------

/// Outside a supervised boot this does nothing. Inside one it is the stand-in VMM and never returns.
#[test]
fn standin_vmm() {
    let (Some(cfg), Some(id)) = (
        std::env::var_os(STANDIN_CONFIG),
        std::env::var(STANDIN_ID).ok(),
    ) else {
        return;
    };
    run_standin(Path::new(&cfg), &id);
}

fn run_standin(config: &Path, id: &str) -> ! {
    let doc: Value = serde_json::from_slice(&fs::read(config).expect("config")).expect("json");
    let data = doc["drives"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["drive_id"] == "data")
        .map(|d| PathBuf::from(d["path_on_host"].as_str().unwrap()))
        .expect("data drive");
    let boots = bump_counter(&data);
    let uds = PathBuf::from(doc["vsock"]["uds_path"].as_str().unwrap());
    let listener = UnixListener::bind(&uds).expect("bind vsock");
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        match listener.accept() {
            Ok((s, _)) => {
                let _ = s.set_nonblocking(false);
                let _ = s.set_read_timeout(Some(Duration::from_secs(1)));
                let mut line = String::new();
                let mut r = BufReader::new(&s);
                if r.read_line(&mut line).is_ok() {
                    if let Some(port) = line.trim().strip_prefix("CONNECT ") {
                        let mut w = &s;
                        let _ = write!(w, "OK {port}\nid={id} boots={boots}\n");
                    }
                }
            }
            Err(_) => {
                // A leaked stand-in must not outlive its test: leave when the tier is deleted. It does
                // not watch its socket, so a supervisor that removes the socket does not stop it.
                if !config.exists() || Instant::now() > deadline {
                    std::process::exit(0);
                }
                thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

fn bump_counter(data: &Path) -> u64 {
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(data)
        .expect("data drive");
    f.seek(SeekFrom::Start(COUNTER_OFFSET)).unwrap();
    let mut buf = [0u8; 20];
    f.read_exact(&mut buf).unwrap();
    let n = String::from_utf8_lossy(&buf)
        .trim_matches(|c: char| c == '\0' || c == ' ')
        .parse::<u64>()
        .unwrap_or(0)
        + 1;
    f.seek(SeekFrom::Start(COUNTER_OFFSET)).unwrap();
    f.write_all(format!("{n:020}").as_bytes()).unwrap();
    f.sync_all().unwrap();
    n
}

fn read_counter(data: &Path) -> u64 {
    let mut f = File::open(data).unwrap();
    f.seek(SeekFrom::Start(COUNTER_OFFSET)).unwrap();
    let mut buf = [0u8; 20];
    f.read_exact(&mut buf).unwrap();
    String::from_utf8_lossy(&buf)
        .trim_matches(|c: char| c == '\0' || c == ' ')
        .parse()
        .unwrap_or(0)
}

/// The launcher for the stand-in. `tweak` may add a leak (an inherited descriptor) before the spawn.
fn standin_launcher(tweak: impl Fn(&mut Command) + Send + Sync + 'static) -> Launcher {
    Box::new(move |plan| {
        let mut c = Command::new(std::env::current_exe().unwrap());
        // libtest treats a bare argument as a name filter. The token matches no test and lands in argv.
        c.args(["--exact", "standin_vmm", "--test-threads=1"])
            .arg(&plan.id_token)
            .env(STANDIN_CONFIG, &plan.config_file)
            .env(STANDIN_ID, &plan.id_token)
            .stdin(Stdio::null());
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&plan.log_file)
            .unwrap();
        c.stdout(Stdio::from(log.try_clone().unwrap()))
            .stderr(Stdio::from(log));
        tweak(&mut c);
        c
    })
}

// ---------------------------------------------------------------------------
// Fixture
// ---------------------------------------------------------------------------

struct Tier {
    dir: TempDir,
    pins: ImagePins,
}

fn limits() -> OrgVmLimits {
    OrgVmLimits {
        vcpus: 1,
        mem_mib: 128,
        volume_bytes: 1 << 20,
        ingress_ports: vec![5000],
    }
}

fn ceilings() -> OrgVmCeilings {
    OrgVmCeilings {
        max_vcpus: 2,
        max_mem_mib: 256,
        max_volume_bytes: 1 << 24,
    }
}

fn no_prereqs() -> Vec<OrgVmPrerequisite> {
    Vec::new()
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
            standin_launcher(|_| {}),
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
            ceilings: ceilings(),
            boot_timeout: Duration::from_secs(20),
            stop_timeout: Duration::from_secs(5),
            launcher,
            prerequisites: Box::new(no_prereqs),
        }
    }

    /// A supervisor over this tier. Building a second one models a supervisor restart.
    fn sup(&self) -> OrgVmSupervisor {
        self.sup_with(standin_launcher(|_| {}))
    }

    fn sup_with(&self, launcher: Launcher) -> OrgVmSupervisor {
        OrgVmSupervisor::new(Self::cfg(&self.root(), self.pins.clone(), launcher))
    }

    fn state(&self, org: &str) -> OrgVmState {
        serde_json::from_slice(
            &fs::read(self.root().join("orgs").join(org).join("state.json")).unwrap(),
        )
        .unwrap()
    }

    fn volume(&self, org: &str) -> PathBuf {
        self.root()
            .join("orgs")
            .join(org)
            .join("volume")
            .join("data.img")
    }
}

fn kind_of(e: &anyhow::Error) -> &OrgVmError {
    e.downcast_ref::<OrgVmError>()
        .unwrap_or_else(|| panic!("not an OrgVmError: {e:#}"))
}

fn violations(e: &anyhow::Error) -> Vec<ViolationKind> {
    match kind_of(e) {
        OrgVmError::IsolationViolation { violations, .. } => {
            violations.iter().map(|v| v.kind).collect()
        }
        other => panic!("expected an isolation violation, got {other}"),
    }
}

fn pid_alive(pid: u32) -> bool {
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(s) => !s
            .rsplit(')')
            .next()
            .unwrap_or("")
            .trim_start()
            .starts_with('Z'),
        Err(_) => false,
    }
}

fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn kill9(pid: u32) {
    let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
}

/// True when any process of this uid has `token` as an argv element.
fn process_with_token(token: &str) -> bool {
    fs::read_dir("/proc").unwrap().flatten().any(|e| {
        fs::read(e.path().join("cmdline"))
            .map(|b| b.split(|&c| c == 0).any(|a| a == token.as_bytes()))
            .map(|found| {
                found
                    && e.file_name()
                        .to_str()
                        .and_then(|n| n.parse::<u32>().ok())
                        .is_some_and(pid_alive)
            })
            .unwrap_or(false)
    })
}

// ---------------------------------------------------------------------------
// Probes: two orgs
// ---------------------------------------------------------------------------

#[test]
fn two_orgs_boot_with_no_shared_socket_volume_or_writable_image() {
    let t = Tier::new();
    let sup = t.sup();
    sup.provision("two-a", limits()).unwrap();
    sup.provision("two-b", limits()).unwrap();
    let a = sup.boot("two-a").unwrap();
    let b = sup.boot("two-b").unwrap();
    assert_eq!((a.generation, b.generation), (1, 1));
    assert_ne!(a.vmm.as_ref().unwrap().pid, b.vmm.as_ref().unwrap().pid);

    // Inventory: every path each VMM holds is its own org's, or the shared read-only image store.
    let (ida, idb) = (OrgId::new("two-a").unwrap(), OrgId::new("two-b").unwrap());
    let ra = sup
        .inventory_process(&ida, a.vmm.as_ref().unwrap().pid)
        .unwrap();
    let rb = sup
        .inventory_process(&idb, b.vmm.as_ref().unwrap().pid)
        .unwrap();
    assert!(
        ra.is_clean() && rb.is_clean(),
        "{:?} {:?}",
        ra.violations,
        rb.violations
    );
    assert!(
        !ra.entries.is_empty(),
        "the process inventory must see the org's own descriptors"
    );
    let own = |org: &str, r: &fastenv::org_vm::InventoryReport| {
        let dir = fs::canonicalize(t.root().join("orgs").join(org)).unwrap();
        let images = fs::canonicalize(t.root().join("images")).unwrap();
        r.entries
            .iter()
            .all(|e| e.path.starts_with(&dir) || e.path.starts_with(&images))
    };
    assert!(own("two-a", &ra) && own("two-b", &rb));

    let cfg_a = sup.vm_config(&ida, &t.state("two-a"), &sup.layout(&ida));
    let cfg_b = sup.vm_config(&idb, &t.state("two-b"), &sup.layout(&idb));
    let rca = sup.inventory_config(&ida, &cfg_a).unwrap();
    let rcb = sup.inventory_config(&idb, &cfg_b).unwrap();
    assert!(
        rca.is_clean() && rcb.is_clean(),
        "{:?} {:?}",
        rca.violations,
        rcb.violations
    );
    let org_paths = |r: &fastenv::org_vm::InventoryReport| {
        r.entries
            .iter()
            .filter(|e| e.role == "data" || e.role == "vsock")
            .map(|e| e.path.clone())
            .collect::<Vec<_>>()
    };
    for p in org_paths(&rca) {
        assert!(
            !org_paths(&rcb).contains(&p),
            "org paths are shared: {}",
            p.display()
        );
    }

    // Distinct volume files (device and inode), distinct canaries.
    use std::os::unix::fs::MetadataExt;
    let (va, vb) = (
        fs::metadata(t.volume("two-a")).unwrap(),
        fs::metadata(t.volume("two-b")).unwrap(),
    );
    assert_ne!((va.dev(), va.ino()), (vb.dev(), vb.ino()));
    assert_ne!(t.state("two-a").canary, t.state("two-b").canary);

    // Ingress: each org's broker path reaches only its own guest.
    assert!(sup
        .ingress("two-a", 5000)
        .unwrap()
        .contains("-two-a-g1 boots=1"));
    assert!(sup
        .ingress("two-b", 5000)
        .unwrap()
        .contains("-two-b-g1 boots=1"));
    // A port the org did not declare is refused before any connection.
    assert!(matches!(
        kind_of(&sup.ingress("two-a", 22).unwrap_err()),
        OrgVmError::IngressRefused { port: 22, .. }
    ));

    // Volume: a reboot of A changes A's data and leaves B's bytes alone.
    let b_before = fs::read(t.volume("two-b")).unwrap();
    let a2 = sup.reboot("two-a").unwrap();
    assert_eq!(a2.generation, 2);
    assert_eq!(
        read_counter(&t.volume("two-a")),
        2,
        "org A's volume persisted across the reboot"
    );
    assert_eq!(
        fs::read(t.volume("two-b")).unwrap(),
        b_before,
        "org B's volume must not change"
    );
    assert_eq!(read_counter(&t.volume("two-b")), 1);

    sup.stop("two-a", 2).unwrap();
    sup.stop("two-b", 1).unwrap();
}

// ---------------------------------------------------------------------------
// Probes: crash, restart, adoption
// ---------------------------------------------------------------------------

#[test]
fn a_crash_is_recorded_by_adopt_and_the_next_boot_keeps_the_volume_and_leaves_the_other_org_running(
) {
    let t = Tier::new();
    let sup = t.sup();
    sup.provision("crash-a", limits()).unwrap();
    sup.provision("crash-b", limits()).unwrap();
    let a = sup.boot("crash-a").unwrap();
    let b = sup.boot("crash-b").unwrap();
    let pid_a = a.vmm.as_ref().unwrap().pid;

    kill9(pid_a);
    wait_until("org A's VMM to die", || !pid_alive(pid_a));

    // A new supervisor (a restart) sees A dead and B alive. Nothing is signalled or spawned.
    let sup2 = t.sup();
    assert_eq!(
        sup2.status("crash-a").unwrap(),
        OrgVmStatus::Dead { generation: 1 }
    );
    assert!(matches!(
        sup2.status("crash-b").unwrap(),
        OrgVmStatus::Running { generation: 1, .. }
    ));
    assert!(sup2.adopt("crash-a").unwrap().is_none());
    assert_eq!(
        sup2.status("crash-a").unwrap(),
        OrgVmStatus::Crashed { generation: 1 }
    );
    assert!(
        !t.root().join("orgs/crash-a/v.sock").exists(),
        "stale sockets are removed"
    );
    assert_eq!(
        sup2.adopt("crash-b").unwrap().unwrap().vmm.unwrap().pid,
        b.vmm.as_ref().unwrap().pid
    );

    let a2 = sup2.boot("crash-a").unwrap();
    assert_eq!(a2.generation, 2);
    assert_eq!(
        read_counter(&t.volume("crash-a")),
        2,
        "the volume survived the crash"
    );
    assert!(sup2.ingress("crash-a", 5000).unwrap().contains("boots=2"));

    sup2.stop("crash-a", 2).unwrap();
    sup2.stop("crash-b", 1).unwrap();
}

#[test]
fn a_new_supervisor_adopts_a_live_vmm_and_a_stale_generation_cannot_stop_it() {
    let t = Tier::new();
    let first = t.sup();
    first.provision("adopt-a", limits()).unwrap();
    let booted = first.boot("adopt-a").unwrap();
    let pid = booted.vmm.as_ref().unwrap().pid;
    drop(first);

    let sup = t.sup();
    let adopted = sup
        .adopt("adopt-a")
        .unwrap()
        .expect("a live VMM is adopted");
    assert_eq!(adopted.vmm.as_ref().unwrap().pid, pid);
    assert!(pid_alive(pid), "adopt must not touch the process");
    assert!(matches!(
        kind_of(&sup.boot("adopt-a").unwrap_err()),
        OrgVmError::AlreadyRunning { generation: 1, .. }
    ));
    assert!(sup.ingress("adopt-a", 5000).is_ok());

    // Fencing: a handle from generation 0 (or any other) is refused and the VMM keeps running.
    assert!(matches!(
        kind_of(&sup.stop("adopt-a", 0).unwrap_err()),
        OrgVmError::StaleGeneration {
            expected: 0,
            current: 1
        }
    ));
    assert!(pid_alive(pid));

    let stopped = sup.stop("adopt-a", 1).unwrap();
    assert_eq!(stopped.phase, Phase::Stopped);
    wait_until("the VMM to exit", || !pid_alive(pid));
    assert!(!t.root().join("orgs/adopt-a/v.sock").exists());
    assert!(t.volume("adopt-a").exists(), "stop keeps the volume");
}

#[test]
fn adopt_resolves_the_window_between_persisting_booting_and_persisting_the_identity() {
    let t = Tier::new();
    let first = t.sup();
    first.provision("window-a", limits()).unwrap();
    let booted = first.boot("window-a").unwrap();
    let pid = booted.vmm.as_ref().unwrap().pid;
    drop(first);

    // Rewrite the record as the supervisor would have left it had it died right after the spawn.
    let path = t.root().join("orgs/window-a/state.json");
    let mut doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    doc["phase"] = json!("booting");
    doc.as_object_mut().unwrap().remove("vmm");
    fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();

    let sup = t.sup();
    let adopted = sup
        .adopt("window-a")
        .unwrap()
        .expect("found by the VMM token");
    assert_eq!(adopted.phase, Phase::Running);
    assert_eq!(adopted.vmm.unwrap().pid, pid);
    sup.stop("window-a", 1).unwrap();
}

#[test]
fn a_recycled_pid_is_neither_adopted_nor_signalled() {
    let t = Tier::new();
    let first = t.sup();
    first.provision("pid-a", limits()).unwrap();
    let booted = first.boot("pid-a").unwrap();
    let pid = booted.vmm.as_ref().unwrap().pid;
    drop(first);

    // The record's start time no longer matches the process at that pid: it is a different process.
    let path = t.root().join("orgs/pid-a/state.json");
    let mut doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    doc["vmm"]["start_ticks"] = json!(1);
    fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();

    let sup = t.sup();
    assert_eq!(
        sup.status("pid-a").unwrap(),
        OrgVmStatus::Dead { generation: 1 }
    );
    assert!(sup.stop("pid-a", 1).is_ok());
    assert!(
        pid_alive(pid),
        "stop must not signal a process whose identity does not match"
    );
    kill9(pid);
    wait_until("the unmatched process to exit", || !pid_alive(pid));
}

// ---------------------------------------------------------------------------
// Probes: prerequisites and limits
// ---------------------------------------------------------------------------

#[test]
fn boot_is_refused_by_prerequisite_before_any_side_effect() {
    let t = Tier::new();
    let mut cfg = Tier::cfg(&t.root(), t.pins.clone(), standin_launcher(|_| {}));
    cfg.prerequisites = Box::new(|| {
        vec![
            OrgVmPrerequisite::Kvm,
            OrgVmPrerequisite::OperatorConfiguration,
        ]
    });
    let sup = OrgVmSupervisor::new(cfg);
    sup.provision("pre-a", limits()).unwrap();
    let err = sup.boot("pre-a").unwrap_err();
    match kind_of(&err) {
        OrgVmError::PrerequisitesMissing(m) => assert_eq!(
            m,
            &vec![
                OrgVmPrerequisite::Kvm,
                OrgVmPrerequisite::OperatorConfiguration
            ]
        ),
        other => panic!("{other}"),
    }
    assert_eq!(t.state("pre-a").generation, 0, "no generation was spent");
    assert!(!t.root().join("orgs/pre-a/vm-config.json").exists());
    assert!(!process_with_token(&sup.vmm_token("pre-a", 1)));
}

#[test]
fn limits_above_the_operator_ceiling_are_refused_at_provision() {
    let t = Tier::new();
    let sup = t.sup();
    let mut l = limits();
    l.mem_mib = 4096;
    assert!(matches!(
        kind_of(&sup.provision("lim-a", l).unwrap_err()),
        OrgVmError::LimitExceeded {
            field: "mem_mib",
            ..
        }
    ));
    assert!(!t.root().join("orgs/lim-a/state.json").exists());
    assert!(matches!(
        kind_of(&sup.provision("Bad Org", limits()).unwrap_err()),
        OrgVmError::InvalidOrg(_)
    ));
}

// ---------------------------------------------------------------------------
// Defeat runs: the inventory and the canary catch a boundary violation
// ---------------------------------------------------------------------------

/// Two provisioned, not booted orgs, and the clean config of the first.
fn two_provisioned(t: &Tier, a: &str, b: &str) -> (OrgVmSupervisor, OrgId, Value) {
    let sup = t.sup();
    sup.provision(a, limits()).unwrap();
    sup.provision(b, limits()).unwrap();
    let id = OrgId::new(a).unwrap();
    let cfg = sup.vm_config(&id, &t.state(a), &sup.layout(&id));
    (sup, id, cfg)
}

#[test]
fn defeat_the_host_control_socket_named_in_the_config_is_caught() {
    let t = Tier::new();
    let (sup, id, clean) = two_provisioned(&t, "dh-a", "dh-b");
    assert!(
        sup.inventory_config(&id, &clean).unwrap().is_clean(),
        "control: the clean config passes"
    );

    let host = sup.host_control_sock();
    let _listener = UnixListener::bind(&host).unwrap();

    // As the vsock path, and as a drive.
    let mut leaky = clean.clone();
    leaky["vsock"]["uds_path"] = json!(host);
    let r = sup.inventory_config(&id, &leaky).unwrap();
    assert!(
        r.violations
            .iter()
            .any(|v| v.kind == ViolationKind::HostAuthority),
        "{:?}",
        r.violations
    );

    let mut leaky = clean.clone();
    leaky["drives"][1]["path_on_host"] = json!(host);
    let r = sup.inventory_config(&id, &leaky).unwrap();
    assert!(
        r.violations
            .iter()
            .any(|v| v.kind == ViolationKind::HostAuthority),
        "{:?}",
        r.violations
    );
}

#[test]
fn defeat_another_orgs_volume_as_the_data_drive_is_caught() {
    let t = Tier::new();
    let (sup, id, clean) = two_provisioned(&t, "dv-a", "dv-b");
    assert!(
        sup.inventory_config(&id, &clean).unwrap().is_clean(),
        "control: the clean config passes"
    );

    let mut leaky = clean.clone();
    leaky["drives"][1]["path_on_host"] = json!(t.volume("dv-b"));
    let r = sup.inventory_config(&id, &leaky).unwrap();
    assert!(
        r.violations
            .iter()
            .any(|v| v.kind == ViolationKind::ForeignOrgPath),
        "{:?}",
        r.violations
    );

    // A symlink inside org A's own directory that points at org B's volume resolves outside.
    fs::remove_file(t.volume("dv-a")).unwrap();
    std::os::unix::fs::symlink(t.volume("dv-b"), t.volume("dv-a")).unwrap();
    let r = sup.inventory_config(&id, &clean).unwrap();
    assert!(
        r.violations
            .iter()
            .any(|v| v.kind == ViolationKind::ForeignOrgPath),
        "{:?}",
        r.violations
    );
}

#[test]
fn defeat_a_copy_of_another_orgs_volume_under_the_right_path_is_caught_by_the_canary() {
    let t = Tier::new();
    let (sup, id, clean) = two_provisioned(&t, "dc-a", "dc-b");
    assert!(
        sup.inventory_config(&id, &clean).unwrap().is_clean(),
        "control: the clean config passes"
    );

    // The path is org A's own. Only the content gives it away.
    fs::copy(t.volume("dc-b"), t.volume("dc-a")).unwrap();
    let r = sup.inventory_config(&id, &clean).unwrap();
    assert_eq!(r.violations.len(), 1, "{:?}", r.violations);
    assert_eq!(r.violations[0].kind, ViolationKind::ForeignCanary);
}

#[test]
fn defeat_a_nic_an_extra_drive_a_section_an_unpinned_image_and_an_oversize_machine_are_caught() {
    let t = Tier::new();
    let (sup, id, clean) = two_provisioned(&t, "dx-a", "dx-b");
    let kinds = |cfg: &Value| -> Vec<ViolationKind> {
        sup.inventory_config(&id, cfg)
            .unwrap()
            .violations
            .iter()
            .map(|v| v.kind)
            .collect()
    };
    assert!(kinds(&clean).is_empty(), "control: the clean config passes");

    let mut c = clean.clone();
    c["network-interfaces"] = json!([{ "iface_id": "eth0", "host_dev_name": "tap0" }]);
    assert!(kinds(&c).contains(&ViolationKind::NetworkInterface));

    let mut c = clean.clone();
    c["drives"].as_array_mut().unwrap().push(json!({ "drive_id": "scratch", "path_on_host": "/etc/passwd", "is_root_device": false, "is_read_only": false }));
    assert!(kinds(&c).contains(&ViolationKind::Unlisted));

    let mut c = clean.clone();
    c["logger"] = json!({ "log_path": "/var/log/anything" });
    assert!(kinds(&c).contains(&ViolationKind::Unlisted));

    let mut c = clean.clone();
    c["drives"][0]["is_read_only"] = json!(false);
    assert!(kinds(&c).contains(&ViolationKind::WrongAccess));

    // An image outside the store, and a store entry whose bytes do not hash to its name.
    let mut c = clean.clone();
    let stray = t.dir.path().join("stray-kernel");
    fs::write(&stray, b"approved kernel bytes").unwrap();
    c["boot-source"]["kernel_image_path"] = json!(stray);
    assert!(kinds(&c).contains(&ViolationKind::ImageNotApproved));
    let forged = t.root().join("images").join(&t.pins.rootfs_sha256);
    let mut perm = fs::metadata(&forged).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perm, 0o600);
    fs::set_permissions(&forged, perm).unwrap();
    fs::write(&forged, b"tampered").unwrap();
    assert!(kinds(&clean).contains(&ViolationKind::ImageNotApproved));

    let mut c = clean.clone();
    c["machine-config"]["mem_size_mib"] = json!(100_000);
    assert!(kinds(&c).contains(&ViolationKind::ResourceCeiling));
}

#[test]
fn defeat_a_leaked_host_control_listener_in_the_running_vmm_is_caught_and_the_vmm_is_killed() {
    let t = Tier::new();
    let clean = t.sup();
    clean.provision("dl-a", limits()).unwrap();

    // The supervisor binds its control socket, and a careless launcher lets the VMM inherit it.
    let listener = UnixListener::bind(clean.host_control_sock()).unwrap();
    let leaky = t.sup_with(standin_launcher(move |c| {
        let fd: OwnedFd = listener.try_clone().unwrap().into();
        c.stdin(Stdio::from(fd));
    }));
    let err = leaky.boot("dl-a").unwrap_err();
    assert!(
        violations(&err).contains(&ViolationKind::HostAuthority),
        "{err:#}"
    );
    wait_until("the leaking VMM to be gone", || {
        !process_with_token(&leaky.vmm_token("dl-a", 1))
    });
    assert_eq!(t.state("dl-a").phase, Phase::Stopped);
    assert!(t.state("dl-a").vmm.is_none());

    // Control: the same org boots with the clean launcher. The next generation, the same volume.
    let ok = clean.boot("dl-a").unwrap();
    assert_eq!(ok.generation, 2);
    clean.stop("dl-a", 2).unwrap();
}

#[test]
fn defeat_another_orgs_volume_held_open_by_the_running_vmm_is_caught_and_the_vmm_is_killed() {
    let t = Tier::new();
    let clean = t.sup();
    clean.provision("do-a", limits()).unwrap();
    clean.provision("do-b", limits()).unwrap();
    let victim = t.volume("do-b");
    let before = fs::read(&victim).unwrap();

    let leaky = t.sup_with(standin_launcher(move |c| {
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&victim)
            .unwrap();
        c.stdin(Stdio::from(f));
    }));
    let err = leaky.boot("do-a").unwrap_err();
    assert!(
        violations(&err).contains(&ViolationKind::ForeignOrgPath),
        "{err:#}"
    );
    wait_until("the leaking VMM to be gone", || {
        !process_with_token(&leaky.vmm_token("do-a", 1))
    });
    assert_eq!(
        fs::read(t.volume("do-b")).unwrap(),
        before,
        "org B's volume is unchanged"
    );

    // Control: with no leak the inventory is clean and the org boots.
    assert!(clean.boot("do-a").is_ok());
    clean.stop("do-a", 2).unwrap();
}

#[test]
fn a_boot_whose_config_breaks_the_profile_never_spawns_a_vmm() {
    let t = Tier::new();
    let sup = t.sup();
    sup.provision("nb-a", limits()).unwrap();
    // The data drive becomes a copy of another org's header: refused before the spawn.
    sup.provision("nb-b", limits()).unwrap();
    fs::copy(t.volume("nb-b"), t.volume("nb-a")).unwrap();
    let err = sup.boot("nb-a").unwrap_err();
    assert_eq!(violations(&err), vec![ViolationKind::ForeignCanary]);
    assert!(!process_with_token(&sup.vmm_token("nb-a", 1)));
    assert_eq!(t.state("nb-a").phase, Phase::Stopped);
}

// ---------------------------------------------------------------------------
// The design record in `placement` matches the design document
// ---------------------------------------------------------------------------

const DESIGN_DOC: &str = include_str!("../docs/ext-vm-design.md");

#[test]
fn the_design_record_matches_the_document_and_refuses_while_an_owner_decision_is_open() {
    let record = org_vm_design_record();
    assert_eq!(record.len(), ORG_VM_DESIGN_QUESTIONS.len());

    // Every record points at a heading that exists in the design document.
    let headings: Vec<&str> = DESIGN_DOC
        .lines()
        .filter_map(|l| l.strip_prefix("### "))
        .collect();
    for r in &record {
        let section = match &r.answer {
            OrgVmDesignAnswer::Designed { section }
            | OrgVmDesignAnswer::OwnerDecisionOpen { section } => *section,
            OrgVmDesignAnswer::Unrecorded => panic!("{:?} is unrecorded", r.question),
        };
        assert!(
            headings.contains(&section),
            "{:?} points at '{section}', which is not a heading of ext-vm-design.md",
            r.question
        );
    }

    // The two owner decisions keep the record refusing. Nothing else is open.
    assert_eq!(
        require_org_vm_design(&record).unwrap_err(),
        vec![
            OrgVmDesignQuestion::VmmAdoption,
            OrgVmDesignQuestion::KvmHostProvisioning
        ]
    );
    // An empty input refuses every question.
    assert_eq!(
        require_org_vm_design(&[]).unwrap_err().len(),
        ORG_VM_DESIGN_QUESTIONS.len()
    );

    // Defeat: record the two decisions as answered without canon and the refusal lifts. This is
    // the change a reviewer must catch, so the document must state both as open owner decisions.
    let mut forced = record.clone();
    for r in forced.iter_mut() {
        if let OrgVmDesignAnswer::OwnerDecisionOpen { section } = r.answer {
            r.answer = OrgVmDesignAnswer::Designed { section };
        }
    }
    assert!(require_org_vm_design(&forced).is_ok());
    for q in [
        OrgVmDesignQuestion::VmmAdoption,
        OrgVmDesignQuestion::KvmHostProvisioning,
    ] {
        let section = q.section();
        let body = DESIGN_DOC
            .split(&format!("### {section}\n"))
            .nth(1)
            .expect("section");
        let body = body.split("\n### ").next().unwrap();
        assert!(
            body.contains("Status: OPEN owner decision"),
            "'{section}' must say it is an open owner decision"
        );
    }
}
