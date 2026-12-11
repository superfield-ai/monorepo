// org_vm_snapshot.rs (tests/) — probes for the optional, experimental VM snapshot and resume
// with deduplicated storage (fastenv-vm-snapshot-resume-dedup). Built only with the
// `vm-snapshot` cargo feature (Cargo.toml `required-features`).
//
// Canonical docs: crates/fastenv/docs/ext-vm-design.md, section 9, and "Buy versus build" in
// docs/engineering-strategy.md.
//
// ADVISORY AND EXPERIMENTAL EVIDENCE. The VMM is a STAND-IN: this test binary started again on
// `standin_guest`. Its "guest memory" is a file (`snapshot/live/vm.mem`), and its "guest" can be
// told to write and read a text marker in that file over the org's vsock path. No kernel boots,
// no Firecracker runs and no KVM is used. Real Firecracker snapshot files, a real guest and real
// KVM are a separate tier that this file does not claim. What is real: processes, signals, files,
// the chunk store, the manifests, the allocated-block measurement and the isolation checks.
//
// Defeat runs: `defeat_*` tests turn one protection off or point org B at org A, and require the
// matching check to fail or refuse. Each sits beside the clean run.

use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::FileExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use fastenv::org_vm::{
    ImagePins, Launcher, OrgId, OrgVmCeilings, OrgVmConfig, OrgVmLimits, OrgVmState, OrgVmStatus,
    OrgVmSupervisor,
};
use fastenv::org_vm_guest::{ConfigDrive, GuestAgent};
use fastenv::placement::OrgVmPrerequisite;
use fastenv::vm_snapshot::store::{allocated_bytes, ChunkStore, Manifest, Sharing};
use fastenv::vm_snapshot::{SnapshotError, SnapshotProfile, CHUNK_BYTES};
use serde_json::json;
use tempfile::TempDir;

const STANDIN_CONFIG: &str = "ORGVM_SNAP_STANDIN_CONFIG";
const STANDIN_SNAPDIR: &str = "ORGVM_SNAP_STANDIN_SNAPDIR";
const STANDIN_IGNORE_RESTORE: &str = "ORGVM_SNAP_STANDIN_IGNORE_RESTORE";
const PORT: u32 = 5000;
const MEM_BYTES: usize = 2 << 20;
const MARK_OFFSET: u64 = 4096;
const VOL_MARK_OFFSET: u64 = 8192;

#[test]
fn standin_guest() {
    let Some(cfg) = std::env::var_os(STANDIN_CONFIG) else {
        return;
    };
    run_standin(Path::new(&cfg));
}

/// Deterministic incompressible bytes.
fn splitmix(seed: u64, out: &mut [u8]) {
    let mut x = seed;
    for c in out.chunks_mut(8) {
        x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = x;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        c.copy_from_slice(&z.to_le_bytes()[..c.len()]);
    }
}

fn run_standin(config: &Path) -> ! {
    let doc: serde_json::Value =
        serde_json::from_slice(&fs::read(config).expect("config")).expect("json");
    let drive_path = doc["drives"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["drive_id"] == "config")
        .map(|d| PathBuf::from(d["path_on_host"].as_str().unwrap()))
        .expect("config drive");
    let snap = PathBuf::from(std::env::var_os(STANDIN_SNAPDIR).expect("snapdir"));
    let live = snap.join("live").join("vm.mem");
    let restore = snap.join("restore").join("vm.mem");
    fs::create_dir_all(live.parent().unwrap()).unwrap();
    if restore.exists() && std::env::var_os(STANDIN_IGNORE_RESTORE).is_none() {
        // Load the snapshot: consume the restore file as the guest memory.
        fs::rename(&restore, &live).unwrap();
    } else {
        // A cold boot: fresh memory, with no marker.
        let mut mem = vec![0u8; MEM_BYTES];
        splitmix(std::process::id() as u64, &mut mem);
        mem[MARK_OFFSET as usize..MARK_OFFSET as usize + 256].fill(0);
        fs::write(&live, mem).unwrap();
    }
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
                if !ok {
                    continue;
                }
                let line = line.trim_end();
                if let Some(port) = line.strip_prefix("CONNECT ") {
                    let _ = writeln!(s, "OK {port}");
                    let _ = agent.serve(&mut s);
                } else if let Some(text) = line.strip_prefix("MARK_SET ") {
                    let f = OpenOptions::new().write(true).open(&live).unwrap();
                    let mut b = [0u8; 256];
                    b[..text.len()].copy_from_slice(text.as_bytes());
                    f.write_all_at(&b, MARK_OFFSET).unwrap();
                    let _ = writeln!(s, "OK");
                } else if line == "MARK_GET" {
                    let f = fs::File::open(&live).unwrap();
                    let mut b = [0u8; 256];
                    f.read_exact_at(&mut b, MARK_OFFSET).unwrap();
                    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
                    let _ = writeln!(s, "{}", String::from_utf8_lossy(&b[..end]));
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

fn launcher(ignore_restore: bool) -> Launcher {
    Box::new(move |plan| {
        let mut c = Command::new(std::env::current_exe().unwrap());
        c.args(["--exact", "standin_guest", "--test-threads=1"])
            .arg(&plan.id_token)
            .env(STANDIN_CONFIG, &plan.config_file)
            .env(
                STANDIN_SNAPDIR,
                plan.config_file.parent().unwrap().join("snapshot"),
            )
            .stdin(Stdio::null());
        if ignore_restore {
            c.env(STANDIN_IGNORE_RESTORE, "1");
        }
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

fn limits() -> OrgVmLimits {
    OrgVmLimits {
        vcpus: 1,
        mem_mib: 128,
        volume_bytes: 1 << 20,
        ingress_ports: vec![PORT],
    }
}

struct Tier {
    dir: TempDir,
    pins: ImagePins,
}

impl Tier {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ov");
        let probe = OrgVmSupervisor::new(Self::cfg(
            &root,
            ImagePins {
                kernel_sha256: String::new(),
                rootfs_sha256: String::new(),
            },
            launcher(false),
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
        self.dir.path().join("ov")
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
    fn sup(&self) -> OrgVmSupervisor {
        self.sup_with(launcher(false))
    }
    fn sup_with(&self, l: Launcher) -> OrgVmSupervisor {
        OrgVmSupervisor::new(Self::cfg(&self.root(), self.pins.clone(), l))
    }
    fn org_dir(&self, org: &str) -> PathBuf {
        self.root().join("orgs").join(org)
    }
    fn state(&self, org: &str) -> OrgVmState {
        serde_json::from_slice(&fs::read(self.org_dir(org).join("state.json")).unwrap()).unwrap()
    }
    fn volume(&self, org: &str) -> PathBuf {
        self.org_dir(org).join("volume/data.img")
    }
    fn snap(&self, org: &str) -> PathBuf {
        self.org_dir(org).join("snapshot")
    }
}

fn snap_err(e: &anyhow::Error) -> &SnapshotError {
    e.downcast_ref::<SnapshotError>()
        .unwrap_or_else(|| panic!("not a SnapshotError: {e:#}"))
}

fn vsock_line(t: &Tier, org: &str, req: &str) -> String {
    let mut s = UnixStream::connect(t.org_dir(org).join("v.sock")).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    writeln!(s, "{req}").unwrap();
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line).unwrap();
    line.trim_end().to_string()
}

fn mark_set(t: &Tier, org: &str, text: &str) {
    assert_eq!(vsock_line(t, org, &format!("MARK_SET {text}")), "OK");
}

fn mark_get(t: &Tier, org: &str) -> String {
    vsock_line(t, org, "MARK_GET")
}

fn volume_mark_set(t: &Tier, org: &str, bytes: &[u8]) {
    let f = OpenOptions::new().write(true).open(t.volume(org)).unwrap();
    f.write_all_at(bytes, VOL_MARK_OFFSET).unwrap();
}

fn volume_mark_get(t: &Tier, org: &str, len: usize) -> Vec<u8> {
    let f = fs::File::open(t.volume(org)).unwrap();
    let mut b = vec![0u8; len];
    f.read_exact_at(&mut b, VOL_MARK_OFFSET).unwrap();
    b
}

fn boot_org(t: &Tier, sup: &OrgVmSupervisor, org: &str) -> OrgVmState {
    sup.provision(org, limits()).unwrap();
    let st = sup.boot(org).unwrap();
    // Give the guest a distinct memory marker and volume marker.
    mark_set(t, org, &format!("marker-of-{org}"));
    volume_mark_set(t, org, format!("disk-of-{org}").as_bytes());
    st
}

fn hash_file(path: &Path) -> Vec<u8> {
    use sha2::{Digest, Sha256};
    Sha256::digest(fs::read(path).unwrap()).to_vec()
}

fn no_vmm(sup: &OrgVmSupervisor, org: &str) -> bool {
    !matches!(sup.status(org).unwrap(), OrgVmStatus::Running { .. })
}

// ---------------------------------------------------------------------------
// The option off: refused by name, never emulated
// ---------------------------------------------------------------------------

#[test]
fn defeat_option_off_snapshot_and_resume_are_refused_by_name_and_boot_stop_adopt_still_work() {
    let t = Tier::new();
    let sup = t.sup();
    let off = SnapshotProfile::default();
    assert!(!off.enabled);
    let st = boot_org(&t, &sup, "off-a");

    // Park with the flag unset: refused by name, the VM keeps running, nothing is stored.
    let e = sup.park("off-a", &off).unwrap_err();
    assert!(
        matches!(
            snap_err(&e),
            SnapshotError::Refused {
                prerequisite: OrgVmPrerequisite::OperatorConfiguration,
                ..
            }
        ),
        "{e:#}"
    );
    assert!(matches!(
        sup.status("off-a").unwrap(),
        OrgVmStatus::Running { generation: 1, .. }
    ));
    assert!(!t.snap("off-a").join("manifests").exists());

    // Park for real (flag set), then try to resume with the flag unset.
    sup.park("off-a", &SnapshotProfile::experimental()).unwrap();
    let before = t.state("off-a");
    let e = sup.resume("off-a", &off).unwrap_err();
    assert!(matches!(
        snap_err(&e),
        SnapshotError::Refused {
            prerequisite: OrgVmPrerequisite::OperatorConfiguration,
            ..
        }
    ));
    // Not emulated by a cold boot: no process, same generation, no memory file anywhere.
    assert_eq!(t.state("off-a"), before);
    assert!(no_vmm(&sup, "off-a"));
    assert!(!t.snap("off-a").join("live/vm.mem").exists());
    assert!(!t.snap("off-a").join("restore/vm.mem").exists());

    // The default lifecycle is untouched: boot, adopt and stop still work on the same org.
    let again = sup.boot("off-a").unwrap();
    assert_eq!(again.generation, st.generation + 1);
    assert!(sup.adopt("off-a").unwrap().is_some());
    sup.stop("off-a", again.generation).unwrap();
}

// ---------------------------------------------------------------------------
// Park and resume with a guest-visible marker
// ---------------------------------------------------------------------------

#[test]
fn a_parked_vm_resumes_and_the_guest_marker_and_disk_survive() {
    let t = Tier::new();
    let sup = t.sup();
    let on = SnapshotProfile::experimental();
    let st = boot_org(&t, &sup, "res-a");
    assert_eq!(mark_get(&t, "res-a"), "marker-of-res-a");

    let park = sup.park("res-a", &on).unwrap();
    assert_eq!(park.generation, st.generation);
    assert!(no_vmm(&sup, "res-a"), "a parked VM has no process");
    assert!(matches!(
        sup.status("res-a").unwrap(),
        OrgVmStatus::Stopped { .. }
    ));

    // The disk drifts while parked. A resume must bring back the parked disk.
    volume_mark_set(&t, "res-a", b"DRIFTED-DISK!");

    let (after, report) = sup.resume("res-a", &on).unwrap();
    assert_eq!(
        after.generation,
        st.generation + 1,
        "resume is the next generation"
    );
    assert_eq!(report.generation, after.generation);
    assert_eq!(
        mark_get(&t, "res-a"),
        "marker-of-res-a",
        "the guest marker is read after resume"
    );
    assert_eq!(volume_mark_get(&t, "res-a", 13), b"disk-of-res-a");
    // The control channel works on the new generation with the rotated key.
    let who = sup
        .guest_call("res-a", PORT, &json!({"op": "identity"}))
        .unwrap();
    assert_eq!(who["generation"], after.generation);
    // The manifest of the consumed snapshot is stale: a second resume has nothing to resume.
    sup.stop("res-a", after.generation).unwrap();
    let e = sup.resume("res-a", &on).unwrap_err();
    assert!(
        matches!(snap_err(&e), SnapshotError::NoSnapshot { .. }),
        "{e:#}"
    );
    assert!(no_vmm(&sup, "res-a"));

    // Control: a plain cold boot of a parked org does NOT bring the marker back. Without this the
    // marker check above would prove nothing.
    let t2 = Tier::new();
    let sup2 = t2.sup();
    boot_org(&t2, &sup2, "res-b");
    sup2.park("res-b", &on).unwrap();
    sup2.boot("res-b").unwrap();
    assert_eq!(mark_get(&t2, "res-b"), "", "a cold boot has no marker");
    let g = t2.state("res-b").generation;
    sup2.stop("res-b", g).unwrap();
}

#[test]
fn resume_time_is_measured_and_bounded() {
    // The bound is generous on purpose: this is the stand-in VMM on a loaded developer host.
    const BOUND_MS: u128 = 5_000;
    let t = Tier::new();
    let sup = t.sup();
    let on = SnapshotProfile::experimental();
    boot_org(&t, &sup, "time-a");
    let park = sup.park("time-a", &on).unwrap();
    let (st, r) = sup.resume("time-a", &on).unwrap();
    println!(
        "[advisory, experimental, stand-in VMM, not Firecracker] park_ms={} resume_total_ms={} resume_restore_ms={} bound_ms={BOUND_MS} bytes={}",
        park.elapsed.as_millis(),
        r.total_elapsed.as_millis(),
        r.restore_elapsed.as_millis(),
        park.bytes
    );
    assert!(r.restore_elapsed <= r.total_elapsed);
    assert!(
        r.total_elapsed.as_millis() < BOUND_MS,
        "resume took {:?}",
        r.total_elapsed
    );
    sup.stop("time-a", st.generation).unwrap();
}

// ---------------------------------------------------------------------------
// Refusals never fall back
// ---------------------------------------------------------------------------

#[test]
fn a_refused_resume_never_falls_back_to_a_cold_boot_or_another_store() {
    let t = Tier::new();
    let sup = t.sup();
    let on = SnapshotProfile::experimental();
    for o in ["fb-a", "fb-b"] {
        boot_org(&t, &sup, o);
        sup.park(o, &on).unwrap();
    }
    let assert_untouched = |org: &str, before: &OrgVmState, vol: &[u8]| {
        assert_eq!(&t.state(org), before, "state is unchanged by a refusal");
        assert!(no_vmm(&sup, org));
        assert!(!t.snap(org).join("live/vm.mem").exists());
        assert!(!t.snap(org).join("restore/vm.mem").exists());
        assert_eq!(hash_file(&t.volume(org)), vol, "the volume is unchanged");
    };

    // A chunk is missing from the org's own store. org fb-b's store holds a copy of the same
    // content, and it must not be consulted.
    let (sa, sb) = (t.state("fb-a"), t.state("fb-b"));
    let (va, vb) = (hash_file(&t.volume("fb-a")), hash_file(&t.volume("fb-b")));
    let m = Manifest::read(&t.snap("fb-a").join("manifests"), "g1", &sa.org, &sa.canary).unwrap();
    let first = &m.part("memory").unwrap().chunks[..64].to_string();
    let path = t
        .snap("fb-a")
        .join("chunks")
        .join(&first[..2])
        .join(&first[2..]);
    fs::remove_file(&path).unwrap();
    let e = sup.resume("fb-a", &on).unwrap_err();
    assert!(
        matches!(snap_err(&e), SnapshotError::ChunkUnavailable),
        "{e:#}"
    );
    assert_untouched("fb-a", &sa, &va);

    // A damaged chunk is refused, not used.
    let mfb = Manifest::read(&t.snap("fb-b").join("manifests"), "g1", &sb.org, &sb.canary).unwrap();
    let c = &mfb.part("memory").unwrap().chunks[..64].to_string();
    let p = t.snap("fb-b").join("chunks").join(&c[..2]).join(&c[2..]);
    let mut perm = fs::metadata(&p).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perm, 0o600);
    fs::set_permissions(&p, perm).unwrap();
    let mut bytes = fs::read(&p).unwrap();
    bytes[0] ^= 0xff;
    fs::write(&p, bytes).unwrap();
    let e = sup.resume("fb-b", &on).unwrap_err();
    assert!(matches!(snap_err(&e), SnapshotError::ChunkCorrupt), "{e:#}");
    assert_untouched("fb-b", &sb, &vb);

    // An org that was never parked has nothing to resume.
    sup.provision("fb-c", limits()).unwrap();
    let e = sup.resume("fb-c", &on).unwrap_err();
    assert!(
        matches!(snap_err(&e), SnapshotError::NoSnapshot { .. }),
        "{e:#}"
    );
    assert!(no_vmm(&sup, "fb-c"));

    // A VMM that starts without loading the restored memory is a cold boot: refused, and stopped.
    let t2 = Tier::new();
    let sup2 = t2.sup();
    boot_org(&t2, &sup2, "fb-d");
    sup2.park("fb-d", &on).unwrap();
    let cold = t2.sup_with(launcher(true));
    let e = cold.resume("fb-d", &on).unwrap_err();
    assert!(matches!(snap_err(&e), SnapshotError::NotLoaded), "{e:#}");
    assert!(no_vmm(&cold, "fb-d"), "the cold-booted VMM was stopped");
    // The refusal is not silent about what happened: the cold boot spent a generation, so the
    // snapshot is consumed and a second resume has nothing to resume. Nothing is running.
    assert_eq!(t2.state("fb-d").generation, 2);
    let e = cold.resume("fb-d", &on).unwrap_err();
    assert!(
        matches!(snap_err(&e), SnapshotError::NoSnapshot { .. }),
        "{e:#}"
    );
    assert!(!t2.snap("fb-d").join("restore/vm.mem").exists());
}

// ---------------------------------------------------------------------------
// Per-org isolation
// ---------------------------------------------------------------------------

fn median(mut v: Vec<Duration>) -> Duration {
    v.sort();
    v[v.len() / 2]
}

/// The stated timing bound: the median time to refuse an address that is another org's differs
/// from the median time to refuse an address that exists nowhere by less than this.
const TIMING_BOUND: Duration = Duration::from_millis(2);

#[test]
fn per_org_isolation_refuses_foreign_chunks() {
    let t = Tier::new();
    let sup = t.sup();
    let on = SnapshotProfile::experimental();
    for o in ["iso-a", "iso-b"] {
        boot_org(&t, &sup, o);
        sup.park(o, &on).unwrap();
    }
    let (sa, sb) = (t.state("iso-a"), t.state("iso-b"));
    let ma = Manifest::read(
        &t.snap("iso-a").join("manifests"),
        "g1",
        &sa.org,
        &sa.canary,
    )
    .unwrap();
    let a_addr = ma.part("memory").unwrap().chunks[64..128].to_string();
    let a_path = t
        .snap("iso-a")
        .join("chunks")
        .join(&a_addr[..2])
        .join(&a_addr[2..]);
    assert!(
        a_path.exists(),
        "the control: the address is real in org A's store"
    );
    let store_a = ChunkStore::open(&t.snap("iso-a").join("chunks"), &sa.org, &sa.canary).unwrap();
    assert!(store_a.get(&a_addr).is_ok());

    // Org B asks for org A's address, and for an address that exists nowhere. Same refusal.
    let store_b = ChunkStore::open(&t.snap("iso-b").join("chunks"), &sb.org, &sb.canary).unwrap();
    let nowhere = "ab".repeat(32);
    let foreign = store_b.get(&a_addr).unwrap_err();
    let absent = store_b.get(&nowhere).unwrap_err();
    assert!(matches!(foreign, SnapshotError::ChunkUnavailable));
    assert!(matches!(absent, SnapshotError::ChunkUnavailable));
    assert_eq!(foreign.to_string(), absent.to_string());
    // An address that is not an address at all is the same refusal too.
    assert!(matches!(
        store_b.get("not-an-address").unwrap_err(),
        SnapshotError::ChunkUnavailable
    ));
    // No timing difference above the stated bound.
    let time = |addr: &str| {
        median(
            (0..400)
                .map(|_| {
                    let s = Instant::now();
                    let _ = store_b.get(addr);
                    s.elapsed()
                })
                .collect(),
        )
    };
    let (tf, tn) = (time(&a_addr), time(&nowhere));
    let diff = tf.abs_diff(tn);
    println!(
        "[advisory] foreign-chunk refusal median {tf:?}, absent-chunk refusal median {tn:?}, difference {diff:?}, bound {TIMING_BOUND:?}"
    );
    assert!(diff < TIMING_BOUND, "timing difference {diff:?}");
    // Storing the same content in B reports it as new: B learns nothing about A's chunks.
    let a_bytes = store_a.get(&a_addr).unwrap();
    let (addr, fresh) = store_b.put(&a_bytes).unwrap();
    assert_eq!(addr, a_addr);
    assert!(fresh, "dedup never crosses orgs, so B's put cannot probe A");

    // A store directory that holds chunks but lost its OWNER record is not adopted by whoever opens it.
    let orphan = t.snap("iso-a2").join("chunks");
    fs::create_dir_all(orphan.join("ab")).unwrap();
    assert!(matches!(
        ChunkStore::open(&orphan, &sb.org, &sb.canary).unwrap_err(),
        SnapshotError::StoreForeign
    ));
    // A dangling symlink at a chunk path is not "already present".
    let own = ChunkStore::open(&t.snap("iso-b3").join("chunks"), &sb.org, &sb.canary).unwrap();
    let probe = vec![7u8; 4096];
    let (pa, _) = own.put(&probe).unwrap();
    let pp = t
        .snap("iso-b3")
        .join("chunks")
        .join(&pa[..2])
        .join(&pa[2..]);
    fs::remove_file(&pp).unwrap();
    std::os::unix::fs::symlink("/nonexistent-target", &pp).unwrap();
    assert!(matches!(
        own.put(&probe).unwrap_err(),
        SnapshotError::StoreForeign
    ));
    assert!(matches!(
        own.get(&pa).unwrap_err(),
        SnapshotError::ChunkUnavailable
    ));

    // Defeat run: point org B at org A's chunk store (a symlink). The open is refused.
    let b_chunks = t.snap("iso-b2").join("chunks");
    fs::create_dir_all(b_chunks.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(t.snap("iso-a").join("chunks"), &b_chunks).unwrap();
    assert!(matches!(
        ChunkStore::open(&b_chunks, &sb.org, &sb.canary).unwrap_err(),
        SnapshotError::StoreForeign
    ));
    // The same by an owner record: A's directory opened as org B.
    assert!(matches!(
        ChunkStore::open(&t.snap("iso-a").join("chunks"), &sb.org, &sb.canary).unwrap_err(),
        SnapshotError::StoreForeign
    ));
    // And through the supervisor: B's snapshot directory is replaced by a link to A's.
    let b_snap = t.snap("iso-b");
    let moved = t.org_dir("iso-b").join("snapshot-moved");
    fs::rename(&b_snap, &moved).unwrap();
    std::os::unix::fs::symlink(t.snap("iso-a"), &b_snap).unwrap();
    let before = t.state("iso-b");
    let vol = hash_file(&t.volume("iso-b"));
    // The manifest of A at g1 is found through the link, and it is not B's.
    let e = sup.resume("iso-b", &on).unwrap_err();
    assert!(
        matches!(
            snap_err(&e),
            SnapshotError::ManifestInvalid | SnapshotError::StoreForeign
        ),
        "{e:#}"
    );
    assert_eq!(t.state("iso-b"), before);
    assert_eq!(hash_file(&t.volume("iso-b")), vol);
    assert!(no_vmm(&sup, "iso-b"));
    fs::remove_file(&b_snap).unwrap();
    fs::rename(&moved, &b_snap).unwrap();

    // Defeat run: A's manifest copied into B's directory is refused (org and canary differ).
    fs::copy(
        t.snap("iso-a").join("manifests/g1.json"),
        t.snap("iso-b").join("manifests/g1.json"),
    )
    .unwrap();
    let e = sup.resume("iso-b", &on).unwrap_err();
    assert!(
        matches!(snap_err(&e), SnapshotError::ManifestInvalid),
        "{e:#}"
    );

    // Defeat run: a manifest that is validly B's, but lists A's chunk addresses. B's store lacks
    // them, so the restore is refused with the same refusal and B is untouched.
    let forged = Manifest::new(&sb.org, &sb.canary, sb.generation, ma.parts.clone());
    forged
        .write(&t.snap("iso-b").join("manifests"), "g1")
        .unwrap();
    let e = sup.resume("iso-b", &on).unwrap_err();
    assert!(
        matches!(snap_err(&e), SnapshotError::ChunkUnavailable),
        "{e:#}"
    );
    assert_eq!(t.state("iso-b"), before);
    assert_eq!(hash_file(&t.volume("iso-b")), vol);
    assert!(no_vmm(&sup, "iso-b"));
    assert!(!t.snap("iso-b").join("restore/vm.mem").exists());
}

// ---------------------------------------------------------------------------
// Storage: deduplication across near-identical VMs
// ---------------------------------------------------------------------------

/// A memory image of `CHUNKS` chunks, shared by every VM, with some chunks replaced per VM.
struct Fixture {
    common: Vec<u8>,
    chunks: usize,
}

impl Fixture {
    fn new(total_bytes: usize) -> Self {
        let mut common = vec![0u8; total_bytes];
        splitmix(0xC0FFEE, &mut common);
        Self {
            chunks: total_bytes / CHUNK_BYTES,
            common,
        }
    }
    /// VM `v` is the common image, except that `unique` chunks are its own.
    fn reader(&self, v: u64, unique: usize) -> VmReader<'_> {
        VmReader {
            fx: self,
            v,
            unique,
            pos: 0,
            own: vec![0u8; CHUNK_BYTES],
            own_idx: usize::MAX,
        }
    }
}

struct VmReader<'a> {
    fx: &'a Fixture,
    v: u64,
    unique: usize,
    pos: usize,
    own: Vec<u8>,
    own_idx: usize,
}

impl VmReader<'_> {
    fn is_unique(&self, idx: usize) -> bool {
        // VM 0 is the base. VM v (v >= 1) replaces `unique` chunks, spread from a per-VM start.
        self.v > 0
            && ((idx + self.fx.chunks - (self.v as usize * 7) % self.fx.chunks) % self.fx.chunks)
                < self.unique
    }
}

impl Read for VmReader<'_> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.pos >= self.fx.common.len() {
            return Ok(0);
        }
        let idx = self.pos / CHUNK_BYTES;
        let within = self.pos % CHUNK_BYTES;
        let n = out.len().min(CHUNK_BYTES - within);
        if self.is_unique(idx) {
            if self.own_idx != idx {
                splitmix((self.v << 32) | idx as u64 | 1 << 62, &mut self.own);
                self.own_idx = idx;
            }
            out[..n].copy_from_slice(&self.own[within..within + n]);
        } else {
            out[..n].copy_from_slice(&self.fx.common[self.pos..self.pos + n]);
        }
        self.pos += n;
        Ok(n)
    }
}

/// Ingest N near-identical VMs into one org's store. Returns `(n, physical bytes)` after VM 1
/// and after each requested count, measured by allocated blocks.
fn ingest_vms(
    fx: &Fixture,
    unique: usize,
    counts: &[usize],
    sharing: Sharing,
) -> Vec<(usize, u64)> {
    let dir = tempfile::tempdir().unwrap();
    let snap = dir.path().join("snap");
    let store =
        ChunkStore::open_with(&snap.join("chunks"), "ratio-org", "canary", sharing).unwrap();
    let mut out = Vec::new();
    let max = *counts.iter().max().unwrap();
    for v in 0..max {
        let (part, ..) = store
            .ingest("memory", &mut fx.reader(v as u64, unique))
            .unwrap();
        Manifest::new("ratio-org", "canary", v as u64, vec![part])
            .write(&snap.join("manifests"), &format!("vm{v}"))
            .unwrap();
        let n = v + 1;
        if n == 1 || counts.contains(&n) {
            out.push((n, allocated_bytes(&snap).unwrap()));
        }
    }
    out
}

fn print_ratios(label: &str, rows: &[(usize, u64)]) {
    let one = rows[0].1 as f64;
    for (n, bytes) in rows {
        println!(
            "[advisory] {label}: N={n} allocated={:.1} MiB ratio={:.4}",
            *bytes as f64 / 1048576.0,
            *bytes as f64 / one
        );
    }
}

const FIXTURE_BYTES: usize = 256 << 20;

// legacy-4 as restated by the planner on 10 December 2026: at 99 percent identical the measured
// ratio is within 1 percent of the ideal 1 + (N-1)u, and at 99.9 percent identical it is at most
// 1.05, for N of 2, 8 and 32, by allocated blocks on a 256 MiB or larger incompressible fixture.

#[test]
fn storage_ratio_for_n_near_identical_vms_is_near_one_point_oh_one() {
    // 1023 of 1024 chunks identical (99.9 percent), incompressible, 256 MiB per VM.
    assert!(FIXTURE_BYTES >= 256 << 20);
    let fx = Fixture::new(FIXTURE_BYTES);
    let rows = ingest_vms(&fx, 1, &[2, 8, 32], Sharing::Shared);
    print_ratios("99.9% identical, allocated blocks", &rows);
    let one = rows[0].1 as f64;
    assert!(
        one >= FIXTURE_BYTES as f64,
        "one VM is at least its content"
    );
    for (n, bytes) in &rows[1..] {
        let ratio = *bytes as f64 / one;
        assert!(ratio <= 1.05, "N={n}: ratio {ratio:.4} exceeds 1.05");
        // Measured by blocks, not by logical size: N logical copies would be N times larger.
        assert!((*bytes as f64) < 0.6 * (*n as f64) * FIXTURE_BYTES as f64);
    }
}

#[test]
fn storage_ratio_for_n_near_identical_vms_is_near_one_point_oh_one_at_99_percent_follows_the_ideal_bound(
) {
    // 99 percent identical means about 1 percent of every VM is its own. N VMs then hold the base
    // plus (N-1) unique shares, so the ideal ratio is 1 + (N-1) * 0.0098, which is 1.0098 at
    // N=2, 1.07 at N=8 and 1.30 at N=32. No store can do better on incompressible content, so the
    // 1.05 bound cannot hold at N=8 and N=32 for this fixture. The assertion is the restated
    // legacy-4: the measured ratio is within 1 percent of the ideal (relative), with u the unique
    // fraction after chunk rounding (10 of 1024 chunks).
    assert!(FIXTURE_BYTES >= 256 << 20);
    let fx = Fixture::new(FIXTURE_BYTES);
    let unique = 10; // 10 of 1024 chunks
    let rows = ingest_vms(&fx, unique, &[2, 8, 32], Sharing::Shared);
    print_ratios("99% identical, allocated blocks", &rows);
    let one = rows[0].1 as f64;
    let share = unique as f64 / fx.chunks as f64;
    for (n, bytes) in &rows[1..] {
        let ratio = *bytes as f64 / one;
        let ideal = 1.0 + (*n as f64 - 1.0) * share;
        println!("[advisory] N={n}: measured {ratio:.4}, ideal {ideal:.4}");
        assert!(
            (ratio - ideal).abs() <= 0.01 * ideal,
            "N={n}: {ratio:.4} is not within 1 percent of the ideal {ideal:.4}"
        );
        assert!(
            ratio >= ideal - 0.001,
            "the ideal is a floor, {ratio:.4} vs {ideal:.4}"
        );
    }
    assert!(
        rows[1].1 as f64 / one <= 1.05,
        "two VMs at 99 percent are within 1.05"
    );
}

#[test]
fn defeat_dedup_off_the_storage_ratio_is_near_n() {
    let fx = Fixture::new(64 << 20);
    let rows = ingest_vms(&fx, 1, &[2], Sharing::Disabled);
    let ratio = rows[1].1 as f64 / rows[0].1 as f64;
    println!("[advisory] sharing disabled, N=2: ratio {ratio:.4}");
    assert!(
        ratio > 1.9,
        "without sharing two VMs take about twice one, got {ratio:.4}"
    );
    assert!(ratio > 1.05, "the 1.05 bound fails when sharing is off");
    // The control: sharing on, the same fixture.
    let on = ingest_vms(&fx, 1, &[2], Sharing::Shared);
    assert!(on[1].1 as f64 / on[0].1 as f64 <= 1.05);
}

#[test]
fn successive_parks_of_one_org_share_their_chunks() {
    let t = Tier::new();
    let sup = t.sup();
    let on = SnapshotProfile::experimental();
    boot_org(&t, &sup, "gen-a");
    let first = sup.park("gen-a", &on).unwrap();
    assert!(first.new_chunks > 0);
    let one = allocated_bytes(&t.snap("gen-a")).unwrap();
    let (st, _) = sup.resume("gen-a", &on).unwrap();
    mark_set(&t, "gen-a", "a-later-marker");
    let second = sup.park("gen-a", &on).unwrap();
    assert_eq!(second.generation, st.generation);
    assert!(
        second.reused_chunks > 4 * second.new_chunks,
        "the second park stores only what changed: new {} reused {}",
        second.new_chunks,
        second.reused_chunks
    );
    let two = allocated_bytes(&t.snap("gen-a")).unwrap();
    println!(
        "[advisory] two parks of one org: ratio {:.3}",
        two as f64 / one as f64
    );
    assert!(two as f64 / one as f64 <= 1.25);
    let _ = OrgId::new("gen-a");
}
