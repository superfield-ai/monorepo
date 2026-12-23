//! Unit tests of the install checks with injected facts.

use super::*;
use std::collections::BTreeMap;

struct Fake {
    paths: BTreeMap<PathBuf, PathFacts>,
    files: BTreeMap<PathBuf, Vec<(String, PathFacts)>>,
    memlock: Option<u64>,
    core: Option<u64>,
    dumpable: Option<i32>,
    caps: Option<u64>,
    euid: u32,
    mounts: Vec<String>,
    users: Vec<u32>,
    launcher: bool,
    /// Resolved paths, for a path reached through a symlink.
    real: BTreeMap<PathBuf, PathBuf>,
}

const CORE: u32 = 990;
const SVC: u32 = 991;

const SHIPPER: &str = "/usr/libexec/ccsd/ccsd-audit-shipper";

fn file(uid: u32, mode: u32) -> PathFacts {
    PathFacts {
        uid,
        mode,
        is_dir: false,
    }
}

fn dir(uid: u32, mode: u32) -> PathFacts {
    PathFacts {
        uid,
        mode,
        is_dir: true,
    }
}

fn good() -> Fake {
    let mut paths = BTreeMap::new();
    for p in ["/srv/ccsd/store", "/srv/ccsd/sock"] {
        paths.insert(PathBuf::from(p), dir(CORE, 0o700));
    }
    paths.insert("/srv/ccsd".into(), dir(CORE, 0o755));
    paths.insert("/srv".into(), dir(0, 0o755));
    for p in ["/", "/usr", "/usr/libexec", "/usr/libexec/ccsd"] {
        paths.insert(PathBuf::from(p), dir(0, 0o755));
    }
    for p in ["/usr/libexec/ccsd/ccsd", SHIPPER] {
        paths.insert(p.into(), file(0, 0o755));
    }
    paths.insert("/usr/local/libexec/fastenv".into(), dir(0, 0o755));
    paths.insert(
        "/usr/local/libexec/fastenv/fastenv-ns".into(),
        PathFacts {
            uid: 0,
            mode: 0o755,
            is_dir: false,
        },
    );
    Fake {
        paths,
        files: BTreeMap::new(),
        memlock: Some(u64::MAX),
        core: Some(0),
        dumpable: Some(0),
        caps: Some(0),
        euid: CORE,
        mounts: ["rw", "nosuid", "nodev", "noexec"]
            .map(String::from)
            .to_vec(),
        users: vec![CORE, SVC],
        launcher: true,
        real: BTreeMap::new(),
    }
}

impl HostFacts for Fake {
    fn stat(&self, p: &Path) -> Option<PathFacts> {
        self.paths.get(p).cloned()
    }
    fn entries(&self, d: &Path) -> Option<Vec<(String, PathFacts)>> {
        Some(self.files.get(d).cloned().unwrap_or_default())
    }
    fn memlock_soft(&self) -> Option<u64> {
        self.memlock
    }
    fn core_soft(&self) -> Option<u64> {
        self.core
    }
    fn dumpable(&self) -> Option<i32> {
        self.dumpable
    }
    fn cap_eff(&self) -> Option<u64> {
        self.caps
    }
    fn euid(&self) -> u32 {
        self.euid
    }
    fn mount_options(&self, _: &Path) -> Option<Vec<String>> {
        Some(self.mounts.clone())
    }
    fn user_exists(&self, u: u32) -> bool {
        self.users.contains(&u)
    }
    fn exe_path(&self) -> Option<PathBuf> {
        Some("/usr/libexec/ccsd/ccsd".into())
    }
    fn egress_launcher(&self) -> Option<PathBuf> {
        self.launcher
            .then(|| "/usr/local/libexec/fastenv/fastenv-ns".into())
    }
    fn real_path(&self, p: &Path) -> Option<PathBuf> {
        self.real.get(p).cloned()
    }
}

fn spec() -> Spec {
    Spec {
        core_uid: CORE,
        service_uid: SVC,
        store_dir: "/srv/ccsd/store".into(),
        socket: "/srv/ccsd/sock/ccsd.sock".into(),
        programs: vec![SHIPPER.into()],
    }
}

fn failed(f: &Fake) -> Vec<&'static str> {
    check(&spec(), f)
        .into_iter()
        .filter(|c| c.failed.is_some())
        .map(|c| c.name)
        .collect()
}

#[test]
fn a_host_with_every_control_passes_and_every_control_is_named() {
    let f = good();
    let o = check(&spec(), &f);
    assert_eq!(o.len(), CONTROLS.len() + 1);
    assert!(o.iter().all(|c| c.failed.is_none()), "{}", report(&o));
    assert!(enforce(&spec(), &f).is_ok());
    assert!(report(&o).contains("memory-locking: met"));
}

#[test]
fn each_missing_control_fails_by_its_own_name_and_only_that_one() {
    type Break = Box<dyn Fn(&mut Fake)>;
    let cases: Vec<(&str, Break)> = vec![
        ("core-service-uids", Box::new(|f| f.users = vec![CORE])),
        (
            "store-dir-owner-mode",
            Box::new(|f| {
                f.paths.insert("/srv/ccsd/store".into(), dir(CORE, 0o755));
            }),
        ),
        (
            "socket-dir-owner-mode",
            Box::new(|f| {
                f.paths.insert("/srv/ccsd/sock".into(), dir(SVC, 0o755));
            }),
        ),
        (
            "socket-file-mode",
            Box::new(|f| {
                f.paths.insert(
                    "/srv/ccsd/sock/ccsd.sock".into(),
                    PathFacts {
                        uid: CORE,
                        mode: 0o140666,
                        is_dir: false,
                    },
                );
            }),
        ),
        ("memory-locking", Box::new(|f| f.memlock = Some(65536))),
        ("core-dumps-disabled", Box::new(|f| f.core = Some(u64::MAX))),
        ("no-capabilities", Box::new(|f| f.caps = Some(1 << 7))),
        (
            "restricted-mounts",
            Box::new(|f| f.mounts = vec!["rw".into(), "nosuid".into()]),
        ),
        (
            "no-writable-executables",
            Box::new(|f| {
                f.paths.insert("/usr/libexec/ccsd".into(), dir(0, 0o777));
            }),
        ),
        ("egress-launcher", Box::new(|f| f.launcher = false)),
    ];
    for (name, break_it) in cases {
        let mut f = good();
        break_it(&mut f);
        assert_eq!(failed(&f), vec![name], "{name}");
        let e = enforce(&spec(), &f).unwrap_err();
        assert!(e.contains(name) && e.contains("never falls back"), "{e}");
    }
}

#[test]
fn one_uid_for_core_and_service_and_root_are_refused() {
    let mut s = spec();
    s.service_uid = CORE;
    let o = check(&s, &good());
    assert!(o[0].failed.as_ref().unwrap().contains("share uid"));
    s.service_uid = 0;
    let o = check(&s, &good());
    assert!(o[0].failed.as_ref().unwrap().contains("root"));
}

#[test]
fn a_dumpable_process_and_a_root_process_fail() {
    let mut f = good();
    f.dumpable = Some(1);
    assert_eq!(failed(&f), vec!["core-dumps-disabled"]);
    let mut f = good();
    f.euid = 0;
    assert_eq!(failed(&f), vec!["no-capabilities"]);
}

#[test]
fn an_executable_file_in_the_store_directory_fails() {
    let mut f = good();
    f.files.insert(
        "/srv/ccsd/store".into(),
        vec![(
            "evil".into(),
            PathFacts {
                uid: CORE,
                mode: 0o100700,
                is_dir: false,
            },
        )],
    );
    assert_eq!(failed(&f), vec!["no-writable-executables"]);
}

#[test]
fn a_missing_store_directory_fails_by_name() {
    let mut f = good();
    f.paths.remove(Path::new("/srv/ccsd/store"));
    assert_eq!(failed(&f), vec!["store-dir-owner-mode"]);
}

#[test]
fn the_plan_names_each_control_and_runs_nothing() {
    let p = plan(
        "ccsd",
        "ccsd-svc",
        Path::new("/srv/ccsd/store"),
        Path::new("/srv/ccsd/sock/ccsd.sock"),
        Path::new("/usr/libexec/ccsd/ccsd"),
    );
    for c in CONTROLS.iter().chain([&EGRESS]) {
        assert!(p.contains(c), "plan lacks {c}");
    }
    assert!(p.contains("useradd") && p.contains("LimitCORE=0"));
    assert!(!p.contains("sysctl -w") && !p.contains("sysctl --"));
}

#[test]
fn real_facts_read_this_host() {
    let r = RealFacts;
    assert!(r.stat(Path::new("/")).unwrap().is_dir);
    assert!(r.memlock_soft().is_some());
    assert!(r.core_soft().is_some());
    assert!(r.dumpable().is_some());
    assert!(r.cap_eff().is_some());
    assert!(r.mount_options(Path::new("/")).is_some());
    assert!(r.user_exists(0));
    assert!(r.exe_path().is_some());
}

#[test]
fn a_program_owned_by_core_and_owner_writable_fails_but_a_root_one_passes() {
    let mut f = good();
    f.paths.insert(
        "/usr/libexec/ccsd/ccsd".into(),
        PathFacts {
            uid: CORE,
            mode: 0o755,
            is_dir: false,
        },
    );
    assert_eq!(failed(&f), vec!["no-writable-executables"]);
}

#[test]
fn an_egress_launcher_the_core_or_others_can_write_fails() {
    for (path, facts) in [
        (
            "/usr/local/libexec/fastenv/fastenv-ns",
            PathFacts {
                uid: CORE,
                mode: 0o755,
                is_dir: false,
            },
        ),
        (
            "/usr/local/libexec/fastenv/fastenv-ns",
            PathFacts {
                uid: 0,
                mode: 0o775,
                is_dir: false,
            },
        ),
        ("/usr/local/libexec/fastenv", dir(0, 0o777)),
    ] {
        let mut f = good();
        f.paths.insert(path.into(), facts);
        assert_eq!(failed(&f), vec!["egress-launcher"], "{path}");
    }
}

/// Review of 11 December 2026, finding I4: a permitted or ambient capability
/// counts even when the effective set is empty.
#[test]
fn a_permitted_or_ambient_capability_counts_as_held() {
    let clean = "Name:\tccsd\nCapInh:\t0000000000000000\nCapPrm:\t0000000000000000\n\
                 CapEff:\t0000000000000000\nCapBnd:\t000001ffffffffff\nCapAmb:\t0000000000000000\n";
    assert_eq!(
        status_caps(clean, &["CapEff:", "CapPrm:", "CapAmb:"]),
        Some(0)
    );
    let prm = clean.replace("CapPrm:\t0000000000000000", "CapPrm:\t000001ffffffffff");
    assert_eq!(
        status_caps(&prm, &["CapEff:"]),
        Some(0),
        "CapEff alone misses it"
    );
    assert_eq!(
        status_caps(&prm, &["CapEff:", "CapPrm:", "CapAmb:"]),
        Some(0x1ff_ffff_ffff)
    );
    let amb = clean.replace("CapAmb:\t0000000000000000", "CapAmb:\t0000000000000400");
    assert_eq!(
        status_caps(&amb, &["CapEff:", "CapPrm:", "CapAmb:"]),
        Some(0x400)
    );
    let no_amb = clean.replace("CapAmb:\t0000000000000000\n", "");
    assert_eq!(
        status_caps(&no_amb, &["CapEff:", "CapPrm:", "CapAmb:"]),
        None
    );
}

/// The real host check: this test process holds no capability and no root id.
#[test]
fn this_unprivileged_test_process_passes_the_real_capability_check() {
    let f = RealFacts;
    assert!(!f.any_root_id(), "tests never run as root");
    assert_eq!(f.caps_held(), Some(0));
}

/// Review of 11 December 2026, finding I2: a program the core uid owns fails
/// even at mode 0555, since its owner can chmod it writable again. The audit
/// shipper is checked like the daemon's own program.
#[test]
fn a_core_owned_program_of_mode_0555_fails_and_the_shipper_is_checked() {
    for p in ["/usr/libexec/ccsd/ccsd", SHIPPER] {
        let mut f = good();
        f.paths.insert(p.into(), file(CORE, 0o100555));
        assert_eq!(failed(&f), vec!["no-writable-executables"], "{p}");
        let e = enforce(&spec(), &f).unwrap_err();
        assert!(e.contains(p) && e.contains("must belong to root"), "{e}");
    }
    // A core-owned directory above the program fails the same way.
    let mut f = good();
    f.paths.insert("/usr/libexec/ccsd".into(), dir(CORE, 0o555));
    assert_eq!(failed(&f), vec!["no-writable-executables"]);
}

/// Finding I2: a shipper the check cannot find or reads as other writable
/// fails, and so does one reached through a symlink into a writable place.
#[test]
fn an_unchecked_or_writable_shipper_path_fails() {
    let mut f = good();
    f.paths.remove(Path::new(SHIPPER));
    assert_eq!(failed(&f), vec!["no-writable-executables"]);
    let mut f = good();
    f.paths.insert(SHIPPER.into(), file(0, 0o100757));
    assert_eq!(failed(&f), vec!["no-writable-executables"]);
    let mut f = good();
    f.real
        .insert(SHIPPER.into(), "/home/dev/ccsd-audit-shipper".into());
    f.paths
        .insert("/home/dev/ccsd-audit-shipper".into(), file(0, 0o755));
    f.paths.insert("/home/dev".into(), dir(SVC, 0o755));
    f.paths.insert("/home".into(), dir(0, 0o755));
    assert_eq!(failed(&f), vec!["no-writable-executables"]);
}

/// Finding I2: the sticky exemption is for directories. A sticky file that
/// others can write fails. A sticky root directory above the program passes.
#[test]
fn a_sticky_writable_file_fails_but_a_sticky_root_directory_passes() {
    let mut f = good();
    f.paths
        .insert("/usr/libexec/ccsd/ccsd".into(), file(0, 0o101777));
    assert_eq!(failed(&f), vec!["no-writable-executables"]);
    let mut f = good();
    f.paths.insert("/usr/libexec".into(), dir(0, 0o41777));
    assert!(failed(&f).is_empty(), "{:?}", failed(&f));
}

/// Finding I3: every directory above the store and socket directories belongs
/// to root or core and is closed to group and other writes, unless sticky.
#[test]
fn a_writable_or_foreign_parent_of_the_store_or_socket_directory_fails() {
    // /srv/ccsd holds both, so both controls fail.
    let both = vec!["store-dir-owner-mode", "socket-dir-owner-mode"];
    let mut f = good();
    f.paths.insert("/srv/ccsd".into(), dir(CORE, 0o777));
    assert_eq!(failed(&f), both);
    let e = enforce(&spec(), &f).unwrap_err();
    assert!(e.contains("/srv/ccsd above /srv/ccsd/store"), "{e}");
    let mut f = good();
    f.paths.insert("/srv".into(), dir(SVC, 0o755));
    assert_eq!(failed(&f), both);
    let mut f = good();
    f.paths.remove(Path::new("/srv"));
    assert_eq!(failed(&f), both);
    // A sticky root directory above, such as /tmp, passes.
    let mut f = good();
    f.paths.insert("/srv".into(), dir(0, 0o41777));
    assert!(failed(&f).is_empty(), "{:?}", failed(&f));
    // A store reached through a symlink: the resolved parents count too.
    let mut f = good();
    f.real
        .insert("/srv/ccsd/store".into(), "/data/open/store".into());
    f.paths.insert("/data/open/store".into(), dir(CORE, 0o700));
    f.paths.insert("/data/open".into(), dir(0, 0o777));
    f.paths.insert("/data".into(), dir(0, 0o755));
    assert_eq!(failed(&f), vec!["store-dir-owner-mode"]);
}

/// A shipper built into another program: the check reads the program the
/// daemon runs, which is the `--audit-shipper-bin` path, and never a leading
/// argument (feature `ccsd-core-starts-child-roles-from-a-command`).
#[test]
fn a_shipper_program_with_leading_arguments_must_belong_to_root() {
    const MELT: &str = "/usr/libexec/ccsd/melt";
    let d = tempfile::tempdir().unwrap();
    let file_arg = d.path().join("shipper.json");
    std::fs::write(&file_arg, r#"{"uid":991,"sink_socket":"/s"}"#).unwrap();
    let mut a = crate::shipper::AuditShipArgs::default();
    for (flag, v) in [
        ("--audit-shipper", file_arg.to_str().unwrap()),
        ("--audit-shipper-bin", MELT),
        ("--audit-shipper-arg", "cred"),
        ("--audit-shipper-arg", "/home/dev/not-a-program"),
    ] {
        a.take(flag, &mut || Ok(v.to_string())).unwrap();
    }
    let s = Spec {
        programs: a.program().into_iter().collect(),
        ..spec()
    };
    assert_eq!(s.programs, [PathBuf::from(MELT)]);
    let mut f = good();
    f.paths.insert(MELT.into(), file(0, 0o755));
    enforce(&s, &f).unwrap();
    f.paths.insert(MELT.into(), file(CORE, 0o755));
    let e = enforce(&s, &f).unwrap_err();
    assert!(
        e.contains("no-writable-executables") && e.contains(MELT),
        "{e}"
    );
}
