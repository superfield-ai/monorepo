//! Unit tests of the install checks with injected facts.

use super::*;
use crate::programs::ccsd::tests::{programs_checked, CHILD_ROLES};
use std::cell::RefCell;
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
    /// Every path the check asked for, in order.
    asked: RefCell<Vec<PathBuf>>,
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
        asked: RefCell::default(),
    }
}

impl HostFacts for Fake {
    fn stat(&self, p: &Path) -> Option<PathFacts> {
        self.asked.borrow_mut().push(p.into());
        self.paths.get(p).cloned()
    }
    fn entries(&self, d: &Path) -> Option<Vec<(String, PathFacts)>> {
        self.asked.borrow_mut().push(d.into());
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
        self.asked.borrow_mut().push(p.into());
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

/// What `ccsd-ctl install plan` printed for these arguments at commit
/// 19063c3ee, before it took program flags. `tests/install_process.rs` reads it
/// too.
const PLAN_BEFORE: &str = include_str!("../tests/data/install_plan.txt");

/// The programs of a plan with no program flag.
fn default_programs() -> PlanPrograms<'static> {
    PlanPrograms {
        ccsd: Path::new("/usr/libexec/ccsd/ccsd"),
        ccsd_args: &[],
        shipper: None,
        ctl: "ccsd-ctl",
        ctl_args: &[],
    }
}

#[test]
fn the_plan_names_each_control_and_runs_nothing() {
    let p = plan(
        "ccsd",
        "ccsd-svc",
        Path::new("/srv/ccsd/store"),
        Path::new("/srv/ccsd/sock/ccsd.sock"),
        &default_programs(),
        &PlanServices::default(),
    );
    // Pinned: the bytes printed before the seal host block was added, then it.
    let block = p
        .strip_prefix(PLAN_BEFORE)
        .expect("the plan's text changed");
    assert!(block.starts_with("\n# Seal host: "), "{block}");
    assert!(
        block.contains("> ccsd-ctl install check-program\n"),
        "{block}"
    );
    for c in CONTROLS.iter().chain([&EGRESS]) {
        assert!(p.contains(c), "plan lacks {c}");
    }
    assert!(p.contains("useradd") && p.contains("LimitCORE=0"));
    assert!(!p.contains("sysctl -w") && !p.contains("sysctl --"));
}

/// The plan with these services, split into what they add to the plan without
/// them: the lines, and the words at the end of the start line. It fails when
/// anything else of the plan differs.
fn added_by(services: &PlanServices) -> (String, String) {
    let print = |s: &PlanServices| {
        let (store, socket) = ("/srv/ccsd/store", "/srv/ccsd/sock/ccsd.sock");
        let (store, socket) = (Path::new(store), Path::new(socket));
        plan("ccsd", "ccsd-svc", store, socket, &default_programs(), s)
    };
    let (without, with) = (print(&PlanServices::default()), print(services));
    let start = |p: &str| {
        let line = p.lines().find(|l| l.contains("ExecStart=")).unwrap();
        line.to_string()
    };
    let words = start(&with)
        .strip_prefix(&start(&without))
        .expect("the start line's own words changed")
        .to_string();
    let with = with.replace(&start(&with), &start(&without));
    let (head, tail) = without
        .split_once("# Then verify as the core user:")
        .unwrap();
    let lines = with
        .strip_prefix(head)
        .and_then(|p| p.strip_suffix(tail))
        .and_then(|p| p.strip_suffix("# Then verify as the core user:"))
        .unwrap_or_else(|| panic!("other lines changed: {with}"));
    (lines.to_string(), words)
}

const DIR_LINES: &str = "\
# services: ccsd-svc makes its sockets in a directory of its own, and core's group may enter it
install -d -o ccsd-svc -g ccsd -m 0710 /srv/svc
";
const GROUP_LINES: &str = "\
# This lasts: every process of ccsd-svc is in core's group, so keep core's files closed to it
usermod -a -G ccsd ccsd-svc
";
const CHECKPOINT_LINES: &str = "\
# Run as root each time the checkpoint store has bound its socket:
#   chown ccsd-svc:ccsd /srv/svc/checkpoint.sock
#   chmod 0660 /srv/svc/checkpoint.sock
";
const VERIFIER_LINES: &str = "\
# Run as root each time core listens. The verifier reads the audit keys there:
#   chmod 0660 /srv/ccsd/sock/ccsd.sock
# The --audit-shipper file needs this field:
#   \"verifier_uid\": <uid of ccsd-svc>
";
const VERIFIER_WORDS: &str = " --allow-uid <uid of ccsd-svc>";

#[test]
fn the_plan_prints_what_each_named_service_needs() {
    let (lines, words) = added_by(&PlanServices {
        seal: Some(Path::new("/srv/svc/seal.sock")),
        sink: Some(Path::new("/srv/svc/sink.sock")),
        verifier: Some(Path::new("/srv/svc/verifier.sock")),
        checkpoint: Some(Path::new("/srv/svc/checkpoint.sock")),
        shipper_args: &["cred".to_string(), "audit-shipper".to_string()],
    });
    assert_eq!(
        lines,
        format!("{DIR_LINES}{GROUP_LINES}{CHECKPOINT_LINES}{VERIFIER_LINES}\n")
    );
    assert_eq!(
        words,
        format!(
            "{VERIFIER_WORDS} --audit-shipper-bin /usr/libexec/ccsd/ccsd-audit-shipper \
--audit-shipper-arg cred --audit-shipper-arg audit-shipper \
--audit-shipper-arg --sink-uid --audit-shipper-arg <uid of ccsd-svc>"
        )
    );
}

#[test]
fn the_plan_prints_nothing_for_a_service_that_is_not_named() {
    let none = PlanServices::default();
    let seal = PlanServices {
        seal: Some(Path::new("/srv/svc/seal.sock")),
        ..none
    };
    let sink = PlanServices {
        sink: Some(Path::new("/srv/svc/sink.sock")),
        ..none
    };
    let verifier = PlanServices {
        verifier: Some(Path::new("/srv/svc/verifier.sock")),
        ..none
    };
    let checkpoint = PlanServices {
        checkpoint: Some(Path::new("/srv/svc/checkpoint.sock")),
        ..none
    };
    let group = format!("{DIR_LINES}{GROUP_LINES}\n");
    assert_eq!(added_by(&seal), (group.clone(), String::new()));
    let words = " --audit-shipper-bin /usr/libexec/ccsd/ccsd-audit-shipper \
--audit-shipper-arg --sink-uid --audit-shipper-arg <uid of ccsd-svc>";
    assert_eq!(added_by(&sink), (group, words.into()));
    assert_eq!(
        added_by(&verifier),
        (
            format!("{DIR_LINES}{GROUP_LINES}{VERIFIER_LINES}\n"),
            VERIFIER_WORDS.into()
        )
    );
    assert_eq!(
        added_by(&checkpoint),
        (format!("{DIR_LINES}{CHECKPOINT_LINES}\n"), String::new())
    );
    // Two directories, each made once.
    let two = PlanServices {
        checkpoint: Some(Path::new("/srv/other/checkpoint.sock")),
        ..seal
    };
    let (lines, _) = added_by(&two);
    let made: Vec<&str> = lines
        .lines()
        .filter(|l| l.starts_with("install -d "))
        .collect();
    assert_eq!(
        made,
        ["/srv/svc", "/srv/other"].map(|d| format!("install -d -o ccsd-svc -g ccsd -m 0710 {d}"))
    );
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

// ---- every child program (`ccsd-hardened-install-check-covers-the-melt-program`)

/// The `-bin` flag and the program file of each role the start configures.
const ROLE_BINS: [(&str, &str); 4] = [
    ("--pg-broker-bin", "/usr/libexec/ccsd/ccsd-pg-broker"),
    ("--proxy-bin", "/usr/libexec/ccsd/ccsd-proxy"),
    ("--monitor-bin", "/usr/libexec/ccsd/ccsd-monitor"),
    ("--audit-shipper-bin", SHIPPER),
];

/// The check of a start that runs a child of every role, each from its own
/// file. The list of programs is the one the hardened start builds.
fn every_role_spec() -> Spec {
    let flags: Vec<&str> = ROLE_BINS.iter().flat_map(|(f, p)| [*f, *p]).collect();
    Spec {
        programs: programs_checked(&CHILD_ROLES, &flags),
        ..spec()
    }
}

/// A host that meets every control for [`every_role_spec`].
fn every_role_host() -> Fake {
    let mut f = good();
    for (_, p) in ROLE_BINS {
        f.paths.insert(p.into(), file(0, 0o755));
    }
    f
}

/// Asserts that `no-writable-executables` fails, alone, with `path` in its reason.
fn only_programs_fail(role: &str, what: &str, f: &Fake, path: &str) {
    let o = check(&every_role_spec(), f);
    let failed: Vec<_> = o.iter().filter(|c| c.failed.is_some()).collect();
    assert_eq!(failed.len(), 1, "{role} {what}: {}", report(&o));
    assert_eq!(failed[0].name, "no-writable-executables", "{role} {what}");
    let why = failed[0].failed.as_ref().unwrap();
    assert!(why.contains(path), "{role} {what}: {why}");
}

/// Every way a child program fails, for the role whose program is `path`.
fn a_bad_program_of_a_role_fails(path: &str) {
    enforce(&every_role_spec(), &every_role_host()).unwrap();
    for (what, facts) in [
        ("owned by core at mode 0555", file(CORE, 0o100555)),
        ("group writable", file(0, 0o100775)),
        ("other writable", file(0, 0o100757)),
    ] {
        let mut f = every_role_host();
        f.paths.insert(path.into(), facts);
        only_programs_fail(path, what, &f, path);
    }
    let mut f = every_role_host();
    f.paths.remove(Path::new(path));
    only_programs_fail(path, "missing", &f, path);
    // Reached through a symlink, into a directory the service user owns.
    let mut f = every_role_host();
    f.real.insert(path.into(), "/home/dev/child".into());
    f.paths.insert("/home/dev/child".into(), file(0, 0o755));
    f.paths.insert("/home/dev".into(), dir(SVC, 0o755));
    f.paths.insert("/home".into(), dir(0, 0o755));
    only_programs_fail(path, "through a symlink", &f, "/home/dev ");
}

#[test]
fn a_bad_postgres_broker_program_fails() {
    a_bad_program_of_a_role_fails(ROLE_BINS[0].1);
}

#[test]
fn a_bad_proxy_program_fails() {
    a_bad_program_of_a_role_fails(ROLE_BINS[1].1);
}

#[test]
fn a_bad_monitor_program_fails() {
    a_bad_program_of_a_role_fails(ROLE_BINS[2].1);
}

/// Every role built into the running program, as `melt cred core` starts them:
/// that one file is inspected, once, and no CCSD file name is looked up.
#[test]
fn child_roles_in_the_running_program_are_inspected_once_and_no_sibling_is_asked_for() {
    let f = good();
    let me = f.exe_path().unwrap();
    let s = Spec {
        programs: vec![me.clone(); 4],
        ..spec()
    };
    enforce(&s, &f).unwrap();
    let asked = f.asked.borrow();
    for name in [
        "ccsd-audit-shipper",
        "ccsd-pg-broker",
        "ccsd-proxy",
        "ccsd-monitor",
    ] {
        assert!(
            !asked.iter().any(|p| p.ends_with(name)),
            "{name}: {asked:?}"
        );
    }
    // The same questions as for a daemon that runs no child at all.
    let alone = good();
    let none = Spec {
        programs: Vec::new(),
        ..spec()
    };
    enforce(&none, &alone).unwrap();
    assert!(asked.contains(&me));
    assert_eq!(*asked, *alone.asked.borrow());
}

#[test]
fn check_program_reports_the_one_control_for_the_one_file() {
    let f = good();
    let ccsd = Path::new("/usr/libexec/ccsd/ccsd");
    let o = check_program(&f, ccsd);
    assert_eq!(report(&[o]), "no-writable-executables: met\n");
    let o = check_program(&f, Path::new("/usr/libexec/ccsd/absent"));
    assert_eq!(
        report(&[o]),
        "no-writable-executables: FAILED: /usr/libexec/ccsd/absent could not be inspected\n"
    );
}

/// A program an operator names is reported beside an earlier failure, and it
/// changes no other control.
#[test]
fn a_named_program_is_added_to_the_reason_of_its_control() {
    let mut f = every_role_host();
    let proxy = ROLE_BINS[1].1;
    let mut o = check(&spec(), &f);
    also_check_program(&mut o, &f, Path::new(proxy));
    assert!(o.iter().all(|c| c.failed.is_none()), "{}", report(&o));
    f.paths.insert(proxy.into(), file(CORE, 0o755));
    also_check_program(&mut o, &f, Path::new(proxy));
    let failed: Vec<_> = o.iter().filter(|c| c.failed.is_some()).collect();
    assert_eq!(failed.len(), 1, "{}", report(&o));
    assert_eq!(failed[0].name, "no-writable-executables");
    f.paths.insert(SHIPPER.into(), file(CORE, 0o755));
    let mut o = check(&spec(), &f);
    also_check_program(&mut o, &f, Path::new(proxy));
    let why = o[8].failed.as_ref().unwrap();
    assert!(why.contains(SHIPPER) && why.contains(proxy), "{why}");
}
